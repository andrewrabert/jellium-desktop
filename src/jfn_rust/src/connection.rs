//! App connection state, owned and updated by the shell actor.
use crate::theme_color::ConnectScreen;
use jfn_cef::Navigation;
use jfn_jellyfin::parse_server_address;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use url::Url;
pub const SPINNER_FLOOR: Duration = Duration::from_secs(1);
pub const FADE: Duration = Duration::from_millis(500);
#[derive(Clone, Debug)]
enum Request {
    CancelProbe,
    /// Resolve `url` to a canonical base URL and confirm a Jellyfin server
    /// answers there, citing `cycle` in the answer.
    Probe {
        cycle: u64,
        url: Url,
    },
    /// Load `url` in the web overlay as `navigation`, and stamp every frame
    /// produced afterwards with it.
    Navigate {
        navigation: Navigation,
        url: Url,
    },
    /// Drop `navigation`: the web overlay stops stamping frames with it and
    /// replaces the document it loaded with a blank one.
    Abandon {
        navigation: Navigation,
    },
}

#[derive(Clone, Debug)]
pub enum Screen {
    /// The form, seeded with the address connection knows.
    Form { address: String },
    /// The logo and spinner, up since `since`.
    Working { since: Instant },
    /// The failure view.
    Failed,
    /// The witness arrived; the screen fades from `fade_from`.
    Retiring { fade_from: Instant },
    /// The connection screen is no longer needed.
    Gone,
}

/// Connection phases and the data required by each phase.
enum Phase {
    /// No probe in flight; the form shows `address`.
    Editing { address: String },
    /// Probe `cycle` is resolving `address`. `unresolved` holds a failure the
    /// spinner floor has not yet let show.
    Probing {
        address: String,
        cycle: u64,
        since: Instant,
        unresolved: bool,
    },
    /// `navigation` is loading and no frame produced after it has been
    /// presented.
    Loading {
        base: Url,
        navigation: Navigation,
        since: Instant,
    },
    /// The probe or the navigation failed; `address` is what the form returns to.
    Failed { address: String },
    /// The witness arrived; the connect screen is fading out.
    Retiring {
        navigation: Navigation,
        fade_from: Instant,
    },
    /// jellyfin-web owns the screen.
    Connected { navigation: Navigation },
}

impl Phase {
    /// The navigation this state names; `None` where it names none.
    const fn navigation(&self) -> Option<Navigation> {
        match self {
            Self::Loading { navigation, .. }
            | Self::Retiring { navigation, .. }
            | Self::Connected { navigation } => Some(*navigation),
            Self::Editing { .. } | Self::Probing { .. } | Self::Failed { .. } => None,
        }
    }
}

pub struct Connection {
    phase: Phase,
    cycles: u64,
    navigations: u64,
    requests: Vec<Request>,
    overlay: Option<jfn_cef::WebOverlay>,
    settings: jfn_config::CurrentSettings,
}

impl Connection {
    pub(crate) fn new(address: String, settings: jfn_config::CurrentSettings) -> Self {
        let mut connection = Self {
            phase: Phase::Editing { address },
            cycles: 0,
            navigations: 0,
            requests: Vec::new(),
            overlay: None,
            settings,
        };
        connection.connect();
        connection
    }

    pub(crate) fn attach(&mut self, overlay: jfn_cef::WebOverlay) {
        self.overlay = Some(overlay);
    }

    pub(crate) fn flush_requests(&mut self) -> Result<(), jfn_cef::WebOperationError> {
        let Some(overlay) = self.overlay.clone() else {
            return Ok(());
        };
        for request in std::mem::take(&mut self.requests) {
            match request {
                Request::Probe { cycle, url } => overlay
                    .probe(cycle, url)
                    .inspect_err(|_refused| self.probe_failed(cycle))?,
                Request::Navigate { navigation, url } => overlay
                    .navigate(navigation, url)
                    .inspect_err(|_refused| self.navigation_failed(navigation))?,
                Request::Abandon { navigation } => overlay.abandon(navigation)?,
                Request::CancelProbe => overlay.cancel_probe()?,
            }
        }
        Ok(())
    }

    /// Cancel work belonging to the old phase before starting the next one.
    fn enter(&mut self, next: Phase) {
        // Invalidate results already queued by the canceled probe.
        if matches!(self.phase, Phase::Probing { .. }) {
            self.cycles += 1;
            self.requests.push(Request::CancelProbe);
        }
        if let Some(navigation) = self.phase.navigation()
            && next.navigation() != Some(navigation)
        {
            self.requests.push(Request::Abandon { navigation });
        }
        self.phase = next;
    }

