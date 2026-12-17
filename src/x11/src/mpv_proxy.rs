//! X11 proxy mpv connects to instead of the real server.
//!
//! It binds a fresh display socket, points mpv's `DISPLAY` at it and forwards
//! every byte and every `SCM_RIGHTS` fd to the real server. mpv's gpu VO and
//! MIT-SHM pass fds over the socket, so the fds must be forwarded too.
//!
//! The app is the sole windowing authority, so the proxy rewrites what mpv
//! sends ([`ReqParser`]):
//! - `ConfigureWindow`/`CirculateWindow` on mpv's embed sub-window become
//!   no-ops, so only the app sizes and stacks it;
//! - the `cursor` value of `ChangeWindowAttributes` and `XFixes`
//!   `HideCursor`/`ShowCursor` are dropped, so the video area inherits the
//!   host cursor;
//! - a root-parented `CreateWindow` gets `override_redirect`, and
//!   `SetInputFocus`, a root-parented `ConfigureWindow` and `_NET_WM_STATE`
//!   traffic become no-ops. mpv runs embedded, so none of these normally fire.
//!
//! Toward mpv ([`EventFramer`]), a video-host `ConfigureNotify` is dropped when
//! its size differs from the geometry the app last published
//! ([`SharedEmbed::publish_host_geometry`]).

use std::borrow::Cow;
use std::ffi::OsString;
use std::io::{self, IoSlice, IoSliceMut, Write};
use std::net::TcpStream;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::thread;

use nix::errno::Errno;
use nix::sys::socket::{
    ControlMessage, ControlMessageOwned, MsgFlags, Shutdown as Closing, recvmsg, send, sendmsg,
    shutdown,
};
use parking_lot::Mutex;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use x11rb::connection::Connection as _;
use x11rb::errors::ConnectError;
use x11rb::reexports::x11rb_protocol::errors::{DisplayParsingError, ParseError};
use x11rb::reexports::x11rb_protocol::parse_display::{
    ConnectAddress, ParsedDisplay, parse_display,
};
use x11rb::reexports::x11rb_protocol::protocol::xfixes::{
    HIDE_CURSOR_REQUEST, SHOW_CURSOR_REQUEST,
};
use x11rb::reexports::x11rb_protocol::protocol::xproto::{
    Atom, CHANGE_PROPERTY_REQUEST, CHANGE_WINDOW_ATTRIBUTES_REQUEST, CIRCULATE_WINDOW_REQUEST,
    CLIENT_MESSAGE_EVENT, CONFIGURE_NOTIFY_EVENT, CONFIGURE_WINDOW_REQUEST, CREATE_WINDOW_REQUEST,
    ChangePropertyRequest, ChangeWindowAttributesRequest, ConfigureNotifyEvent,
    ConfigureWindowRequest, CreateWindowRequest, GE_GENERIC_EVENT, NO_OPERATION_REQUEST,
    SEND_EVENT_REQUEST, SET_INPUT_FOCUS_REQUEST, SendEventRequest, SetupRequest, Window,
};
use x11rb::reexports::x11rb_protocol::x11_utils::{
    BigRequests, RequestHeader, TryParse, parse_request_header,
};
use x11rb::reexports::x11rb_protocol::xauth::{Family, get_auth};

use jfn_platform_abi::DetachError;
use jfn_playback::Shutdown;

/// The kernel caps `SCM_RIGHTS` at this many fds per message; a cmsg buffer
/// sized for it can never truncate fds.
const MAX_FDS_PER_MSG: usize = 253;
const CHUNK: usize = 64 * 1024;
/// `FamilyLocal` in the `.Xauthority` on-wire format (a `u16`, unlike the
/// core-protocol `Family` which is a `u8`).
const FAMILY_LOCAL: u16 = 256;

#[derive(Clone)]
enum UpstreamAddr {
    Abstract(u16),
    Path(String),
    Tcp(String, u16),
}

/// Which server `DISPLAY`/`XAUTHORITY` currently point at. The proxy repoints
/// the environment to itself only for mpv's connect; app connections made in
/// [`DisplayEpoch::Proxy`] go through [`RealDisplay`] since they'd otherwise
/// route through the proxy.
///
/// [`RealDisplay`]: crate::x11_state::RealDisplay
enum DisplayEpoch {
    /// Repointed to the proxy; mpv connects here. Holds what the variables
    /// named before.
    Proxy {
        display: Option<String>,
        xauthority: Option<OsString>,
    },
    /// Restored to the real server after mpv has connected.
    RealRestored,
}

/// The running proxy. Sockets, temp files, and the accept task are cleaned up
/// by [`MpvProxy::stop`]. The `DISPLAY`/`XAUTHORITY` restore happens mid-life,
/// once mpv has connected, via [`MpvProxy::restore_real_display`].
pub struct MpvProxy {
    /// The accept loop, a task on the shared runtime; [`Self::stop`] awaits it.
    acceptor: tokio::task::JoinHandle<Result<(), RelayError>>,
    /// Ends the accept loop. A notification sent before the loop waits is
    /// kept as a permit, so a stop is never lost.
    stop: Arc<Notify>,
    /// Filesystem socket to unlink (dropping the listener does not).
    fs_socket_path: PathBuf,
    xauth_temp: Option<PathBuf>,
    epoch: DisplayEpoch,
}

/// The window mpv embeds into, as the app created it.
pub struct EmbedContext {
    pub video_host: Window,
    pub net_wm_state: Atom,
    pub xfixes_opcode: Option<u8>,
    /// The video host size (width, height) the app last committed; the event
    /// framer forwards only `ConfigureNotify` matching it.
    pub published: (u16, u16),
}

/// What the app and every relayed mpv connection share about the embedding.
pub struct SharedEmbed {
    ctx: Mutex<Option<EmbedContext>>,
    /// mpv's embed sub-window, once its `CreateWindow` has passed.
    embed_window: Mutex<Option<Window>>,
}

impl SharedEmbed {
    pub const fn new() -> Self {
        Self {
            ctx: Mutex::new(None),
            embed_window: Mutex::new(None),
        }
    }

