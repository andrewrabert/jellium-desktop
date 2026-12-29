//! Digests mpv events into coordinator inputs.
//!
//! Consumes [`mpv::Event`] values from the Rust event loop and produces
//! coordinator [`Input`]s plus a couple of side outputs that don't fit
//! the [`Input`] vocabulary (the window-extent mirror for the
//! geometry-save cache).
//!
//! Per-process state (fullscreen, `window_max`, `display_hz`)
//! lives in [`IngestState`] so multiple
//! ingest calls observe the same change-suppression behavior.
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use jfn_mpv::{Event, ObserveId, PropertyValue};
use jfn_platform_abi::{
    ExtentError, LogicalSize, PhysicalSize, Scale, WindowExtent, WindowStateError,
};

use crate::coordinator::Input;
use crate::types::{EndReason, PlaybackBufferedRange};

/// Property observe-IDs passed to `mpv_observe_property`.
pub mod observe_id {
    pub const OSD_DIMS: u64 = 2;
    pub const FULLSCREEN: u64 = 3;
    pub const PAUSE: u64 = 4;
    pub const TIME_POS: u64 = 5;
    pub const DURATION: u64 = 6;
    pub const SPEED: u64 = 7;
    pub const SEEKING: u64 = 8;
    pub const DISPLAY_FPS: u64 = 9;
    pub const CACHE_STATE: u64 = 10;
    pub const WINDOW_MAX: u64 = 11;
    pub const PAUSED_FOR_CACHE: u64 = 13;
    pub const CORE_IDLE: u64 = 14;
    pub const VIDEO_FRAME_INFO: u64 = 15;
    pub const WINDOW_ID: u64 = 16;
}

const MAX_BUFFERED_RANGES: usize = 8;

