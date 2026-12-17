//! Native-shim injection.
//!
//! jellyfin-web is the process's one browser; its
//! JS function list + script list ship to the renderer via the `extra_info`
//! `DictionaryValue`, together with the Jellyfin device-profile JSON.
//!
//! Built fresh per-browser-create on the C++ thread that calls
//! `CefBrowserHost::CreateBrowser`. CEF copies the dictionary into the
//! cross-process payload, so we don't hold a long-lived reference.

use cef::{
    CefString, DictionaryValue, ImplDictionaryValue, ImplListValue, dictionary_value_create,
    list_value_create,
};

use crate::cef_bool::{CefBool, Refused};
use crate::cef_string::userfree_to_string;
use jfn_config::{Settings, SettingsError};
use jfn_platform_abi::{MenuKind, MenuScript, WindowDecorations};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum NativeFunction {
    PlayerLoad,
    PlayerStop,
    PlayerPause,
    PlayerPlay,
    PlayerSeek,
    PlayerSetVolume,
    PlayerSetMuted,
    PlayerSetSpeed,
    PlayerSetSubtitle,
    PlayerAddSubtitle,
    PlayerSetAudio,
    PlayerAddAudio,
    PlayerSetAudioDelay,
    PlayerSetSubtitleDelay,
    PlayerSetAspectMode,
    PlayerOsdActive,
    OpenClientSettings,
    OpenConfigDir,
    SaveServerUrl,
    NotifyMetadata,
    NotifyPosition,
    NotifySeek,
    NotifyPlaybackState,
    NotifyArtwork,
    NotifyQueueChange,
    NotifyRateChange,
    AppExit,
    SetSettingValue,
    ThemeColor,
    SetOsdVisible,
    ToggleFullscreen,
}

impl NativeFunction {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "playerLoad" => Self::PlayerLoad,
            "playerStop" => Self::PlayerStop,
            "playerPause" => Self::PlayerPause,
            "playerPlay" => Self::PlayerPlay,
            "playerSeek" => Self::PlayerSeek,
            "playerSetVolume" => Self::PlayerSetVolume,
            "playerSetMuted" => Self::PlayerSetMuted,
            "playerSetSpeed" => Self::PlayerSetSpeed,
            "playerSetSubtitle" => Self::PlayerSetSubtitle,
            "playerAddSubtitle" => Self::PlayerAddSubtitle,
            "playerSetAudio" => Self::PlayerSetAudio,
            "playerAddAudio" => Self::PlayerAddAudio,
            "playerSetAudioDelay" => Self::PlayerSetAudioDelay,
            "playerSetSubtitleDelay" => Self::PlayerSetSubtitleDelay,
            "playerSetAspectMode" => Self::PlayerSetAspectMode,
            "playerOsdActive" => Self::PlayerOsdActive,
            "openClientSettings" => Self::OpenClientSettings,
            "openConfigDir" => Self::OpenConfigDir,
            "saveServerUrl" => Self::SaveServerUrl,
            "notifyMetadata" => Self::NotifyMetadata,
            "notifyPosition" => Self::NotifyPosition,
            "notifySeek" => Self::NotifySeek,
            "notifyPlaybackState" => Self::NotifyPlaybackState,
            "notifyArtwork" => Self::NotifyArtwork,
            "notifyQueueChange" => Self::NotifyQueueChange,
            "notifyRateChange" => Self::NotifyRateChange,
            "appExit" => Self::AppExit,
            "setSettingValue" => Self::SetSettingValue,
            "themeColor" => Self::ThemeColor,
            "setOsdVisible" => Self::SetOsdVisible,
            "toggleFullscreen" => Self::ToggleFullscreen,
            _ => return None,
        })
    }

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::PlayerLoad => "playerLoad",
            Self::PlayerStop => "playerStop",
            Self::PlayerPause => "playerPause",
            Self::PlayerPlay => "playerPlay",
            Self::PlayerSeek => "playerSeek",
            Self::PlayerSetVolume => "playerSetVolume",
            Self::PlayerSetMuted => "playerSetMuted",
            Self::PlayerSetSpeed => "playerSetSpeed",
            Self::PlayerSetSubtitle => "playerSetSubtitle",
            Self::PlayerAddSubtitle => "playerAddSubtitle",
            Self::PlayerSetAudio => "playerSetAudio",
            Self::PlayerAddAudio => "playerAddAudio",
            Self::PlayerSetAudioDelay => "playerSetAudioDelay",
            Self::PlayerSetSubtitleDelay => "playerSetSubtitleDelay",
            Self::PlayerSetAspectMode => "playerSetAspectMode",
            Self::PlayerOsdActive => "playerOsdActive",
            Self::OpenClientSettings => "openClientSettings",
            Self::OpenConfigDir => "openConfigDir",
            Self::SaveServerUrl => "saveServerUrl",
            Self::NotifyMetadata => "notifyMetadata",
            Self::NotifyPosition => "notifyPosition",
            Self::NotifySeek => "notifySeek",
            Self::NotifyPlaybackState => "notifyPlaybackState",
            Self::NotifyArtwork => "notifyArtwork",
            Self::NotifyQueueChange => "notifyQueueChange",
            Self::NotifyRateChange => "notifyRateChange",
            Self::AppExit => "appExit",
            Self::SetSettingValue => "setSettingValue",
            Self::ThemeColor => "themeColor",
            Self::SetOsdVisible => "setOsdVisible",
            Self::ToggleFullscreen => "toggleFullscreen",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InjectedScript {
    NativeShim,
    MpvPlayerBase,
    MpvVideoPlayer,
    MpvAudioPlayer,
    InputPlugin,
    SelectMenu,
}

