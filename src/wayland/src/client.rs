//! Unified Wayland client event loop on the application's display.
//!
//! One `Connection`, one `EventQueue<ClientState>`, and one `wl-client` thread
//! (with a private current-thread tokio runtime) own the toplevel window, seat
//! input, popups, selections, output refresh reporting, and compositor callback
//! / dmabuf release dispatch.

use std::io::ErrorKind;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::{self, JoinHandle};

use nix::sys::socket::{MsgFlags, recv};
use parking_lot::Mutex;
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::error::GlobalError;
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::keyboard::KeyboardError;
use smithay_client_toolkit::seat::pointer::PointerThemeError;
use smithay_client_toolkit::seat::{SeatError, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::xdg::window::Window;
use smithay_client_toolkit::shell::xdg::{XdgShell, XdgSurface as _};
use smithay_client_toolkit::shm::slot::{ActivateSlotError, SlotPool};
use smithay_client_toolkit::shm::{CreatePoolError, Shm, ShmHandler};
use smithay_client_toolkit::{delegate_dispatch2, delegate_registry, registry_handlers};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{Notify, watch};
use wayland_backend::client::{Backend, ObjectId, WaylandError};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{
    wl_buffer::WlBuffer,
    wl_callback::WlCallback,
    wl_output::{Transform, WlOutput},
    wl_region::WlRegion,
    wl_subcompositor::WlSubcompositor,
    wl_subsurface::WlSubsurface,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, DispatchError, EventQueue, Proxy, QueueHandle};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::WpFractionalScaleV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols::xdg::shell::client::xdg_toplevel;
#[cfg(feature = "kde-palette")]
use wayland_protocols_plasma::server_decoration_palette::client::{
    org_kde_kwin_server_decoration_palette::OrgKdeKwinServerDecorationPalette,
    org_kde_kwin_server_decoration_palette_manager::OrgKdeKwinServerDecorationPaletteManager,
};

use jfn_color::Rgb;
use jfn_linux_util::input::ComposeError;
use jfn_platform_abi::cursor::CursorShape;
use jfn_platform_abi::{DetachError, EffectiveDecorations, PlatformError, WindowDecorations};
use jfn_playback::Shutdown;

use crate::app_conn::AppDisplayError;
use crate::input::InputState;
use crate::overlays::{
    DrawError, InitError, OverlayGlobals, Overlays, ShmGlobal, advertised, bind_error,
    new_slot_pool,
};
use crate::popup_protocol::{PopupCommand, PopupPaintError, Popups};
use crate::probe::ScaleProbeError;
use crate::runtime::WlRuntime;
use crate::selection::{SelectionError, SelectionState};
use crate::toplevel::{
    BootGeometry, DecorationRequest, EffectiveState, ModeRequest, ToplevelState,
};
use crate::window_state::{PublishError, WindowSize};

const APP_ID: &str = "net.nullsum.JelliumDesktop";
const TITLE: &str = "Jellium Desktop";

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("app display: {0}")]
    Display(#[from] AppDisplayError),
    #[error(transparent)]
    Globals(#[from] InitError),
    #[error("the Wayland client has already started")]
    AlreadyStarted,
    #[error("output scale: {0}")]
    OutputScale(#[from] ScaleProbeError),
    #[error("the compositor prefers the scale {0}/120")]
    PreferredScale(u32),
    #[error("shm pool: {0}")]
    Pool(#[from] CreatePoolError),
    #[error("background: {0}")]
    Background(#[from] DrawError),
    #[error("background attach: {0}")]
    Attach(#[from] ActivateSlotError),
    #[error(transparent)]
    Publish(#[from] PublishError),
    #[error("an interactive {0} was asked for, but the compositor has no seat")]
    NoSeat(&'static str),
    #[error("no xdg_toplevel resize edge is numbered {0}")]
    ResizeEdge(u32),
    #[cfg(feature = "kde-palette")]
    #[error(transparent)]
    Palette(#[from] crate::kde_palette::PaletteError),
    #[error("event loop: {0}")]
    EventLoop(#[from] std::io::Error),
    #[error("display connection: {0}")]
    Connection(#[from] WaylandError),
    #[error("event dispatch: {0}")]
    Dispatch(#[from] DispatchError),
    #[error("the callback {0} fired with no waiter armed")]
    UnarmedCallback(ObjectId),
    #[error("the compositor configured a window extent out of range: {0}")]
    ConfiguredExtent(#[source] std::num::TryFromIntError),
    #[error("menu popup: {0}")]
    Popup(#[from] GlobalError),
    #[error("menu popup frame: {0}")]
    PopupFrame(#[from] PopupPaintError),
    #[error(transparent)]
    Compose(#[from] ComposeError),
    #[error("seat: {0}")]
    Seat(#[from] SeatError),
    #[error("keyboard: {0}")]
    Keyboard(#[from] KeyboardError),
    #[error("the compositor's keymap does not compile")]
    Keymap,
    #[error("cursor: {0}")]
    Cursor(#[from] PointerThemeError),
    #[error("selection: {0}")]
    Selection(#[from] SelectionError),
}

// =====================================================================
// Cross-thread handle (owned by WlRuntime)
// =====================================================================

enum ClientCommand {
    Move {
        serial: u32,
    },
    Resize {
        serial: u32,
        edge: u32,
    },
    Fullscreen(ModeRequest),
    Maximized(ModeRequest),
    Minimize,
    FollowThemeColor(watch::Receiver<Rgb>),
    #[cfg(feature = "kde-palette")]
    SetTitlebarPalette(String),
    Popup(PopupCommand),
    Stop,
}

type ClientJoinHandle = JoinHandle<Result<(), ClientError>>;

/// Cross-thread surface of the unified Wayland client loop.
pub struct ClientShared {
    decoration_request: Mutex<DecorationRequest>,
    effective: EffectiveState,
    boot: Mutex<BootGeometry>,
    shutdown: Shutdown,
    commands_tx: UnboundedSender<ClientCommand>,
    /// Moved onto [`ClientState`] when the client thread starts; never locked
    /// during the event loop.
    commands_rx: Mutex<Option<UnboundedReceiver<ClientCommand>>>,
    cursor: watch::Sender<CursorShape>,
    /// Coalesces frame-rate `request_present` and connection flushes.
    wake: Notify,
    pub(crate) pending_present: AtomicBool,
    last_button_serial: AtomicU32,
    last_input_serial: AtomicU32,
    /// Parked for the life of the process so subsurfaces (mpv, overlays) never
    /// outlive their parent `wl_surface` during teardown.
    window: OnceLock<Window>,
    thread: Mutex<Option<ClientJoinHandle>>,
}

impl ClientShared {
    pub(crate) fn new(shutdown: Shutdown) -> Self {
        let (commands_tx, commands_rx) = unbounded_channel();
        let (cursor, _) = watch::channel(CursorShape::Pointer);
        Self {
            shutdown,
            decoration_request: Mutex::new(DecorationRequest::Auto),
            effective: EffectiveState::client_side(),
            boot: Mutex::new(BootGeometry::default()),
            commands_tx,
            commands_rx: Mutex::new(Some(commands_rx)),
            cursor,
            wake: Notify::new(),
            pending_present: AtomicBool::new(false),
            last_button_serial: AtomicU32::new(0),
            last_input_serial: AtomicU32::new(0),
            window: OnceLock::new(),
            thread: Mutex::new(None),
        }
    }

    pub(crate) fn set_decorations(&self, configured: Option<WindowDecorations>) {
        *self.decoration_request.lock() = DecorationRequest::from_configured(configured);
    }

    pub(crate) fn effective_decorations(&self) -> EffectiveDecorations {
        self.effective.load()
    }

    pub(crate) fn set_effective_decorations(&self, mode: EffectiveDecorations) -> bool {
        self.effective.store(mode)
    }

    pub(crate) fn set_boot_geometry(&self, w: i32, h: i32, maximized: bool) {
        let mut boot = self.boot.lock();
        if let Some(size) = WindowSize::new(w, h) {
            boot.w = size.w();
            boot.h = size.h();
        }
        boot.maximized = maximized;
    }

    pub(crate) fn is_running(&self) -> bool {
        self.thread.lock().is_some()
    }

    pub(crate) fn wake(&self) {
        self.wake.notify_one();
    }

    fn send(&self, cmd: ClientCommand) {
        if let Err(error) = self.commands_tx.send(cmd) {
            self.shutdown
                .fail(PlatformError::new("Wayland client request", error));
        }
    }

    pub(crate) fn popup(&self, cmd: PopupCommand) {
        let _ = self.commands_tx.send(ClientCommand::Popup(cmd));
    }

    pub(crate) fn set_cursor(&self, shape: CursorShape) -> bool {
        if !self.is_running() {
            return false;
        }
        self.cursor.send_replace(shape);
        true
    }

    pub(crate) fn record_button_serial(&self, serial: u32) {
        self.last_button_serial.store(serial, Ordering::Release);
        self.last_input_serial.store(serial, Ordering::Release);
    }

    pub(crate) fn record_input_serial(&self, serial: u32) {
        self.last_input_serial.store(serial, Ordering::Release);
    }

    pub(crate) fn last_input_serial(&self) -> u32 {
        self.last_input_serial.load(Ordering::Acquire)
    }

    pub(crate) fn start_move(&self) {
        self.send(ClientCommand::Move {
            serial: self.last_button_serial.load(Ordering::Acquire),
        });
    }

    pub(crate) fn start_resize(&self, edge: u32) {
        self.send(ClientCommand::Resize {
            serial: self.last_button_serial.load(Ordering::Acquire),
            edge,
        });
    }

    pub(crate) fn set_fullscreen(&self, on: bool) {
        self.send(ClientCommand::Fullscreen(ModeRequest::Set(on)));
    }

    pub(crate) fn toggle_fullscreen(&self) {
        self.send(ClientCommand::Fullscreen(ModeRequest::Toggle));
    }

    pub(crate) fn toggle_maximize(&self) {
        self.send(ClientCommand::Maximized(ModeRequest::Toggle));
    }

    pub(crate) fn set_minimized(&self) {
        self.send(ClientCommand::Minimize);
    }

    pub(crate) fn follow_theme_color(&self, theme_color: watch::Receiver<Rgb>) {
        self.send(ClientCommand::FollowThemeColor(theme_color));
    }

    #[cfg(feature = "kde-palette")]
    pub(crate) fn set_titlebar_palette(&self, path: String) {
        self.send(ClientCommand::SetTitlebarPalette(path));
    }

    pub(crate) fn request_present(&self) {
        self.pending_present.store(true, Ordering::Release);
        self.wake();
    }

    /// Stop and join the client thread, releasing its `wl_display` read
    /// barrier before mpv's VO-teardown roundtrip.
    pub(crate) fn shutdown(&self) -> Result<(), DetachError> {
        let Some(thread) = self.thread.lock().take() else {
            return Ok(());
        };
        let _ = self.commands_tx.send(ClientCommand::Stop);
        DetachError::finished("Wayland client", thread.join())
    }
}

// =====================================================================
// Unified Wayland client state (lives on the one wl-client thread)
// =====================================================================

pub struct ClientState {
    pub(crate) rt: &'static WlRuntime,
    pub(crate) conn: Connection,
    pub(crate) qh: QueueHandle<Self>,
    registry: RegistryState,
    outputs: OutputState,
    pub(crate) seats: SeatState,
    pub(crate) compositor: CompositorState,
    pub(crate) shm: Shm,
    pub(crate) xdg_shell: XdgShell,
    pub(crate) viewporter: WpViewporter,
    pub(crate) window: Window,
    pub(crate) shm_pool: SlotPool,
    commands_rx: UnboundedReceiver<ClientCommand>,

    pub(crate) toplevel: ToplevelState,
    pub(crate) input: InputState,
    pub(crate) popups: Popups,
    pub(crate) selection: SelectionState,

    pub(crate) handled: Result<(), ClientError>,
    stopped: bool,
}

// Safety: ClientState moves once onto the wl-client thread at spawn and is
// never accessed from any other thread. xkbcommon raw pointers are restricted
// to that single thread by construction.
unsafe impl Send for ClientState {}

impl ClientState {
    pub(crate) fn failed(&mut self, error: impl Into<ClientError>) {
        if self.handled.is_ok() {
            self.handled = Err(error.into());
        }
    }

    fn apply_command(&mut self, cmd: ClientCommand) -> Result<(), ClientError> {
        match cmd {
            ClientCommand::Move { serial } => {
                let seat = self
                    .input
                    .seat
                    .as_ref()
                    .ok_or(ClientError::NoSeat("move"))?;
                self.window.move_(seat, serial);
            }
            ClientCommand::Resize { serial, edge } => {
                let seat = self
                    .input
                    .seat
                    .as_ref()
                    .ok_or(ClientError::NoSeat("resize"))?;
                let edge = xdg_toplevel::ResizeEdge::try_from(edge)
                    .map_err(|()| ClientError::ResizeEdge(edge))?;
                self.window.resize(seat, serial, edge);
            }
            ClientCommand::Fullscreen(request) => self.apply_fullscreen_request(request),
            ClientCommand::Maximized(request) => self.apply_maximized_request(request),
            ClientCommand::Minimize => self.window.set_minimized(),
            ClientCommand::FollowThemeColor(theme_color) => {
                self.toplevel.theme_color = theme_color;
            }
            #[cfg(feature = "kde-palette")]
            ClientCommand::SetTitlebarPalette(path) => self.set_titlebar_palette(path),
            ClientCommand::Popup(popup) => self.apply_popup_command(popup),
            ClientCommand::Stop => self.stopped = true,
        }
        Ok(())
    }

    pub(crate) fn drain_commands(&mut self) -> Result<bool, ClientError> {
        let mut applied = false;
        while let Ok(cmd) = self.commands_rx.try_recv() {
            applied = true;
            self.apply_command(cmd)?;
        }
        Ok(applied)
    }

    fn settle(&mut self) -> Result<(), ClientError> {
        loop {
            let drained = self.drain_commands()?;
            let presented = self.present_if_pending();
            if !drained && !presented {
                break;
            }
        }
        std::mem::replace(&mut self.handled, Ok(()))?;
        match self.conn.flush() {
            Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => Ok(()),
            flushed => flushed.map_err(ClientError::from),
        }
    }

    fn report_output_refresh(&self, output: &WlOutput) {
        if let Some(refresh) = self
            .outputs
            .info(output)
            .and_then(|info| {
                info.modes
                    .iter()
                    .find(|m| m.current)
                    .map(|m| m.refresh_rate)
            })
            .filter(|mhz| *mhz > 0)
            && let Some(rate) = jfn_gpu_paint::RefreshRate::from_millihertz(refresh)
        {
            self.rt
                .refresh()
                .report(jfn_gpu_paint::RefreshSource::OutputMode, rate);
        }
    }
}

// =====================================================================
// Startup + unified event loop
// =====================================================================

struct BoundGlobals {
    compositor: CompositorState,
    subcompositor: WlSubcompositor,
    shm: Shm,
    dmabuf: Option<ZwpLinuxDmabufV1>,
    xdg_shell: XdgShell,
    viewporter: WpViewporter,
}

impl BoundGlobals {
    fn bind(
        globals: &wayland_client::globals::GlobalList,
        qh: &QueueHandle<ClientState>,
    ) -> Result<Self, InitError> {
        Ok(Self {
            compositor: CompositorState::bind(globals, qh).map_err(bind_error("wl_compositor"))?,
            subcompositor: globals
                .bind(qh, 1..=1, ())
                .map_err(bind_error("wl_subcompositor"))?,
            shm: Shm::bind(globals, qh).map_err(bind_error("wl_shm"))?,
            dmabuf: advertised(globals.bind(qh, 1..=4, ()), "zwp_linux_dmabuf_v1")?,
            xdg_shell: XdgShell::bind(globals, qh).map_err(bind_error("xdg_wm_base"))?,
            viewporter: globals
                .bind(qh, 1..=1, ())
                .map_err(bind_error("wp_viewporter"))?,
        })
    }
}

#[cfg(feature = "kde-palette")]
fn bind_kde_palette(
    rt: &'static WlRuntime,
    globals: &wayland_client::globals::GlobalList,
    qh: &QueueHandle<ClientState>,
    surface: &WlSurface,
) -> Result<Option<OrgKdeKwinServerDecorationPalette>, ClientError> {
    let palette = advertised(
        globals.bind::<OrgKdeKwinServerDecorationPaletteManager, _, _>(qh, 1..=1, ()),
        "org_kde_kwin_server_decoration_palette_manager",
    )?
    .map(|manager| manager.create(surface, qh, ()));
    if palette.is_some() {
        crate::kde_palette::init(rt)?;
    }
    Ok(palette)
}

pub async fn ensure_started(rt: &'static WlRuntime) -> Result<(), ClientError> {
    let display = crate::app_conn::app_display(rt)?;

    let backend = unsafe { Backend::from_foreign_display(display.as_ptr().cast()) };
    let conn = Connection::from_backend(backend);
    let (globals, queue) = registry_queue_init::<ClientState>(&conn).map_err(InitError::from)?;
    let qh = queue.handle();
    let BoundGlobals {
        compositor,
        subcompositor,
        shm,
        dmabuf,
        xdg_shell,
        viewporter,
    } = BoundGlobals::bind(&globals, &qh)?;

    let decoration_request = *rt.client().decoration_request.lock();
    let window = xdg_shell.create_window(
        compositor.create_surface(&qh),
        decoration_request.to_sctk(),
        &qh,
    );
    let surface = window.wl_surface().clone();
    window.set_title(TITLE);
    window.set_app_id(APP_ID);

    let boot = *rt.client().boot.lock();
    if boot.maximized {
        window.set_maximized();
    }

    let viewport = viewporter.get_viewport(&surface, &qh, ());
    let (frac_mgr, frac_scale) = bind_fractional_scale(rt, &globals, &qh, &surface).await?;
    let decorations_negotiated = negotiate_decorations(rt, &globals, decoration_request);
    #[cfg(feature = "kde-palette")]
    let palette = bind_kde_palette(rt, &globals, &qh, &surface)?;

    let seats = SeatState::new(&globals, &qh);
    let seat = seats.seats().next();
    let selection = SelectionState::bind(rt.selections(), &globals, &qh, seat.as_ref())?;
    let input = InputState::new(rt, surface.clone(), seat, rt.client().cursor.subscribe())?;
    let shm_global = ShmGlobal::new(shm.wl_shm().clone());
    let shm_pool = new_slot_pool(&shm_global)?;
    let commands_rx = rt
        .client()
        .commands_rx
        .lock()
        .take()
        .ok_or(ClientError::AlreadyStarted)?;

    rt.set_overlays(Overlays::new(OverlayGlobals {
        conn: conn.clone(),
        qh: qh.clone(),
        compositor: compositor.wl_compositor().clone(),
        subcompositor,
        shm: shm_global,
        dmabuf,
        viewporter: viewporter.clone(),
        root_surface: surface.clone(),
    }))
    .map_err(|()| ClientError::AlreadyStarted)?;

    window
        .xdg_surface()
        .set_window_geometry(0, 0, boot.w, boot.h);
    surface.commit();

    rt.client()
        .window
        .set(window.clone())
        .map_err(|_| ClientError::AlreadyStarted)?;

    let state = ClientState {
        rt,
        conn: conn.clone(),
        qh: qh.clone(),
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        seats,
        compositor,
        shm,
        xdg_shell,
        viewporter,
        window,
        shm_pool,
        commands_rx,
        toplevel: ToplevelState::new(
            decorations_negotiated,
            #[cfg(feature = "kde-palette")]
            palette,
            viewport,
            frac_mgr,
            frac_scale,
            boot,
        ),
        input,
        popups: Popups::default(),
        selection,
        handled: Ok(()),
        stopped: false,
    };

    let handle = thread::Builder::new()
        .name("wl-client".into())
        .spawn(move || run_client_loop(&conn, queue, state))?;
    *rt.client().thread.lock() = Some(handle);
    Ok(())
}

async fn bind_fractional_scale(
    rt: &'static WlRuntime,
    globals: &wayland_client::globals::GlobalList,
    qh: &QueueHandle<ClientState>,
    surface: &WlSurface,
) -> Result<
    (
        Option<WpFractionalScaleManagerV1>,
        Option<WpFractionalScaleV1>,
    ),
    ClientError,
> {
    let manager: Option<WpFractionalScaleManagerV1> = advertised(
        globals.bind(qh, 1..=1, ()),
        "wp_fractional_scale_manager_v1",
    )?;
    let scale = manager
        .as_ref()
        .map(|m| m.get_fractional_scale(surface, qh, ()));
    if manager.is_none() {
        tracing::warn!(target: "Main", "root window: no wp_fractional_scale_manager_v1; no preferred_scale will arrive");
    }
    match crate::probe::scale_probed(crate::probe::ProbeTarget::FirstOutput).await {
        Ok(scale) => rt.window().seed_scale(scale),
        Err(ScaleProbeError::NoUsableOutput) if manager.is_some() => {
            tracing::info!(
                target: "Main",
                "root window: no output stated a scale; waiting for preferred_scale"
            );
        }
        Err(e) => return Err(e.into()),
    }
    Ok((manager, scale))
}

fn negotiate_decorations(
    rt: &'static WlRuntime,
    globals: &wayland_client::globals::GlobalList,
    request: DecorationRequest,
) -> bool {
    let negotiated = globals.contents().with_list(|list| {
        list.iter()
            .any(|g| g.interface == "zxdg_decoration_manager_v1")
    });
    if !negotiated {
        if request == DecorationRequest::ServerSide {
            tracing::warn!(target: "Main", "root window: no zxdg_decoration_manager_v1; server-side requested, drawing no titlebar");
            rt.client()
                .set_effective_decorations(EffectiveDecorations::ServerSide);
        } else {
            tracing::warn!(target: "Main", "root window: no zxdg_decoration_manager_v1; client-side decorations");
        }
    }
    negotiated
}

fn socket_pending(fd: &OwnedFd) -> std::io::Result<usize> {
    let mut probe = [0u8; 1];
    recv(
        fd.as_raw_fd(),
        &mut probe,
        MsgFlags::MSG_PEEK | MsgFlags::MSG_DONTWAIT,
    )
    .map_err(std::io::Error::from)
}

fn dispatch_queued(
    queue: &mut EventQueue<ClientState>,
    state: &mut ClientState,
) -> Result<(), ClientError> {
    loop {
        let dispatched = queue.dispatch_pending(state);
        state.drain_commands()?;
        let dispatched = dispatched?;
        std::mem::replace(&mut state.handled, Ok(()))?;
        if dispatched == 0 {
            return Ok(());
        }
    }
}

async fn repeat_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

async fn drive(
    conn: &Connection,
    queue: &mut EventQueue<ClientState>,
    state: &mut ClientState,
    socket: &AsyncFd<OwnedFd>,
) -> Result<(), ClientError> {
    let client = state.rt.client();
    let selections = state.rt.selections();
    let qh = queue.handle();
    loop {
        state.settle()?;
        if state.stopped {
            return Ok(());
        }
        let Some(guard) = queue.prepare_read() else {
            dispatch_queued(queue, state)?;
            continue;
        };
        let repeat_at = state.input.repeat_deadline();
        tokio::select! {
            ready = socket.readable() => {
                let mut ready = ready?;
                match guard.read() {
                    Ok(_) => {}
                    Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e.into()),
                }
                if let Ok(Err(e)) = ready.try_io(|fd| socket_pending(fd.get_ref())) {
                    return Err(e.into());
                }
                dispatch_queued(queue, state)?;
            }
            cmd = state.commands_rx.recv() => {
                drop(guard);
                match cmd {
                    Some(cmd) => state.apply_command(cmd)?,
                    None => return Ok(()),
                }
            }
            () = client.wake.notified() => {
                drop(guard);
            }
            Ok(()) = state.input.cursor.changed() => {
                drop(guard);
                let _ = state.input.cursor.borrow_and_update();
                state.apply_cursor(conn);
            }
            Ok(()) = state.toplevel.theme_color.changed() => {
                drop(guard);
                let color = *state.toplevel.theme_color.borrow_and_update();
                state.set_theme_color(color)?;
            }
            () = selections.woken() => {
                drop(guard);
                state.serve_selections(&qh)?;
            }
            ready = state.selection.pipe_ready() => {
                drop(guard);
                state.serve_pipe(ready)?;
            }
            () = repeat_deadline(repeat_at) => {
                drop(guard);
                state.repeat_due();
            }
        }
    }
}

fn run_client_loop(
    conn: &Connection,
    mut queue: EventQueue<ClientState>,
    mut state: ClientState,
) -> Result<(), ClientError> {
    let rt = state.rt;
    let driven = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(ClientError::from)
        .and_then(|runtime| {
            let socket = {
                let _context = runtime.enter();
                conn.as_fd().try_clone_to_owned().and_then(|fd| {
                    // SAFETY: the registration owns the dup, so the fd stays
                    // open until the registration drops.
                    unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }
                        .map_err(std::io::Error::from)
                })?
            };
            let result = runtime.block_on(drive(conn, &mut queue, &mut state, &socket));
            state.input.cancel_all();
            state.drain_selection_reads();
            state.toplevel.clear_presentation();
            // Selection pipe AsyncFds and socket must drop while `runtime` is live.
            drop(state);
            drop(socket);
            result
        });
    rt.callbacks().close();
    driven.inspect_err(|_| rt.playback().shutdown().request())
}

// =====================================================================
// SCTK / wayland-client Dispatch impls
// =====================================================================

impl ProvidesRegistryState for ClientState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![SeatState, OutputState];
}

impl ShmHandler for ClientState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl CompositorHandler for ClientState {
    fn scale_factor_changed(
        &mut self,
        conn: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: i32,
    ) {
        self.apply_cursor(conn);
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: u32) {}

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }
}

impl OutputHandler for ClientState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: WlOutput) {
        self.report_output_refresh(&output);
    }
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: WlOutput) {
        self.report_output_refresh(&output);
    }
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
}

impl Dispatch<WlCallback, ()> for ClientState {
    fn event(
        state: &mut Self,
        callback: &WlCallback,
        event: <WlCallback as Proxy>::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_callback::Event::Done { .. } = event {
            let id = callback.id();
            if !state.rt.callbacks().complete(&id) {
                state.failed(ClientError::UnarmedCallback(id));
            }
        }
    }
}

impl Dispatch<WlBuffer, ()> for ClientState {
    fn event(
        state: &mut Self,
        buffer: &WlBuffer,
        event: <WlBuffer as Proxy>::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wayland_client::protocol::wl_buffer::Event::Release) {
            state.rt.buffers().note_release(buffer);
        }
    }
}

macro_rules! noop_dispatch {
    ($($ty:ty),+ $(,)?) => {
        $(impl Dispatch<$ty, ()> for ClientState {
            fn event(
                _: &mut Self,
                _: &$ty,
                _: <$ty as Proxy>::Event,
                (): &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {}
        })+
    };
}

noop_dispatch!(
    WlSurface,
    WlRegion,
    WlSubcompositor,
    WlSubsurface,
    ZwpLinuxDmabufV1,
    ZwpLinuxBufferParamsV1,
    WpViewporter,
    WpViewport,
    WpFractionalScaleManagerV1,
);

#[cfg(feature = "kde-palette")]
noop_dispatch!(
    OrgKdeKwinServerDecorationPaletteManager,
    OrgKdeKwinServerDecorationPalette,
);

delegate_dispatch2!(ClientState);
delegate_registry!(ClientState);
