//! Pure deterministic state machine. No threads, globals, or I/O.

use std::collections::HashMap;
use std::ops::Range;

use jfn_mpv::api::TrackSelection;

use crate::types::{
    EndReason, MediaType, PlaybackAction, PlaybackBufferedRange, PlaybackEvent, PlaybackEventKind,
    PlaybackPhase, PlaybackSnapshot, PlayerPresence, ScreenMode, WebTransport,
};

pub struct PlaybackStateMachine {
    s: PlaybackSnapshot,
    active_load_id: Option<u64>,
    entry_load_ids: HashMap<i64, u64>,
    pending_load: PendingLoad,
    pause_requested: bool,
    stall: Stall,
    frame_available: bool,
    last_known_item_id: String,
    requested_tracks: Option<TrackSelection>,
    pending_actions: Vec<PlaybackAction>,
}

/// State of a queued `loadfile` before mpv adopts it via `StartFile`/`FileLoaded`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum PendingLoad {
    #[default]
    None,
    /// `LoadStarting` arrived while a prior file may still end; swallow that
    /// prior file's non-error `EndFile` and keep `load_id` for `StartFile`.
    Replacing { load_id: Option<u64> },
    /// The prior file has ended; awaiting `StartFile`/`FileLoaded` to adopt `load_id`.
    AwaitingStart { load_id: Option<u64> },
}

impl PendingLoad {
    const fn load_id(self) -> Option<u64> {
        match self {
            Self::None => None,
            Self::Replacing { load_id } | Self::AwaitingStart { load_id } => load_id,
        }
    }

    const fn take_load_id(&mut self) -> Option<u64> {
        let id = self.load_id();
        *self = Self::None;
        id
    }
}

/// What mpv reports as holding playback back; either one means buffering.
#[derive(Clone, Copy, Default)]
struct Stall {
    paused_for_cache: bool,
    core_idle: bool,
}

impl Default for PlaybackStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaybackStateMachine {
    #[must_use]
    pub fn new() -> Self {
        Self {
            s: PlaybackSnapshot::fresh(),
            active_load_id: None,
            entry_load_ids: HashMap::new(),
            pending_load: PendingLoad::None,
            pause_requested: false,
            stall: Stall::default(),
            frame_available: false,
            last_known_item_id: String::new(),
            requested_tracks: None,
            pending_actions: Vec::new(),
        }
    }

    pub fn on_load_accepted(&mut self, load_id: u64, playlist_entry_id: i64) {
        if playlist_entry_id > 0 {
            self.entry_load_ids.insert(playlist_entry_id, load_id);
        }
    }

