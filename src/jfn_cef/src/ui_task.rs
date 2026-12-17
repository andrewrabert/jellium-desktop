use cef::{Task, ThreadId, post_delayed_task, post_task};

use crate::cef_bool::{CefBool, Refused};

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("CEF's UI thread rejected the task")]
pub struct UiTaskRejected;

pub fn post_ui(task: &mut Task) -> Result<(), UiTaskRejected> {
    CefBool::from(post_task(ThreadId::UI, Some(task)))
        .accepted()
        .map_err(|Refused| UiTaskRejected)
}

pub fn post_ui_delayed(task: &mut Task, delay_ms: i64) -> Result<(), UiTaskRejected> {
    CefBool::from(post_delayed_task(ThreadId::UI, Some(task), delay_ms))
        .accepted()
        .map_err(|Refused| UiTaskRejected)
}
