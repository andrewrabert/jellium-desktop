//! Adapters wiring [`crate::ingest`] to the rest of the world.
//!
//! These are the entry points that feed what mpv and the window report into
//! one coordinator's [`IngestState`], and [`MpvIngestion`], the threads that
//! feed it for as long as playback runs.

use std::ops::ControlFlow;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use jfn_color::Rgb;
use jfn_mpv::{Event, FIRE_AND_FORGET_REPLY, Handle, PropertyValue};
use jfn_platform_abi::{DisplayBackend, ExtentError, LogicalSize, Scale, WindowStateError};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::watch;

use crate::coordinator::CoordinatorHandle;
use crate::ingest::{
    IngestCtx, IngestOut, extent_at, ingest_event_for_ffi, ingest_property_for_ffi,
};

pub use crate::ingest::IngestError;

#[derive(Debug, thiserror::Error)]
pub enum WindowModeError {
    #[error("window state: {0}")]
    WindowState(#[source] WindowStateError),
    #[error(transparent)]
    Ingest(#[from] IngestError),
}

/// The installed platform: the scale it reports, and the logical content size
/// the OS holds where the OS is the authority for it.
struct PlatformCtx<'a>(&'a dyn jfn_platform_abi::Platform);

impl IngestCtx for PlatformCtx<'_> {
    fn scale(&self) -> Result<Scale, WindowStateError> {
        self.0.scale()
    }

