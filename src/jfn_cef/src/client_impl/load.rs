use crate::cef_object::CefObject;
use cef::*;
use std::os::raw::c_int;
use std::sync::Arc;

use crate::cef_bool::CefBool;
use crate::cef_string::{UrlError, loaded_url};
use crate::client::Inner;
use jfn_platform_abi::PlatformError;

#[derive(Clone)]
pub struct JfnLoadHandlerBuilder {
    pub(super) inner: Arc<Inner>,
    pub(super) cef: CefObject<cef::sys::_cef_load_handler_t, Self>,
}

impl cef::WrapLoadHandler for JfnLoadHandlerBuilder {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_load_handler_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for JfnLoadHandlerBuilder {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplLoadHandler for JfnLoadHandlerBuilder {
    /// A new page may run in a new renderer, which knows only the server address
    /// the browser was created with.
    fn on_load_start(
        &self,
        _browser: Option<&mut Browser>,
        frame: Option<&mut Frame>,
        _transition_type: TransitionType,
    ) {
        if frame.is_some_and(|f| CefBool::from(f.is_main()) == CefBool::True) {
            self.inner.on_main_frame_load_start();
            self.inner.tell_server_address();
        }
    }
    fn on_load_end(
        &self,
        _browser: Option<&mut Browser>,
        frame: Option<&mut Frame>,
        http_status_code: c_int,
    ) {
        let Some(f) = frame else { return };
        let is_main = CefBool::from(f.is_main()) == CefBool::True;
        match loaded_url(Some(&CefString::from(&f.url()))) {
            Ok(url) => self
                .inner
                .on_load_end(is_main, http_status_code, url.as_ref()),
            Err(e) => self
                .inner
                .surface()
                .platform()
                .failed(PlatformError::new("loaded page's URL", e)),
        }
    }
    fn on_load_error(
        &self,
        _browser: Option<&mut Browser>,
        frame: Option<&mut Frame>,
        error_code: Errorcode,
        error_text: Option<&CefString>,
        failed_url: Option<&CefString>,
    ) {
        let code: sys::cef_errorcode_t = error_code.into();
        let is_main = frame.is_some_and(|f| CefBool::from(f.is_main()) == CefBool::True);
        let failure = error_text
            .and_then(CefString::as_slice)
            .map_or_else(|| Ok(String::new()), String::from_utf16)
            .map_err(UrlError::from)
            .and_then(|text| Ok((text, loaded_url(failed_url)?)));
        match failure {
            Ok((text, url)) => {
                self.inner
                    .on_load_error(is_main, code as c_int, &text, url.as_ref());
            }
            Err(e) => self
                .inner
                .surface()
                .platform()
                .failed(PlatformError::new("page load error", e)),
        }
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_load_handler_t {
        self.cef.raw()
    }
}