    /// Starts a probe of the address connection holds. An empty address leaves
    /// the form where it is: there is nothing to resolve. One that is no URL
    /// fails as a probe does.
    pub(crate) fn connect(&mut self) {
        let address = match &self.phase {
            Phase::Loading { base, .. } => base.to_string(),
            Phase::Editing { address }
            | Phase::Probing { address, .. }
            | Phase::Failed { address } => address.clone(),
            Phase::Retiring { .. } | Phase::Connected { .. } => self
                .settings
                .read(|settings| settings.server_url().to_owned()),
        };
        if address.trim().is_empty() {
            self.enter(Phase::Editing { address });
            return;
        }
        let parsed = parse_server_address(&address);
        self.cycles += 1;
        let cycle = self.cycles;
        self.enter(Phase::Probing {
            address,
            cycle,
            since: Instant::now(),
            unresolved: false,
        });
        match parsed {
            Ok(url) => self.requests.push(Request::Probe { cycle, url }),
            Err(_not_a_url) => self.probe_failed(cycle),
        }
    }

    /// The resolved base URL is saved before the navigation is issued: the URL
    /// the next boot probes is the one this one reached.
    fn navigate(&mut self, base: Url) -> Result<(), jfn_config::SettingsError> {
        self.settings
            .change(|settings| settings.set_server_url(base.as_str()))?;
        self.navigations += 1;
        let navigation = Navigation::new(self.navigations);
        let since = match self.phase {
            Phase::Probing { since, .. } => since,
            _ => Instant::now(),
        };
        self.enter(Phase::Loading {
            base: base.clone(),
            navigation,
            since,
        });
        self.requests.push(Request::Navigate {
            navigation,
            url: base,
        });
        Ok(())
    }

    pub(crate) fn edit_address(&mut self, address: String) {
        // A navigation has begun; editing the field starts a fresh
        // connection rather than editing the one that is serving.
        let editing = matches!(
            self.phase,
            Phase::Editing { .. }
                | Phase::Loading { .. }
                | Phase::Retiring { .. }
                | Phase::Connected { .. }
        );
        if editing {
            self.enter(Phase::Editing { address });
        }
    }
    pub(crate) fn cancel(&mut self) {
        let address = match &self.phase {
            Phase::Probing { address, .. } => Some(address.clone()),
            Phase::Loading { base, .. } => Some(base.to_string()),
            Phase::Editing { .. }
            | Phase::Failed { .. }
            | Phase::Retiring { .. }
            | Phase::Connected { .. } => None,
        };
        if let Some(address) = address {
            self.enter(Phase::Editing { address });
        }
    }
    pub(crate) fn dismiss_failure(&mut self) {
        if let Phase::Failed { address } = &self.phase {
            let address = address.clone();
            self.enter(Phase::Editing { address });
        }
    }
    pub(crate) fn probe_resolved(
        &mut self,
        cycle: u64,
        base: Url,
    ) -> Result<(), jfn_config::SettingsError> {
        if matches!(self.phase, Phase::Probing { cycle: live, .. } if live == cycle) {
            self.navigate(base)?;
        }
        Ok(())
    }
    pub(crate) fn probe_failed(&mut self, cycle: u64) {
        if let Phase::Probing {
            address,
            cycle: live,
            since,
            unresolved,
        } = &mut self.phase
            && *live == cycle
        {
            if Instant::now().saturating_duration_since(*since) < SPINNER_FLOOR {
                *unresolved = true;
            } else {
                let address = address.clone();
                self.enter(Phase::Failed { address });
            }
        }
    }
    pub(crate) fn navigation_failed(&mut self, navigation: Navigation) {
        if let Phase::Loading {
            base,
            navigation: live,
            ..
        } = &self.phase
            && *live == navigation
        {
            let address = base.to_string();
            self.enter(Phase::Failed { address });
        }
    }
    pub(crate) fn frame_presented(
        &mut self,
        presented: jfn_cef::NavigationPresented,
        connect_screen: &watch::Sender<ConnectScreen>,
    ) {
        if self.finish_navigation(presented.navigation(), Instant::now()) {
            connect_screen.send_replace(ConnectScreen::Dismissed);
        }
    }

    fn finish_navigation(&mut self, navigation: Navigation, now: Instant) -> bool {
        if matches!(self.phase, Phase::Loading { navigation: live, .. } if live == navigation) {
            self.enter(Phase::Retiring {
                navigation,
                fade_from: now,
            });
            true
        } else {
            false
        }
    }

    pub(crate) fn tick(&mut self, now: Instant) {
        match &self.phase {
            Phase::Probing {
                address,
                since,
                unresolved: true,
                ..
            } if now.saturating_duration_since(*since) >= SPINNER_FLOOR => {
                let address = address.clone();
                self.enter(Phase::Failed { address });
            }
            Phase::Retiring {
                navigation,
                fade_from,
            } if now.saturating_duration_since(*fade_from) >= FADE => {
                let navigation = *navigation;
                self.enter(Phase::Connected { navigation });
            }
            _ => {}
        }
    }