    fn os_logical_size(&self) -> Option<LogicalSize> {
        self.0.mpv_host().logical_content_size()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RescaleError {
    #[error("window scale: {0}")]
    Scale(#[from] WindowStateError),
    #[error(transparent)]
    Extent(#[from] ExtentError),
}

impl CoordinatorHandle {
    /// Feeds one mpv event in; `Break` once mpv has shut down.
    ///
    /// # Errors
    /// Fails when the event's window dimensions or scale do not name a window
    /// extent, or when the event is mpv's refusal of a request.
    pub async fn ingest_mpv_event(
        &self,
        event: &Event,
        platform: &dyn jfn_platform_abi::Platform,
    ) -> Result<ControlFlow<()>, IngestError> {
        let outs = ingest_event_for_ffi(event, self.observed(), &PlatformCtx(platform))?;
        let (flow, replaced) = self.dispatch(outs);
        if let Some(id) = replaced {
            platform.on_window_handle_changed(id).await;
        }
        Ok(flow)
    }

    fn dispatch(&self, outs: Vec<IngestOut>) -> (ControlFlow<()>, Option<i64>) {
        let mut flow = ControlFlow::Continue(());
        let mut replaced = None;
        for o in outs {
            match o {
                IngestOut::Input(i) => self.enqueue(i),
                IngestOut::WindowHandleChanged(id) => replaced = Some(id),
                IngestOut::WindowExtentChanged => self.window_changes().notify(),
                IngestOut::Shutdown => flow = ControlFlow::Break(()),
            }
        }
        (flow, replaced)
    }

    /// # Errors
    /// Fails when the window state cannot be read, other than a window not yet
    /// existing or stating no web offset, or when ingesting it fails.
    pub fn reconcile_window_mode(&self) -> Result<(), WindowModeError> {
        use crate::ingest::observe_id::{FULLSCREEN, WINDOW_MAX};
        let Some(lease) = self.platform().lease() else {
            return Ok(());
        };
        let window = match lease.platform().window_owner().source().window_state() {
            Ok(window) => window,
            Err(WindowStateError::NoWindow | WindowStateError::WebOffsetUnstated) => {
                return Ok(());
            }
            Err(e) => return Err(WindowModeError::WindowState(e)),
        };
        let ctx = PlatformCtx(lease.platform());
        for (property, value) in [
            (FULLSCREEN, window.fullscreen),
            (WINDOW_MAX, window.maximized),
        ] {
            let value = PropertyValue::Flag(value);
            // Neither property reports a replaced window, so nothing is left to await.
            let _ = self.dispatch(ingest_property_for_ffi(
                property,
                &value,
                self.observed(),
                &ctx,
            )?);
        }
        Ok(())
    }

    #[must_use]
    pub fn fullscreen(&self) -> bool {
        self.observed().fullscreen()
    }

    /// Rebuilds the window extent from the scale the platform reports now and
    /// the host's current logical content size, then wakes the window-changed
    /// subscribers.
    ///
    /// `false` when neither a logical content size nor a stored
    /// extent is available.
    ///
    /// # Errors
    /// Fails when the platform reports no scale or the size names no extent at it.
    pub fn rescale_window_extent(&self) -> Result<bool, RescaleError> {
        let Some(lease) = self.platform().lease() else {
            return Ok(false);
        };
        let plat = lease.platform();
        let logical = match plat.mpv_host().logical_content_size() {
            Some(logical) => logical,
            None => match self.observed().window_extent() {
                Some(extent) => extent.logical(),
                None => return Ok(false),
            },
        };
        let extent = extent_at(plat.scale()?, logical)?;
        self.observed().set_window_extent(extent);
        self.window_changes().notify();
        Ok(true)
    }

    #[must_use]
    pub fn display_hz(&self) -> f64 {
        self.observed().display_hz()
    }

    /// Sync mpv read for `display-fps`; seeds [`Self::display_hz`] from a
    /// non-event context. Must not be called from inside an mpv event
    /// callback — sync property reads from the event thread deadlock.
    ///
    /// An unavailable property leaves the rate as it was.
    ///
    /// # Errors
    /// Any other mpv error for the read.
    pub fn seed_display_hz(&self, mpv: &Handle) -> jfn_mpv::Result<()> {
        match mpv.get_property::<f64>("display-fps") {
            Ok(fps) => {
                if fps > 0.0 {
                    self.observed().set_display_hz(fps);
                }
                Ok(())
            }
            Err(e) if e.code == jfn_mpv::sys::mpv_error::MPV_ERROR_PROPERTY_UNAVAILABLE => Ok(()),
            Err(e) => Err(e),
        }
    }
}

// ---------------------------------------------------------------------
// Property observation
// ---------------------------------------------------------------------

/// Register the property observations whose IDs are dispatched by the
/// ingest layer.
///
/// Backend selection skips `osd-dimensions`, `fullscreen`,
/// `window-maximized` and `window-id` on Wayland, X11 and Windows — the
/// app owns the toplevel there, so the host window feeds dims and mode through the native
/// [`jfn_platform_abi::WindowSource`] (via [`jfn_platform_abi::WindowChanges`] →
/// [`CoordinatorHandle::reconcile_window_mode`]) instead, and mpv's own properties
/// either never change (mode) or describe an embedded child, not the
/// window.
///
/// # Errors
/// The mpv error for the first property mpv did not observe.
pub fn observe_mpv_properties(mpv: &Handle, backend: DisplayBackend) -> jfn_mpv::Result<()> {
    use crate::ingest::observe_id::{
        CACHE_STATE, CORE_IDLE, DISPLAY_FPS, DURATION, FULLSCREEN, OSD_DIMS, PAUSE,
        PAUSED_FOR_CACHE, SEEKING, SPEED, TIME_POS, VIDEO_FRAME_INFO, WINDOW_ID, WINDOW_MAX,
    };
    use jfn_mpv::sys::mpv_format;

    // window-id precedes osd-dimensions so the platform's window handle
    // resolves before the first digest asks the platform for scale.
    let pairs = [
        (WINDOW_ID, "window-id", mpv_format::MPV_FORMAT_INT64),
        (OSD_DIMS, "osd-dimensions", mpv_format::MPV_FORMAT_NODE),
        (FULLSCREEN, "fullscreen", mpv_format::MPV_FORMAT_FLAG),
        (PAUSE, "pause", mpv_format::MPV_FORMAT_FLAG),
        (TIME_POS, "time-pos", mpv_format::MPV_FORMAT_DOUBLE),
        (DURATION, "duration", mpv_format::MPV_FORMAT_DOUBLE),
        (SPEED, "speed", mpv_format::MPV_FORMAT_DOUBLE),
        (SEEKING, "seeking", mpv_format::MPV_FORMAT_FLAG),
        (DISPLAY_FPS, "display-fps", mpv_format::MPV_FORMAT_DOUBLE),
        (
            CACHE_STATE,
            "demuxer-cache-state",
            mpv_format::MPV_FORMAT_NODE,
        ),
        (WINDOW_MAX, "window-maximized", mpv_format::MPV_FORMAT_FLAG),
        (
            PAUSED_FOR_CACHE,
            "paused-for-cache",
            mpv_format::MPV_FORMAT_FLAG,
        ),
        (CORE_IDLE, "core-idle", mpv_format::MPV_FORMAT_FLAG),
        (
            VIDEO_FRAME_INFO,
            "video-frame-info",
            mpv_format::MPV_FORMAT_NODE,
        ),
    ];

    for (id, name, fmt) in pairs {
        if backend != DisplayBackend::MacOS
            && matches!(id, OSD_DIMS | FULLSCREEN | WINDOW_MAX | WINDOW_ID)
        {
            continue;
        }
        mpv.observe_property(id, name, fmt)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Rust-owned mpv event threads
// ---------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum IngestionStartError {
    #[error("mpv ingest runtime: {0}")]
    Runtime(#[source] std::io::Error),
    #[error("mpv event thread: {0}")]
    EventThread(#[source] std::io::Error),
    #[error("mpv ingest thread: {0}")]
    IngestThread(#[source] std::io::Error),
    #[error("mpv ingest thread: {ingest}; {events}")]
    IngestThreadAndEvents {
        ingest: std::io::Error,
        events: jfn_mpv::EventLoopError,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum IngestionError {
    #[error("mpv event: {0}")]
    Ingest(#[from] IngestError),
    #[error("mpv background color: {0}")]
    BackgroundColor(#[source] jfn_mpv::Error),
    #[error("window fullscreen: {0}")]
    Fullscreen(#[from] jfn_platform_abi::PlatformError),
    #[error(transparent)]
    EventLoop(#[from] jfn_mpv::EventLoopError),
    #[error("the mpv ingest thread panicked")]
    IngestThreadPanicked,
    #[error("{events}; {ingest}")]
    EventLoopAndIngest {
        events: jfn_mpv::EventLoopError,
        ingest: Box<Self>,
    },
}

pub struct MpvIngestion {
    events: jfn_mpv::EventLoop,
    ingest: JoinHandle<Result<(), IngestionError>>,
}

impl MpvIngestion {
    /// Spawn the [`jfn_mpv::EventLoop`] drain thread plus the ingest
    /// consumer thread that reads its receiver. An ingest thread that fails
    /// requests the app's shutdown; [`Self::stop`] returns why.
    ///
    /// # Errors
    /// The I/O error from building the runtime or spawning either thread.
    pub fn start(
        mpv: Arc<Handle>,
        playback: CoordinatorHandle,
        theme_color: watch::Receiver<Rgb>,
    ) -> Result<Self, IngestionStartError> {
        // The ingest thread's private runtime; the timer is for the platform's
        // bounded rebind to a replaced window.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .map_err(IngestionStartError::Runtime)?;
        let (events, rx) = jfn_mpv::EventLoop::spawn(Arc::clone(&mpv))
            .map_err(IngestionStartError::EventThread)?;
        let ingest = thread::Builder::new()
            .name("jfn-mpv-ingest".into())
            .spawn(move || {
                let ended = rt.block_on(ingest_events(rx, &mpv, &playback, theme_color));
                if ended.is_err() {
                    playback.shutdown().request();
                }
                ended
            });
        match ingest {
            Ok(ingest) => Ok(Self { events, ingest }),
            Err(ingest) => Err(match events.stop() {
                Ok(()) => IngestionStartError::IngestThread(ingest),
                Err(events) => IngestionStartError::IngestThreadAndEvents { ingest, events },
            }),
        }
    }

    /// # Errors
    /// Why ingestion ended early, or which of its threads panicked.
    pub fn stop(self) -> Result<(), IngestionError> {
        let events = self.events.stop();
        let ingest = self
            .ingest
            .join()
            .unwrap_or(Err(IngestionError::IngestThreadPanicked));
        match (events, ingest) {
            (Ok(()), ingest) => ingest,
            (Err(events), Ok(())) => Err(events.into()),
            (Err(events), Err(ingest)) => Err(IngestionError::EventLoopAndIngest {
                events,
                ingest: Box::new(ingest),
            }),
        }
    }
}

/// Body of the ingest thread. It makes synchronous platform calls, so it
/// keeps its own thread; the body is one async loop on that thread's private
/// runtime.
async fn ingest_events(
    mut events: UnboundedReceiver<Event>,
    mpv: &Handle,
    playback: &CoordinatorHandle,
    mut theme_color: watch::Receiver<Rgb>,
) -> Result<(), IngestionError> {
    theme_color.mark_changed();
    loop {
        let event = tokio::select! {
            Ok(()) = theme_color.changed() => {
                let color = theme_color.borrow_and_update().to_string();
                mpv.set_property_string_async(FIRE_AND_FORGET_REPLY, "background-color", &color)
                    .map_err(IngestionError::BackgroundColor)?;
                continue;
            }
            event = events.recv() => event,
        };
        let Some(event) = event else {
            playback.shutdown().request();
            return Ok(());
        };
        let Some(lease) = playback.platform().lease() else {
            return Ok(());
        };
        if let Event::PropertyChange { id, ref value, .. } = event
            && id == crate::ingest::observe_id::FULLSCREEN
            && let PropertyValue::Flag(fullscreen) = *value
        {
            lease.platform().set_fullscreen(fullscreen)?;
        }
        match playback.ingest_mpv_event(&event, lease.platform()).await {
            Ok(ControlFlow::Continue(()))
            | Err(IngestError::Scale(
                WindowStateError::NoWindow | WindowStateError::WebOffsetUnstated,
            )) => {}
            Ok(ControlFlow::Break(())) => {
                tracing::info!(target: "mpv", "MPV_EVENT_SHUTDOWN received");
                playback.shutdown().request();
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        }
    }
}
