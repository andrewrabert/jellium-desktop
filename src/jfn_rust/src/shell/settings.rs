//! Native client settings modal.

use iced_core::widget::Id;
use iced_core::{Element, Length, Padding};
use iced_widget::{Widget as _, button, checkbox, column, scrollable, text};
use jfn_platform_abi::{DisplayBackend, PlatformError, PlatformLease, WindowDecorations};

use crate::shell::controls;
use crate::shell::theme::{self, Theme};

pub const SETTINGS_SCROLL: Id = Id::new("shell-settings-scroll");
pub const CLOSE_CONTROL: Id = Id::new("shell-settings-close");
pub const HARDWARE_DECODING_CONTROL: Id = Id::new("shell-settings-hardware-decoding");
pub const AUDIO_PASSTHROUGH_FIELD: Id = Id::new("shell-settings-audio-passthrough");
pub const EXCLUSIVE_AUDIO_CONTROL: Id = Id::new("shell-settings-exclusive-audio");
pub const CHANNEL_LAYOUT_CONTROL: Id = Id::new("shell-settings-channel-layout");
pub const FORCE_TRANSCODE_CONTROL: Id = Id::new("shell-settings-force-transcode");
pub const WINDOW_DECORATION_CONTROL: Id = Id::new("shell-settings-window-decoration");
pub const TRANSPARENT_TITLEBAR_CONTROL: Id = Id::new("shell-settings-transparent-titlebar");
pub const HIDE_SCROLLBAR_CONTROL: Id = Id::new("shell-settings-hide-scrollbar");
pub const DEVICE_NAME_FIELD: Id = Id::new("shell-settings-device-name");
pub const LOG_LEVEL_CONTROL: Id = Id::new("shell-settings-log-level");
pub const OPEN_MPV_CONFIG_CONTROL: Id = Id::new("shell-settings-open-mpv-config");
pub const RESET_SERVER_CONTROL: Id = Id::new("shell-settings-reset-server");

pub const TITLE: &str = "Settings";
pub const CLOSE_LABEL: &str = "Close Settings";

pub const SECTION_TITLES: [&str; 6] = [
    "Playback",
    "Audio",
    "Transcode",
    "Advanced",
    "MPV config",
    "Server",
];

#[derive(Clone, Debug)]
pub enum Message {
    HardwareDecodingChanged(String),
    AudioPassthroughEdited(String),
    CommitAudioPassthrough,
    ExclusiveAudioOutputChanged(bool),
    AudioChannelLayoutChanged(String),
    ForceTranscodingChanged(bool),
    WindowDecorationsChanged(Option<WindowDecorations>),
    TransparentTitlebarChanged(bool),
    HideScrollbarChanged(bool),
    DeviceNameEdited(String),
    CommitDeviceName,
    LogLevelChanged(String),
    OpenMpvConfigDirectory,
    ResetSavedServer,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    None,
    ResetSavedServer,
}

pub struct Settings {
    platform: PlatformLease,
    current: jfn_config::CurrentSettings,
    directories: jfn_paths::Directories,
    pub audio_passthrough: String,
    pub device_name: String,
    pub device_name_default: String,
    server_available: bool,
    decoration_options: Vec<Option<WindowDecorations>>,
}

impl Settings {
    /// # Errors
    ///
    /// Returns the [`jfn_config::DeviceNameError`] when this machine's own
    /// name cannot be read.
    pub fn new(
        platform: PlatformLease,
        current: jfn_config::CurrentSettings,
        directories: jfn_paths::Directories,
    ) -> Result<Self, jfn_config::DeviceNameError> {
        let device_name_default = jfn_config::default_device_name()?;
        let decoration_options = decoration_options(
            platform.platform().window_decorations_supported(),
            platform.platform().window_decoration_options().iter(),
        );
        let (audio_passthrough, device_name, server_available) = current.read(|settings| {
            (
                settings.audio_passthrough().to_owned(),
                settings.device_name().to_owned(),
                !settings.server_url().is_empty(),
            )
        });
        Ok(Self {
            platform,
            current,
            directories,
            audio_passthrough,
            device_name,
            device_name_default,
            server_available,
            decoration_options,
        })
    }

