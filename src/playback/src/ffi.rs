//! Public Rust API for the playback module.
//!
//! Consumers subscribe: each gets its own unbounded queue of
//! [`PlaybackEvent`]s or [`PlaybackAction`]s, filled by the coordinator.
//! Producers call [`post`] with a typed [`Input`].

use parking_lot::Mutex;
use std::sync::OnceLock;
use tokio::sync::mpsc::UnboundedReceiver;

pub use crate::coordinator::Input;
use crate::coordinator::{CoordinatorHandle, PlaybackCoordinator};
use crate::types::{PlaybackAction, PlaybackActionKind, PlaybackEvent, PlaybackSnapshot};

// =====================================================================
// Singleton coordinator
// =====================================================================

static COORD: OnceLock<Mutex<Option<PlaybackCoordinator>>> = OnceLock::new();

pub(crate) fn coord_slot() -> &'static Mutex<Option<PlaybackCoordinator>> {
    COORD.get_or_init(|| Mutex::new(None))
}

fn coord_handle() -> Option<CoordinatorHandle> {
    coord_slot()
        .lock()
        .as_ref()
        .map(PlaybackCoordinator::handle)
}

/// Create the coordinator and spawn its worker as a task on `rt`, the shared
/// runtime. No-op if it already exists.
pub fn jfn_playback_init(rt: &tokio::runtime::Handle) {
    let mut guard = coord_slot().lock();
    if guard.is_some() {
        return;
    }
    let mut c = PlaybackCoordinator::new();
    register_builtin_sinks(&c);
    c.start(rt);
    c.window_subscription = Some(jfn_platform_abi::subscribe_window_changed(
        reconcile_window_mode,
    ));
    *guard = Some(c);
}

fn reconcile_window_mode() {
    if let Err(e) = crate::ingest_driver::jfn_playback_reconcile_window_mode() {
        tracing::error!(target: "mpv", "window mode reconcile: {e}");
    }
}

fn register_builtin_sinks(c: &PlaybackCoordinator) {
    c.add_builtin_action_sink(|a: &PlaybackAction| match a.kind {
        PlaybackActionKind::ApplyPendingTrackSelectionAndPlay => {
            jfn_mpv::api::jfn_mpv_apply_pending_track_selection_and_play();
        }
    });

    c.add_builtin_event_sink(crate::idle_inhibit_sink::deliver);
    c.add_builtin_event_sink(crate::browser_sink::deliver);
    c.add_builtin_event_sink(crate::theme_color_sink::deliver);
}

/// Waits for the worker task and the delivery thread to finish.
///
/// # Errors
/// Fails with the panic of the worker task or the delivery thread.
pub async fn jfn_playback_shutdown() -> std::thread::Result<()> {
    // Take the coordinator out and release the guard before stop(). stop()
    // waits for the delivery thread, and that thread's built-in deliveries call
    // post(), which locks coord_slot.
    let coord = coord_slot().lock().take();
    match coord {
        Some(mut c) => c.stop().await,
        None => Ok(()),
    }
}

/// A queue of every event the coordinator dispatches from now on. `None`
/// when no coordinator exists.
pub fn subscribe_events() -> Option<UnboundedReceiver<PlaybackEvent>> {
    coord_slot()
        .lock()
        .as_ref()
        .map(PlaybackCoordinator::subscribe_events)
}

/// A queue of every action the coordinator dispatches from now on. `None`
/// when no coordinator exists.
pub fn subscribe_actions() -> Option<UnboundedReceiver<PlaybackAction>> {
    coord_slot()
        .lock()
        .as_ref()
        .map(PlaybackCoordinator::subscribe_actions)
}

pub fn jfn_playback_snapshot() -> PlaybackSnapshot {
    coord_handle().map_or_else(PlaybackSnapshot::fresh, |h| h.snapshot())
}

// =====================================================================
// Producer entry point
// =====================================================================

pub fn post(input: Input) {
    if let Some(h) = coord_handle() {
        h.enqueue(input);
    }
}