#[derive(Debug, thiserror::Error)]
pub enum IngestError {
    #[error(transparent)]
    OsdDimsRange(#[from] std::num::TryFromIntError),
    #[error(transparent)]
    OsdDimsExtent(#[from] ExtentError),
    #[error("window scale: {0}")]
    Scale(#[from] WindowStateError),
    #[error("mpv refused a request: {0}")]
    Refused(#[from] jfn_mpv::Error),
    #[error("mpv reported a malformed {0}")]
    Malformed(&'static str),
    #[error("mpv ended a file for the unknown reason {0}")]
    EndFileReason(i64),
    #[error("mpv dropped events: its event queue overflowed")]
    QueueOverflow,
}

/// Caller-provided platform hooks. Implementations stay outside this crate so
/// jfn-playback doesn't grow a platform dep.
pub trait IngestCtx {
    /// The display scale the platform reports.
    fn scale(&self) -> Result<Scale, WindowStateError>;

    /// The app window's logical size where the OS, not mpv's
    /// `osd-dimensions`, is the authority for it.
    fn os_logical_size(&self) -> Option<LogicalSize>;
}

/// One ingest-loop output. Most map to coordinator inputs; the two side
/// variants exist because the prior C++ path didn't route them through
/// the dispatcher queue either.
#[derive(Debug)]
pub enum IngestOut {
    Input(Input),
    /// The window-extent cell was rewritten; the driver wakes the
    /// platform-abi window subscribers, which pull the new snapshot.
    WindowExtentChanged,
    /// mpv replaced its native VO window (e.g. a `d3d11-flip` change). The
    /// driver hands the new handle to the platform to rebind to it.
    WindowHandleChanged(i64),
    /// Terminal: libmpv has shut down. Caller breaks out of the event
    /// loop and triggers the rest of the app's teardown.
    Shutdown,
}

/// Shared atomic cache of last-observed values. Digest functions use it to
/// suppress duplicate emissions (display-fps), and external readers
/// (`fullscreen`, `window_maximized`, `display_hz`) see the current state
/// without round-tripping through the coordinator snapshot.
#[derive(Debug, Default)]
pub struct IngestState {
    fullscreen: AtomicBool,
    window_maximized: AtomicBool,
    /// Last known window extent, written whole by the osd-dimensions
    /// digest.
    extent: parking_lot::Mutex<Option<WindowExtent>>,
    /// Last observed display refresh rate, stored as its `f64` bit pattern.
    display_hz: AtomicU64,
    /// mpv's native window handle; `0` until the VO has a window.
    window_id: AtomicI64,
}

impl IngestState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn fullscreen(&self) -> bool {
        self.fullscreen.load(Ordering::Relaxed)
    }
    pub fn window_maximized(&self) -> bool {
        self.window_maximized.load(Ordering::Relaxed)
    }
    pub fn window_extent(&self) -> Option<WindowExtent> {
        *self.extent.lock()
    }
    pub(crate) fn set_window_extent(&self, extent: WindowExtent) {
        *self.extent.lock() = Some(extent);
    }
    pub fn display_hz(&self) -> f64 {
        f64::from_bits(self.display_hz.load(Ordering::Relaxed))
    }
    pub fn set_display_hz(&self, hz: f64) {
        self.display_hz.store(hz.to_bits(), Ordering::Relaxed);
    }
    /// mpv's native window handle as last reported by `window-id`; `None`
    /// until mpv's VO has a window.
    pub fn window_id(&self) -> Option<i64> {
        let id = self.window_id.load(Ordering::Relaxed);
        (id != 0).then_some(id)
    }
}

/// Decode one [`Event`] into zero or more [`IngestOut`]s.
/// Re-exported under stable FFI-facing name for [`crate::ingest_driver`].
pub fn ingest_event_for_ffi<C: IngestCtx>(
    event: &Event,
    state: &IngestState,
    ctx: &C,
) -> Result<Vec<IngestOut>, IngestError> {
    ingest(event, state, ctx)
}

/// Run only the property-digest path. Used by the Wayland fast path
/// that synthesizes osd-dimension updates outside the mpv event stream.
pub fn ingest_property_for_ffi<C: IngestCtx>(
    id: ObserveId,
    value: &PropertyValue,
    state: &IngestState,
    ctx: &C,
) -> Result<Vec<IngestOut>, IngestError> {
    digest_property(id, value, state, ctx)
}

pub fn ingest<C: IngestCtx>(
    event: &Event,
    state: &IngestState,
    ctx: &C,
) -> Result<Vec<IngestOut>, IngestError> {
    Ok(match event {
        Event::Shutdown => vec![IngestOut::Shutdown],
        Event::StartFile { playlist_entry_id } => vec![IngestOut::Input(Input::StartFile {
            playlist_entry_id: *playlist_entry_id,
        })],
        Event::FileLoaded => vec![IngestOut::Input(Input::FileLoaded)],
        Event::EndFile {
            reason,
            playlist_entry_id,
            inserted_entries,
        } => vec![IngestOut::Input(end_file_input(
            reason,
            *playlist_entry_id,
            inserted_entries.clone(),
        )?)],
        Event::QueueOverflow => return Err(IngestError::QueueOverflow),
        Event::PropertyChange { id, value, .. } => digest_property(*id, value, state, ctx)?,
        Event::GetPropertyReply { error, .. } | Event::SetPropertyReply { error, .. } => {
            jfn_mpv::check(*error)?;
            Vec::new()
        }
        Event::CommandReply {
            reply,
            error,
            result,
        } => {
            jfn_mpv::check(*error)?;
            if *reply != jfn_mpv::FIRE_AND_FORGET_REPLY
                && let Some(playlist_entry_id) = loadfile_playlist_entry_id(result)
            {
                vec![IngestOut::Input(Input::LoadAccepted {
                    load_id: *reply,
                    playlist_entry_id,
                })]
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    })
}

fn loadfile_playlist_entry_id(result: &jfn_mpv::Node) -> Option<i64> {
    let jfn_mpv::Node::Map(entries) = result else {
        return None;
    };
    entries.iter().find_map(|(k, v)| match (k.as_str(), v) {
        ("playlist_entry_id", jfn_mpv::Node::Int(id)) if *id > 0 => Some(*id),
        _ => None,
    })
}

fn end_file_input(
    reason: &jfn_mpv::EndFileReason,
    playlist_entry_id: Option<i64>,
    inserted_entries: Option<Range<i64>>,
) -> Result<Input, IngestError> {
    use jfn_mpv::EndFileReason as R;
    Ok(match reason {
        R::Eof | R::Redirect => Input::EndFile {
            reason: EndReason::Eof,
            error_message: String::new(),
            playlist_entry_id,
            inserted_entries,
        },
        R::Stop | R::Quit => Input::EndFile {
            reason: EndReason::Canceled,
            error_message: String::new(),
            playlist_entry_id,
            inserted_entries,
        },
        R::Error(e) => Input::EndFile {
            reason: EndReason::Error,
            error_message: e.to_string(),
            playlist_entry_id,
            inserted_entries,
        },
        R::Unknown(reason) => return Err(IngestError::EndFileReason(*reason)),
    })
}

fn digest_property<C: IngestCtx>(
    id: ObserveId,
    value: &PropertyValue,
    state: &IngestState,
    ctx: &C,
) -> Result<Vec<IngestOut>, IngestError> {
    use observe_id::{
        CACHE_STATE, CORE_IDLE, DISPLAY_FPS, DURATION, FULLSCREEN, OSD_DIMS, PAUSE,
        PAUSED_FOR_CACHE, SEEKING, SPEED, TIME_POS, VIDEO_FRAME_INFO, WINDOW_ID, WINDOW_MAX,
    };
    Ok(match id {
        OSD_DIMS => digest_osd_dims(value, state, ctx)?,
        PAUSE => as_flag("pause", value)?
            .map_or_default(|f| vec![IngestOut::Input(Input::PauseChanged(f))]),
        TIME_POS => as_double("time-pos", value)?
            .map_or_default(|d| vec![IngestOut::Input(Input::Position((d * 1_000_000.0) as i64))]),
        DURATION => as_double("duration", value)?
            .map_or_default(|d| vec![IngestOut::Input(Input::Duration((d * 1_000_000.0) as i64))]),
        FULLSCREEN => as_flag("fullscreen", value)?.map_or_else(Vec::new, |f| {
            state.fullscreen.store(f, Ordering::Relaxed);
            vec![IngestOut::Input(Input::Fullscreen {
                fullscreen: f,
                was_maximized: f && state.window_maximized(),
            })]
        }),
        SPEED => {
            as_double("speed", value)?.map_or_default(|d| vec![IngestOut::Input(Input::Speed(d))])
        }
        SEEKING => as_flag("seeking", value)?
            .map_or_default(|f| vec![IngestOut::Input(Input::SeekingChanged(f))]),
        PAUSED_FOR_CACHE => as_flag("paused-for-cache", value)?
            .map_or_default(|f| vec![IngestOut::Input(Input::PausedForCache(f))]),
        CORE_IDLE => as_flag("core-idle", value)?
            .map_or_default(|f| vec![IngestOut::Input(Input::CoreIdle(f))]),
        VIDEO_FRAME_INFO => vec![IngestOut::Input(Input::VideoFrameAvailable(!matches!(
            value,
            PropertyValue::None
        )))],
        WINDOW_ID => match *value {
            PropertyValue::None => Vec::new(),
            PropertyValue::Int(id) => {
                let previous = state.window_id();
                state.window_id.store(id, Ordering::Relaxed);
                if state.window_id() == previous {
                    Vec::new()
                } else {
                    vec![IngestOut::WindowHandleChanged(id)]
                }
            }
            _ => return Err(IngestError::Malformed("window-id")),
        },
        WINDOW_MAX => {
            if let Some(f) = as_flag("window-maximized", value)? {
                state.window_maximized.store(f, Ordering::Relaxed);
            }
            Vec::new()
        }
        DISPLAY_FPS => {
            let Some(fps) = as_double("display-fps", value)? else {
                return Ok(Vec::new());
            };
            if fps.total_cmp(&state.display_hz()).is_eq() {
                return Ok(Vec::new());
            }
            state.set_display_hz(fps);
            vec![IngestOut::Input(Input::DisplayHz(fps))]
        }
        CACHE_STATE => digest_cache_state(value)?,
        _ => Vec::new(),
    })
}

fn digest_osd_dims<C: IngestCtx>(
    value: &PropertyValue,
    state: &IngestState,
    ctx: &C,
) -> Result<Vec<IngestOut>, IngestError> {
    const PROPERTY: &str = "osd-dimensions";
    let node = match value {
        PropertyValue::None => return Ok(Vec::new()),
        PropertyValue::Node(node) => node,
        _ => return Err(IngestError::Malformed(PROPERTY)),
    };
    let (Some(w), Some(h)) = (
        node.get("w").and_then(jfn_mpv::Node::as_int),
        node.get("h").and_then(jfn_mpv::Node::as_int),
    ) else {
        return Err(IngestError::Malformed(PROPERTY));
    };
    if w <= 0 || h <= 0 {
        return Ok(Vec::new());
    }
    let (w, h) = (i32::try_from(w)?, i32::try_from(h)?);
    let physical = PhysicalSize { w, h };
    let scale = ctx.scale()?;
    let extent = ctx
        .os_logical_size()
        .filter(|l| l.w > 0 && l.h > 0)
        .map_or_else(
            || WindowExtent::new(physical, scale, physical.to_logical(scale)?),
            |logical| extent_at(scale, logical),
        );
    let extent = extent?;
    state.set_window_extent(extent);
    Ok(vec![IngestOut::WindowExtentChanged])
}

/// The extent a reported scale and an exact logical content size name; the
/// physical size is the single conversion of the logical one.
pub fn extent_at(scale: Scale, logical: LogicalSize) -> Result<WindowExtent, ExtentError> {
    WindowExtent::new(logical.to_physical(scale)?, scale, logical)
}

fn digest_cache_state(value: &PropertyValue) -> Result<Vec<IngestOut>, IngestError> {
    const PROPERTY: &str = "demuxer-cache-state";
    let node = match value {
        PropertyValue::None => return Ok(Vec::new()),
        PropertyValue::Node(node) => node,
        _ => return Err(IngestError::Malformed(PROPERTY)),
    };
    let Some(ranges) = node.get("seekable-ranges") else {
        return Ok(Vec::new());
    };
    let arr = ranges.as_array().ok_or(IngestError::Malformed(PROPERTY))?;
    let mut ranges = Vec::with_capacity(arr.len().min(MAX_BUFFERED_RANGES));
    for range in arr.iter().take(MAX_BUFFERED_RANGES) {
        let (Some(start), Some(end)) = (
            range.get("start").and_then(jfn_mpv::Node::as_double),
            range.get("end").and_then(jfn_mpv::Node::as_double),
        ) else {
            return Err(IngestError::Malformed(PROPERTY));
        };
        ranges.push(PlaybackBufferedRange {
            start_ticks: (start * 10_000_000.0) as i64,
            end_ticks: (end * 10_000_000.0) as i64,
        });
    }
    Ok(vec![IngestOut::Input(Input::BufferedRanges(ranges))])
}

const fn as_flag(property: &'static str, v: &PropertyValue) -> Result<Option<bool>, IngestError> {
    match v {
        PropertyValue::None => Ok(None),
        PropertyValue::Flag(f) => Ok(Some(*f)),
        _ => Err(IngestError::Malformed(property)),
    }
}

const fn as_double(property: &'static str, v: &PropertyValue) -> Result<Option<f64>, IngestError> {
    match v {
        PropertyValue::None => Ok(None),
        PropertyValue::Double(d) => Ok(Some(*d)),
        _ => Err(IngestError::Malformed(property)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jfn_mpv::Node;
    use jfn_platform_abi::{COVERED_SCALES, Unrepresentable};

    struct TestCtx {
        scale: Scale,
        mac: Option<LogicalSize>,
    }
    impl IngestCtx for TestCtx {
        fn scale(&self) -> Result<Scale, WindowStateError> {
            Ok(self.scale)
        }
        fn os_logical_size(&self) -> Option<LogicalSize> {
            self.mac
        }
    }

    fn ratio(numerator: u64, denominator: u64) -> Option<Scale> {
        Scale::from_ratio(numerator, std::num::NonZeroU64::new(denominator)?)
    }

    fn ctx(scale: Scale) -> TestCtx {
        TestCtx { scale, mac: None }
    }

    fn ingest_ok(event: &Event, state: &IngestState, ctx: &TestCtx) -> Vec<IngestOut> {
        ingest(event, state, ctx).unwrap()
    }

    fn prop(id: u64, value: PropertyValue) -> Event {
        Event::PropertyChange {
            id,
            name: String::new(),
            value,
        }
    }

    #[test]
    fn pause_flag_round_trips() {
        let state = IngestState::new();
        let out = ingest_ok(
            &prop(observe_id::PAUSE, PropertyValue::Flag(true)),
            &state,
            &ctx(Scale::ONE),
        );
        assert_eq!(out.len(), 1);
        matches!(out[0], IngestOut::Input(Input::PauseChanged(true)));
    }

    #[test]
    fn time_pos_scales_to_microseconds() {
        let state = IngestState::new();
        let out = ingest_ok(
            &prop(observe_id::TIME_POS, PropertyValue::Double(1.5)),
            &state,
            &ctx(Scale::ONE),
        );
        let IngestOut::Input(Input::Position(p)) = &out[0] else {
            panic!("expected Position");
        };
        assert_eq!(*p, 1_500_000);
    }

    #[test]
    fn window_replacement_is_observed_without_rebinding_repeated_handles() {
        let state = IngestState::new();
        for id in [101, 202] {
            let out = ingest_ok(
                &prop(observe_id::WINDOW_ID, PropertyValue::Int(id)),
                &state,
                &ctx(Scale::ONE),
            );
            assert!(matches!(out.as_slice(), [IngestOut::WindowHandleChanged(got)] if *got == id));
            assert_eq!(state.window_id(), Some(id));
            assert!(
                ingest_ok(
                    &prop(observe_id::WINDOW_ID, PropertyValue::Int(id)),
                    &state,
                    &ctx(Scale::ONE)
                )
                .is_empty()
            );
        }
    }

    #[test]
    fn fullscreen_carries_maximized_when_entering() {
        let state = IngestState::new();
        // Window first reports maximized true.
        let _ = ingest_ok(
            &prop(observe_id::WINDOW_MAX, PropertyValue::Flag(true)),
            &state,
            &ctx(Scale::ONE),
        );
        let out = ingest_ok(
            &prop(observe_id::FULLSCREEN, PropertyValue::Flag(true)),
            &state,
            &ctx(Scale::ONE),
        );
        let IngestOut::Input(Input::Fullscreen {
            fullscreen,
            was_maximized,
        }) = out[0]
        else {
            panic!("expected Fullscreen");
        };
        assert!(fullscreen);
        assert!(was_maximized);

        // Leaving fullscreen always reports was_maximized = false.
        let out = ingest_ok(
            &prop(observe_id::FULLSCREEN, PropertyValue::Flag(false)),
            &state,
            &ctx(Scale::ONE),
        );
        let IngestOut::Input(Input::Fullscreen {
            fullscreen,
            was_maximized,
        }) = out[0]
        else {
            panic!("expected Fullscreen");
        };
        assert!(!fullscreen);
        assert!(!was_maximized);
        assert!(!state.fullscreen());
    }

    fn digest_dims(state: &IngestState, w: i64, h: i64, scale: Scale) {
        let node = Node::Map(vec![("w".into(), Node::Int(w)), ("h".into(), Node::Int(h))]);
        let _ = ingest_ok(
            &prop(observe_id::OSD_DIMS, PropertyValue::Node(node)),
            state,
            &ctx(scale),
        );
    }

    #[test]
    fn display_fps_suppresses_duplicates() {
        let state = IngestState::new();
        let v = PropertyValue::Double(60.0);
        let out = ingest_ok(
            &prop(observe_id::DISPLAY_FPS, v.clone()),
            &state,
            &ctx(Scale::ONE),
        );
        matches!(out[0], IngestOut::Input(Input::DisplayHz(_)));
        assert_eq!(state.display_hz(), 60.0);
        let out = ingest_ok(&prop(observe_id::DISPLAY_FPS, v), &state, &ctx(Scale::ONE));
        assert!(out.is_empty());
    }

    #[test]
    fn osd_dims_emits_logical_and_pixel_pairs() {
        let state = IngestState::new();
        let node = Node::Map(vec![
            ("w".into(), Node::Int(3840)),
            ("h".into(), Node::Int(2160)),
        ]);
        let observed = ratio(2, 1).map(|two| {
            let out = ingest_ok(
                &prop(observe_id::OSD_DIMS, PropertyValue::Node(node)),
                &state,
                &ctx(two),
            );
            (
                out.len(),
                state
                    .window_extent()
                    .map(|e| (e.physical(), e.logical(), e.scale())),
            )
        });
        assert_eq!(
            observed,
            ratio(2, 1).map(|two| (
                1,
                Some((
                    PhysicalSize { w: 3840, h: 2160 },
                    LogicalSize { w: 1920, h: 1080 },
                    two
                ))
            ))
        );
    }

    #[test]
    fn osd_dims_uses_macos_logical_override() {
        let state = IngestState::new();
        let node = Node::Map(vec![
            ("w".into(), Node::Int(3840)),
            ("h".into(), Node::Int(2160)),
        ]);
        let observed = ratio(2, 1).map(|two| {
            let mut c = ctx(two);
            c.mac = Some(LogicalSize { w: 1280, h: 720 });
            let _ = ingest_ok(
                &prop(observe_id::OSD_DIMS, PropertyValue::Node(node)),
                &state,
                &c,
            );
            state.window_extent().map(|e| (e.logical(), e.physical()))
        });
        assert_eq!(
            observed,
            Some(Some((
                LogicalSize { w: 1280, h: 720 },
                PhysicalSize { w: 2560, h: 1440 }
            )))
        );
    }

    #[test]
    fn the_extent_carries_the_reported_scale_at_every_covered_scale() {
        let logical = LogicalSize { w: 1280, h: 720 };
        let observed: Vec<Result<Option<(Scale, LogicalSize)>, Unrepresentable>> = COVERED_SCALES
            .into_iter()
            .map(|scale| {
                let physical = logical.to_physical(scale)?;
                let state = IngestState::new();
                digest_dims(&state, i64::from(physical.w), i64::from(physical.h), scale);
                Ok(state.window_extent().map(|e| (e.scale(), e.logical())))
            })
            .collect();
        assert_eq!(
            observed,
            COVERED_SCALES.map(|s| Ok(Some((s, logical)))).to_vec()
        );
    }

    #[test]
    fn the_extent_carries_the_host_s_logical_size_verbatim() {
        let logical = LogicalSize { w: 1281, h: 721 };
        let observed: Vec<Result<LogicalSize, ExtentError>> = COVERED_SCALES
            .into_iter()
            .map(|scale| extent_at(scale, logical).map(|e| e.logical()))
            .collect();
        assert_eq!(observed, vec![Ok(logical); COVERED_SCALES.len()]);
    }

    #[test]
    fn mpv_s_pixel_size_survives_a_scale_that_does_not_divide_it() {
        // 1497 / 2.5 rounds to 599; mpv's own 1497 must reach the extent.
        let physical = PhysicalSize { w: 1497, h: 843 };
        let observed = Scale::from_f64(2.5).map(|scale| {
            let state = IngestState::new();
            digest_dims(&state, i64::from(physical.w), i64::from(physical.h), scale);
            state.window_extent().map(|e| e.physical())
        });
        assert_eq!(observed, Some(Some(physical)));
    }

    #[test]
    fn later_digest_overwrites_earlier() {
        let state = IngestState::new();
        let observed = ratio(2, 1).map(|two| {
            digest_dims(&state, 1600, 900, Scale::ONE);
            digest_dims(&state, 1196, 636, two);
            (
                state.window_extent().map(|e| (e.physical(), e.scale())),
                two,
            )
        });
        assert_eq!(
            observed,
            ratio(2, 1).map(|two| (Some((PhysicalSize { w: 1196, h: 636 }, two)), two))
        );
    }

    #[test]
    fn osd_dims_rejects_non_positive() {
        let state = IngestState::new();
        let node = Node::Map(vec![
            ("w".into(), Node::Int(0)),
            ("h".into(), Node::Int(1080)),
        ]);
        let out = ingest_ok(
            &prop(observe_id::OSD_DIMS, PropertyValue::Node(node)),
            &state,
            &ctx(Scale::ONE),
        );
        assert!(out.is_empty());
    }

    #[test]
    fn osd_dims_out_of_range_is_an_error_and_keeps_the_extent() {
        let state = IngestState::new();
        digest_dims(&state, 1600, 900, Scale::ONE);
        let node = Node::Map(vec![
            ("w".into(), Node::Int(i64::from(i32::MAX) + 1)),
            ("h".into(), Node::Int(1080)),
        ]);
        let out = ingest(
            &prop(observe_id::OSD_DIMS, PropertyValue::Node(node)),
            &state,
            &ctx(Scale::ONE),
        );
        assert!(matches!(out, Err(IngestError::OsdDimsRange(_))));
        assert_eq!(
            state.window_extent().map(|e| e.physical()),
            Some(PhysicalSize { w: 1600, h: 900 })
        );
    }

    #[test]
    fn cache_state_extracts_seekable_ranges() {
        let state = IngestState::new();
        let range = Node::Map(vec![
            ("start".into(), Node::Double(0.0)),
            ("end".into(), Node::Double(2.5)),
        ]);
        let root = Node::Map(vec![(
            "seekable-ranges".into(),
            Node::Array(vec![range.clone(), range]),
        )]);
        let out = ingest_ok(
            &prop(observe_id::CACHE_STATE, PropertyValue::Node(root)),
            &state,
            &ctx(Scale::ONE),
        );
        let IngestOut::Input(Input::BufferedRanges(ref r)) = out[0] else {
            panic!("expected BufferedRanges");
        };
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].start_ticks, 0);
        assert_eq!(r[0].end_ticks, 25_000_000);
    }

    #[test]
    fn shutdown_event_returns_terminal() {
        let state = IngestState::new();
        let out = ingest_ok(&Event::Shutdown, &state, &ctx(Scale::ONE));
        assert!(matches!(out[0], IngestOut::Shutdown));
    }

    #[test]
    fn end_file_maps_reason() {
        let state = IngestState::new();
        let out = ingest_ok(
            &Event::EndFile {
                reason: jfn_mpv::EndFileReason::Eof,
                playlist_entry_id: Some(42),
                inserted_entries: None,
            },
            &state,
            &ctx(Scale::ONE),
        );
        let IngestOut::Input(Input::EndFile {
            reason,
            playlist_entry_id,
            ..
        }) = &out[0]
        else {
            panic!();
        };
        assert_eq!(*reason, EndReason::Eof);
        assert_eq!(*playlist_entry_id, Some(42));
    }

    #[test]
    fn loadfile_command_reply_emits_load_accepted() {
        let state = IngestState::new();
        let out = ingest_ok(
            &Event::CommandReply {
                reply: 7,
                error: 0,
                result: jfn_mpv::Node::Map(vec![(
                    "playlist_entry_id".into(),
                    jfn_mpv::Node::Int(101),
                )]),
            },
            &state,
            &ctx(Scale::ONE),
        );
        assert!(matches!(
            out.as_slice(),
            [IngestOut::Input(Input::LoadAccepted {
                load_id: 7,
                playlist_entry_id: 101,
            })]
        ));
    }

    #[test]
    fn file_loaded_emits_input() {
        let state = IngestState::new();
        let out = ingest_ok(&Event::FileLoaded, &state, &ctx(Scale::ONE));
        assert!(matches!(out[0], IngestOut::Input(Input::FileLoaded)));
    }
}
