//! The player requests sibling crates issue on a live [`Handle`].
//!
//! Property writes and commands go through libmpv's async API
//! ([`FIRE_AND_FORGET_REPLY`]): `Ok` means mpv queued the request. Property
//! reads are synchronous and must only be issued from non-event contexts.

use jfn_color::{MalformedColor, Rgb};

use crate::event::{FIRE_AND_FORGET_REPLY, ReplyUserdata};
use crate::sys;
use crate::{Command, Error, Handle, PropertyValue, ReadError, Result};

#[derive(Clone, Debug, PartialEq)]
pub enum WaitEvent {
    None,
    LogMessage(crate::LogMessage),
    Event(crate::Event),
}

pub const NO_WAIT: f64 = 0.0;

pub const WAIT_FOREVER: f64 = -1.0;

/// Track id sentinel: 0 = disabled. >=1 = explicit mpv track id.
/// Mpv's auto-track-selection is globally disabled (boot applies
/// `track-auto-selection=no`); jellyfin-web is the authority.
pub const TRACK_DISABLE: i64 = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioSelection {
    Track(i64),
    Demuxer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackSelection {
    pub video: i64,
    pub audio: AudioSelection,
    pub subtitle: i64,
    pub external_audio_url: Option<String>,
    pub external_sub_url: Option<String>,
}

/// Reply id carried by the [`crate::Event::GetPropertyReply`] answering
/// [`Handle::request_background_color`].
pub const BACKGROUND_COLOR_REPLY: ReplyUserdata = 1;

#[derive(Debug, thiserror::Error)]
pub enum BackgroundColorError {
    #[error("mpv answered the background color read with: {0}")]
    Mpv(#[from] Error),
    #[error("mpv answered the background color read with {0:?}, not a string")]
    NotAString(PropertyValue),
    #[error(transparent)]
    Malformed(#[from] MalformedColor),
}

/// # Errors
/// [`BackgroundColorError`] when mpv failed the read or sent no color.
pub fn background_color_from_reply(
    error: i32,
    value: &PropertyValue,
) -> std::result::Result<Rgb, BackgroundColorError> {
    crate::error::check(error)?;
    match value {
        PropertyValue::String(s) => Ok(crate::color::parse(s)?),
        other => Err(BackgroundColorError::NotAString(other.clone())),
    }
}

/// Reply id carried by the [`crate::Event::SetPropertyReply`] answering
/// [`Handle::set_startup_background_color`].
pub const STARTUP_BACKGROUND_SET_REPLY: ReplyUserdata = 2;

impl Handle {
    fn set_flag(&self, name: &str, value: bool) -> Result<()> {
        self.set_property_flag_async(FIRE_AND_FORGET_REPLY, name, value)
    }

    fn set_double(&self, name: &str, value: f64) -> Result<()> {
        self.set_property_async(FIRE_AND_FORGET_REPLY, name, value)
    }

    fn set_string(&self, name: &str, value: &str) -> Result<()> {
        self.set_property_string_async(FIRE_AND_FORGET_REPLY, name, value)
    }

    fn request(&self, args: &[&str]) -> Result<()> {
        let command = Command::new(args.iter().copied())
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        self.command_async(FIRE_AND_FORGET_REPLY, &command)
    }

    /// # Errors
    /// An event that has no owned
    /// Rust form.
    pub fn wait_event_owned(&self, timeout: f64) -> std::result::Result<WaitEvent, ReadError> {
        Ok(match self.wait_event(timeout)? {
            crate::Event::None => WaitEvent::None,
            crate::Event::LogMessage(m) => WaitEvent::LogMessage(m),
            event => WaitEvent::Event(event),
        })
    }

    /// # Errors
    /// The mpv error for queueing the write.
    pub fn play(&self) -> Result<()> {
        self.set_flag("pause", false)
    }

    /// # Errors
    /// The mpv error for queueing the write.
    pub fn pause(&self) -> Result<()> {
        self.set_flag("pause", true)
    }

    /// # Errors
    /// The mpv error for queueing the command.
    pub fn toggle_pause(&self) -> Result<()> {
        self.request(&["cycle", "pause"])
    }

    /// # Errors
    /// The mpv error for queueing the command.
    pub fn stop(&self) -> Result<()> {
        self.request(&["stop"])
    }

    /// # Errors
    /// The mpv error for queueing the command.
    pub fn seek_absolute(&self, secs: f64) -> Result<()> {
        self.request(&["seek", &secs.to_string(), "absolute"])
    }

    /// # Errors
    /// The mpv error for queueing the write.
    pub fn set_volume(&self, v: f64) -> Result<()> {
        self.set_double("volume", v)
    }

    /// # Errors
    /// The mpv error for queueing the write.
    pub fn set_muted(&self, v: bool) -> Result<()> {
        self.set_flag("mute", v)
    }

    /// # Errors
    /// The mpv error for queueing the write.
    pub fn set_speed(&self, v: f64) -> Result<()> {
        self.set_double("speed", v)
    }

    /// # Errors
    /// The mpv error for queueing the write.
    pub fn set_audio_delay(&self, s: f64) -> Result<()> {
        self.set_double("audio-delay", s)
    }

    /// # Errors
    /// The mpv error for queueing the write.
    pub fn set_subtitle_delay(&self, s: f64) -> Result<()> {
        self.set_double("sub-delay", s)
    }

    /// # Errors
    /// The mpv error for queueing the write.
    pub fn set_start_position(&self, s: f64) -> Result<()> {
        self.set_double("start", s)
    }

    fn set_track(&self, property: &str, id: i64) -> Result<()> {
        if id == TRACK_DISABLE {
            self.set_string(property, "no")
        } else {
            self.set_string(property, &id.to_string())
        }
    }

    /// # Errors
    /// The mpv error for queueing the write.
    pub fn set_audio_track(&self, id: i64) -> Result<()> {
        self.set_track("aid", id)
    }

    /// # Errors
    /// The mpv error for queueing the write.
    pub fn set_subtitle_track(&self, id: i64) -> Result<()> {
        self.set_track("sid", id)
    }

    /// # Errors
    /// The mpv error for queueing the command.
    pub fn sub_add(&self, url: &str) -> Result<()> {
        self.request(&["sub-add", url, "select"])
    }

    /// # Errors
    /// The mpv error for queueing the command.
    pub fn audio_add(&self, url: &str) -> Result<()> {
        self.request(&["audio-add", url, "select"])
    }

    /// # Errors
    /// The mpv error for queueing the command.
    pub fn load_file(
        &self,
        url: &str,
        start_secs: f64,
        audio: AudioSelection,
        load_id: ReplyUserdata,
    ) -> Result<()> {
        // Track selection is owned by Jellyfin. With track-auto-selection=no,
        // mpv silently drops aid/vid/sid in loadfile options (loadfile.c
        // skips select_default_track entirely). Load the file *paused* with
        // no selectors and apply the intended ids via property writes after
        // FILE_LOADED. The async writes + final pause=false are
        // FIFO-ordered on mpv's core thread, so playback only begins after
        // track-switch reinits land.
        let mut options = format!("start={start_secs},pause=yes");
        if audio == AudioSelection::Demuxer {
            options.push_str(",track-auto-selection=yes");
        }
        let command = Command::new(["loadfile", url, "replace", "-1", &options])
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))?;
        self.command_async(load_id, &command)
    }

    /// # Errors
    /// The mpv error for the first request mpv did not queue.
    pub fn apply_track_selection_and_play(&self, tracks: &TrackSelection) -> Result<()> {
        self.set_track("vid", tracks.video)?;
        if let AudioSelection::Track(id) = tracks.audio {
            self.set_audio_track(id)?;
        }
        self.set_subtitle_track(tracks.subtitle)?;
        if let Some(url) = &tracks.external_audio_url {
            self.audio_add(url)?;
        }
        if let Some(url) = &tracks.external_sub_url {
            self.sub_add(url)?;
        }
        self.play()
    }

    /// # Errors
    /// `MPV_ERROR_INVALID_PARAMETER` when `mode` is not `auto`, `cover` or
    /// `fill`, or the mpv error for queueing the write.
    pub fn set_aspect_mode(&self, mode: &str) -> Result<()> {
        let (keepaspect, panscan) = match mode {
            "auto" => (true, 0.0),
            "cover" => (true, 1.0),
            "fill" => (false, 0.0),
            _ => {
                return Err(Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER));
            }
        };
        self.set_flag("keepaspect", keepaspect)?;
        self.set_double("panscan", panscan)
    }

    /// # Errors
    /// The mpv error for queueing the write.
    pub fn set_fullscreen(&self, v: bool) -> Result<()> {
        self.set_flag("fullscreen", v)
    }

    /// # Errors
    /// The mpv error for queueing the command.
    pub fn toggle_fullscreen(&self) -> Result<()> {
        self.request(&["cycle", "fullscreen"])
    }

    /// # Errors
    /// The mpv error for queueing the write.
    pub fn set_window_minimized(&self, v: bool) -> Result<()> {
        self.set_flag("window-minimized", v)
    }

    /// # Errors
    /// The mpv error for queueing the write.
    pub fn set_window_maximized(&self, v: bool) -> Result<()> {
        self.set_flag("window-maximized", v)
    }

    /// # Errors
    /// The mpv error for queueing the write.
    pub fn set_force_window_position(&self, v: bool) -> Result<()> {
        self.set_flag("force-window-position", v)
    }

    /// # Errors
    /// The mpv error for queueing the write.
    pub fn set_geometry(&self, geometry: &str) -> Result<()> {
        self.set_string("geometry", geometry)
    }

    /// Enqueues an async read of mpv's `background-color` on the core dispatch
    /// queue; never parks the caller on mpv's core lock.
    ///
    /// The answer arrives as a `GetPropertyReply` tagged
    /// [`BACKGROUND_COLOR_REPLY`]; decode it with
    /// [`background_color_from_reply`].
    ///
    /// # Errors
    /// The mpv error for queueing the read; no reply follows.
    pub fn request_background_color(&self) -> Result<()> {
        self.request_property(
            BACKGROUND_COLOR_REPLY,
            "background-color",
            sys::mpv_format::MPV_FORMAT_STRING,
        )
    }

    /// Async `background-color` write; mpv answers with a `SetPropertyReply`
    /// tagged [`STARTUP_BACKGROUND_SET_REPLY`] once it has been applied.
    ///
    /// # Errors
    /// The mpv error for queueing the write; no reply follows.
    pub fn set_startup_background_color(&self, color: Rgb) -> Result<()> {
        self.set_property_string_async(
            STARTUP_BACKGROUND_SET_REPLY,
            "background-color",
            &color.to_string(),
        )
    }

    /// # Errors
    /// The mpv error for queueing the command.
    pub fn quit_on_window_close(&self) -> Result<()> {
        self.request(&["keybind", "CLOSE_WIN", "quit"])
    }
}
