//! Headless app control-plane thread.

use parking_lot::Mutex;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::OnceLock;
use std::thread::{self, JoinHandle};

use jfn_playback::shutdown::jfn_shutting_down;
use tokio::sync::{Notify, mpsc, oneshot};

pub enum ManagerMsg {
    SetVisible(bool),
    Suspend,
    Resume,
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LifecycleState {
    Running,
    Hidden,
    Suspended,
    ShuttingDown,
}

/// The manager's one queue. `Some` carries a message; `None` is a bare wake
/// that makes the loop re-read `jfn_shutting_down()`.
struct Manager {
    tx: mpsc::UnboundedSender<Option<ManagerMsg>>,
    /// Held by the manager worker for as long as its loop runs.
    rx: Mutex<mpsc::UnboundedReceiver<Option<ManagerMsg>>>,
    boot_wake: Notify,
}

fn manager() -> &'static Manager {
    static MANAGER: OnceLock<&'static Manager> = OnceLock::new();
    MANAGER.get_or_init(|| {
        let (tx, rx) = mpsc::unbounded_channel();
        Box::leak(Box::new(Manager {
            tx,
            rx: Mutex::new(rx),
            boot_wake: Notify::new(),
        }))
    })
}

#[derive(Debug, thiserror::Error)]
pub enum ManagerError {
    #[error(transparent)]
    CloseDelivery(#[from] jfn_cef::CloseDeliveryError),
    #[error("the shutdown manager thread panicked")]
    ThreadPanicked,
}

/// Prepare before producers or OS shutdown hooks exist.
pub fn prepare_shutdown() {
    let _ = manager();
    jfn_playback::jfn_shutdown_set_handler(Some(jfn_manager_notify_shutdown));
    jfn_playback::lifecycle::jfn_lifecycle_set_handlers(
        |visible| jfn_manager_send(ManagerMsg::SetVisible(visible)),
        || jfn_manager_send(ManagerMsg::Suspend),
        || jfn_manager_send(ManagerMsg::Resume),
    );
}

/// Acquires the worker before any browser exists. A failed thread spawn cannot
/// leave an overlay needing the main loop to drain.
pub struct PreparedManager {
    sender: Option<oneshot::Sender<jfn_cef::WebOverlay>>,
    worker: Option<JoinHandle<Result<(), ManagerError>>>,
}
impl PreparedManager {
    #[allow(clippy::expect_used)] // Each field is consumed exactly once here or in Drop.
    pub fn activate(
        mut self,
        overlay: jfn_cef::WebOverlay,
    ) -> JoinHandle<Result<(), ManagerError>> {
        // The worker only waits for this value before entering application code.
        self.sender
            .take()
            .expect("unactivated manager")
            .send(overlay)
            .unwrap_or_else(|_| {
                unreachable!("prepared manager receiver cannot exit before activation")
            });
        self.worker.take().expect("unactivated manager")
    }
}
impl Drop for PreparedManager {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
pub fn jfn_manager_prepare() -> std::io::Result<PreparedManager> {
    let _ = manager();
    let (sender, receiver) = oneshot::channel();
    // Own thread: the loop blocks in the overlay's CEF round trips.
    let worker = thread::Builder::new()
        .name("jfn-manager".into())
        .spawn(move || {
            let Ok(overlay) = receiver.blocking_recv() else {
                return Ok(());
            };
            run_and_wake(
                || manager_loop(&overlay),
                || {
                    if let Some(lease) = jfn_platform_abi::try_lease() {
                        lease.platform().wake_main_loop();
                    }
                },
            )
        })?;
    Ok(PreparedManager {
        sender: Some(sender),
        worker: Some(worker),
    })
}

/// Only signals: wakes the manager loop and the startup wake task.
pub fn jfn_manager_notify_shutdown() {
    let manager = manager();
    manager.boot_wake.notify_one();
    // The receiver lives in the same process-lifetime slot as this sender.
    let _ = manager.tx.send(None);
}

/// Forwards the shutdown wake into mpv while startup owns event ingestion.
/// The task has ended before drop returns, so before playback ingestion or
/// native teardown can start. Dropped on the main thread, never on a runtime
/// worker.
pub struct BootShutdownWake {
    rt: tokio::runtime::Handle,
    task: tokio::task::JoinHandle<()>,
}
impl BootShutdownWake {
    pub fn start(rt: &tokio::runtime::Handle) -> Self {
        let manager = manager();
        let task = rt.spawn(async move {
            loop {
                manager.boot_wake.notified().await;
                if jfn_shutting_down() {
                    jfn_mpv::api::jfn_mpv_wakeup();
                }
            }
        });
        Self {
            rt: rt.clone(),
            task,
        }
    }
}
impl Drop for BootShutdownWake {
    fn drop(&mut self) {
        self.task.abort();
        // Resolves once the task has ended, by cancellation here.
        let _ = self.rt.block_on(&mut self.task);
    }
}

pub fn jfn_manager_send(msg: ManagerMsg) {
    // The receiver lives in the same process-lifetime slot as this sender.
    let _ = manager().tx.send(Some(msg));
}

fn manager_loop(overlay: &jfn_cef::WebOverlay) -> Result<(), ManagerError> {
    let mut rx = manager().rx.lock();
    let mut state = LifecycleState::Running;
    // What ended the previous wait; it leads the next batch.
    let mut woke: Option<ManagerMsg> = None;
    loop {
        let mut work: Vec<ManagerMsg> = woke.take().into_iter().collect();
        while let Ok(queued) = rx.try_recv() {
            work.extend(queued);
        }
        if jfn_shutting_down() && state != LifecycleState::ShuttingDown {
            work.push(ManagerMsg::Shutdown);
        }
        for message in work {
            state = transition(overlay, state, message)?;
            if state == LifecycleState::ShuttingDown {
                return Ok(());
            }
        }
        // The sender shares this receiver's slot, so the queue never closes.
        let Some(next) = rx.blocking_recv() else {
            return Ok(());
        };
        woke = next;
    }
}

fn hide(
    overlay: &jfn_cef::WebOverlay,
    hidden: bool,
    from: LifecycleState,
    to: LifecycleState,
) -> LifecycleState {
    match overlay.set_hidden(hidden) {
        Ok(()) => to,
        Err(e) => {
            tracing::error!(target: "Main", "web overlay hidden={hidden}: {e}; staying {from:?}");
            from
        }
    }
}

fn transition(
    overlay: &jfn_cef::WebOverlay,
    state: LifecycleState,
    message: ManagerMsg,
) -> Result<LifecycleState, ManagerError> {
    use LifecycleState::{Hidden, Running, ShuttingDown, Suspended};
    match (state, message) {
        (ShuttingDown, _) => Ok(ShuttingDown),
        (_, ManagerMsg::Shutdown) => {
            run_shutdown(overlay)?;
            Ok(ShuttingDown)
        }
        (Running, ManagerMsg::SetVisible(false)) => Ok(hide(overlay, true, state, Hidden)),
        (Hidden, ManagerMsg::SetVisible(true)) => Ok(hide(overlay, false, state, Running)),
        (Running, ManagerMsg::Suspend) => Ok(hide(overlay, true, state, Suspended)),
        (Hidden, ManagerMsg::Suspend) => Ok(Suspended),
        (Suspended, ManagerMsg::Resume) => Ok(hide(overlay, false, state, Running)),
        _ => Ok(state),
    }
}

fn run_shutdown(overlay: &jfn_cef::WebOverlay) -> Result<(), ManagerError> {
    jfn_playback::shutdown::jfn_shutdown_fanout();
    overlay.close_blocking()?;
    Ok(())
}

fn run_and_wake<R, W>(run: R, wake: W) -> Result<(), ManagerError>
where
    R: FnOnce() -> Result<(), ManagerError>,
    W: FnOnce(),
{
    let result = catch_unwind(AssertUnwindSafe(run)).unwrap_or(Err(ManagerError::ThreadPanicked));
    wake();
    result
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    #[test]
    fn dropping_unactivated_manager_joins_without_entering_runtime() -> std::io::Result<()> {
        let manager = jfn_manager_prepare()?;
        // There is no installed platform or CEF session in this unit test.
        // Entering manager_loop or its wake callback would violate that setup.
        drop(manager);
        Ok(())
    }

    #[test]
    fn confirmed_close_wakes_main_and_returns_success() {
        let woken = AtomicBool::new(false);
        let result = run_and_wake(|| Ok(()), || woken.store(true, Ordering::Release));
        assert!(woken.load(Ordering::Acquire));
        assert!(result.is_ok());
    }

    #[test]
    fn post_rejection_wakes_main_and_returns_its_diagnostic() {
        let woken = AtomicBool::new(false);
        let result = run_and_wake(
            || Err(jfn_cef::CloseDeliveryError::PostRejected.into()),
            || woken.store(true, Ordering::Release),
        );
        assert!(woken.load(Ordering::Acquire));
        assert!(matches!(
            result,
            Err(ManagerError::CloseDelivery(
                jfn_cef::CloseDeliveryError::PostRejected
            ))
        ));
    }

    #[test]
    fn task_cancellation_wakes_main_and_returns_its_diagnostic() {
        let woken = AtomicBool::new(false);
        let result = run_and_wake(
            || Err(jfn_cef::CloseDeliveryError::TaskCanceled.into()),
            || woken.store(true, Ordering::Release),
        );
        assert!(woken.load(Ordering::Acquire));
        assert!(matches!(
            result,
            Err(ManagerError::CloseDelivery(
                jfn_cef::CloseDeliveryError::TaskCanceled
            ))
        ));
    }

    #[test]
    fn manager_unwind_wakes_main_and_returns_thread_panicked() {
        let woken = AtomicBool::new(false);
        let result = run_and_wake(
            || std::panic::resume_unwind(Box::new("manager unwind")),
            || woken.store(true, Ordering::Release),
        );
        assert!(woken.load(Ordering::Acquire));
        assert!(matches!(result, Err(ManagerError::ThreadPanicked)));
    }
}
