//! The app's top-level window on Windows.
//!
//! [`HostWindow`] is constructed once, owned by the `WindowsPlatform` value
//! `make_windows_platform` returns, and reached only through `&self`. A
//! dedicated thread creates the Win32 window and runs its message loop: that
//! loop is the interop edge between Win32 and tokio. Creation readiness
//! returns over a `oneshot`, commands enter on an unbounded `mpsc` with a
//! posted message as the wake, and the sampled window state leaves on a
//! `watch`.
//!
//! mpv embeds its VO window into this one through `wid`. mpv disables that
//! child, so Win32 routes its input here; mpv is never asked to manage this
//! window.

use std::cell::{Cell, RefCell};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use jfn_color::Rgb;
use jfn_input::PointerFocus;
use jfn_platform_abi::cursor::CursorShape;
use jfn_platform_abi::{
    BootGeometry, HostReleaseError, MenuHandle, PlatformInitError, Scale, WindowExtent,
    WindowStateError, notify_window_changed,
};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot, watch};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CAPTION_COLOR, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BLACK_BRUSH, GetStockObject, HBRUSH, MONITOR_DEFAULTTONEAREST, MonitorFromWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_STYLE,
    GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, GetWindowPlacement, HCURSOR, HMENU, IsIconic,
    IsZoomed, LoadIconW, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SIZE_MINIMIZED,
    SW_RESTORE, SW_SHOWMAXIMIZED, SW_SHOWNORMAL, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOZORDER,
    SetWindowLongPtrW, SetWindowPlacement, SetWindowPos, ShowWindow, TranslateMessage,
    UnregisterClassW, WINDOW_EX_STYLE, WINDOWPLACEMENT, WM_APP, WM_CLOSE, WM_DESTROY,
    WM_DPICHANGED, WM_MOVE, WM_NCCREATE, WM_NCDESTROY, WM_SIZE, WM_STYLECHANGED, WNDCLASSEXW,
    WPF_RESTORETOMAXIMIZED, WS_CAPTION, WS_OVERLAPPEDWINDOW, WS_THICKFRAME,
};
use windows::core::{PCWSTR, w};

use jfn_playback::shutdown::jfn_shutdown_initiate;

use crate::menu::{MenuState, Pending};
use crate::monitor::Monitor;
use crate::window::Sample;

/// Wakes the window thread to drain [`Command`]s.
const WM_JFN_COMMAND: u32 = WM_APP + 0x100;

const CLASS_NAME: PCWSTR = w!("JelliumDesktopWindow");

const PROCESSED: LRESULT = LRESULT(0);
const NO_USER_DATA: isize = 0;

/// A request carried to the window thread.
pub(crate) enum Command {
    SetFullscreen(bool),
    ToggleFullscreen,
    SetCursor(CursorShape),
    SetCaptionColor(Rgb),
    OpenMenu {
        handle: MenuHandle,
        pending: Pending,
    },
    EndMenu(MenuHandle),
    ShutdownMenus,
    Destroy,
}

/// The window once its thread has created it.
#[derive(Clone)]
struct Live {
    /// The HWND, kept as an integer so [`HostWindow`] is `Send + Sync`.
    hwnd: isize,
    commands: mpsc::UnboundedSender<Command>,
    state: watch::Receiver<Option<Sample>>,
}