    pub fn on_start_file(&mut self, playlist_entry_id: Option<i64>) {
        if let Some(entry_id) = playlist_entry_id
            && let Some(id) = self.entry_load_ids.get(&entry_id).copied()
        {
            self.active_load_id = Some(id);
            if self.pending_load.load_id() == Some(id) {
                self.pending_load = PendingLoad::None;
            } else if let PendingLoad::AwaitingStart { load_id } = self.pending_load {
                self.pending_load = PendingLoad::Replacing { load_id };
            }
            self.entry_load_ids.retain(|&entry, _| entry >= entry_id);
        } else if let Some(id) = self.pending_load.take_load_id() {
            self.active_load_id = Some(id);
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> PlaybackSnapshot {
        self.s.clone()
    }

    pub fn consume_actions(&mut self) -> Vec<PlaybackAction> {
        std::mem::take(&mut self.pending_actions)
    }

    pub fn on_file_loaded(&mut self) -> Vec<PlaybackEvent> {
        if matches!(
            (self.active_load_id, self.pending_load.load_id()),
            (Some(active), Some(pending)) if active != pending
        ) {
            return vec![];
        }
        if self.active_load_id.is_none() {
            self.active_load_id = self.pending_load.load_id();
        }
        self.s.presence = PlayerPresence::Present;
        self.s.phase = PlaybackPhase::Starting;
        self.s.seeking = false;
        self.s.buffering = self.stall.paused_for_cache || self.stall.core_idle;
        // variant_switch_pending intentionally NOT cleared — mpv loads
        // paused after FILE_LOADED and the flag must span until the new
        // variant's first frame promotes to Playing.
        self.pending_load = PendingLoad::None;
        self.pause_requested = false;
        self.frame_available = false;
        if let Some(tracks) = self.requested_tracks.take() {
            self.pending_actions
                .push(PlaybackAction::ApplyTrackSelectionAndPlay(tracks));
        }
        vec![PlaybackEvent::new(PlaybackEventKind::TrackLoaded {
            load_id: self.active_load_id,
        })]
    }

    pub fn on_load_starting(
        &mut self,
        load_id: Option<u64>,
        item_id: String,
        tracks: TrackSelection,
    ) -> Vec<PlaybackEvent> {
        self.pending_load = PendingLoad::Replacing { load_id };
        self.requested_tracks = Some(tracks);
        self.s.presence = PlayerPresence::Present;
        self.s.phase = PlaybackPhase::Starting;
        self.s.seeking = false;
        self.s.buffering = self.stall.paused_for_cache || self.stall.core_idle;
        self.s.variant_switch_pending = !item_id.is_empty() && item_id == self.last_known_item_id;
        if !item_id.is_empty() {
            self.last_known_item_id = item_id;
        }
        self.pause_requested = false;
        self.frame_available = false;
        vec![PlaybackEvent::new(PlaybackEventKind::TrackLoaded {
            load_id,
        })]
    }

    pub fn on_pause_changed(&mut self, paused: bool) -> Vec<PlaybackEvent> {
        if self.s.presence == PlayerPresence::None {
            return vec![];
        }
        if self.s.phase == PlaybackPhase::Stopped {
            return vec![];
        }
        self.pause_requested = !paused;

        if paused {
            if self.s.phase == PlaybackPhase::Paused {
                return vec![];
            }
            self.s.phase = PlaybackPhase::Paused;
            return vec![PlaybackEvent::new(PlaybackEventKind::Paused {
                load_id: self.active_load_id,
            })];
        }

        if self.s.phase == PlaybackPhase::Playing {
            return vec![];
        }
        if self.s.phase == PlaybackPhase::Paused {
            let mut out = vec![];
            transition_to_playing(&mut self.s, self.active_load_id, &mut out);
            return out;
        }
        if self.s.phase == PlaybackPhase::Starting {
            if self.s.buffering {
                return vec![];
            }
            if !ready_to_play(self.s.media_type, self.frame_available) {
                return vec![];
            }
            let mut out = vec![];
            transition_to_playing(&mut self.s, self.active_load_id, &mut out);
            return out;
        }
        vec![]
    }

    pub fn on_end_file(
        &mut self,
        reason: EndReason,
        error_message: String,
        playlist_entry_id: Option<i64>,
        inserted_entries: Option<Range<i64>>,
    ) -> Vec<PlaybackEvent> {
        let mut out = vec![];
        let active = self.active_load_id.take();
        let ended_load_id = playlist_entry_id
            .and_then(|entry_id| self.entry_load_ids.remove(&entry_id))
            .or(active);
        let has_inserted_entries = inserted_entries.as_ref().is_some_and(|r| !r.is_empty());
        if let Some(entries) = inserted_entries
            && let Some(id) = ended_load_id
        {
            for entry in entries {
                self.entry_load_ids.insert(entry, id);
            }
        }

        if self.s.seeking {
            self.s.seeking = false;
            out.push(PlaybackEvent::new(PlaybackEventKind::SeekingChanged {
                load_id: ended_load_id,
                seeking: false,
            }));
        }
        if self.s.buffering {
            self.s.buffering = false;
            out.push(PlaybackEvent::new(PlaybackEventKind::BufferingChanged {
                buffering: false,
            }));
        }

        // Playlist redirect (e.g. HLS / m3u8 / pls expansion): mpv replaced
        // this entry with inserted entries and is about to start the first one.
        if reason == EndReason::Eof && has_inserted_entries {
            self.s.presence = PlayerPresence::Present;
            self.s.phase = PlaybackPhase::Starting;
            return out;
        }

        // Track-switch path: a fresh loadfile is replacing the previous file.
        // Eat the EOF/cancel so consumers don't see a Stopped flicker between
        // tracks. Errors still terminate so failures surface to the user.
        if let PendingLoad::Replacing { load_id } = self.pending_load {
            self.pending_load = PendingLoad::AwaitingStart { load_id };
            if reason != EndReason::Error {
                self.s.presence = PlayerPresence::Present;
                self.s.phase = PlaybackPhase::Starting;
                return out;
            }
        } else {
            self.pending_load = PendingLoad::None;
        }

        self.pause_requested = false;
        self.s.presence = PlayerPresence::None;
        self.s.phase = PlaybackPhase::Stopped;
        self.s.position_us = 0;
        self.s.variant_switch_pending = false;
        self.last_known_item_id.clear();

        let terminal = match reason {
            EndReason::Eof => PlaybackEvent::new(PlaybackEventKind::Finished {
                load_id: ended_load_id,
            }),
            EndReason::Canceled => PlaybackEvent::new(PlaybackEventKind::Canceled {
                load_id: ended_load_id,
            }),
            EndReason::Error => PlaybackEvent::new(PlaybackEventKind::Error {
                load_id: ended_load_id,
                message: error_message,
            }),
        };
        out.push(terminal);
        out
    }

    pub fn on_seeking_changed(&mut self, seeking: bool) -> Vec<PlaybackEvent> {
        if !self.s.phase.is_active() {
            return vec![];
        }
        if self.s.seeking == seeking {
            return vec![];
        }
        self.s.seeking = seeking;
        vec![PlaybackEvent::new(PlaybackEventKind::SeekingChanged {
            load_id: self.active_load_id,
            seeking,
        })]
    }

    pub fn on_paused_for_cache(&mut self, pfc: bool) -> Vec<PlaybackEvent> {
        if self.stall.paused_for_cache == pfc {
            return vec![];
        }
        self.stall.paused_for_cache = pfc;
        if !self.s.phase.is_active() {
            return vec![];
        }
        apply_buffering_change(self)
    }

    pub fn on_core_idle(&mut self, core_idle: bool) -> Vec<PlaybackEvent> {
        if self.stall.core_idle == core_idle {
            return vec![];
        }
        self.stall.core_idle = core_idle;
        if !self.s.phase.is_active() {
            return vec![];
        }
        apply_buffering_change(self)
    }

    pub fn on_position(&mut self, position_us: i64) -> Vec<PlaybackEvent> {
        if self.s.position_us == position_us && !self.s.seeking {
            return vec![];
        }
        self.s.position_us = position_us;
        let mut out = vec![];
        if self.s.seeking {
            self.s.seeking = false;
            out.push(PlaybackEvent::new(PlaybackEventKind::SeekingChanged {
                load_id: self.active_load_id,
                seeking: false,
            }));
        }
        out.push(PlaybackEvent::new(PlaybackEventKind::PositionChanged));
        out
    }

    pub fn on_media_type(&mut self, ty: MediaType) -> Vec<PlaybackEvent> {
        if self.s.media_type == ty {
            return vec![];
        }
        self.s.media_type = ty;
        let mut out = vec![PlaybackEvent::new(PlaybackEventKind::MediaTypeChanged)];
        // Switching to Audio relaxes the frame-available gate; promote
        // now if the rest of the conditions are met.
        if self.s.phase == PlaybackPhase::Starting
            && self.pause_requested
            && !self.s.buffering
            && ready_to_play(self.s.media_type, self.frame_available)
        {
            transition_to_playing(&mut self.s, self.active_load_id, &mut out);
        }
        out
    }

    pub fn on_video_frame_available(&mut self, available: bool) -> Vec<PlaybackEvent> {
        if self.frame_available == available {
            return vec![];
        }
        self.frame_available = available;
        if !available {
            return vec![];
        }
        if self.s.phase != PlaybackPhase::Starting {
            return vec![];
        }
        if !self.pause_requested {
            return vec![];
        }
        if self.s.buffering {
            return vec![];
        }
        let mut out = vec![];
        transition_to_playing(&mut self.s, self.active_load_id, &mut out);
        out
    }

    pub fn on_speed(&mut self, rate: f64) -> Vec<PlaybackEvent> {
        if self.s.rate.total_cmp(&rate).is_eq() {
            return vec![];
        }
        self.s.rate = rate;
        vec![PlaybackEvent::new(PlaybackEventKind::RateChanged)]
    }

    pub fn on_duration(&mut self, duration_us: i64) -> Vec<PlaybackEvent> {
        if self.s.duration_us == duration_us {
            return vec![];
        }
        self.s.duration_us = duration_us;
        vec![PlaybackEvent::new(PlaybackEventKind::DurationChanged)]
    }

    pub fn on_fullscreen(&mut self, fullscreen: bool, was_maximized: bool) -> Vec<PlaybackEvent> {
        if matches!(self.s.screen, ScreenMode::Fullscreen { .. }) == fullscreen {
            return vec![];
        }
        self.s.screen = if fullscreen {
            ScreenMode::Fullscreen { was_maximized }
        } else {
            ScreenMode::Windowed
        };
        vec![PlaybackEvent::new(PlaybackEventKind::FullscreenChanged)]
    }

    pub fn on_buffered_ranges(&mut self, ranges: Vec<PlaybackBufferedRange>) -> Vec<PlaybackEvent> {
        if ranges == self.s.buffered {
            return vec![];
        }
        self.s.buffered = ranges;
        vec![PlaybackEvent::new(PlaybackEventKind::BufferedRangesChanged)]
    }

    pub fn on_web_transport(&mut self, transport: WebTransport) {
        self.pending_actions
            .push(PlaybackAction::WebTransport(transport));
    }

    pub fn on_display_hz(&mut self, hz: f64) -> Vec<PlaybackEvent> {
        if self.s.display_hz.total_cmp(&hz).is_eq() {
            return vec![];
        }
        self.s.display_hz = hz;
        vec![PlaybackEvent::new(PlaybackEventKind::DisplayHzChanged)]
    }
}

fn ready_to_play(ty: MediaType, frame_available: bool) -> bool {
    ty != MediaType::Video || frame_available
}

fn transition_to_playing(
    s: &mut PlaybackSnapshot,
    load_id: Option<u64>,
    out: &mut Vec<PlaybackEvent>,
) {
    s.phase = PlaybackPhase::Playing;
    s.variant_switch_pending = false;
    out.push(PlaybackEvent::new(PlaybackEventKind::Started { load_id }));
}

fn apply_buffering_change(sm: &mut PlaybackStateMachine) -> Vec<PlaybackEvent> {
    let (pause_requested, frame_available, load_id) =
        (sm.pause_requested, sm.frame_available, sm.active_load_id);
    let combined = sm.stall.paused_for_cache || sm.stall.core_idle;
    let s = &mut sm.s;
    if s.buffering == combined {
        return vec![];
    }
    s.buffering = combined;

    let mut out = vec![PlaybackEvent::new(PlaybackEventKind::BufferingChanged {
        buffering: combined,
    })];

    if !combined
        && s.phase == PlaybackPhase::Starting
        && pause_requested
        && ready_to_play(s.media_type, frame_available)
    {
        transition_to_playing(s, load_id, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use jfn_mpv::api::AudioSelection;

    fn tracks(audio: i64) -> TrackSelection {
        TrackSelection {
            video: 1,
            audio: AudioSelection::Track(audio),
            subtitle: 0,
            external_audio_url: None,
            external_sub_url: None,
        }
    }

    fn has_started(events: &[PlaybackEvent]) -> bool {
        events
            .iter()
            .any(|e| matches!(e.kind, PlaybackEventKind::Started { .. }))
    }

    fn has_paused(events: &[PlaybackEvent]) -> bool {
        events
            .iter()
            .any(|e| matches!(e.kind, PlaybackEventKind::Paused { .. }))
    }

    fn has_finished(events: &[PlaybackEvent]) -> bool {
        events
            .iter()
            .any(|e| matches!(e.kind, PlaybackEventKind::Finished { .. }))
    }

    fn has_canceled(events: &[PlaybackEvent]) -> bool {
        events
            .iter()
            .any(|e| matches!(e.kind, PlaybackEventKind::Canceled { .. }))
    }

    fn has_error(events: &[PlaybackEvent]) -> bool {
        events
            .iter()
            .any(|e| matches!(e.kind, PlaybackEventKind::Error { .. }))
    }

    fn has_track_loaded(events: &[PlaybackEvent]) -> bool {
        events
            .iter()
            .any(|e| matches!(e.kind, PlaybackEventKind::TrackLoaded { .. }))
    }

    #[test]
    fn default_snapshot_stopped_absent() {
        let sm = PlaybackStateMachine::new();
        let s = sm.snapshot();
        assert_eq!(s.presence, PlayerPresence::None);
        assert_eq!(s.phase, PlaybackPhase::Stopped);
        assert!(!s.seeking);
        assert!(!s.buffering);
        assert_eq!(s.media_type, MediaType::Unknown);
        assert_eq!(s.position_us, 0);
    }

    #[test]
    fn file_loaded_emits_track_loaded() {
        let mut sm = PlaybackStateMachine::new();
        let out = sm.on_file_loaded();
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].kind,
            PlaybackEventKind::TrackLoaded { load_id: None }
        );
        let s = sm.snapshot();
        assert_eq!(s.presence, PlayerPresence::Present);
        assert_eq!(s.phase, PlaybackPhase::Starting);
    }

    #[test]
    fn load_starting_emits_track_loaded() {
        let mut sm = PlaybackStateMachine::new();
        let out = sm.on_load_starting(None, String::new(), tracks(2));
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].kind,
            PlaybackEventKind::TrackLoaded { load_id: None }
        );
        let s = sm.snapshot();
        assert_eq!(s.presence, PlayerPresence::Present);
        assert_eq!(s.phase, PlaybackPhase::Starting);
    }

