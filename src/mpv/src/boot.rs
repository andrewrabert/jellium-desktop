//! mpv bring-up: [`MpvBoot::start`] creates the handle, applies the defaults and
//! the per-run options, initializes mpv and sets its log level. The caller owns
//! the started [`Handle`].

use std::ffi::CString;
use std::sync::Arc;

use crate::error::{Error, check};
use crate::handle::{ClientError, Handle};
use crate::sys;

/// Display backend in use for this process.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DisplayBackend {
    Wayland { client_side_decorations: bool },
    X11,
    Other,
}

#[derive(Debug, thiserror::Error)]
pub enum BootError {
    #[error("mpv handle creation: {0}")]
    Create(#[source] Error),
    #[error("mpv option {name}={value}: {source}")]
    Option {
        name: &'static str,
        value: String,
        source: Error,
    },
    #[error("mpv initialization: {0}")]
    Initialize(#[source] Error),
    #[error("mpv log level {level}: {source}")]
    LogLevel { level: String, source: Error },
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error("the mpv handle is still referenced at its termination")]
    StillReferenced,
}

/// What mpv is started with.
///
/// Every
/// option applied between `mpv_create` and `mpv_initialize` lives here.
pub struct MpvBoot<'a> {
    pub display_backend: DisplayBackend,
    /// Hardware-decoding mode, e.g. `"auto"`, `"no"`, `"vaapi"`.
    pub hwdec: &'a str,
    pub user_agent: &'a str,
    /// Optional `--audio-spdif` codecs (e.g. `"ac3,dts-hd,eac3,truehd"`).
    pub audio_passthrough: Option<&'a str>,
    pub audio_exclusive: bool,
    pub audio_channels: Option<&'a str>,
    /// Optional `<W>x<H>[+x+y]` geometry string from saved settings.
    pub geometry: Option<&'a str>,
    /// Native window mpv embeds into (`wid` option); `None` = mpv owns its
    /// own window.
    pub wid: Option<i64>,
    pub force_window_position: bool,
    pub screen: BootScreen,
    pub window_maximized_at_boot: bool,
    /// libmpv log-message subscription level (`"no"`, `"error"`,
    /// `"warn"`, `"info"`, `"v"`, `"debug"`, `"trace"`).
    pub mpv_log_level: &'a str,
}

pub enum BootScreen {
    Default,
    Index(usize),
    Name(String),
}

fn set_option(handle: &Handle, name: &'static str, value: &str) -> Result<(), BootError> {
    handle
        .set_option_string(name, value)
        .map_err(|source| BootError::Option {
            name,
            value: value.to_owned(),
            source,
        })
}

fn apply_defaults(handle: &Handle, display: DisplayBackend) -> Result<(), BootError> {
    let set = |name: &'static str, value: &str| set_option(handle, name, value);

    // OSD/OSC off — CEF overlay handles all UI.
    set("osd-level", "0")?;
    set("osc", "no")?;
    set("display-tags", "")?;

    // Track selection is owned by Jellyfin. Disable mpv's heuristic
    // so unspecified tracks stay disabled instead of being auto-picked
    // by language / default-flag / codec scoring.
    set("track-auto-selection", "no")?;

    // Force stereo output by default so mono sources are duplicated to
    // both speakers instead of left-only (the default mpv behavior is to
    // pass mono straight through, which CoreAudio on macOS routes to the
    // left channel only). Users with surround setups can override via the
    // Audio Channel Layout setting; that override runs in apply_boot_options.
    set("audio-channels", "stereo")?;

    // Input: we own all devices and route through CEF.
    set("input-default-bindings", "no")?;
    set("input-vo-keyboard", "no")?;
    set("input-cursor", "no")?;
    set("cursor-autohide", "no")?;

    if display == DisplayBackend::Other {
        set("input-vo-cursor", "no")?;
        set("input-keyboard", "no")?;
    }

    // Disable mpv's clipboard so it keeps a single wl_display connection.
    if matches!(display, DisplayBackend::Wayland { .. }) {
        set("clipboard-backends", "")?;
    }

    // Window behavior.
    set("stop-screensaver", "no")?;
    set("keepaspect-window", "no")?;
    set("auto-window-resize", "no")?;
    // Suppress the server-side decoration request on Wayland when the app
    // draws its own client-side decorations; otherwise a compositor titlebar
    // (e.g. KDE) would stack on top of ours.
    let suppress_ssd = matches!(
        display,
        DisplayBackend::Wayland {
            client_side_decorations: true
        }
    );
    set("border", if suppress_ssd { "no" } else { "yes" })?;
    set("title", "Jellium Desktop")?;
    if matches!(display, DisplayBackend::Wayland { .. }) {
        set("wayland-app-id", "net.nullsum.JelliumDesktop")?;
    }

    // Keep window open when idle. `force-window=yes` (not "immediate")
    // avoids a macOS deadlock: "immediate" calls handle_force_window
    // inside `mpv_initialize`, which triggers `DispatchQueue.main.sync`
    // while the main thread is blocked in init.
    // Jellium owns the Windows host. Let mpv release its embedded video
    // output when playback stops while the host and idle player stay alive.
    #[cfg(not(windows))]
    set("force-window", "yes")?;
    set("idle", "yes")?;

    Ok(())
}

