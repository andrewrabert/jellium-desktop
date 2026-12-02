use parking_lot::Mutex;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use crate::{idle_inhibit, mpris};

struct Running {
    mpris: UnboundedSender<mpris::service::Work>,
    inhibit: UnboundedSender<u32>,
    thread: std::thread::JoinHandle<()>,
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);

pub fn start() {
    let mut slot = RUNNING.lock();
    if slot.is_some() {
        tracing::error!("dbus: start while already running");
        return;
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            tracing::error!("dbus: runtime build failed: {e}");
            return;
        }
    };
    let (mpris_tx, mpris_rx) = unbounded_channel();
    let (inhibit_tx, inhibit_rx) = unbounded_channel();
    let spawned = std::thread::Builder::new()
        .name("dbus".to_owned())
        .spawn(move || {
            runtime.block_on(async move {
                tokio::join!(mpris::service::run(mpris_rx), idle_inhibit::run(inhibit_rx));
            });
        });
    match spawned {
        Ok(thread) => {
            *slot = Some(Running {
                mpris: mpris_tx,
                inhibit: inhibit_tx,
                thread,
            });
        }
        Err(e) => tracing::error!("dbus: thread spawn failed: {e}"),
    }
}

pub fn shutdown() {
    let Some(running) = RUNNING.lock().take() else {
        return;
    };
    let Running {
        mpris,
        inhibit,
        thread,
    } = running;
    drop(mpris);
    drop(inhibit);
    if thread.join().is_err() {
        tracing::error!("dbus: thread panicked");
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