impl InjectedScript {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "native-shim.js" => Self::NativeShim,
            "mpv-player-base.js" => Self::MpvPlayerBase,
            "mpv-video-player.js" => Self::MpvVideoPlayer,
            "mpv-audio-player.js" => Self::MpvAudioPlayer,
            "input-plugin.js" => Self::InputPlugin,
            "select-menu.js" => Self::SelectMenu,
            _ => return None,
        })
    }

    pub(crate) const fn file_name(self) -> &'static str {
        match self {
            Self::NativeShim => "native-shim.js",
            Self::MpvPlayerBase => "mpv-player-base.js",
            Self::MpvVideoPlayer => "mpv-video-player.js",
            Self::MpvAudioPlayer => "mpv-audio-player.js",
            Self::InputPlugin => "input-plugin.js",
            Self::SelectMenu => "select-menu.js",
        }
    }

    const fn from_menu(script: MenuScript) -> Self {
        match script {
            MenuScript::SelectMenu => Self::SelectMenu,
        }
    }
}

const WEB_FUNCTIONS: &[NativeFunction] = &[
    NativeFunction::PlayerLoad,
    NativeFunction::PlayerStop,
    NativeFunction::PlayerPause,
    NativeFunction::PlayerPlay,
    NativeFunction::PlayerSeek,
    NativeFunction::PlayerSetVolume,
    NativeFunction::PlayerSetMuted,
    NativeFunction::PlayerSetSpeed,
    NativeFunction::PlayerSetSubtitle,
    NativeFunction::PlayerAddSubtitle,
    NativeFunction::PlayerSetAudio,
    NativeFunction::PlayerAddAudio,
    NativeFunction::PlayerSetAudioDelay,
    NativeFunction::PlayerSetSubtitleDelay,
    NativeFunction::PlayerSetAspectMode,
    NativeFunction::PlayerOsdActive,
    NativeFunction::OpenClientSettings,
    NativeFunction::OpenConfigDir,
    NativeFunction::SaveServerUrl,
    NativeFunction::NotifyMetadata,
    NativeFunction::NotifyPosition,
    NativeFunction::NotifySeek,
    NativeFunction::NotifyPlaybackState,
    NativeFunction::NotifyArtwork,
    NativeFunction::NotifyQueueChange,
    NativeFunction::NotifyRateChange,
    NativeFunction::AppExit,
    NativeFunction::SetSettingValue,
    NativeFunction::ThemeColor,
    NativeFunction::SetOsdVisible,
    NativeFunction::ToggleFullscreen,
];

const WEB_SCRIPTS: &[InjectedScript] = &[
    InjectedScript::NativeShim,
    InjectedScript::MpvPlayerBase,
    InjectedScript::MpvVideoPlayer,
    InjectedScript::MpvAudioPlayer,
    InjectedScript::InputPlugin,
];
const FUNCTIONS_KEY: &str = "functions";
const SCRIPTS_KEY: &str = "scripts";
const DEVICE_PROFILE_JSON_KEY: &str = "device_profile_json";
const SERVER_URL_KEY: &str = "server_url";
const SETTINGS_JSON_KEY: &str = "settings_json";
const SHARED_TEXTURES_ENABLED_KEY: &str = "shared_textures_enabled";
const WINDOW_DECORATIONS_KEY: &str = "window_decorations";
const WINDOW_DECORATION_OPTIONS_KEY: &str = "window_decoration_options";

