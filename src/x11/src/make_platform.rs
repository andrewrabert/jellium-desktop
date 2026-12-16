//! X11 backend impl of [`jfn_platform_abi::Platform`].

#![allow(non_snake_case)]

use std::ffi::c_void;

use crate::registry::SurfaceId;
use crate::surface;

use jfn_platform_abi::LocalBoxFuture;
use jfn_platform_abi::cursor::CursorShape;
pub use jfn_platform_abi::{
    DisplayBackend, IdleInhibitLevel, JfnRect, OnText, PaintFrame, Platform, Presented, ResizeGate,
    SurfaceHandle, SurfaceSize, TitlebarControls, Visibility, VisibilityCommit, WindowDecorations,
    WindowGeometry, WindowOwner, WindowPos,
};

pub struct X11Platform {
    mpv_host: crate::mpv_host::X11MpvHost,
    /// The process's GPU device, handed over by [`Platform::init`]; every
    /// surface allocated after that presents with it.
    gpu: std::sync::OnceLock<std::sync::Arc<jfn_gpu_paint::Surfaces>>,
}

impl Platform for X11Platform {
    fn display(&self) -> DisplayBackend {
        DisplayBackend::X11
    }

    fn default_window_decorations(&self) -> WindowDecorations {
        jfn_linux_util::default_window_decorations()
    }

    fn resolve_window_decorations(
        &self,
        configured: Option<WindowDecorations>,
    ) -> WindowDecorations {
        match configured.unwrap_or_else(|| self.default_window_decorations()) {
            WindowDecorations::Csd => WindowDecorations::Server,
            other => other,
        }
    }

    // the paint tier resolves in the mpv host's prepare, before init
    fn early_init(&self) {}

