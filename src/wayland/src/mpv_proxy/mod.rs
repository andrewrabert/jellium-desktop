//! Wayland proxy between mpv and the compositor.
//!
//! mpv connects here instead of the real compositor (via `WAYLAND_DISPLAY` env).
//! Messages forward in both directions; selected requests are intercepted.
//!
//! We don't use `SimpleProxy` because it builds each per-client `State` using
//! the current process `WAYLAND_DISPLAY` env to find the upstream compositor —
//! but the caller overrides that env to OUR socket so mpv connects to us. We
//! must capture the original `WAYLAND_DISPLAY` here at `start` (before any
//! override) and pass it explicitly via `with_server_display_name`.

mod app;
mod mpv;
mod socket;

use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::IntoRawFd;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::thread;

use error_reporter::Report;
use parking_lot::Mutex;
use tempfile::TempDir;
use tokio::sync::{Notify, oneshot};
use wl_proxy::client::ClientHandler;
use wl_proxy::protocols::fractional_scale_v1::wp_fractional_scale_manager_v1::{
    WpFractionalScaleManagerV1, WpFractionalScaleManagerV1Handler,
};
use wl_proxy::protocols::fractional_scale_v1::wp_fractional_scale_v1::{
    WpFractionalScaleV1, WpFractionalScaleV1Handler,
};
use wl_proxy::protocols::wayland::wl_surface::WlSurface;

use crate::runtime::WlRuntime;
use crate::window_state::WindowSize;

use self::app::{AppStartup, run_app_state};

pub struct Proxy {
    display_name: CString,
    /// The original `WAYLAND_DISPLAY` value before any override.
    /// We need this if we want to interact with the upstream compositor directly.
    upstream_display_name: Option<String>,
    /// Holds the socket's name on the filesystem until `stop`.
    socket_dir: Mutex<Option<TempDir>>,
    _app_thread: thread::JoinHandle<()>,
}

impl Proxy {
    /// The `WAYLAND_DISPLAY` value clients should connect to: the absolute path
    /// of the proxy's socket.
    pub(crate) fn display_name(&self) -> &CStr {
        &self.display_name
    }

    /// Removes the socket from the filesystem so nothing outlives the process.
    /// The listener threads are detached; the OS cleans up on process exit.
    fn stop(&self) -> io::Result<()> {
        self.socket_dir.lock().take().map_or(Ok(()), TempDir::close)
    }
}

/// The authoritative window size and the generation it was published at, in
/// one lock: a reader can't pair a width with another generation's height.
#[derive(Clone, Copy)]
struct PublishedSize {
    size: WindowSize,
    generation: u32,
}

pub(crate) struct ProxyShared {
    /// `None` until the host toplevel has been configured — there is no
    /// boot/default to fall back to, so mpv only ever mirrors real geometry.
    window: Mutex<Option<PublishedSize>>,
    // S_mpv records this from `server_id()`; S_app matches it against
    // `client_id()` on client M. Same wire object => the two ids are equal.
    mpv_video_surface_id: AtomicU32,
    /// Set until the proxy thread has placed the video subsurface at the bottom
    /// of the host root's stack. Sticky, so a request raised before the splice
    /// is honored by the splice itself.
    pin_video_pending: AtomicBool,
    app_client_fd: AtomicI32,
    mpv_wake: Mutex<Option<Arc<Notify>>>,
    proxy: OnceLock<Proxy>,
}

impl ProxyShared {
    pub(crate) fn new() -> Self {
        Self {
            window: Mutex::new(None),
            mpv_video_surface_id: AtomicU32::new(0),
            pin_video_pending: AtomicBool::new(false),
            app_client_fd: AtomicI32::new(-1),
            mpv_wake: Mutex::new(None),
            proxy: OnceLock::new(),
        }
    }

    /// Takes the published fd and leaves the slot empty; a second call is
    /// `None`.
    pub(crate) fn take_app_client_fd(&self) -> Option<std::os::fd::OwnedFd> {
        let fd = self.app_client_fd.swap(-1, Ordering::AcqRel);
        // SAFETY: the swap hands this fd to exactly one caller, and nothing
        // else in the process holds it after publication.
        (fd >= 0).then(|| unsafe { std::os::fd::FromRawFd::from_raw_fd(fd) })
    }

    /// Asks the proxy thread to place mpv's video subsurface directly above the
    /// host root; the placement applies on the parent's next commit.
    ///
    /// Order-independent: raised before the splice, the splice's own placement
    /// discharges it; raised after, the proxy thread's next turn does.
    pub(crate) fn pin_video_bottom(&self) {
        self.pin_video_pending.store(true, Ordering::Release);
    }