fn apply_boot_options(handle: &Handle, boot: &MpvBoot<'_>) -> Result<(), BootError> {
    let set = |name: &'static str, value: &str| set_option(handle, name, value);

    // libmpv defaults config=no (opposite of the mpv CLI); enable it so
    // users' $MPV_HOME/mpv.conf is loaded.
    set("config", "yes")?;
    // We only feed mpv direct media URLs from the Jellyfin server; the
    // youtube-dl/yt-dlp hook would just add startup latency.
    set("ytdl", "no")?;

    set("user-agent", boot.user_agent)?;
    set("hwdec", boot.hwdec)?;
    if let Some(geometry) = boot.geometry {
        set("geometry", geometry)?;
    }
    if let Some(wid) = boot.wid {
        set("wid", &wid.to_string())?;
    }
    // The app's window owns input on Windows; mpv's embedded child takes no
    // drops.
    #[cfg(target_os = "windows")]
    set("drag-and-drop", "no")?;
    if boot.force_window_position {
        set("force-window-position", "yes")?;
    }
    match &boot.screen {
        BootScreen::Default => {}
        BootScreen::Index(index) => set("screen", &index.to_string())?,
        BootScreen::Name(name) => set("screen-name", name.as_str())?,
    }
    if boot.window_maximized_at_boot {
        set("window-maximized", "yes")?;
    }
    if let Some(spdif) = boot.audio_passthrough {
        set("audio-spdif", spdif)?;
    }
    if boot.audio_exclusive {
        set("audio-exclusive", "yes")?;
    }
    if let Some(channels) = boot.audio_channels {
        set("audio-channels", channels)?;
    }
    Ok(())
}

impl MpvBoot<'_> {
    /// A failed start destroys the partially started mpv.
    ///
    /// # Errors
    /// [`BootError`] naming the step or option mpv refused.
    pub fn start(&self) -> Result<Handle, BootError> {
        let handle = Handle::create().map_err(BootError::Create)?;
        apply_defaults(&handle, self.display_backend)?;
        apply_boot_options(&handle, self)?;

        // Wakeup callback exists only to unstick mpv_wait_event during
        // shutdown.
        handle.set_wakeup_callback(|| {});

        handle.initialize().map_err(BootError::Initialize)?;

        // mpv log subscription. Token is the same one
        // `mpv_request_log_messages` accepts directly.
        CString::new(self.mpv_log_level)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))
            .and_then(|level| {
                check(unsafe { sys::mpv_request_log_messages(handle.raw(), level.as_ptr()) })
            })
            .map_err(|source| BootError::LogLevel {
                level: self.mpv_log_level.to_owned(),
                source,
            })?;

        crate::extra::spawn(&handle)?;

        Ok(handle)
    }
}

/// Destroys mpv.
///
/// On macOS the caller must invoke this off the main thread (mpv's VO
/// uninit does `DispatchQueue.main.sync`).
///
/// # Errors
/// [`BootError::StillReferenced`] when another owner still holds the handle;
/// mpv then goes away with that owner.
pub fn terminate(mpv: Arc<Handle>) -> Result<(), BootError> {
    Arc::into_inner(mpv)
        .map(drop)
        .ok_or(BootError::StillReferenced)
}