    /// The Advanced group: window chrome, device identity and logging.
    fn advanced(&self) -> Element<'_, Message, Theme, iced_wgpu::Renderer> {
        let mut advanced = column![].spacing(16);
        if !self.decoration_options.is_empty() {
            advanced = advanced.push(Self::selection(
                "Window Decorations",
                controls::select(
                    WINDOW_DECORATION_CONTROL,
                    self.current
                        .read(jfn_config::Settings::configured_window_decorations),
                    self.decoration_options.clone(),
                    |value| decoration_label(*value),
                    Message::WindowDecorationsChanged,
                ),
                "How the window titlebar is drawn. Changing requires restart.",
            ));
        }
        let backend = self.platform.platform().display();
        if backend == DisplayBackend::MacOS {
            advanced = advanced.push(Self::toggle(
                TRANSPARENT_TITLEBAR_CONTROL,
                "Transparent Titlebar",
                self.current.read(jfn_config::Settings::transparent_titlebar),
                Message::TransparentTitlebarChanged,
                "Overlay traffic light buttons on the window content instead of a separate titlebar. Requires restart.",
            ));
        }
        advanced = advanced
            .push(Self::toggle(
                HIDE_SCROLLBAR_CONTROL,
                "Hide Scrollbar",
                self.current.read(jfn_config::Settings::hide_scrollbar),
                Message::HideScrollbarChanged,
                "Hide scrollbars throughout the app. Scrolling with the wheel, trackpad, and keyboard still works. Requires restart.",
            ))
            .push(Self::setting(
                "Device Name",
                crate::shell::field::field(backend, DEVICE_NAME_FIELD, &self.device_name_default, &self.device_name)
                    .on_input(Message::DeviceNameEdited)
                    .on_submit(Message::CommitDeviceName)
                    .on_unfocus(Message::CommitDeviceName)
                    .padding(Padding::from([8, 10]))
                    .boxed(),
                "Identifies this machine to the server. Leave blank to use the system hostname.",
            ))
            .push(Self::selection(
                "Log Level",
                controls::select(
                    LOG_LEVEL_CONTROL,
                    self.current.read(|settings| settings.log_level().to_owned()),
                    ["", "verbose", "debug", "warn", "error"]
                        .map(str::to_owned)
                        .to_vec(),
                    |value: &String| log_level_label(value),
                    Message::LogLevelChanged,
                ),
                "Set the application log verbosity level.",
            ));
        Self::group(SECTION_TITLES[3], advanced)
    }

    pub fn view(&self) -> Element<'_, Message, Theme, iced_wgpu::Renderer> {
        let hwdec_selected = self
            .current
            .read(|settings| settings.hwdec().as_str().to_owned());
        let audio_channels = self
            .current
            .read(|settings| settings.audio_channels().to_owned());

        let mut controls = column![
            text("Changes take effect after restarting the application.").class(Some(theme::MUTED)),
            Self::group(SECTION_TITLES[0], column![Self::selection(
                "Hardware Decoding",
                controls::select(
                    HARDWARE_DECODING_CONTROL,
                    hwdec_selected,
                    Self::hardware_decoding_choices(),
                    Clone::clone,
                    Message::HardwareDecodingChanged,
                ),
                "Hardware video decoding mode. Use \"auto\" for automatic detection or \"no\" to disable.",
            )]),
            Self::group(SECTION_TITLES[1], column![
                Self::setting(
                    "Audio Passthrough",
                    crate::shell::field::field(self.platform.platform().display(), AUDIO_PASSTHROUGH_FIELD, "", &self.audio_passthrough)
                        .on_input(Message::AudioPassthroughEdited)
                        .on_submit(Message::CommitAudioPassthrough)
                        .on_unfocus(Message::CommitAudioPassthrough)
                        .padding(Padding::from([8, 10]))
                        .boxed(),
                    "Comma-separated list of codecs to pass through to the audio device (e.g. ac3,eac3,dts-hd,truehd). Leave empty to disable.",
                ),
                Self::toggle(
                    EXCLUSIVE_AUDIO_CONTROL,
                    "Exclusive Audio Output",
                    self.current.read(jfn_config::Settings::audio_exclusive),
                    Message::ExclusiveAudioOutputChanged,
                    "Take exclusive control of the audio device during playback. May reduce latency but prevents other apps from playing audio.",
                ),
                Self::selection(
                    "Audio Channel Layout",
                    controls::select(
                        CHANNEL_LAYOUT_CONTROL,
                        audio_channels,
                        ["", "stereo", "5.1", "7.1"].map(str::to_owned).to_vec(),
                        |value: &String| audio_channel_label(value),
                        Message::AudioChannelLayoutChanged,
                    ),
                    "Force a specific channel layout. Leave empty for auto-detection.",
                ),
            ]),
            Self::group(SECTION_TITLES[2], column![Self::toggle(
                FORCE_TRANSCODE_CONTROL,
                "Force Transcoding",
                self.current.read(jfn_config::Settings::force_transcoding),
                Message::ForceTranscodingChanged,
                "Always request a transcoded stream from the server, even when direct play would work.",
            )]),
        ]
        .spacing(22);

        controls = controls.push(self.advanced());
        if self.server_available {
            controls = controls
                .push(Self::group(
                    SECTION_TITLES[4],
                    column![Self::action(
                        OPEN_MPV_CONFIG_CONTROL,
                        "Open mpv config directory",
                        Message::OpenMpvConfigDirectory,
                    )],
                ))
                .push(Self::group(
                    SECTION_TITLES[5],
                    column![Self::action(
                        RESET_SERVER_CONTROL,
                        "Reset Saved Server",
                        Message::ResetSavedServer,
                    )],
                ));
        }

        scrollable(controls)
            .id(SETTINGS_SCROLL)
            .height(Length::Fill)
            .boxed()
    }

    #[must_use]
    pub fn hardware_decoding_choices() -> Vec<String> {
        jfn_config::hwdec_options()
            .iter()
            .map(|value| (*value).to_owned())
            .collect()
    }

    /// # Errors
    ///
    /// Returns the [`jfn_config::SettingsError`] of a save that could not be
    /// requested.
    pub fn commit_text(&mut self, message: &Message) -> Result<(), jfn_config::SettingsError> {
        match message {
            Message::CommitAudioPassthrough => self
                .current
                .change(|settings| settings.set_audio_passthrough(&self.audio_passthrough)),
            Message::CommitDeviceName => self.current.change(|settings| {
                settings.set_device_name(&self.device_name, &self.device_name_default);
            }),
            _ => Ok(()),
        }
    }

    /// Commits both text drafts before the containing overlay is dismissed.
    ///
    /// # Errors
    ///
    /// Returns the [`jfn_config::SettingsError`] of a save that could not be
    /// requested.
    pub fn dismiss(&mut self) -> Result<(), jfn_config::SettingsError> {
        self.commit_text(&Message::CommitAudioPassthrough)?;
        self.commit_text(&Message::CommitDeviceName)
    }

    /// # Errors
    ///
    /// Returns the [`jfn_config::SettingsError`] of a save that could not be
    /// requested.
    pub fn update(&mut self, message: Message) -> Result<Outcome, jfn_config::SettingsError> {
        match message {
            Message::HardwareDecodingChanged(value) => match value.parse::<jfn_config::Hwdec>() {
                Ok(hwdec) => self.current.change(|settings| settings.set_hwdec(hwdec))?,
                Err(error) => {
                    self.platform
                        .failed(PlatformError::new("hardware decoding setting", error));
                    return Ok(Outcome::None);
                }
            },
            Message::AudioPassthroughEdited(value) => {
                self.audio_passthrough = value;
                return Ok(Outcome::None);
            }
            Message::CommitAudioPassthrough => {
                self.commit_text(&Message::CommitAudioPassthrough)?;
                return Ok(Outcome::None);
            }
            Message::ExclusiveAudioOutputChanged(value) => self
                .current
                .change(|settings| settings.set_audio_exclusive(value))?,
            Message::AudioChannelLayoutChanged(value) => self
                .current
                .change(|settings| settings.set_audio_channels(&value))?,
            Message::ForceTranscodingChanged(value) => self
                .current
                .change(|settings| settings.set_force_transcoding(value))?,
            Message::WindowDecorationsChanged(value) => {
                self.current
                    .change(|settings| settings.set_window_decorations(value))?;
            }
            Message::TransparentTitlebarChanged(value) => {
                self.current
                    .change(|settings| settings.set_transparent_titlebar(value))?;
            }
            Message::HideScrollbarChanged(value) => self
                .current
                .change(|settings| settings.set_hide_scrollbar(value))?,
            Message::DeviceNameEdited(value) => {
                self.device_name = value;
                return Ok(Outcome::None);
            }
            Message::CommitDeviceName => {
                self.commit_text(&Message::CommitDeviceName)?;
                return Ok(Outcome::None);
            }
            Message::LogLevelChanged(value) => self
                .current
                .change(|settings| settings.set_log_level(&value))?,
            Message::OpenMpvConfigDirectory => {
                let opened = self
                    .directories
                    .mpv_home()
                    .map_err(|error| PlatformError::new("mpv config directory", error))
                    .and_then(|mpv_home| self.platform.platform().open_path(&mpv_home));
                if let Err(error) = opened {
                    self.platform.failed(error);
                }
                return Ok(Outcome::None);
            }
            Message::ResetSavedServer => {
                self.commit_text(&Message::CommitAudioPassthrough)?;
                self.commit_text(&Message::CommitDeviceName)?;
                self.current
                    .change(|settings| settings.set_server_url(""))?;
                return Ok(Outcome::ResetSavedServer);
            }
        }
        Ok(Outcome::None)
    }

    #[must_use]
    pub const fn focus_target(&self) -> Option<Id> {
        Some(AUDIO_PASSTHROUGH_FIELD)
    }

    #[cfg(test)]
    pub(crate) fn testing(platform: PlatformLease) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let directories =
            jfn_paths::Directories::new(Some(dir.path().into()), Some(dir.path().into()));
        let settings = jfn_config::Settings::load(&directories).unwrap();
        let writer = jfn_config::SettingsWriter::start(settings, |_| {}).unwrap();
        Self {
            platform,
            current: writer.current(),
            directories,
            audio_passthrough: String::new(),
            device_name: String::new(),
            device_name_default: "host".to_owned(),
            server_available: false,
            decoration_options: Vec::new(),
        }
    }

    fn group<'a>(
        title: &'a str,
        controls: iced_widget::Column<Element<'a, Message, Theme, iced_wgpu::Renderer>>,
    ) -> Element<'a, Message, Theme, iced_wgpu::Renderer> {
        column![text(title).size(20), controls.spacing(16)]
            .spacing(10)
            .boxed()
    }

    fn setting<'a>(
        label: &'a str,
        control: Element<'a, Message, Theme, iced_wgpu::Renderer>,
        help: &'a str,
    ) -> Element<'a, Message, Theme, iced_wgpu::Renderer> {
        column![
            text(label),
            control,
            text(help).size(13).class(Some(theme::MUTED))
        ]
        .spacing(5)
        .boxed()
    }

    fn selection<'a>(
        label: &'a str,
        control: Element<'a, Message, Theme, iced_wgpu::Renderer>,
        help: &'a str,
    ) -> Element<'a, Message, Theme, iced_wgpu::Renderer> {
        Self::setting(label, control, help)
    }

    fn toggle<'a>(
        id: Id,
        label: &'a str,
        value: bool,
        changed: fn(bool) -> Message,
        help: &'a str,
    ) -> Element<'a, Message, Theme, iced_wgpu::Renderer> {
        column![
            controls::action(
                id,
                checkbox(value).label(label).on_toggle(changed),
                changed(!value),
            ),
            text(help).size(13).class(Some(theme::MUTED)),
        ]
        .spacing(5)
        .boxed()
    }

    fn action(
        id: Id,
        label: &str,
        message: Message,
    ) -> Element<'_, Message, Theme, iced_wgpu::Renderer> {
        controls::action(id, button(text(label)).on_press(message.clone()), message)
    }
}

