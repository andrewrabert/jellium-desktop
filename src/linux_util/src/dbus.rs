use jfn_playback::PlaybackEvent;
use parking_lot::Mutex;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::{JoinError, JoinHandle};

use crate::{idle_inhibit, mpris};

struct Running {
    mpris: UnboundedSender<mpris::service::Work>,
    inhibit: UnboundedSender<u32>,
    /// The playback-event subscription is handed to the MPRIS task at most
    /// once, however many times the media sink starts and stops.
    mpris_subscribed: bool,
    rt: Handle,
    mpris_task: JoinHandle<()>,
    inhibit_task: JoinHandle<()>,
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);

/// Runs the MPRIS service and the idle inhibitor as tasks on `rt`.
pub fn start(rt: &Handle) {
    let mut slot = RUNNING.lock();
    if slot.is_some() {
        tracing::error!("dbus: start while already running");
        return;
    }
    let (mpris_tx, mpris_rx) = unbounded_channel();
    let (inhibit_tx, inhibit_rx) = unbounded_channel();
    *slot = Some(Running {
        mpris: mpris_tx,
        inhibit: inhibit_tx,
        mpris_subscribed: false,
        rt: rt.clone(),
        mpris_task: rt.spawn(mpris::service::run(mpris_rx)),
        inhibit_task: rt.spawn(idle_inhibit::run(inhibit_rx)),
    });
}

/// Returns once both tasks have ended. Called from a thread that is not a
/// runtime worker.
pub fn shutdown() {
    let Some(running) = RUNNING.lock().take() else {
        return;
    };
    let Running {
        mpris,
        inhibit,
        mpris_subscribed: _,
        rt,
        mpris_task,
        inhibit_task,
    } = running;
    drop(mpris);
    drop(inhibit);
    let (mpris_end, inhibit_end) = rt.block_on(async { (mpris_task.await, inhibit_task.await) });
    log_task_end("mpris", mpris_end);
    log_task_end("idle-inhibit", inhibit_end);
}

fn log_task_end(task: &str, end: Result<(), JoinError>) {
    match end {
        Ok(()) => {}
        Err(e) if e.is_panic() => tracing::error!("dbus: {task} task panicked"),
        Err(e) => tracing::error!("dbus: {task} task did not finish: {e}"),
    }
}

pub(crate) fn mpris(work: mpris::service::Work) {
    match RUNNING.lock().as_ref() {
        Some(running) => {
            if running.mpris.send(work).is_err() {
                tracing::error!("dbus: MPRIS consumer gone; work dropped");
            }
        }
        None => tracing::error!("dbus: not running; MPRIS work dropped"),
    }
}

/// Hands the MPRIS task its playback-event subscription the first time it is
/// called while running; later calls do nothing. `subscribe` runs with no lock
/// held, and a `None` from it leaves the task without events.
pub(crate) fn mpris_subscribe_once(
    subscribe: impl FnOnce() -> Option<UnboundedReceiver<PlaybackEvent>>,
) {
    let first = RUNNING
        .lock()
        .as_mut()
        .is_some_and(|running| !std::mem::replace(&mut running.mpris_subscribed, true));
    if !first {
        return;
    }
    if let Some(events) = subscribe() {
        mpris(mpris::service::Work::Events(events));
    }
}

pub(crate) fn inhibit(level: u32) {
    match RUNNING.lock().as_ref() {
        Some(running) => {
            if running.inhibit.send(level).is_err() {
                tracing::error!("dbus: idle-inhibit consumer gone; level {level} dropped");
            }
        }
        None => tracing::error!("dbus: not running; idle-inhibit level {level} dropped"),
    }
}
