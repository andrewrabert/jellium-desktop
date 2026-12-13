use crate::cef_object::CefObject;
use cef::*;
use std::os::raw::c_int;

use crate::client_impl::os_ffi::CursorHandle;
use jfn_platform_abi::cursor::CursorShape;

#[derive(Clone)]
pub struct JfnDisplayHandlerBuilder {
    pub(super) cef: CefObject<cef::sys::_cef_display_handler_t, Self>,
}

impl cef::WrapDisplayHandler for JfnDisplayHandlerBuilder {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_display_handler_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for JfnDisplayHandlerBuilder {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplDisplayHandler for JfnDisplayHandlerBuilder {
    fn on_fullscreen_mode_change(&self, _browser: Option<&mut Browser>, fullscreen: c_int) {
        if let Some(p) = crate::platform_ops::ops() {
            p.set_fullscreen(fullscreen != 0);
        }
    }
    fn on_cursor_change(
        &self,
        _browser: Option<&mut Browser>,
        _cursor: CursorHandle,
        type_: CursorType,
        _custom_cursor_info: Option<&CursorInfo>,
    ) -> c_int {
        let t: sys::cef_cursor_type_t = type_.into();
        if let Some(shape) = CursorShape::from_cef(t as i32) {
            jfn_input::cursor::cursor_from_web(shape);
        }
        1
    }
    fn on_console_message(
        &self,
        _browser: Option<&mut Browser>,
        level: LogSeverity,
        message: Option<&CefString>,
        source: Option<&CefString>,
        line: c_int,
    ) -> c_int {
        let lvl: sys::cef_log_severity_t = level.into();
        let msg = message.map_or_default(std::string::ToString::to_string);
        let src = source.map_or_default(std::string::ToString::to_string);
        crate::client::Inner::on_console_message(lvl as c_int, &msg, &src, line);
        1
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_display_handler_t {
        self.cef.raw()
    }
}
