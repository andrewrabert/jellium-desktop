use cef::rc::Rc;
use cef::{ImplTask, Task, WrapTask, wrap_task};
use parking_lot::Mutex;
use std::convert::Infallible;
use std::sync::Arc;
use tokio::sync::{mpsc::UnboundedSender, oneshot};

use super::Inner;
use crate::frame_rate::FrameRate;
use crate::ui_task::{UiTaskRejected, post_ui, post_ui_delayed};
use crate::web_overlay::CloseDeliveryError;

wrap_task! {
    struct ApplyResizeTask {
        inner: Arc<Inner>,
    }
    impl Task {
        fn execute(&self) {
            if let Some(Err(e)) = self.inner.session.dispatch(|| self.inner.apply_pending_resize()) {
                jfn_logging::log(
                    jfn_logging::Category::Cef,
                    jfn_logging::Level::Error,
                    &format!("pending resize: {e}"),
                );
            }
        }
    }
}

pub(super) fn post_apply_resize(inner: Arc<Inner>, delay_ms: i64) -> Result<(), UiTaskRejected> {
    let session = Arc::clone(&inner.session);
    session
        .dispatch(|| post_ui_delayed(&mut ApplyResizeTask::new(inner), delay_ms))
        .unwrap_or(Ok(()))
}

wrap_task! {
    struct SetRefreshTask {
        inner: Arc<Inner>,
        target: FrameRate,
    }
    impl Task {
        fn execute(&self) {
            self.inner.session.dispatch(|| self.inner.apply_set_refresh(self.target));
        }
    }
}

pub(super) fn post_set_refresh(inner: Arc<Inner>, target: FrameRate) -> Result<(), UiTaskRejected> {
    let session = Arc::clone(&inner.session);
    session
        .dispatch(|| post_ui(&mut SetRefreshTask::new(inner, target)))
        .unwrap_or(Ok(()))
}

wrap_task! {
    struct PasteJsTask {
        inner: Arc<Inner>,
        text: String,
    }
    impl Task {
        fn execute(&self) {
            let text = jfn_js_json::to_js_json(&self.text).unwrap_or_else(|| "\"\"".to_string());
            let js = format!("document.execCommand('insertText',false,{text});");
            self.inner.session.dispatch(|| self.inner.exec_js_focused(&js));
        }
    }
}

pub(super) fn post_paste_js(inner: Arc<Inner>, text: String) -> Result<(), UiTaskRejected> {
    let session = Arc::clone(&inner.session);
    session
        .dispatch(|| post_ui(&mut PasteJsTask::new(inner, text)))
        .unwrap_or(Ok(()))
}

/// The reply slot of the one close task: sent from `TID_UI`, never blocking.
type CloseDelivered = Arc<Mutex<Option<oneshot::Sender<()>>>>;

wrap_task! {
    struct CloseTask {
        inner: Arc<Inner>,
        delivered: CloseDelivered,
    }
    impl Task {
        fn execute(&self) {
            // One step on TID_UI: hide, wait for the Hidden commit to land,
            // close. No other UI-thread work runs in between.
            let _ = self
                .inner
                .surface()
                .set_visibility(&self.inner.session, jfn_platform_abi::Visibility::Hidden);
            self.inner.menu_reset();
            self.inner.close_browser_force();
            if let Some(delivered) = self.delivered.lock().take() {
                let _ = delivered.send(());
            }
        }
    }
}

/// Posts the one browser-close task onto `TID_UI` and waits for its outcome. If
/// the post is rejected, this returns before ownership transfers. If CEF
/// accepts the task and then cancels it, the dropped reply sender reports that.
/// If the task is delivered, this waits for the client's owner channel to
/// close, which happens after `OnBeforeClose`.
pub(crate) async fn post_close_and_wait(
    inner: Arc<Inner>,
    deadline: std::time::Instant,
) -> Result<(), CloseDeliveryError> {
    let owner_disconnected = inner.owner_disconnection();
    let session = Arc::clone(&inner.session);
    let (delivered, delivery) = oneshot::channel();
    let accepted = {
        let mut task = CloseTask::new(inner, Arc::new(Mutex::new(Some(delivered))));
        post_ui(&mut task).is_ok()
    };
    if !accepted {
        return Err(CloseDeliveryError::PostRejected);
    }
    wait_for_close(&session, delivery, owner_disconnected, deadline).await
}