    #[test]
    fn file_loaded_applies_the_tracks_of_the_latest_load_once() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_load_starting(None, "item-A".into(), tracks(2));
        sm.on_load_starting(None, "item-B".into(), tracks(3));
        sm.on_end_file(EndReason::Canceled, String::new(), None, None);
        sm.on_file_loaded();
        assert_eq!(
            sm.consume_actions(),
            [PlaybackAction::ApplyTrackSelectionAndPlay(tracks(3))]
        );
        sm.on_file_loaded();
        assert_eq!(sm.consume_actions(), []);
    }

    #[test]
    fn position_seed_survives_file_loaded() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_load_starting(None, String::new(), tracks(2));
        sm.on_position(5_000_000);
        assert_eq!(sm.snapshot().position_us, 5_000_000);
        sm.on_file_loaded();
        assert_eq!(sm.snapshot().position_us, 5_000_000);
    }

    #[test]
    fn track_switch_preserves_seeded_position() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_file_loaded();
        sm.on_pause_changed(false);
        sm.on_position(1_000_000);

        sm.on_load_starting(None, String::new(), tracks(2));
        sm.on_position(8_000_000);
        let out = sm.on_end_file(EndReason::Eof, String::new(), None, None);
        assert!(!has_finished(&out));
        assert_eq!(sm.snapshot().position_us, 8_000_000);
        sm.on_file_loaded();
        assert_eq!(sm.snapshot().position_us, 8_000_000);
    }

    #[test]
    fn variant_switch_first_load_then_same_id_reload() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_load_starting(None, "item-A".into(), tracks(2));
        assert!(!sm.snapshot().variant_switch_pending);
        sm.on_file_loaded();
        assert!(!sm.snapshot().variant_switch_pending);
        sm.on_pause_changed(false);
        assert_eq!(sm.snapshot().phase, PlaybackPhase::Playing);

        sm.on_load_starting(None, "item-A".into(), tracks(2));
        assert!(sm.snapshot().variant_switch_pending);
        sm.on_file_loaded();
        assert!(sm.snapshot().variant_switch_pending);
        sm.on_pause_changed(false);
        assert_eq!(sm.snapshot().phase, PlaybackPhase::Playing);
        assert!(!sm.snapshot().variant_switch_pending);
    }

    #[test]
    fn variant_switch_cleared_by_started_from_buffering_clear() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_load_starting(None, "item-A".into(), tracks(2));
        sm.on_file_loaded();
        sm.on_pause_changed(false);

        sm.on_load_starting(None, "item-A".into(), tracks(2));
        sm.on_file_loaded();
        assert!(sm.snapshot().variant_switch_pending);
        sm.on_paused_for_cache(true);
        sm.on_pause_changed(false);
        assert!(sm.snapshot().variant_switch_pending);
        let out = sm.on_paused_for_cache(false);
        assert!(has_started(&out));
        assert!(!sm.snapshot().variant_switch_pending);
    }

    #[test]
    fn variant_switch_cleared_by_terminal() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_load_starting(None, "item-A".into(), tracks(2));
        sm.on_file_loaded();
        sm.on_pause_changed(false);
        sm.on_load_starting(None, "item-A".into(), tracks(2));
        assert!(sm.snapshot().variant_switch_pending);
        sm.on_end_file(EndReason::Error, "boom".into(), None, None);
        assert!(!sm.snapshot().variant_switch_pending);
    }

    #[test]
    fn variant_switch_false_on_different_id() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_load_starting(None, "item-A".into(), tracks(2));
        sm.on_file_loaded();
        sm.on_load_starting(None, "item-B".into(), tracks(2));
        assert!(!sm.snapshot().variant_switch_pending);
    }

    #[test]
    fn variant_switch_empty_id_never_marks() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_load_starting(None, String::new(), tracks(2));
        sm.on_file_loaded();
        sm.on_load_starting(None, String::new(), tracks(2));
        assert!(!sm.snapshot().variant_switch_pending);
    }

    #[test]
    fn variant_switch_terminal_clears_identity() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_load_starting(None, "item-A".into(), tracks(2));
        sm.on_file_loaded();
        sm.on_pause_changed(false);
        sm.on_end_file(EndReason::Eof, String::new(), None, None);
        sm.on_load_starting(None, "item-A".into(), tracks(2));
        assert!(!sm.snapshot().variant_switch_pending);
    }

    #[test]
    fn pending_load_swallows_eof() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_file_loaded();
        sm.on_pause_changed(false);
        assert_eq!(sm.snapshot().phase, PlaybackPhase::Playing);

        sm.on_load_starting(None, String::new(), tracks(2));
        let out = sm.on_end_file(EndReason::Eof, String::new(), None, None);
        assert!(!has_finished(&out));
        assert!(!has_canceled(&out));
        let s = sm.snapshot();
        assert_eq!(s.presence, PlayerPresence::Present);
        assert_eq!(s.phase, PlaybackPhase::Starting);

        let loaded = sm.on_file_loaded();
        assert!(has_track_loaded(&loaded));
        let resumed = sm.on_pause_changed(false);
        assert!(has_started(&resumed));
    }

    #[test]
    fn pending_load_swallows_cancel() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_file_loaded();
        sm.on_pause_changed(false);
        sm.on_load_starting(None, String::new(), tracks(2));
        let out = sm.on_end_file(EndReason::Canceled, String::new(), None, None);
        assert!(!has_canceled(&out));
        assert_eq!(sm.snapshot().phase, PlaybackPhase::Starting);
    }

    #[test]
    fn pending_load_does_not_swallow_error() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_file_loaded();
        sm.on_pause_changed(false);
        sm.on_load_starting(None, String::new(), tracks(2));
        let out = sm.on_end_file(EndReason::Error, "boom".into(), None, None);
        assert!(has_error(&out));
        assert_eq!(sm.snapshot().phase, PlaybackPhase::Stopped);
        assert_eq!(sm.snapshot().presence, PlayerPresence::None);
    }

    #[test]
    fn file_loaded_clears_stale_pending_load() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_load_starting(None, String::new(), tracks(2));
        sm.on_file_loaded();
        let out = sm.on_end_file(EndReason::Eof, String::new(), None, None);
        assert!(has_finished(&out));
    }

    #[test]
    fn pause_while_idle_ignored() {
        let mut sm = PlaybackStateMachine::new();
        assert!(sm.on_pause_changed(false).is_empty());
        assert!(sm.on_pause_changed(true).is_empty());
        assert_eq!(sm.snapshot().phase, PlaybackPhase::Stopped);
        assert_eq!(sm.snapshot().presence, PlayerPresence::None);
    }

    #[test]
    fn started_waits_for_core_idle_clear() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_core_idle(true);
        sm.on_file_loaded();
        assert!(sm.snapshot().buffering);

        let unpause = sm.on_pause_changed(false);
        assert!(!has_started(&unpause));
        assert_eq!(sm.snapshot().phase, PlaybackPhase::Starting);

        let cleared = sm.on_core_idle(false);
        assert!(has_started(&cleared));
        assert_eq!(sm.snapshot().phase, PlaybackPhase::Playing);
        assert!(!sm.snapshot().buffering);
    }

    #[test]
    fn core_idle_preserved_across_file_loaded() {
        let mut sm = PlaybackStateMachine::new();
        let idle = sm.on_core_idle(true);
        assert!(idle.is_empty());
        let loaded = sm.on_file_loaded();
        assert!(has_track_loaded(&loaded));
        assert!(sm.snapshot().buffering);
    }

    #[test]
    fn pfc_preserved_across_file_loaded() {
        let mut sm = PlaybackStateMachine::new();
        let pfc = sm.on_paused_for_cache(true);
        assert!(pfc.is_empty());
        let loaded = sm.on_file_loaded();
        assert!(has_track_loaded(&loaded));
        assert!(sm.snapshot().buffering);
    }

    #[test]
    fn pause_toggles_edge_triggered() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_file_loaded();
        sm.on_pause_changed(false);
        let p1 = sm.on_pause_changed(true);
        assert!(has_paused(&p1));
        let p2 = sm.on_pause_changed(true);
        assert!(p2.is_empty());
        let r = sm.on_pause_changed(false);
        assert!(has_started(&r));
        let r2 = sm.on_pause_changed(false);
        assert!(r2.is_empty());
    }

    #[test]
    fn eof_force_clears_seeking_and_buffering() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_file_loaded();
        sm.on_pause_changed(false);
        sm.on_seeking_changed(true);
        sm.on_paused_for_cache(true);
        let out = sm.on_end_file(EndReason::Eof, String::new(), None, None);
        assert!(has_finished(&out));
        let mut saw_seek_false = false;
        let mut saw_buf_false = false;
        for e in &out {
            if matches!(
                e.kind,
                PlaybackEventKind::SeekingChanged { seeking: false, .. }
            ) {
                saw_seek_false = true;
            }
            if matches!(
                e.kind,
                PlaybackEventKind::BufferingChanged { buffering: false }
            ) {
                saw_buf_false = true;
            }
        }
        assert!(saw_seek_false);
        assert!(saw_buf_false);
        let s = sm.snapshot();
        assert_eq!(s.phase, PlaybackPhase::Stopped);
        assert_eq!(s.presence, PlayerPresence::None);
        assert!(!s.seeking);
        assert!(!s.buffering);
    }

    #[test]
    fn error_end_file_carries_message() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_file_loaded();
        sm.on_pause_changed(false);
        let out = sm.on_end_file(EndReason::Error, "boom".into(), None, None);
        assert!(out.iter().any(|e| matches!(
            &e.kind,
            PlaybackEventKind::Error { message, .. } if message == "boom"
        )));
    }

    #[test]
    fn cancel_end_file_emits_canceled() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_file_loaded();
        let out = sm.on_end_file(EndReason::Canceled, String::new(), None, None);
        assert!(has_canceled(&out));
    }

    #[test]
    fn seeking_edge_triggered() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_file_loaded();
        sm.on_pause_changed(false);
        let a = sm.on_seeking_changed(true);
        assert_eq!(a.len(), 1);
        assert!(matches!(
            a[0].kind,
            PlaybackEventKind::SeekingChanged { seeking: true, .. }
        ));
        let b = sm.on_seeking_changed(true);
        assert!(b.is_empty());
    }

    #[test]
    fn buffering_during_starting_holds_back_started() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_file_loaded();
        sm.on_paused_for_cache(true);
        let u = sm.on_pause_changed(false);
        assert!(!has_started(&u));
        assert_eq!(sm.snapshot().phase, PlaybackPhase::Starting);
        let bc = sm.on_paused_for_cache(false);
        assert!(has_started(&bc));
        assert_eq!(sm.snapshot().phase, PlaybackPhase::Playing);
    }

    #[test]
    fn resume_from_paused_immediate() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_file_loaded();
        sm.on_pause_changed(false);
        sm.on_pause_changed(true);
        sm.on_paused_for_cache(true);
        let out = sm.on_pause_changed(false);
        assert!(has_started(&out));
        assert_eq!(sm.snapshot().phase, PlaybackPhase::Playing);
    }

    #[test]
    fn core_idle_gates_started_pre_roll() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_file_loaded();
        sm.on_core_idle(true);
        let u = sm.on_pause_changed(false);
        assert!(!has_started(&u));
        assert_eq!(sm.snapshot().phase, PlaybackPhase::Starting);
        assert!(sm.snapshot().buffering);
        let cleared = sm.on_core_idle(false);
        assert!(has_started(&cleared));
        assert_eq!(sm.snapshot().phase, PlaybackPhase::Playing);
        assert!(!sm.snapshot().buffering);
    }

    #[test]
    fn buffering_ors_pfc_and_core_idle() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_file_loaded();
        sm.on_pause_changed(false);
        sm.on_paused_for_cache(true);
        sm.on_core_idle(true);
        assert!(sm.snapshot().buffering);

        sm.on_paused_for_cache(false);
        assert!(sm.snapshot().buffering);

        sm.on_core_idle(false);
        assert!(!sm.snapshot().buffering);
    }

    #[test]
    fn buffering_uses_pfc() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_file_loaded();
        sm.on_pause_changed(false);
        let a = sm.on_paused_for_cache(true);
        assert_eq!(a.len(), 1);
        assert_eq!(
            a[0].kind,
            PlaybackEventKind::BufferingChanged { buffering: true }
        );
        let b = sm.on_paused_for_cache(false);
        assert_eq!(b.len(), 1);
        assert_eq!(
            b[0].kind,
            PlaybackEventKind::BufferingChanged { buffering: false }
        );
    }

    #[test]
    fn position_completes_seek() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_file_loaded();
        sm.on_pause_changed(false);
        sm.on_seeking_changed(true);
        let out = sm.on_position(1_234_567);
        assert_eq!(sm.snapshot().position_us, 1_234_567);
        assert!(!sm.snapshot().seeking);
        assert!(out.iter().any(|e| matches!(
            e.kind,
            PlaybackEventKind::SeekingChanged { seeking: false, .. }
        )));
    }

    #[test]
    fn media_type_edge_triggered() {
        let mut sm = PlaybackStateMachine::new();
        let a = sm.on_media_type(MediaType::Video);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].kind, PlaybackEventKind::MediaTypeChanged);
        assert_eq!(sm.snapshot().media_type, MediaType::Video);
        let b = sm.on_media_type(MediaType::Video);
        assert!(b.is_empty());
        let c = sm.on_media_type(MediaType::Audio);
        assert_eq!(c.len(), 1);
    }

    #[test]
    fn load_id_tracks_start_file_and_stamps_delayed_stop_with_old_load() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_load_starting(Some(1), "ep-1".into(), tracks(1));
        sm.on_start_file(None);
        sm.on_file_loaded();
        let started = sm.on_pause_changed(false);
        assert_eq!(
            started[0].kind,
            PlaybackEventKind::Started { load_id: Some(1) }
        );

        // Explicit stop produces Canceled tagged with load 1 before load 2 starts.
        let canceled = sm.on_end_file(EndReason::Canceled, String::new(), None, None);
        assert_eq!(
            canceled[0].kind,
            PlaybackEventKind::Canceled { load_id: Some(1) }
        );

        sm.on_load_starting(Some(2), "ep-2".into(), tracks(1));
        sm.on_start_file(None);
        sm.on_file_loaded();
        let started2 = sm.on_pause_changed(false);
        assert_eq!(
            started2[0].kind,
            PlaybackEventKind::Started { load_id: Some(2) }
        );
    }

    #[test]
    fn superseded_error_before_start_file_keeps_old_load_id() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_load_starting(Some(1), "ep-1".into(), tracks(1));
        sm.on_start_file(None);
        sm.on_file_loaded();
        sm.on_pause_changed(false);

        // Load 2 is queued while load 1 is still active in mpv.
        let queued = sm.on_load_starting(Some(2), "ep-1".into(), tracks(2));
        assert_eq!(
            queued[0].kind,
            PlaybackEventKind::TrackLoaded { load_id: Some(2) }
        );

        // Load 1 errors before mpv reaches StartFile for load 2.
        let err = sm.on_end_file(EndReason::Error, "broken pipe".into(), None, None);
        assert_eq!(
            err[0].kind,
            PlaybackEventKind::Error {
                load_id: Some(1),
                message: "broken pipe".into(),
            }
        );

        // Load 2 then starts and promotes its own load_id.
        sm.on_start_file(None);
        sm.on_file_loaded();
        let started = sm.on_pause_changed(false);
        assert_eq!(
            started[0].kind,
            PlaybackEventKind::Started { load_id: Some(2) }
        );
    }

    #[test]
    fn coalesced_load_before_start_file_stamps_latest_load_id() {
        let mut sm = PlaybackStateMachine::new();
        // Load 1 is queued (then stopped or replaced in mpv's command queue
        // before mpv ever emits StartFile for it), followed by load 2.
        sm.on_load_starting(Some(1), "ep-1".into(), tracks(1));
        sm.on_load_starting(Some(2), "ep-2".into(), tracks(2));

        // mpv only starts load 2 and emits a single StartFile.
        sm.on_start_file(None);
        sm.on_file_loaded();
        let started = sm.on_pause_changed(false);
        assert_eq!(
            started[0].kind,
            PlaybackEventKind::Started { load_id: Some(2) }
        );
    }

    #[test]
    fn rapid_skip_while_playing_before_start_file_stamps_latest_load_id() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_load_starting(Some(1), "ep-1".into(), tracks(1));
        sm.on_start_file(None);
        sm.on_file_loaded();
        sm.on_pause_changed(false);

        // User skips from ep-1 to ep-2, then immediately to ep-3 while mpv is
        // still tearing down ep-1; mpv replaces ep-2 in the playlist and only
        // emits StartFile for ep-3.
        sm.on_load_starting(Some(2), "ep-2".into(), tracks(1));
        sm.on_load_starting(Some(3), "ep-3".into(), tracks(1));
        sm.on_end_file(EndReason::Canceled, String::new(), None, None);
        sm.on_start_file(None);
        sm.on_file_loaded();
        let started = sm.on_pause_changed(false);
        assert_eq!(
            started[0].kind,
            PlaybackEventKind::Started { load_id: Some(3) }
        );
    }

    #[test]
    fn playlist_entry_id_correlates_interleaved_start_file_after_newer_load() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_load_starting(Some(1), "ep-1".into(), tracks(1));
        sm.on_load_starting(Some(2), "ep-2".into(), tracks(2));
        sm.on_load_accepted(1, 101);
        sm.on_load_accepted(2, 102);

        // mpv actually started entry 101 before replacing it with entry 102.
        sm.on_start_file(Some(101));
        let err = sm.on_end_file(EndReason::Error, "aborted".into(), Some(101), None);
        assert_eq!(
            err[0].kind,
            PlaybackEventKind::Error {
                load_id: Some(1),
                message: "aborted".into(),
            }
        );

        // Entry 102 then starts and carries load 2, never confused with load 1.
        sm.on_start_file(Some(102));
        sm.on_file_loaded();
        let started = sm.on_pause_changed(false);
        assert_eq!(
            started[0].kind,
            PlaybackEventKind::Started { load_id: Some(2) }
        );
    }

    #[test]
    fn playlist_redirect_preserves_load_id_for_inserted_entry() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_load_starting(Some(5), "live".into(), tracks(1));
        sm.on_load_accepted(5, 200);
        sm.on_start_file(Some(200));
        let ended = sm.on_end_file(EndReason::Eof, String::new(), Some(200), Some(201..202));
        assert!(
            !has_finished(&ended),
            "playlist redirect must not emit Finished while inserted entries remain"
        );
        assert_eq!(sm.snapshot().presence, PlayerPresence::Present);
        assert_eq!(sm.snapshot().phase, PlaybackPhase::Starting);

        sm.on_start_file(Some(201));
        sm.on_file_loaded();
        assert_eq!(
            sm.consume_actions(),
            [PlaybackAction::ApplyTrackSelectionAndPlay(tracks(1))]
        );
        let started = sm.on_pause_changed(false);
        assert_eq!(
            started[0].kind,
            PlaybackEventKind::Started { load_id: Some(5) }
        );
    }

    #[test]
    fn stale_file_loaded_does_not_steal_newer_loads_tracks_or_clear_pending_load() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_load_starting(Some(1), "ep-1".into(), tracks(1));
        sm.on_load_starting(Some(2), "ep-2".into(), tracks(2));
        sm.on_load_accepted(1, 101);
        sm.on_load_accepted(2, 102);

        // mpv starts and finishes loading entry 101 before processing load 2.
        sm.on_start_file(Some(101));
        sm.on_file_loaded();
        let _ = sm.consume_actions();

        // Entry 101 is replaced by entry 102.
        let ended = sm.on_end_file(EndReason::Canceled, String::new(), Some(101), None);
        assert!(
            !has_canceled(&ended),
            "replacing stale entry 101 should not emit Canceled while load 2 is pending"
        );

        sm.on_start_file(Some(102));
        sm.on_file_loaded();
        assert_eq!(
            sm.consume_actions(),
            [PlaybackAction::ApplyTrackSelectionAndPlay(tracks(2))],
            "load 2 must still receive its own track selection and unpause"
        );
        let started = sm.on_pause_changed(false);
        assert_eq!(
            started[0].kind,
            PlaybackEventKind::Started { load_id: Some(2) }
        );
    }

    #[test]
    fn intermediate_entry_cancel_while_newer_load_awaits_start_does_not_emit_canceled() {
        let mut sm = PlaybackStateMachine::new();
        sm.on_load_starting(Some(1), "ep-1".into(), tracks(1));
        sm.on_load_accepted(1, 101);
        sm.on_start_file(Some(101));
        sm.on_file_loaded();
        sm.on_pause_changed(false);

        // User skips ep-1 -> ep-2 -> ep-3 rapidly.
        sm.on_load_starting(Some(2), "ep-2".into(), tracks(2));
        sm.on_load_starting(Some(3), "ep-3".into(), tracks(3));
        sm.on_load_accepted(2, 102);
        sm.on_load_accepted(3, 103);

        // ep-1 ends (swallowed), mpv briefly starts and cancels ep-2 before ep-3.
        let end1 = sm.on_end_file(EndReason::Canceled, String::new(), Some(101), None);
        assert!(end1.is_empty());

        sm.on_start_file(Some(102));
        let end2 = sm.on_end_file(EndReason::Canceled, String::new(), Some(102), None);
        assert!(
            !has_canceled(&end2),
            "canceling superseded entry 102 while load 3 is pending must not emit Canceled"
        );
        assert_eq!(sm.snapshot().phase, PlaybackPhase::Starting);

        sm.on_start_file(Some(103));
        sm.on_file_loaded();
        let started = sm.on_pause_changed(false);
        assert_eq!(
            started[0].kind,
            PlaybackEventKind::Started { load_id: Some(3) }
        );
    }
}
