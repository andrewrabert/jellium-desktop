use crate::cef_object::CefObject;
use cef::*;
use std::os::raw::c_int;
use std::sync::Arc;

use crate::client::Inner;
use jfn_platform_abi::PlatformError;

#[derive(Clone)]
pub struct JfnRequestHandlerBuilder {
    pub(super) inner: Arc<Inner>,
    pub(super) cef: CefObject<cef::sys::_cef_request_handler_t, Self>,
}

impl cef::WrapRequestHandler for JfnRequestHandlerBuilder {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_request_handler_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for JfnRequestHandlerBuilder {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplRequestHandler for JfnRequestHandlerBuilder {
    fn on_render_process_terminated(
        &self,
        _browser: Option<&mut Browser>,
        status: TerminationStatus,
        error_code: c_int,
        _error_string: Option<&CefString>,
    ) {
        let status: sys::cef_termination_status_t = status.into();
        self.inner.surface().platform().failed(PlatformError::new(
            "page renderer",
            format!("its process ended with {status:?}, code {error_code}"),
        ));
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_request_handler_t {
        self.cef.raw()
    }
}
