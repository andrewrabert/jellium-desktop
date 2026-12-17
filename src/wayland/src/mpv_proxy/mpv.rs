use std::cell::RefCell;
use std::ffi::{CString, NulError};
use std::io;
use std::mem::size_of;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixListener;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::{self, JoinHandle};

use error_reporter::Report;
use tempfile::TempDir;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::{Notify, oneshot};
use wl_proxy::baseline::Baseline;
use wl_proxy::object::{ConcreteObject, Object, ObjectCoreApi, ObjectRcUtils};
use wl_proxy::protocols::fractional_scale_v1::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1;
use wl_proxy::protocols::viewporter::wp_viewport::{WpViewport, WpViewportHandler};
use wl_proxy::protocols::viewporter::wp_viewporter::{WpViewporter, WpViewporterHandler};
use wl_proxy::protocols::wayland::wl_display::{WlDisplay, WlDisplayHandler};
use wl_proxy::protocols::wayland::wl_keyboard::WlKeyboard;
use wl_proxy::protocols::wayland::wl_output::WlOutput;
use wl_proxy::protocols::wayland::wl_pointer::WlPointer;
use wl_proxy::protocols::wayland::wl_registry::{WlRegistry, WlRegistryHandler};
use wl_proxy::protocols::wayland::wl_seat::{WlSeat, WlSeatHandler};
use wl_proxy::protocols::wayland::wl_surface::WlSurface;
use wl_proxy::protocols::wayland::wl_touch::WlTouch;
use wl_proxy::protocols::xdg_shell::xdg_surface::{XdgSurface, XdgSurfaceHandler};
use wl_proxy::protocols::xdg_shell::xdg_toplevel::{
    XdgToplevel, XdgToplevelHandler, XdgToplevelState,
};
use wl_proxy::protocols::xdg_shell::xdg_wm_base::{XdgWmBase, XdgWmBaseHandler};
use wl_proxy::state::{State, StateError};

use crate::runtime::WlRuntime;
use crate::window_state::WindowSize;

use super::socket::ProxySocket;
use super::{FracScaleMgrH, NoopClient, Relay, RelayError};

pub(super) struct MpvStartup {
    pub(super) display_name: CString,
    pub(super) socket_dir: TempDir,
}

