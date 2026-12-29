use std::collections::HashMap;
use std::sync::Weak;

use tokio::sync::mpsc::UnboundedReceiver;

use jfn_playback::{
    CoordinatorHandle, PlaybackAction, PlaybackEvent, PlaybackEventKind, ScreenMode, WebTransport,
};

use crate::client::Inner;
use crate::ipc::PageArg;
use crate::web_overlay::Overlay;

/// Maps browser-wide monotonic native load IDs (passed to mpv and the playback
/// state machine) back to the current page's JS load IDs. Forgetting them on
/// every main-frame document load prevents a reloaded page (whose JS counter restarts
/// at 1) from colliding with or receiving stale signals from a previous page.
pub struct PageLoads {
    next_native_id: u64,
    loads: HashMap<u64, u64>,
}

impl PageLoads {
    pub(crate) fn new() -> Self {
        Self {
            next_native_id: 1,
            loads: HashMap::new(),
        }
    }

    pub(crate) fn on_page_load(&mut self) {
        self.loads.clear();
    }

    pub(crate) fn register(&mut self, page_load_id: u64) -> u64 {
        let native_id = self.next_native_id;
        self.next_native_id += 1;
        self.loads.insert(native_id, page_load_id);
        native_id
    }

    pub(crate) fn page_load_id(&self, native_id: u64) -> Option<u64> {
        self.loads.get(&native_id).copied()
    }
}

pub struct WebPlayback {
    overlay: Weak<Overlay>,
    events: UnboundedReceiver<PlaybackEvent>,
    /// The event taken off the queue behind a position, to see whether it
    /// was another position.
    held: Option<PlaybackEvent>,
    actions: UnboundedReceiver<PlaybackAction>,
}

/// The next event. A position that waited while newer ones queued up behind
/// it is stale, so of a run of positions only the last is the next event.
async fn next_event<E>(
    events: &mut UnboundedReceiver<E>,
    held: &mut Option<E>,
    is_position: fn(&E) -> bool,
) -> Option<E> {
    let mut event = match held.take() {
        Some(event) => event,
        None => events.recv().await?,
    };
    while is_position(&event) {
        match events.try_recv() {
            Ok(newer) if is_position(&newer) => event = newer,
            Ok(other) => {
                *held = Some(other);
                break;
            }
            Err(_) => break,
        }
    }
    Some(event)
}

fn is_position(event: &PlaybackEvent) -> bool {
    event.kind == PlaybackEventKind::PositionChanged
}

impl WebPlayback {
    pub(crate) fn new(overlay: Weak<Overlay>, playback: &CoordinatorHandle) -> Self {
        Self {
            overlay,
            events: playback.subscribe_events(),
            held: None,
            actions: playback.subscribe_actions(),
        }
    }

    pub(crate) async fn run(mut self) {
        loop {
            tokio::select! {
                Some(event) = next_event(&mut self.events, &mut self.held, is_position) => {
                    let Some(overlay) = self.overlay.upgrade() else {
                        return;
                    };
                    overlay.with_client(|client| dispatch_event(client, &event));
                }
                Some(action) = self.actions.recv() => {
                    let Some(overlay) = self.overlay.upgrade() else {
                        return;
                    };
                    overlay.with_client(|client| dispatch_action(client, &action));
                }
                else => return,
            }
        }
    }
}

