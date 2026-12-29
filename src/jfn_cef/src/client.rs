//! Browser state: the browser handle the web overlay drives, its size, menu
//! session and popup, and the CEF calls on `TID_UI` that act on them.
//!
//! `Inner` lives in an `Arc`, so posted CEF tasks keep it alive past the
//! overlay's own drop.

use cef::{Browser, MenuModel, RunContextMenuCallback};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use jfn_gpu_paint::DisplayRefresh;
use jfn_platform_abi::MenuItemId;
use url::Url;

use crate::ipc::BrowserMessage;
use crate::menu_ownership::{MenuOwnership, Session};
use crate::select_popup::{OptionIndex, ViewPoint};
use crate::web_overlay::WebOverlaySurface;

use crate::frame_rate::FrameRate;
use crate::paint_scheduler::{PaintMode, PaintScheduler};
use crate::web_playback::PageLoads;

mod accel;
mod browser_ops;
mod callbacks;
mod events;
mod lifecycle;
mod ops;
mod paint;
mod popup;
mod resize;
mod tasks;
pub(crate) use browser_ops::BrowserRefused;
pub(crate) use tasks::{post_close_and_wait, post_set_hidden};

/// The document a browser is left showing once its navigation is abandoned.
const BLANK: &str = "about:blank";

enum PendingNavigation {
    Page {
        navigation: crate::Navigation,
        url: Url,
    },
    Blank,
}

pub(crate) struct DeferredNavigation {
    /// Holds at most one entry.
    pending: Mutex<Vec<PendingNavigation>>,
    pub(crate) on_event: crate::WebEventHandler,
}

impl DeferredNavigation {
    pub(crate) fn new(on_event: crate::WebEventHandler) -> Arc<Self> {
        Arc::new(Self {
            pending: Mutex::new(Vec::new()),
            on_event,
        })
    }

    pub(crate) fn navigate(&self, navigation: crate::Navigation, url: Url) {
        let mut pending = self.pending.lock();
        pending.clear();
        pending.push(PendingNavigation::Page { navigation, url });
    }

    pub(crate) fn abandon(&self, navigation: crate::Navigation) {
        let mut pending = self.pending.lock();
        if matches!(
            pending.as_slice(),
            [PendingNavigation::Page {
                navigation: pending_navigation,
                ..
            }] if *pending_navigation == navigation
        ) {
            pending.clear();
            pending.push(PendingNavigation::Blank);
        }
    }

    fn blank_if_absent(&self) {
        let mut pending = self.pending.lock();
        if pending.is_empty() {
            pending.push(PendingNavigation::Blank);
        }
    }
}

/// Which navigation this browser's pixels belong to.
enum Painting {
    /// No navigation has been issued.
    None,
    /// `navigation` was issued for `base`, and no main-frame load under `base`
    /// has finished; the pixels this browser produces are another document's.
    Awaiting {
        navigation: crate::Navigation,
        base: Url,
    },
    /// A main-frame load under `base` finished; every frame produced from here
    /// on is that navigation's document.
    Loaded {
        navigation: crate::Navigation,
        base: Url,
        presented: bool,
    },
}

impl Painting {
    /// The state after a main-frame load of `url` finished: a load that is a
    /// page of the awaited base promotes it, and every other load leaves the
    /// state alone.
    fn loaded(self, url: &Url) -> Self {
        match self {
            Self::Awaiting { navigation, base } if jfn_jellyfin::is_page_of(&base, url) => {
                Self::Loaded {
                    navigation,
                    base,
                    presented: false,
                }
            }
            other => other,
        }
    }

    /// The navigation a main-frame load of `url` belongs to.
    fn navigation_of(&self, url: &Url) -> Option<crate::Navigation> {
        match self {
            Self::Awaiting { navigation, base }
            | Self::Loaded {
                navigation, base, ..
            } if jfn_jellyfin::is_page_of(base, url) => Some(*navigation),
            _ => None,
        }
    }

    /// Whether this browser is painting `navigation`.
    fn names(&self, navigation: crate::Navigation) -> bool {
        match self {
            Self::Awaiting {
                navigation: live, ..
            }
            | Self::Loaded {
                navigation: live, ..
            } => *live == navigation,
            Self::None => false,
        }
    }

    fn mark_presented(&mut self, navigation: crate::Navigation) -> bool {
        match self {
            Self::Loaded {
                navigation: live,
                presented,
                ..
            } if *live == navigation && !*presented => {
                *presented = true;
                true
            }
            _ => false,
        }
    }

    /// The navigation a frame produced now can witness.
    const fn witness(&self) -> Option<crate::Navigation> {
        match self {
            Self::Loaded {
                navigation,
                presented: false,
                ..
            } => Some(*navigation),
            _ => None,
        }
    }
}

