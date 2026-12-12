//! Coordinator: owns the state machine, the worker task and the fanout.
//!
//! Producers post inputs from any thread. The worker, a task on the shared
//! runtime, runs the transitions, publishes the snapshot on a watch and hands
//! each batch to the delivery thread. The delivery thread sends the batch to
//! each subscriber's queue and makes the built-in deliveries. Those are
//! synchronous calls into mpv, the platform and CEF, so they have a thread of
//! their own.

use parking_lot::Mutex;
use std::sync::Arc;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::state_machine::PlaybackStateMachine;
use crate::types::{
    EndReason, MediaMetadata, MediaType, PlaybackAction, PlaybackBufferedRange, PlaybackEvent,
    PlaybackEventKind, PlaybackSnapshot,
};

#[derive(Debug)]
pub enum Input {
    FileLoaded,
    LoadStarting(String),
    PauseChanged(bool),
    EndFile {
        reason: EndReason,
        error_message: String,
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
}

struct Shared {
    /// Producer end, cleared by `stop` so the worker's `recv` ends even
    /// while handles remain alive.
    tx: Mutex<Option<UnboundedSender<Input>>>,
    /// The canonical snapshot; only the latest matters.
    snapshot: watch::Sender<PlaybackSnapshot>,
    sinks: Mutex<Sinks>,
}

type BuiltinEventSink = Arc<dyn Fn(&PlaybackEvent) + Send + Sync>;
type BuiltinActionSink = Arc<dyn Fn(&PlaybackAction) + Send + Sync>;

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
    pub(crate) window_subscription: Option<jfn_platform_abi::WindowSubscription>,
    shared: Arc<Shared>,
    /// Handed to the worker by `start`; `None` afterwards, which makes a
    /// second `start` a no-op.
    rx: Option<UnboundedReceiver<Input>>,
    /// The worker task and the delivery thread; `stop` waits on both.
    worker: Option<(JoinHandle<()>, std::thread::JoinHandle<()>)>,
}

#[derive(Clone)]
pub struct CoordinatorHandle(Arc<Shared>);

impl CoordinatorHandle {
    pub fn enqueue(&self, in_: Input) {
        if let Some(tx) = self.0.tx.lock().as_ref() {
            let _ = tx.send(in_);
        }
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        self.0.snapshot.borrow().clone()
    }
}

impl PlaybackCoordinator {
    #[must_use]
    pub fn new() -> Self {
        let (tx, rx) = unbounded_channel();
        Self {
            window_subscription: None,
            shared: Arc::new(Shared {
                tx: Mutex::new(Some(tx)),
                snapshot: watch::Sender::new(PlaybackSnapshot::fresh()),
                sinks: Mutex::new(Sinks::default()),
            }),
            rx: Some(rx),
            worker: None,
        }
    }

    /// Spawns the worker task on `rt`, and the delivery thread.
    pub fn start(&mut self, rt: &tokio::runtime::Handle) {
        let Some(rx) = self.rx.take() else {
            return;
        };
        let (batches, delivery) = unbounded_channel();
        let delivered = Arc::clone(&self.shared);
        let delivery = std::thread::spawn(move || deliver_batches(delivery, &delivered));
        let shared = Arc::clone(&self.shared);
        self.worker = Some((rt.spawn(worker(rx, shared, batches)), delivery));
    }

    /// Close the input queue and wait until the worker has drained it and
    /// every batch it produced has been delivered.
    ///
    /// # Errors
    /// Fails with the panic of the worker or of the delivery thread.
    pub async fn stop(&mut self) -> std::thread::Result<()> {
        self.close();
        let Some((worker, delivery)) = self.worker.take() else {
            return Ok(());
        };
        let worker = worker
            .await
            .or_else(|e| e.try_into_panic().map_or(Ok(()), Err));
        // The worker held the only batch sender, so the delivery thread ends
        // once it has delivered what was queued.
        let delivery = delivery.join();
        worker.and(delivery)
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
        let (tx, rx) = unbounded_channel();
        self.shared.sinks.lock().events.push(tx);
        rx
    }

