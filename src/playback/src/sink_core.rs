//! Shared scaffolding for OS "now playing" media sinks (macOS
//! MPNowPlayingInfoCenter, Windows SMTC). Both platforms drove an
//! identical queue + consumer-thread harness and the same
//! kind→phase / command-dispatch logic; that lives here once. Each
//! platform supplies only a [`QueuedSink`] whose `deliver` drives its
//! native transport.
//!
//! [`seek_to_ms`] so transport command semantics live in one place.

// =====================================================================
// Transport commands — shared by every sink (macOS / Windows / MPRIS).
// =====================================================================

/// A media-key / remote command the OS transport can raise.
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum MediaCommand {
    Play,
    Pause,
    PlayPause,
    Stop,
    Next,
    Previous,
}

/// Execute a transport command: play/pause/stop go straight to mpv;
/// next/previous route to the JS UI (the queue lives in jellyfin-web).
pub fn execute(cmd: MediaCommand) {
    match cmd {
        MediaCommand::Play => jfn_mpv::api::jfn_mpv_play(),
        MediaCommand::Pause => jfn_mpv::api::jfn_mpv_pause(),
        MediaCommand::PlayPause => jfn_mpv::api::jfn_mpv_toggle_pause(),
        MediaCommand::Stop => jfn_mpv::api::jfn_mpv_stop(),
        MediaCommand::Next => {
            crate::exec_js::call("if(window._nativeHostInput) window._nativeHostInput(['next']);")
        }
        MediaCommand::Previous => crate::exec_js::call(
            "if(window._nativeHostInput) window._nativeHostInput(['previous']);",
        ),
    }
}

/// Seek the UI to an absolute position in milliseconds. Routes to the JS
/// UI, which is the seek authority; mpv follows once the UI re-issues play.
pub fn seek_to_ms(ms: i64) {
    crate::exec_js::call(&format!("if(window._nativeSeek) window._nativeSeek({ms});"));
}

/// Rate-limits now-playing timeline pushes.
#[derive(Default)]
pub struct PositionThrottle {
    last: Option<std::time::Instant>,
    forced: bool,
}

impl PositionThrottle {
    /// Minimum wall-clock gap between two unforced pushes.
    pub const INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

    #[must_use]
    pub const fn new() -> Self {
        Self {
            last: None,
            forced: false,
        }
    }

    /// Make the next [`due`](Self::due) call report true whatever the elapsed
    /// time.
    pub const fn force_next(&mut self) {
        self.forced = true;
    }

    /// True when a push is due at `now`. A `force` argument or a pending
    /// [`force_next`](Self::force_next) bypasses the elapsed check, as does the
    /// first call after construction. A true result records the push.
    pub fn due(&mut self, now: std::time::Instant, force: bool) -> bool {
        let forced = force || self.forced;
        let elapsed_ok = self.last.is_none_or(|last| now - last >= Self::INTERVAL);
        if !forced && !elapsed_ok {
            return false;
        }
        self.forced = false;
        self.last = Some(now);
        true
    }
}

// =====================================================================
// Consumer-thread harness — used only by the macOS / Windows sinks; the
// =====================================================================

mod harness {
    use parking_lot::Mutex;
    use tokio::sync::mpsc::UnboundedReceiver;
    use tokio::sync::oneshot;

    use crate::types::{PlaybackEvent, PlaybackEventKind};

    /// Coarse playback phase the OS transports care about. mpv's richer
    /// `PlaybackPhase` collapses to these three for now-playing display.
    #[derive(Copy, Clone, PartialEq, Eq)]
    pub enum Phase {
        Playing,
        Paused,
        Stopped,
    }

    /// Map a playback event kind to the coarse transport phase.
    pub fn map_kind_to_phase(kind: PlaybackEventKind) -> Phase {
        match kind {
            PlaybackEventKind::Started => Phase::Playing,
            PlaybackEventKind::Paused | PlaybackEventKind::TrackLoaded => Phase::Paused,
            PlaybackEventKind::Finished
            | PlaybackEventKind::Canceled
            | PlaybackEventKind::Error => Phase::Stopped,
            _ => Phase::Stopped,
        }
    }