fn decoration_options(
    supported: bool,
    options: impl Iterator<Item = WindowDecorations>,
) -> Vec<Option<WindowDecorations>> {
    let options: Vec<_> = options.collect();
    if !supported || options.len() <= 1 {
        return Vec::new();
    }
    std::iter::once(None)
        .chain(options.into_iter().map(Some))
        .collect()
}

#[cfg(test)]
fn control_order(display: DisplayBackend, decorations: bool, server: bool) -> Vec<Id> {
    let mut ids = vec![
        HARDWARE_DECODING_CONTROL,
        AUDIO_PASSTHROUGH_FIELD,
        EXCLUSIVE_AUDIO_CONTROL,
        CHANNEL_LAYOUT_CONTROL,
        FORCE_TRANSCODE_CONTROL,
    ];
    if decorations {
        ids.push(WINDOW_DECORATION_CONTROL);
    }
    if display == DisplayBackend::MacOS {
        ids.push(TRANSPARENT_TITLEBAR_CONTROL);
    }
    ids.extend([HIDE_SCROLLBAR_CONTROL, DEVICE_NAME_FIELD, LOG_LEVEL_CONTROL]);
    if server {
        ids.extend([OPEN_MPV_CONFIG_CONTROL, RESET_SERVER_CONTROL]);
    }
    ids
}

