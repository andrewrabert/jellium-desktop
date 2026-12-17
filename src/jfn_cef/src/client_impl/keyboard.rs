use crate::cef_object::CefObject;
use cef::*;
use std::os::raw::c_int;
use std::sync::Arc;

use crate::cef_bool::Handling;
use crate::client::Inner;
use crate::client_impl::os_ffi::OsKeyEvent;
use jfn_platform_abi::event_flags::EVENTFLAG_ALT_DOWN;

#[derive(Clone)]
pub struct JfnKeyboardHandlerBuilder {
    pub(super) inner: Arc<Inner>,
    pub(super) cef: CefObject<cef::sys::_cef_keyboard_handler_t, Self>,
}

impl cef::WrapKeyboardHandler for JfnKeyboardHandlerBuilder {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_keyboard_handler_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for JfnKeyboardHandlerBuilder {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplKeyboardHandler for JfnKeyboardHandlerBuilder {
    fn on_pre_key_event(
        &self,
        _browser: Option<&mut Browser>,
        event: Option<&KeyEvent>,
        _os_event: OsKeyEvent<'_>,
        _is_keyboard_shortcut: Option<&mut c_int>,
    ) -> c_int {
        let Some(e) = event else {
            return Handling::Default.into();
        };
        let kt: sys::cef_key_event_type_t = e.type_.into();
        if kt != sys::cef_key_event_type_t::KEYEVENT_RAWKEYDOWN {
            return Handling::Default.into();
        }
        let action_modifier = self
            .inner
            .surface()
            .platform()
            .display()
            .action_modifier_flag();
        if (e.modifiers & action_modifier) == 0 {
            return Handling::Default.into();
        }
        if (e.modifiers & EVENTFLAG_ALT_DOWN) != 0 {
            return Handling::Default.into();
        }
        if e.windows_key_code != i32::from(b'V') {
            return Handling::Default.into();
        }
        if self.inner.try_paste() {
            Handling::Handled.into()
        } else {
            Handling::Default.into()
        }
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_keyboard_handler_t {
        self.cef.raw()
    }
}
