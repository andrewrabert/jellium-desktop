use crate::cef_object::CefObject;
use cef::*;
use std::os::raw::c_int;
use std::sync::Arc;

use crate::cef_string::userfree_to_string;
use crate::client::Inner;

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
    fn on_load_end(
        &self,
        _browser: Option<&mut Browser>,
        frame: Option<&mut Frame>,
        http_status_code: c_int,
    ) {
        let Some(f) = frame else { return };
        let is_main = f.is_main() == 1;
        let url = userfree_to_string(&f.url());
        self.inner.on_load_end(is_main, http_status_code, &url);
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
        let text = error_text.map_or_default(std::string::ToString::to_string);
        let url = failed_url.map_or_default(std::string::ToString::to_string);
        let is_main = frame.is_some_and(|f| f.is_main() == 1);
        self.inner
            .on_load_error(is_main, code as c_int, &text, &url);
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_load_handler_t {
        self.cef.raw()
    }
}
