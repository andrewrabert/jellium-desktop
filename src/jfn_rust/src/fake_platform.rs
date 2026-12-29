use std::ffi::c_void;
use std::path::Path;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use jfn_gpu_paint::{DisplayRefresh, Surfaces};
use jfn_platform_abi::cursor::CursorShape;
use jfn_platform_abi::geometry::ClampError;
use jfn_platform_abi::{
    Ack, AllocError, CefPaths, DecorationOptions, DefaultMpvHost, DetachError, DisplayBackend,
    EffectiveDecorations, HostReleaseError, IdleInhibitLevel, Instance, LifecycleAccess,
    LivePlatform, LocalBoxFuture, MediaSink, MenuDelivery, MenuKind, MpvCreatedWindow, MpvHost,
    PaintFrame, PlacedGeometry, Platform, PlatformError, PlatformInitError, PlatformLease,
    PreparedPlatform, Presented, ResizeGate, Scale, SurfaceHandle, SurfaceSize, TitlebarControls,
    Visibility, VisibilityCommit, WindowDecorations, WindowGeometry, WindowOwner, WindowPlacement,
    WindowPos, WindowSource, WindowState, WindowStateError, WindowTarget,
};

#[derive(Default)]
pub struct FakePlatform {
    target_queried: AtomicBool,
}

pub fn gpu() -> Arc<Surfaces> {
    let opened = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(Surfaces::open(
            #[cfg(target_os = "linux")]
            jfn_gpu_paint::DisplayServer::Wayland,
            DisplayRefresh::default(),
            |_| {},
        ));
    Arc::new(opened.unwrap())
}

pub fn lease(gpu: Arc<Surfaces>) -> PlatformLease {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let prepared = PreparedPlatform::claim(Box::new(FakePlatform::default())).unwrap();
    let initialized = rt.block_on(prepared.initialize(
        &LivePlatform::preparing(),
        rt.handle(),
        gpu,
        std::ptr::null_mut(),
        Box::new(|_| {}),
    ));
    initialized
        .map_err(|(error, _prepared)| error)
        .unwrap()
        .lease()
}

impl WindowSource for FakePlatform {
    fn window_state(&self) -> Result<WindowState, WindowStateError> {
        Err(WindowStateError::NoWindow)
    }
}

impl MpvCreatedWindow for FakePlatform {}

impl MediaSink for FakePlatform {
    fn start(&self, _instance: &Instance) -> Result<(), PlatformError> {
        Err(PlatformError::new("media session start", "fake platform"))
    }

    fn stop(&self) -> Result<(), PlatformError> {
        Err(PlatformError::new("media session stop", "fake platform"))
    }
}

impl Platform for FakePlatform {
    fn display(&self) -> DisplayBackend {
        DisplayBackend::Wayland
    }

    fn default_window_decorations(&self) -> WindowDecorations {
        WindowDecorations::Csd
    }

    fn window_decoration_options(&self) -> DecorationOptions {
        DecorationOptions::csd_only()
    }

    fn early_init(&self) -> Result<(), PlatformInitError> {
        Err(PlatformInitError::backend("early init", "fake platform"))
    }

