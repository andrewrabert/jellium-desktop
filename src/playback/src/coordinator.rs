//! Coordinator: owns the state machine, the worker task and the fanout.
//!
//! Producers post inputs from any thread. The worker, a task on the shared
//! runtime, runs the transitions, publishes the snapshot on a watch and hands
//! each batch to the delivery thread. The delivery thread sends the batch to
//! each subscriber's queue and makes the built-in deliveries. Those are
//! synchronous calls into mpv and the platform, so they have a thread of their
//! own.

use parking_lot::Mutex;
use std::ops::Range;
use std::sync::Arc;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;
use tokio::task::{JoinError, JoinHandle};

use jfn_mpv::api::TrackSelection;
use jfn_platform_abi::{LivePlatform, PlatformError, WindowChanges};

use crate::chrome::Chrome;
use crate::ingest::IngestState;
use crate::lifecycle::Lifecycle;
use crate::player::Player;
use crate::shutdown::Shutdown;
use crate::state_machine::PlaybackStateMachine;
use crate::types::{
    EndReason, MediaMetadata, MediaType, PlaybackAction, PlaybackBufferedRange, PlaybackEvent,
    PlaybackEventKind, PlaybackSnapshot, WebTransport,
};

#[derive(Debug)]
pub enum Input {
    LoadAccepted {
        load_id: u64,
        playlist_entry_id: i64,
    },
    StartFile {
        playlist_entry_id: Option<i64>,
    },
    FileLoaded,
    LoadStarting {
        load_id: Option<u64>,
        item_id: String,
        tracks: TrackSelection,
    },
    PauseChanged(bool),
    EndFile {
        reason: EndReason,
        error_message: String,
        playlist_entry_id: Option<i64>,
        inserted_entries: Option<Range<i64>>,
    },
    SeekingChanged(bool),
    PausedForCache(bool),
    CoreIdle(bool),
    Position(i64),
    MediaType(MediaType),
    VideoFrameAvailable(bool),
    Speed(f64),
    Duration(i64),
    Fullscreen {
        fullscreen: bool,
        was_maximized: bool,
    },
    BufferedRanges(Vec<PlaybackBufferedRange>),
    DisplayHz(f64),
    Metadata(MediaMetadata),
    Artwork(String),
    QueueCaps {
        can_go_next: bool,
        can_go_prev: bool,
    },
    Seeked(i64),
    WebTransport(WebTransport),
}

