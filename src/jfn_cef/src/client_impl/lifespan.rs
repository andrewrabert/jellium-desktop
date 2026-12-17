use crate::cef_object::CefObject;
use cef::*;
use std::os::raw::c_int;
use std::sync::Arc;

use crate::cef_bool::Handling;
use crate::cef_string::loaded_url;
use crate::client::Inner;
use jfn_platform_abi::PlatformError;

#[derive(Clone)]
pub struct JfnLifeSpanHandlerBuilder {
    pub(super) inner: Arc<Inner>,
    pub(super) cef: CefObject<cef::sys::_cef_life_span_handler_t, Self>,
}

impl cef::WrapLifeSpanHandler for JfnLifeSpanHandlerBuilder {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_life_span_handler_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for JfnLifeSpanHandlerBuilder {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplLifeSpanHandler for JfnLifeSpanHandlerBuilder {
    fn on_after_created(&self, browser: Option<&mut Browser>) {
        let Some(b) = browser else { return };
        self.inner.handle_on_after_created(b);
    }
    fn on_before_close(&self, _browser: Option<&mut Browser>) {
        self.inner.handle_on_before_close();
    }
    fn on_before_popup(
        &self,
        _browser: Option<&mut Browser>,
        _frame: Option<&mut Frame>,
        _popup_id: c_int,
        target_url: Option<&CefString>,
        _target_frame_name: Option<&CefString>,
        _target_disposition: WindowOpenDisposition,
        _user_gesture: c_int,
        _popup_features: Option<&PopupFeatures>,
        _window_info: Option<&mut WindowInfo>,
        _client: Option<&mut Option<Client>>,
        _settings: Option<&mut BrowserSettings>,
        _extra_info: Option<&mut Option<DictionaryValue>>,
        _no_javascript_access: Option<&mut c_int>,
    ) -> c_int {
        match loaded_url(target_url) {
            Ok(Some(url)) => self.inner.open_outside(&url),
            Ok(None) => {}
            Err(e) => self
                .inner
                .surface()
                .platform()
                .failed(PlatformError::new("browser popup", e)),
        }
        Handling::Handled.into()
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_life_span_handler_t {
        self.cef.raw()
    }
}
