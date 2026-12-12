#![allow(non_snake_case)]

use std::ffi::{OsStr, c_int, c_void};
use std::os::windows::ffi::OsStrExt;

use cef::rc::Rc;
use cef::rc::RcImpl;
use cef::sys::{_cef_task_t, cef_base_ref_counted_t};
use cef::{ImplTask, Task, ThreadId, WrapTask, post_task};
use windows::Win32::Foundation::{COLORREF, GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::Graphics::Dwm::{DWMWA_CAPTION_COLOR, DwmSetWindowAttribute};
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

use jfn_platform_abi::{
    DisplayBackend, LocalBoxFuture, PaintFrame, Platform, Presented, Visibility, VisibilityCommit,
    WindowDecorations,
};

use crate::host_window::{Command, HostWindow};
use crate::platform::{win_clamp_window_geometry, win_early_init};

fn win_pump() {}

/// Applies an execution state on the CEF UI thread, which keeps it for the
/// life of the thread.
struct ExecutionStateTask {
    flags: EXECUTION_STATE,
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
        unsafe { SetThreadExecutionState(self.flags) };
    }

    fn get_raw(&self) -> *mut _cef_task_t {
        self.cef.cast()
    }
}

/// Tint the DWM titlebar so it matches the current theme color.
/// rgb is 0x00RRGGBB; DWMWA_CAPTION_COLOR wants 0x00BBGGRR (COLORREF).
fn win_set_theme_color(window: &HostWindow, rgb: u32) {
    let Ok(hwnd) = window.hwnd() else {
        return;
    };
    let r = (rgb >> 16) & 0xFF;
    let g = (rgb >> 8) & 0xFF;
    let b = rgb & 0xFF;
    let colorref = COLORREF(r | (g << 8) | (b << 16));
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            std::ptr::from_ref(&colorref).cast(),
            size_of::<COLORREF>() as u32,
        )
    };
}

/// Map IdleInhibitLevel (None=0, System=1, Display=2) to execution-state
/// flags and post the call onto TID_UI so it lives on a stable thread.
fn win_set_idle_inhibit(level: c_int) {
    let mut flags = ES_CONTINUOUS;
    match level {
        2 => flags |= ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED,
        1 => flags |= ES_SYSTEM_REQUIRED,
        _ => {}
    }
    let mut task = Task::new(ExecutionStateTask {
        flags,
        cef: std::ptr::null_mut(),
    });
    let _ = post_task(ThreadId::UI, Some(&mut task));
}

/// The `CF_UNICODETEXT` on the already-open clipboard; `None` when it holds
/// none, or the handle could not be locked.
unsafe fn win_clipboard_text() -> Option<String> {
    unsafe {
        IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT.0)).ok()?;
        let handle = GetClipboardData(u32::from(CF_UNICODETEXT.0)).ok()?;
        let mem = HGLOBAL(handle.0);
        // The block's own size bounds the read; a block missing its
        // terminator cannot run the read past its end.
        let units = GlobalSize(mem) / std::mem::size_of::<u16>();
        let data = GlobalLock(mem).cast::<u16>();
        if data.is_null() {
            return None;
        }
        let wide = std::slice::from_raw_parts(data, units);
        let end = wide.iter().position(|&c| c == 0).unwrap_or(units);
        let text = String::from_utf16_lossy(&wide[..end]);
        let _ = GlobalUnlock(mem);
        Some(text)
    }
}

/// Hands the OS a `GMEM_MOVEABLE` copy of `text` as `CF_UNICODETEXT` on the
/// already-open, already-emptied clipboard. `false` leaves the clipboard
/// holding nothing this call put there, and the block freed.
unsafe fn win_clipboard_offer(text: &str) -> bool {
    let wide: Vec<u16> = OsStr::new(text)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let bytes = std::mem::size_of_val(wide.as_slice());
    unsafe {
        let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, bytes) else {
            return false;
        };
        let dst = GlobalLock(mem).cast::<u16>();
        if dst.is_null() {
            let _ = GlobalFree(Some(mem));
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
        let _ = GlobalUnlock(mem);
        // Ownership of the block passes to the OS only once SetClipboardData
        // succeeds; a failure leaves it ours to free.
        if SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(mem.0))).is_err() {
            let _ = GlobalFree(Some(mem));
            return false;
        }
        true
    }
}

/// `None` when the clipboard holds no `CF_UNICODETEXT`, or it could not be
/// opened.
fn win_clipboard_read_text_async(on_done: OnText) {
    let mut text: Option<String> = None;
    unsafe {
        if OpenClipboard(None).is_ok() {
            text = win_clipboard_text();
            let _ = CloseClipboard();
        }
    }
    on_done(text.as_deref());
}

/// Places `text` on the clipboard as `CF_UNICODETEXT`. A hand-off the OS
/// refused puts back the text the clipboard held, which the emptying required
/// to take ownership had just removed.
/// `owner` is the host window: `EmptyClipboard` hands clipboard ownership to
/// the window `OpenClipboard` named, and `SetClipboardData` fails when that
/// owner is null.
fn win_clipboard_write_text(owner: Option<windows::Win32::Foundation::HWND>, text: &str) {
    unsafe {
        if OpenClipboard(owner).is_err() {
            return;
        }
        let previous = win_clipboard_text();
        if EmptyClipboard().is_ok()
            && !win_clipboard_offer(text)
            && let Some(previous) = previous.as_deref()
        {
            let _ = win_clipboard_offer(previous);
        }
        let _ = CloseClipboard();
    }
}