impl Live {
    fn post(&self, command: Command) -> Result<(), Command> {
        self.commands.send(command).map_err(|e| e.0)?;
        let hwnd = HWND(self.hwnd as *mut std::ffi::c_void);
        if let Err(e) = unsafe { PostMessageW(Some(hwnd), WM_JFN_COMMAND, WPARAM(0), LPARAM(0)) } {
            tracing::error!(target: "platform", "window command wake: {e}");
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the host window has not been created")]
pub(crate) struct NoHostWindow;

/// The app's top-level window.
pub(crate) struct HostWindow {
    /// Seeded by `AppCreatedWindow::seed_boot_geometry`, taken by [`Self::create`].
    boot: Mutex<Option<BootGeometry>>,
    live: OnceLock<Live>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    notifier: Mutex<Option<tokio::task::JoinHandle<()>>>,
    next_menu: AtomicU64,
}

impl HostWindow {
    pub(crate) fn new() -> HostWindow {
        HostWindow {
            boot: Mutex::new(None),
            live: OnceLock::new(),
            thread: Mutex::new(None),
            notifier: Mutex::new(None),
            next_menu: AtomicU64::new(0),
        }
    }

    pub(crate) fn seed(&self, g: &BootGeometry) {
        *self.boot.lock() = Some(g.clone());
    }

    /// Spawns the window thread and waits for it to create the window.
    pub(crate) async fn create(&self) -> Result<(), PlatformInitError> {
        let boot = self.boot.lock().take().ok_or_else(|| {
            PlatformInitError::backend("Windows host window", "no boot geometry was seeded")
        })?;
        let (ready_tx, ready_rx) = oneshot::channel();
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (state_tx, state_rx) = watch::channel(None);
        let thread = std::thread::Builder::new()
            .name("jfn-window".into())
            .spawn(move || run_window_thread(&boot, ready_tx, command_rx, state_tx))
            .map_err(|e| PlatformInitError::backend("Windows window thread spawn", e))?;
        *self.thread.lock() = Some(thread);
        let hwnd = ready_rx
            .await
            .map_err(|e| PlatformInitError::backend("Windows host window", e))??;
        self.live
            .set(Live {
                hwnd,
                commands: command_tx,
                state: state_rx,
            })
            .map_err(|_| PlatformInitError::backend("Windows host window", "already created"))
    }

    /// The window's HWND once it exists.
    pub(crate) fn hwnd(&self) -> Result<HWND, NoHostWindow> {
        let live = self.live.get().ok_or(NoHostWindow)?;
        Ok(HWND(live.hwnd as *mut std::ffi::c_void))
    }

    /// The HWND as mpv's `wid`: positive once the window exists.
    pub(crate) fn wid(&self) -> Option<i64> {
        self.live.get().map(|live| live.hwnd as i64)
    }

    pub(crate) fn post(&self, command: Command) -> Result<(), Command> {
        match self.live.get() {
            Some(live) => live.post(command),
            None => Err(command),
        }
    }

    pub(crate) fn follow_theme_color(
        &self,
        rt: &tokio::runtime::Handle,
        mut theme_color: watch::Receiver<Rgb>,
    ) -> Result<(), NoHostWindow> {
        let live = self.live.get().ok_or(NoHostWindow)?.clone();
        theme_color.mark_changed();
        rt.spawn(async move {
            while theme_color.changed().await.is_ok() {
                let color = *theme_color.borrow_and_update();
                if live.post(Command::SetCaptionColor(color)).is_err() {
                    return;
                }
            }
        });
        Ok(())
    }

    pub(crate) fn next_menu_handle(&self) -> MenuHandle {
        let id = self
            .next_menu
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        MenuHandle::new(std::num::NonZeroU64::new(id).unwrap_or(std::num::NonZeroU64::MIN))
    }

    /// The latest sample the window thread published.
    pub(crate) fn sample(&self) -> Result<Sample, WindowStateError> {
        let live = self.live.get().ok_or(WindowStateError::NoWindow)?;
        live.state
            .borrow()
            .clone()
            .ok_or(WindowStateError::NoWindow)
    }

    /// The window's scale once it has been sampled, the system scale before.
    pub(crate) fn scale(&self) -> Result<Scale, WindowStateError> {
        match self.sample() {
            Ok(sample) => Ok(sample.state.extent.scale()),
            Err(WindowStateError::NoWindow) => Ok(crate::platform::win_display_scale()),
            Err(e) => Err(e),
        }
    }

    /// Spawns the task on `rt` that turns each published window change into
    /// `notify_window_changed`, starting with the value current now.
    pub(crate) fn start_notifier(&self, rt: &tokio::runtime::Handle) -> Result<(), NoHostWindow> {
        let mut changes = self.live.get().ok_or(NoHostWindow)?.state.clone();
        changes.mark_changed();
        let task = rt.spawn(async move {
            while changes.changed().await.is_ok() {
                notify_window_changed();
            }
        });
        if let Some(previous) = self.notifier.lock().replace(task) {
            previous.abort();
        }
        Ok(())
    }

    pub(crate) fn stop_notifier(&self) {
        if let Some(task) = self.notifier.lock().take() {
            task.abort();
        }
    }

    /// Destroys the window and joins its thread. Runs after mpv has
    /// terminated, so no VO child remains inside it.
    pub(crate) fn destroy(&self) -> Result<(), HostReleaseError> {
        if self.post(Command::Destroy).is_err() {
            tracing::debug!(target: "platform", "no window to destroy");
        }
        let Some(thread) = self.thread.lock().take() else {
            return Ok(());
        };
        thread.join().map_err(|_| {
            HostReleaseError::new("Windows window thread join", "the window thread panicked")
        })
    }
}

/// Everything the WndProc needs. Owned by the window thread and reached
/// through `GWLP_USERDATA`; every field is borrowed only briefly, because a
/// menu's tracking loop re-enters the WndProc.
pub(crate) struct WindowThreadState {
    pub(crate) pointer: RefCell<PointerFocus>,
    pub(crate) cursor: Cell<CursorShape>,
    /// Whether a `TrackMouseEvent(TME_LEAVE)` request is outstanding.
    pub(crate) leave_tracked: Cell<bool>,
    commands: RefCell<mpsc::UnboundedReceiver<Command>>,
    published: watch::Sender<Option<Sample>>,
    minimized: Cell<bool>,
    /// The windowed placement fullscreen replaced, maximized state included.
    placement: Cell<Option<WINDOWPLACEMENT>>,
    pub(crate) menu: MenuState,
}

impl WindowThreadState {
    /// The extent last published; `NoWindow` before the first sample.
    pub(crate) fn extent(&self) -> Result<WindowExtent, WindowStateError> {
        self.published
            .borrow()
            .as_ref()
            .map(|s| s.state.extent)
            .ok_or(WindowStateError::NoWindow)
    }

    /// The published extent's scale, the system scale before the first sample.
    pub(crate) fn scale(&self) -> Scale {
        self.extent()
            .map_or_else(|_| crate::platform::win_display_scale(), |e| e.scale())
    }

    fn publish(&self, hwnd: HWND) {
        match crate::window::sample(hwnd) {
            Ok(Some(sample)) => {
                let extent = sample.state.extent;
                let previous = self.published.send_replace(Some(sample));
                if previous.is_none_or(|p| p.state.extent != extent) {
                    crate::window::log_sample(hwnd, extent);
                }
            }
            Ok(None) => {}
            Err(e) => tracing::error!(
                target: "platform",
                "window sample: {e}; the published window state stands"
            ),
        }
    }

    fn drain(&self, hwnd: HWND) {
        loop {
            let next = self.commands.borrow_mut().try_recv();
            let Ok(command) = next else {
                return;
            };
            match command {
                Command::SetFullscreen(on) => {
                    if crate::window::is_fullscreen(hwnd) != on
                        && let Err(e) = self.set_fullscreen(hwnd, on)
                    {
                        tracing::error!(target: "platform", "fullscreen {on}: {e}");
                    }
                }
                Command::ToggleFullscreen => {
                    let on = !crate::window::is_fullscreen(hwnd);
                    if let Err(e) = self.set_fullscreen(hwnd, on) {
                        tracing::error!(target: "platform", "fullscreen {on}: {e}");
                    }
                }
                Command::SetCursor(shape) => {
                    self.cursor.set(shape);
                    crate::input::set_cursor(shape);
                }
                Command::SetCaptionColor(color) => set_caption_color(hwnd, color),
                Command::OpenMenu { handle, pending } => {
                    crate::menu::open(self, hwnd, handle, pending);
                }
                Command::EndMenu(handle) => crate::menu::end(self, Some(handle)),
                Command::ShutdownMenus => crate::menu::end(self, None),
                Command::Destroy => {
                    if let Err(e) = unsafe { DestroyWindow(hwnd) } {
                        tracing::error!(target: "platform", "DestroyWindow: {e}");
                    }
                }
            }
        }
    }

    /// Enter: record the windowed placement (maximized state included),
    /// un-minimize, restore if maximized, drop the frame, cover the monitor.
    /// Leave: restore the frame, then the saved placement, which re-maximizes
    /// a window that was maximized.
    fn set_fullscreen(&self, hwnd: HWND, on: bool) -> windows::core::Result<()> {
        let frame = (WS_CAPTION | WS_THICKFRAME).0 as isize;
        if on {
            let mut placement = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            unsafe { GetWindowPlacement(hwnd, &mut placement) }?;
            let maximized = unsafe { IsZoomed(hwnd) }.as_bool()
                || placement.flags.contains(WPF_RESTORETOMAXIMIZED);
            placement.showCmd = if maximized {
                SW_SHOWMAXIMIZED.0 as u32
            } else {
                SW_SHOWNORMAL.0 as u32
            };
            if unsafe { IsIconic(hwnd) }.as_bool() {
                let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
            }
            if unsafe { IsZoomed(hwnd) }.as_bool() {
                let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
            }
            self.placement.set(Some(placement));
            let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) };
            let _ = unsafe { SetWindowLongPtrW(hwnd, GWL_STYLE, style & !frame) };
            let m = Monitor::of(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) })?
                .monitor_rect();
            return unsafe {
                SetWindowPos(
                    hwnd,
                    None,
                    m.left,
                    m.top,
                    m.right - m.left,
                    m.bottom - m.top,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                )
            };
        }
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) };
        let _ = unsafe { SetWindowLongPtrW(hwnd, GWL_STYLE, style | frame) };
        let Some(placement) = self.placement.take() else {
            return Ok(());
        };
        unsafe { SetWindowPlacement(hwnd, &placement) }
    }
}