fn audio_channel_label(value: &str) -> String {
    match value {
        "" => "Auto",
        "stereo" => "Stereo",
        "5.1" => "5.1 Surround",
        "7.1" => "7.1 Surround",
        value => value,
    }
    .to_owned()
}

fn log_level_label(value: &str) -> String {
    match value {
        "" => "Default (Info)",
        "verbose" => "Verbose",
        "debug" => "Debug",
        "warn" => "Warning",
        "error" => "Error",
        value => value,
    }
    .to_owned()
}

fn decoration_label(value: Option<WindowDecorations>) -> String {
    match value {
        None => "Auto",
        Some(WindowDecorations::Csd) => "In-app (client-side)",
        Some(WindowDecorations::Server) => "System (server-side)",
        Some(WindowDecorations::ServerThemed) => "System, themed (KDE)",
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use jfn_platform_abi::{DisplayBackend, WindowDecorations};

    #[test]
    fn unset_hwdec_shows_the_mode_mpv_is_given() {
        assert_eq!(jfn_config::Hwdec::default().as_str(), "no");
    }

    #[test]
    fn hardware_choices_are_the_mpv_authority() {
        assert_eq!(
            Settings::hardware_decoding_choices(),
            jfn_config::hwdec_options()
        );
    }

    #[test]
    fn decoration_choices_follow_platform_order_after_auto() {
        let choices = decoration_options(
            true,
            [
                WindowDecorations::Csd,
                WindowDecorations::Server,
                WindowDecorations::ServerThemed,
            ]
            .into_iter(),
        );
        assert_eq!(
            choices,
            [
                None,
                Some(WindowDecorations::Csd),
                Some(WindowDecorations::Server),
                Some(WindowDecorations::ServerThemed),
            ]
        );
        assert_eq!(
            choices
                .iter()
                .map(|value| decoration_label(*value))
                .collect::<Vec<_>>(),
            [
                "Auto",
                "In-app (client-side)",
                "System (server-side)",
                "System, themed (KDE)",
            ]
        );
    }

    #[test]
    fn unsupported_and_csd_only_omit_decorations() {
        assert_eq!(
            decoration_options(
                false,
                [WindowDecorations::Csd, WindowDecorations::Server].into_iter()
            ),
            [] as [std::option::Option<jfn_platform_abi::WindowDecorations>; 0]
        );
        assert_eq!(
            decoration_options(true, [WindowDecorations::Csd].into_iter()),
            [] as [std::option::Option<jfn_platform_abi::WindowDecorations>; 0]
        );
    }

    #[test]
    fn labels_and_empty_audio_focus_target_are_stable() {
        assert_eq!(audio_channel_label(""), "Auto");
        assert_eq!(audio_channel_label("5.1"), "5.1 Surround");
        assert_eq!(log_level_label(""), "Default (Info)");
        let settings = Settings::testing(crate::fake_platform::lease(crate::fake_platform::gpu()));
        assert_eq!(settings.audio_passthrough, "");
        assert_eq!(settings.focus_target(), Some(AUDIO_PASSTHROUGH_FIELD));
    }

    #[test]
    fn section_headings_are_the_six_required_peers_in_order() {
        assert_eq!(
            SECTION_TITLES,
            [
                "Playback",
                "Audio",
                "Transcode",
                "Advanced",
                "MPV config",
                "Server",
            ]
        );
    }

    #[test]
    fn control_order_follows_platform_and_server_visibility() {
        assert_eq!(
            control_order(DisplayBackend::Wayland, true, true),
            [
                HARDWARE_DECODING_CONTROL,
                AUDIO_PASSTHROUGH_FIELD,
                EXCLUSIVE_AUDIO_CONTROL,
                CHANNEL_LAYOUT_CONTROL,
                FORCE_TRANSCODE_CONTROL,
                WINDOW_DECORATION_CONTROL,
                HIDE_SCROLLBAR_CONTROL,
                DEVICE_NAME_FIELD,
                LOG_LEVEL_CONTROL,
                OPEN_MPV_CONFIG_CONTROL,
                RESET_SERVER_CONTROL,
            ]
        );
        assert_eq!(
            control_order(DisplayBackend::MacOS, false, false),
            [
                HARDWARE_DECODING_CONTROL,
                AUDIO_PASSTHROUGH_FIELD,
                EXCLUSIVE_AUDIO_CONTROL,
                CHANNEL_LAYOUT_CONTROL,
                FORCE_TRANSCODE_CONTROL,
                TRANSPARENT_TITLEBAR_CONTROL,
                HIDE_SCROLLBAR_CONTROL,
                DEVICE_NAME_FIELD,
                LOG_LEVEL_CONTROL,
            ]
        );
    }

    #[test]
    fn committing_device_name_preserves_the_whitespace_padded_draft() {
        let mut settings =
            Settings::testing(crate::fake_platform::lease(crate::fake_platform::gpu()));
        settings.device_name = "  living   room  ".to_owned();

        settings.commit_text(&Message::CommitDeviceName).unwrap();

        assert_eq!(settings.device_name, "  living   room  ");
    }

    #[test]
    fn display_copy_and_explicit_dismissal_are_stable() {
        assert_eq!(TITLE, "Settings");
        assert_eq!(CLOSE_LABEL, "Close Settings");
        assert!(
            Settings::testing(crate::fake_platform::lease(crate::fake_platform::gpu()))
                .dismiss()
                .is_ok()
        );
    }
}
