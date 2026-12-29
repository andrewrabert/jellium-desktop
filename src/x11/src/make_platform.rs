//! X11 backend impl of [`jfn_platform_abi::Platform`].

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;

use crate::geometry::GeometryError;
use crate::input::InputError;
use crate::paint_override::X11PaintOverride;
use crate::registry::{Overlays, SurfaceId};
use crate::scale::DisplayScaleError;
use crate::selection::{Kind, SelectionError, Selections};
use crate::surface;
use crate::x11_state::{AlreadyInitialized, PaintServices, RealDisplay};

use jfn_platform_abi::cursor::CursorShape;
use jfn_platform_abi::{AllocError, DetachError, LocalBoxFuture, PlatformError, PlatformInitError};
pub use jfn_platform_abi::{
    DisplayBackend, IdleInhibitLevel, JfnRect, PaintFrame, Platform, Presented, ResizeGate,
    SurfaceHandle, SurfaceSize, TitlebarControls, Visibility, VisibilityCommit, WindowDecorations,
    WindowGeometry, WindowOwner, WindowPos,
};

use jfn_linux_util::open_url::WaylandDisplay;

pub struct X11Platform {
    playback: jfn_playback::CoordinatorHandle,
    router: Arc<jfn_input::Router>,
    display: RealDisplay,
    overlays: Arc<Overlays>,
    mpv_host: crate::mpv_host::X11MpvHost,
    /// Opened by [`Platform::init`].
    paint: OnceLock<Arc<PaintServices>>,
    /// Created by [`Platform::init`].
    selections: OnceLock<Arc<Selections>>,
    /// `Some` from [`Platform::init`] until the cleanup.
    input: Mutex<Option<crate::input::Handle>>,
    menu: crate::menu::X11MenuHost,
    dbus: Arc<jfn_linux_util::dbus::Dbus>,
    media_sink: jfn_linux_util::mpris::MprisSink,
    xdg_open: jfn_linux_util::open_url::XdgOpen,
    /// The process's GPU device, handed over by [`Platform::init`]; every
    /// surface allocated after that presents with it.
    gpu: OnceLock<Arc<jfn_gpu_paint::Surfaces>>,
    main_thread: jfn_platform_abi::MainThreadPark,
}

impl X11Platform {
    fn alloc_overlay(
        &self,
        overlay: jfn_platform_abi::Overlay,
    ) -> Result<SurfaceHandle, AllocError> {
        let gpu = self.gpu.get().ok_or(AllocError::Uninitialized)?;
        let paint = self.paint.get().ok_or(AllocError::Uninitialized)?;
        let surface = surface::alloc_surface(
            &self.overlays,
            overlay,
            Arc::clone(gpu),
            Arc::clone(paint),
            self.playback.shutdown().clone(),
        )?;
        Ok(surface.to_handle())
    }

    /// Opens the paint services, and starts the input threads and the menu.
    /// mpv is already up and embedded in the video host by the time this runs.
    ///
    /// # Errors
    ///
    /// Returns a backend error when the paint tier or the host window is
    /// missing, or any of them cannot be opened or started.
    fn start_services(&self) -> Result<(), PlatformInitError> {
        if let Some(proxy) = self.mpv_host.proxy.lock().as_mut() {
            proxy.restore_real_display();
        }
        let tier = self
            .mpv_host
            .paint_tier()
            .ok_or_else(|| PlatformInitError::backend("X11 paint tier", "not resolved"))?;
        let host = self.mpv_host.services().ok_or_else(|| {
            PlatformInitError::backend("X11 host acquisition", "host window missing")
        })?;
        let paint = Arc::new(PaintServices::open(&self.display, tier)?);
        self.paint
            .set(Arc::clone(&paint))
            .map_err(|_| PlatformInitError::backend("X11 paint services", AlreadyInitialized))?;
        let selections = Arc::new(
            Selections::new(&paint.input, host)
                .map_err(|e| PlatformInitError::backend("X11 selections", e))?,
        );
        self.selections
            .set(Arc::clone(&selections))
            .map_err(|_| PlatformInitError::backend("X11 selections", AlreadyInitialized))?;
        let shutdown = self.playback.shutdown();
        let input = crate::input::start(
            Arc::clone(host),
            Arc::clone(&paint),
            selections,
            Arc::clone(&self.router),
            shutdown,
        )
        .map_err(|e| PlatformInitError::backend("X11 input start", e))?;
        *self.input.lock() = Some(input);
        self.menu
            .start(Arc::clone(host), paint)
            .map_err(|e| PlatformInitError::backend("X11 menu start", e))?;
        tracing::info!("X11 platform initialized (toplevel=0x{:x})", host.toplevel);
        Ok(())
    }