fn set_caption_color(hwnd: HWND, color: Rgb) {
    let [_, r, g, b] = color.packed().to_be_bytes();
    let colorref = COLORREF(u32::from_be_bytes([0, b, g, r]));
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            std::ptr::from_ref(&colorref).cast(),
            size_of::<COLORREF>() as u32,
        )
    };
}

unsafe fn user_data<'a>(hwnd: HWND) -> Option<&'a WindowThreadState> {
    let raw = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WindowThreadState;
    unsafe { raw.as_ref() }
}

/// The outer window rect for `boot`: client size `boot.physical()`, the outer
/// rect offset by `boot.position()` from the work area of the monitor
/// `boot.mpv_screen()` names, centred in that work area without a position.
fn boot_rect(boot: &BootGeometry) -> Result<RECT, PlatformInitError> {
    let monitor = Monitor::resolve(boot.mpv_screen())
        .map_err(|e| PlatformInitError::backend("Windows boot monitor", e))?;
    let work = monitor.work_area();
    let (mut dpi, mut dpi_y) = (0u32, 0u32);
    unsafe { GetDpiForMonitor(monitor.handle(), MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y) }
        .map_err(|e| PlatformInitError::backend("GetDpiForMonitor", e))?;
    let client = boot.physical();
    let mut outer = RECT {
        left: 0,
        top: 0,
        right: client.w,
        bottom: client.h,
    };
    unsafe {
        AdjustWindowRectExForDpi(
            &mut outer,
            WS_OVERLAPPEDWINDOW,
            false,
            WINDOW_EX_STYLE(0),
            dpi,
        )
    }
    .map_err(|e| PlatformInitError::backend("AdjustWindowRectExForDpi", e))?;
    let w = outer.right - outer.left;
    let h = outer.bottom - outer.top;
    let (left, top) = match boot.position() {
        Some(p) => (work.left + p.x, work.top + p.y),
        None => (
            work.left + (work.right - work.left - w) / 2,
            work.top + (work.bottom - work.top - h) / 2,
        ),
    };
    Ok(RECT {
        left,
        top,
        right: left + w,
        bottom: top + h,
    })
}