#[derive(Debug, thiserror::Error)]
pub enum MpvWorkerError {
    #[error("mpv thread spawn: {0}")]
    Spawn(#[source] io::Error),
    #[error("mpv thread panicked")]
    Panicked,
    #[error("mpv thread exited before publishing startup state")]
    StartupUnpublished,
    #[error("S_mpv build: {0}")]
    Build(String),
    #[error("S_mpv socket: {0}")]
    Socket(#[source] io::Error),
    #[error("display name: {0}")]
    DisplayName(#[source] NulError),
    #[error("S_mpv event loop: {0}")]
    EventLoop(#[source] io::Error),
    #[error("S_mpv {name} source: {source}")]
    Source {
        name: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("S_mpv accept: {0}")]
    Accept(#[source] io::Error),
    #[error("S_mpv add client: {0}")]
    AddClient(String),
    #[error("S_mpv before_poll: {0}")]
    BeforePoll(String),
    #[error("S_mpv dispatch: {0}")]
    Dispatch(String),
    #[error(transparent)]
    Relay(#[from] RelayError),
}

/// `StateError` is not `Send`, so it crosses the thread boundary as its report.
fn render(e: StateError) -> String {
    Report::new(e).to_string()
}

pub(super) struct MpvWorker {
    thread: Option<JoinHandle<Result<(), MpvWorkerError>>>,
    ended: oneshot::Receiver<()>,
}

impl MpvWorker {
    pub(super) async fn spawn(
        rt: &'static WlRuntime,
        bridge: OwnedFd,
    ) -> Result<(Self, MpvStartup), MpvWorkerError> {
        let (tx, rx) = oneshot::channel::<MpvStartup>();
        let (running, ended) = oneshot::channel::<()>();
        let thread = thread::Builder::new()
            .name("proxy-mpv".into())
            .spawn(move || {
                let _running = running;
                run_mpv_state(rt, tx, bridge)
            })
            .map_err(MpvWorkerError::Spawn)?;
        let mut worker = Self {
            thread: Some(thread),
            ended,
        };
        // A closed channel means the worker returned early; its result says why.
        match rx.await {
            Ok(startup) => Ok((worker, startup)),
            Err(_) => Err(worker
                .join()
                .err()
                .unwrap_or(MpvWorkerError::StartupUnpublished)),
        }
    }

    pub(super) async fn ended(&mut self) -> Result<(), MpvWorkerError> {
        if self.thread.is_none() {
            return std::future::pending().await;
        }
        let _ = (&mut self.ended).await;
        self.join()
    }

    pub(super) fn join(&mut self) -> Result<(), MpvWorkerError> {
        match self.thread.take() {
            Some(thread) => thread.join().map_err(|_| MpvWorkerError::Panicked)?,
            None => Ok(()),
        }
    }
}

struct MpvShell {
    configurator: Option<MpvConfigurator>,
    serial: u32,
}

/// mpv's xdg objects, present only once mpv has created its toplevel. Holding
/// both together makes "emit a configure without a toplevel" unrepresentable:
/// a configure can only be sent through an `MpvConfigurator`, which exists only
/// after `get_toplevel`.
#[derive(Clone)]
struct MpvConfigurator {
    toplevel: Rc<XdgToplevel>,
    xdg_surface: Rc<XdgSurface>,
}

impl MpvConfigurator {
    fn configure(&self, relay: &Relay, size: WindowSize, serial: u32, states: &[u8]) {
        relay.sent(
            "synth toplevel configure",
            self.toplevel.try_send_configure(size.w(), size.h(), states),
        );
        relay.sent(
            "synth xdg_surface configure",
            self.xdg_surface.try_send_configure(serial),
        );
    }
}

impl MpvShell {
    const fn new() -> Self {
        Self {
            configurator: None,
            serial: 0,
        }
    }

    const fn next_serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1);
        self.serial
    }
}

#[derive(Clone)]
struct MpvCtx {
    rt: &'static WlRuntime,
    shell: Rc<RefCell<MpvShell>>,
    relay: Relay,
}

impl MpvCtx {
    fn new(rt: &'static WlRuntime) -> Self {
        Self {
            rt,
            shell: Rc::new(RefCell::new(MpvShell::new())),
            relay: Relay::default(),
        }
    }

    fn with_shell<R>(&self, f: impl FnOnce(&mut MpvShell) -> R) -> R {
        f(&mut self.shell.borrow_mut())
    }
}

fn run_mpv_state(
    rt: &'static WlRuntime,
    tx: oneshot::Sender<MpvStartup>,
    bridge: OwnedFd,
) -> Result<(), MpvWorkerError> {
    let state = State::builder(Baseline::ALL_OF_THEM)
        .with_log_prefix("jfn-mpv")
        .with_server_fd(&Rc::new(bridge))
        .build()
        .map_err(|e| MpvWorkerError::Build(render(e)))?;
    let socket = ProxySocket::bind().map_err(MpvWorkerError::Socket)?;
    let display_name =
        CString::new(socket.path().as_os_str().as_bytes()).map_err(MpvWorkerError::DisplayName)?;
    let ProxySocket {
        listener,
        dir: socket_dir,
    } = socket;
    let ctx = MpvCtx::new(rt);

    // The loop is this thread's alone: a private current-thread runtime whose
    // only driver is fd readiness.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .map_err(MpvWorkerError::EventLoop)?;
    // Declared after the runtime, so both registrations drop before it.
    let (poll, listener) = {
        let _context = runtime.enter();
        // SAFETY: the registration holds a share of the epoll fd's `Rc`, so
        // the fd stays open, and the same one, until the registration drops.
        let poll =
            unsafe { AsyncFd::register_with_interest(state.poll_fd().clone(), Interest::READABLE) }
                .map_err(|e| MpvWorkerError::Source {
                    name: "poll",
                    source: e.into(),
                })?;
        // SAFETY: the registration owns the listener, so its fd stays open,
        // and the same one, until the registration drops.
        let listener = unsafe { AsyncFd::register_with_interest(listener, Interest::READABLE) }
            .map_err(|e| MpvWorkerError::Source {
                name: "listener",
                source: e.into(),
            })?;
        (poll, listener)
    };

    let wake = Arc::new(Notify::new());
    *rt.proxy().mpv_wake.lock() = Some(Arc::clone(&wake));
    let _wake_guard = WakeGuard(rt);

    let startup = MpvStartup {
        display_name,
        socket_dir,
    };
    tx.send(startup)
        .map_err(|_| MpvWorkerError::StartupUnpublished)?;

    let mut mpv = MpvLoop {
        state,
        ctx,
        seen_gen: 0,
        stopped: false,
        failure: None,
    };
    runtime.block_on(mpv.run(&wake, &poll, &listener))?;
    mpv.failure.map_or(Ok(()), Err)
}

struct MpvLoop {
    state: Rc<State>,
    ctx: MpvCtx,
    seen_gen: u32,
    /// Set once the loop must end; it ends after the settle that follows.
    stopped: bool,
    /// The first failure that stopped the loop. The turn it happened in still
    /// settles, so it is carried out of `run` here instead of returned in place.
    failure: Option<MpvWorkerError>,
}

impl MpvLoop {
    /// Runs until the state is destroyed or a turn fails. `Err` is a failed
    /// wait; a failed turn is left in [`Self::failure`].
    async fn run(
        &mut self,
        wake: &Notify,
        poll: &AsyncFd<Rc<OwnedFd>>,
        listener: &AsyncFd<UnixListener>,
    ) -> Result<(), MpvWorkerError> {
        // Settle before the first wait too, or a size published before the
        // loop started would wait for the first event.
        self.settle();
        while !self.stopped {
            tokio::select! {
                () = wake.notified() => {}
                ready = poll.readable() => {
                    let mut ready = ready.map_err(MpvWorkerError::EventLoop)?;
                    let dispatched = self.dispatch_available();
                    // Readiness stays set until a dispatch finds nothing to
                    // do, so work left behind is dispatched on the next turn.
                    if matches!(dispatched, Ok(false)) {
                        ready.clear_ready();
                    }
                    self.stop_on_failure(dispatched.map(drop));
                }
                ready = listener.readable() => {
                    let mut ready = ready.map_err(MpvWorkerError::EventLoop)?;
                    let accepted = self.accept_clients(listener.get_ref());
                    // `Ok` means `accept` reported `WouldBlock`.
                    if accepted.is_ok() {
                        ready.clear_ready();
                    }
                    self.stop_on_failure(accepted);
                }
            }
            self.settle();
        }
        Ok(())
    }

    fn stop_on_failure(&mut self, result: Result<(), MpvWorkerError>) {
        if let Err(e) = result {
            self.failure.get_or_insert(e);
            self.stopped = true;
        }
    }

    fn settle(&mut self) {
        // A size raised before the wake was published is never notified.
        apply_window_size_mpv(&self.ctx, &mut self.seen_gen);
        let relayed = self.ctx.relay.intact().map_err(MpvWorkerError::from);
        self.stop_on_failure(relayed);
        let prepared = self
            .state
            .before_poll()
            .map_err(|e| MpvWorkerError::BeforePoll(render(e)));
        self.stop_on_failure(prepared);
        if !self.state.is_not_destroyed() {
            self.stopped = true;
        }
    }

    fn accept_clients(&self, listener: &UnixListener) -> Result<(), MpvWorkerError> {
        loop {
            let stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(MpvWorkerError::Accept(e)),
            };
            // `add_client` does not invoke `StateHandler::new_client`.
            let client = self
                .state
                .add_client(&Rc::new(OwnedFd::from(stream)))
                .map_err(|e| MpvWorkerError::AddClient(render(e)))?;
            client.set_handler(NoopClient);
            client.display().set_handler(MpvDisplayH {
                ctx: self.ctx.clone(),
            });
        }
    }

    /// Whether the dispatch did any work.
    fn dispatch_available(&self) -> Result<bool, MpvWorkerError> {
        self.state
            .dispatch_available()
            .map_err(|e| MpvWorkerError::Dispatch(render(e)))
    }
}

fn apply_window_size_mpv(ctx: &MpvCtx, seen_gen: &mut u32) {
    let Some(published) = ctx.rt.proxy().window_size_since(*seen_gen) else {
        return;
    };
    // Advance the marker only once a configure is actually emitted; before mpv's
    // toplevel exists this defers (retried each tick), it never guesses.
    if emit_mpv_configure(ctx, published.size) {
        *seen_gen = published.generation;
    }
}

/// MAXIMIZED puts mpv in `locked_size`, so mpv holds the size we hand it instead
/// of re-deriving its geometry from the video.
const LOCKED_STATES: [u8; size_of::<u32>()] = XdgToplevelState::MAXIMIZED.0.to_ne_bytes();

fn emit_mpv_configure(ctx: &MpvCtx, size: WindowSize) -> bool {
    let emit = ctx.with_shell(|sh| {
        let cfg = sh
            .configurator
            .clone()
            .filter(|cfg| cfg.toplevel.client().is_some() && cfg.xdg_surface.client().is_some())?;
        Some((cfg, sh.next_serial()))
    });
    match emit {
        Some((cfg, serial)) => {
            cfg.configure(&ctx.relay, size, serial, &LOCKED_STATES);
            true
        }
        None => false,
    }
}

struct MpvDisplayH {
    ctx: MpvCtx,
}
impl WlDisplayHandler for MpvDisplayH {
    fn handle_get_registry(&mut self, receiver: &Rc<WlDisplay>, registry: &Rc<WlRegistry>) {
        registry.set_handler(MpvRegistryH {
            ctx: self.ctx.clone(),
        });
        self.ctx.relay.sent(
            "wl_display.get_registry",
            receiver.try_send_get_registry(registry),
        );
    }
}

struct MpvRegistryH {
    ctx: MpvCtx,
}
impl WlRegistryHandler for MpvRegistryH {
    fn handle_bind(&mut self, receiver: &Rc<WlRegistry>, name: u32, id: Rc<dyn Object>) {
        match id.interface() {
            XdgWmBase::INTERFACE => {
                id.downcast::<XdgWmBase>().set_handler(MpvWmBaseH {
                    ctx: self.ctx.clone(),
                });
            }
            WpFractionalScaleManagerV1::INTERFACE => {
                id.downcast::<WpFractionalScaleManagerV1>()
                    .set_handler(FracScaleMgrH {
                        relay: self.ctx.relay.clone(),
                    });
            }
            WlSeat::INTERFACE => {
                id.downcast::<WlSeat>().set_handler(BlockSeatH);
            }
            WpViewporter::INTERFACE => {
                id.downcast::<WpViewporter>()
                    .set_handler(ClientViewporterH {
                        relay: self.ctx.relay.clone(),
                    });
            }
            _ => {}
        }
        self.ctx
            .relay
            .sent("wl_registry.bind", receiver.try_send_bind(name, id));
    }
}

struct ClientViewporterH {
    relay: Relay,
}
impl WpViewporterHandler for ClientViewporterH {
    fn handle_get_viewport(
        &mut self,
        receiver: &Rc<WpViewporter>,
        id: &Rc<WpViewport>,
        surface: &Rc<WlSurface>,
    ) {
        id.set_handler(ClientViewportH {
            relay: self.relay.clone(),
        });
        self.relay.sent(
            "wp_viewporter.get_viewport",
            receiver.try_send_get_viewport(id, surface),
        );
    }
}

/// The `wp_viewport.set_destination` arguments that unset the destination.
const UNSET_DESTINATION: (i32, i32) = (-1, -1);

struct ClientViewportH {
    relay: Relay,
}
impl WpViewportHandler for ClientViewportH {
    fn handle_set_destination(&mut self, receiver: &Rc<WpViewport>, width: i32, height: i32) {
        // Virtualizing mpv's shell means it can size a viewport before it has a
        // real geometry, emitting a transient set_destination(0,0) — an instant
        // protocol error that would kill the shared connection. Drop non-positive
        // destinations; mpv re-sizes once it has
        // geometry from our synthesized configure.
        if (width, height) != UNSET_DESTINATION && (width <= 0 || height <= 0) {
            return;
        }
        // Forward mpv's own destination rect unchanged: mpv is pinned to our
        // window size by the locked-state configure and letterboxes internally,
        // so overriding this rect with the window size stretches the video.
        self.relay.sent(
            "wp_viewport.set_destination",
            receiver.try_send_set_destination(width, height),
        );
    }
}

struct BlockSeatH;
impl WlSeatHandler for BlockSeatH {
    fn handle_get_pointer(&mut self, _slf: &Rc<WlSeat>, id: &Rc<WlPointer>) {
        id.set_forward_to_server(false);
    }
    fn handle_get_keyboard(&mut self, _slf: &Rc<WlSeat>, id: &Rc<WlKeyboard>) {
        id.set_forward_to_server(false);
    }
    fn handle_get_touch(&mut self, _slf: &Rc<WlSeat>, id: &Rc<WlTouch>) {
        id.set_forward_to_server(false);
    }
}

struct MpvWmBaseH {
    ctx: MpvCtx,
}
impl XdgWmBaseHandler for MpvWmBaseH {
    fn handle_get_xdg_surface(
        &mut self,
        _slf: &Rc<XdgWmBase>,
        id: &Rc<XdgSurface>,
        surface: &Rc<WlSurface>,
    ) {
        match surface.server_id() {
            Some(sid) => self
                .ctx
                .rt
                .proxy()
                .mpv_video_surface_id
                .store(sid, Ordering::Release),
            None => self.ctx.relay.fail(RelayError::UnnumberedSurface),
        }
        tracing::info!(
            target: "MpvProxy",
            "get_xdg_surface: demoting mpv surface server_id={:?}",
            surface.server_id()
        );
        // mpv's surface must stay role-free upstream so we can give it the
        // subsurface role; never forward get_xdg_surface.
        id.set_forward_to_server(false);
        id.set_handler(MpvSurfaceH {
            ctx: self.ctx.clone(),
        });
    }
}

struct MpvSurfaceH {
    ctx: MpvCtx,
}
impl XdgSurfaceHandler for MpvSurfaceH {
    fn handle_get_toplevel(&mut self, receiver: &Rc<XdgSurface>, id: &Rc<XdgToplevel>) {
        id.set_forward_to_server(false);
        id.set_handler(MpvToplevelH {
            ctx: self.ctx.clone(),
        });
        self.ctx.with_shell(|sh| {
            sh.configurator = Some(MpvConfigurator {
                toplevel: id.clone(),
                xdg_surface: receiver.clone(),
            });
        });
        // Configure now if the window size is already known (mpv connected after
        // the host was configured — the common case); otherwise the size feed
        // emits once the host publishes. mpv only ever receives real geometry.
        if let Some(size) = self.ctx.rt.proxy().window_size() {
            emit_mpv_configure(&self.ctx, size);
        }
    }
}

/// mpv blocks waiting for a configure in reply to its state-change request (e.g.
/// `unset_maximized` from `VOCTRL_SET_UNFS_WINDOW_SIZE`). We never honor the request
/// — the host owns geometry — but must answer it, or mpv stalls on the dropped
/// message.
fn reassert_mpv_state(ctx: &MpvCtx) {
    if let Some(size) = ctx.rt.proxy().window_size() {
        emit_mpv_configure(ctx, size);
    }
}

struct MpvToplevelH {
    ctx: MpvCtx,
}
impl XdgToplevelHandler for MpvToplevelH {
    fn handle_set_maximized(&mut self, _slf: &Rc<XdgToplevel>) {
        reassert_mpv_state(&self.ctx);
    }
    fn handle_unset_maximized(&mut self, _slf: &Rc<XdgToplevel>) {
        reassert_mpv_state(&self.ctx);
    }
    fn handle_set_fullscreen(&mut self, _slf: &Rc<XdgToplevel>, _output: Option<&Rc<WlOutput>>) {
        reassert_mpv_state(&self.ctx);
    }
    fn handle_unset_fullscreen(&mut self, _slf: &Rc<XdgToplevel>) {
        reassert_mpv_state(&self.ctx);
    }
}

/// Clears the published mpv wake handle when the mpv state loop exits.
struct WakeGuard(&'static WlRuntime);

impl Drop for WakeGuard {
    fn drop(&mut self) {
        self.0.proxy().mpv_wake.lock().take();
    }
}
