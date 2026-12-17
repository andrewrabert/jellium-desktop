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

use std::cell::RefCell;
use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::OwnedFd;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread;

use error_reporter::Report;
use jfn_platform_abi::PlatformError;
use parking_lot::Mutex;
use tempfile::TempDir;
use tokio::sync::{Notify, oneshot};
use wl_proxy::client::ClientHandler;
use wl_proxy::object::{ObjectCoreApi, ObjectError};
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
use self::mpv::MpvWorkerError;

pub struct Proxy {
    display_name: CString,
    /// The original `WAYLAND_DISPLAY` value before any override.
    /// We need this if we want to interact with the upstream compositor directly.
    upstream_display_name: Option<String>,
    /// Holds the socket's name on the filesystem until `stop`.
    socket_dir: Mutex<Option<TempDir>>,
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

pub struct ProxyShared {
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
    /// The app's connection to the proxy, until the app connects with it.
    app_client_fd: Mutex<Option<OwnedFd>>,
    mpv_wake: Mutex<Option<Arc<Notify>>>,
    proxy: OnceLock<Proxy>,
}

impl ProxyShared {
    pub(crate) const fn new() -> Self {
        Self {
            window: Mutex::new(None),
            mpv_video_surface_id: AtomicU32::new(0),
            pin_video_pending: AtomicBool::new(false),
            app_client_fd: Mutex::new(None),
            mpv_wake: Mutex::new(None),
            proxy: OnceLock::new(),
        }
    }

    pub(crate) fn take_app_client_fd(&self) -> Option<OwnedFd> {
        self.app_client_fd.lock().take()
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

#[derive(Debug, thiserror::Error)]
pub enum RelayError {
    #[error("{message}: {report}")]
    Send {
        message: &'static str,
        report: String,
    },
    #[error("the compositor lacks one of wl_compositor, wl_subcompositor and xdg_wm_base")]
    MissingGlobals,
    #[error("mpv's surface has no id on the app's connection")]
    UnnumberedSurface,
}

#[derive(Clone, Default)]
struct Relay(Rc<RefCell<Option<RelayError>>>);

impl Relay {
    fn sent(&self, message: &'static str, sent: Result<(), ObjectError>) {
        if let Err(e) = sent {
            self.fail(RelayError::Send {
                message,
                report: Report::new(e).to_string(),
            });
        }
    }

    fn fail(&self, error: RelayError) {
        self.0.borrow_mut().get_or_insert(error);
    }

    fn intact(&self) -> Result<(), RelayError> {
        self.0.borrow_mut().take().map_or(Ok(()), Err)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    #[error("S_app {step}: {report}")]
    State { step: &'static str, report: String },
    #[error("S_app event loop: {0}")]
    EventLoop(#[source] io::Error),
    #[error("S_app mpv bridge: {0}")]
    Bridge(#[source] io::Error),
    #[error("S_app startup state has no receiver")]
    StartupUnreceived,
    #[error(transparent)]
    Relay(#[from] RelayError),
    #[error(transparent)]
    Mpv(#[from] MpvWorkerError),
    #[error("{relay}; {mpv}")]
    RelayAndMpv {
        relay: Box<Self>,
        mpv: MpvWorkerError,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum ProxyStartError {
    #[error("app thread spawn failed: {0}")]
    Spawn(io::Error),
    #[error(transparent)]
    App(ProxyError),
    #[error("app thread exited before publishing startup state")]
    Exited,
    #[error("WAYLAND_DISPLAY is not Unicode: {}", .0.display())]
    DisplayName(std::ffi::OsString),
    #[error("proxy already started")]
    AlreadyStarted,
}

/// A proxy that fails once it has started ends the app through its shutdown.
pub async fn start(rt: &'static WlRuntime) -> Result<Proxy, ProxyStartError> {
    // Capture upstream BEFORE the caller overrides WAYLAND_DISPLAY, so S_app
    // connects to the real compositor rather than our own socket.
    let upstream = match std::env::var("WAYLAND_DISPLAY") {
        Ok(name) => Some(name),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(name)) => {
            return Err(ProxyStartError::DisplayName(name));
        }
    };
    let upstream_for_thread = upstream.clone();

    let (tx_app, rx_app) = oneshot::channel::<AppStartup>();
    let (tx_ended, mut rx_ended) = oneshot::channel();
    thread::Builder::new()
        .name("proxy-app".into())
        .spawn(move || {
            let ended = run_app_state(rt, tx_app, upstream_for_thread);
            // `start` no longer listens once the proxy has started.
            if let Err(Err(error)) = tx_ended.send(ended) {
                rt.playback()
                    .shutdown()
                    .fail(PlatformError::new("mpv proxy", error));
            }
        })
        .map_err(ProxyStartError::Spawn)?;
    let Ok(startup) = rx_app.await else {
        return Err(match rx_ended.await {
            Ok(Err(e)) => ProxyStartError::App(e),
            Ok(Ok(())) | Err(_) => ProxyStartError::Exited,
        });
    };
    rx_ended.close();
    match rx_ended.try_recv() {
        Ok(Err(e)) => return Err(ProxyStartError::App(e)),
        Ok(Ok(())) => return Err(ProxyStartError::Exited),
        Err(_) => {}
    }
    *rt.proxy().app_client_fd.lock() = Some(startup.app_fd);
    Ok(Proxy {
        display_name: startup.display_name,
        upstream_display_name: upstream,
        socket_dir: Mutex::new(Some(startup.socket_dir)),
    })
}

struct NoopClient;
impl ClientHandler for NoopClient {
    fn disconnected(self: Box<Self>) {}
}

struct FracScaleMgrH {
    relay: Relay,
}
impl WpFractionalScaleManagerV1Handler for FracScaleMgrH {
    fn handle_get_fractional_scale(
        &mut self,
        receiver: &Rc<WpFractionalScaleManagerV1>,
        id: &Rc<WpFractionalScaleV1>,
        surface: &Rc<WlSurface>,
    ) {
        id.set_handler(FracScaleH {
            relay: self.relay.clone(),
        });
        self.relay.sent(
            "wp_fractional_scale_manager_v1.get_fractional_scale",
            receiver.try_send_get_fractional_scale(id, surface),
        );
    }
}

struct FracScaleH {
    relay: Relay,
}
impl WpFractionalScaleV1Handler for FracScaleH {
    fn handle_preferred_scale(&mut self, receiver: &Rc<WpFractionalScaleV1>, scale: u32) {
        if receiver.client().is_none() {
            return;
        }
        self.relay.sent(
            "wp_fractional_scale_v1.preferred_scale",
            receiver.try_send_preferred_scale(scale),
        );
    }
}