    /// A queue that receives every action dispatched from now on, each exactly
    /// once and in order.
    #[must_use]
    pub fn subscribe_actions(&self) -> UnboundedReceiver<PlaybackAction> {
        let (tx, rx) = unbounded_channel();
        self.shared.sinks.lock().actions.push(tx);
        rx
    }

    pub(crate) fn add_builtin_event_sink(
        &self,
        sink: impl Fn(&PlaybackEvent) + Send + Sync + 'static,
    ) {
        self.shared.sinks.lock().builtin_events.push(Arc::new(sink));
    }

    pub(crate) fn add_builtin_action_sink(
        &self,
        sink: impl Fn(&PlaybackAction) + Send + Sync + 'static,
    ) {
        self.shared
            .sinks
            .lock()
            .builtin_actions
            .push(Arc::new(sink));
    }
}

impl Default for PlaybackCoordinator {
    fn default() -> Self {
        Self::new()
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
        for input in pending_batch(&mut rx, first) {
            apply(&mut sm, input, &mut events);
            actions.extend(sm.consume_actions());
        }

        let snap = sm.snapshot();
        for e in &mut events {
            e.snapshot = snap.clone();
        }
        shared.snapshot.send_replace(snap);

        // The delivery thread outlives this task; a failed send means it
        // panicked, which `stop` reports.
        let _ = batches.send((events, actions));
    }
}

/// Entry of the delivery thread: its body is one async loop on a private
/// runtime, whose only wait is the worker's batches.
fn deliver_batches(batches: UnboundedReceiver<Batch>, shared: &Shared) {
    match tokio::runtime::Builder::new_current_thread().build() {
        Ok(rt) => rt.block_on(deliver(batches, shared)),
        Err(e) => eprintln!("[playback] failed to build coordinator delivery runtime: {e}"),
    }
}

/// One dispatch per worker pass, in order.
async fn deliver(mut batches: UnboundedReceiver<Batch>, shared: &Shared) {
    while let Some((events, actions)) = batches.recv().await {
        dispatch(shared, &events, &actions);
    }
}

/// Capture the queued count once so producers cannot extend this batch
/// indefinitely and starve snapshot publication and sink delivery.
fn pending_batch(
    rx: &mut UnboundedReceiver<Input>,
    first: Input,
) -> impl Iterator<Item = Input> + '_ {
    let queued = rx.len();
    std::iter::once(first).chain((0..queued).map_while(move |_| rx.try_recv().ok()))
}

/// Send the batch to every subscriber, in subscription order, and drop the
/// subscribers whose receiver is gone.
fn publish<T: Clone>(subscribers: &mut Vec<UnboundedSender<T>>, batch: &[T]) {
    subscribers
        .retain(|tx| !tx.is_closed() && batch.iter().all(|item| tx.send(item.clone()).is_ok()));
}

fn dispatch(shared: &Shared, events: &[PlaybackEvent], actions: &[PlaybackAction]) {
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
            sink(action);
        }
    }
}