    pub(crate) fn screen(&self) -> Screen {
        match &self.phase {
            Phase::Editing { address } => Screen::Form {
                address: address.clone(),
            },
            Phase::Probing { since, .. } | Phase::Loading { since, .. } => {
                Screen::Working { since: *since }
            }
            Phase::Failed { .. } => Screen::Failed,
            Phase::Retiring { fade_from, .. } => Screen::Retiring {
                fade_from: *fade_from,
            },
            Phase::Connected { .. } => Screen::Gone,
        }
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        match &self.phase {
            Phase::Probing {
                since,
                unresolved: true,
                ..
            } => Some(*since + SPINNER_FLOOR),
            Phase::Retiring { fade_from, .. } => Some(*fade_from + FADE),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probing() -> (Connection, u64, Instant) {
        let dir = tempfile::tempdir().unwrap();
        let directories =
            jfn_paths::Directories::new(Some(dir.path().into()), Some(dir.path().into()));
        let settings = jfn_config::Settings::load(&directories).unwrap();
        let writer = jfn_config::SettingsWriter::start(settings, |_| {}).unwrap();
        let connection = Connection::new("https://server/jellyfin".into(), writer.current());
        let Phase::Probing { cycle, since, .. } = connection.phase else {
            unreachable!()
        };
        (connection, cycle, since)
    }

    fn loading(navigation: Navigation) -> Connection {
        let dir = tempfile::tempdir().unwrap();
        let directories =
            jfn_paths::Directories::new(Some(dir.path().into()), Some(dir.path().into()));
        let settings = jfn_config::Settings::load(&directories).unwrap();
        let writer = jfn_config::SettingsWriter::start(settings, |_| {}).unwrap();
        let mut connection = Connection::new(String::new(), writer.current());
        connection.phase = Phase::Loading {
            base: Url::parse("https://server/jellyfin").unwrap(),
            navigation,
            since: Instant::now(),
        };
        connection
    }

    #[test]
    fn startup_retains_work_until_an_overlay_is_available() {
        let (mut connection, cycle, _) = probing();
        connection.flush_requests().unwrap();
        assert!(
            matches!(connection.requests.as_slice(), [Request::Probe { cycle: id, .. }] if *id == cycle)
        );
        connection.cancel();
        assert!(matches!(connection.screen(), Screen::Form { .. }));
        assert!(matches!(
            connection.requests.as_slice(),
            [Request::Probe { .. }, Request::CancelProbe]
        ));
        connection
            .probe_resolved(cycle, Url::parse("https://stale").unwrap())
            .unwrap();
        connection.probe_failed(cycle);
        assert!(matches!(connection.screen(), Screen::Form { .. }));
    }

    #[test]
    fn retry_ignores_the_previous_probes_result() {
        let (mut connection, old, _) = probing();
        connection.cancel();
        connection.connect();
        let Phase::Probing { cycle, .. } = connection.phase else {
            unreachable!()
        };
        assert_ne!(old, cycle);
        connection
            .probe_resolved(old, Url::parse("https://stale").unwrap())
            .unwrap();
        connection.probe_failed(old);
        assert!(matches!(
            connection.phase,
            Phase::Probing {
                unresolved: false,
                ..
            }
        ));
        assert!(connection.deadline().is_none());
    }

    #[test]
    fn probe_failure_waits_for_spinner_floor_then_restores_the_url() {
        let (mut connection, cycle, since) = probing();
        connection.probe_failed(cycle);
        assert!(matches!(connection.screen(), Screen::Working { .. }));
        assert_eq!(connection.deadline(), Some(since + SPINNER_FLOOR));
        connection.tick(since + SPINNER_FLOOR);
        assert!(matches!(connection.screen(), Screen::Failed));
        connection.dismiss_failure();
        assert!(
            matches!(connection.screen(), Screen::Form { address } if address == "https://server/jellyfin")
        );
    }

    #[test]
    fn cancel_and_failure_abandon_the_document_and_ignore_late_frames() {
        for cancel in [true, false] {
            let id = Navigation::new(1);
            let mut connection = loading(id);
            connection.navigation_failed(Navigation::new(2));
            assert!(matches!(connection.phase, Phase::Loading { .. }));
            if cancel {
                connection.cancel();
            } else {
                connection.navigation_failed(id);
            }
            assert!(
                matches!(connection.requests.as_slice(), [Request::Abandon { navigation }] if *navigation == id)
            );
            assert!(!connection.finish_navigation(id, Instant::now()));
            assert!(matches!(
                connection.screen(),
                Screen::Form { .. } | Screen::Failed
            ));
        }
    }

    #[test]
    fn only_the_current_navigation_can_start_the_fade() {
        let id = Navigation::new(1);
        let mut connection = loading(id);
        let now = Instant::now();
        assert!(!connection.finish_navigation(Navigation::new(2), now));
        assert!(matches!(connection.screen(), Screen::Working { .. }));
        assert!(connection.finish_navigation(id, now));
        assert!(!connection.finish_navigation(id, now + Duration::from_millis(1)));
        assert_eq!(connection.deadline(), Some(now + FADE));
        connection.tick(now + FADE.saturating_sub(Duration::from_millis(1)));
        assert!(matches!(connection.screen(), Screen::Retiring { .. }));
        connection.tick(now + FADE);
        assert!(matches!(connection.screen(), Screen::Gone));
        assert!(connection.requests.is_empty());
    }
}