/// Registers the class and creates the window at `boot`'s rect.
fn create_window(
    boot: &BootGeometry,
    state: &WindowThreadState,
) -> Result<HWND, PlatformInitError> {
    let hinst = unsafe { GetModuleHandleW(None) }
        .map_err(|e| PlatformInitError::backend("GetModuleHandleW", e))?;
    let rect = boot_rect(boot)?;
    let icon = unsafe { LoadIconW(Some(hinst.into()), w!("IDI_ICON1")) }
        .map_err(|e| PlatformInitError::backend("LoadIconW(IDI_ICON1)", e))?;
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wndproc),
        hInstance: hinst.into(),
        hIcon: icon,
        hIconSm: icon,
        hCursor: HCURSOR::default(),
        hbrBackground: HBRUSH(unsafe { GetStockObject(BLACK_BRUSH) }.0),
        lpszClassName: CLASS_NAME,
        ..Default::default()
    };
    if unsafe { RegisterClassExW(&wc) } == 0 {
        return Err(PlatformInitError::backend(
            "RegisterClassExW",
            windows::core::Error::from_thread(),
        ));
    }
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS_NAME,
            w!("Jellium Desktop"),
            WS_OVERLAPPEDWINDOW,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            Some(HMENU::default()),
            Some(hinst.into()),
            Some(std::ptr::from_ref(state).cast::<std::ffi::c_void>()),
        )
    }
    .map_err(|e| PlatformInitError::backend("CreateWindowExW(Jellium Desktop)", e))
}

