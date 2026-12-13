//! Headless app control-plane task.

use std::sync::OnceLock;

use jfn_playback::shutdown::jfn_shutting_down;
use tokio::sync::{Mutex, Notify, mpsc, oneshot};
use tokio::task::JoinHandle;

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
    /// Held by the manager task for as long as its loop runs.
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
    #[error("the shutdown manager task panicked")]
    TaskPanicked,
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

/// Starts the task before any browser exists; it waits for the overlay
/// before entering application code.
pub struct PreparedManager {
    sender: Option<oneshot::Sender<jfn_cef::WebOverlay>>,
    worker: Option<JoinHandle<Result<(), ManagerError>>>,
}
impl PreparedManager {
    /// # Panics
    ///
    /// Panics if the manager's sender was already taken; `activate` consumes
    /// the manager, so this does not happen.
    #[allow(clippy::expect_used)] // Each field is consumed exactly once here or in Drop.
    #[must_use]
    pub fn activate(
        mut self,
        overlay: jfn_cef::WebOverlay,
    ) -> JoinHandle<Result<(), ManagerError>> {
        // The task only waits for this value before entering application code.
        self.sender
            .take()
            .expect("unactivated manager")
            .send(overlay)
            .unwrap_or_else(|_| {
                unreachable!("prepared manager receiver cannot exit before activation")
            });
        self.worker.take().expect("unactivated manager")
    }

    /// Ends a manager that will not be activated: the task has ended once this
    /// returns. The caller awaits it on every path that does not activate.
    pub async fn release(mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            match worker.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::error!(target: "Main", "unactivated manager: {e}"),
                Err(e) => tracing::error!(target: "Main", "unactivated manager: {e}"),
            }
        }
    }
}
/// A manager dropped unactivated drops its sender, which ends the task before
/// it enters the loop; only [`PreparedManager::release`] waits for that end.
#[must_use]
pub fn jfn_manager_prepare(rt: &tokio::runtime::Handle) -> PreparedManager {
    let _ = manager();
    let (sender, receiver) = oneshot::channel();
    let worker = rt.spawn(async move {
        let Ok(overlay) = receiver.await else {
            return Ok(());
        };
        run_and_wake(async move { manager_loop(&overlay).await }, || {
            if let Some(lease) = jfn_platform_abi::try_lease() {
                lease.platform().wake_main_loop();
            }
        })
        .await
    });
    PreparedManager {
        sender: Some(sender),
        worker: Some(worker),
    }
}

/// Only signals: wakes the manager loop and the startup wake task.
pub fn jfn_manager_notify_shutdown() {
    let manager = manager();
    manager.boot_wake.notify_one();
    // The receiver lives in the same process-lifetime slot as this sender.
    let _ = manager.tx.send(None);
}