async fn wait_for_close(
    session: &crate::runtime::Session,
    delivery: oneshot::Receiver<()>,
    owner_disconnected: UnboundedSender<Infallible>,
    deadline: std::time::Instant,
) -> Result<(), CloseDeliveryError> {
    match session.wait_until(deadline, delivery).await {
        None => return Err(CloseDeliveryError::Timeout("close delivery")),
        Some(Err(_)) => return Err(CloseDeliveryError::TaskCanceled),
        Some(Ok(())) => {}
    }
    session
        .wait_until(deadline, owner_disconnected.closed())
        .await
        .ok_or(CloseDeliveryError::Timeout("browser owner release"))
}

wrap_task! {
    struct SetHiddenTask {
        inner: Arc<Inner>,
        hidden: bool,
    }
    impl Task {
        fn execute(&self) {
            self.inner.session.dispatch(|| self.inner.cef_was_hidden(self.hidden));
        }
    }
}

pub(crate) fn post_set_hidden(inner: Arc<Inner>, hidden: bool) -> Result<(), UiTaskRejected> {
    let session = Arc::clone(&inner.session);
    session
        .dispatch(|| post_ui(&mut SetHiddenTask::new(inner, hidden)))
        .unwrap_or(Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Multi-thread, as the process's shared runtime is.
    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    fn session(rt: &tokio::runtime::Runtime) -> crate::runtime::Session {
        crate::runtime::Session::new(rt.handle())
    }

    fn owner() -> (
        UnboundedSender<Infallible>,
        tokio::sync::mpsc::UnboundedReceiver<Infallible>,
    ) {
        tokio::sync::mpsc::unbounded_channel()
    }

    #[test]
    fn accepted_close_reports_delivery_timeout() {
        let (_sender, delivery) = oneshot::channel();
        let (disconnected, _owner) = owner();
        let rt = runtime();
        assert_eq!(
            rt.block_on(wait_for_close(
                &session(&rt),
                delivery,
                disconnected,
                Instant::now()
            )),
            Err(CloseDeliveryError::Timeout("close delivery"))
        );
    }

    #[test]
    fn canceled_close_does_not_confirm_drain() {
        let (sender, delivery) = oneshot::channel();
        drop(sender);
        let (disconnected, _owner) = owner();
        let rt = runtime();
        assert_eq!(
            rt.block_on(wait_for_close(
                &session(&rt),
                delivery,
                disconnected,
                Instant::now()
            )),
            Err(CloseDeliveryError::TaskCanceled)
        );
    }

    #[test]
    fn delivered_close_reports_owner_timeout() {
        let (sender, delivery) = oneshot::channel();
        assert!(sender.send(()).is_ok());
        let (disconnected, _owner) = owner();
        let rt = runtime();
        assert_eq!(
            rt.block_on(wait_for_close(
                &session(&rt),
                delivery,
                disconnected,
                Instant::now()
            )),
            Err(CloseDeliveryError::Timeout("browser owner release"))
        );
    }

    #[test]
    fn delivered_close_requires_owner_release() {
        let (sender, delivery) = oneshot::channel();
        assert!(sender.send(()).is_ok());
        let (disconnected, owner) = owner();
        drop(owner);
        let rt = runtime();
        assert_eq!(
            rt.block_on(wait_for_close(
                &session(&rt),
                delivery,
                disconnected,
                Instant::now() + Duration::from_secs(1)
            )),
            Ok(())
        );
    }
}
