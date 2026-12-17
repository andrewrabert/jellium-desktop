use std::path::PathBuf;

use jfn_config::Settings;
use jfn_paths::Directories;

use crate::audio_passthrough::AudioPassthrough;
use crate::cli::Cli;

pub struct StartupOptions {
    pub hwdec: jfn_config::Hwdec,
    pub audio_passthrough: AudioPassthrough,
    pub audio_exclusive: bool,
    pub audio_channels: String,
    pub log_level: String,
    /// The file logs are written to; `None` disables file logging.
    pub log_file: Option<PathBuf>,
    pub disable_gpu_compositing: bool,
    pub remote_debugging_port: jfn_cef::DebuggingPort,
}

#[derive(Debug, thiserror::Error)]
pub enum StartupOptionsError {
    #[error("--hwdec: {0}")]
    Hwdec(#[from] jfn_config::UnknownHwdec),
    #[error("log file: {0}")]
    LogFile(#[source] std::io::Error),
}

impl StartupOptions {
    pub fn resolve(
        cli: &Cli,
        settings: &Settings,
        directories: &Directories,
    ) -> Result<Self, StartupOptionsError> {
        let saved_pass = settings.audio_passthrough().to_owned();
        let saved_chans = settings.audio_channels().to_owned();
        let saved_log_level = settings.log_level().to_owned();
        let saved_audio_exclusive = settings.audio_exclusive();

        let hwdec = match cli.hwdec.as_deref() {
            Some(value) => value.parse::<jfn_config::Hwdec>()?,
            None => settings.hwdec(),
        };
        let mut audio_passthrough = saved_pass;
        let mut audio_exclusive = saved_audio_exclusive;
        let mut audio_channels = saved_chans;
        let mut log_level = saved_log_level;

        let log_file = match cli.log_file.as_deref() {
            Some("") => None,
            Some(path) => Some(PathBuf::from(path)),
            None => directories
                .default_log_file()
                .map_err(StartupOptionsError::LogFile)?,
        };
        let mut disable_gpu_compositing = false;
        let remote_debugging_port = cli.remote_debug_port.unwrap_or_default();

        if let Some(v) = cli.audio_passthrough.clone() {
            audio_passthrough = v;
        }
        if let Some(v) = cli.audio_channels.clone() {
            audio_channels = v;
        }
        if let Some(v) = cli.log_level.clone() {
            log_level = v;
        }
        if cli.audio_exclusive {
            audio_exclusive = true;
        }
        if cli.disable_gpu_compositing {
            disable_gpu_compositing = true;
        }

        Ok(Self {
            hwdec,
            audio_passthrough: AudioPassthrough::parse(&audio_passthrough),
            audio_exclusive,
            audio_channels,
            log_level,
            log_file,
            disable_gpu_compositing,
            remote_debugging_port,
        })
    }
}