/// Forwards the shutdown wake into mpv while startup owns event ingestion.
pub struct BootShutdownWake {
    task: JoinHandle<()>,
}
impl BootShutdownWake {
    #[must_use]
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
        Self { task }
    }

    pub async fn stop(mut self) {
        self.task.abort();
        // Resolves once the task has ended, by cancellation here.
        let _ = (&mut self.task).await;
    }
}
impl Drop for BootShutdownWake {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub fn jfn_manager_send(msg: ManagerMsg) {
    // The receiver lives in the same process-lifetime slot as this sender.
    let _ = manager().tx.send(Some(msg));
}

async fn manager_loop(overlay: &jfn_cef::WebOverlay) -> Result<(), ManagerError> {
    let mut state = LifecycleState::Running;
    // What ended the previous wait; it leads the next batch.
    let mut woke: Option<ManagerMsg> = None;
    loop {
        let mut work: Vec<ManagerMsg> = woke.take().into_iter().collect();
        let mut rx = manager().rx.lock().await;
        while let Ok(queued) = rx.try_recv() {
            work.extend(queued);
        }
        drop(rx);
        if jfn_shutting_down() && state != LifecycleState::ShuttingDown {
            work.push(ManagerMsg::Shutdown);
        }
        for message in work {
            state = transition(overlay, state, message).await?;
            if state == LifecycleState::ShuttingDown {
                return Ok(());
            }
        }
        // The sender shares this receiver's slot, so the queue never closes.
        let Some(next) = manager().rx.lock().await.recv().await else {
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

async fn transition(
    overlay: &jfn_cef::WebOverlay,
    state: LifecycleState,
    message: ManagerMsg,
) -> Result<LifecycleState, ManagerError> {
    use LifecycleState::{Hidden, Running, ShuttingDown, Suspended};
    match (state, message) {
        (ShuttingDown, _) => Ok(ShuttingDown),
        (_, ManagerMsg::Shutdown) => {
            run_shutdown(overlay).await?;
            Ok(ShuttingDown)
        }
        (Running, ManagerMsg::SetVisible(false)) => Ok(hide(overlay, true, state, Hidden)),
        (Hidden, ManagerMsg::SetVisible(true)) | (Suspended, ManagerMsg::Resume) => {
            Ok(hide(overlay, false, state, Running))
        }
        (Running, ManagerMsg::Suspend) => Ok(hide(overlay, true, state, Suspended)),
        (Hidden, ManagerMsg::Suspend) => Ok(Suspended),
        _ => Ok(state),
    }
}

async fn run_shutdown(overlay: &jfn_cef::WebOverlay) -> Result<(), ManagerError> {
    jfn_playback::shutdown::jfn_shutdown_fanout();
    overlay.close().await?;
    Ok(())
}

/// `run` is a task of its own, so its panic is reported here and the wake
/// still happens.
async fn run_and_wake<R, W>(run: R, wake: W) -> Result<(), ManagerError>
where
    R: Future<Output = Result<(), ManagerError>> + Send + 'static,
    W: FnOnce(),
{
    let result = tokio::spawn(run)
        .await
        .unwrap_or(Err(ManagerError::TaskPanicked));
    wake();
    result
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
        tokio::runtime::Builder::new_current_thread().build()
    }

    #[test]
    fn dropping_unactivated_manager_ends_its_task_before_the_loop() -> std::io::Result<()> {
        let rt = runtime()?;
        let mut manager = jfn_manager_prepare(rt.handle());
        let worker = manager.worker.take();
        // There is no installed platform or CEF session in this unit test.
        // Entering manager_loop or its wake callback would violate that setup.
        drop(manager);
        let ended = worker.map(|worker| rt.block_on(worker));
        assert!(matches!(ended, Some(Ok(Ok(())))));
        Ok(())
    }

    #[test]
    fn confirmed_close_wakes_main_and_returns_success() -> std::io::Result<()> {
        let woken = AtomicBool::new(false);
        let result = runtime()?.block_on(run_and_wake(async { Ok(()) }, || {
            woken.store(true, Ordering::Release);
        }));
        assert!(woken.load(Ordering::Acquire));
        assert!(result.is_ok());
        Ok(())
    }

    #[test]
    fn post_rejection_wakes_main_and_returns_its_diagnostic() -> std::io::Result<()> {
        let woken = AtomicBool::new(false);
        let result = runtime()?.block_on(run_and_wake(
            async { Err(jfn_cef::CloseDeliveryError::PostRejected.into()) },
            || woken.store(true, Ordering::Release),
        ));
        assert!(woken.load(Ordering::Acquire));
        assert!(matches!(
            result,
            Err(ManagerError::CloseDelivery(
                jfn_cef::CloseDeliveryError::PostRejected
            ))
        ));
        Ok(())
    }

    #[test]
    fn task_cancellation_wakes_main_and_returns_its_diagnostic() -> std::io::Result<()> {
        let woken = AtomicBool::new(false);
        let result = runtime()?.block_on(run_and_wake(
            async { Err(jfn_cef::CloseDeliveryError::TaskCanceled.into()) },
            || woken.store(true, Ordering::Release),
        ));
        assert!(woken.load(Ordering::Acquire));
        assert!(matches!(
            result,
            Err(ManagerError::CloseDelivery(
                jfn_cef::CloseDeliveryError::TaskCanceled
            ))
        ));
        Ok(())
    }

    #[test]
    fn manager_unwind_wakes_main_and_returns_task_panicked() -> std::io::Result<()> {
        let woken = AtomicBool::new(false);
        let result = runtime()?.block_on(run_and_wake(
            async { std::panic::resume_unwind(Box::new("manager unwind")) },
            || woken.store(true, Ordering::Release),
        ));
        assert!(woken.load(Ordering::Acquire));
        assert!(matches!(result, Err(ManagerError::TaskPanicked)));
        Ok(())
    }
}