    /// Stops the menu, the content actors, the D-Bus services, the geometry and
    /// input threads and the mpv proxy, and frees the colormap.
    ///
    /// # Errors
    ///
    /// Returns the first worker that failed, panicked, or could not be released.
    async fn stop_services(&self) -> Result<(), DetachError> {
        if let Some(selections) = self.selections.get() {
            selections.cleanup();
        }
        let menu = self.menu.release();
        // Stop every surviving content actor (frees content GCs + SHM + GPU
        // resources on the content connection). Structure teardown (unmap/destroy)
        // rides on the geometry thread's shutdown + the top-level connection close.
        let records = self.overlays.surfaces().lock().drain();
        let actors = DetachError::first(records.map(|record| record.actor.shutdown()));

        let dbus = self.dbus.stop().await;
        let geometry = self
            .mpv_host
            .window()
            .and_then(|window| window.geometry.lock().take());
        let geometry = geometry.map_or(Ok(()), crate::geometry::Handle::join);
        let input = self.input.lock().take();
        let input = input.map_or(Ok(()), crate::input::Handle::join);

        let colormap = self.paint.get().map_or(Ok(()), |paint| {
            paint
                .free_colormap()
                .map_err(|e| DetachError::new("X11 colormap release", e))
        });

        let proxy = self.mpv_host.proxy.lock().take();
        let proxy = match proxy {
            Some(proxy) => proxy.stop().await,
            None => Ok(()),
        };
        DetachError::first([menu, actors, dbus, geometry, input, colormap, proxy])
    }

    fn request_fullscreen(
        &self,
        requested: impl FnOnce(bool) -> bool,
    ) -> Result<(), GeometryError> {
        let paint = self
            .paint
            .get()
            .ok_or(GeometryError::ControlConnectionMissing)?;
        let host = self.mpv_host.services().ok_or(GeometryError::HostMissing)?;
        let fullscreen = requested(host.parent.load().fullscreen);
        // The app owns fullscreen: drive the toplevel's `_NET_WM_STATE` and
        // reconcile; WM-initiated flips flow back via the geometry thread.
        crate::geometry::set_parent_fullscreen(&paint.control, host, &self.overlays, fullscreen)?;
        Ok(())
    }