    fn init<'a>(
        &'a self,
        _access: &'a LifecycleAccess,
        _rt: &'a tokio::runtime::Handle,
        _gpu: Arc<Surfaces>,
        _mpv: *mut c_void,
    ) -> LocalBoxFuture<'a, Result<(), PlatformInitError>> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn cleanup<'a>(
        &'a self,
        _access: &'a LifecycleAccess,
    ) -> LocalBoxFuture<'a, Result<(), DetachError>> {
        Box::pin(std::future::ready(Err(DetachError::new(
            "cleanup",
            "fake platform",
        ))))
    }

    fn post_window_cleanup(&self, _access: &LifecycleAccess) -> Result<(), HostReleaseError> {
        Err(HostReleaseError::new(
            "post-window cleanup",
            "fake platform",
        ))
    }

    fn alloc_web_overlay(&self) -> Result<SurfaceHandle, AllocError> {
        Err(AllocError::Uninitialized)
    }

    fn alloc_shell_overlay(&self) -> Result<SurfaceHandle, AllocError> {
        Err(AllocError::Uninitialized)
    }

    fn free_surface(&self, _s: SurfaceHandle) -> Result<(), DetachError> {
        Err(DetachError::new("surface release", "fake platform"))
    }

    fn surface_present<'a>(
        &self,
        _s: SurfaceHandle,
        frame: PaintFrame<'a>,
    ) -> Result<Presented, PaintFrame<'a>> {
        Err(frame)
    }

    fn surface_resize(&self, _s: SurfaceHandle, _size: SurfaceSize) {}

    fn surface_window_target(&self, _s: SurfaceHandle) -> Option<WindowTarget> {
        self.target_queried
            .swap(true, Ordering::Relaxed)
            .then_some(WindowTarget::Xcb {
                connection: NonNull::dangling(),
                window: 42,
                screen: 0,
                visual: 0,
            })
    }

    fn set_surface_visibility(
        &self,
        _s: SurfaceHandle,
        visibility: Visibility,
    ) -> VisibilityCommit {
        VisibilityCommit::issued(visibility, Ack::Immediate)
    }

    fn menu_delivery(&self, _kind: MenuKind) -> MenuDelivery<'_> {
        MenuDelivery::Page
    }

    fn mpv_host(&self) -> &dyn MpvHost {
        &DefaultMpvHost
    }

    fn media_session(&self) -> &dyn MediaSink {
        self
    }

    fn cef_paths(&self) -> std::io::Result<CefPaths> {
        Err(std::io::ErrorKind::Unsupported.into())
    }

    fn set_fullscreen(&self, _v: bool) -> Result<(), PlatformError> {
        Err(PlatformError::new("fullscreen", "fake platform"))
    }

    fn toggle_fullscreen(&self) -> Result<(), PlatformError> {
        Err(PlatformError::new("fullscreen", "fake platform"))
    }

    fn titlebar_controls(&self) -> Option<&dyn TitlebarControls> {
        None
    }

    fn resize_gate(&self) -> Option<&dyn ResizeGate> {
        None
    }

    fn scale(&self) -> Result<Scale, WindowStateError> {
        Err(WindowStateError::NoWindow)
    }

    fn display_scale(&self, _at: Option<WindowPos>) -> Result<Scale, PlatformError> {
        Err(PlatformError::new("display scale", "fake platform"))
    }

    fn window_position(&self) -> Result<Option<WindowPlacement>, WindowStateError> {
        Err(WindowStateError::NoWindow)
    }

    fn window_owner(&self) -> WindowOwner<'_> {
        WindowOwner::Mpv(self)
    }

    fn clamp_window_geometry(&self, _g: &WindowGeometry) -> Result<PlacedGeometry, ClampError> {
        Err(ClampError::Monitors)
    }

    fn pump(&self) {}

    fn run_main_loop(&self) -> LocalBoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }

    fn wake_main_loop(&self) {}

    fn set_cursor(&self, _shape: CursorShape) -> Result<(), PlatformError> {
        Err(PlatformError::new("cursor", "fake platform"))
    }

    fn set_idle_inhibit(&self, _level: IdleInhibitLevel) -> Result<(), PlatformError> {
        Err(PlatformError::new("idle inhibit", "fake platform"))
    }

    fn follow_theme_color(
        &self,
        _rt: &tokio::runtime::Handle,
        _theme_color: tokio::sync::watch::Receiver<jfn_color::Rgb>,
    ) -> Result<(), PlatformError> {
        Err(PlatformError::new("theme color", "fake platform"))
    }

    fn window_decorations_supported(&self) -> bool {
        false
    }

    fn effective_decorations(&self) -> EffectiveDecorations {
        EffectiveDecorations::ServerSide
    }

    fn shared_texture_supported(&self) -> bool {
        false
    }

    fn cef_init_precedes_mpv_window(&self) -> bool {
        false
    }

    fn set_shared_texture_unsupported(&self) {}

    fn clipboard_read_text_async(
        &self,
    ) -> Result<tokio::sync::oneshot::Receiver<Option<String>>, PlatformError> {
        Err(PlatformError::new("clipboard read", "fake platform"))
    }

    fn clipboard_write_text(&self, _text: &str) -> Result<(), PlatformError> {
        Err(PlatformError::new("clipboard write", "fake platform"))
    }

    fn web_paste_reads_clipboard(&self) -> bool {
        false
    }

    fn open_external_url(&self, _url: &url::Url) -> Result<(), PlatformError> {
        Err(PlatformError::new("open URL", "fake platform"))
    }

    fn open_path(&self, _path: &Path) -> Result<(), PlatformError> {
        Err(PlatformError::new("open path", "fake platform"))
    }
}
