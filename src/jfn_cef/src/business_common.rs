use jfn_config::SaveRequests;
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
    save: &SaveRequests,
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
        jfn_config::set_window_decorations(decorations);
        return Ok(save.request()?);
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
    match key {
        "hwdec" => jfn_config::set_hwdec(value.parse().map_err(|source| {
            SettingValueError::HardwareDecode {
                section: section.to_owned(),
                key: key.to_owned(),
                source,
            }
        })?),
        "audioPassthrough" => jfn_config::set_audio_passthrough(value),
        "audioExclusive" => jfn_config::set_audio_exclusive(flag()?),
        "audioChannels" => jfn_config::set_audio_channels(value),
        "transparentTitlebar" => jfn_config::set_transparent_titlebar(flag()?),
        "hideScrollbar" => jfn_config::set_hide_scrollbar(flag()?),
        "logLevel" => jfn_config::set_log_level(value),
        "forceTranscoding" => jfn_config::set_force_transcoding(flag()?),
        "deviceName" => {
            jfn_config::set_device_name(value, &jfn_config::default_device_name()?);
        }
        _ => {
            return Err(SettingValueError::Unknown {
                section: section.to_owned(),
                key: key.to_owned(),
            });
        }
    }
    Ok(save.request()?)
}
