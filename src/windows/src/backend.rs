#![allow(non_snake_case)]

use std::ffi::{OsStr, c_int, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use cef::rc::Rc;
use cef::rc::RcImpl;
use cef::sys::{_cef_task_t, cef_base_ref_counted_t};
use cef::{ImplTask, Task, ThreadId, WrapTask, post_task};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, EXECUTION_STATE,
    SetThreadExecutionState,
};
use windows::Win32::UI::Shell::{SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{PCWSTR, w};

use parking_lot::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use jfn_platform_abi::{
    DetachError, DisplayBackend, LocalBoxFuture, PaintFrame, Platform, PlatformError,
    PlatformInitError, Presented, Visibility, VisibilityCommit, WindowDecorations,
};

use jfn_playback::Shutdown;
use jfn_playback::sink_core::RunningSink;

use crate::host_window::{Command, HostWindow};
use crate::platform::win_clamp_window_geometry;

const CEF_REFUSED: c_int = 0;
const EXECUTION_STATE_REFUSED: EXECUTION_STATE = EXECUTION_STATE(0);

fn win_pump() {}

/// Applies an execution state on the CEF UI thread, which keeps it for the
/// life of the thread.
struct ExecutionStateTask {
    flags: EXECUTION_STATE,
    refusals: UnboundedSender<DetachError>,
    shutdown: Shutdown,
    /// The CEF object this task lives inside; null until `wrap_rc`.
    cef: *mut RcImpl<_cef_task_t, Self>,
}

impl WrapTask for ExecutionStateTask {
    fn wrap_rc(&mut self, object: *mut RcImpl<_cef_task_t, Self>) {
        self.cef = object;
    }
}

impl Clone for ExecutionStateTask {
    fn clone(&self) -> Self {
        // SAFETY: the clone is a new owner of the CEF object, so it takes a
        // reference that CEF's release of the clone gives back.
        unsafe { self.as_base().add_ref() };
        Self {
            flags: self.flags,
            refusals: self.refusals.clone(),
            shutdown: self.shutdown.clone(),
            cef: self.cef,
        }
    }
}

impl Rc for ExecutionStateTask {
    fn as_base(&self) -> &cef_base_ref_counted_t {
        // SAFETY: `wrap_rc` set the pointer to the live `RcImpl` that owns
        // this task, and `_cef_task_t` is a `#[repr(C)]` struct whose first
        // field is its `cef_base_ref_counted_t`.
        unsafe { &*(&raw const (*self.cef).cef_object).cast::<cef_base_ref_counted_t>() }
    }
}

impl ImplTask for ExecutionStateTask {
    fn execute(&self) {
        if unsafe { SetThreadExecutionState(self.flags) } != EXECUTION_STATE_REFUSED {
            return;
        }
        let refusal = DetachError::new("idle inhibit", "Windows refused the execution state");
        if let Err(unreceived) = self.refusals.send(refusal) {
            tracing::error!(target: "platform", "{}", unreceived.0);
            std::process::exit(1);
        }
        self.shutdown.request();
    }

    fn get_raw(&self) -> *mut _cef_task_t {
        self.cef.cast()
    }
}

fn win_set_idle_inhibit(
    level: IdleInhibitLevel,
    refusals: UnboundedSender<DetachError>,
    shutdown: Shutdown,
) -> Result<(), PlatformError> {
    let flags = match level {
        IdleInhibitLevel::None => ES_CONTINUOUS,
        IdleInhibitLevel::System => ES_CONTINUOUS | ES_SYSTEM_REQUIRED,
        IdleInhibitLevel::Display => ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED,
    };
    let mut task = Task::new(ExecutionStateTask {
        flags,
        refusals,
        shutdown,
        cef: std::ptr::null_mut(),
    });
    if post_task(ThreadId::UI, Some(&mut task)) == CEF_REFUSED {
        return Err(PlatformError::new(
            "idle inhibit",
            "CEF refused the execution-state task",
        ));
    }
    Ok(())
}

/// The `CF_UNICODETEXT` on the already-open clipboard; `None` when it holds
/// none.
unsafe fn win_clipboard_text() -> windows::core::Result<Option<String>> {
    unsafe {
        if IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT.0)).is_err() {
            return Ok(None);
        }
        let handle = GetClipboardData(u32::from(CF_UNICODETEXT.0))?;
        let mem = HGLOBAL(handle.0);
        // The block's own size bounds the read; a block missing its
        // terminator cannot run the read past its end.
        let size = GlobalSize(mem);
        if size == 0 {
            return Err(windows::core::Error::from_thread());
        }
        let units = size / std::mem::size_of::<u16>();
        let data = GlobalLock(mem).cast::<u16>();
        if data.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        let wide = std::slice::from_raw_parts(data, units);
        let end = wide.iter().position(|&c| c == 0).unwrap_or(units);
        let text = String::from_utf16(&wide[..end]);
        GlobalUnlock(mem).or_else(|e| e.code().ok())?;
        Ok(Some(text?))
    }
}

