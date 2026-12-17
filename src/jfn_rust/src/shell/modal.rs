//! The shell overlay's modal stack.

use std::time::Instant;

use iced_core::widget::Id;
use iced_core::{Color, Element};
use iced_widget::Widget as _;
use jfn_config::CurrentSettings;
use jfn_gpu_paint::DisplayRefresh;
use jfn_paths::Directories;
use jfn_platform_abi::{PlatformError, PlatformLease};

use crate::connection::{Connection, Screen};

use crate::shell::actor::Deadline;
use crate::shell::connect::Connect;
use crate::shell::lang::Strings;
use crate::shell::settings_overlay::{Outcome as OverlayOutcome, SettingsOverlay, Tab};
use crate::shell::theme::Theme;

/// The shell overlay's modal views, bottom first. The top is drawn.
pub struct Stack {
    platform: PlatformLease,
    metadata: crate::shell::metadata::ApplicationMetadata,
    strings: Strings,
    display: DisplayRefresh,
    settings: CurrentSettings,
    directories: Directories,
    views: Vec<View>,
}

/// Stable identity of the top modal, independent of its active tab and initial
/// focus.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Identity {
    Connect,
    SettingsOverlay,
}

/// One modal view.
pub enum View {
    Connect(Box<Connect>),
    SettingsOverlay(Box<SettingsOverlay>),
}

/// Everything that can change the stack.
#[derive(Clone, Debug)]
pub enum Transition {
    /// The native macOS About command selected the About tab.
    OpenAbout,
    /// A shared app menu or the web UI asked for client settings.
    OpenClientSettings,
    /// Escape reached the stack unhandled.
    Escape,
    /// A message the top view published.
    Message(Message),
    /// Time advanced to `now`.
    Tick(Instant),
}

/// A message a modal view publishes.
#[derive(Clone, Debug)]
pub enum Message {
    Connect(crate::shell::connect::Message),
    SettingsOverlay(crate::shell::settings_overlay::Message),
}

impl Stack {
    #[must_use]
    pub const fn empty(
        metadata: crate::shell::metadata::ApplicationMetadata,
        platform: PlatformLease,
        strings: Strings,
        display: DisplayRefresh,
        settings: CurrentSettings,
        directories: Directories,
    ) -> Self {
        Self {
            platform,
            metadata,
            strings,
            display,
            settings,
            directories,
            views: Vec::new(),
        }
    }

    #[must_use]
    pub const fn occupied(&self) -> bool {
        !self.views.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn testing_settings(platform: PlatformLease) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let directories =
            jfn_paths::Directories::new(Some(dir.path().into()), Some(dir.path().into()));
        let settings = jfn_config::Settings::load(&directories).unwrap();
        let writer = jfn_config::SettingsWriter::start(settings, |_| {}).unwrap();
        Self {
            platform: platform.clone(),
            strings: crate::shell::lang::strings_for("en"),
            display: DisplayRefresh::default(),
            settings: writer.current(),
            directories,
            metadata: crate::shell::metadata::ApplicationMetadata::testing(),
            views: vec![View::SettingsOverlay(Box::new(SettingsOverlay::testing(
                Tab::Settings,
                platform,
            )))],
        }
    }

    fn top(&self) -> Option<&View> {
        self.views.last()
    }

    fn connect_index(&self) -> Option<usize> {
        self.views
            .iter()
            .position(|view| matches!(view, View::Connect(_)))
    }

    fn overlay_mut(&mut self) -> Option<&mut SettingsOverlay> {
        self.views.iter_mut().find_map(|view| match view {
            View::SettingsOverlay(overlay) => Some(overlay.as_mut()),
            View::Connect(_) => None,
        })
    }

    pub fn settings_overlay_mut(&mut self) -> Option<&mut SettingsOverlay> {
        self.overlay_mut()
    }

    #[must_use]
    pub fn active_settings_tab(&self) -> Option<Tab> {
        self.views.iter().find_map(|view| match view {
            View::SettingsOverlay(overlay) => Some(overlay.active()),
            View::Connect(_) => None,
        })
    }

    /// Total over every (stack, transition) pair.
    pub(crate) fn update(&mut self, transition: Transition, connection: &mut Connection) {
        match transition {
            Transition::OpenAbout => self.open_overlay(Tab::About),
            Transition::OpenClientSettings => self.open_overlay(Tab::Settings),
            Transition::Escape => match self.top() {
                Some(View::Connect(_)) => connection.cancel(),
                Some(View::SettingsOverlay(_)) => {
                    if let Some(View::SettingsOverlay(overlay)) = self.views.last_mut()
                        && let Err(error) = overlay.dismiss()
                    {
                        self.platform
                            .failed(PlatformError::new("client settings", error));
                    }
                    self.views.pop();
                }
                None => {}
            },
            Transition::Message(message) => self.deliver(message, connection),
            Transition::Tick(now) => connection.tick(now),
        }
    }

