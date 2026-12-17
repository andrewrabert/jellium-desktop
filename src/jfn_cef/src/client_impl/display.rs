use crate::cef_object::CefObject;
use cef::*;
use std::os::raw::c_int;
use std::sync::Arc;

use crate::cef_bool::{CefBool, Handling};
use crate::client::Inner;
use crate::client_impl::os_ffi::CursorHandle;
use jfn_platform_abi::PlatformError;
use jfn_platform_abi::cursor::CursorShape;

#[derive(Clone)]
pub struct JfnDisplayHandlerBuilder {
    pub(super) inner: Arc<Inner>,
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
        if let Err(error) = self
            .inner
            .surface()
            .platform()
            .set_fullscreen(CefBool::from(fullscreen) == CefBool::True)
        {
            self.inner.surface().platform().failed(error);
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
        match (CursorShape::from_cef(t as i32), t) {
            (Some(shape), _) => self.inner.input().cursor_from_web(shape),
            // These are no fixed shape: the page's own bitmap, and the cursors of
            // a drag. The cursor stays as it is.
            (
                None,
                sys::cef_cursor_type_t::CT_CUSTOM
                | sys::cef_cursor_type_t::CT_DND_NONE
                | sys::cef_cursor_type_t::CT_DND_MOVE
                | sys::cef_cursor_type_t::CT_DND_COPY
                | sys::cef_cursor_type_t::CT_DND_LINK,
            ) => {}
            (None, unknown) => self.inner.surface().platform().failed(PlatformError::new(
                "page cursor",
                format!("CEF named an unknown cursor type {}", unknown as i32),
            )),
        }
        Handling::Handled.into()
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
        let text = |text: Option<&CefString>| {
            text.and_then(CefString::as_slice)
                .map_or_else(|| Ok(String::new()), String::from_utf16)
        };
        match (text(message), text(source)) {
            (Ok(msg), Ok(src)) => Inner::on_console_message(lvl as c_int, &msg, &src, line),
            (Err(e), _) | (_, Err(e)) => self
                .inner
                .surface()
                .platform()
                .failed(PlatformError::new("page console message", e)),
        }
        Handling::Handled.into()
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_display_handler_t {
        self.cef.raw()
    }
}