    /// A platform now-playing transport. The harness owns the event queue
    /// and the consumer thread; the impl only reacts to events.
    ///
    /// Not `Send`: the impl is built on, and never leaves, the consumer
    /// thread — only the `build` closure crosses the thread boundary. This
    /// lets backends hold thread-affine handles (e.g. Windows COM SMTC
    /// interfaces) directly.
    pub trait QueuedSink {
        /// Called once on the consumer thread before draining begins.
        fn init(&mut self);
        /// Called for every queued event, in order.
        fn deliver(&mut self, ev: &PlaybackEvent);
        /// Called once on the consumer thread after `stop` and the final drain.
        fn teardown(&mut self);
    }

    /// Stop signal for the consumer, present only while a sink runs. `stop`
    /// takes and fires it; the consumer then drains what is queued and exits.
    static STOP_TX: Mutex<Option<oneshot::Sender<()>>> = Mutex::new(None);

    /// Consumer-thread join handle for the currently running sink, if any.
    /// `stop()` joins this before returning so a caller that immediately
    /// calls `run_sink()` again (e.g. `win_on_window_handle_changed`
    /// rebinding SMTC to a new mpv HWND) never has the old and new
    /// consumer threads' native transport teardown/init overlap.
    static CONSUMER_HANDLE: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

    /// Start the process-wide media sink. `build` constructs the platform
    /// [`QueuedSink`] on the consumer thread (so native transport handles are
    /// created there). The sink's events come from its own coordinator
    /// subscription, taken here so nothing dispatched after this call is
    /// missed. No-op if already running.
    pub fn run_sink<S, F>(thread_name: &str, build: F)
    where
        S: QueuedSink,
        F: FnOnce() -> S + Send + 'static,
    {
        let (stop_tx, stop_rx) = oneshot::channel();
        {
            let mut slot = STOP_TX.lock();
            if slot.is_some() {
                return;
            }
            *slot = Some(stop_tx);
        }

        let events = crate::ffi::subscribe_events();

        match std::thread::Builder::new()
            .name(thread_name.to_owned())
            .spawn(move || consumer_thread(events, stop_rx, build))
        {
            Ok(handle) => *CONSUMER_HANDLE.lock() = Some(handle),
            Err(e) => {
                drop(STOP_TX.lock().take());
                eprintln!("[playback] failed to spawn media-sink thread: {e}");
            }
        }
    }

    /// Signal the consumer to stop and block until its thread has actually
    /// drained, torn down and exited. No-op if not running.
    pub fn stop() {
        if let Some(stop_tx) = STOP_TX.lock().take() {
            let _ = stop_tx.send(());
        }
        if let Some(handle) = CONSUMER_HANDLE.lock().take()
            && let Err(e) = handle.join()
        {
            eprintln!("[playback] media-sink thread panicked: {e:?}");
        }
    }

    /// Body of the consumer thread. The sink is thread-affine, so it keeps
    /// its own thread; the waiting runs on a private current-thread runtime.
    fn consumer_thread<S: QueuedSink>(
        events: Option<UnboundedReceiver<PlaybackEvent>>,
        stop: oneshot::Receiver<()>,
        build: impl FnOnce() -> S,
    ) {
        let rt = match tokio::runtime::Builder::new_current_thread().build() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("[playback] failed to build media-sink runtime: {e}");
                return;
            }
        };
        let mut sink = build();
        sink.init();
        rt.block_on(consume(&mut sink, events, stop));
        sink.teardown();
    }

    /// Deliver events in order until `stop` fires, then deliver what is
    /// still queued. With no coordinator, or once it is gone, there is
    /// nothing to deliver and this only waits for `stop`.
    async fn consume<S: QueuedSink>(
        sink: &mut S,
        events: Option<UnboundedReceiver<PlaybackEvent>>,
        mut stop: oneshot::Receiver<()>,
    ) {
        let Some(mut events) = events else {
            let _ = stop.await;
            return;
        };
        loop {
            tokio::select! {
                biased;
                _ = &mut stop => break,
                ev = events.recv() => match ev {
                    Some(ev) => sink.deliver(&ev),
                    None => {
                        let _ = (&mut stop).await;
                        return;
                    }
                },
            }
        }
        while let Ok(ev) = events.try_recv() {
            sink.deliver(&ev);
        }
    }
}

pub use harness::{Phase, QueuedSink, map_kind_to_phase, run_sink, stop};
