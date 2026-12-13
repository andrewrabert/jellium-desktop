//! libmpv log-level mapping and forwarding to `tracing`.

use crate::event::LogMessage;
use crate::sys;

/// libmpv log severities, in the order libmpv defines them. `Off` disables
/// subscription.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
#[allow(clippy::unnecessary_cast)] // bindgen emits i32 on windows, u32 on linux; cast keeps both green
pub enum LogLevel {
    Off = sys::mpv_log_level::MPV_LOG_LEVEL_NONE.0 as u32,
    Fatal = sys::mpv_log_level::MPV_LOG_LEVEL_FATAL.0 as u32,
    Error = sys::mpv_log_level::MPV_LOG_LEVEL_ERROR.0 as u32,
    Warn = sys::mpv_log_level::MPV_LOG_LEVEL_WARN.0 as u32,
    Info = sys::mpv_log_level::MPV_LOG_LEVEL_INFO.0 as u32,
    /// Maps to mpv's "v".
    Verbose = sys::mpv_log_level::MPV_LOG_LEVEL_V.0 as u32,
    /// Maps to mpv's "debug".
    Debug = sys::mpv_log_level::MPV_LOG_LEVEL_DEBUG.0 as u32,
    /// Maps to mpv's "trace".
    Trace = sys::mpv_log_level::MPV_LOG_LEVEL_TRACE.0 as u32,
}

impl LogLevel {
    /// Token accepted by `mpv_request_log_messages`.
    #[must_use]
    pub const fn as_token(self) -> &'static std::ffi::CStr {
        match self {
            Self::Off => c"no",
            Self::Fatal => c"fatal",
            Self::Error => c"error",
            Self::Warn => c"warn",
            Self::Info => c"info",
            Self::Verbose => c"v",
            Self::Debug => c"debug",
            Self::Trace => c"trace",
        }
    }

    /// Inverse of `from_raw` for the libmpv enum.
    #[must_use]
    pub const fn from_raw(raw: sys::mpv_log_level) -> Self {
        match raw {
            sys::mpv_log_level::MPV_LOG_LEVEL_FATAL => Self::Fatal,
            sys::mpv_log_level::MPV_LOG_LEVEL_ERROR => Self::Error,
            sys::mpv_log_level::MPV_LOG_LEVEL_WARN => Self::Warn,
            sys::mpv_log_level::MPV_LOG_LEVEL_INFO => Self::Info,
            sys::mpv_log_level::MPV_LOG_LEVEL_V => Self::Verbose,
            sys::mpv_log_level::MPV_LOG_LEVEL_DEBUG => Self::Debug,
            sys::mpv_log_level::MPV_LOG_LEVEL_TRACE => Self::Trace,
            _ => Self::Off,
        }
    }
}

/// Forward an `MPV_EVENT_LOG_MESSAGE` payload to `tracing` under target
/// `"mpv"`.
///
/// mpv's `v` lands at DEBUG and mpv's `debug` lands at TRACE so
/// the console isn't flooded at default verbosity. Unknown/`trace`
/// levels surface as WARN with an unhandled-level marker.
pub fn forward_to_tracing(msg: &LogMessage) {
    let text = msg.text.trim_end_matches(['\r', '\n']);
    let prefix = msg.prefix.as_str();
    match msg.level {
        LogLevel::Fatal | LogLevel::Error => {
            tracing::event!(target: "mpv", tracing::Level::ERROR, "{}: {}", prefix, text);
        }
        LogLevel::Warn => {
            tracing::event!(target: "mpv", tracing::Level::WARN, "{}: {}", prefix, text);
        }
        LogLevel::Info => {
            tracing::event!(target: "mpv", tracing::Level::INFO, "{}: {}", prefix, text);
        }
        LogLevel::Verbose => {
            tracing::event!(target: "mpv", tracing::Level::DEBUG, "{}: {}", prefix, text);
        }
        LogLevel::Debug => {
            tracing::event!(target: "mpv", tracing::Level::TRACE, "{}: {}", prefix, text);
        }
        LogLevel::Trace | LogLevel::Off => tracing::event!(
            target: "mpv",
            tracing::Level::WARN,
            "[unhandled mpv level {:?}] {}: {}",
            msg.level,
            prefix,
            text
        ),
    }
}