    fn init<'a>(
        &'a self,
        _access: &'a jfn_platform_abi::LifecycleAccess,
        rt: &'a tokio::runtime::Handle,
        gpu: std::sync::Arc<jfn_gpu_paint::Surfaces>,
        _mpv: *mut c_void,
    ) -> LocalBoxFuture<'a, Result<(), jfn_platform_abi::PlatformInitError>> {
        Box::pin(async move {
            self.gpu.set(gpu).map_err(|_| {
                jfn_platform_abi::PlatformInitError::backend(
                    "X11 GPU device installation",
                    "already initialized",
                )
            })?;
            crate::lifecycle::init()?;
            jfn_linux_util::dbus::start(rt);
            Ok(())
        })
    }

    fn cleanup<'a>(
        &'a self,
        _access: &'a jfn_platform_abi::LifecycleAccess,
    ) -> LocalBoxFuture<'a, Result<(), jfn_platform_abi::DetachError>> {
        Box::pin(crate::lifecycle::cleanup())
    }

    // Runs after mpv_terminate_destroy: mpv's embedded window is gone, so the
    // top-level's connection can finally close.
    fn post_window_cleanup(
        &self,
        _access: &jfn_platform_abi::LifecycleAccess,
    ) -> Result<(), jfn_platform_abi::HostReleaseError> {
        crate::geometry::drop_toplevel_connection();
        Ok(())
    }

    fn alloc_web_overlay(&self) -> Result<SurfaceHandle, jfn_platform_abi::AllocError> {
        // Surfaces exist from platform init on; before it there is nothing to
        // present one with.
        let gpu = self.gpu.get().ok_or(jfn_platform_abi::AllocError)?;
        Ok(
            surface::alloc_surface(jfn_platform_abi::Overlay::Web, std::sync::Arc::clone(gpu))
                .to_handle(),
        )
    }

    fn alloc_shell_overlay(&self) -> Result<SurfaceHandle, jfn_platform_abi::AllocError> {
        let gpu = self.gpu.get().ok_or(jfn_platform_abi::AllocError)?;
        Ok(
            surface::alloc_surface(jfn_platform_abi::Overlay::Shell, std::sync::Arc::clone(gpu))
                .to_handle(),
        )
    }

    fn free_surface(&self, s: SurfaceHandle) -> Result<(), jfn_platform_abi::DetachError> {
        surface::free_surface(SurfaceId::from_handle(s))
    }

    fn surface_present<'a>(
        &self,
        s: SurfaceHandle,
        frame: PaintFrame<'a>,
    ) -> Result<Presented, PaintFrame<'a>> {
        surface::present(SurfaceId::from_handle(s), frame)
    }

    fn surface_resize(&self, s: SurfaceHandle, _size: SurfaceSize) {
        surface::surface_set_top_inset(SurfaceId::from_handle(s), 0);
    }

    fn surface_window_target(&self, s: SurfaceHandle) -> Option<jfn_platform_abi::WindowTarget> {
        surface::window_target(SurfaceId::from_handle(s))
    }

    fn on_surface_target_ready(&self, s: SurfaceHandle, ready: Box<dyn FnOnce() + Send>) {
        surface::on_target_ready(SurfaceId::from_handle(s), ready);
    }

    fn set_surface_visibility(&self, s: SurfaceHandle, visibility: Visibility) -> VisibilityCommit {
        surface::set_visibility(SurfaceId::from_handle(s), visibility)
    }

    fn menu_delivery(
        &self,
        kind: jfn_platform_abi::MenuKind,
    ) -> jfn_platform_abi::MenuDelivery<'_> {
        match kind {
            jfn_platform_abi::MenuKind::ContextMenu => {
                jfn_platform_abi::MenuDelivery::Host(&crate::menu::X11MenuHost)
            }
            jfn_platform_abi::MenuKind::Dropdown => jfn_platform_abi::MenuDelivery::Page,
        }
    }

    fn media_session(&self) -> &dyn jfn_platform_abi::MediaSink {
        &jfn_linux_util::mpris::MprisSink
    }

    fn mpv_host(&self) -> &dyn jfn_platform_abi::MpvHost {
        &self.mpv_host
    }

    fn cef_paths(&self) -> std::io::Result<jfn_platform_abi::CefPaths> {
        jfn_linux_util::cef_paths()
    }

    fn window_decorations_supported(&self) -> bool {
        true
    }

    fn window_decoration_options(&self) -> jfn_platform_abi::DecorationOptions {
        jfn_platform_abi::DecorationOptions::with_server(false)
    }

    fn resize_gate(&self) -> Option<&dyn ResizeGate> {
        Some(&crate::x11_state::X11_RESIZE_GATE)
    }

    // the window manager draws the titlebar
    fn titlebar_controls(&self) -> Option<&dyn TitlebarControls> {
        None
    }

    // the window manager draws the titlebar; the app draws none
    fn effective_decorations(&self) -> jfn_platform_abi::EffectiveDecorations {
        jfn_platform_abi::EffectiveDecorations::ServerSide
    }

    fn set_fullscreen(&self, fullscreen: bool) {
        // The app owns fullscreen: drive the toplevel's `_NET_WM_STATE` and
        // reconcile; WM-initiated flips flow back via the geometry thread.
        crate::geometry::set_parent_fullscreen(fullscreen);
    }

    fn toggle_fullscreen(&self) {
        let Some(parent) = crate::x11_state::published_parent() else {
            tracing::warn!(target: "Platform", "no published geometry; nothing to gate");
            return;
        };
        crate::geometry::set_parent_fullscreen(!parent.fullscreen);
    }

    fn scale(&self) -> Result<jfn_platform_abi::Scale, jfn_platform_abi::WindowStateError> {
        Ok(crate::scale::window_scale())
    }

    fn display_scale(&self, at: Option<WindowPos>) -> jfn_platform_abi::Scale {
        tracing::trace!(
            target: "x11::scale",
            "X11 DPI is per-server, so {at:?} names the scale X11 reports"
        );
        crate::scale::query_display_scale()
    }

    // the app creates the WM-managed window; mpv embeds into its child
    fn window_owner(&self) -> WindowOwner<'_> {
        WindowOwner::App(&crate::window_source::X11_WINDOW_SOURCE)
    }

    fn window_position(
        &self,
    ) -> Result<Option<jfn_platform_abi::WindowPlacement>, jfn_platform_abi::WindowStateError> {
        use jfn_platform_abi::WindowSource as _;
        crate::window_source::X11_WINDOW_SOURCE.window_placement()
    }

    /// X11 constrains only the size; position is left to the WM.
    fn clamp_window_geometry(
        &self,
        g: &WindowGeometry,
    ) -> Result<jfn_platform_abi::PlacedGeometry, jfn_platform_abi::geometry::ClampError> {
        Ok(crate::lifecycle::screen_bounds().map_or_else(
            || g.on_primary(),
            |bounds| jfn_platform_abi::geometry::clamp_size_to_bounds(g, bounds),
        ))
    }

    // the geometry and input threads own their own loops
    fn pump(&self) {}

    fn follow_theme_color(
        &self,
        _rt: &tokio::runtime::Handle,
        mut theme_color: tokio::sync::watch::Receiver<jfn_color::Rgb>,
    ) {
        theme_color.mark_changed();
        let _ = crate::registry::enqueue(crate::registry::GeometryCommand::FollowThemeColor(
            theme_color,
        ));
    }

    fn set_cursor(&self, shape: CursorShape) {
        crate::input_lifecycle::set_cursor_active(shape);
    }

    fn set_idle_inhibit(&self, level: IdleInhibitLevel) {
        jfn_linux_util::idle_inhibit::set(level as u32);
    }

    fn shared_texture_supported(&self) -> bool {
        crate::paint::resolved().is_some_and(|t| t.use_dmabuf)
    }

    // the paint tier resolves shared-texture support once and never revises it
    fn set_shared_texture_unsupported(&self) {}

    // platform init resolves shared-texture support
    fn cef_init_precedes_mpv_window(&self) -> bool {
        false
    }

    fn clipboard_read_text_async(&self, on_done: OnText) {
        match crate::selection::selections() {
            Some(selections) => {
                selections.read_text_async(crate::selection::Kind::Clipboard, on_done);
            }
            None => on_done(None),
        }
    }

    fn clipboard_write_text(&self, text: &str) {
        if let Some(selections) = crate::selection::selections() {
            selections.write_text(crate::selection::Kind::Clipboard, text);
        }
    }

    fn primary_selection(&self) -> Option<&dyn jfn_platform_abi::PrimarySelection> {
        crate::selection::selections()
            .map(|_| &crate::selection::X11Primary as &dyn jfn_platform_abi::PrimarySelection)
    }

    /// CEF owns its own X11 clipboard; the shell overlay's does not reach it.
    fn web_paste_reads_clipboard(&self) -> bool {
        false
    }

    fn open_external_url(&self, url: &str) {
        jfn_linux_util::open_url::open(url);
    }

    fn open_path(&self, path: &std::path::Path) {
        jfn_linux_util::open_url::open(&path.to_string_lossy());
    }
}

/// `rt` is the process's shared tokio runtime.
#[must_use]
pub fn make_x11_platform(rt: &tokio::runtime::Handle) -> Box<dyn Platform> {
    Box::new(X11Platform {
        mpv_host: crate::mpv_host::X11MpvHost::new(rt),
        gpu: std::sync::OnceLock::new(),
    })
}
