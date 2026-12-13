//! Process-wide shutdown signal.
//!
//! A single atomic flag (`SIGNAL.requested`) gates teardown across the whole
//! process. Shared between SIGINT/SIGTERM, UI close, hotkeys, and CEF
//! window-close paths. `jfn_shutdown_initiate` is idempotent: the call just
//! CAS's the flag and runs the registered handler. Signals arrive as tokio
//! signal streams on the shared runtime, so no caller is in signal context.
//!
//! A handler registered via `jfn_shutdown_set_handler` runs on the first
//! call — it runs *inline on the calling thread*, so it MUST only signal or
//! wake (e.g. signal the shutdown manager); it must never block, close a
//! browser, or reenter CEF. The actual teardown is orchestrated off-thread by
//! the manager, which then calls `jfn_shutdown_fanout` to flip the watch
//! every subsystem obtained from `jfn_shutdown_subscribe`.

use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

use tokio::sync::watch;

struct ShutdownSignal {
    requested: AtomicBool,
    handler: AtomicPtr<()>,
}
impl ShutdownSignal {
    const fn new() -> Self {
        Self {
            requested: AtomicBool::new(false),
            handler: AtomicPtr::new(std::ptr::null_mut()),
        }
    }
    fn install(&self, handler: Option<fn()>) {
        self.handler.store(
            handler.map_or(std::ptr::null_mut(), |f| f as *mut ()),
            Ordering::SeqCst,
        );
        // The store/load pairs participate in one total order, so registration
        // and initiation cannot both miss the other. Duplicate wakes are fine.
        if self.requested.load(Ordering::SeqCst)
            && let Some(handler) = handler
        {
            handler();
        }
    }
    fn initiate(&self) {
        if self.requested.swap(true, Ordering::SeqCst) {
            return;
        }
        let handler = self.handler.load(Ordering::SeqCst);
        if !handler.is_null() {
            // SAFETY: install only stores fn() pointers, which remain valid
            // throughout the process.
            let callback: fn() = unsafe { std::mem::transmute(handler) };
            callback();
        }
    }
}
static SIGNAL: ShutdownSignal = ShutdownSignal::new();
/// `false` until the manager fans out, `true` from then on.
static FANOUT: LazyLock<watch::Sender<bool>> = LazyLock::new(|| watch::Sender::new(false));

/// Returns true if [`jfn_shutdown_initiate`] has been called at least once.
pub fn jfn_shutting_down() -> bool {
    SIGNAL.requested.load(Ordering::Acquire)
}

/// Install (or clear, with `None`) the idempotent wake callback invoked on the
/// first [`jfn_shutdown_initiate`] call.
///
/// The callback runs inline on the
/// calling thread (possibly a runtime worker or a CEF dispatch), so it MUST
/// only signal/wake — never block, close a browser, or reenter CEF.
/// Registration replays an existing request; a race can deliver duplicate wakes.
pub fn jfn_shutdown_set_handler(handler: Option<fn()>) {
    SIGNAL.install(handler);
}

/// A watch that becomes `true` when the shutdown manager fans out
/// (`jfn_shutdown_fanout`).
///
/// One uniform observation pattern across
/// long-lived loops — each subsystem awaits its receiver alongside its own
/// event source and exits once the value is `true`. A receiver obtained after
/// the fanout already reads `true`.
pub fn jfn_shutdown_subscribe() -> watch::Receiver<bool> {
    FANOUT.subscribe()
}

/// Tell every subscriber to shut down. Called from the manager once it
/// observes shutdown.
pub fn jfn_shutdown_fanout() {
    FANOUT.send_replace(true);
}

/// Idempotent. First call: sets the flag and runs the registered handler.
/// Subsequent calls are no-ops.
pub fn jfn_shutdown_initiate() {
    SIGNAL.initiate();
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::{Arc, atomic::AtomicUsize};
    use tokio::sync::Barrier;

    #[test]
    fn fanout_reaches_earlier_and_later_subscribers() {
        let mut early = jfn_shutdown_subscribe();
        assert!(!*early.borrow_and_update());
        jfn_shutdown_fanout();
        assert!(early.has_changed().unwrap());
        assert!(*early.borrow_and_update());
        assert!(*jfn_shutdown_subscribe().borrow());
    }

    #[test]
    fn registration_replays_shutdown_and_racing_registration_never_loses_it() {
        static WAKES: AtomicUsize = AtomicUsize::new(0);
        fn wake() {
            WAKES.fetch_add(1, Ordering::SeqCst);
        }
        let signal = ShutdownSignal::new();
        signal.initiate();
        signal.install(Some(wake));
        assert_eq!(WAKES.load(Ordering::SeqCst), 1);
        signal.initiate();
        assert_eq!(WAKES.load(Ordering::SeqCst), 1);
        let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        for _ in 0..64 {
            WAKES.store(0, Ordering::SeqCst);
            let signal = Arc::new(ShutdownSignal::new());
            let barrier = Arc::new(Barrier::new(2));
            // Two runtime workers race the registration against the request.
            let other = Arc::clone(&signal);
            let installer_barrier = Arc::clone(&barrier);
            let installer = rt.spawn(async move {
                installer_barrier.wait().await;
                other.install(Some(wake));
            });
            let initiator = rt.spawn(async move {
                barrier.wait().await;
                signal.initiate();
            });
            rt.block_on(async {
                installer.await.unwrap();
                initiator.await.unwrap();
            });
            assert!(WAKES.load(Ordering::SeqCst) >= 1);
        }
    }
}