    fn open_overlay(&mut self, tab: Tab) {
        if let Some(overlay) = self.overlay_mut() {
            overlay.select(tab);
        } else {
            let opened = SettingsOverlay::new(
                tab,
                self.metadata.clone(),
                self.platform.clone(),
                self.settings.clone(),
                self.directories.clone(),
            );
            match opened {
                Ok(overlay) => self.views.push(View::SettingsOverlay(Box::new(overlay))),
                Err(error) => self
                    .platform
                    .failed(PlatformError::new("client settings", error)),
            }
        }
    }

    /// The top view alone sees a message; one addressed to a view beneath it is
    /// dropped rather than acted on behind the one that has the screen.
    fn deliver(&mut self, message: Message, connection: &mut Connection) {
        match (self.views.last_mut(), message) {
            (Some(View::Connect(_)), Message::Connect(m)) => match m {
                crate::shell::connect::Message::UrlEdited(url) => connection.edit_address(url),
                crate::shell::connect::Message::Submit => connection.connect(),
                crate::shell::connect::Message::DismissFailure => connection.dismiss_failure(),
            },
            (Some(View::SettingsOverlay(overlay)), Message::SettingsOverlay(message)) => {
                match overlay.update(message) {
                    Ok(OverlayOutcome::None) => {}
                    Ok(OverlayOutcome::Dismiss) => {
                        self.views.pop();
                    }
                    Ok(OverlayOutcome::ResetSavedServer) => {
                        connection.edit_address(String::new());
                        self.views.pop();
                    }
                    Err(error) => self
                        .platform
                        .failed(PlatformError::new("client settings", error)),
                }
            }
            _ => {}
        }
    }

    /// Places the connect screen at the bottom while `screen` shows one, and
    /// removes it from wherever it sits once `screen` is [`Screen::Gone`]. The
    /// connect screen enters and leaves the stack here and nowhere else.
    pub fn reconcile(&mut self, screen: &Screen) {
        match (screen, self.connect_index()) {
            (Screen::Gone, Some(at)) => {
                self.views.remove(at);
            }
            (Screen::Gone, None) | (_, Some(_)) => {}
            (_, None) => {
                let backend = self.platform.platform().display();
                self.views.insert(
                    0,
                    View::Connect(Box::new(Connect::new(
                        backend,
                        self.strings,
                        self.display.clone(),
                    ))),
                );
            }
        }
    }