fn apply(sm: &mut PlaybackStateMachine, input: Input, out: &mut Vec<PlaybackEvent>) {
    let mut emitted = match input {
        Input::FileLoaded => sm.on_file_loaded(),
        Input::LoadStarting(id) => sm.on_load_starting(id),
        Input::PauseChanged(paused) => sm.on_pause_changed(paused),
        Input::EndFile {
            reason,
            error_message,
        } => sm.on_end_file(reason, error_message),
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
            let mut ev = PlaybackEvent::new(PlaybackEventKind::MetadataChanged);
            ev.metadata = m;
            events.push(ev);
            events
        }
        Input::Artwork(uri) => {
            let mut ev = PlaybackEvent::new(PlaybackEventKind::ArtworkChanged);
            ev.artwork_uri = uri;
            vec![ev]
        }
        Input::QueueCaps {
            can_go_next,
            can_go_prev,
        } => {
            let mut ev = PlaybackEvent::new(PlaybackEventKind::QueueCapsChanged);
            ev.can_go_next = can_go_next;
            ev.can_go_prev = can_go_prev;
            vec![ev]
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
    use crate::types::{PlaybackActionKind, PlaybackPhase, PlayerPresence};

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .build()
            .expect("test runtime")
    }

    #[test]
    fn batch_leaves_new_arrivals_for_the_next_dispatch() {
        let (tx, mut rx) = unbounded_channel();
        tx.send(Input::Position(1)).expect("receiver alive");
        let first = rx.try_recv().expect("first input");
        tx.send(Input::Position(2)).expect("receiver alive");
        let batch = pending_batch(&mut rx, first);
        tx.send(Input::Position(3)).expect("receiver alive");

        let positions: Vec<_> = batch
            .map(|input| match input {
                Input::Position(position) => position,
                _ => unreachable!("only positions queued"),
            })
            .collect();
        assert_eq!(positions, [1, 2]);
        assert!(matches!(rx.try_recv(), Ok(Input::Position(3))));
    }

    #[test]
    fn dispatch_allows_registration_for_the_next_batch_and_preserves_order() {
        let coord = Arc::new(PlaybackCoordinator::new());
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
                });
            }
            // Deliveries can also read the published state and enqueue work.
            let _ = coord.snapshot();
            coord.enqueue(Input::Position(7));
        });
        let recorded = Arc::clone(&calls);
        coord.add_builtin_action_sink(move |_| recorded.lock().push("builtin action"));

        let events = [PlaybackEvent::new(PlaybackEventKind::Seeked)];
        let actions = [PlaybackAction {
            kind: PlaybackActionKind::ApplyPendingTrackSelectionAndPlay,
        }];
        dispatch(&coord.shared, &events, &actions);
        assert_eq!(
            *calls.lock(),
            ["event", "action", "builtin event", "builtin action"]
        );
        calls.lock().clear();
        dispatch(&coord.shared, &events, &actions);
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
    fn dispatch_prunes_subscribers_whose_receiver_is_gone() {
        let coord = PlaybackCoordinator::new();
        let mut kept = coord.subscribe_events();
        drop(coord.subscribe_events());
        drop(coord.subscribe_actions());
        let events = [PlaybackEvent::new(PlaybackEventKind::Seeked)];
        dispatch(&coord.shared, &events, &[]);
        assert_eq!(coord.shared.sinks.lock().events.len(), 1);
        assert!(coord.shared.sinks.lock().actions.is_empty());
        assert!(kept.try_recv().is_ok());
        assert!(kept.try_recv().is_err());
    }

    #[test]
    fn stop_drains_accepted_inputs_with_live_producer_handles() {
        let rt = runtime();
        let mut coord = PlaybackCoordinator::new();
        let handle = coord.handle();
        handle.enqueue(Input::FileLoaded);
        handle.enqueue(Input::Position(42));
        coord.start(rt.handle());
        assert!(rt.block_on(coord.stop()).is_ok());
        assert_eq!(coord.snapshot().presence, PlayerPresence::Present);
        assert_eq!(coord.snapshot().position_us, 42);
        assert!(coord.shared.tx.lock().is_none());
        handle.enqueue(Input::EndFile {
            reason: EndReason::Eof,
            error_message: String::new(),
        });
        assert_eq!(coord.snapshot().presence, PlayerPresence::Present);
    }

    #[test]
    fn snapshot_starts_fresh() {
        let coord = PlaybackCoordinator::new();
        let s = coord.snapshot();
        assert_eq!(s.presence, PlayerPresence::None);
        assert_eq!(s.phase, PlaybackPhase::Stopped);
        assert_eq!(s.rate, 1.0);
    }

    #[test]
    fn worker_updates_snapshot_after_input() {
        let rt = runtime();
        let mut coord = PlaybackCoordinator::new();
        // Subscribe BEFORE enqueuing so the first dispatched batch reaches
        // this queue. The worker publishes the snapshot before it sends, so
        // receiving = snapshot is up-to-date.
        let mut events = coord.subscribe_events();
        coord.start(rt.handle());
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
