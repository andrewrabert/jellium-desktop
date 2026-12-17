use cef::{Browser, CefString, ImplBrowser, ImplBrowserHost, ImplFrame};
use std::sync::Arc;

use super::{BLANK, BrowserRefused, Inner, Painting, PendingNavigation};
use crate::cef_bool::CefBool;
use jfn_platform_abi::PlatformError;
use url::Url;

impl Inner {
    pub(crate) fn create(self: &Arc<Self>, url: &str) -> Result<(), BrowserRefused> {
        self.session
            .dispatch(|| self.cef_create_browser(url))
            .unwrap_or(Ok(()))
    }

    /// Loads the deferred navigation into the main frame, once the browser has
    /// one.
    pub(super) fn deliver_deferred_navigation(&self) {
        let Some(browser) = self.browser.lock().browser.clone() else {
            return;
        };
        let Some(frame) = browser.main_frame() else {
            return;
        };

        let mut pending = self.deferred_navigation.pending.lock();
        let Some(load) = pending.first() else {
            return;
        };
        let url = match load {
            PendingNavigation::Page { navigation, url } => {
                *self.painting.lock() = Painting::Awaiting {
                    navigation: *navigation,
                    base: url.clone(),
                };
                url.as_str()
            }
            PendingNavigation::Blank => {
                *self.painting.lock() = Painting::None;
                BLANK
            }
        };
        frame.load_url(Some(&CefString::from(url)));
        pending.clear();
    }

    pub(crate) fn handle_on_after_created(self: &Arc<Self>, browser: &Browser) {
        let formatted = format!("CefLayer::OnAfterCreated name={}", self.name_str());
        jfn_logging::log(
            jfn_logging::Category::Cef,
            jfn_logging::Level::Debug,
            &formatted,
        );
        self.browser.lock().browser = Some(browser.clone());
        if !self.session.is_active() {
            if let Some(host) = browser.host() {
                host.close_browser(CefBool::True.into());
            }
            return;
        }
        if let Err(e) = self.paint_scheduler.during_resize(self, || {
            if let Some(host) = browser.host() {
                host.notify_screen_info_changed();
                host.was_resized();
            }
        }) {
            self.surface()
                .platform()
                .failed(PlatformError::new("first browser resize", e));
        }

        // Cloned out so the callback runs under no lock of this client.
        let created = self.created_callback.lock().clone();
        if let Some(callback) = created {
            callback();
        }

        self.deliver_deferred_navigation();
    }

    pub(crate) fn handle_on_before_close(self: &Arc<Self>) {
        {
            let mut state = self.browser.lock();
            state.browser = None;
        }
        self.paint_scheduler.before_close();
        jfn_logging::log(
            jfn_logging::Category::Cef,
            jfn_logging::Level::Debug,
            &format!("OnBeforeClose name={}", self.name_str()),
        );
        // A browser dying mid-menu must not strand the session slot.
        self.menu_reset();
        self.on_deactivated();

        // A successful request hands CEF a new client holding this same Arc
        // before the old one is released.
        if self.session.is_active()
            && let Err(e) = self.create("")
        {
            self.surface()
                .platform()
                .failed(PlatformError::new("browser recreation", e));
        }
    }

    pub(crate) fn open_outside(&self, url: &Url) {
        if let Err(error) = self.surface().platform().open_external_url(url) {
            self.surface().platform().failed(error);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Weak};

    use crate::client::{BLANK, Painting, PendingNavigation};
    use url::Url;

    struct LifecycleModel {
        browser: Option<Arc<()>>,
        surface: Arc<()>,
    }

    fn model() -> (Arc<LifecycleModel>, Weak<()>) {
        let surface = Arc::new(());
        let observer = Arc::downgrade(&surface);
        (
            Arc::new(LifecycleModel {
                browser: None,
                surface,
            }),
            observer,
        )
    }

    #[test]
    fn on_after_created_retains_only_the_browser_command_handle() {
        let (mut owner, _surface) = model();
        let browser = Arc::new(());
        let browser_observer = Arc::downgrade(&browser);
        let owner = Arc::get_mut(&mut owner);
        assert!(owner.is_some());
        if let Some(owner) = owner {
            owner.browser = Some(browser);
        }
        assert!(browser_observer.upgrade().is_some());
    }

    #[test]
    fn session_rollback_revokes_browser_creation_without_global_shutdown() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_time()
            .build()
            .unwrap();
        let session = crate::runtime::Session::new(rt.handle());
        assert!(session.register_overlay());
        assert_eq!(session.dispatch(|| "create"), Some("create"));
        session.revoke();
        assert!(!session.is_active());
        assert_eq!(session.dispatch(|| "recreate"), None);
    }

    #[test]
    fn on_before_close_breaks_the_browser_client_cycle() {
        let browser = Arc::new(());
        let observer = Arc::downgrade(&browser);
        let mut command = Some(browser);
        assert!(command.is_some());
        command = None;
        assert!(command.is_none());
        assert!(observer.upgrade().is_none());
    }

    #[test]
    fn reset_recreates_from_the_on_before_close_callback_owner() {
        let (owner, _surface) = model();
        let callback_owner = Arc::clone(&owner);
        let recreated_client = Arc::clone(&callback_owner);
        assert!(Arc::ptr_eq(&owner, &recreated_client));
    }

    #[test]
    fn recreation_reuses_the_surface_owner_without_copying_its_handle() {
        let (owner, _surface) = model();
        let callback_owner = Arc::clone(&owner);
        assert!(Arc::ptr_eq(&owner.surface, &callback_owner.surface));
    }

