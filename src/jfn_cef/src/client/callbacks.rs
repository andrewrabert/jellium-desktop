use crate::cef_object::CefObject;
use cef::{EventFlags, ImplRunContextMenuCallback, MenuModel, RunContextMenuCallback};
use std::os::raw::c_int;
use std::sync::Arc;

use jfn_platform_abi::{MenuItemId, MenuOutcome, MenuSelection, PlatformError};

use crate::ipc::BrowserMessage;
use crate::menu_ownership::Session;

use super::Inner;

impl Inner {
    pub(crate) fn menu_selection_callback(self: &Arc<Self>, session: Session) -> MenuSelection {
        let inner = Arc::clone(self);
        MenuSelection::new(move |outcome| {
            let platform = inner.surface().platform().clone();
            let authority = Arc::clone(&inner.session);
            if let Some(Err(e)) = authority.dispatch(|| {
                crate::ui_task::post_ui(&mut cef::Task::new(DispatchMenuResultTask {
                    inner,
                    session,
                    outcome,
                    cef: CefObject::default(),
                }))
            }) {
                platform.failed(PlatformError::new("context menu selection", e));
            }
        })
    }

    fn dispatch_menu_result(
        self: &Arc<Self>,
        session: Session,
        outcome: MenuOutcome,
    ) -> Result<(), crate::ui_task::UiTaskRejected> {
        if !self.menu_resolve(session) {
            return Ok(());
        }
        let pending = self.take_pending_menu_callback();
        let MenuOutcome::Chosen(id) = outcome else {
            if let Some(cb) = pending {
                cb.cancel();
            }
            return Ok(());
        };
        // Ids below USER_FIRST are CEF built-in commands; only cont() executes them.
        if id.get() < cef::sys::cef_menu_id_t::MENU_ID_USER_FIRST as c_int {
            if let Some(cb) = pending {
                cb.cont(id.get(), EventFlags::default());
            }
            return Ok(());
        }
        if let Some(cb) = pending {
            cb.cancel();
        }
        let inner = Arc::clone(self);
        self.session
            .dispatch(|| {
                crate::ui_task::post_ui(&mut cef::Task::new(DispatchMenuCommandTask {
                    inner,
                    id,
                    cef: CefObject::default(),
                }))
            })
            .unwrap_or(Ok(()))
    }

    fn dispatch_menu_command(&self, id: MenuItemId) {
        self.invoke_context_menu_dispatcher(id);
    }

    fn take_pending_menu_callback(&self) -> Option<RunContextMenuCallback> {
        self.pending_menu_callback.lock().take()
    }

    pub(crate) fn store_pending_menu_callback(&self, cb: RunContextMenuCallback) {
        let mut g = self.pending_menu_callback.lock();
        if let Some(prev) = g.take() {
            prev.cancel();
        }
        *g = Some(cb);
    }

    pub(crate) fn invoke_message_handler(&self, message: BrowserMessage) {
        let g = self.message_handler.lock();
        if let Some(f) = g.as_ref() {
            f(message);
        }
    }

    pub(crate) fn has_context_menu_builder(&self) -> bool {
        self.context_menu_builder.lock().is_some()
    }

    pub(crate) fn invoke_context_menu_builder(
        &self,
        model: &MenuModel,
    ) -> Result<(), crate::MenuModelRefused> {
        let g = self.context_menu_builder.lock();
        g.as_ref().map_or(Ok(()), |f| f(model))
    }

    fn invoke_context_menu_dispatcher(&self, command_id: MenuItemId) {
        let g = self.context_menu_dispatcher.lock();
        if let Some(f) = g.as_ref() {
            f(command_id);
        }
    }
}

#[derive(Clone)]
struct DispatchMenuResultTask {
    inner: Arc<Inner>,
    session: Session,
    outcome: MenuOutcome,
    cef: CefObject<cef::sys::_cef_task_t, Self>,
}

impl cef::WrapTask for DispatchMenuResultTask {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_task_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for DispatchMenuResultTask {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplTask for DispatchMenuResultTask {
    fn execute(&self) {
        if let Some(Err(e)) = self
            .inner
            .session
            .dispatch(|| self.inner.dispatch_menu_result(self.session, self.outcome))
        {
            self.inner
                .surface()
                .platform()
                .failed(PlatformError::new("context menu command", e));
        }
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_task_t {
        self.cef.raw()
    }
}

#[derive(Clone)]
struct DispatchMenuCommandTask {
    inner: Arc<Inner>,
    id: MenuItemId,
    cef: CefObject<cef::sys::_cef_task_t, Self>,
}

impl cef::WrapTask for DispatchMenuCommandTask {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_task_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for DispatchMenuCommandTask {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplTask for DispatchMenuCommandTask {
    fn execute(&self) {
        self.inner
            .session
            .dispatch(|| self.inner.dispatch_menu_command(self.id));
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_task_t {
        self.cef.raw()
    }
}
