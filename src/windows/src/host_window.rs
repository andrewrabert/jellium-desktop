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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use jfn_color::Rgb;
use jfn_gpu_paint::DisplayRefresh;
use jfn_input::{PointerFocus, Router};
use jfn_platform_abi::cursor::CursorShape;
use jfn_platform_abi::{
    BootGeometry, DetachError, HostReleaseError, IdleInhibitLevel, MenuHandle, PlatformError,
    PlatformInitError, Scale, WindowExtent, WindowStateError,
};
use parking_lot::Mutex;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::{mpsc, oneshot, watch};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CAPTION_COLOR, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, EXECUTION_STATE,
    SetThreadExecutionState,
};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_STYLE,
    GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, GetWindowPlacement, HCURSOR, HMENU, IsIconic,
    IsZoomed, LoadIconW, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SIZE_MINIMIZED,
    SW_RESTORE, SW_SHOWMAXIMIZED, SW_SHOWNORMAL, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOZORDER,
    SetWindowLongPtrW, SetWindowPlacement, SetWindowPos, ShowWindow, TranslateMessage,
    UnregisterClassW, WINDOW_EX_STYLE, WINDOWPLACEMENT, WM_APP, WM_CLOSE, WM_DESTROY,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_MOVE, WM_NCCREATE, WM_NCDESTROY, WM_SIZE, WM_STYLECHANGED,
    WNDCLASSEXW, WPF_RESTORETOMAXIMIZED, WS_CAPTION, WS_OVERLAPPEDWINDOW, WS_THICKFRAME,
};
use windows::core::{PCWSTR, w};

use jfn_playback::CoordinatorHandle;
use jfn_playback::lifecycle::LifecycleEvent;
use jfn_playback::sink_core::RunningSink;

use crate::input::PointerError;
use crate::menu::{MenuState, MenuTrackError, Pending};
use crate::monitor::{DisplayMonitor, Monitor};
use crate::render::Renderer;
use crate::window::Sample;

/// Wakes the window thread to drain [`Command`]s.
const WM_JFN_COMMAND: u32 = WM_APP + 0x100;

const CLASS_NAME: PCWSTR = w!("JelliumDesktopWindow");

const PROCESSED: LRESULT = LRESULT(0);
const CREATION_REFUSED: LRESULT = LRESULT(0);
const NO_USER_DATA: isize = 0;

const GET_MESSAGE_QUIT: i32 = 0;
const GET_MESSAGE_FAILED: i32 = -1;
const EXECUTION_STATE_REFUSED: EXECUTION_STATE = EXECUTION_STATE(0);