/// Hands the OS a `GMEM_MOVEABLE` copy of `text` as `CF_UNICODETEXT` on the
/// already-open, already-emptied clipboard. A failure leaves the clipboard
/// holding nothing this call put there, and the block freed.
unsafe fn win_clipboard_offer(text: &str) -> windows::core::Result<()> {
    let wide: Vec<u16> = OsStr::new(text)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let bytes = std::mem::size_of_val(wide.as_slice());
    unsafe {
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes)?;
        let dst = GlobalLock(mem).cast::<u16>();
        if dst.is_null() {
            let locked = windows::core::Error::from_thread();
            if GlobalFree(Some(mem)).is_ok() {
                tracing::error!("GlobalFree: {}", windows::core::Error::from_thread());
            }
            return Err(locked);
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
        let unlocked = GlobalUnlock(mem).or_else(|e| e.code().ok());
        // Ownership of the block passes to the OS only once SetClipboardData
        // succeeds; a failure leaves it ours to free.
        let offered = unlocked.and_then(|()| {
            SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(mem.0))).map(|_| ())
        });
        if offered.is_err() && GlobalFree(Some(mem)).is_ok() {
            tracing::error!("GlobalFree: {}", windows::core::Error::from_thread());
        }
        offered
    }
}

fn win_clipboard_read_text_async(on_done: OnText) -> windows::core::Result<()> {
    let text = unsafe {
        OpenClipboard(None)?;
        let text = win_clipboard_text();
        let closed = CloseClipboard().inspect_err(|e| tracing::error!("CloseClipboard: {e}"));
        let text = text?;
        closed?;
        text
    };
    on_done(text.as_deref());
    Ok(())
}

/// Places `text` on the clipboard as `CF_UNICODETEXT`. A hand-off the OS
/// refused puts back the text the clipboard held, which the emptying required
/// to take ownership had just removed.
/// `owner` is the host window: `EmptyClipboard` hands clipboard ownership to
/// the window `OpenClipboard` named, and `SetClipboardData` fails when that
/// owner is null.
fn win_clipboard_write_text(owner: HWND, text: &str) -> windows::core::Result<()> {
    unsafe {
        OpenClipboard(Some(owner))?;
        let replaced = win_clipboard_replace(text);
        let closed = CloseClipboard().inspect_err(|e| tracing::error!("CloseClipboard: {e}"));
        replaced.and(closed)
    }
}

unsafe fn win_clipboard_replace(text: &str) -> windows::core::Result<()> {
    unsafe {
        let previous = win_clipboard_text()?;
        EmptyClipboard()?;
        let offered = win_clipboard_offer(text);
        if let Err(refused) = &offered
            && let Some(previous) = previous.as_deref()
        {
            win_clipboard_offer(previous).map_err(|e| {
                windows::core::Error::new(
                    e.code(),
                    format!("{refused}; the clipboard's text was not put back: {e}"),
                )
            })?;
        }
        offered
    }
}