#[derive(Debug, thiserror::Error)]
pub enum ExtraInfoError {
    #[error("the browser was created without an injection profile")]
    Absent,
    #[error("CEF could not create the injection profile")]
    Uncreated,
    #[error("CEF rejected {0:?} in the injection profile")]
    Rejected(&'static str),
    #[error("the injection profile has no {0:?}")]
    Missing(&'static str),
    #[error("{key:?} in the injection profile: {source}")]
    Text {
        key: &'static str,
        source: std::string::FromUtf16Error,
    },
    #[error("{key:?} in the injection profile is {value:?}")]
    Unknown { key: &'static str, value: String },
}

#[derive(Clone, Debug)]
pub(crate) struct ExtraInfo {
    functions: Vec<NativeFunction>,
    scripts: Vec<InjectedScript>,
    device_profile_json: String,
    /// The server address when the browser was created; the page is told of each
    /// change to it since.
    server_url: String,
    settings_json: String,
    shared_textures_enabled: bool,
    window_decorations: Option<WindowDecorations>,
    /// Decoration modes the user may choose between; empty when the setting
    /// does not apply (non-Linux).
    window_decoration_options: Vec<WindowDecorations>,
}

impl ExtraInfo {
    pub(crate) fn from_dictionary(dict: &DictionaryValue) -> Result<Self, ExtraInfoError> {
        let shared_textures = CefString::from(SHARED_TEXTURES_ENABLED_KEY);
        if CefBool::from(dict.has_key(Some(&shared_textures))) == CefBool::False {
            return Err(ExtraInfoError::Missing(SHARED_TEXTURES_ENABLED_KEY));
        }
        let window_decorations =
            match CefBool::from(dict.has_key(Some(&CefString::from(WINDOW_DECORATIONS_KEY)))) {
                CefBool::True => {
                    let name = read_string(dict, WINDOW_DECORATIONS_KEY)?;
                    Some(
                        WindowDecorations::parse(&name).ok_or(ExtraInfoError::Unknown {
                            key: WINDOW_DECORATIONS_KEY,
                            value: name,
                        })?,
                    )
                }
                CefBool::False => None,
            };
        Ok(Self {
            functions: read_typed_list(dict, FUNCTIONS_KEY, NativeFunction::from_name)?,
            scripts: read_typed_list(dict, SCRIPTS_KEY, InjectedScript::from_name)?,
            device_profile_json: read_string(dict, DEVICE_PROFILE_JSON_KEY)?,
            server_url: read_string(dict, SERVER_URL_KEY)?,
            settings_json: read_string(dict, SETTINGS_JSON_KEY)?,
            shared_textures_enabled: CefBool::from(dict.bool(Some(&shared_textures)))
                == CefBool::True,
            window_decorations,
            window_decoration_options: read_typed_list(
                dict,
                WINDOW_DECORATION_OPTIONS_KEY,
                WindowDecorations::parse,
            )?,
        })
    }

    pub(crate) fn into_dictionary(self) -> Result<DictionaryValue, ExtraInfoError> {
        let dict = dictionary_value_create().ok_or(ExtraInfoError::Uncreated)?;
        write_string_list(
            &dict,
            FUNCTIONS_KEY,
            self.functions.iter().map(|f| f.name()),
        )?;
        write_string_list(
            &dict,
            SCRIPTS_KEY,
            self.scripts.iter().map(|s| s.file_name()),
        )?;
        write_string_list(
            &dict,
            WINDOW_DECORATION_OPTIONS_KEY,
            self.window_decoration_options.iter().map(|wd| wd.as_str()),
        )?;
        CefBool::from(dict.set_bool(
            Some(&CefString::from(SHARED_TEXTURES_ENABLED_KEY)),
            CefBool::from(self.shared_textures_enabled).into(),
        ))
        .accepted()
        .map_err(|Refused| ExtraInfoError::Rejected(SHARED_TEXTURES_ENABLED_KEY))?;
        for (key, value) in [
            (DEVICE_PROFILE_JSON_KEY, &self.device_profile_json),
            (SERVER_URL_KEY, &self.server_url),
            (SETTINGS_JSON_KEY, &self.settings_json),
        ] {
            CefBool::from(dict.set_string(
                Some(&CefString::from(key)),
                Some(&CefString::from(value.as_str())),
            ))
            .accepted()
            .map_err(|Refused| ExtraInfoError::Rejected(key))?;
        }
        if let Some(wd) = self.window_decorations {
            CefBool::from(dict.set_string(
                Some(&CefString::from(WINDOW_DECORATIONS_KEY)),
                Some(&CefString::from(wd.as_str())),
            ))
            .accepted()
            .map_err(|Refused| ExtraInfoError::Rejected(WINDOW_DECORATIONS_KEY))?;
        }
        Ok(dict)
    }

    pub(crate) fn functions(&self) -> &[NativeFunction] {
        &self.functions
    }

    pub(crate) fn scripts(&self) -> &[InjectedScript] {
        &self.scripts
    }

    pub(crate) fn device_profile_json(&self) -> &str {
        &self.device_profile_json
    }

    pub(crate) fn server_url(&self) -> &str {
        &self.server_url
    }

    pub(crate) fn settings_json(&self) -> &str {
        &self.settings_json
    }

    pub(crate) const fn shared_textures_enabled(&self) -> bool {
        self.shared_textures_enabled
    }

    pub(crate) fn window_decorations(&self) -> Option<&'static str> {
        self.window_decorations.map(WindowDecorations::as_str)
    }

    pub(crate) fn window_decoration_options(&self) -> &[WindowDecorations] {
        &self.window_decoration_options
    }
}

fn read_typed_list<T>(
    dict: &DictionaryValue,
    key: &'static str,
    parse: impl Fn(&str) -> Option<T>,
) -> Result<Vec<T>, ExtraInfoError> {
    let list = dict
        .list(Some(&CefString::from(key)))
        .ok_or(ExtraInfoError::Missing(key))?;
    (0..list.size())
        .map(|i| {
            let value = userfree_to_string(&list.string(i))
                .map_err(|source| ExtraInfoError::Text { key, source })?;
            parse(&value).ok_or(ExtraInfoError::Unknown { key, value })
        })
        .collect()
}

fn read_string(dict: &DictionaryValue, key: &'static str) -> Result<String, ExtraInfoError> {
    let cef_key = CefString::from(key);
    if CefBool::from(dict.has_key(Some(&cef_key))) == CefBool::False {
        return Err(ExtraInfoError::Missing(key));
    }
    userfree_to_string(&dict.string(Some(&cef_key)))
        .map_err(|source| ExtraInfoError::Text { key, source })
}

fn write_string_list<'a>(
    dict: &DictionaryValue,
    key: &'static str,
    values: impl IntoIterator<Item = &'a str>,
) -> Result<(), ExtraInfoError> {
    let mut list = list_value_create().ok_or(ExtraInfoError::Uncreated)?;
    for (idx, value) in values.into_iter().enumerate() {
        CefBool::from(list.set_string(idx, Some(&CefString::from(value))))
            .accepted()
            .map_err(|Refused| ExtraInfoError::Rejected(key))?;
    }
    CefBool::from(dict.set_list(Some(&CefString::from(key)), Some(&mut list)))
        .accepted()
        .map_err(|Refused| ExtraInfoError::Rejected(key))
}

pub(crate) fn build_web(
    platform: &dyn jfn_platform_abi::Platform,
    device_profile_json: &str,
    shared_textures_enabled: bool,
    settings: &Settings,
) -> Result<ExtraInfo, SettingsError> {
    let mut extra_info = ExtraInfo {
        functions: WEB_FUNCTIONS.to_vec(),
        scripts: WEB_SCRIPTS.to_vec(),
        device_profile_json: device_profile_json.to_owned(),
        server_url: settings.server_url().to_owned(),
        settings_json: settings.cli_json()?,
        shared_textures_enabled,
        window_decorations: settings.configured_window_decorations(),
        window_decoration_options: Vec::new(),
    };
    if platform.window_decorations_supported() {
        extra_info.window_decoration_options =
            platform.window_decoration_options().iter().collect();
    }
    extra_info.scripts.extend(
        jfn_platform_abi::menu_scripts(platform, MenuKind::Dropdown)
            .iter()
            .copied()
            .map(InjectedScript::from_menu),
    );
    Ok(extra_info)
}

#[cfg(test)]
mod tests {
    use super::{NativeFunction, WEB_FUNCTIONS};

    #[test]
    fn web_profile_has_native_settings_opener() {
        assert!(WEB_FUNCTIONS.contains(&NativeFunction::OpenClientSettings));
    }

    #[test]
    fn native_shell_calls_opener_and_retains_capabilities() {
        let shim = include_str!("../../web/native-shim.js");
        assert!(shim.contains("window.jmpNative.openClientSettings();"));
        assert!(shim.contains("'exitmenu', 'clientsettings'"));
    }
}
