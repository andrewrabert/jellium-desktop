use crate::cef_object::CefObject;
use cef::*;
use std::os::raw::c_int;
use std::sync::Arc;

use crate::client::Inner;

mod context_menu;
mod display;
mod keyboard;
mod lifespan;
mod load;
mod os_ffi;
mod process_message;
mod render;
mod request;
use context_menu::JfnContextMenuHandlerBuilder;
use display::JfnDisplayHandlerBuilder;
use keyboard::JfnKeyboardHandlerBuilder;
use lifespan::JfnLifeSpanHandlerBuilder;
use load::JfnLoadHandlerBuilder;
use render::JfnRenderHandlerBuilder;
use request::JfnRequestHandlerBuilder;

pub fn make_client(inner: Arc<Inner>) -> Client {
    cef::Client::new(JfnClientBuilder {
        inner,
        cef: CefObject::default(),
    })
}

#[derive(Clone)]
pub struct JfnClientBuilder {
    inner: Arc<Inner>,
    cef: CefObject<cef::sys::_cef_client_t, Self>,
}

impl cef::WrapClient for JfnClientBuilder {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_client_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for JfnClientBuilder {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplClient for JfnClientBuilder {
    fn render_handler(&self) -> Option<RenderHandler> {
        Some(cef::RenderHandler::new(JfnRenderHandlerBuilder {
            inner: self.inner.clone(),
            cef: CefObject::default(),
        }))
    }
    fn life_span_handler(&self) -> Option<LifeSpanHandler> {
        Some(cef::LifeSpanHandler::new(JfnLifeSpanHandlerBuilder {
            inner: self.inner.clone(),
            cef: CefObject::default(),
        }))
    }
    fn load_handler(&self) -> Option<LoadHandler> {
        Some(cef::LoadHandler::new(JfnLoadHandlerBuilder {
            inner: self.inner.clone(),
            cef: CefObject::default(),
        }))
    }
    fn context_menu_handler(&self) -> Option<ContextMenuHandler> {
        Some(cef::ContextMenuHandler::new(JfnContextMenuHandlerBuilder {
            inner: self.inner.clone(),
            cef: CefObject::default(),
        }))
    }
    fn display_handler(&self) -> Option<DisplayHandler> {
        Some(cef::DisplayHandler::new(JfnDisplayHandlerBuilder {
            inner: self.inner.clone(),
            cef: CefObject::default(),
        }))
    }
    fn keyboard_handler(&self) -> Option<KeyboardHandler> {
        Some(cef::KeyboardHandler::new(JfnKeyboardHandlerBuilder {
            inner: self.inner.clone(),
            cef: CefObject::default(),
        }))
    }
    fn request_handler(&self) -> Option<RequestHandler> {
        Some(cef::RequestHandler::new(JfnRequestHandlerBuilder {
            inner: self.inner.clone(),
            cef: CefObject::default(),
        }))
    }
    fn on_process_message_received(
        &self,
        _browser: Option<&mut Browser>,
        _frame: Option<&mut Frame>,
        _source_process: ProcessId,
        message: Option<&mut ProcessMessage>,
    ) -> c_int {
        process_message::on_process_message_received(&self.inner, message)
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_client_t {
        self.cef.raw()
    }
}
