//! `app://` scheme handler.
//!
//! Embedded resources are included at compile time from `src/web/*`.

use crate::cef_bool::{CefBool, Handling, Refused};
use crate::cef_object::CefObject;
use crate::cef_string::{UrlError, userfree_to_string};
use cef::*;
use jfn_platform_abi::{LivePlatform, PlatformError};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use url::Url;

// ---- embedded resources ----------------------------------------------------

struct Embedded {
    bytes: &'static [u8],
    mime: &'static str,
}

macro_rules! embedded {
    ($name:literal, $mime:literal) => {
        (
            $name,
            Embedded {
                bytes: include_bytes!(concat!("../../web/", $name)),
                mime: $mime,
            },
        )
    };
}

/// Served as `app://resources/<name>`.
static RESOURCES: &[(&str, Embedded)] = &[
    embedded!("input-plugin.js", "application/javascript"),
    embedded!("mpv-audio-player.js", "application/javascript"),
    embedded!("mpv-player-base.js", "application/javascript"),
    embedded!("mpv-video-player.js", "application/javascript"),
    embedded!("native-shim.js", "application/javascript"),
    embedded!("select-menu.js", "application/javascript"),
];

#[derive(Debug, thiserror::Error)]
enum ResourceError {
    #[error(transparent)]
    Url(#[from] UrlError),
    #[error("{0} is not embedded")]
    NotEmbedded(Url),
}

impl Embedded {
    fn named(url: Url) -> Result<&'static Self, ResourceError> {
        RESOURCES
            .iter()
            .find(|(name, _)| {
                url.host_str() == Some("resources")
                    && url.path_segments().is_some_and(|path| path.eq([*name]))
            })
            .map(|(_, resource)| resource)
            .ok_or(ResourceError::NotEmbedded(url))
    }
}

// ---- SchemeHandlerFactory --------------------------------------------------

#[derive(Clone)]
pub struct JfnSchemeFactoryBuilder {
    platform: LivePlatform,
    cef: CefObject<cef::sys::_cef_scheme_handler_factory_t, Self>,
}

impl cef::WrapSchemeHandlerFactory for JfnSchemeFactoryBuilder {
    fn wrap_rc(
        &mut self,
        object: *mut cef::rc::RcImpl<cef::sys::_cef_scheme_handler_factory_t, Self>,
    ) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for JfnSchemeFactoryBuilder {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplSchemeHandlerFactory for JfnSchemeFactoryBuilder {
    fn create(
        &self,
        _browser: Option<&mut Browser>,
        _frame: Option<&mut Frame>,
        _scheme_name: Option<&CefString>,
        request: Option<&mut Request>,
    ) -> Option<ResourceHandler> {
        let request = request?;
        let resource = userfree_to_string(&request.url())
            .map_err(UrlError::from)
            .and_then(|url| Ok(Url::parse(&url)?))
            .map_err(ResourceError::from)
            .and_then(Embedded::named);
        let resource = match resource {
            Ok(resource) => resource,
            Err(e) => {
                if let Some(platform) = self.platform.lease() {
                    platform.failed(PlatformError::new("embedded resource", e));
                }
                return None;
            }
        };

        Some(cef::ResourceHandler::new(JfnResourceHandlerBuilder {
            inner: JfnResourceHandler {
                resource,
                offset: Arc::new(AtomicUsize::new(0)),
            },
            cef: CefObject::default(),
        }))
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_scheme_handler_factory_t {
        self.cef.raw()
    }
}

// ---- ResourceHandler -------------------------------------------------------

#[derive(Clone)]
pub struct JfnResourceHandler {
    resource: &'static Embedded,
    offset: Arc<AtomicUsize>,
}

#[derive(Clone)]
pub struct JfnResourceHandlerBuilder {
    inner: JfnResourceHandler,
    cef: CefObject<cef::sys::_cef_resource_handler_t, Self>,
}

impl cef::WrapResourceHandler for JfnResourceHandlerBuilder {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_resource_handler_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for JfnResourceHandlerBuilder {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplResourceHandler for JfnResourceHandlerBuilder {
    fn open(
        &self,
        _request: Option<&mut Request>,
        handle_request: Option<&mut ::std::os::raw::c_int>,
        _callback: Option<&mut Callback>,
    ) -> ::std::os::raw::c_int {
        if let Some(h) = handle_request {
            *h = CefBool::True.into();
        }
        Handling::Handled.into()
    }

    fn response_headers(
        &self,
        response: Option<&mut Response>,
        response_length: Option<&mut i64>,
        _redirect_url: Option<&mut CefString>,
    ) {
        let len = i64::try_from(self.inner.resource.bytes.len()).unwrap_or(i64::MAX);
        if let Some(rsp) = response {
            rsp.set_status(200);
            rsp.set_status_text(Some(&CefString::from("OK")));
            rsp.set_mime_type(Some(&CefString::from(self.inner.resource.mime)));
        }
        if let Some(rl) = response_length {
            *rl = len;
        }
    }

    fn read(
        &self,
        data_out: *mut u8,
        bytes_to_read: ::std::os::raw::c_int,
        bytes_read: Option<&mut ::std::os::raw::c_int>,
        _callback: Option<&mut ResourceReadCallback>,
    ) -> ::std::os::raw::c_int {
        let offset = self.inner.offset.load(Ordering::Relaxed);
        let total = self.inner.resource.bytes.len();
        if offset >= total {
            if let Some(br) = bytes_read {
                *br = 0;
            }
            return CefBool::False.into();
        }
        let remaining = total - offset;
        let n = remaining.min(usize::try_from(bytes_to_read).unwrap_or(0));
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.inner.resource.bytes.as_ptr().add(offset),
                data_out,
                n,
            );
        }
        self.inner.offset.store(offset + n, Ordering::Relaxed);
        if let Some(br) = bytes_read {
            *br = i32::try_from(n).unwrap_or(i32::MAX);
        }
        CefBool::True.into()
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_resource_handler_t {
        self.cef.raw()
    }
}

// ---- registration ----------------------------------------------------------

#[derive(Debug, thiserror::Error)]
#[error("CEF refused the app:// scheme handler")]
pub struct SchemeRefused;

pub fn register(platform: LivePlatform) -> Result<(), SchemeRefused> {
    let scheme = CefString::from("app");
    let domain = CefString::from("");
    let registered = register_scheme_handler_factory(
        Some(&scheme),
        Some(&domain),
        Some(&mut cef::SchemeHandlerFactory::new(
            JfnSchemeFactoryBuilder {
                platform,
                cef: CefObject::default(),
            },
        )),
    );
    CefBool::from(registered)
        .accepted()
        .map_err(|Refused| SchemeRefused)
}