pub(crate) struct BrowserState {
    pub(crate) browser: Option<Browser>,
}

pub(crate) struct BrowserConfig {
    pub(crate) session: Arc<crate::runtime::Session>,
    pub(crate) surface: Arc<WebOverlaySurface>,
    pub(crate) input: Arc<jfn_input::Router>,
    pub(crate) deferred_navigation: Arc<DeferredNavigation>,
    pub(crate) device_profile_json: Arc<str>,
    pub(crate) settings: jfn_config::CurrentSettings,
    pub(crate) paint_mode: PaintMode,
    pub(crate) frame_rate: Option<FrameRate>,
    pub(crate) display: DisplayRefresh,
}

pub(crate) struct Inner {
    pub(crate) session: Arc<crate::runtime::Session>,
    name: Mutex<String>,
    /// Held for as long as CEF owns this client; its drop closes every clone
    /// of `owner_disconnected`.
    _owner_connected: UnboundedReceiver<Infallible>,
    owner_disconnected: UnboundedSender<Infallible>,
    /// Which navigation this browser's pixels belong to. Written on `TID_UI` and
    /// read on every paint.
    painting: Mutex<Painting>,

    // Stored cef::Browser captured at LifeSpanHandler::on_after_created.
    // All CEF host/frame ops on TID_UI route through this; dropped on
    // OnBeforeClose.
    browser: Mutex<BrowserState>,
    // Pending RunContextMenuCallback — held while a context menu is open.
    pending_menu_callback: Mutex<Option<RunContextMenuCallback>>,
    // The one context-menu session slot for this browser.
    menu: Mutex<MenuOwnership>,
    surface: Arc<WebOverlaySurface>,
    input: Arc<jfn_input::Router>,

    // Logical size.
    width: AtomicI32,
    height: AtomicI32,
    /// The scale the platform reported for the last applied size; `None`
    /// before any size has been applied.
    scale: Mutex<Option<jfn_platform_abi::Scale>>,

    device_profile_json: Arc<str>,
    settings: jfn_config::CurrentSettings,

    /// How the browser's pixels reach the surface; fixed for the process.
    pub(super) paint_mode: PaintMode,
    paint_scheduler: PaintScheduler,

    /// The rate the browser is asked to paint at; `None` leaves CEF's default.
    pub(crate) frame_rate: Mutex<Option<FrameRate>>,

    /// The display the browser's frames are shown on.
    display: DisplayRefresh,

    // Resize debounce.
    resize_scheduled: AtomicBool,
    last_was_resized_ns: AtomicI64,

    // Popup state. The popup is shown once its rect (OnPopupSize) and its
    // options (the "popupOptions" renderer IPC) have both arrived.
    popup: Mutex<PopupState>,

    /// The navigation waiting for a main frame.
    deferred_navigation: Arc<DeferredNavigation>,

    /// Isolates per-page JS load IDs from browser-wide monotonic mpv load IDs.
    page_loads: Arc<Mutex<PageLoads>>,

    // app-level callback slots, stored as boxed closures.
    message_handler: Mutex<Option<Box<MessageFn>>>,
    created_callback: Mutex<Option<Arc<CreatedFn>>>,
    context_menu_builder: Mutex<Option<Box<ContextBuilderFn>>>,
    context_menu_dispatcher: Mutex<Option<Box<ContextDispatcherFn>>>,
}

pub(crate) type MessageFn = dyn Fn(BrowserMessage) + Send + Sync;
pub type CreatedFn = dyn Fn() + Send + Sync;
pub type ContextBuilderFn = dyn Fn(&MenuModel) -> Result<(), crate::MenuModelRefused> + Send + Sync;
pub type ContextDispatcherFn = dyn Fn(MenuItemId) + Send + Sync;

#[derive(Clone, Copy)]
enum PopupAt {
    Window(jfn_platform_abi::WindowPoint, jfn_platform_abi::WindowBasis),
    View(ViewPoint),
}

#[derive(Default)]
struct PopupState {
    rect: Option<PopupAt>,
    w: i32,
    h: i32,
    phase: PopupPhase,
    labels: Vec<String>,
    selected: Option<OptionIndex>,
    /// The options an arrow key can land on, which are the steps that drive
    /// CEF's own popup to the chosen row.
    selectable: Vec<OptionIndex>,
    anchor: Option<PopupAt>,
    menu: Option<jfn_platform_abi::MenuHandle>,
}

/// Where CEF's `<select>` popup is in one show.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum PopupPhase {
    #[default]
    Hidden,
    /// Shown by CEF; the menu opens once both its size and its options have
    /// arrived.
    Gathering { size: bool, options: bool },
    /// The menu was opened; size reports are ignored until CEF shows the popup
    /// again.
    Requested,
}