/// A request carried to the window thread.
pub enum Command {
    SetFullscreen(bool),
    ToggleFullscreen,
    SetCursor(CursorShape),
    SetIdleInhibit(IdleInhibitLevel),
    SetCaptionColor(Rgb),
    OpenMenu {
        handle: MenuHandle,
        pending: Pending,
    },
    EndMenu(crate::menu::EndedMenu),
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
    fn post(&self, command: Command) -> Result<(), WindowCommandError> {
        self.commands
            .send(command)
            .map_err(|_| WindowCommandError::Ended)?;
        let hwnd = HWND(self.hwnd as *mut std::ffi::c_void);
        unsafe { PostMessageW(Some(hwnd), WM_JFN_COMMAND, WPARAM(0), LPARAM(0)) }
            .map_err(WindowCommandError::Wake)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WindowCommandError {
    #[error(transparent)]
    NotCreated(#[from] NoHostWindow),
    #[error("the window thread has ended")]
    Ended,
    #[error("window command wake: {0}")]
    Wake(#[source] windows::core::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum WindowThreadError {
    #[error("fullscreen {on}: {source}")]
    Fullscreen {
        on: bool,
        #[source]
        source: windows::core::Error,
    },
    #[error("cursor {shape:?}: {source}")]
    Cursor {
        shape: CursorShape,
        #[source]
        source: windows::core::Error,
    },
    #[error("caption color: {0}")]
    CaptionColor(#[source] windows::core::Error),
    #[error("Windows refused the execution state")]
    IdleInhibit,
    #[error("context menu: {0}")]
    Menu(#[from] MenuTrackError),
    #[error("window sample: {0}")]
    Sample(#[from] WindowStateError),
    #[error("window rect at the new DPI: {0}")]
    DpiRect(#[source] windows::core::Error),
    #[error("mouse leave tracking: {0}")]
    MouseTracking(#[source] windows::core::Error),
    #[error("pointer: {0}")]
    Pointer(#[from] PointerError),
    #[error("the window did not take the keyboard focus")]
    Focus,
    #[error("window destruction: {0}")]
    Destroy(#[source] windows::core::Error),
    #[error("message loop: {0}")]
    MessageLoop(#[source] windows::core::Error),
    #[error("window class release: {0}")]
    ClassRelease(#[source] windows::core::Error),
    #[error("every sender of window commands is gone")]
    CommandsClosed,
}

#[derive(Debug, thiserror::Error)]
#[error("the host window has not been created")]
pub struct NoHostWindow;

/// The app's top-level window.
pub struct HostWindow {
    /// Seeded by `AppCreatedWindow::seed_boot_geometry`, taken by [`Self::create`].
    boot: Mutex<Option<BootGeometry>>,
    live: OnceLock<Live>,
    thread: Mutex<Option<std::thread::JoinHandle<Result<(), WindowThreadError>>>>,
    caption: Mutex<Option<tokio::task::JoinHandle<Result<(), WindowCommandError>>>>,
    notifier: Mutex<Option<tokio::task::JoinHandle<()>>>,
    next_menu: AtomicU64,
    pub(crate) renderer: Renderer,
    /// `Some` from the media session's start until its stop.
    pub(crate) sink: Mutex<Option<RunningSink>>,
    playback: CoordinatorHandle,
    router: Arc<Router>,
}

impl HostWindow {
    pub(crate) fn new(playback: CoordinatorHandle, router: Arc<Router>) -> Self {
        Self {
            renderer: Renderer::new(playback.shutdown().clone()),
            sink: Mutex::new(None),
            playback,
            router,
            boot: Mutex::new(None),
            live: OnceLock::new(),
            thread: Mutex::new(None),
            caption: Mutex::new(None),
            notifier: Mutex::new(None),
            next_menu: AtomicU64::new(0),
        }
    }

    pub(crate) const fn playback(&self) -> &CoordinatorHandle {
        &self.playback
    }

    pub(crate) fn seed(&self, g: &BootGeometry) {
        *self.boot.lock() = Some(g.clone());
    }

    /// Spawns the window thread and waits for it to create the window.
    pub(crate) async fn create(&self, display: DisplayRefresh) -> Result<(), PlatformInitError> {
        let boot = self.boot.lock().take().ok_or_else(|| {
            PlatformInitError::backend("Windows host window", "no boot geometry was seeded")
        })?;
        let (ready_tx, ready_rx) = oneshot::channel();
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (state_tx, state_rx) = watch::channel(None);
        let router = Arc::clone(&self.router);
        let playback = self.playback.clone();
        let thread = std::thread::Builder::new()
            .name("jfn-window".into())
            .spawn(move || {
                run_window_thread(
                    &boot, router, playback, display, ready_tx, command_rx, state_tx,
                )
            })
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

    pub(crate) fn post(&self, command: Command) -> Result<(), WindowCommandError> {
        self.live.get().ok_or(NoHostWindow)?.post(command)
    }

    pub(crate) fn follow_theme_color(
        &self,
        rt: &tokio::runtime::Handle,
        mut theme_color: watch::Receiver<Rgb>,
    ) -> Result<(), NoHostWindow> {
        let live = self.live.get().ok_or(NoHostWindow)?.clone();
        theme_color.mark_changed();
        let shutdown = self.playback.shutdown().clone();
        let task = rt.spawn(async move {
            while theme_color.changed().await.is_ok() {
                let color = *theme_color.borrow_and_update();
                live.post(Command::SetCaptionColor(color))
                    .inspect_err(|_| shutdown.request())?;
            }
            Ok(())
        });
        let previous = self.caption.lock().replace(task);
        if let Some(previous) = previous {
            previous.abort();
        }
        Ok(())
    }

    pub(crate) async fn stop_caption(&self) -> Result<(), DetachError> {
        let Some(task) = self.caption.lock().take() else {
            return Ok(());
        };
        task.abort();
        match task.await {
            Ok(ended) => ended.map_err(|e| DetachError::new("Windows caption color", e)),
            Err(e) if e.is_cancelled() => Ok(()),
            Err(e) => Err(DetachError::new("Windows caption color", e)),
        }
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
            Err(WindowStateError::NoWindow) => crate::platform::win_display_scale(),
            Err(e) => Err(e),
        }
    }

    /// Spawns the task on `rt` that notifies the playback's window-change
    /// subscribers of each published window change, starting with the value current now.
    pub(crate) fn start_notifier(&self, rt: &tokio::runtime::Handle) -> Result<(), NoHostWindow> {
        let mut changes = self.live.get().ok_or(NoHostWindow)?.state.clone();
        changes.mark_changed();
        let subscribers = self.playback.window_changes().clone();
        let task = rt.spawn(async move {
            while changes.changed().await.is_ok() {
                subscribers.notify();
            }
        });
        let previous = self.notifier.lock().replace(task);
        if let Some(previous) = previous {
            previous.abort();
        }
        Ok(())
    }

    pub(crate) fn stop_notifier(&self) {
        let task = self.notifier.lock().take();
        if let Some(task) = task {
            task.abort();
        }
    }

    /// Destroys the window and joins its thread. Runs after mpv has
    /// terminated, so no VO child remains inside it.
    pub(crate) fn destroy(&self) -> Result<(), HostReleaseError> {
        match self.post(Command::Destroy) {
            Ok(()) | Err(WindowCommandError::NotCreated(_) | WindowCommandError::Ended) => {}
            Err(e @ WindowCommandError::Wake(_)) => {
                return Err(HostReleaseError::new("Windows window destruction", e));
            }
        }
        let Some(thread) = self.thread.lock().take() else {
            return Ok(());
        };
        thread
            .join()
            .map_err(|_| {
                HostReleaseError::new("Windows window thread join", "the window thread panicked")
            })?
            .map_err(|e| HostReleaseError::new("Windows window thread", e))
    }
}

/// Everything the `WndProc` needs. Owned by the window thread and reached
/// through `GWLP_USERDATA`; every field is borrowed only briefly, because a
/// menu's tracking loop re-enters the `WndProc`.
pub struct WindowThreadState {
    pub(crate) router: Arc<Router>,
    pub(crate) playback: CoordinatorHandle,
    pub(crate) pointer: RefCell<PointerFocus>,
    pub(crate) cursor: Cell<CursorShape>,
    /// Whether a `TrackMouseEvent(TME_LEAVE)` request is outstanding.
    pub(crate) leave_tracked: Cell<bool>,
    commands: RefCell<mpsc::UnboundedReceiver<Command>>,
    published: watch::Sender<Option<Sample>>,
    monitor: DisplayMonitor,
    minimized: Cell<bool>,
    /// The windowed placement fullscreen replaced, maximized state included.
    placement: Cell<Option<WINDOWPLACEMENT>>,
    pub(crate) menu: MenuState,
}

impl WindowThreadState {
    pub(crate) fn fail(&self, error: WindowThreadError) {
        self.playback
            .shutdown()
            .fail(PlatformError::new("Windows host window", error));
    }

    /// The extent last published; `NoWindow` before the first sample.
    pub(crate) fn extent(&self) -> Result<WindowExtent, WindowStateError> {
        self.published
            .borrow()
            .as_ref()
            .map(|s| s.state.extent)
            .ok_or(WindowStateError::NoWindow)
    }

    /// The published extent's scale, the system scale before the first sample.
    pub(crate) fn scale(&self) -> Result<Scale, WindowStateError> {
        match self.extent() {
            Ok(extent) => Ok(extent.scale()),
            Err(WindowStateError::NoWindow) => crate::platform::win_display_scale(),
            Err(e) => Err(e),
        }
    }

    fn record_sample(&self, hwnd: HWND, monitor: &Monitor) -> Result<(), WindowThreadError> {
        if let Some(sample) = crate::window::sample(hwnd, monitor)? {
            let extent = sample.state.extent;
            let previous = self.published.send_replace(Some(sample));
            if previous.is_none_or(|p| p.state.extent != extent) {
                crate::window::log_sample(hwnd, extent)?;
            }
        }
        Ok(())
    }

    fn on_minimized(&self) {
        if !self.minimized.replace(true) {
            self.playback
                .lifecycle()
                .report(LifecycleEvent::Visible(false));
        }
    }

    fn on_resized(&self, hwnd: HWND) -> Result<(), WindowThreadError> {
        let restored = self.minimized.replace(false);
        let monitor = Monitor::for_window(hwnd).map_err(|_| WindowStateError::MonitorInfo)?;
        if let Err(error) = self.monitor.check_moved(&monitor) {
            tracing::error!(target: "platform", "monitor refresh rate: {error}");
        }
        self.record_sample(hwnd, &monitor)?;
        if restored {
            self.playback
                .lifecycle()
                .report(LifecycleEvent::Visible(true));
        }
        Ok(())
    }

    fn on_moved(&self, hwnd: HWND) -> Result<(), WindowThreadError> {
        let monitor = Monitor::for_window(hwnd).map_err(|_| WindowStateError::MonitorInfo)?;
        if let Err(error) = self.monitor.check_moved(&monitor) {
            tracing::error!(target: "platform", "monitor refresh rate: {error}");
        }
        self.record_sample(hwnd, &monitor)
    }

    fn on_style_changed(&self, hwnd: HWND) -> Result<(), WindowThreadError> {
        let monitor = Monitor::for_window(hwnd).map_err(|_| WindowStateError::MonitorInfo)?;
        self.record_sample(hwnd, &monitor)
    }

    fn on_dpi_changed(
        &self,
        hwnd: HWND,
        suggested: Option<&RECT>,
    ) -> Result<(), WindowThreadError> {
        if let Some(r) = suggested {
            unsafe {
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
            .map_err(WindowThreadError::DpiRect)?;
        }
        let monitor = Monitor::for_window(hwnd).map_err(|_| WindowStateError::MonitorInfo)?;
        if let Err(error) = self.monitor.check_moved(&monitor) {
            tracing::error!(target: "platform", "monitor refresh rate: {error}");
        }
        self.record_sample(hwnd, &monitor)
    }

    fn on_display_changed(&self, hwnd: HWND) -> Result<(), WindowThreadError> {
        let monitor = Monitor::for_window(hwnd).map_err(|_| WindowStateError::MonitorInfo)?;
        if let Err(error) = self.monitor.mode_changed(&monitor) {
            tracing::error!(target: "platform", "monitor refresh rate: {error}");
        }
        self.record_sample(hwnd, &monitor)
    }

    fn drain(&self, hwnd: HWND) -> Result<(), WindowThreadError> {
        loop {
            let next = self.commands.borrow_mut().try_recv();
            match next {
                Ok(command) => self.execute(hwnd, command)?,
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => return Err(WindowThreadError::CommandsClosed),
            }
        }
    }

    fn execute(&self, hwnd: HWND, command: Command) -> Result<(), WindowThreadError> {
        match command {
            Command::SetFullscreen(on) => {
                if crate::window::is_fullscreen(hwnd) == on {
                    return Ok(());
                }
                self.set_fullscreen(hwnd, on)
                    .map_err(|source| WindowThreadError::Fullscreen { on, source })
            }
            Command::ToggleFullscreen => {
                let on = !crate::window::is_fullscreen(hwnd);
                self.set_fullscreen(hwnd, on)
                    .map_err(|source| WindowThreadError::Fullscreen { on, source })
            }
            Command::SetCursor(shape) => {
                self.cursor.set(shape);
                crate::input::set_cursor(shape)
                    .map_err(|source| WindowThreadError::Cursor { shape, source })
            }
            Command::SetIdleInhibit(level) => {
                let flags = match level {
                    IdleInhibitLevel::None => ES_CONTINUOUS,
                    IdleInhibitLevel::System => ES_CONTINUOUS | ES_SYSTEM_REQUIRED,
                    IdleInhibitLevel::Display => {
                        ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
                    }
                };
                if unsafe { SetThreadExecutionState(flags) } == EXECUTION_STATE_REFUSED {
                    return Err(WindowThreadError::IdleInhibit);
                }
                Ok(())
            }
            Command::SetCaptionColor(color) => {
                set_caption_color(hwnd, color).map_err(WindowThreadError::CaptionColor)
            }
            Command::OpenMenu { handle, pending } => {
                Ok(crate::menu::open(self, hwnd, handle, pending)?)
            }
            Command::EndMenu(ended) => Ok(crate::menu::end(self, ended)?),
            Command::Destroy => unsafe { DestroyWindow(hwnd) }.map_err(|e| {
                unsafe { PostQuitMessage(0) };
                WindowThreadError::Destroy(e)
            }),
        }
    }

    /// Enter: record the windowed placement (maximized state included),
    /// un-minimize, restore if maximized, drop the frame, cover the monitor.
    /// Leave: restore the frame, then the saved placement, which re-maximizes
    /// a window that was maximized.
    fn set_fullscreen(&self, hwnd: HWND, on: bool) -> windows::core::Result<()> {
        let frame = isize::try_from((WS_CAPTION | WS_THICKFRAME).0)
            .map_err(|_| windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG))?;
        if on {
            let mut placement = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            unsafe { GetWindowPlacement(hwnd, &raw mut placement) }?;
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
            set_style(hwnd, style & !frame)?;
            let m = Monitor::for_window(hwnd)?.monitor_rect();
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
        set_style(hwnd, style | frame)?;
        let Some(placement) = self.placement.take() else {
            return Ok(());
        };
        unsafe { SetWindowPlacement(hwnd, &raw const placement) }
    }
}

fn set_style(hwnd: HWND, style: isize) -> windows::core::Result<()> {
    if unsafe { SetWindowLongPtrW(hwnd, GWL_STYLE, style) } == 0 {
        return Err(windows::core::Error::from_thread());
    }
    Ok(())
}

fn set_caption_color(hwnd: HWND, color: Rgb) -> windows::core::Result<()> {
    let [_, r, g, b] = color.packed().to_be_bytes();
    let colorref = COLORREF(u32::from_be_bytes([0, b, g, r]));
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            std::ptr::from_ref(&colorref).cast(),
            size_of::<COLORREF>() as u32,
        )
    }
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
    unsafe {
        GetDpiForMonitor(
            monitor.handle(),
            MDT_EFFECTIVE_DPI,
            &raw mut dpi,
            &raw mut dpi_y,
        )
    }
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
            &raw mut outer,
            WS_OVERLAPPEDWINDOW,
            false,
            WINDOW_EX_STYLE(0),
            dpi,
        )
    }
    .map_err(|e| PlatformInitError::backend("AdjustWindowRectExForDpi", e))?;
    let w = outer.right - outer.left;
    let h = outer.bottom - outer.top;
    let (left, top) = boot.position().map_or_else(
        || {
            (
                work.left + (work.right - work.left - w) / 2,
                work.top + (work.bottom - work.top - h) / 2,
            )
        },
        |p| (work.left + p.x, work.top + p.y),
    );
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
    if unsafe { RegisterClassExW(&raw const wc) } == 0 {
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
    router: Arc<Router>,
    playback: CoordinatorHandle,
    display: DisplayRefresh,
    ready: oneshot::Sender<Result<isize, PlatformInitError>>,
    commands: mpsc::UnboundedReceiver<Command>,
    published: watch::Sender<Option<Sample>>,
) -> Result<(), WindowThreadError> {
    let state = Box::new(WindowThreadState {
        router,
        playback,
        pointer: RefCell::new(PointerFocus::new()),
        cursor: Cell::new(CursorShape::Pointer),
        leave_tracked: Cell::new(false),
        commands: RefCell::new(commands),
        published,
        monitor: DisplayMonitor::new(display),
        minimized: Cell::new(false),
        placement: Cell::new(None),
        menu: MenuState::new(),
    });
    let hwnd = match create_window(boot, &state) {
        Ok(hwnd) => hwnd,
        Err(e) => {
            if let Err(Err(e)) = ready.send(Err(e)) {
                state
                    .playback
                    .shutdown()
                    .fail(PlatformError::new("Windows host window", e));
            }
            return Ok(());
        }
    };
    let show = if boot.maximized() {
        SW_SHOWMAXIMIZED
    } else {
        SW_SHOWNORMAL
    };
    let _ = unsafe { ShowWindow(hwnd, show) };
    match Monitor::for_window(hwnd) {
        Ok(monitor) => {
            if let Err(error) = state.monitor.check_moved(&monitor) {
                tracing::error!(target: "platform", "monitor refresh rate: {error}");
            }
            if let Err(e) = state.record_sample(hwnd, &monitor) {
                state.fail(e);
            }
        }
        Err(_) => state.fail(WindowStateError::MonitorInfo.into()),
    }
    if ready.send(Ok(hwnd.0 as isize)).is_err() {
        unsafe { DestroyWindow(hwnd) }.map_err(WindowThreadError::Destroy)?;
    }

    let mut m = MSG::default();
    loop {
        match unsafe { GetMessageW(&raw mut m, None, 0, 0) }.0 {
            GET_MESSAGE_QUIT => break,
            GET_MESSAGE_FAILED => {
                state.fail(WindowThreadError::MessageLoop(
                    windows::core::Error::from_thread(),
                ));
                break;
            }
            _ => unsafe {
                let _ = TranslateMessage(&raw const m);
                DispatchMessageW(&raw const m);
            },
        }
    }
    unsafe { GetModuleHandleW(None) }
        .and_then(|hinst| unsafe { UnregisterClassW(CLASS_NAME, Some(hinst.into())) })
        .map_err(WindowThreadError::ClassRelease)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let Some(create) = (unsafe { (lp.0 as *const CREATESTRUCTW).as_ref() }) else {
                return CREATION_REFUSED;
            };
            let state = create.lpCreateParams as isize;
            unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, state) };
            if unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } != state {
                return CREATION_REFUSED;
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
            if let Err(e) = state.drain(hwnd) {
                state.fail(e);
            }
            return PROCESSED;
        }
        WM_CLOSE => {
            state.playback.shutdown().request();
            return PROCESSED;
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            return PROCESSED;
        }
        WM_SIZE if wp.0 == SIZE_MINIMIZED as usize => {
            state.on_minimized();
            return PROCESSED;
        }
        WM_SIZE => {
            if let Err(e) = state.on_resized(hwnd) {
                state.fail(e);
            }
            return PROCESSED;
        }
        WM_MOVE => {
            if let Err(e) = state.on_moved(hwnd) {
                state.fail(e);
            }
            return PROCESSED;
        }
        WM_STYLECHANGED => {
            if let Err(e) = state.on_style_changed(hwnd) {
                state.fail(e);
            }
            return PROCESSED;
        }
        WM_DISPLAYCHANGE => {
            if let Err(e) = state.on_display_changed(hwnd) {
                state.fail(e);
            }
            return PROCESSED;
        }
        WM_DPICHANGED => {
            let suggested = unsafe { (lp.0 as *const RECT).as_ref() };
            if let Err(e) = state.on_dpi_changed(hwnd, suggested) {
                state.fail(e);
            }
            return PROCESSED;
        }
        _ => {}
    }
    if let Some(handled) = crate::input::on_message(state, hwnd, msg, wp, lp) {
        return handled;
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}
