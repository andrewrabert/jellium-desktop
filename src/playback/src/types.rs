//! Pure data types shared between the state machine and coordinator.
//!
//! These are internal Rust types.

use jfn_mpv::api::TrackSelection;

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
pub enum MediaType {
    #[default]
    Unknown = 0,
    Audio = 1,
    Video = 2,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
pub enum PlayerPresence {
    #[default]
    None = 0,
    Present = 1,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
pub enum PlaybackPhase {
    Starting = 0,
    Playing = 1,
    Paused = 2,
    #[default]
    Stopped = 3,
}

impl PlaybackPhase {
    /// Whether media is loaded: every phase but `Stopped`.
    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Starting | Self::Playing | Self::Paused)
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EndReason {
    Eof = 0,
    Error = 1,
    Canceled = 2,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaMetadata {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub track_number: i32,
    pub duration_us: i64,
    pub art_url: String,
    pub art_data_uri: String,
    pub media_type: MediaType,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlaybackBufferedRange {
    pub start_ticks: i64,
    pub end_ticks: i64,
}

/// Whether the window is fullscreen, and when it is, the maximized state to
/// restore on leaving it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ScreenMode {
    #[default]
    Windowed,
    Fullscreen {
        was_maximized: bool,
    },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlaybackSnapshot {
    pub presence: PlayerPresence,
    pub phase: PlaybackPhase,
    pub seeking: bool,
    pub buffering: bool,
    pub media_type: MediaType,
    pub position_us: i64,
    pub variant_switch_pending: bool,
    pub rate: f64,
    pub duration_us: i64,
    pub screen: ScreenMode,
    pub display_hz: f64,
    pub buffered: Vec<PlaybackBufferedRange>,
}

impl PlaybackSnapshot {
    pub(crate) fn fresh() -> Self {
        Self {
            rate: 1.0,
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlaybackEventKind {
    Started {
        load_id: Option<u64>,
    },
    Paused {
        load_id: Option<u64>,
    },
    Finished {
        load_id: Option<u64>,
    },
    Canceled {
        load_id: Option<u64>,
    },
    Error {
        load_id: Option<u64>,
        message: String,
    },
    SeekingChanged {
        load_id: Option<u64>,
        seeking: bool,
    },
    BufferingChanged {
        buffering: bool,
    },
    MediaTypeChanged,
    TrackLoaded {
        load_id: Option<u64>,
    },
    PositionChanged,
    DurationChanged,
    RateChanged,
    FullscreenChanged,
    BufferedRangesChanged,
    DisplayHzChanged,
    MetadataChanged(MediaMetadata),
    ArtworkChanged(String),
    QueueCapsChanged {
        can_go_next: bool,
        can_go_prev: bool,
    },
    Seeked,
}

#[derive(Clone, Debug)]
pub struct PlaybackEvent {
    pub kind: PlaybackEventKind,
    pub snapshot: PlaybackSnapshot,
}

impl PlaybackEvent {
    pub(crate) fn new(kind: PlaybackEventKind) -> Self {
        Self {
            kind,
            snapshot: PlaybackSnapshot::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebTransport {
    Next,
    Previous,
    SeekToMs(i64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlaybackAction {
    ApplyTrackSelectionAndPlay(TrackSelection),
    WebTransport(WebTransport),
}
