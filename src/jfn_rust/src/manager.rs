//! Headless app control-plane task.

use std::sync::Weak;

use jfn_playback::Shutdown;
use jfn_playback::lifecycle::LifecycleEvent;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LifecycleState {
    Running,
    Hidden,
    Suspended,
}

#[derive(Debug, thiserror::Error)]
pub enum ManagerError {
    #[error(transparent)]
    CloseDelivery(#[from] jfn_cef::CloseDeliveryError),
    #[error("the shutdown manager task panicked")]
    TaskPanicked,
    #[error("web overlay visibility: {0}")]
    Visibility(#[from] jfn_cef::UiTaskRejected),
    #[error("web overlay visibility: {visibility}; {close}")]
    VisibilityAndClose {
        visibility: jfn_cef::UiTaskRejected,
        close: jfn_cef::CloseDeliveryError,
    },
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
    ///
    /// # Errors
    ///
    /// Returns a [`ManagerError`] when the task failed or panicked.
    pub async fn release(mut self) -> Result<(), ManagerError> {
        self.sender.take();
        match self.worker.take() {
            Some(worker) => worker.await.unwrap_or(Err(ManagerError::TaskPanicked)),
            None => Ok(()),
        }
    }
}
/// A manager dropped unactivated drops its sender, which ends the task before
/// it enters the loop; only [`PreparedManager::release`] waits for that end.
#[must_use]
pub fn jfn_manager_prepare(
    rt: &tokio::runtime::Handle,
    platform: jfn_platform_abi::LivePlatform,
    lifecycle: UnboundedReceiver<LifecycleEvent>,
    shutdown: Shutdown,
) -> PreparedManager {
    let (sender, receiver) = oneshot::channel();
    let worker = rt.spawn(async move {
        let Ok(overlay) = receiver.await else {
            return Ok(());
        };
        let managed = shutdown.clone();
        let managing = async move { manage(&overlay, lifecycle, &managed).await };
        let ended = run_and_wake(managing, || {
            if let Some(lease) = platform.lease() {
                lease.platform().wake_main_loop();
            }
        })
        .await;
        if ended.is_err() {
            shutdown.tear_down();
        }
        ended
    });
    PreparedManager {
        sender: Some(sender),
        worker: Some(worker),
    }
}

/// Forwards the shutdown wake into mpv while startup owns event ingestion.
pub struct BootShutdownWake {
    task: JoinHandle<()>,
}
impl BootShutdownWake {
    #[must_use]
    pub fn start(
        rt: &tokio::runtime::Handle,
        mpv: Weak<jfn_mpv::Handle>,
        shutdown: Shutdown,
    ) -> Self {
        let task = rt.spawn(async move {
            shutdown.requested().await;
            if let Some(mpv) = mpv.upgrade() {
                mpv.wakeup();
            }
        });
        Self { task }
    }

    pub async fn stop(mut self) {
        self.task.abort();
        // Resolves once the task has ended, by cancellation here.
        if let Err(ended) = (&mut self.task).await
            && ended.is_panic()
        {
            std::panic::resume_unwind(ended.into_panic());
        }
    }
}
impl Drop for BootShutdownWake {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn manage(
    overlay: &jfn_cef::WebOverlay,
    lifecycle: UnboundedReceiver<LifecycleEvent>,
    shutdown: &Shutdown,
) -> Result<(), ManagerError> {
    let followed = follow_lifecycle(overlay, lifecycle, shutdown).await;
    shutdown.tear_down();
    match (followed, overlay.close().await) {
        (Ok(()), closed) => Ok(closed?),
        (Err(visibility), Ok(())) => Err(visibility.into()),
        (Err(visibility), Err(close)) => {
            Err(ManagerError::VisibilityAndClose { visibility, close })
        }
    }
}

async fn follow_lifecycle(
    overlay: &jfn_cef::WebOverlay,
    mut lifecycle: UnboundedReceiver<LifecycleEvent>,
    shutdown: &Shutdown,
) -> Result<(), jfn_cef::UiTaskRejected> {
    let mut state = LifecycleState::Running;
    loop {
        tokio::select! {
            biased;
            () = shutdown.requested() => return Ok(()),
            Some(event) = lifecycle.recv() => state = transition(overlay, state, event)?,
        }
    }
}

fn transition(
    overlay: &jfn_cef::WebOverlay,
    state: LifecycleState,
    event: LifecycleEvent,
) -> Result<LifecycleState, jfn_cef::UiTaskRejected> {
    use LifecycleState::{Hidden, Running, Suspended};
    match (state, event) {
        (Running, LifecycleEvent::Visible(false)) => {
            overlay.set_hidden(true)?;
            Ok(Hidden)
        }
        (Hidden, LifecycleEvent::Visible(true)) | (Suspended, LifecycleEvent::Resume) => {
            overlay.set_hidden(false)?;
            Ok(Running)
        }
        (Running, LifecycleEvent::Suspend) => {
            overlay.set_hidden(true)?;
            Ok(Suspended)
        }
        (Hidden, LifecycleEvent::Suspend) => Ok(Suspended),
        _ => Ok(state),
    }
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
        let (_lifecycle, events) = tokio::sync::mpsc::unbounded_channel();
        let mut manager = jfn_manager_prepare(
            rt.handle(),
            jfn_platform_abi::LivePlatform::preparing(),
            events,
            Shutdown::default(),
        );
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