    /// Hand the proxy the app's windowing context. Must run before mpv connects
    /// (i.e. before mpv init).
    pub fn set_context(&self, context: EmbedContext) {
        *self.ctx.lock() = Some(context);
    }

    /// Publish the video host size the app is about to commit. Must be called
    /// before the `ConfigureWindow` that applies it reaches the server, so the
    /// resulting `ConfigureNotify` is never mistaken for a stale one and dropped.
    pub fn publish_host_geometry(&self, width: u16, height: u16) {
        if let Some(ctx) = self.ctx.lock().as_mut() {
            ctx.published = (width, height);
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    #[error("cannot parse DISPLAY: {0}")]
    Display(#[from] DisplayParsingError),
    #[error("cannot query X server roots: {0}")]
    Roots(#[from] ConnectError),
    #[error("no free X11 display socket")]
    NoFreeSocket,
    #[error("X11 display socket: {0}")]
    Socket(#[source] io::Error),
    #[error("X authority: {0}")]
    Authority(#[source] io::Error),
}

#[derive(Debug, thiserror::Error)]
enum RelayError {
    #[error("accepting a connection: {0}")]
    Accept(#[source] io::Error),
    #[error("connecting to the X server: {0}")]
    Upstream(#[source] io::Error),
    #[error("client connection: {0}")]
    Client(#[source] io::Error),
    #[error("X server connection: {0}")]
    Server(#[source] io::Error),
    #[error("the X server closed the connection")]
    ServerClosed,
    #[error("closing a relayed connection: {0}")]
    Close(#[source] Errno),
    #[error("the request relay panicked")]
    Panicked,
    #[error("the client's byte order is not this machine's")]
    ByteOrder,
    #[error("the X server's setup reply has the unknown status {0}")]
    SetupStatus(u8),
    #[error("X11 stream: {0}")]
    Stream(#[from] ParseError),
    #[error("an X11 message of {0} words is longer than any the protocol carries")]
    Oversized(u32),
}

/// What every relayed connection needs to know.
struct Relay {
    upstream: Vec<UpstreamAddr>,
    /// Root windows of the real server, one per screen.
    roots: Arc<[Window]>,
    embed: Arc<SharedEmbed>,
}

impl MpvProxy {
    /// Start the proxy and repoint `DISPLAY`/`XAUTHORITY` at it. Leaves the
    /// environment untouched if it cannot bind or resolve the upstream server.
    /// The accept loop runs as a task on `rt`, the shared runtime; its failure
    /// requests the shutdown.
    ///
    /// Repointing `DISPLAY` must come *after* the app has created its Vulkan
    /// instance on the real server; otherwise NVIDIA's ICD lazy global init
    /// routes its internal `XOpenDisplay` through the proxy and races mpv's VO
    /// thread.
    pub fn start(
        rt: &tokio::runtime::Handle,
        embed: Arc<SharedEmbed>,
        shutdown: Shutdown,
    ) -> Result<Self, ProxyError> {
        let display = std::env::var("DISPLAY").ok();
        let parsed = parse_display(None)?;
        let upstream = upstream_addresses(&parsed);

        // Root window IDs of the real server, one per screen: the request parser
        // classifies a CreateWindow as an mpv top-level by parent ∈ roots (mpv
        // normally embeds into the app's video host and never hits this).
        let (conn, _) = x11rb::rust_connection::RustConnection::connect(None)?;
        let roots: Arc<[Window]> = conn.setup().roots.iter().map(|s| s.root).collect();

        let bound = bind_listeners()?;

        let stop = Arc::new(Notify::new());
        let stop_source = Arc::clone(&stop);

        let relay = Arc::new(Relay {
            upstream,
            roots,
            embed,
        });

        let xauthority = std::env::var_os("XAUTHORITY");
        let xauth_temp =
            provision_auth(parsed.display, bound.number).map_err(ProxyError::Authority)?;

        let BoundListeners {
            abstract_l,
            fs_l,
            fs_path,
            number,
        } = bound;
        let acceptor = rt.spawn(async move {
            run_acceptor(abstract_l, fs_l, stop_source, relay)
                .await
                .inspect_err(|_| shutdown.request())
        });

        let new_display = if parsed.screen == 0 {
            format!(":{number}")
        } else {
            format!(":{number}.{}", parsed.screen)
        };
        unsafe { std::env::set_var("DISPLAY", &new_display) };
        if let Some(p) = &xauth_temp {
            unsafe { std::env::set_var("XAUTHORITY", p) };
        }

        tracing::info!(target: "Main", "x11 proxy listening on {new_display}");
        Ok(Self {
            acceptor,
            stop,
            fs_socket_path: fs_path,
            xauth_temp,
            epoch: DisplayEpoch::Proxy {
                display,
                xauthority,
            },
        })
    }

    /// Put `DISPLAY`/`XAUTHORITY` back to the real server so the app's own
    /// connections bypass the proxy. Must not run until mpv has connected (i.e.
    /// after `mpv_initialize`); idempotent.
    pub fn restore_real_display(&mut self) {
        let DisplayEpoch::Proxy {
            display,
            xauthority,
        } = std::mem::replace(&mut self.epoch, DisplayEpoch::RealRestored)
        else {
            return;
        };
        match display {
            Some(d) => unsafe { std::env::set_var("DISPLAY", d) },
            None => unsafe { std::env::remove_var("DISPLAY") },
        }
        match xauthority {
            Some(x) => unsafe { std::env::set_var("XAUTHORITY", x) },
            None if self.xauth_temp.is_some() => unsafe { std::env::remove_var("XAUTHORITY") },
            None => {}
        }
    }

    /// Ends the accept loop and removes the proxy's files.
    pub async fn stop(self) -> Result<(), DetachError> {
        self.stop.notify_one();
        let acceptor = match self.acceptor.await {
            Ok(ended) => ended.map_err(|e| DetachError::new("X11 proxy", e)),
            Err(e) => Err(DetachError::new("X11 proxy", e)),
        };
        let removed = std::iter::once(self.fs_socket_path)
            .chain(self.xauth_temp)
            .map(|path| {
                std::fs::remove_file(path)
                    .map_err(|e| DetachError::new("X11 proxy file removal", e))
            });
        DetachError::first(std::iter::once(acceptor).chain(removed))
    }
}

struct BoundListeners {
    abstract_l: UnixListener,
    fs_l: UnixListener,
    fs_path: PathBuf,
    number: u32,
}

/// Find a display number free on both the abstract and filesystem X sockets and
/// bind both, so libxcb (abstract-first on Linux) and legacy path clients agree.
fn bind_listeners() -> Result<BoundListeners, ProxyError> {
    for number in 64u32..1024 {
        let name = format!("/tmp/.X11-unix/X{number}");
        let addr = SocketAddr::from_abstract_name(name.as_bytes()).map_err(ProxyError::Socket)?;
        let fs_path = PathBuf::from(&name);
        let bound = UnixListener::bind_addr(&addr)
            .and_then(|abstract_l| Ok((abstract_l, UnixListener::bind(&fs_path)?)));
        let (abstract_l, fs_l) = match bound {
            Ok(listeners) => listeners,
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => continue,
            Err(e) => return Err(ProxyError::Socket(e)),
        };
        return Ok(BoundListeners {
            abstract_l,
            fs_l,
            fs_path,
            number,
        });
    }
    Err(ProxyError::NoFreeSocket)
}

/// The accept task: waits on both listeners and on the stop notification.
/// Nothing in it blocks — each accepted connection is relayed on threads of
/// its own — so it runs on the shared runtime.
async fn run_acceptor(
    abstract_l: UnixListener,
    fs_l: UnixListener,
    stop: Arc<Notify>,
    relay: Arc<Relay>,
) -> Result<(), RelayError> {
    let abstract_l = register_listener(abstract_l).map_err(RelayError::Accept)?;
    let fs_l = register_listener(fs_l).map_err(RelayError::Accept)?;
    let (failures, mut failed): (_, UnboundedReceiver<RelayError>) = unbounded_channel();
    tokio::select! {
        () = stop.notified() => failed.try_recv().map_or(Ok(()), Err),
        Some(e) = failed.recv() => Err(e),
        e = accept_loop(&abstract_l, &relay, &failures) => Err(RelayError::Accept(e)),
        e = accept_loop(&fs_l, &relay, &failures) => Err(RelayError::Accept(e)),
    }
}

/// Registers a listener for read readiness with the calling runtime. The
/// listener is made non-blocking so an `accept` with nothing queued reports
/// `WouldBlock` instead of parking the loop; accepted streams stay blocking.
fn register_listener(listener: UnixListener) -> io::Result<AsyncFd<UnixListener>> {
    listener.set_nonblocking(true)?;
    // SAFETY: the registration owns the listener, so its fd stays open, and
    // the same one, until the registration drops.
    unsafe { AsyncFd::register_with_interest(listener, Interest::READABLE) }
        .map_err(io::Error::from)
}

/// Accepts on one listener for as long as its readiness can be awaited;
/// returns the error that ended it.
async fn accept_loop(
    listener: &AsyncFd<UnixListener>,
    relay: &Arc<Relay>,
    failures: &UnboundedSender<RelayError>,
) -> io::Error {
    loop {
        let mut ready = match listener.readable().await {
            Ok(ready) => ready,
            Err(e) => return e,
        };
        // Readiness is cleared only when the accept queue is empty, so a
        // backlog keeps the listener ready until it has been drained.
        if let Ok(accepted) = ready.try_io(|l| l.get_ref().accept())
            && let Err(e) =
                accepted.and_then(|(stream, _)| relay_connection(stream, relay, failures))
        {
            return e;
        }
    }
}

fn relay_connection(
    stream: UnixStream,
    relay: &Arc<Relay>,
    failures: &UnboundedSender<RelayError>,
) -> io::Result<()> {
    let relay = Arc::clone(relay);
    let failures = failures.clone();
    thread::Builder::new()
        .name("x11-proxy-conn".into())
        .spawn(move || {
            if let Err(error) = handle_conn(stream, &relay)
                && let Err(unowned) = failures.send(error)
            {
                tracing::error!(target: "x11-proxy", "{}", unowned.0);
                std::process::exit(1);
            }
        })?;
    Ok(())
}

fn handle_conn(client: UnixStream, relay: &Relay) -> Result<(), RelayError> {
    let up = connect_upstream(&relay.upstream).map_err(RelayError::Upstream)?;
    let client: OwnedFd = client.into();
    let cf = client.as_raw_fd();
    let uf = up.as_raw_fd();
    let ended = OnceLock::new();
    let close = || {
        for fd in [cf, uf] {
            match shutdown(fd, Closing::Both) {
                Ok(()) | Err(Errno::ENOTCONN) => {}
                Err(e) => return Err(RelayError::Close(e)),
            }
        }
        Ok(())
    };
    let closed = thread::scope(|s| {
        let requests = s.spawn(|| {
            let outcome = pump_requests(cf, uf, relay);
            ended.get_or_init(|| outcome);
            close()
        });
        let outcome = pump_replies(uf, cf, &relay.embed);
        ended.get_or_init(|| outcome);
        let replies = close();
        requests
            .join()
            .map_err(|_panic| RelayError::Panicked)?
            .and(replies)
    });
    ended.into_inner().unwrap_or(Ok(())).and(closed)
}

/// Build the ordered upstream-address candidates from a parsed `DISPLAY`,
/// reusing x11rb's resolution and prepending the Linux abstract socket (which
/// x11rb does not try) for local servers.
fn upstream_addresses(parsed: &ParsedDisplay) -> Vec<UpstreamAddr> {
    let candidates: Vec<ConnectAddress<'_>> = parsed.connect_instruction().collect();
    let mut addrs = Vec::new();
    if candidates
        .iter()
        .any(|c| matches!(c, ConnectAddress::Socket(_)))
    {
        addrs.push(UpstreamAddr::Abstract(parsed.display));
    }
    for c in candidates {
        match c {
            ConnectAddress::Socket(path) => addrs.push(UpstreamAddr::Path(path)),
            ConnectAddress::Hostname(host, port) => {
                addrs.push(UpstreamAddr::Tcp(host.to_string(), port));
            }
            _ => {}
        }
    }
    addrs
}

fn connect_upstream(upstream: &[UpstreamAddr]) -> io::Result<OwnedFd> {
    let mut last = None;
    for addr in upstream {
        let result = match addr {
            UpstreamAddr::Abstract(number) => {
                let name = format!("/tmp/.X11-unix/X{number}");
                SocketAddr::from_abstract_name(name.as_bytes())
                    .and_then(|a| UnixStream::connect_addr(&a))
                    .map(OwnedFd::from)
            }
            UpstreamAddr::Path(path) => UnixStream::connect(path).map(OwnedFd::from),
            UpstreamAddr::Tcp(host, port) => {
                TcpStream::connect((host.as_str(), *port)).and_then(|s| {
                    s.set_nodelay(true)?;
                    Ok(OwnedFd::from(s))
                })
            }
        };
        match result {
            Ok(fd) => return Ok(fd),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no upstream address")))
}

/// Client→server pump: frames the X11 request stream so [`ReqParser`] can
/// rewrite requests. Only whole requests are forwarded; a request split
/// across reads (and any fds it carries) is held until complete.
fn pump_requests(from: RawFd, to: RawFd, relay: &Relay) -> Result<(), RelayError> {
    let mut buf = vec![0u8; CHUNK];
    let mut cmsg = nix::cmsg_space!([RawFd; MAX_FDS_PER_MSG]);
    let mut parser = ReqParser::new(Arc::clone(&relay.roots), &relay.embed);
    let mut held: Vec<u8> = Vec::new();
    let mut held_fds: Vec<OwnedFd> = Vec::new();
    let mut out: Vec<u8> = Vec::new();
    loop {
        match recv_with_fds(from, &mut buf, &mut cmsg) {
            Ok((0, _)) => return Ok(()),
            Ok((n, mut fds)) => {
                let mut data = std::mem::take(&mut held);
                data.extend_from_slice(&buf[..n]);
                held_fds.append(&mut fds);
                out.clear();
                let consumed = parser.process(&data, &mut out)?;
                if consumed == 0 {
                    held = data;
                    continue;
                }
                // Flush all pending fds now: fds must reach the server no later
                // than the request that consumes them, and delivering them with
                // an earlier send is harmless (the server queues them in order).
                let fds_out = std::mem::take(&mut held_fds);
                send_with_fds(to, &out, fds_out).map_err(RelayError::Server)?;
                held = data.split_off(consumed);
            }
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => return Ok(()),
            Err(e) => return Err(RelayError::Client(e)),
        }
    }
}

/// Server→client pump: frames the reply/event/error stream so [`EventFramer`]
/// can drop stale video-host `ConfigureNotify` events. Only whole units are
/// forwarded; a unit split across reads is held until complete.
fn pump_replies(from: RawFd, to: RawFd, embed: &SharedEmbed) -> Result<(), RelayError> {
    let mut buf = vec![0u8; CHUNK];
    let mut cmsg = nix::cmsg_space!([RawFd; MAX_FDS_PER_MSG]);
    let mut framer = EventFramer::new(embed);
    let mut held: Vec<u8> = Vec::new();
    let mut held_fds: Vec<OwnedFd> = Vec::new();
    let mut out: Vec<u8> = Vec::new();
    loop {
        match recv_with_fds(from, &mut buf, &mut cmsg) {
            Ok((0, _)) => return Err(RelayError::ServerClosed),
            Ok((n, mut fds)) => {
                let mut data = std::mem::take(&mut held);
                data.extend_from_slice(&buf[..n]);
                held_fds.append(&mut fds);
                out.clear();
                let consumed = framer.process(&data, &mut out)?;
                held = data.split_off(consumed);
                if out.is_empty() {
                    // Nothing forwarded (partial unit, or every complete unit
                    // was dropped) — keep any fds held; they belong to a reply
                    // that has not been sent yet, never to a dropped event.
                    continue;
                }
                let fds_out = std::mem::take(&mut held_fds);
                match send_with_fds(to, &out, fds_out) {
                    Ok(()) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                        ) =>
                    {
                        return Ok(());
                    }
                    Err(e) => return Err(RelayError::Client(e)),
                }
            }
            Err(e) => return Err(RelayError::Server(e)),
        }
    }
}

/// The first byte of a setup reply, naming how the connection setup ended.
const SETUP_FAILED: u8 = 0;
const SETUP_SUCCESS: u8 = 1;
const SETUP_AUTHENTICATE: u8 = 2;
/// The bytes of a setup reply before its additional data.
const SETUP_PREFIX_BYTES: usize = 8;

/// The first byte of a reply; any other value is an error or an event code.
const REPLY: u8 = 1;
/// The bits of an event's first byte that hold its code; the remaining bit
/// marks an event another client sent.
const EVENT_CODE: u8 = 0x7f;
/// The length of an error and a core event, and of a reply or generic event
/// before its additional data.
const UNIT_BYTES: usize = 32;
/// The protocol states lengths in units of four bytes.
const LENGTH_UNIT_BYTES: usize = 4;

const MAX_REQUEST_BYTES: usize = 64 * 1024 * 1024;

/// Same-length rewrite to `NoOperation`, which accepts any request length and
/// has no reply, so sequence numbers stay intact.
fn emit_noop(raw: &[u8], out: &mut Vec<u8>) {
    let start = out.len();
    out.extend_from_slice(raw);
    out[start] = NO_OPERATION_REQUEST;
}

struct ReqParser<'a> {
    setup_done: bool,
    /// Root windows of the real server, one per screen.
    roots: Arc<[Window]>,
    /// Root-parented windows mpv created (would-be top-levels).
    toplevels: std::collections::HashSet<Window>,
    embed: &'a SharedEmbed,
    video_host: Option<Window>,
    net_wm_state: Option<Atom>,
    xfixes_opcode: Option<u8>,
}

impl<'a> ReqParser<'a> {
    fn new(roots: Arc<[Window]>, embed: &'a SharedEmbed) -> Self {
        let ctx = embed.ctx.lock();
        Self {
            setup_done: false,
            roots,
            toplevels: std::collections::HashSet::new(),
            embed,
            video_host: ctx.as_ref().map(|c| c.video_host),
            net_wm_state: ctx.as_ref().map(|c| c.net_wm_state),
            xfixes_opcode: ctx.as_ref().and_then(|c| c.xfixes_opcode),
        }
    }

    /// Append the leading complete requests of `input` to `out` (rewritten
    /// where needed) and return how many `input` bytes were consumed. A
    /// trailing partial request is left for the next call.
    fn process(&mut self, input: &[u8], out: &mut Vec<u8>) -> Result<usize, RelayError> {
        let mut consumed = 0;
        if !self.setup_done {
            // x11rb-protocol silently misparses non-native byte order.
            let native = if cfg!(target_endian = "little") {
                b'l'
            } else {
                b'B'
            };
            if input.first() != Some(&native) {
                return Err(RelayError::ByteOrder);
            }
            match SetupRequest::try_parse(input) {
                Ok((_, remaining)) => {
                    let total = input.len() - remaining.len();
                    out.extend_from_slice(&input[..total]);
                    consumed = total;
                    self.setup_done = true;
                }
                Err(ParseError::InsufficientData) => return Ok(consumed),
                Err(e) => return Err(e.into()),
            }
        }

        while consumed < input.len() {
            let avail = &input[consumed..];
            // A zero length field can only be a BIG-REQUESTS length, so
            // `Enabled` is correct without tracking the extension handshake.
            let (header, body) = match parse_request_header(avail, BigRequests::Enabled) {
                Ok(v) => v,
                Err(ParseError::InsufficientData) => break,
                Err(e) => return Err(e.into()),
            };
            let header_len = avail.len() - body.len();
            let Some(total) = (header.remaining_length as usize)
                .checked_mul(LENGTH_UNIT_BYTES)
                .map(|b| b + header_len)
                .filter(|&t| t <= MAX_REQUEST_BYTES)
            else {
                return Err(RelayError::Oversized(header.remaining_length));
            };
            if avail.len() < total {
                break;
            }
            let raw = &avail[..total];
            let body = &raw[header_len..];
            match header.major_opcode {
                CREATE_WINDOW_REQUEST => self.emit_create_window(header, body, raw, out)?,
                SET_INPUT_FOCUS_REQUEST | CIRCULATE_WINDOW_REQUEST => emit_noop(raw, out),
                CONFIGURE_WINDOW_REQUEST if self.targets_owned(header, body)? => {
                    emit_noop(raw, out);
                }
                CHANGE_PROPERTY_REQUEST if self.is_wm_state_property(header, body)? => {
                    emit_noop(raw, out);
                }
                SEND_EVENT_REQUEST if self.is_wm_state_message(header, body)? => {
                    emit_noop(raw, out);
                }
                CHANGE_WINDOW_ATTRIBUTES_REQUEST => {
                    Self::emit_change_attributes(header, body, raw, out)?;
                }
                op if self.is_xfixes_cursor(op, header.minor_opcode) => emit_noop(raw, out),
                _ => out.extend_from_slice(raw),
            }
            consumed += total;
        }
        Ok(consumed)
    }

    fn emit_create_window(
        &mut self,
        header: RequestHeader,
        body: &[u8],
        raw: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), ParseError> {
        let mut req = CreateWindowRequest::try_parse_request(header, body)?;
        if Some(req.parent) == self.video_host {
            // mpv's embed sub-window. mpv sends this CreateWindow before any
            // request naming the window, so the capture always precedes the
            // requests it neutralizes.
            *self.embed.embed_window.lock() = Some(req.wid);
            out.extend_from_slice(raw);
            return Ok(());
        }
        if !self.roots.contains(&req.parent) {
            out.extend_from_slice(raw);
            return Ok(());
        }
        self.toplevels.insert(req.wid);
        req.value_list = Cow::Owned(req.value_list.into_owned().override_redirect(1));
        let (bufs, _) = req.serialize();
        for buf in &bufs {
            out.extend_from_slice(buf);
        }
        Ok(())
    }

    /// The app owns the cursor: strip the `cursor` value so the video area
    /// inherits the host cursor (a cursor attribute applies whenever the
    /// pointer is over the window, regardless of event selection).
    fn emit_change_attributes(
        header: RequestHeader,
        body: &[u8],
        raw: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), ParseError> {
        let mut req = ChangeWindowAttributesRequest::try_parse_request(header, body)?;
        if req.value_list.cursor.is_none() {
            out.extend_from_slice(raw);
            return Ok(());
        }
        let mut aux = req.value_list.into_owned();
        aux.cursor = None;
        req.value_list = Cow::Owned(aux);
        let (bufs, _) = req.serialize();
        for buf in &bufs {
            out.extend_from_slice(buf);
        }
        Ok(())
    }

    fn targets_owned(&self, header: RequestHeader, body: &[u8]) -> Result<bool, ParseError> {
        let req = ConfigureWindowRequest::try_parse_request(header, body)?;
        Ok(*self.embed.embed_window.lock() == Some(req.window)
            || self.toplevels.contains(&req.window))
    }

    fn is_wm_state_property(&self, header: RequestHeader, body: &[u8]) -> Result<bool, ParseError> {
        let Some(net_wm_state) = self.net_wm_state else {
            return Ok(false);
        };
        let req = ChangePropertyRequest::try_parse_request(header, body)?;
        Ok(req.property == net_wm_state && self.toplevels.contains(&req.window))
    }

    fn is_wm_state_message(&self, header: RequestHeader, body: &[u8]) -> Result<bool, ParseError> {
        let Some(net_wm_state) = self.net_wm_state else {
            return Ok(false);
        };
        let req = SendEventRequest::try_parse_request(header, body)?;
        Ok(req.event[0] & EVENT_CODE == CLIENT_MESSAGE_EVENT
            && req.event[8..12] == net_wm_state.to_ne_bytes())
    }

    fn is_xfixes_cursor(&self, major: u8, minor: u8) -> bool {
        self.xfixes_opcode == Some(major)
            && matches!(minor, HIDE_CURSOR_REQUEST | SHOW_CURSOR_REQUEST)
    }
}

/// Server→client framer: walks the setup reply, then reply/error/event units,
/// dropping a video-host `ConfigureNotify` whose size differs from the
/// app-published geometry. Every reconcile publishes and then resizes the
/// host, so a matching notify always follows a dropped stale one; mpv reads
/// live parent geometry on notify (not the event fields), so intermediates
/// carry nothing it needs.
struct EventFramer<'a> {
    setup_done: bool,
    embed: &'a SharedEmbed,
}

impl<'a> EventFramer<'a> {
    const fn new(embed: &'a SharedEmbed) -> Self {
        Self {
            setup_done: false,
            embed,
        }
    }

    /// Append the leading complete units of `input` to `out` (minus dropped
    /// events) and return how many `input` bytes were consumed. A trailing
    /// partial unit is left for the next call.
    fn process(&mut self, input: &[u8], out: &mut Vec<u8>) -> Result<usize, RelayError> {
        let mut consumed = 0;
        if !self.setup_done {
            if input.len() < SETUP_PREFIX_BYTES {
                return Ok(consumed);
            }
            if !matches!(input[0], SETUP_FAILED | SETUP_SUCCESS | SETUP_AUTHENTICATE) {
                return Err(RelayError::SetupStatus(input[0]));
            }
            // Every setup reply carries its additional-data length at offset 6.
            let words = u16::from_ne_bytes([input[6], input[7]]) as usize;
            let total = SETUP_PREFIX_BYTES + LENGTH_UNIT_BYTES * words;
            if input.len() < total {
                return Ok(consumed);
            }
            out.extend_from_slice(&input[..total]);
            consumed = total;
            self.setup_done = true;
        }

        while consumed < input.len() {
            let avail = &input[consumed..];
            if avail.len() < UNIT_BYTES {
                break;
            }
            let code = avail[0] & EVENT_CODE;
            // Replies and GenericEvents carry the length of their additional
            // data at offset 4.
            let total = if avail[0] == REPLY || code == GE_GENERIC_EVENT {
                let words = u32::from_ne_bytes([avail[4], avail[5], avail[6], avail[7]]);
                let Some(total) = (words as usize)
                    .checked_mul(LENGTH_UNIT_BYTES)
                    .map(|b| b + UNIT_BYTES)
                    .filter(|&t| t <= MAX_REQUEST_BYTES)
                else {
                    return Err(RelayError::Oversized(words));
                };
                total
            } else {
                UNIT_BYTES
            };
            if avail.len() < total {
                break;
            }
            let stale = avail[0] != REPLY
                && code == CONFIGURE_NOTIFY_EVENT
                && self.stale_configure(&avail[..UNIT_BYTES])?;
            if !stale {
                out.extend_from_slice(&avail[..total]);
            }
            consumed += total;
        }
        Ok(consumed)
    }

    fn stale_configure(&self, unit: &[u8]) -> Result<bool, ParseError> {
        let (e, _) = ConfigureNotifyEvent::try_parse(unit)?;
        Ok(self
            .embed
            .ctx
            .lock()
            .as_ref()
            .is_some_and(|ctx| e.window == ctx.video_host && (e.width, e.height) != ctx.published))
    }
}

fn recv_with_fds(fd: RawFd, buf: &mut [u8], cmsg: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
    let mut iov = [IoSliceMut::new(buf)];
    let msg = loop {
        match recvmsg::<()>(fd, &mut iov, Some(&mut *cmsg), MsgFlags::empty()) {
            Err(Errno::EINTR) => {}
            Err(e) => return Err(e.into()),
            Ok(m) => break m,
        }
    };
    let mut fds = Vec::new();
    for c in msg.cmsgs()? {
        if let ControlMessageOwned::ScmRights(list) = c {
            fds.extend(list.into_iter().map(|f| unsafe { OwnedFd::from_raw_fd(f) }));
        }
    }
    Ok((msg.bytes, fds))
}

/// The fds attach to `buf`'s first byte: delivered whole on the first
/// `sendmsg`, so a short send finishes with plain `send`s.
fn send_with_fds(fd: RawFd, buf: &[u8], fds: Vec<OwnedFd>) -> io::Result<()> {
    if buf.is_empty() {
        return Ok(());
    }

    let raw: Vec<RawFd> = fds.iter().map(AsRawFd::as_raw_fd).collect();
    let iov = [IoSlice::new(buf)];
    let scm = [ControlMessage::ScmRights(&raw)];
    let cmsgs = if raw.is_empty() { &[][..] } else { &scm[..] };
    let first = loop {
        match sendmsg::<()>(fd, &iov, cmsgs, MsgFlags::MSG_NOSIGNAL, None) {
            Err(Errno::EINTR) => {}
            Err(e) => return Err(e.into()),
            Ok(n) => break n,
        }
    };
    drop(fds);

    let mut off = first;
    while off < buf.len() {
        match send(fd, &buf[off..], MsgFlags::MSG_NOSIGNAL) {
            Err(Errno::EINTR) => {}
            Err(e) => return Err(e.into()),
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => off += n,
        }
    }
    Ok(())
}

/// Provision an auth cookie for the proxy's display number so mpv's connection
/// is accepted. Reads the real display's cookie via x11rb and writes a single
/// re-keyed entry into a private, jellium-owned runtime dir. Returns `None` when
/// the server has no cookie (e.g. an unauthenticated `xhost +local:` session).
fn provision_auth(display: u16, proxy_number: u32) -> io::Result<Option<PathBuf>> {
    let host = gethostname::gethostname().into_encoded_bytes();
    let (name, data) = match get_auth(Family::LOCAL, &host, display) {
        Ok(Some(auth)) => auth,
        Ok(None) => return Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };

    // mpv reaches the proxy over a local socket, so the entry it looks up is
    // keyed by FamilyLocal + this host, under the proxy's display number. A
    // second entry re-keys the same cookie under the real display number so
    // app connections made while `XAUTHORITY` is repointed (via
    // [`real_display`]) still authenticate against the real server.
    let mut out = Vec::new();
    write_xauth_entry(
        &mut out,
        FAMILY_LOCAL,
        &host,
        proxy_number.to_string().as_bytes(),
        &name,
        &data,
    );
    write_xauth_entry(
        &mut out,
        FAMILY_LOCAL,
        &host,
        display.to_string().as_bytes(),
        &name,
        &data,
    );

    let dir = jfn_paths::runtime_dir()?;
    let mut file = tempfile::Builder::new()
        .prefix("xauth-")
        .tempfile_in(&dir)?;
    file.write_all(&out)?;
    file.flush()?;
    let (_file, path) = file.keep().map_err(|e| e.error)?;
    Ok(Some(path))
}

fn write_xauth_entry(
    out: &mut Vec<u8>,
    family: u16,
    address: &[u8],
    number: &[u8],
    name: &[u8],
    data: &[u8],
) {
    fn block(out: &mut Vec<u8>, b: &[u8]) {
        out.extend_from_slice(&(b.len() as u16).to_be_bytes());
        out.extend_from_slice(b);
    }
    out.extend_from_slice(&family.to_be_bytes());
    block(out, address);
    block(out, number);
    block(out, name);
    block(out, data);
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::reexports::x11rb_protocol::protocol::xproto::{
        ChangeWindowAttributesAux, Circulate, CirculateWindowRequest, ConfigureWindowAux,
        CreateWindowAux, EventMask, PropMode, WindowClass,
    };
    use x11rb::reexports::x11rb_protocol::x11_utils::Serialize;

    const ROOT: u32 = 1;
    const VIDEO_HOST: u32 = 100;
    const NET_WM_STATE: u32 = 555;

    fn shared(xfixes: Option<u8>) -> SharedEmbed {
        let s = SharedEmbed::new();
        *s.ctx.lock() = Some(EmbedContext {
            video_host: VIDEO_HOST,
            net_wm_state: NET_WM_STATE,
            xfixes_opcode: xfixes,
            published: (800, 600),
        });
        s
    }

    fn parser(embed: &SharedEmbed) -> ReqParser<'_> {
        ReqParser::new(Arc::from([ROOT].as_slice()), embed)
    }

    fn setup_bytes() -> Vec<u8> {
        SetupRequest {
            byte_order: if cfg!(target_endian = "little") {
                b'l'
            } else {
                b'B'
            },
            protocol_major_version: 11,
            protocol_minor_version: 0,
            authorization_protocol_name: Vec::new(),
            authorization_protocol_data: Vec::new(),
        }
        .serialize()
    }

    /// Feed a whole buffer and assert it is fully consumed.
    fn feed(parser: &mut ReqParser<'_>, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        assert_eq!(
            parser.process(bytes, &mut out).expect("well-formed"),
            bytes.len()
        );
        out
    }

    fn started(embed: &SharedEmbed) -> ReqParser<'_> {
        let mut p = parser(embed);
        let setup = setup_bytes();
        assert_eq!(feed(&mut p, &setup), setup);
        p
    }

    fn create_window(parent: u32, wid: u32) -> Vec<u8> {
        let (bufs, _) = CreateWindowRequest {
            depth: 0,
            wid,
            parent,
            x: 0,
            y: 0,
            width: 10,
            height: 10,
            border_width: 0,
            class: WindowClass::INPUT_OUTPUT,
            visual: 0,
            value_list: Cow::Owned(CreateWindowAux::new()),
        }
        .serialize();
        bufs.concat()
    }

    fn configure_window(window: u32) -> Vec<u8> {
        let (bufs, _) = ConfigureWindowRequest {
            window,
            value_list: Cow::Owned(ConfigureWindowAux::new().width(64)),
        }
        .serialize();
        bufs.concat()
    }

    fn change_property(window: u32, property: u32) -> Vec<u8> {
        let (bufs, _) = ChangePropertyRequest {
            mode: PropMode::REPLACE,
            window,
            property,
            type_: 4,
            format: 32,
            data_len: 1,
            data: Cow::Owned(vec![0u8; 4]),
        }
        .serialize();
        bufs.concat()
    }

    fn send_event(msg_type: u32) -> Vec<u8> {
        let mut event = [0u8; 32];
        event[0] = CLIENT_MESSAGE_EVENT;
        event[1] = 32;
        event[8..12].copy_from_slice(&msg_type.to_ne_bytes());
        let (bufs, _) = SendEventRequest {
            propagate: false,
            destination: ROOT,
            event_mask: EventMask::SUBSTRUCTURE_NOTIFY,
            event: Cow::Owned(event),
        }
        .serialize();
        bufs.concat()
    }

    fn change_attributes(window: u32, aux: ChangeWindowAttributesAux) -> Vec<u8> {
        let (bufs, _) = ChangeWindowAttributesRequest {
            window,
            value_list: Cow::Owned(aux),
        }
        .serialize();
        bufs.concat()
    }

    #[test]
    fn embed_subwindow_captured_and_configure_neutralized() {
        let embed = shared(None);
        let mut p = started(&embed);

        let cw = create_window(VIDEO_HOST, 200);
        assert_eq!(feed(&mut p, &cw), cw);
        assert_eq!(*embed.embed_window.lock(), Some(200));

        let cfg = configure_window(200);
        let out = feed(&mut p, &cfg);
        assert_eq!(out[0], NO_OPERATION_REQUEST);
        assert_eq!(out.len(), cfg.len());

        let other = configure_window(999);
        assert_eq!(feed(&mut p, &other), other);
    }

    #[test]
    fn toplevel_backstop_rewrites() {
        let embed = shared(None);
        let mut p = started(&embed);

        let cw = create_window(ROOT, 300);
        let out = feed(&mut p, &cw);
        let (header, body) = parse_request_header(&out, BigRequests::Enabled).unwrap();
        let req = CreateWindowRequest::try_parse_request(header, body).unwrap();
        assert_eq!(req.value_list.override_redirect, Some(1));

        let cfg = configure_window(300);
        assert_eq!(feed(&mut p, &cfg)[0], NO_OPERATION_REQUEST);

        let prop = change_property(300, NET_WM_STATE);
        assert_eq!(feed(&mut p, &prop)[0], NO_OPERATION_REQUEST);

        let benign = change_property(300, 42);
        assert_eq!(feed(&mut p, &benign), benign);

        let untracked = change_property(999, NET_WM_STATE);
        assert_eq!(feed(&mut p, &untracked), untracked);
    }

    #[test]
    fn wm_state_send_event_neutralized() {
        let embed = shared(None);
        let mut p = started(&embed);

        let ev = send_event(NET_WM_STATE);
        assert_eq!(feed(&mut p, &ev)[0], NO_OPERATION_REQUEST);

        let benign = send_event(42);
        assert_eq!(feed(&mut p, &benign), benign);
    }

    #[test]
    fn circulate_neutralized() {
        let embed = shared(None);
        let mut p = started(&embed);
        let (bufs, _) = CirculateWindowRequest {
            direction: Circulate::RAISE_LOWEST,
            window: 5,
        }
        .serialize();
        let raw = bufs.concat();
        assert_eq!(feed(&mut p, &raw)[0], NO_OPERATION_REQUEST);
    }

    #[test]
    fn cursor_value_stripped() {
        let embed = shared(None);
        let mut p = started(&embed);

        let raw = change_attributes(
            5,
            ChangeWindowAttributesAux::new()
                .event_mask(EventMask::STRUCTURE_NOTIFY)
                .cursor(77),
        );
        let out = feed(&mut p, &raw);
        let (header, body) = parse_request_header(&out, BigRequests::Enabled).unwrap();
        let req = ChangeWindowAttributesRequest::try_parse_request(header, body).unwrap();
        assert_eq!(req.value_list.cursor, None);
        assert_eq!(req.value_list.event_mask, Some(EventMask::STRUCTURE_NOTIFY));

        let no_cursor = change_attributes(5, ChangeWindowAttributesAux::new().background_pixel(0));
        assert_eq!(feed(&mut p, &no_cursor), no_cursor);
    }

    #[test]
    fn xfixes_cursor_neutralized() {
        let embed = shared(Some(140));
        let mut p = started(&embed);

        for minor in [HIDE_CURSOR_REQUEST, SHOW_CURSOR_REQUEST] {
            let mut raw = vec![140, minor];
            raw.extend_from_slice(&2u16.to_ne_bytes());
            raw.extend_from_slice(&5u32.to_ne_bytes());
            assert_eq!(feed(&mut p, &raw)[0], NO_OPERATION_REQUEST);
        }

        // Unknown opcode without a provisioned XFixes opcode stays verbatim.
        let embed = shared(None);
        let mut p = started(&embed);
        let mut raw = vec![140, HIDE_CURSOR_REQUEST];
        raw.extend_from_slice(&2u16.to_ne_bytes());
        raw.extend_from_slice(&5u32.to_ne_bytes());
        assert_eq!(feed(&mut p, &raw), raw);
    }

    #[test]
    fn split_request_held_until_complete() {
        let embed = shared(None);
        let mut p = started(&embed);
        let cfg = configure_window(999);
        let mut out = Vec::new();
        assert_eq!(p.process(&cfg[..5], &mut out).expect("well-formed"), 0);
        assert_eq!(out, [] as [u8; 0]);
        assert_eq!(feed(&mut p, &cfg), cfg);
    }

    fn setup_reply() -> Vec<u8> {
        let mut b = vec![1u8, 0];
        b.extend_from_slice(&11u16.to_ne_bytes());
        b.extend_from_slice(&0u16.to_ne_bytes());
        b.extend_from_slice(&2u16.to_ne_bytes());
        b.extend_from_slice(&[0u8; 8]);
        b
    }

    fn started_framer(embed: &SharedEmbed) -> EventFramer<'_> {
        let mut f = EventFramer::new(embed);
        let setup = setup_reply();
        let mut out = Vec::new();
        assert_eq!(
            f.process(&setup, &mut out).expect("well-formed"),
            setup.len()
        );
        assert_eq!(out, setup);
        f
    }

    fn configure_notify(window: u32, width: u16, height: u16) -> [u8; 32] {
        (&ConfigureNotifyEvent {
            response_type: CONFIGURE_NOTIFY_EVENT,
            sequence: 7,
            event: window,
            window,
            above_sibling: 0,
            x: 0,
            y: 0,
            width,
            height,
            border_width: 0,
            override_redirect: false,
        })
            .into()
    }

    #[test]
    fn framer_reply_and_generic_event_framing() {
        let embed = shared(None);
        let mut f = started_framer(&embed);

        let mut reply = vec![0u8; 36];
        reply[0] = 1;
        reply[4..8].copy_from_slice(&1u32.to_ne_bytes());
        let mut out = Vec::new();
        assert_eq!(f.process(&reply[..35], &mut out).expect("well-formed"), 0);
        assert_eq!(out, [] as [u8; 0]);
        assert_eq!(
            f.process(&reply, &mut out).expect("well-formed"),
            reply.len()
        );
        assert_eq!(out, reply);

        let mut generic = vec![0u8; 40];
        generic[0] = GE_GENERIC_EVENT;
        generic[4..8].copy_from_slice(&2u32.to_ne_bytes());
        let mut out = Vec::new();
        assert_eq!(
            f.process(&generic, &mut out).expect("well-formed"),
            generic.len()
        );
        assert_eq!(out, generic);
    }

    #[test]
    fn framer_drops_stale_host_configure_notify() {
        let embed = shared(None);
        let mut f = started_framer(&embed);

        let stale = configure_notify(VIDEO_HOST, 500, 400);
        let mut out = Vec::new();
        assert_eq!(
            f.process(&stale, &mut out).expect("well-formed"),
            stale.len()
        );
        assert_eq!(out, [] as [u8; 0]);

        let settled = configure_notify(VIDEO_HOST, 800, 600);
        let mut out = Vec::new();
        assert_eq!(
            f.process(&settled, &mut out).expect("well-formed"),
            settled.len()
        );
        assert_eq!(out, settled);

        // Another window's notify is never the host's — always forwarded.
        let other = configure_notify(999, 500, 400);
        let mut out = Vec::new();
        assert_eq!(
            f.process(&other, &mut out).expect("well-formed"),
            other.len()
        );
        assert_eq!(out, other);
    }

    #[test]
    fn framer_without_context_forwards_everything() {
        let embed = SharedEmbed::new();
        let mut f = started_framer(&embed);
        let ev = configure_notify(VIDEO_HOST, 500, 400);
        let mut out = Vec::new();
        assert_eq!(f.process(&ev, &mut out).expect("well-formed"), ev.len());
        assert_eq!(out, ev);
    }
}