    /// The scale X11 reports for the app window, or for the display before the
    /// window exists.
    fn window_scale(&self) -> Result<jfn_platform_abi::Scale, DisplayScaleError> {
        self.mpv_host.services().map_or_else(
            || crate::scale::query_display_scale(&self.display),
            |host| Ok(host.parent.load().scale),
        )
    }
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
            rt.spawn(crate::mpv_host::follow_mpv_display_refresh(
                self.playback.subscribe_events(),
                gpu.refresh().clone(),
            ));
            self.gpu.set(gpu).map_err(|_| {
                jfn_platform_abi::PlatformInitError::backend(
                    "X11 GPU device installation",
                    "already initialized",
                )
            })?;
            self.start_services()?;
            self.dbus
                .start(rt)
                .map_err(|e| PlatformInitError::backend("D-Bus start", e))
        })
    }

    fn cleanup<'a>(
        &'a self,
        _access: &'a jfn_platform_abi::LifecycleAccess,
    ) -> LocalBoxFuture<'a, Result<(), jfn_platform_abi::DetachError>> {
        Box::pin(async move { self.stop_services().await })
    }

    // Runs after mpv_terminate_destroy: mpv's embedded window is gone, so the
    // top-level's connection can finally close.
    fn post_window_cleanup(
        &self,
        _access: &jfn_platform_abi::LifecycleAccess,
    ) -> Result<(), jfn_platform_abi::HostReleaseError> {
        if let Some(window) = self.mpv_host.window() {
            *window.toplevel_connection.lock() = None;
        }
        Ok(())
    }

    fn alloc_web_overlay(&self) -> Result<SurfaceHandle, AllocError> {
        self.alloc_overlay(jfn_platform_abi::Overlay::Web)
    }

    fn alloc_shell_overlay(&self) -> Result<SurfaceHandle, AllocError> {
        self.alloc_overlay(jfn_platform_abi::Overlay::Shell)
    }

    fn free_surface(&self, s: SurfaceHandle) -> Result<(), jfn_platform_abi::DetachError> {
        surface::free_surface(&self.overlays, SurfaceId::from_handle(s))
    }

    fn surface_present<'a>(
        &self,
        s: SurfaceHandle,
        frame: PaintFrame<'a>,
    ) -> Result<Presented, PaintFrame<'a>> {
        surface::present(
            &self.overlays,
            &self.mpv_host.resize,
            self.playback.shutdown(),
            SurfaceId::from_handle(s),
            frame,
        )
    }

    fn surface_resize(&self, s: SurfaceHandle, _size: SurfaceSize) {
        surface::surface_set_top_inset(&self.overlays, SurfaceId::from_handle(s), 0);
    }

    fn surface_window_target(&self, s: SurfaceHandle) -> Option<jfn_platform_abi::WindowTarget> {
        surface::window_target(&self.overlays, SurfaceId::from_handle(s)).unwrap_or_else(|error| {
            self.playback
                .shutdown()
                .fail(PlatformError::new("X11 overlay", error));
            None
        })
    }

    fn on_surface_target_ready(&self, s: SurfaceHandle, ready: Box<dyn FnOnce() + Send>) {
        surface::on_target_ready(&self.overlays, SurfaceId::from_handle(s), ready);
    }

    fn set_surface_visibility(&self, s: SurfaceHandle, visibility: Visibility) -> VisibilityCommit {
        surface::set_visibility(&self.overlays, SurfaceId::from_handle(s), visibility)
    }

    fn menu_delivery(
        &self,
        kind: jfn_platform_abi::MenuKind,
    ) -> jfn_platform_abi::MenuDelivery<'_> {
        match kind {
            jfn_platform_abi::MenuKind::ContextMenu => {
                jfn_platform_abi::MenuDelivery::Host(&self.menu)
            }
            jfn_platform_abi::MenuKind::Dropdown => jfn_platform_abi::MenuDelivery::Page,
        }
    }

    fn media_session(&self) -> &dyn jfn_platform_abi::MediaSink {
        &self.media_sink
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
        Some(&self.mpv_host)
    }

    // the window manager draws the titlebar
    fn titlebar_controls(&self) -> Option<&dyn TitlebarControls> {
        None
    }

    // the window manager draws the titlebar; the app draws none
    fn effective_decorations(&self) -> jfn_platform_abi::EffectiveDecorations {
        jfn_platform_abi::EffectiveDecorations::ServerSide
    }

    fn set_fullscreen(&self, fullscreen: bool) -> Result<(), PlatformError> {
        self.request_fullscreen(|_| fullscreen)
            .map_err(|e| PlatformError::new("X11 fullscreen", e))
    }

    fn toggle_fullscreen(&self) -> Result<(), PlatformError> {
        self.request_fullscreen(|fullscreen| !fullscreen)
            .map_err(|e| PlatformError::new("X11 fullscreen toggle", e))
    }

    fn scale(&self) -> Result<jfn_platform_abi::Scale, jfn_platform_abi::WindowStateError> {
        self.window_scale()
            .map_err(|_| jfn_platform_abi::WindowStateError::DisplayScale)
    }

    fn display_scale(
        &self,
        at: Option<WindowPos>,
    ) -> Result<jfn_platform_abi::Scale, PlatformError> {
        tracing::trace!(
            target: "x11::scale",
            "X11 DPI is per-server, so {at:?} names the scale X11 reports"
        );
        crate::scale::query_display_scale(&self.display)
            .map_err(|e| PlatformError::new("X11 display scale", e))
    }

    // the app creates the WM-managed window; mpv embeds into its child
    fn window_owner(&self) -> WindowOwner<'_> {
        WindowOwner::App(&self.mpv_host)
    }

    fn window_position(
        &self,
    ) -> Result<Option<jfn_platform_abi::WindowPlacement>, jfn_platform_abi::WindowStateError> {
        use jfn_platform_abi::WindowSource as _;
        self.mpv_host.window_placement()
    }

    /// X11 constrains only the size; position is left to the WM.
    fn clamp_window_geometry(
        &self,
        g: &WindowGeometry,
    ) -> Result<jfn_platform_abi::PlacedGeometry, jfn_platform_abi::geometry::ClampError> {
        let bounds = crate::lifecycle::screen_bounds(&self.display)
            .map_err(|_| jfn_platform_abi::geometry::ClampError::Monitors)?;
        Ok(jfn_platform_abi::geometry::clamp_size_to_bounds(g, bounds))
    }

    // the geometry and input threads own their own loops
    fn run_main_loop(&self) -> jfn_platform_abi::LocalBoxFuture<'_, ()> {
        Box::pin(self.main_thread.released())
    }

    fn wake_main_loop(&self) {
        self.main_thread.release();
    }

    fn pump(&self) {}

    fn follow_theme_color(
        &self,
        _rt: &tokio::runtime::Handle,
        mut theme_color: tokio::sync::watch::Receiver<jfn_color::Rgb>,
    ) -> Result<(), PlatformError> {
        theme_color.mark_changed();
        self.overlays.follow_theme_color(theme_color);
        Ok(())
    }

    fn set_cursor(&self, shape: CursorShape) -> Result<(), PlatformError> {
        self.input
            .lock()
            .as_ref()
            .ok_or(InputError::NotRunning)
            .and_then(|input| input.set_cursor(shape))
            .map_err(|e| PlatformError::new("X11 cursor", e))
    }

    fn set_idle_inhibit(&self, level: IdleInhibitLevel) -> Result<(), PlatformError> {
        self.dbus
            .inhibit(level)
            .map_err(|e| PlatformError::new("X11 idle inhibit", e))
    }

    fn shared_texture_supported(&self) -> bool {
        self.mpv_host.paint_tier() == Some(crate::paint::PaintTier::Dmabuf)
    }

    // the paint tier resolves shared-texture support once and never revises it
    fn set_shared_texture_unsupported(&self) {}

    // platform init resolves shared-texture support
    fn cef_init_precedes_mpv_window(&self) -> bool {
        false
    }

    fn clipboard_read_text_async(
        &self,
    ) -> Result<tokio::sync::oneshot::Receiver<Option<String>>, PlatformError> {
        self.selections
            .get()
            .ok_or(SelectionError::NotInstalled)
            .and_then(|selections| selections.read_text_async(Kind::Clipboard))
            .map_err(|e| PlatformError::new("X11 clipboard read", e))
    }

    fn clipboard_write_text(&self, text: &str) -> Result<(), PlatformError> {
        self.selections
            .get()
            .ok_or(SelectionError::NotInstalled)
            .and_then(|selections| selections.write_text(Kind::Clipboard, text))
            .map_err(|e| PlatformError::new("X11 clipboard write", e))
    }

    fn primary_selection(&self) -> Option<&dyn jfn_platform_abi::PrimarySelection> {
        self.selections
            .get()
            .map(|selections| &**selections as &dyn jfn_platform_abi::PrimarySelection)
    }

    /// CEF owns its own X11 clipboard; the shell overlay's does not reach it.
    fn web_paste_reads_clipboard(&self) -> bool {
        false
    }

    fn open_external_url(&self, url: &url::Url) -> Result<(), PlatformError> {
        self.xdg_open.open(url.as_str(), WaylandDisplay::Inherit);
        Ok(())
    }

    fn open_path(&self, path: &std::path::Path) -> Result<(), PlatformError> {
        self.xdg_open.open(path, WaylandDisplay::Inherit);
        Ok(())
    }
}