// SAFETY: `Inner` is not auto-Send/Sync only because of the CEF ref-counted
// handles it stores (`Browser`, `RunContextMenuCallback`); those live behind
// `Inner`'s own mutexes and CEF ref-counts them atomically.
unsafe impl Send for Inner {}
unsafe impl Sync for Inner {}

impl Inner {
    pub(crate) fn report_presented(
        &self,
        navigation: crate::Navigation,
        presented: jfn_gpu_paint::Presented,
    ) {
        let first = self.painting.lock().mark_presented(navigation);
        if first {
            self.report_web_event(crate::WebEvent::FramePresented(
                crate::NavigationPresented::witnessed(navigation, presented),
            ));
        }
    }

    pub(crate) fn report_web_event(&self, event: crate::WebEvent) {
        self.session.dispatch(|| {
            (self.deferred_navigation.on_event)(event);
        });
    }

    pub(crate) fn new(config: BrowserConfig) -> Arc<Self> {
        let BrowserConfig {
            session,
            surface,
            input,
            deferred_navigation,
            device_profile_json,
            settings,
            paint_mode,
            frame_rate,
            display,
        } = config;
        let paint_scheduler = paint_mode.make_scheduler();
        let (owner_disconnected, owner_connected) = tokio::sync::mpsc::unbounded_channel();
        Arc::new(Self {
            session,
            name: Mutex::new(String::new()),
            _owner_connected: owner_connected,
            owner_disconnected,
            painting: Mutex::new(Painting::None),
            browser: Mutex::new(BrowserState { browser: None }),
            pending_menu_callback: Mutex::new(None),
            menu: Mutex::new(MenuOwnership::default()),
            surface,
            input,
            width: AtomicI32::new(0),
            height: AtomicI32::new(0),
            scale: Mutex::new(None),
            device_profile_json,
            settings,
            paint_mode,
            paint_scheduler,
            frame_rate: Mutex::new(frame_rate),
            display,
            resize_scheduled: AtomicBool::new(false),
            last_was_resized_ns: AtomicI64::new(0),
            popup: Mutex::new(PopupState::default()),
            deferred_navigation,
            page_loads: Arc::new(Mutex::new(PageLoads::new())),
            message_handler: Mutex::new(None),
            created_callback: Mutex::new(None),
            context_menu_builder: Mutex::new(None),
            context_menu_dispatcher: Mutex::new(None),
        })
    }

    pub(crate) fn set_name(&self, name: &str) {
        name.clone_into(&mut self.name.lock());
    }

    fn name_str(&self) -> String {
        self.name.lock().clone()
    }

    /// A sender whose `closed()` resolves once this client has been dropped.
    pub(crate) fn owner_disconnection(&self) -> UnboundedSender<Infallible> {
        self.owner_disconnected.clone()
    }

    pub(crate) fn surface(&self) -> &WebOverlaySurface {
        &self.surface
    }

    pub(crate) const fn display(&self) -> &DisplayRefresh {
        &self.display
    }

    pub(crate) const fn input(&self) -> &Arc<jfn_input::Router> {
        &self.input
    }

    pub(crate) const fn page_loads(&self) -> &Arc<Mutex<PageLoads>> {
        &self.page_loads
    }

    pub(crate) fn on_main_frame_load_start(&self) {
        self.page_loads.lock().on_page_load();
    }

    pub(crate) fn resolve_page_load(&self, native_load_id: u64) -> Option<u64> {
        self.page_loads.lock().page_load_id(native_load_id)
    }

    pub(crate) fn apply_view_size(
        self: &Arc<Self>,
        size: jfn_platform_abi::SurfaceSize,
    ) -> Result<(), crate::ui_task::UiTaskRejected> {
        self.resize(size)
    }

    pub(crate) fn menu_open(&self) -> Option<Session> {
        self.menu.lock().open()
    }

    pub(crate) fn menu_resolve(&self, session: Session) -> bool {
        self.menu.lock().resolve(session)
    }

    pub(crate) fn menu_reset(&self) {
        self.menu.lock().reset();
    }

    pub(crate) fn set_message_handler(&self, f: Option<Box<MessageFn>>) {
        *self.message_handler.lock() = f;
    }
    pub(crate) fn set_created_callback(&self, f: Option<Arc<CreatedFn>>) {
        *self.created_callback.lock() = f;
    }
    pub(crate) fn set_context_menu_builder(&self, f: Option<Box<ContextBuilderFn>>) {
        *self.context_menu_builder.lock() = f;
    }
    pub(crate) fn set_context_menu_dispatcher(&self, f: Option<Box<ContextDispatcherFn>>) {
        *self.context_menu_dispatcher.lock() = f;
    }
}

