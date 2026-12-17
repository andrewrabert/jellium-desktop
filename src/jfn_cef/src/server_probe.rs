//! Two-phase server probe over `CefURLRequest`.
//!
//! HEAD with redirect-follow finds the canonical base URL, then GET
//! `{base}/System/Info/Public` confirms a Jellyfin server. Travelling over
//! CEF keeps Chromium's proxy and TLS-trust configuration applied to it.

use crate::cef_object::CefObject;
use cef::*;
use parking_lot::Mutex;
use std::sync::Arc;

use crate::cef_string::{UrlError, loaded_url};
use crate::ui_task::UiTaskRejected;
use jfn_jellyfin::{is_valid_public_info, public_info_url, server_base};
use jfn_platform_abi::{PlatformError, PlatformLease};
use url::Url;

const HTTP_OK: std::ffi::c_int = 200;

#[derive(Debug, thiserror::Error)]
enum RequestError {
    #[error("CEF refused to create the request")]
    Refused,
    #[error("response URL: {0}")]
    ResponseUrl(#[from] UrlError),
    #[error(transparent)]
    PublicInfoUrl(#[from] jfn_jellyfin::NoPath),
}

pub type ProbeCallback = Box<dyn FnOnce(Option<Url>) + Send + Sync>;

enum Phase {
    Head,
    Get { base: Url, body: Vec<u8> },
}

struct ProbeState {
    /// Dropped with the probe; the session observes that as a closed channel.
    _owner: tokio::sync::mpsc::UnboundedReceiver<std::convert::Infallible>,
    url: Url,
    phase: Phase,
    callback: Option<ProbeCallback>,
    active: Option<Urlrequest>,
    cancelled: bool,
    session: Arc<crate::runtime::Session>,
    platform: PlatformLease,
}

pub struct Probe {
    state: Arc<Mutex<ProbeState>>,
}

impl Probe {
    /// Probes `url` and calls `on_done` on the CEF UI thread with the canonical
    /// base URL of the Jellyfin server it resolves to, or with `None` when it
    /// resolves to none.
    ///
    /// Callable from any thread: the request is built inside a posted `TID_UI`
    /// task, because `CefURLRequest::Create` is UI-thread-only.
    ///
    /// # Errors
    /// Fails when CEF's UI thread rejects the task. A request CEF refuses to
    /// build is a platform failure, and `on_done` is never called.
    pub(crate) fn start(
        session: &Arc<crate::runtime::Session>,
        platform: PlatformLease,
        url: Url,
        on_done: ProbeCallback,
    ) -> Result<Self, UiTaskRejected> {
        let (disconnected, owner) = tokio::sync::mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(ProbeState {
            _owner: owner,
            url,
            phase: Phase::Head,
            callback: Some(on_done),
            active: None,
            cancelled: false,
            session: Arc::clone(session),
            platform,
        }));
        session
            .dispatch(|| {
                session.track_producer(disconnected);
                let mut task = cef::Task::new(StartTask {
                    state: Arc::clone(&state),
                    cef: CefObject::default(),
                });
                crate::ui_task::post_ui(&mut task)
            })
            .unwrap_or(Ok(()))?;
        Ok(Self { state })
    }

    /// Aborts the in-flight request on `TID_UI`; `on_done` never fires
    /// afterwards, including when the request had not been built yet.
    /// Called by the session's UI drain barrier, before releasing native CEF.
    pub(crate) fn cancel_on_ui(self) {
        {
            let mut state = self.state.lock();
            state.cancelled = true;
            state.callback = None;
        }
        cancel_on_ui(&self.state);
    }
}

fn cancel_on_ui(state: &Arc<Mutex<ProbeState>>) {
    let request = state.lock().active.take();
    if let Some(r) = request {
        r.cancel();
    }
}

#[derive(Clone)]
struct StartTask {
    state: Arc<Mutex<ProbeState>>,
    cef: CefObject<cef::sys::_cef_task_t, Self>,
}

impl cef::WrapTask for StartTask {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_task_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for StartTask {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplTask for StartTask {
    fn execute(&self) {
        let session = Arc::clone(&self.state.lock().session);
        session.dispatch(|| {
            let head_url = {
                let st = self.state.lock();
                if st.cancelled || !st.session.is_active() {
                    return;
                }
                st.url.clone()
            };
            let client = cef::UrlrequestClient::new(JfnServerProbeClient {
                state: Arc::clone(&self.state),
                cef: CefObject::default(),
            });
            let request = make_request("HEAD", &head_url, client);
            let mut st = self.state.lock();
            if st.cancelled || !st.session.is_active() {
                if let Ok(r) = request {
                    r.cancel();
                }
                return;
            }
            match request {
                Ok(r) => st.active = Some(r),
                Err(e) => st.platform.failed(PlatformError::new("server probe", e)),
            }
        });
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_task_t {
        self.cef.raw()
    }
}

fn on_complete(state: &Arc<Mutex<ProbeState>>, request: &Urlrequest) {
    if !state.lock().session.is_active() {
        cancel_on_ui(state);
        return;
    }
    let (confirmed, callback) = {
        let mut st = state.lock();
        if st.callback.is_none() {
            return;
        }
        match std::mem::replace(&mut st.phase, Phase::Head) {
            Phase::Head => {
                match request_public_info(state, &st.url, request) {
                    Ok((base, next)) => {
                        st.phase = Phase::Get {
                            base,
                            body: Vec::new(),
                        };
                        st.active = Some(next);
                    }
                    Err(e) => st.platform.failed(PlatformError::new("server probe", e)),
                }
                return;
            }
            Phase::Get { base, body } => {
                st.active = None;
                let answered = request.request_status().as_ref()
                    == &sys::cef_urlrequest_status_t::UR_SUCCESS
                    && request
                        .response()
                        .is_some_and(|response| response.status() == HTTP_OK);
                let confirmed = (answered && is_valid_public_info(&body)).then_some(base);
                (confirmed, st.callback.take())
            }
        }
    };
    if let Some(callback) = callback {
        callback(confirmed);
    }
}

/// Requests the public info of the server the finished `head` of `url` resolved
/// to.
fn request_public_info(
    state: &Arc<Mutex<ProbeState>>,
    url: &Url,
    head: &Urlrequest,
) -> Result<(Url, Urlrequest), RequestError> {
    let resolved = match head.response() {
        Some(response) => loaded_url(Some(&CefString::from(&response.url())))?,
        None => None,
    };
    let base = server_base(resolved.as_ref().unwrap_or(url));
    let client = cef::UrlrequestClient::new(JfnServerProbeClient {
        state: Arc::clone(state),
        cef: CefObject::default(),
    });
    let request = make_request("GET", &public_info_url(&base)?, client)?;
    Ok((base, request))
}

fn make_request(
    method: &str,
    url: &Url,
    client: UrlrequestClient,
) -> Result<Urlrequest, RequestError> {
    let req: Request = request_create().ok_or(RequestError::Refused)?;
    req.set_url(Some(&CefString::from(url.as_str())));
    req.set_method(Some(&CefString::from(method)));
    let mut req_arg = req;
    let mut client_arg = client;
    urlrequest_create(Some(&mut req_arg), Some(&mut client_arg), None).ok_or(RequestError::Refused)
}

#[derive(Clone)]
struct JfnServerProbeClient {
    state: Arc<Mutex<ProbeState>>,
    cef: CefObject<cef::sys::_cef_urlrequest_client_t, Self>,
}

impl cef::WrapUrlrequestClient for JfnServerProbeClient {
    fn wrap_rc(&mut self, object: *mut cef::rc::RcImpl<cef::sys::_cef_urlrequest_client_t, Self>) {
        self.cef = object.into();
    }
}

impl cef::rc::Rc for JfnServerProbeClient {
    fn as_base(&self) -> &cef::sys::cef_base_ref_counted_t {
        self.cef.as_base()
    }
}

impl cef::ImplUrlrequestClient for JfnServerProbeClient {
    fn on_request_complete(&self, request: Option<&mut Urlrequest>) {
        let Some(req) = request else { return };
        let session = Arc::clone(&self.state.lock().session);
        session.dispatch(|| on_complete(&self.state, req));
    }
    fn on_download_data(
        &self,
        _request: Option<&mut Urlrequest>,
        data: *const u8,
        data_length: usize,
    ) {
        let mut st = self.state.lock();
        if let Phase::Get { body, .. } = &mut st.phase
            && !data.is_null()
            && data_length > 0
        {
            let slice = unsafe { std::slice::from_raw_parts(data, data_length) };
            body.extend_from_slice(slice);
        }
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_urlrequest_client_t {
        self.cef.raw()
    }
}