/// `rt` is the process's shared tokio runtime, `directories` where the process
/// keeps its files, and `paint_override` the paint tier the user asked for.
#[must_use]
pub fn make_x11_platform(
    rt: &tokio::runtime::Handle,
    directories: jfn_paths::Directories,
    paint_override: Option<X11PaintOverride>,
    playback: jfn_playback::CoordinatorHandle,
    router: Arc<jfn_input::Router>,
) -> Box<dyn Platform> {
    let overlays = Arc::new(Overlays::new());
    let display = RealDisplay::from_env();
    let dbus = Arc::new(jfn_linux_util::dbus::Dbus::default());
    Box::new(X11Platform {
        router,
        mpv_host: crate::mpv_host::X11MpvHost::new(
            rt,
            directories,
            playback.clone(),
            Arc::clone(&overlays),
            display.clone(),
            paint_override,
        ),
        display,
        overlays,
        paint: OnceLock::new(),
        selections: OnceLock::new(),
        input: Mutex::new(None),
        menu: crate::menu::X11MenuHost::default(),
        media_sink: jfn_linux_util::mpris::MprisSink::new(playback.clone(), Arc::clone(&dbus)),
        dbus,
        xdg_open: jfn_linux_util::open_url::XdgOpen::new(rt.clone()),
        playback,
        gpu: OnceLock::new(),
        main_thread: jfn_platform_abi::MainThreadPark::default(),
    })
}