/// Open an external URL via `ShellExecuteExW(open)`; a failure is logged.
fn win_open_external_url(url: &str) {
    if url.is_empty() {
        return;
    }
    let wurl: Vec<u16> = OsStr::new(url)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        lpVerb: w!("open"),
        lpFile: PCWSTR::from_raw(wurl.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
        tracing::error!(target: "platform", "ShellExecuteExW(open): {e}");
    }
}

use jfn_platform_abi::{
    IdleInhibitLevel, MenuDelivery, MenuKind, OnText, PlacedGeometry, SurfaceHandle,
    WindowGeometry, WindowPlacement, WindowPos,
};

/// SMTC-backed [`jfn_platform_abi::MediaSink`], bound to the host window.
impl jfn_platform_abi::MediaSink for HostWindow {
    fn start(&self, _instance: &jfn_platform_abi::Instance) {
        let hwnd = match self.hwnd() {
            Ok(hwnd) => hwnd,
            Err(e) => {
                tracing::error!(target: "Media", "[SMTC] {e}; SMTC not started");
                return;
            }
        };
        jfn_windows_sink::jfn_windows_sink_start_for(hwnd.0 as isize);
    }

    fn stop(&self) -> std::thread::Result<()> {
        jfn_windows_sink::jfn_windows_sink_stop()
    }
}

pub struct WindowsPlatform {
    /// The app's top-level window; every window-facing trait object this
    /// platform hands out borrows it.
    window: HostWindow,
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

    fn early_init(&self) {
        win_early_init();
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
            crate::render::init(hwnd, gpu)?;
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
            self.window.stop_notifier();
            crate::render::cleanup();
            Ok(())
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

    fn alloc_surface(
        &self,
        initial: Visibility,
        _placement: jfn_platform_abi::SurfacePlacement,
    ) -> SurfaceHandle {
        let s = crate::render::alloc();
        // Applied before the call returns; there is no acknowledgement to
        // wait for.
        let _applied = crate::render::set_visibility(s, initial);
        s
    }

    fn free_surface(&self, s: SurfaceHandle) -> Result<(), jfn_platform_abi::DetachError> {
        crate::render::free(s);
        Ok(())
    }

    fn surface_present<'a>(
        &self,
        s: SurfaceHandle,
        frame: PaintFrame<'a>,
    ) -> Result<Presented, PaintFrame<'a>> {
        crate::render::present(s, crate::render::Part::Content, frame)
    }

    fn surface_resize(&self, s: SurfaceHandle, size: jfn_platform_abi::SurfaceSize) {
        crate::render::resize(s, size);
    }

    fn surface_window_target(&self, s: SurfaceHandle) -> Option<jfn_platform_abi::WindowTarget> {
        crate::render::window_target(s)
    }

    fn set_surface_visibility(&self, s: SurfaceHandle, visibility: Visibility) -> VisibilityCommit {
        crate::render::set_visibility(s, visibility)
    }

    fn apply_stack(&self, ordered: &[SurfaceHandle]) -> Result<(), jfn_platform_abi::StackError> {
        crate::render::apply_stack(ordered)
            .map_err(|e| jfn_platform_abi::StackError::new("Windows restack AddVisual", e))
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

    fn set_fullscreen(&self, v: bool) {
        if self.window.post(Command::SetFullscreen(v)).is_err() {
            tracing::error!(target: "platform", "set_fullscreen({v}): no window thread");
        }
    }

    fn toggle_fullscreen(&self) {
        if self.window.post(Command::ToggleFullscreen).is_err() {
            tracing::error!(target: "platform", "toggle_fullscreen: no window thread");
        }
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

    fn display_scale(&self, at: Option<WindowPos>) -> jfn_platform_abi::Scale {
        crate::scale::display_scale(at)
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

    fn pump(&self) {
        win_pump();
    }

    fn set_cursor(&self, shape: jfn_platform_abi::cursor::CursorShape) {
        if self.window.post(Command::SetCursor(shape)).is_err() {
            tracing::debug!(target: "platform", "cursor {shape:?}: no window thread");
        }
    }

    fn set_idle_inhibit(&self, level: IdleInhibitLevel) {
        win_set_idle_inhibit(level as c_int);
    }

    fn set_theme_color(&self, rgb: u32) {
        win_set_theme_color(&self.window, rgb);
    }

    fn clipboard_read_text_async(&self, on_done: OnText) {
        win_clipboard_read_text_async(on_done);
    }

    fn clipboard_write_text(&self, text: &str) {
        win_clipboard_write_text(self.window.hwnd().ok(), text);
    }

    fn open_external_url(&self, url: &str) {
        win_open_external_url(url);
    }

    fn open_path(&self, path: &std::path::Path) {
        let native: String = path
            .to_string_lossy()
            .chars()
            .map(|c| if c == '/' { '\\' } else { c })
            .collect();
        let _ = std::process::Command::new("explorer").arg(native).spawn();
    }

    fn install_shutdown_handler(&self, rt: &tokio::runtime::Handle, on_shutdown: fn()) {
        crate::process::install_shutdown(rt, on_shutdown);
    }
}

pub fn make_windows_platform() -> Box<dyn Platform> {
    Box::new(WindowsPlatform {
        window: HostWindow::new(),
    })
}