fn emit_signal(
    load_id: Option<u64>,
    signal: &[PageArg<'_>],
    resolve_load: impl FnOnce(u64) -> Option<u64>,
    call: impl FnOnce(&str, &[PageArg<'_>]),
) {
    match load_id {
        Some(id) => {
            if let Some(page_id) = resolve_load(id) {
                let mut scoped = vec![PageArg::Number(page_id as f64)];
                scoped.extend_from_slice(signal);
                call("_nativeEmitForLoad", &scoped);
            }
        }
        None => call("_nativeEmit", signal),
    }
}

fn dispatch_event(client: &Inner, event: &PlaybackEvent) {
    dispatch_event_with(
        event,
        |id| client.resolve_page_load(id),
        |function, args| client.call_page(function, args),
    );
}

fn dispatch_event_with(
    event: &PlaybackEvent,
    resolve_load: impl FnOnce(u64) -> Option<u64>,
    call: impl FnOnce(&str, &[PageArg<'_>]),
) {
    let snapshot = &event.snapshot;
    match &event.kind {
        PlaybackEventKind::Started { load_id } => {
            emit_signal(*load_id, &[PageArg::Text("playing")], resolve_load, call);
        }
        PlaybackEventKind::Paused { load_id } => {
            emit_signal(*load_id, &[PageArg::Text("paused")], resolve_load, call);
        }
        PlaybackEventKind::Finished { load_id } => {
            emit_signal(*load_id, &[PageArg::Text("finished")], resolve_load, call);
        }
        PlaybackEventKind::Canceled { load_id } => {
            emit_signal(*load_id, &[PageArg::Text("canceled")], resolve_load, call);
        }
        PlaybackEventKind::Error { load_id, message } => {
            let message = if message.is_empty() {
                "Playback error"
            } else {
                message.as_str()
            };
            emit_signal(
                *load_id,
                &[PageArg::Text("error"), PageArg::Text(message)],
                resolve_load,
                call,
            );
        }
        PlaybackEventKind::SeekingChanged {
            load_id,
            seeking: true,
        } => emit_signal(*load_id, &[PageArg::Text("seeking")], resolve_load, call),
        // Variant switch (same Jellyfin Id): JS's playerLoad path doesn't
        // fire its own pause UI, so drive the pause indicator from here.
        // Cleared on first-frame Started via the Started → 'playing' emit.
        PlaybackEventKind::TrackLoaded { load_id } if snapshot.variant_switch_pending => {
            emit_signal(*load_id, &[PageArg::Text("paused")], resolve_load, call);
        }
        PlaybackEventKind::PositionChanged => call(
            "_nativeUpdatePosition",
            &[PageArg::Number((snapshot.position_us / 1000) as f64)],
        ),
        PlaybackEventKind::DurationChanged => call(
            "_nativeUpdateDuration",
            &[PageArg::Number((snapshot.duration_us / 1000) as f64)],
        ),
        PlaybackEventKind::RateChanged => {
            call("_nativeSetRate", &[PageArg::Number(snapshot.rate)]);
        }
        PlaybackEventKind::FullscreenChanged => {
            let fullscreen = matches!(snapshot.screen, ScreenMode::Fullscreen { .. });
            call("_nativeFullscreenChanged", &[PageArg::Bool(fullscreen)]);
        }
        PlaybackEventKind::BufferedRangesChanged => {
            call(
                "_nativeUpdateBufferedRanges",
                &[PageArg::Ranges(&snapshot.buffered)],
            );
        }
        PlaybackEventKind::SeekingChanged { .. }
        | PlaybackEventKind::TrackLoaded { .. }
        | PlaybackEventKind::DisplayHzChanged
        | PlaybackEventKind::BufferingChanged { .. }
        | PlaybackEventKind::MediaTypeChanged
        | PlaybackEventKind::MetadataChanged(_)
        | PlaybackEventKind::ArtworkChanged(_)
        | PlaybackEventKind::QueueCapsChanged { .. }
        | PlaybackEventKind::Seeked => {}
    }
}

fn dispatch_action(client: &Inner, action: &PlaybackAction) {
    match action {
        PlaybackAction::WebTransport(WebTransport::Next) => {
            client.call_page("_nativeHostInput", &[PageArg::Strings(&["next"])]);
        }
        PlaybackAction::WebTransport(WebTransport::Previous) => {
            client.call_page("_nativeHostInput", &[PageArg::Strings(&["previous"])]);
        }
        PlaybackAction::WebTransport(WebTransport::SeekToMs(ms)) => {
            client.call_page("_nativeSeek", &[PageArg::Number(*ms as f64)]);
        }
        PlaybackAction::ApplyTrackSelectionAndPlay(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::{PageLoads, dispatch_event_with, next_event};
    use crate::ipc::PageArg;
    use jfn_mpv::api::{AudioSelection, TrackSelection};
    use jfn_playback::{
        EndReason, PlaybackAction, PlaybackEvent, PlaybackEventKind, PlaybackSnapshot,
        PlaybackStateMachine,
    };
    use tokio::sync::mpsc::unbounded_channel;

    #[derive(Debug, PartialEq)]
    enum Event {
        Position(u32),
        Paused,
    }

    fn is_position(event: &Event) -> bool {
        matches!(event, Event::Position(_))
    }

    #[tokio::test]
    async fn of_positions_queued_behind_one_another_only_the_last_is_next() {
        let (queue, mut events) = unbounded_channel();
        let mut held = None;
        for event in [
            Event::Position(1),
            Event::Position(2),
            Event::Position(3),
            Event::Paused,
            Event::Position(4),
        ] {
            assert!(queue.send(event).is_ok());
        }
        drop(queue);

        let mut heard = Vec::new();
        while let Some(event) = next_event(&mut events, &mut held, is_position).await {
            heard.push(event);
        }
        assert_eq!(
            heard,
            [Event::Position(3), Event::Paused, Event::Position(4)]
        );
    }

    #[derive(Debug, PartialEq)]
    enum OwnedArg {
        Number(f64),
        Text(String),
    }

    fn capture(event: &PlaybackEvent) -> Option<(String, Vec<OwnedArg>)> {
        capture_with(event, Some)
    }

    fn capture_with(
        event: &PlaybackEvent,
        resolve_load: impl FnOnce(u64) -> Option<u64>,
    ) -> Option<(String, Vec<OwnedArg>)> {
        let mut captured = None;
        dispatch_event_with(event, resolve_load, |function, args| {
            let owned = args
                .iter()
                .map(|arg| match arg {
                    PageArg::Number(n) => OwnedArg::Number(*n),
                    PageArg::Text(s) => OwnedArg::Text((*s).to_owned()),
                    PageArg::Bool(_) | PageArg::Strings(_) | PageArg::Ranges(_) => {
                        unreachable!("unexpected arg kind")
                    }
                })
                .collect();
            captured = Some((function.to_owned(), owned));
        });
        captured
    }

    fn event(kind: PlaybackEventKind) -> PlaybackEvent {
        PlaybackEvent {
            kind,
            snapshot: PlaybackSnapshot::default(),
        }
    }

    #[test]
    fn dispatch_event_uses_load_scoped_emit_when_load_id_is_present() {
        let started = event(PlaybackEventKind::Started { load_id: Some(7) });
        assert_eq!(
            capture(&started),
            Some((
                "_nativeEmitForLoad".into(),
                vec![OwnedArg::Number(7.0), OwnedArg::Text("playing".into())]
            ))
        );

        let canceled = event(PlaybackEventKind::Canceled { load_id: Some(3) });
        assert_eq!(
            capture(&canceled),
            Some((
                "_nativeEmitForLoad".into(),
                vec![OwnedArg::Number(3.0), OwnedArg::Text("canceled".into())]
            ))
        );

        let error = event(PlaybackEventKind::Error {
            load_id: Some(9),
            message: "decode failed".into(),
        });
        assert_eq!(
            capture(&error),
            Some((
                "_nativeEmitForLoad".into(),
                vec![
                    OwnedArg::Number(9.0),
                    OwnedArg::Text("error".into()),
                    OwnedArg::Text("decode failed".into()),
                ]
            ))
        );

        let mut variant = event(PlaybackEventKind::TrackLoaded { load_id: Some(4) });
        variant.snapshot.variant_switch_pending = true;
        assert_eq!(
            capture(&variant),
            Some((
                "_nativeEmitForLoad".into(),
                vec![OwnedArg::Number(4.0), OwnedArg::Text("paused".into())]
            ))
        );
    }

    #[test]
    fn page_reload_isolates_reused_js_load_ids_from_previous_page_events() {
        let mut loads = PageLoads::new();
        let mut sm = PlaybackStateMachine::new();
        let tracks = |audio| TrackSelection {
            video: 1,
            audio: AudioSelection::Track(audio),
            subtitle: 0,
            external_audio_url: None,
            external_sub_url: None,
        };

        // Page 1 starts its first load (JS loadId = 1).
        let page1_native = loads.register(1);
        sm.on_load_starting(Some(page1_native), "ep-1".into(), tracks(1));
        sm.on_load_accepted(page1_native, 101);

        // User reloads the page; JS counter restarts at 1 and starts ep-2.
        loads.on_page_load();
        let page2_native = loads.register(1);
        assert_ne!(
            page1_native, page2_native,
            "reloaded page must get a distinct native load_id"
        );
        sm.on_load_starting(Some(page2_native), "ep-2".into(), tracks(2));
        sm.on_load_accepted(page2_native, 102);

        // Page 1's entry 101 briefly loads and errors before mpv reaches entry 102.
        sm.on_start_file(Some(101));
        assert!(sm.on_file_loaded().is_empty());
        let old_err = sm.on_end_file(EndReason::Error, "stale".into(), Some(101), None);
        assert_eq!(
            capture_with(&old_err[0], |id| loads.page_load_id(id)),
            None,
            "stale error from previous page must be dropped instead of colliding with JS loadId 1"
        );

        // Page 2's entry 102 keeps its own tracks and delivers playing for JS loadId 1.
        sm.on_start_file(Some(102));
        sm.on_file_loaded();
        assert_eq!(
            sm.consume_actions(),
            [PlaybackAction::ApplyTrackSelectionAndPlay(tracks(2))]
        );
        let started = sm.on_pause_changed(false);
        assert_eq!(
            capture_with(&started[0], |id| loads.page_load_id(id)),
            Some((
                "_nativeEmitForLoad".into(),
                vec![OwnedArg::Number(1.0), OwnedArg::Text("playing".into())]
            ))
        );
    }
}