impl Inner {
    /// Records `url` as the page to show and loads it once a main frame exists.
    pub(crate) fn navigate(&self, navigation: crate::Navigation, url: Url) {
        self.deferred_navigation.navigate(navigation, url.clone());
        *self.painting.lock() = Painting::Awaiting {
            navigation,
            base: url,
        };
        self.deliver_deferred_navigation();
    }

    /// A main-frame load of `url` finished. It counts for the awaited
    /// navigation only when `url` is a page of that navigation's base.
    pub(crate) fn note_main_frame_loaded(&self, url: &Url) {
        let mut painting = self.painting.lock();
        let previous = std::mem::replace(&mut *painting, Painting::None);
        *painting = previous.loaded(url);
    }

    /// Drops `navigation` if it is pending or live, and loads a blank page in
    /// its place.
    pub(crate) fn abandon_navigation(&self, navigation: crate::Navigation) {
        self.deferred_navigation.abandon(navigation);
        let matched_live_navigation = {
            let mut painting = self.painting.lock();
            if painting.names(navigation) {
                *painting = Painting::None;
                true
            } else {
                false
            }
        };
        if matched_live_navigation {
            self.deferred_navigation.blank_if_absent();
        }
        self.deliver_deferred_navigation();
    }

    /// The navigation a frame produced now can witness, and `None` until a
    /// requested document has finished loading.
    pub(crate) fn witness_navigation(&self) -> Option<crate::Navigation> {
        self.painting.lock().witness()
    }

    /// The navigation a main-frame load of `url` belongs to, for charging that
    /// load's failure; `None` when `url` is a page of no navigation this
    /// browser was asked for.
    pub(crate) fn load_navigation(&self, url: &Url) -> Option<crate::Navigation> {
        self.painting.lock().navigation_of(url)
    }
}

impl Inner {
    /// This browser as the producer a frame it made names.
    pub(crate) fn frame_source(self: &Arc<Self>) -> Arc<dyn jfn_platform_abi::FrameSource> {
        Arc::clone(self) as Arc<dyn jfn_platform_abi::FrameSource>
    }
}

impl jfn_platform_abi::FrameSource for Inner {
    fn request_frame(&self) {
        if !self.browser_alive() {
            return;
        }
        self.invalidate_view();
        let external_bf = self
            .surface()
            .platform()
            .cef_host()
            .is_some_and(jfn_platform_abi::CefHost::external_begin_frame);
        if external_bf {
            self.send_external_begin_frame();
        }
    }
}

pub(crate) fn now_ns() -> i64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    i64::try_from(
        Instant::now()
            .duration_since(*ORIGIN.get_or_init(Instant::now))
            .as_nanos(),
    )
    .unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUBPATH_BASE: &str = "https://host/jellyfin";

    fn awaiting(base: &str) -> Painting {
        Painting::Awaiting {
            navigation: crate::Navigation::new(1),
            base: Url::parse(base).unwrap(),
        }
    }

    #[test]
    fn presentation_is_reported_once_and_only_for_the_loaded_navigation() {
        let navigation = crate::Navigation::new(1);
        let mut painting = awaiting(SUBPATH_BASE);
        assert!(!painting.mark_presented(navigation));
        let mut painting =
            painting.loaded(&Url::parse("https://host/jellyfin/web/index.html").unwrap());
        assert!(!painting.mark_presented(crate::Navigation::new(2)));
        assert_eq!(painting.witness(), Some(navigation));
        assert!(painting.mark_presented(navigation));
        assert_eq!(painting.witness(), None);
        assert!(!painting.mark_presented(navigation));
        assert_eq!(
            painting.navigation_of(&Url::parse(SUBPATH_BASE).unwrap()),
            Some(navigation)
        );
    }

    #[test]
    fn a_subpath_hosted_navigation_is_promoted_by_its_own_page() {
        let painting = awaiting(SUBPATH_BASE)
            .loaded(&Url::parse("https://host/jellyfin/web/index.html").unwrap());
        assert_eq!(painting.witness(), Some(crate::Navigation::new(1)));
    }

    #[test]
    fn a_page_of_another_base_promotes_nothing() {
        let painting =
            awaiting(SUBPATH_BASE).loaded(&Url::parse("https://host/web/index.html").unwrap());
        assert_eq!(painting.witness(), None);
    }

    #[test]
    fn a_failed_load_of_a_subpath_hosted_page_charges_its_navigation() {
        assert_eq!(
            awaiting(SUBPATH_BASE)
                .navigation_of(&Url::parse("https://host/jellyfin/web/index.html").unwrap()),
            Some(crate::Navigation::new(1))
        );
    }
}