/// The window thread: creates the window, reports the outcome on `ready`,
/// then runs the message loop until `WM_DESTROY` posts `WM_QUIT`.
fn run_window_thread(
    boot: &BootGeometry,
    ready: oneshot::Sender<Result<isize, PlatformInitError>>,
    commands: mpsc::UnboundedReceiver<Command>,
    published: watch::Sender<Option<Sample>>,
) {
    let state = Box::new(WindowThreadState {
        pointer: RefCell::new(PointerFocus::new()),
        cursor: Cell::new(CursorShape::Pointer),
        leave_tracked: Cell::new(false),
        commands: RefCell::new(commands),
        published,
        minimized: Cell::new(false),
        placement: Cell::new(None),
        menu: MenuState::new(),
    });
    let hwnd = match create_window(boot, &state) {
        Ok(hwnd) => hwnd,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let show = if boot.maximized() {
        SW_SHOWMAXIMIZED
    } else {
        SW_SHOWNORMAL
    };
    let _ = unsafe { ShowWindow(hwnd, show) };
    state.publish(hwnd);
    if ready.send(Ok(hwnd.0 as isize)).is_err() {
        let _ = unsafe { DestroyWindow(hwnd) };
    }

    let mut m = MSG::default();
    while unsafe { GetMessageW(&mut m, None, 0, 0).0 } > 0 {
        unsafe {
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
    if let Ok(hinst) = unsafe { GetModuleHandleW(None) } {
        let _ = unsafe { UnregisterClassW(CLASS_NAME, Some(hinst.into())) };
    }
    drop(state);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let create = lp.0 as *const CREATESTRUCTW;
            if let Some(create) = unsafe { create.as_ref() } {
                let _ = unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize)
                };
            }
            return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
        }
        WM_NCDESTROY => {
            let _ = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, NO_USER_DATA) };
            return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
        }
        _ => {}
    }
    let Some(state) = (unsafe { user_data(hwnd) }) else {
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    };
    match msg {
        WM_JFN_COMMAND => {
            state.drain(hwnd);
            return PROCESSED;
        }
        WM_CLOSE => {
            jfn_shutdown_initiate();
            return PROCESSED;
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            return PROCESSED;
        }
        WM_SIZE if wp.0 == SIZE_MINIMIZED as usize => {
            if !state.minimized.replace(true) {
                jfn_playback::lifecycle::jfn_lifecycle_set_visible(false);
            }
            return PROCESSED;
        }
        WM_SIZE => {
            let restored = state.minimized.replace(false);
            state.publish(hwnd);
            if restored {
                jfn_playback::lifecycle::jfn_lifecycle_set_visible(true);
            }
            return PROCESSED;
        }
        WM_MOVE | WM_STYLECHANGED => {
            state.publish(hwnd);
            return PROCESSED;
        }
        WM_DPICHANGED => {
            if let Some(r) = unsafe { (lp.0 as *const RECT).as_ref() }
                && let Err(e) = unsafe {
                    SetWindowPos(
                        hwnd,
                        None,
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    )
                }
            {
                tracing::error!(target: "platform", "WM_DPICHANGED SetWindowPos: {e}");
            }
            state.publish(hwnd);
            return PROCESSED;
        }
        _ => {}
    }
    if let Some(handled) = crate::input::on_message(state, hwnd, msg, wp, lp) {
        return handled;
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}