    pub fn view<'a>(
        &'a self,
        screen: &'a Screen,
    ) -> Element<'a, Message, Theme, iced_wgpu::Renderer> {
        match self.top() {
            Some(View::Connect(connect)) => connect.view(screen).map(Message::Connect).boxed(),
            Some(View::SettingsOverlay(overlay)) => {
                overlay.view().map(Message::SettingsOverlay).boxed()
            }
            None => iced_widget::space::horizontal().boxed(),
        }
    }

    /// The top view's backdrop; transparent when the stack is empty, so
    /// jellyfin-web shows through everywhere no widget draws.
    pub fn backdrop(&self, screen: &Screen) -> Color {
        match self.top() {
            Some(View::Connect(connect)) => connect.backdrop(screen),
            Some(View::SettingsOverlay(overlay)) => overlay.backdrop(),
            None => Color::TRANSPARENT,
        }
    }

    /// Every view's deadline, not just the top one's.
    #[must_use]
    pub fn deadline(&self, screen: &Screen) -> Deadline {
        self.views
            .iter()
            .fold(Deadline::none(), |deadline, view| match view {
                View::Connect(connect) => deadline.merge(connect.deadline(screen)),
                View::SettingsOverlay(_) => deadline,
            })
    }

    /// The stable identity of the currently rendered top modal.
    #[must_use]
    pub fn identity(&self) -> Option<Identity> {
        match self.top() {
            Some(View::Connect(_)) => Some(Identity::Connect),
            Some(View::SettingsOverlay(_)) => Some(Identity::SettingsOverlay),
            None => None,
        }
    }

    /// The focus target to use only when the top modal identity changes.
    #[must_use]
    pub fn initial_focus(&self, screen: &Screen) -> Option<Id> {
        match self.top() {
            Some(View::Connect(connect)) => connect.focus_target(screen),
            Some(View::SettingsOverlay(overlay)) => overlay.focus_target(),
            None => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use jfn_gpu_paint::DisplayRefresh;

    use super::{Identity, Message, Stack, Transition, View};
    impl Stack {
        fn transition(&mut self, transition: Transition) {
            let mut connection =
                crate::connection::Connection::new(String::new(), self.settings.clone());
            self.update(transition, &mut connection);
        }
    }
    use crate::shell::settings_overlay::{Message as OverlayMessage, SettingsOverlay, Tab};

    #[test]
    fn each_opener_selects_its_tab() {
        let dir = tempfile::tempdir().unwrap();
        let directories =
            jfn_paths::Directories::new(Some(dir.path().into()), Some(dir.path().into()));
        let settings = jfn_config::Settings::load(&directories).unwrap();
        let writer = jfn_config::SettingsWriter::start(settings, |_| {}).unwrap();
        let mut stack = Stack::empty(
            crate::shell::metadata::ApplicationMetadata::testing(),
            crate::fake_platform::lease(crate::fake_platform::gpu()),
            crate::shell::lang::strings_for("en"),
            DisplayRefresh::default(),
            writer.current(),
            directories.clone(),
        );
        stack.transition(Transition::OpenClientSettings);
        assert_eq!(stack.active_settings_tab(), Some(Tab::Settings));
        assert_eq!(stack.identity(), Some(Identity::SettingsOverlay));

        let mut stack = Stack::empty(
            crate::shell::metadata::ApplicationMetadata::testing(),
            crate::fake_platform::lease(crate::fake_platform::gpu()),
            crate::shell::lang::strings_for("en"),
            DisplayRefresh::default(),
            writer.current(),
            directories,
        );
        stack.transition(Transition::OpenAbout);
        assert_eq!(stack.active_settings_tab(), Some(Tab::About));
        assert_eq!(stack.identity(), Some(Identity::SettingsOverlay));
    }

    #[test]
    fn retargeting_keeps_the_owned_settings() {
        let dir = tempfile::tempdir().unwrap();
        let directories =
            jfn_paths::Directories::new(Some(dir.path().into()), Some(dir.path().into()));
        let settings = jfn_config::Settings::load(&directories).unwrap();
        let writer = jfn_config::SettingsWriter::start(settings, |_| {}).unwrap();
        let platform = crate::fake_platform::lease(crate::fake_platform::gpu());
        let mut stack = Stack {
            platform: platform.clone(),
            strings: crate::shell::lang::strings_for("en"),
            display: DisplayRefresh::default(),
            settings: writer.current(),
            directories,
            metadata: crate::shell::metadata::ApplicationMetadata::testing(),
            views: vec![View::SettingsOverlay(Box::new(SettingsOverlay::testing(
                Tab::Settings,
                platform,
            )))],
        };
        stack
            .settings_overlay_mut()
            .expect("overlay")
            .settings_mut()
            .audio_passthrough = "draft".to_owned();

        stack.transition(Transition::OpenAbout);
        stack.transition(Transition::OpenClientSettings);

        let overlay = stack.settings_overlay_mut().expect("same overlay");
        assert_eq!(overlay.active(), Tab::Settings);
        assert_eq!(overlay.settings().audio_passthrough, "draft");
    }

    #[test]
    fn escape_closes_the_single_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let directories =
            jfn_paths::Directories::new(Some(dir.path().into()), Some(dir.path().into()));
        let settings = jfn_config::Settings::load(&directories).unwrap();
        let writer = jfn_config::SettingsWriter::start(settings, |_| {}).unwrap();
        let platform = crate::fake_platform::lease(crate::fake_platform::gpu());
        let mut stack = Stack {
            platform: platform.clone(),
            strings: crate::shell::lang::strings_for("en"),
            display: DisplayRefresh::default(),
            settings: writer.current(),
            directories,
            metadata: crate::shell::metadata::ApplicationMetadata::testing(),
            views: vec![View::SettingsOverlay(Box::new(SettingsOverlay::testing(
                Tab::About,
                platform,
            )))],
        };
        stack.transition(Transition::Escape);
        assert!(!stack.occupied());
    }

    #[test]
    fn backdrop_and_x_dismiss_messages_close_the_single_overlay() {
        for tab in [Tab::Settings, Tab::About] {
            let dir = tempfile::tempdir().unwrap();
            let directories =
                jfn_paths::Directories::new(Some(dir.path().into()), Some(dir.path().into()));
            let settings = jfn_config::Settings::load(&directories).unwrap();
            let writer = jfn_config::SettingsWriter::start(settings, |_| {}).unwrap();
            let platform = crate::fake_platform::lease(crate::fake_platform::gpu());
            let mut stack = Stack {
                platform: platform.clone(),
                strings: crate::shell::lang::strings_for("en"),
                display: DisplayRefresh::default(),
                settings: writer.current(),
                directories,
                metadata: crate::shell::metadata::ApplicationMetadata::testing(),
                views: vec![View::SettingsOverlay(Box::new(SettingsOverlay::testing(
                    tab, platform,
                )))],
            };
            stack.transition(Transition::Message(Message::SettingsOverlay(
                OverlayMessage::Dismiss,
            )));
            assert!(!stack.occupied());
        }
    }
}
