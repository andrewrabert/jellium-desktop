//! Two-phase server probe over `CefURLRequest`.
//!
//! HEAD with redirect-follow finds the canonical base URL, then GET
//! `{base}/System/Info/Public` confirms a Jellyfin server. Travelling over
//! CEF keeps Chromium's proxy and TLS-trust configuration applied to it.

use crate::cef_object::CefObject;
use cef::*;
use parking_lot::Mutex;
use std::sync::Arc;

use jfn_jellyfin::{extract_base_url, is_valid_public_info, normalize_input};

pub type ProbeCallback = Box<dyn FnOnce(Option<String>) + Send + Sync>;

#[derive(Copy, Clone, PartialEq)]
enum Phase {
    Head,
    Get,
}

struct ProbeState {
    /// Dropped with the probe; the session observes that as a closed channel.
    _owner: tokio::sync::mpsc::UnboundedReceiver<std::convert::Infallible>,
    url: String,
    phase: Phase,
    base: String,
    body: Vec<u8>,
    callback: Option<ProbeCallback>,
    active: Option<Urlrequest>,
    cancelled: bool,
    session: Arc<crate::runtime::Session>,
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
    pub(crate) fn start(
        session: &Arc<crate::runtime::Session>,
        url: &str,
        on_done: ProbeCallback,
    ) -> Self {
        let (disconnected, owner) = tokio::sync::mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(ProbeState {
            _owner: owner,
            url: normalize_input(url),
            phase: Phase::Head,
            base: String::new(),
            body: Vec::new(),
            callback: Some(on_done),
            active: None,
            cancelled: false,
            session: Arc::clone(session),
        }));
        let accepted = session
            .dispatch(|| {
                session.track_producer(disconnected);
                let mut task = cef::Task::new(StartTask {
                    state: Arc::clone(&state),
                    cef: CefObject::default(),
                });
                crate::ui_task::post_ui(&mut task).is_ok()
            })
            .unwrap_or(false);
        if !accepted {
            state.lock().cancelled = true;
            let callback = state.lock().callback.take();
            if let Some(callback) = callback {
                session.dispatch(|| callback(None));
            }
        }
        Self { state }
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
                if let Some(r) = request {
                    r.cancel();
                }
                return;
            }
            if let Some(r) = request {
                st.active = Some(r);
            } else {
                jfn_logging::log(
                    jfn_logging::Category::Cef,
                    jfn_logging::Level::Warn,
                    "server probe: CefURLRequest::Create returned null",
                );
                if let Some(f) = st.callback.take() {
                    drop(st);
                    f(None);
                }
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
    // HEAD phase: extract resolved base URL, post GET on /System/Info/Public.
    let next_request = {
        let mut st = state.lock();
        if st.callback.is_none() {
            return;
        }
        if st.phase == Phase::Head {
            let mut resolved = st.url.clone();
            if let Some(resp) = request.response() {
                let url_uf = resp.url();
                let cs: CefString = (&url_uf).into();
                let s = cs.to_string();
                if !s.is_empty() {
                    resolved = s;
                }
            }
            st.base = extract_base_url(&resolved).to_string();
            st.phase = Phase::Get;
            let next_url = format!("{}/System/Info/Public", st.base);
            let client = cef::UrlrequestClient::new(JfnServerProbeClient {
                state: Arc::clone(state),
                cef: CefObject::default(),
            });
            let next = make_request("GET", &next_url, client);
            st.active.clone_from(&next);
            next
        } else {
            None
        }
    };
    if next_request.is_some() {
        return;
    }

    // GET phase complete: validate body, then invoke caller.
    let (success, base, cb) = {
        let mut st = state.lock();
        let mut ok = false;
        let status = request.request_status();
        if status.as_ref() == &sys::cef_urlrequest_status_t::UR_SUCCESS
            && let Some(resp) = request.response()
            && resp.status() == 200
        {
            ok = is_valid_public_info(&st.body);
        }
        let base = st.base.clone();
        st.active = None;
        let cb = st.callback.take();
        drop(st);
        (ok, base, cb)
    };
    if let Some(f) = cb {
        f(success.then_some(base));
    }
}

fn make_request(method: &str, url: &str, client: UrlrequestClient) -> Option<Urlrequest> {
    let req: Request = request_create()?;
    req.set_url(Some(&CefString::from(url)));
    req.set_method(Some(&CefString::from(method)));
    let mut req_arg = req;
    let mut client_arg = client;
    urlrequest_create(Some(&mut req_arg), Some(&mut client_arg), None)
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
        if st.phase == Phase::Get && !data.is_null() && data_length > 0 {
            let slice = unsafe { std::slice::from_raw_parts(data, data_length) };
            st.body.extend_from_slice(slice);
        }
    }

    fn get_raw(&self) -> *mut cef::sys::_cef_urlrequest_client_t {
        self.cef.raw()
    }
}
