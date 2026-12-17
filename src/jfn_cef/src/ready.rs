//! CEF UI readiness, including failure and cancellation at session teardown.
//! Callbacks always execute on `TID_UI`. Before readiness they are queued; after
//! stop they are dropped. No callback is invoked while holding the state lock.

use crate::cef_object::CefObject;
use crate::runtime::Session;
use parking_lot::Mutex;
use std::sync::Arc;

pub type Callback = Box<dyn FnOnce() + Send>;
pub enum Readiness {
    Pending(Vec<Callback>),
    Ready,
    Stopped,
}

#[derive(Debug, thiserror::Error)]
pub enum ReadinessError {
    #[error("CEF session stopped")]
    Stopped,
    #[error("CEF readiness dispatch rejected")]
    PostRejected,
}

impl Readiness {
    fn register(&mut self, callback: Callback) -> Result<Option<Callback>, ReadinessError> {
        match self {
            Self::Pending(waiting) => {
                waiting.push(callback);
                Ok(None)
            }
            Self::Ready => Ok(Some(callback)),
            Self::Stopped => Err(ReadinessError::Stopped),
        }
    }
    fn mark_ready(&mut self) -> Vec<Callback> {
        if matches!(self, Self::Stopped) {
            return Vec::new();
        }
        match std::mem::replace(self, Self::Ready) {
            Self::Pending(waiting) => waiting,
            _ => Vec::new(),
        }
    }
}

pub fn on_cef_ready(session: &Arc<Session>, f: Callback) -> Result<(), ReadinessError> {
    let authority = Arc::clone(session);
    let f: Callback = Box::new(move || {
        authority.dispatch(f);
    });
    session
        .dispatch(|| {
            let mut state = session.readiness.lock();
            let Some(callback) = state.register(f)? else {
                return Ok(());
            };
            let mut task = cef::Task::new(ReadyCallbackTask {
                session: Arc::clone(session),
                callback: Arc::new(Mutex::new(Some(callback))),
                cef: CefObject::default(),
            });
            let accepted = crate::ui_task::post_ui(&mut task).is_ok();
            // Callback destructors are user code too; release the lock before a rejected
            // task drops its callback. Posting stays serialized with stop().
            drop(state);
            if accepted {
                Ok(())
            } else {
                Err(ReadinessError::PostRejected)
            }
        })
        .unwrap_or(Err(ReadinessError::Stopped))
}

pub fn post_cef_ready(session: &Arc<Session>) -> Result<(), ReadinessError> {
    let mut task = cef::Task::new(MarkReadyTask {
        session: Arc::clone(session),
        cef: CefObject::default(),
    });
    if crate::ui_task::post_ui(&mut task).is_err() {
        stop(session);
        return Err(ReadinessError::PostRejected);
    }
    Ok(())
}

pub fn stop(session: &Session) {
    let old = std::mem::replace(&mut *session.readiness.lock(), Readiness::Stopped);
    drop(old);
}

#[derive(Clone)]
struct MarkReadyTask {
    session: Arc<Session>,
    cef: CefObject<cef::sys::_cef_task_t, Self>,
}

impl cef::WrapTask for MarkReadyTask {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_task_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for MarkReadyTask {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplTask for MarkReadyTask {
    fn execute(&self) {
        let waiting = self.session.readiness.lock().mark_ready();
        for callback in waiting {
            if matches!(*self.session.readiness.lock(), Readiness::Stopped) {
                break;
            }
            callback();
        }
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_task_t {
        self.cef.raw()
    }
}
#[derive(Clone)]
struct ReadyCallbackTask {
    session: Arc<Session>,
    callback: Arc<Mutex<Option<Callback>>>,
    cef: CefObject<cef::sys::_cef_task_t, Self>,
}

impl cef::WrapTask for ReadyCallbackTask {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_task_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for ReadyCallbackTask {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplTask for ReadyCallbackTask {
    fn execute(&self) {
        if matches!(*self.session.readiness.lock(), Readiness::Stopped) {
            return;
        }
        let callback = self.callback.lock().take();
        if let Some(callback) = callback {
            callback();
        }
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_task_t {
        self.cef.raw()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stopped_readiness_drops_waiters_and_cannot_be_revived() {
        let payload = Arc::new(());
        let observer = Arc::downgrade(&payload);
        let mut state = Readiness::Pending(Vec::new());
        assert!(state.register(Box::new(move || drop(payload))).is_ok());
        let discarded = std::mem::replace(&mut state, Readiness::Stopped);
        drop(discarded);
        assert!(observer.upgrade().is_none());
        assert!(state.mark_ready().is_empty());
        assert!(state.register(Box::new(|| {})).is_err());
    }
    #[test]
    fn readiness_delivers_queued_callbacks_once() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let mut state = Readiness::Pending(Vec::new());
        assert!(
            state
                .register(Box::new(move || {
                    count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }))
                .is_ok()
        );
        for callback in state.mark_ready() {
            callback();
        }
        assert!(state.mark_ready().is_empty());
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }
}
