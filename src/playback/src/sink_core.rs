//! Shared scaffolding for OS "now playing" media sinks (macOS
//! `MPNowPlayingInfoCenter`, Windows SMTC).
//!
//! Both platforms drove an
//! identical queue + consumer-thread harness and the same
//! kind→phase / command-dispatch logic; that lives here once. Each
//! platform supplies only a [`QueuedSink`] whose `deliver` drives its
//! native transport.
//!
//! The transport commands every sink raises live here too, so their semantics
//! live in one place.

use crate::coordinator::{CoordinatorHandle, Input};
use crate::types::WebTransport;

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
///
/// # Errors
/// The mpv error for queueing the command.
pub fn execute(cmd: MediaCommand, playback: &CoordinatorHandle) -> jfn_mpv::Result<()> {
    match cmd {
        MediaCommand::Play => playback.player().mpv()?.play(),
        MediaCommand::Pause => playback.player().mpv()?.pause(),
        MediaCommand::PlayPause => playback.player().mpv()?.toggle_pause(),
        MediaCommand::Stop => playback.player().mpv()?.stop(),
        MediaCommand::Next => {
            playback.enqueue(Input::WebTransport(WebTransport::Next));
            Ok(())
        }
        MediaCommand::Previous => {
            playback.enqueue(Input::WebTransport(WebTransport::Previous));
            Ok(())
        }
    }
}

/// Seek the UI to an absolute position in milliseconds. Routes to the JS
/// UI, which is the seek authority; mpv follows once the UI re-issues play.
pub fn seek_to_ms(ms: i64, playback: &CoordinatorHandle) {
    playback.enqueue(Input::WebTransport(WebTransport::SeekToMs(ms)));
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
    use jfn_platform_abi::{DetachError, PlatformError};
    use tokio::sync::mpsc::UnboundedReceiver;
    use tokio::sync::oneshot;

    use crate::shutdown::Shutdown;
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
    #[must_use]
    pub const fn map_kind_to_phase(kind: PlaybackEventKind) -> Phase {
        match kind {
            PlaybackEventKind::Started => Phase::Playing,
            PlaybackEventKind::Paused | PlaybackEventKind::TrackLoaded => Phase::Paused,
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
    pub trait QueuedSink: Sized {
        /// Called for every queued event, in order.
        ///
        /// # Errors
        /// Fails when the native transport refuses the event.
        fn deliver(&mut self, ev: &PlaybackEvent) -> Result<(), PlatformError>;
        /// # Errors
        /// Fails when the native transport cannot be released.
        fn teardown(self) -> Result<(), PlatformError>;
    }

    /// A media sink running on its own thread, which drains what is queued and
    /// ends once this stops it or is dropped.
    pub struct RunningSink {
        stop: oneshot::Sender<()>,
        consumer: std::thread::JoinHandle<Result<(), PlatformError>>,
    }

    /// Starts a media sink.
    ///
    /// `build` sets up the platform
    /// [`QueuedSink`] on the consumer thread (so native transport handles are
    /// created there). `events` is the sink's own coordinator subscription.
    /// A sink that fails while running requests `shutdown`, and
    /// [`RunningSink::stop`] returns why.
    ///
    /// # Errors
    /// Fails when the sink's runtime or thread cannot be created.
    pub fn run_sink<S, F>(
        thread_name: &str,
        events: UnboundedReceiver<PlaybackEvent>,
        shutdown: Shutdown,
        build: F,
    ) -> Result<RunningSink, PlatformError>
    where
        S: QueuedSink,
        F: FnOnce() -> Result<S, PlatformError> + Send + 'static,
    {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .map_err(|e| PlatformError::new("media session runtime", e))?;
        let (stop, stopped) = oneshot::channel();
        let consumer = std::thread::Builder::new()
            .name(thread_name.to_owned())
            .spawn(move || {
                let ended = consumer_thread(&runtime, events, stopped, build);
                if ended.is_err() {
                    shutdown.request();
                }
                ended
            })
            .map_err(|e| PlatformError::new("media session thread", e))?;
        Ok(RunningSink { stop, consumer })
    }

    impl RunningSink {
        /// Ends the sink and blocks until its thread has drained, torn down
        /// and exited.
        ///
        /// # Errors
        /// Fails with what ended the sink's thread early, or with its panic.
        pub fn stop(self) -> Result<(), PlatformError> {
            drop(self.stop);
            self.consumer.join().unwrap_or_else(|_panic| {
                Err(PlatformError::new("media session", "its thread panicked"))
            })
        }
    }

    /// Body of the consumer thread. The sink is thread-affine, so it keeps
    /// its own thread; the waiting runs on a private current-thread runtime.
    fn consumer_thread<S: QueuedSink>(
        runtime: &tokio::runtime::Runtime,
        events: UnboundedReceiver<PlaybackEvent>,
        stop: oneshot::Receiver<()>,
        build: impl FnOnce() -> Result<S, PlatformError>,
    ) -> Result<(), PlatformError> {
        let mut sink = build()?;
        let consumed = runtime.block_on(consume(&mut sink, events, stop));
        let released = sink.teardown();
        DetachError::first([
            consumed.map_err(|e| DetachError::new("delivery", e)),
            released.map_err(|e| DetachError::new("release", e)),
        ])
        .map_err(|e| PlatformError::new("media session", e))
    }

    async fn consume<S: QueuedSink>(
        sink: &mut S,
        mut events: UnboundedReceiver<PlaybackEvent>,
        mut stop: oneshot::Receiver<()>,
    ) -> Result<(), PlatformError> {
        loop {
            tokio::select! {
                biased;
                _ = &mut stop => break,
                ev = events.recv() => if let Some(ev) = ev { sink.deliver(&ev)?; } else {
                    let _ = (&mut stop).await;
                    return Ok(());
                },
            }
        }
        while let Ok(ev) = events.try_recv() {
            sink.deliver(&ev)?;
        }
        Ok(())
    }
}

pub use harness::{Phase, QueuedSink, RunningSink, map_kind_to_phase, run_sink};