fn win_shell_open(target: &OsStr) -> windows::core::Result<()> {
    let target: Vec<u16> = target.encode_wide().chain(std::iter::once(0)).collect();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        lpVerb: w!("open"),
        lpFile: PCWSTR::from_raw(target.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }
}

use jfn_platform_abi::{
    IdleInhibitLevel, MenuDelivery, MenuKind, OnText, PlacedGeometry, SurfaceHandle,
    WindowGeometry, WindowPlacement, WindowPos,
};

/// SMTC-backed [`jfn_platform_abi::MediaSink`], bound to the host window.
impl jfn_platform_abi::MediaSink for HostWindow {
    fn start(&self, _instance: &jfn_platform_abi::Instance) -> Result<(), PlatformError> {
        let hwnd = self
            .hwnd()
            .map_err(|e| PlatformError::new("media session", e))?;
        let started = crate::sink::start(hwnd.0 as isize, self.playback().clone())?;
        *self.sink.lock() = Some(started);
        Ok(())
    }

    fn stop(&self) -> Result<(), PlatformError> {
        let running = self.sink.lock().take();
        running.map_or(Ok(()), RunningSink::stop)
    }
}

pub struct WindowsPlatform {
    /// The app's top-level window; every window-facing trait object this
    /// platform hands out borrows it.
    window: HostWindow,
    main_thread: jfn_platform_abi::MainThreadPark,
    refusals: (
        UnboundedSender<DetachError>,
        Mutex<UnboundedReceiver<DetachError>>,
    ),
}

impl Platform for WindowsPlatform {
    fn display(&self) -> DisplayBackend {
        DisplayBackend::Windows
    }

    fn cef_init_precedes_mpv_window(&self) -> bool {
        true
    }

    fn default_window_decorations(&self) -> WindowDecorations {
        WindowDecorations::ServerThemed
    }

    fn early_init(&self) -> Result<(), PlatformInitError> {
        Ok(())
    }

