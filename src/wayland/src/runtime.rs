//! The crate's owned state root.

use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;

use jfn_gpu_paint::DisplayRefresh;
use jfn_linux_util::menu::{MenuSpawnError, SoftwareMenu};
use jfn_playback::CoordinatorHandle;

use crate::app_conn::AppConn;
use crate::client::ClientShared;
use crate::mpv_proxy::ProxyShared;
use crate::overlays::{Callbacks, DmabufRegistry, Overlays};
use crate::paint_override::WlPaintOverride;
use crate::probe::{DecorationGlobals, DecorationProbeError, PendingDecorations};
use crate::selection::Selections;
use crate::window_state::WindowState;

pub struct WlRuntime {
    tokio: tokio::runtime::Handle,
    paint_request: Option<WlPaintOverride>,
    router: Arc<jfn_input::Router>,
    playback: CoordinatorHandle,
    refresh: DisplayRefresh,
    decorations: OnceLock<DecorationGlobals>,
    decoration_probe: Mutex<Option<PendingDecorations>>,
    window: WindowState,
    overlays: OnceLock<Mutex<Overlays>>,
    buffers: DmabufRegistry,
    callbacks: Callbacks,
    client: ClientShared,
    proxy: ProxyShared,
    menu: OnceLock<SoftwareMenu>,
    menu_host: OnceLock<crate::popup::WlMenuHost>,
    selections: Selections,
    app_conn: AppConn,
    #[cfg(feature = "kde-palette")]
    palette: crate::kde_palette::Palette,
}

impl WlRuntime {
    pub(crate) fn install(
        tokio: tokio::runtime::Handle,
        paint_request: Option<WlPaintOverride>,
        router: Arc<jfn_input::Router>,
        playback: CoordinatorHandle,
        refresh: DisplayRefresh,
    ) -> &'static Self {
        Box::leak(Box::new(Self {
            tokio,
            paint_request,
            router,
            refresh,
            decorations: OnceLock::new(),
            decoration_probe: Mutex::new(None),
            window: WindowState::new(),
            overlays: OnceLock::new(),
            buffers: DmabufRegistry::new(playback.shutdown().clone()),
            callbacks: Callbacks::new(),
            client: ClientShared::new(playback.shutdown().clone()),
            playback,
            proxy: ProxyShared::new(),
            menu: OnceLock::new(),
            menu_host: OnceLock::new(),
            selections: Selections::new(),
            app_conn: AppConn::new(),
            #[cfg(feature = "kde-palette")]
            palette: crate::kde_palette::Palette::new(),
        }))
    }

    pub(crate) const fn tokio(&self) -> &tokio::runtime::Handle {
        &self.tokio
    }

    pub(crate) const fn router(&self) -> &Arc<jfn_input::Router> {
        &self.router
    }

    pub(crate) const fn playback(&self) -> &CoordinatorHandle {
        &self.playback
    }

    pub(crate) const fn refresh(&self) -> &DisplayRefresh {
        &self.refresh
    }

    pub(crate) const fn window(&self) -> &WindowState {
        &self.window
    }

    pub(crate) fn try_overlays(&self) -> Option<&Mutex<Overlays>> {
        self.overlays.get()
    }

    pub(crate) fn set_overlays(&self, overlays: Overlays) -> Result<(), ()> {
        self.overlays.set(Mutex::new(overlays)).map_err(|_| ())
    }

    pub(crate) const fn buffers(&self) -> &DmabufRegistry {
        &self.buffers
    }

    pub(crate) const fn callbacks(&'static self) -> &'static Callbacks {
        &self.callbacks
    }

    pub(crate) const fn client(&self) -> &ClientShared {
        &self.client
    }

    pub(crate) const fn proxy(&self) -> &ProxyShared {
        &self.proxy
    }

    pub(crate) fn start_menu(&'static self) -> Result<&'static SoftwareMenu, MenuSpawnError> {
        if let Some(menu) = self.menu.get() {
            return Ok(menu);
        }
        let menu = SoftwareMenu::spawn(Arc::new(crate::popup::WlPopupSurface { rt: self }))?;
        Ok(self.menu.get_or_init(|| menu))
    }

    pub(crate) fn menu_host(&'static self) -> &'static crate::popup::WlMenuHost {
        self.menu_host
            .get_or_init(|| crate::popup::WlMenuHost { rt: self })
    }

    pub(crate) fn menu(&self) -> Option<&SoftwareMenu> {
        self.menu.get()
    }

    pub(crate) const fn selections(&self) -> &Selections {
        &self.selections
    }

    pub(crate) const fn app_conn(&self) -> &AppConn {
        &self.app_conn
    }

    #[cfg(feature = "kde-palette")]
    pub(crate) const fn palette(&self) -> &crate::kde_palette::Palette {
        &self.palette
    }

    pub(crate) const fn paint_request(&self) -> Option<WlPaintOverride> {
        self.paint_request
    }

    pub(crate) fn probe_decorations(&self) -> Result<(), DecorationProbeError> {
        let pending = crate::probe::start_decoration_probe()?;
        *self.decoration_probe.lock() = Some(pending);
        Ok(())
    }

    pub(crate) async fn decorations_probed(&self) -> Result<(), DecorationProbeError> {
        let pending = self.decoration_probe.lock().take();
        let globals =
            crate::probe::finish_decoration_probe(pending.ok_or(DecorationProbeError::NotStarted)?)
                .await?;
        self.decorations
            .set(globals)
            .map_err(|_| DecorationProbeError::AlreadyAnswered)
    }

    pub(crate) fn titlebar_palette_advertised(&self) -> bool {
        self.decorations
            .get()
            .is_some_and(|globals| globals.kde_palette)
    }
}
