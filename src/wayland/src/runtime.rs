//! The crate's owned state root.

use std::sync::OnceLock;
use std::time::Duration;

use parking_lot::Mutex;

use crate::app_conn::AppConn;
use crate::decoration_probe::DecorationGlobals;
use crate::selection::Selections;
use jfn_linux_util::menu::{MenuSpawnError, SoftwareMenu};

use crate::input::{InputThread, SeatShared};
use crate::mpv_proxy::ProxyShared;
use crate::paint_override::WlPaintOverride;
use crate::root_window::RootShared;
use crate::window_state::WindowState;
use crate::wl_state::{Callbacks, DmabufRegistry, WlState};

const DECORATION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

pub struct WlRuntime {
    paint_request: Option<WlPaintOverride>,
    decorations: OnceLock<DecorationGlobals>,
    /// The probe `early_init` started, until startup has waited for it.
    decoration_probe: Mutex<Option<crate::decoration_probe::Pending>>,
    window: WindowState,
    core: OnceLock<Mutex<WlState>>,
    buffers: DmabufRegistry,
    callbacks: Callbacks,
    root: RootShared,
    proxy: ProxyShared,
    seat: SeatShared,
    input: OnceLock<InputThread>,
    menu: OnceLock<SoftwareMenu>,
    menu_host: OnceLock<crate::popup::WlMenuHost>,
    selections: Selections,
    app_conn: AppConn,
    #[cfg(feature = "kde-palette")]
    palette: crate::kde_palette::Palette,
}

impl WlRuntime {
    pub(crate) fn install(paint_request: Option<WlPaintOverride>) -> &'static Self {
        Box::leak(Box::new(Self {
            paint_request,
            decorations: OnceLock::new(),
            decoration_probe: Mutex::new(None),
            window: WindowState::new(),
            core: OnceLock::new(),
            buffers: DmabufRegistry::new(),
            callbacks: Callbacks::new(),
            root: RootShared::new(),
            proxy: ProxyShared::new(),
            seat: SeatShared::new(),
            input: OnceLock::new(),
            menu: OnceLock::new(),
            menu_host: OnceLock::new(),
            selections: Selections::new(),
            app_conn: AppConn::new(),
            #[cfg(feature = "kde-palette")]
            palette: crate::kde_palette::Palette::new(),
        }))
    }

    pub(crate) const fn window(&self) -> &WindowState {
        &self.window
    }

    pub(crate) fn try_core(&self) -> Option<&Mutex<WlState>> {
        self.core.get()
    }

    pub(crate) fn set_core(&self, state: WlState) -> Result<(), ()> {
        self.core.set(Mutex::new(state)).map_err(|_| ())
    }

    pub(crate) const fn buffers(&self) -> &DmabufRegistry {
        &self.buffers
    }

    pub(crate) const fn callbacks(&'static self) -> &'static Callbacks {
        &self.callbacks
    }

    pub(crate) const fn root(&self) -> &RootShared {
        &self.root
    }

    pub(crate) const fn proxy(&self) -> &ProxyShared {
        &self.proxy
    }

    pub(crate) const fn seat(&self) -> &SeatShared {
        &self.seat
    }

    pub(crate) fn input(&self) -> Option<&InputThread> {
        self.input.get()
    }

    pub(crate) fn set_input(&self, thread: InputThread) -> Result<(), ()> {
        self.input.set(thread).map_err(|_| ())
    }

    pub(crate) fn start_menu(&'static self) -> Result<&'static SoftwareMenu, MenuSpawnError> {
        if let Some(menu) = self.menu.get() {
            return Ok(menu);
        }
        let menu = SoftwareMenu::spawn(std::sync::Arc::new(crate::popup::WlPopupSurface {
            rt: self,
        }))?;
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

    /// Probe for decoration globals. Must run before the mpv proxy rewrites
    /// `WAYLAND_DISPLAY`, or the probe connects to the proxy socket instead of
    /// the real compositor. This starts the probe; the caller that can wait
    /// awaits [`Self::decorations_probed`] before startup goes on.
    pub(crate) fn probe_decorations(&self) {
        *self.decoration_probe.lock() = match crate::decoration_probe::start() {
            Ok(pending) => Some(pending),
            Err(e) => {
                tracing::warn!(target: "Main", "decoration probe: thread spawn: {e}");
                None
            }
        };
    }

    /// Waits, within the probe's bound, for the answer of the probe
    /// [`Self::probe_decorations`] started, and records it.
    pub(crate) async fn decorations_probed(&self) {
        let pending = self.decoration_probe.lock().take();
        let globals = match pending {
            Some(pending) => {
                crate::decoration_probe::answer(pending, DECORATION_PROBE_TIMEOUT).await
            }
            None => DecorationGlobals::default(),
        };
        let _ = self.decorations.set(globals);
    }

    /// Probe failure (or a missed [`Self::probe_decorations`]) reads as "no
    /// globals", which resolves to CSD — the only mode that never depends on
    /// the compositor.
    pub(crate) fn decorations(&self) -> DecorationGlobals {
        self.decorations.get().copied().unwrap_or_default()
    }
}