    /// Claims a pending pin, leaving the flag clear only for the caller that
    /// takes it.
    fn take_pin_video_bottom(&self) -> bool {
        self.pin_video_pending.swap(false, Ordering::AcqRel)
    }

    fn window_size(&self) -> Option<WindowSize> {
        self.window.lock().map(|p| p.size)
    }

    /// The published size, or `None` when nothing newer than `seen` exists.
    fn window_size_since(&self, seen: u32) -> Option<PublishedSize> {
        self.window.lock().filter(|p| p.generation != seen)
    }

    pub(crate) fn set_window_size(&self, size: WindowSize) {
        {
            let mut cur = self.window.lock();
            let generation = cur.map_or(1, |p| p.generation.wrapping_add(1));
            *cur = Some(PublishedSize { size, generation });
        }
        self.wake_mpv_thread();
    }

    fn wake_mpv_thread(&self) {
        // `notify_one` keeps a permit when the thread is mid-turn, so a wake
        // raised then still ends its next wait.
        if let Some(wake) = self.mpv_wake.lock().as_ref() {
            wake.notify_one();
        }
    }

    pub(crate) fn set_proxy(&self, proxy: Proxy) -> Result<&Proxy, ProxyStartError> {
        self.proxy
            .set(proxy)
            .map_err(|_| ProxyStartError::AlreadyStarted)?;
        self.proxy.get().ok_or(ProxyStartError::AlreadyStarted)
    }

    /// Returns the original `WAYLAND_DISPLAY` value before any override, if available.
    pub(crate) fn upstream_display_name(&self) -> Option<&str> {
        self.proxy.get()?.upstream_display_name.as_deref()
    }

    pub(crate) fn stop(&self) -> io::Result<()> {
        self.proxy.get().map_or(Ok(()), Proxy::stop)
    }
}

/// Forwarding sends can't unwind a handler; a failure desyncs a single message
/// but is unrecoverable in place, so surface it through our infra and continue.
fn log_send(op: &str, res: Result<(), wl_proxy::object::ObjectError>) {
    if let Err(e) = res {
        tracing::warn!(target: "MpvProxy", "{op}: {}", Report::new(&e));
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProxyStartError {
    #[error("app thread spawn failed: {0}")]
    Spawn(io::Error),
    #[error("{0}")]
    Startup(String),
    #[error("app thread exited before publishing startup state")]
    Exited,
    #[error("proxy already started")]
    AlreadyStarted,
}

pub async fn start(rt: &'static WlRuntime) -> Result<Proxy, ProxyStartError> {
    // Capture upstream BEFORE the caller overrides WAYLAND_DISPLAY, so S_app
    // connects to the real compositor rather than our own socket.
    let upstream = std::env::var("WAYLAND_DISPLAY").ok();
    let upstream_for_thread = upstream.clone();

    let (tx_app, rx_app) = oneshot::channel::<Result<AppStartup, String>>();
    let app_thread = thread::Builder::new()
        .name("proxy-app".into())
        .spawn(move || run_app_state(rt, tx_app, upstream_for_thread))
        .map_err(ProxyStartError::Spawn)?;
    let startup = rx_app
        .await
        .map_err(|_| ProxyStartError::Exited)?
        .map_err(ProxyStartError::Startup)?;
    rt.proxy()
        .app_client_fd
        .store(startup.app_fd.into_raw_fd(), Ordering::Release);
    Ok(Proxy {
        display_name: startup.display_name,
        upstream_display_name: upstream,
        socket_dir: Mutex::new(Some(startup.socket_dir)),
        _app_thread: app_thread,
    })
}

struct NoopClient;
impl ClientHandler for NoopClient {
    fn disconnected(self: Box<Self>) {}
}

struct FracScaleMgrH;
impl WpFractionalScaleManagerV1Handler for FracScaleMgrH {
    fn handle_get_fractional_scale(
        &mut self,
        receiver: &Rc<WpFractionalScaleManagerV1>,
        id: &Rc<WpFractionalScaleV1>,
        surface: &Rc<WlSurface>,
    ) {
        id.set_handler(FracScaleH);
        log_send(
            "wp_fractional_scale_manager_v1.get_fractional_scale",
            receiver.try_send_get_fractional_scale(id, surface),
        );
    }
}

struct FracScaleH;
impl WpFractionalScaleV1Handler for FracScaleH {
    fn handle_preferred_scale(&mut self, receiver: &Rc<WpFractionalScaleV1>, scale: u32) {
        log_send(
            "wp_fractional_scale_v1.preferred_scale",
            receiver.try_send_preferred_scale(scale),
        );
    }
}
