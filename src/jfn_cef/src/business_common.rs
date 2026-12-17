use jfn_config::CurrentSettings;
use jfn_platform_abi::WindowDecorations;

#[derive(Debug, thiserror::Error)]
pub enum SettingValueError {
    #[error("null value for setting key {section}.{key}")]
    Null { section: String, key: String },
    #[error("unknown setting key {section}.{key}")]
    Unknown { section: String, key: String },
    #[error("setting {section}.{key}: {source}")]
    HardwareDecode {
        section: String,
        key: String,
        source: jfn_config::UnknownHwdec,
    },
    #[error("{section}.{key} cannot be {value:?}")]
    Decorations {
        section: String,
        key: String,
        value: String,
    },
    #[error("setting {section}.{key}: {source}")]
    Flag {
        section: String,
        key: String,
        source: std::str::ParseBoolError,
    },
    #[error(transparent)]
    DeviceName(#[from] jfn_config::DeviceNameError),
    #[error(transparent)]
    Save(#[from] jfn_config::SettingsError),
}

/// `setSettingValue` IPC dispatch. Superset of the keys the overlay and the
/// main web UI send today — both UIs share this single source of truth so
/// new keys land in one place.
pub fn apply_setting_value(
    section: &str,
    key: &str,
    value: Option<&str>,
    settings: &CurrentSettings,
) -> Result<(), SettingValueError> {
    if key == "windowDecorations" {
        let decorations = value
            .map(|value| {
                WindowDecorations::parse(value).ok_or_else(|| SettingValueError::Decorations {
                    section: section.to_owned(),
                    key: key.to_owned(),
                    value: value.to_owned(),
                })
            })
            .transpose()?;
        return Ok(settings.change(|settings| settings.set_window_decorations(decorations))?);
    }
    let Some(value) = value else {
        return Err(SettingValueError::Null {
            section: section.to_owned(),
            key: key.to_owned(),
        });
    };
    let flag = || {
        value
            .parse::<bool>()
            .map_err(|source| SettingValueError::Flag {
                section: section.to_owned(),
                key: key.to_owned(),
                source,
            })
    };
    let changed = match key {
        "hwdec" => {
            let hwdec = value
                .parse()
                .map_err(|source| SettingValueError::HardwareDecode {
                    section: section.to_owned(),
                    key: key.to_owned(),
                    source,
                })?;
            settings.change(|settings| settings.set_hwdec(hwdec))
        }
        "audioPassthrough" => settings.change(|settings| settings.set_audio_passthrough(value)),
        "audioExclusive" => {
            let exclusive = flag()?;
            settings.change(|settings| settings.set_audio_exclusive(exclusive))
        }
        "audioChannels" => settings.change(|settings| settings.set_audio_channels(value)),
        "transparentTitlebar" => {
            let transparent = flag()?;
            settings.change(|settings| settings.set_transparent_titlebar(transparent))
        }
        "hideScrollbar" => {
            let hidden = flag()?;
            settings.change(|settings| settings.set_hide_scrollbar(hidden))
        }
        "logLevel" => settings.change(|settings| settings.set_log_level(value)),
        "forceTranscoding" => {
            let forced = flag()?;
            settings.change(|settings| settings.set_force_transcoding(forced))
        }
        "deviceName" => {
            let platform_default = jfn_config::default_device_name()?;
            settings.change(|settings| settings.set_device_name(value, &platform_default))
        }
        _ => {
            return Err(SettingValueError::Unknown {
                section: section.to_owned(),
                key: key.to_owned(),
            });
        }
    };
    Ok(changed?)
}
