use std::sync::{Arc, OnceLock};

use jfn_compositor_core::transition::TransitionGate;
use jfn_paths::Directories;
use jfn_platform_abi::{
    BootGeometry, LocalBoxFuture, MpvHost, PlatformInitError, WindowDecorations,
};
use jfn_playback::CoordinatorHandle;
use parking_lot::Mutex;

use crate::lifecycle::{AppWindow, HostWindowError};
use crate::mpv_proxy::{MpvProxy, SharedEmbed};
use crate::paint::PaintTier;
use crate::paint_override::X11PaintOverride;
use crate::registry::Overlays;
use crate::x11_state::{AlreadyInitialized, HostServices, RealDisplay};

/// Hosts mpv on X11: owns the app's window, which mpv embeds into, and the
/// proxy mpv reaches the X server through.
pub struct X11MpvHost {
    /// The shared runtime: the proxy's accept loop is a task on it.
    rt: tokio::runtime::Handle,
    directories: Directories,
    playback: CoordinatorHandle,
    overlays: Arc<Overlays>,
    display: RealDisplay,
    paint_override: Option<X11PaintOverride>,
    paint_tier: OnceLock<PaintTier>,
    embed: Arc<SharedEmbed>,
    /// `Some` from [`MpvHost::prepare`] until the cleanup.
    pub(crate) proxy: Mutex<Option<MpvProxy>>,
    pub(crate) boot: Mutex<Option<BootGeometry>>,
    window: OnceLock<AppWindow>,
    /// Drops stale-size frames during a resize so the last good frame holds.
    pub(crate) resize: Mutex<TransitionGate>,
}

impl X11MpvHost {
    pub(crate) fn new(
        rt: &tokio::runtime::Handle,
        directories: Directories,
        playback: CoordinatorHandle,
        overlays: Arc<Overlays>,
        display: RealDisplay,
        paint_override: Option<X11PaintOverride>,
    ) -> Self {
        Self {
            rt: rt.clone(),
            directories,
            playback,
            overlays,
            display,
            paint_override,
            paint_tier: OnceLock::new(),
            embed: Arc::new(SharedEmbed::new()),
            proxy: Mutex::new(None),
            boot: Mutex::new(None),
            window: OnceLock::new(),
            resize: Mutex::new(TransitionGate::new()),
        }
    }

    /// The tier overlays are painted with, `None` before [`MpvHost::prepare`].
    pub(crate) fn paint_tier(&self) -> Option<PaintTier> {
        self.paint_tier.get().copied()
    }

    /// The app's window, `None` until it has been created.
    pub(crate) fn window(&self) -> Option<&AppWindow> {
        self.window.get()
    }

    /// What the app knows of its window, `None` until it has been created.
    pub(crate) fn services(&self) -> Option<&Arc<HostServices>> {
        self.window.get().map(|window| &window.services)
    }

    fn create_window(&self) -> Result<(), HostWindowError> {
        if self.window.get().is_some() {
            return Ok(());
        }
        let boot = self
            .boot
            .lock()
            .clone()
            .ok_or(HostWindowError::BootGeometryMissing)?;
        let window = AppWindow::create(
            &boot,
            &self.display,
            &self.embed,
            &self.overlays,
            &self.playback,
        )?;
        self.window.set(window).map_err(|_| AlreadyInitialized)?;
        Ok(())
    }
}

impl MpvHost for X11MpvHost {
    fn prepare<'a>(
        &'a self,
        _configured: Option<WindowDecorations>,
        gpu: &'a jfn_gpu_paint::Surfaces,
    ) -> LocalBoxFuture<'a, Result<(), PlatformInitError>> {
        Box::pin(async move {
            let mut proxy = self.proxy.lock();
            if proxy.is_some() {
                return Ok(());
            }
            // Resolve the paint tier before the proxy repoints DISPLAY, so its
            // probe of the X display reaches the real server.
            let tier = PaintTier::resolve(gpu, self.paint_override)
                .map_err(|e| PlatformInitError::backend("X11 paint tier", e))?;
            self.paint_tier
                .set(tier)
                .map_err(|_| PlatformInitError::backend("X11 paint tier", AlreadyInitialized))?;
            let started = MpvProxy::start(
                &self.rt,
                &self.directories,
                Arc::clone(&self.embed),
                self.playback.shutdown().clone(),
            )
            .map_err(|e| PlatformInitError::backend("X11 mpv proxy", e))?;
            *proxy = Some(started);
            drop(proxy);
            Ok(())
        })
    }

    fn ensure_host_window(&self) -> LocalBoxFuture<'_, Result<(), PlatformInitError>> {
        Box::pin(async {
            self.create_window()
                .map_err(|e| PlatformInitError::backend("X11 host window creation", e))
        })
    }

    fn embed_wid(&self) -> Option<i64> {
        self.services().map(|host| i64::from(host.video_host))
    }

    // mpv is embedded and passive here; its `osd-dimensions` is the authority
    // for the size ingest reads
    fn logical_content_size(&self) -> Option<jfn_platform_abi::LogicalSize> {
        None
    }

    fn host_ready(&self) -> bool {
        self.window.get().is_some()
    }
}

pub async fn follow_mpv_display_refresh(
    mut events: tokio::sync::mpsc::UnboundedReceiver<jfn_playback::PlaybackEvent>,
    display: jfn_gpu_paint::DisplayRefresh,
) {
    while let Some(event) = events.recv().await {
        if event.kind == jfn_playback::PlaybackEventKind::DisplayHzChanged
            && let Some(rate) = jfn_gpu_paint::RefreshRate::from_hz(event.snapshot.display_hz)
        {
            tracing::info!(target: "Main", "Display refresh rate changed: {} Hz", rate.hz());
            display.report(rate);
        }
    }
}