#[derive(Debug, thiserror::Error)]
pub enum CoordinatorError {
    #[error("playback action: {0}")]
    Action(#[source] jfn_mpv::Error),
    #[error("playback worker: {0}")]
    Worker(#[source] JoinError),
    #[error("the playback delivery thread panicked")]
    DeliveryPanicked,
    #[error("{delivery}; {worker}")]
    DeliveryAndWorker {
        delivery: Box<Self>,
        worker: Box<Self>,
    },
}

struct Shared {
    /// Producer end, cleared by `stop` so the worker's `recv` ends even
    /// while handles remain alive.
    tx: Mutex<Option<UnboundedSender<Input>>>,
    /// The canonical snapshot; only the latest matters.
    snapshot: watch::Sender<PlaybackSnapshot>,
    observed: IngestState,
    chrome: Chrome,
    lifecycle: Lifecycle,
    sinks: Mutex<Sinks>,
    platform: LivePlatform,
    shutdown: Shutdown,
    window_changes: WindowChanges,
    player: Player,
}

impl Shared {
    fn enqueue(&self, in_: Input) {
        if let Some(tx) = self.tx.lock().as_ref()
            && tx.send(in_).is_err()
        {
            self.shutdown.request();
        }
    }
}

type BuiltinEventSink = Arc<dyn Fn(&PlaybackEvent) + Send + Sync>;
type BuiltinActionSink = Arc<dyn Fn(&PlaybackAction) -> jfn_mpv::Result<()> + Send + Sync>;

/// What one worker pass produced, on its way to the delivery thread.
type Batch = (Vec<PlaybackEvent>, Vec<PlaybackAction>);

/// All registrations share one boundary: changes during dispatch take effect
/// on the next batch. Shared ownership lets the built-in deliveries run
/// without this lock.
#[derive(Default)]
struct Sinks {
    /// One queue per external subscriber; a sender whose receiver is gone is
    /// pruned at the next dispatch.
    events: Vec<UnboundedSender<PlaybackEvent>>,
    actions: Vec<UnboundedSender<PlaybackAction>>,
    builtin_events: Vec<BuiltinEventSink>,
    builtin_actions: Vec<BuiltinActionSink>,
}

pub struct PlaybackCoordinator {
    window_subscription: Option<jfn_platform_abi::WindowSubscription>,
    shared: Arc<Shared>,
    /// Handed to the worker by `start`; `None` afterwards, which makes a
    /// second `start` a no-op.
    rx: Option<UnboundedReceiver<Input>>,
    /// The worker task and the delivery thread; `stop` waits on both.
    worker: Option<Worker>,
}

struct Worker {
    inputs: JoinHandle<()>,
    delivery: std::thread::JoinHandle<Result<(), CoordinatorError>>,
}

#[derive(Clone)]
pub struct CoordinatorHandle(Arc<Shared>);

impl CoordinatorHandle {
    pub fn enqueue(&self, in_: Input) {
        self.0.enqueue(in_);
    }

    #[must_use]
    pub fn snapshot(&self) -> PlaybackSnapshot {
        self.0.snapshot.borrow().clone()
    }

    #[must_use]
    pub fn subscribe_events(&self) -> UnboundedReceiver<PlaybackEvent> {
        let (tx, rx) = unbounded_channel();
        self.0.sinks.lock().events.push(tx);
        rx
    }

    #[must_use]
    pub fn subscribe_actions(&self) -> UnboundedReceiver<PlaybackAction> {
        let (tx, rx) = unbounded_channel();
        self.0.sinks.lock().actions.push(tx);
        rx
    }

    #[must_use]
    pub fn chrome(&self) -> &Chrome {
        &self.0.chrome
    }

    #[must_use]
    pub fn lifecycle(&self) -> &Lifecycle {
        &self.0.lifecycle
    }

    #[must_use]
    pub fn shutdown(&self) -> &Shutdown {
        &self.0.shutdown
    }

    #[must_use]
    pub fn window_changes(&self) -> &WindowChanges {
        &self.0.window_changes
    }

    #[must_use]
    pub fn player(&self) -> &Player {
        &self.0.player
    }

    pub(crate) fn observed(&self) -> &IngestState {
        &self.0.observed
    }

    pub(crate) fn platform(&self) -> &LivePlatform {
        &self.0.platform
    }
}

impl PlaybackCoordinator {
    #[must_use]
    pub fn new(
        platform: LivePlatform,
        lifecycle: Lifecycle,
        shutdown: Shutdown,
        window_changes: WindowChanges,
    ) -> Self {
        let (tx, rx) = unbounded_channel();
        Self {
            window_subscription: None,
            shared: Arc::new(Shared {
                tx: Mutex::new(Some(tx)),
                snapshot: watch::Sender::new(PlaybackSnapshot::fresh()),
                observed: IngestState::new(),
                chrome: Chrome::default(),
                lifecycle,
                sinks: Mutex::new(Sinks::default()),
                platform,
                shutdown,
                window_changes,
                player: Player::default(),
            }),
            rx: Some(rx),
            worker: None,
        }
    }

    /// # Errors
    /// Fails when [`Self::start`] fails.
    pub fn connect(&mut self, rt: &tokio::runtime::Handle) -> std::io::Result<()> {
        let player = self.shared.player.clone();
        self.add_builtin_action_sink(move |action| match action {
            PlaybackAction::ApplyTrackSelectionAndPlay(tracks) => {
                player.mpv()?.apply_track_selection_and_play(tracks)
            }
            PlaybackAction::WebTransport(_) => Ok(()),
        });
        let platform = self.shared.platform.clone();
        self.add_builtin_event_sink(move |event| {
            crate::idle_inhibit_sink::deliver(&platform, event);
        });
        let chrome = self.shared.chrome.clone();
        self.add_builtin_event_sink(move |event| chrome.deliver(event));
        self.start(rt)?;
        let playback = self.handle();
        self.window_subscription = Some(self.shared.window_changes.subscribe(move || {
            if let Err(error) = playback.reconcile_window_mode() {
                playback
                    .shutdown()
                    .fail(PlatformError::new("window mode", error));
            }
        }));
        Ok(())
    }

    /// Spawns the worker task on `rt`, and the delivery thread.
    ///
    /// # Errors
    /// The I/O error from building the delivery runtime or spawning its thread.
    pub fn start(&mut self, rt: &tokio::runtime::Handle) -> std::io::Result<()> {
        let Some(rx) = self.rx.take() else {
            return Ok(());
        };
        let delivery_runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (batches, mut delivery) = unbounded_channel::<Batch>();
        let delivered = Arc::clone(&self.shared);
        let delivery = std::thread::Builder::new().spawn(move || {
            let ended = delivery_runtime.block_on(async {
                while let Some((events, actions)) = delivery.recv().await {
                    dispatch(&delivered, &events, &actions)?;
                }
                Ok(())
            });
            if ended.is_err() {
                delivered.shutdown.request();
            }
            ended
        })?;
        let shared = Arc::clone(&self.shared);
        self.worker = Some(Worker {
            inputs: rt.spawn(worker(rx, shared, batches)),
            delivery,
        });
        Ok(())
    }

    /// Close the input queue and wait until the worker has drained it and
    /// every batch it produced has been delivered.
    ///
    /// # Errors
    /// Fails with what ended the delivery thread or the worker early.
    pub async fn stop(&mut self) -> Result<(), CoordinatorError> {
        self.close();
        let Some(Worker { inputs, delivery }) = self.worker.take() else {
            return Ok(());
        };
        let worker = inputs.await.map_err(CoordinatorError::Worker);
        // The worker held the only batch sender, so the delivery thread ends
        // once it has delivered what was queued.
        let delivery = delivery
            .join()
            .unwrap_or(Err(CoordinatorError::DeliveryPanicked));
        match (delivery, worker) {
            (Ok(()), worker) => worker,
            (delivery, Ok(())) => delivery,
            (Err(delivery), Err(worker)) => Err(CoordinatorError::DeliveryAndWorker {
                delivery: Box::new(delivery),
                worker: Box::new(worker),
            }),
        }
    }

    /// Close the input queue: the worker drains what was accepted and ends,
    /// and the delivery thread ends after it.
    fn close(&mut self) {
        drop(self.window_subscription.take());
        drop(self.shared.tx.lock().take());
    }

    #[must_use]
    pub fn handle(&self) -> CoordinatorHandle {
        CoordinatorHandle(Arc::clone(&self.shared))
    }

    pub fn enqueue(&self, in_: Input) {
        self.handle().enqueue(in_);
    }

    #[must_use]
    pub fn snapshot(&self) -> PlaybackSnapshot {
        self.handle().snapshot()
    }

    /// A queue that receives every event dispatched from now on, each exactly
    /// once and in order.
    #[must_use]
    pub fn subscribe_events(&self) -> UnboundedReceiver<PlaybackEvent> {
        self.handle().subscribe_events()
    }

    /// A queue that receives every action dispatched from now on, each exactly
    /// once and in order.
    #[must_use]
    pub fn subscribe_actions(&self) -> UnboundedReceiver<PlaybackAction> {
        self.handle().subscribe_actions()
    }

    pub(crate) fn add_builtin_event_sink(
        &self,
        sink: impl Fn(&PlaybackEvent) + Send + Sync + 'static,
    ) {
        self.shared.sinks.lock().builtin_events.push(Arc::new(sink));
    }

    pub(crate) fn add_builtin_action_sink(
        &self,
        sink: impl Fn(&PlaybackAction) -> jfn_mpv::Result<()> + Send + Sync + 'static,
    ) {
        self.shared
            .sinks
            .lock()
            .builtin_actions
            .push(Arc::new(sink));
    }
}

/// A drop cannot wait: it closes the queue, and the worker and the delivery
/// thread end on their own. [`PlaybackCoordinator::stop`] is the awaited form.
impl Drop for PlaybackCoordinator {
    fn drop(&mut self) {
        self.close();
    }
}

async fn worker(
    mut rx: UnboundedReceiver<Input>,
    shared: Arc<Shared>,
    batches: UnboundedSender<Batch>,
) {
    let mut sm = PlaybackStateMachine::new();
    while let Some(first) = rx.recv().await {
        let mut events: Vec<PlaybackEvent> = Vec::new();
        let mut actions: Vec<PlaybackAction> = Vec::new();
        let queued = rx.len();
        let batch = std::iter::once(first).chain((0..queued).map_while(|_| rx.try_recv().ok()));
        for input in batch {
            apply(&mut sm, input, &mut events);
            actions.extend(sm.consume_actions());
        }

        let snap = sm.snapshot();
        for e in &mut events {
            e.snapshot = snap.clone();
        }
        shared.snapshot.send_replace(snap);

        if batches.send((events, actions)).is_err() {
            shared.shutdown.request();
            return;
        }
    }
}

/// Send the batch to every subscriber, in subscription order, and drop the
/// subscribers whose receiver is gone.
fn publish<T: Clone>(subscribers: &mut Vec<UnboundedSender<T>>, batch: &[T]) {
    subscribers
        .retain(|tx| !tx.is_closed() && batch.iter().all(|item| tx.send(item.clone()).is_ok()));
}

fn dispatch(
    shared: &Shared,
    events: &[PlaybackEvent],
    actions: &[PlaybackAction],
) -> Result<(), CoordinatorError> {
    // Preserve subscription order and external-before-builtin delivery. An
    // unbounded send never waits, so publishing under the registry lock is
    // safe; the built-in deliveries run after it is released.
    let (builtin_events, builtin_actions) = {
        let mut sinks = shared.sinks.lock();
        publish(&mut sinks.events, events);
        publish(&mut sinks.actions, actions);
        (sinks.builtin_events.clone(), sinks.builtin_actions.clone())
    };
    for sink in &builtin_events {
        for event in events {
            sink(event);
        }
    }
    for sink in &builtin_actions {
        for action in actions {
            sink(action).map_err(CoordinatorError::Action)?;
        }
    }
    Ok(())
}

fn apply(sm: &mut PlaybackStateMachine, input: Input, out: &mut Vec<PlaybackEvent>) {
    let mut emitted = match input {
        Input::LoadAccepted {
            load_id,
            playlist_entry_id,
        } => {
            sm.on_load_accepted(load_id, playlist_entry_id);
            Vec::new()
        }
        Input::StartFile { playlist_entry_id } => {
            sm.on_start_file(playlist_entry_id);
            Vec::new()
        }
        Input::FileLoaded => sm.on_file_loaded(),
        Input::LoadStarting {
            load_id,
            item_id,
            tracks,
        } => sm.on_load_starting(load_id, item_id, tracks),
        Input::PauseChanged(paused) => sm.on_pause_changed(paused),
        Input::EndFile {
            reason,
            error_message,
            playlist_entry_id,
            inserted_entries,
        } => sm.on_end_file(reason, error_message, playlist_entry_id, inserted_entries),
        Input::SeekingChanged(seeking) => sm.on_seeking_changed(seeking),
        Input::PausedForCache(pfc) => sm.on_paused_for_cache(pfc),
        Input::CoreIdle(ci) => sm.on_core_idle(ci),
        Input::Position(p) => sm.on_position(p),
        Input::MediaType(t) => sm.on_media_type(t),
        Input::VideoFrameAvailable(a) => sm.on_video_frame_available(a),
        Input::Speed(r) => sm.on_speed(r),
        Input::Duration(d) => sm.on_duration(d),
        Input::Fullscreen {
            fullscreen,
            was_maximized,
        } => sm.on_fullscreen(fullscreen, was_maximized),
        Input::BufferedRanges(r) => sm.on_buffered_ranges(r),
        Input::DisplayHz(h) => sm.on_display_hz(h),
        Input::Metadata(m) => {
            // Route media_type through the SM so snapshot.media_type
            // tracks metadata changes (idle inhibit reads it).
            let mut events = sm.on_media_type(m.media_type);
            events.push(PlaybackEvent::new(PlaybackEventKind::MetadataChanged(m)));
            events
        }
        Input::WebTransport(transport) => {
            sm.on_web_transport(transport);
            Vec::new()
        }
        Input::Artwork(uri) => {
            vec![PlaybackEvent::new(PlaybackEventKind::ArtworkChanged(uri))]
        }
        Input::QueueCaps {
            can_go_next,
            can_go_prev,
        } => {
            vec![PlaybackEvent::new(PlaybackEventKind::QueueCapsChanged {
                can_go_next,
                can_go_prev,
            })]
        }
        Input::Seeked(p) => {
            let mut events = sm.on_position(p);
            events.push(PlaybackEvent::new(PlaybackEventKind::Seeked));
            events
        }
    };
    out.append(&mut emitted);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{PlaybackPhase, PlayerPresence};
    use jfn_mpv::api::AudioSelection;

    fn action() -> PlaybackAction {
        PlaybackAction::ApplyTrackSelectionAndPlay(TrackSelection {
            video: 1,
            audio: AudioSelection::Track(1),
            subtitle: 0,
            external_audio_url: None,
            external_sub_url: None,
        })
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .build()
            .expect("test runtime")
    }

    #[test]
    fn dispatch_allows_registration_for_the_next_batch_and_preserves_order() {
        let shutdown = Shutdown::new().0;
        let coord = Arc::new(PlaybackCoordinator::new(
            LivePlatform::preparing(),
            Lifecycle::new(unbounded_channel().0, shutdown.clone()),
            shutdown,
            WindowChanges::new(),
        ));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let weak = Arc::downgrade(&coord);
        let registered = std::sync::atomic::AtomicBool::new(false);
        let recorded = Arc::clone(&calls);
        let external = Mutex::new((coord.subscribe_events(), coord.subscribe_actions()));
        coord.add_builtin_event_sink(move |_| {
            // External subscribers already hold this batch when the first
            // built-in delivery runs.
            {
                let mut external = external.lock();
                if external.0.try_recv().is_ok() {
                    recorded.lock().push("event");
                }
                if external.1.try_recv().is_ok() {
                    recorded.lock().push("action");
                }
            }
            recorded.lock().push("builtin event");
            let coord = weak.upgrade().expect("coordinator alive");
            // Fail instead of deadlocking if dispatch retains the registry lock.
            assert!(coord.shared.sinks.try_lock().is_some());
            if !registered.swap(true, std::sync::atomic::Ordering::Relaxed) {
                let recorded = Arc::clone(&recorded);
                coord.add_builtin_action_sink(move |_| {
                    recorded.lock().push("late action");
                    Ok(())
                });
            }
            // Deliveries can also read the published state and enqueue work.
            let _ = coord.snapshot();
            coord.enqueue(Input::Position(7));
        });
        let recorded = Arc::clone(&calls);
        coord.add_builtin_action_sink(move |_| {
            recorded.lock().push("builtin action");
            Ok(())
        });

        let events = [PlaybackEvent::new(PlaybackEventKind::Seeked)];
        let actions = [action()];
        assert!(dispatch(&coord.shared, &events, &actions).is_ok());
        assert_eq!(
            *calls.lock(),
            ["event", "action", "builtin event", "builtin action"]
        );
        calls.lock().clear();
        assert!(dispatch(&coord.shared, &events, &actions).is_ok());
        assert_eq!(
            *calls.lock(),
            [
                "event",
                "action",
                "builtin event",
                "builtin action",
                "late action"
            ]
        );
    }

    #[test]
    fn a_failed_action_stops_the_coordinator_with_its_error() {
        let rt = runtime();
        let shutdown = Shutdown::new().0;
        let mut coord = PlaybackCoordinator::new(
            LivePlatform::preparing(),
            Lifecycle::new(unbounded_channel().0, shutdown.clone()),
            shutdown,
            WindowChanges::new(),
        );
        let refused = jfn_mpv::Error::new(jfn_mpv::sys::mpv_error::MPV_ERROR_COMMAND);
        coord.add_builtin_action_sink(move |_| Err(refused));
        let PlaybackAction::ApplyTrackSelectionAndPlay(tracks) = action() else {
            panic!("action() applies tracks");
        };
        coord.enqueue(Input::LoadStarting {
            load_id: None,
            item_id: "item".into(),
            tracks,
        });
        coord.enqueue(Input::FileLoaded);
        coord.start(rt.handle()).expect("coordinator starts");
        assert!(matches!(
            rt.block_on(coord.stop()),
            Err(CoordinatorError::Action(source)) if source == refused
        ));
        assert!(coord.shared.shutdown.is_requested());
    }

    #[test]
    fn dispatch_prunes_subscribers_whose_receiver_is_gone() {
        let shutdown = Shutdown::new().0;
        let coord = PlaybackCoordinator::new(
            LivePlatform::preparing(),
            Lifecycle::new(unbounded_channel().0, shutdown.clone()),
            shutdown,
            WindowChanges::new(),
        );
        let mut kept = coord.subscribe_events();
        drop(coord.subscribe_events());
        drop(coord.subscribe_actions());
        let events = [PlaybackEvent::new(PlaybackEventKind::Seeked)];
        assert!(dispatch(&coord.shared, &events, &[]).is_ok());
        assert_eq!(coord.shared.sinks.lock().events.len(), 1);
        assert!(coord.shared.sinks.lock().actions.is_empty());
        assert!(kept.try_recv().is_ok());
        assert!(kept.try_recv().is_err());
    }

    #[test]
    fn stop_drains_accepted_inputs_with_live_producer_handles() {
        let rt = runtime();
        let shutdown = Shutdown::new().0;
        let mut coord = PlaybackCoordinator::new(
            LivePlatform::preparing(),
            Lifecycle::new(unbounded_channel().0, shutdown.clone()),
            shutdown,
            WindowChanges::new(),
        );
        let handle = coord.handle();
        handle.enqueue(Input::FileLoaded);
        handle.enqueue(Input::Position(42));
        coord.start(rt.handle()).expect("coordinator starts");
        assert!(rt.block_on(coord.stop()).is_ok());
        assert_eq!(coord.snapshot().presence, PlayerPresence::Present);
        assert_eq!(coord.snapshot().position_us, 42);
        assert!(coord.shared.tx.lock().is_none());
        handle.enqueue(Input::EndFile {
            reason: EndReason::Eof,
            error_message: String::new(),
            playlist_entry_id: None,
            inserted_entries: None,
        });
        assert_eq!(coord.snapshot().presence, PlayerPresence::Present);
    }

    #[test]
    fn snapshot_starts_fresh() {
        let shutdown = Shutdown::new().0;
        let coord = PlaybackCoordinator::new(
            LivePlatform::preparing(),
            Lifecycle::new(unbounded_channel().0, shutdown.clone()),
            shutdown,
            WindowChanges::new(),
        );
        let s = coord.snapshot();
        assert_eq!(s.presence, PlayerPresence::None);
        assert_eq!(s.phase, PlaybackPhase::Stopped);
        assert_eq!(s.rate, 1.0);
    }

    #[test]
    fn worker_updates_snapshot_after_input() {
        let rt = runtime();
        let shutdown = Shutdown::new().0;
        let mut coord = PlaybackCoordinator::new(
            LivePlatform::preparing(),
            Lifecycle::new(unbounded_channel().0, shutdown.clone()),
            shutdown,
            WindowChanges::new(),
        );
        // Subscribe BEFORE enqueuing so the first dispatched batch reaches
        // this queue. The worker publishes the snapshot before it sends, so
        // receiving = snapshot is up-to-date.
        let mut events = coord.subscribe_events();
        coord.start(rt.handle()).expect("coordinator starts");
        coord.enqueue(Input::FileLoaded);
        events
            .blocking_recv()
            .expect("worker never published an event");
        let s = coord.snapshot();
        assert_eq!(s.presence, PlayerPresence::Present);
        assert_eq!(s.phase, PlaybackPhase::Starting);
        assert!(rt.block_on(coord.stop()).is_ok());
    }
}