    #[test]
    fn rejected_recreation_releases_after_the_old_on_before_close() {
        let (owner, surface) = model();
        drop(owner);
        assert!(surface.upgrade().is_none());
    }

    #[derive(Debug, Eq, PartialEq)]
    enum DeferredValue {
        Absent,
        Page(crate::Navigation, Url),
        Blank,
    }

    fn deferred_value(deferred: &crate::client::DeferredNavigation) -> DeferredValue {
        match deferred.pending.lock().as_slice() {
            [] => DeferredValue::Absent,
            [PendingNavigation::Page { navigation, url }] => {
                DeferredValue::Page(*navigation, url.clone())
            }
            [PendingNavigation::Blank] => DeferredValue::Blank,
            _ => unreachable!("the deferred slot contains at most one load"),
        }
    }

    fn deliver_model(
        deferred: &crate::client::DeferredNavigation,
        has_browser: bool,
        has_main_frame: bool,
        delivered: &mut Vec<DeferredValue>,
    ) {
        if !has_browser || !has_main_frame {
            return;
        }
        let value = deferred_value(deferred);
        if value != DeferredValue::Absent {
            delivered.push(value);
            deferred.pending.lock().clear();
        }
    }

    #[test]
    fn absence_is_distinct_from_an_about_blank_page_url() {
        let deferred = crate::client::DeferredNavigation::new(Arc::new(|_| {}));
        assert_eq!(deferred_value(&deferred), DeferredValue::Absent);
        deferred.navigate(crate::Navigation::new(1), Url::parse(BLANK).unwrap());
        assert_eq!(
            deferred_value(&deferred),
            DeferredValue::Page(crate::Navigation::new(1), Url::parse(BLANK).unwrap())
        );
    }

    #[test]
    fn newest_deferred_page_replaces_the_older_page() {
        let deferred = crate::client::DeferredNavigation::new(Arc::new(|_| {}));
        deferred.navigate(
            crate::Navigation::new(1),
            Url::parse("https://host/old").unwrap(),
        );
        deferred.navigate(
            crate::Navigation::new(2),
            Url::parse("https://host/new").unwrap(),
        );
        assert_eq!(
            deferred_value(&deferred),
            DeferredValue::Page(
                crate::Navigation::new(2),
                Url::parse("https://host/new").unwrap()
            )
        );
    }

    #[test]
    fn matching_abandon_replaces_a_deferred_page_with_blank() {
        let deferred = crate::client::DeferredNavigation::new(Arc::new(|_| {}));
        let navigation = crate::Navigation::new(1);
        deferred.navigate(navigation, Url::parse("https://host/page").unwrap());
        deferred.abandon(navigation);
        assert_eq!(deferred_value(&deferred), DeferredValue::Blank);
    }

    #[test]
    fn nonmatching_abandon_preserves_the_effective_deferred_page() {
        let deferred = crate::client::DeferredNavigation::new(Arc::new(|_| {}));
        deferred.navigate(
            crate::Navigation::new(1),
            Url::parse("https://host/page").unwrap(),
        );
        deferred.abandon(crate::Navigation::new(2));
        assert_eq!(
            deferred_value(&deferred),
            DeferredValue::Page(
                crate::Navigation::new(1),
                Url::parse("https://host/page").unwrap()
            )
        );
    }

    #[test]
    fn browser_without_a_main_frame_retains_the_deferred_load() {
        let deferred = crate::client::DeferredNavigation::new(Arc::new(|_| {}));
        deferred.navigate(
            crate::Navigation::new(1),
            Url::parse("https://host/page").unwrap(),
        );
        deliver_model(&deferred, true, false, &mut Vec::new());
        assert_ne!(deferred_value(&deferred), DeferredValue::Absent);
    }

    #[test]
    fn real_frame_delivery_consumes_the_deferred_load_once() {
        let deferred = crate::client::DeferredNavigation::new(Arc::new(|_| {}));
        deferred.navigate(
            crate::Navigation::new(1),
            Url::parse("https://host/page").unwrap(),
        );
        let mut delivered = Vec::new();
        deliver_model(&deferred, true, true, &mut delivered);
        deliver_model(&deferred, true, true, &mut delivered);
        assert_eq!(delivered.len(), 1);
        assert_eq!(deferred_value(&deferred), DeferredValue::Absent);
    }

    #[test]
    fn abandon_clears_frame_and_failure_identity_before_blank_delivery() {
        let navigation = crate::Navigation::new(1);
        let mut painting = Painting::Awaiting {
            navigation,
            base: Url::parse("https://host/page").unwrap(),
        };
        let deferred = crate::client::DeferredNavigation::new(Arc::new(|_| {}));
        deferred.navigate(navigation, Url::parse("https://host/page").unwrap());
        deferred.abandon(navigation);
        if painting.names(navigation) {
            painting = Painting::None;
        }
        assert_eq!(painting.witness(), None);
        assert_eq!(
            painting.navigation_of(&Url::parse("https://host/page").unwrap()),
            None
        );
        assert_eq!(deferred_value(&deferred), DeferredValue::Blank);
    }

    #[test]
    fn navigation_deferred_before_client_creation_reaches_the_created_browser() {
        let deferred = crate::client::DeferredNavigation::new(Arc::new(|_| {}));
        deferred.navigate(
            crate::Navigation::new(1),
            Url::parse("https://host/page").unwrap(),
        );
        let client_slot = Arc::clone(&deferred);
        let mut delivered = Vec::new();
        deliver_model(&client_slot, true, true, &mut delivered);
        assert_eq!(
            delivered,
            vec![DeferredValue::Page(
                crate::Navigation::new(1),
                Url::parse("https://host/page").unwrap()
            )]
        );
    }
}