    fn init<'a>(
        &'a self,
        _access: &'a jfn_platform_abi::LifecycleAccess,
        rt: &'a tokio::runtime::Handle,
        gpu: std::sync::Arc<jfn_gpu_paint::Surfaces>,
        _mpv: *mut c_void,
    ) -> LocalBoxFuture<'a, Result<(), jfn_platform_abi::PlatformInitError>> {
        Box::pin(async move {
            use jfn_platform_abi::PlatformInitError as Error;
            let hwnd = self
                .window
                .hwnd()
                .map_err(|e| Error::backend("Windows host window", e))?;
            self.window.renderer.init(hwnd, gpu)?;
            self.window
                .start_notifier(rt)
                .map_err(|e| Error::backend("Windows window notifier", e))?;
            tracing::info!("Windows DirectComposition compositor initialized");
            Ok(())
        })
    }

    fn cleanup<'a>(
        &'a self,
        _access: &'a jfn_platform_abi::LifecycleAccess,
    ) -> LocalBoxFuture<'a, Result<(), jfn_platform_abi::DetachError>> {
        Box::pin(async {
            let caption = self.window.stop_caption().await;
            self.window.stop_notifier();
            let composition = self.window.renderer.cleanup();
            let mut refusals = self.refusals.1.lock();
            let refused = std::iter::from_fn(|| refusals.try_recv().ok().map(Err));
            DetachError::first([caption, composition].into_iter().chain(refused))
        })
    }

    // mpv has terminated, so its VO child is gone; the host window goes last
    fn post_window_cleanup(
        &self,
        _access: &jfn_platform_abi::LifecycleAccess,
    ) -> Result<(), jfn_platform_abi::HostReleaseError> {
        self.window.destroy()
    }

    fn window_decoration_options(&self) -> jfn_platform_abi::DecorationOptions {
        jfn_platform_abi::DecorationOptions::all()
    }

    // the decorations setting has no effect here
    fn window_decorations_supported(&self) -> bool {
        false
    }

    // DWM draws the titlebar; the app draws none
    fn effective_decorations(&self) -> jfn_platform_abi::EffectiveDecorations {
        jfn_platform_abi::EffectiveDecorations::ServerSide
    }

    // CEF runs hardware-accelerated on Windows
    fn shared_texture_supported(&self) -> bool {
        true
    }

    // the shared-texture answer is fixed; nothing revises it
    fn set_shared_texture_unsupported(&self) {}

    // the clipboard is not readable by another app without focus
    fn web_paste_reads_clipboard(&self) -> bool {
        true
    }

    fn alloc_web_overlay(&self) -> Result<SurfaceHandle, jfn_platform_abi::AllocError> {
        self.window.renderer.alloc(jfn_platform_abi::Overlay::Web)
    }

    fn alloc_shell_overlay(&self) -> Result<SurfaceHandle, jfn_platform_abi::AllocError> {
        self.window.renderer.alloc(jfn_platform_abi::Overlay::Shell)
    }

    fn free_surface(&self, s: SurfaceHandle) -> Result<(), jfn_platform_abi::DetachError> {
        self.window.renderer.free(s)
    }

    fn surface_present<'a>(
        &self,
        s: SurfaceHandle,
        frame: PaintFrame<'a>,
    ) -> Result<Presented, PaintFrame<'a>> {
        self.window
            .renderer
            .present(s, crate::render::Part::Content, frame)
    }

    fn surface_resize(&self, s: SurfaceHandle, size: jfn_platform_abi::SurfaceSize) {
        self.window.renderer.resize(s, size);
    }

    fn surface_window_target(&self, s: SurfaceHandle) -> Option<jfn_platform_abi::WindowTarget> {
        self.window.renderer.window_target(s)
    }

    fn set_surface_visibility(&self, s: SurfaceHandle, visibility: Visibility) -> VisibilityCommit {
        self.window.renderer.set_visibility(s, visibility)
    }

    fn menu_delivery(&self, kind: MenuKind) -> MenuDelivery<'_> {
        match kind {
            MenuKind::ContextMenu => MenuDelivery::Host(&self.window),
            // CEF dismisses the OSR <select> popup within milliseconds of
            // OnPopupShow, before painting it, so a composited popup never
            // shows; the page menu sets the <select> directly
            MenuKind::Dropdown => MenuDelivery::Page,
        }
    }

    fn osr_popup_surface(&self) -> &dyn jfn_platform_abi::OsrPopupSurface {
        &self.window
    }

    fn mpv_host(&self) -> &dyn jfn_platform_abi::MpvHost {
        &self.window
    }

    fn media_session(&self) -> &dyn jfn_platform_abi::MediaSink {
        &self.window
    }

    fn cef_paths(&self) -> std::io::Result<jfn_platform_abi::CefPaths> {
        let exe = std::env::current_exe().and_then(std::fs::canonicalize)?;
        let dir = exe
            .parent()
            .ok_or_else(|| std::io::Error::other("the executable path has no parent"))?
            .to_path_buf();
        Ok(jfn_platform_abi::CefPaths {
            browser_subprocess_path: Some(exe),
            resources_dir_path: Some(dir.clone()),
            locales_dir_path: Some(dir.join("locales")),
            ..Default::default()
        })
    }

    fn set_fullscreen(&self, v: bool) -> Result<(), PlatformError> {
        self.window
            .post(Command::SetFullscreen(v))
            .map_err(|e| PlatformError::new("fullscreen", e))
    }

    fn toggle_fullscreen(&self) -> Result<(), PlatformError> {
        self.window
            .post(Command::ToggleFullscreen)
            .map_err(|e| PlatformError::new("fullscreen toggle", e))
    }

    // the window thread settles the size; nothing here gates a frame
    fn resize_gate(&self) -> Option<&dyn jfn_platform_abi::ResizeGate> {
        None
    }

    // DWM draws the titlebar
    fn titlebar_controls(&self) -> Option<&dyn jfn_platform_abi::TitlebarControls> {
        None
    }

    fn scale(&self) -> Result<jfn_platform_abi::Scale, jfn_platform_abi::WindowStateError> {
        self.window.scale()
    }

    fn display_scale(
        &self,
        at: Option<WindowPos>,
    ) -> Result<jfn_platform_abi::Scale, PlatformError> {
        crate::scale::display_scale(at).map_err(|e| PlatformError::new("system scale", e))
    }

    // the app creates the HWND; the Win32 sample of it is its live geometry
    fn window_owner(&self) -> jfn_platform_abi::WindowOwner<'_> {
        jfn_platform_abi::WindowOwner::App(&self.window)
    }

    fn window_position(
        &self,
    ) -> Result<Option<WindowPlacement>, jfn_platform_abi::WindowStateError> {
        Ok(Some(self.window.sample()?.placement))
    }

    fn clamp_window_geometry(
        &self,
        g: &WindowGeometry,
    ) -> Result<PlacedGeometry, jfn_platform_abi::geometry::ClampError> {
        win_clamp_window_geometry(g)
    }

    fn run_main_loop(&self) -> jfn_platform_abi::LocalBoxFuture<'_, ()> {
        Box::pin(self.main_thread.released())
    }

    fn wake_main_loop(&self) {
        self.main_thread.release();
    }

    fn pump(&self) {
        win_pump();
    }

    fn set_cursor(
        &self,
        shape: jfn_platform_abi::cursor::CursorShape,
    ) -> Result<(), PlatformError> {
        self.window
            .post(Command::SetCursor(shape))
            .map_err(|e| PlatformError::new("cursor", e))
    }

    fn set_idle_inhibit(&self, level: IdleInhibitLevel) -> Result<(), PlatformError> {
        win_set_idle_inhibit(
            level,
            self.refusals.0.clone(),
            self.window.playback().shutdown().clone(),
        )
    }

    fn follow_theme_color(
        &self,
        rt: &tokio::runtime::Handle,
        theme_color: tokio::sync::watch::Receiver<jfn_color::Rgb>,
    ) -> Result<(), PlatformError> {
        self.window
            .follow_theme_color(rt, theme_color)
            .map_err(|e| PlatformError::new("titlebar color", e))
    }

    fn clipboard_read_text_async(&self, on_done: OnText) -> Result<(), PlatformError> {
        win_clipboard_read_text_async(on_done).map_err(|e| PlatformError::new("clipboard read", e))
    }

    fn clipboard_write_text(&self, text: &str) -> Result<(), PlatformError> {
        let owner = self
            .window
            .hwnd()
            .map_err(|e| PlatformError::new("clipboard write", e))?;
        win_clipboard_write_text(owner, text).map_err(|e| PlatformError::new("clipboard write", e))
    }

    fn open_external_url(&self, url: &url::Url) -> Result<(), PlatformError> {
        win_shell_open(OsStr::new(url.as_str())).map_err(|e| PlatformError::new("open URL", e))
    }

    fn open_path(&self, path: &Path) -> Result<(), PlatformError> {
        let native: PathBuf = path.components().collect();
        win_shell_open(native.as_os_str()).map_err(|e| PlatformError::new("open path", e))
    }

    fn install_shutdown_handler(
        &self,
        rt: &tokio::runtime::Handle,
        on_shutdown: Box<dyn Fn() + Send + Sync>,
    ) -> std::io::Result<()> {
        crate::process::install_shutdown(rt, on_shutdown)
    }
}

pub fn make_windows_platform(
    playback: jfn_playback::CoordinatorHandle,
    router: std::sync::Arc<jfn_input::Router>,
) -> Box<dyn Platform> {
    let (refuse, refusals) = unbounded_channel();
    Box::new(WindowsPlatform {
        window: HostWindow::new(playback, router),
        main_thread: jfn_platform_abi::MainThreadPark::default(),
        refusals: (refuse, Mutex::new(refusals)),
    })
}
