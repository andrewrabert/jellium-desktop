use std::ffi::c_void;
use std::num::NonZeroI32;
use std::os::fd::AsFd;

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

use jfn_color::Rgb;
use parking_lot::Mutex;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{Notify, watch};

use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::csd_frame::WindowState;
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::xdg::window::{
    self as sctk_window, Window, WindowConfigure, WindowHandler,
};
use smithay_client_toolkit::shell::xdg::{XdgShell, XdgSurface as _};
use smithay_client_toolkit::shm::CreatePoolError;
use smithay_client_toolkit::shm::slot::{ActivateSlotError, Buffer as SlotBuffer, SlotPool};
use smithay_client_toolkit::{delegate_dispatch2, delegate_registry, registry_handlers};
use wayland_client::backend::WaylandError;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{
    wl_output::{Transform, WlOutput},
    wl_seat::WlSeat,
    wl_shm::WlShm,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, DispatchError, EventQueue, Proxy, QueueHandle};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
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

use jfn_platform_abi::{DetachError, EffectiveDecorations, PlatformError, WindowDecorations};
use jfn_playback::Shutdown;
use jfn_playback::lifecycle::LifecycleEvent;

use crate::app_conn::AppDisplayError;
use crate::input::SeatShared;
use crate::runtime::WlRuntime;
use crate::scale_probe::ScaleProbeError;
use crate::window_state::{PublishError, WindowSize};
use crate::wl_state::{
    DrawError, InitError, OverlayEventError, ShmGlobal, advertised, bind_error, new_slot_pool,
};

#[derive(Debug, thiserror::Error)]
pub enum RootError {
    #[error("app display: {0}")]
    Display(#[from] AppDisplayError),
    #[error(transparent)]
    Globals(#[from] InitError),
    #[error("the root window has already been created")]
    AlreadyCreated,
    #[error("the root surface has no wl_proxy")]
    NoProxy,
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
    #[error(transparent)]
    Overlay(#[from] OverlayEventError),
    #[error("the compositor configured a window extent out of range: {0}")]
    ConfiguredExtent(#[source] std::num::TryFromIntError),
}

const APP_ID: &str = "net.nullsum.JelliumDesktop";
const TITLE: &str = "Jellium Desktop";

// Background behind the video/overlay, matching kBgColor (0x101010).
const BG: [u8; 3] = [0x10, 0x10, 0x10];

const DEFAULT_W: i32 = 1280;
const DEFAULT_H: i32 = 720;

/// The user's explicit decoration preference; `Auto` sends no `set_mode`, so
/// the compositor's preferred mode (delivered in the decoration configure)
/// decides.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
#[repr(u8)]
enum DecorationRequest {
    Auto = 0,
    ClientSide = 1,
    ServerSide = 2,
}

impl DecorationRequest {
    const fn to_sctk(self) -> sctk_window::WindowDecorations {
        match self {
            Self::Auto => sctk_window::WindowDecorations::ServerDefault,
            Self::ClientSide => sctk_window::WindowDecorations::RequestClient,
            Self::ServerSide => sctk_window::WindowDecorations::RequestServer,
        }
    }
}

/// The root window's cross-thread surface: everything the dispatch thread
/// shares with its requesters. The thread's own `RootState` stays on its stack.
pub struct RootShared {
    decoration_request: Mutex<DecorationRequest>,
    effective: EffectiveState,
    boot: Mutex<BootGeometry>,
    /// Ended by a request that cannot be queued.
    shutdown: Shutdown,
    commands_tx: UnboundedSender<WindowCommand>,
    /// Drained only by the root thread; the lock is what lets the receiver
    /// live beside its sender in this shared struct.
    commands_rx: Mutex<UnboundedReceiver<WindowCommand>>,
    /// Wakes the root thread out of its wait. A wake with nobody waiting is
    /// kept as a permit, so one raised before the thread waits is not lost.
    wake: Notify,
    /// Coalesced request for one root commit; every producer that needs to
    /// present latches it and the root thread drains it once per pass.
    pending_present: AtomicBool,
    root_surface: OnceLock<RootSurfaceHandle>,
    /// The toplevel, parked for the life of the process. SCTK's `Window`
    /// destroys the root `wl_surface` when its last handle drops, and the CEF
    /// and mpv subsurfaces name that surface as their parent — so one handle
    /// must outlive the root thread's `RootState`.
    window: OnceLock<Window>,
    thread: OnceLock<RootThread>,
}

#[derive(Copy, Clone)]
struct BootGeometry {
    w: i32,
    h: i32,
    maximized: bool,
}

impl RootShared {
    pub(crate) fn new(shutdown: Shutdown) -> Self {
        let (commands_tx, commands_rx) = unbounded_channel();
        Self {
            shutdown,
            decoration_request: Mutex::new(DecorationRequest::Auto),
            effective: EffectiveState(Mutex::new(EffectiveDecorations::ClientSide)),
            boot: Mutex::new(BootGeometry {
                w: DEFAULT_W,
                h: DEFAULT_H,
                maximized: false,
            }),
            commands_tx,
            commands_rx: Mutex::new(commands_rx),
            wake: Notify::new(),
            pending_present: AtomicBool::new(false),
            root_surface: OnceLock::new(),
            window: OnceLock::new(),
            thread: OnceLock::new(),
        }
    }

    fn decoration_request(&self) -> DecorationRequest {
        *self.decoration_request.lock()
    }

    pub(crate) fn set_decorations(&self, configured: Option<WindowDecorations>) {
        let request = match configured {
            None => DecorationRequest::Auto,
            Some(WindowDecorations::Csd) => DecorationRequest::ClientSide,
            Some(_) => DecorationRequest::ServerSide,
        };
        *self.decoration_request.lock() = request;
    }

    pub(crate) fn effective_decorations(&self) -> EffectiveDecorations {
        self.effective.load()
    }

    pub(crate) fn set_boot_geometry(&self, w: i32, h: i32, maximized: bool) {
        let mut boot = self.boot.lock();
        if let Some(size) = crate::window_state::WindowSize::new(w, h) {
            boot.w = size.w();
            boot.h = size.h();
        }
        boot.maximized = maximized;
    }

    fn boot_geometry(&self) -> BootGeometry {
        *self.boot.lock()
    }

    pub(crate) fn window(&self) -> Option<&Window> {
        self.window.get()
    }

    pub(crate) fn root_surface_handle(&self) -> Option<RootSurfaceHandle> {
        self.root_surface.get().copied()
    }

    pub(crate) fn wake(&self) {
        self.wake.notify_one();
    }

    /// Queue a request for the root thread and wake it. Sending and waking are
    /// one operation so a queued request can't sit unnoticed.
    fn send(&self, cmd: WindowCommand) {
        if let Err(error) = self.commands_tx.send(cmd) {
            self.shutdown
                .fail(PlatformError::new("Wayland root window request", error));
        }
        self.wake();
    }

    pub(crate) fn start_move(&self, seat: &SeatShared) {
        self.send(WindowCommand::Move {
            serial: seat.last_button_serial(),
        });
    }

    pub(crate) fn start_resize(&self, seat: &SeatShared, edge: u32) {
        self.send(WindowCommand::Resize {
            serial: seat.last_button_serial(),
            edge,
        });
    }

    pub(crate) fn set_fullscreen(&self, on: bool) {
        self.send(WindowCommand::Fullscreen(ModeRequest::Set(on)));
    }

    pub(crate) fn toggle_fullscreen(&self) {
        self.send(WindowCommand::Fullscreen(ModeRequest::Toggle));
    }

    pub(crate) fn toggle_maximize(&self) {
        self.send(WindowCommand::Maximized(ModeRequest::Toggle));
    }

    pub(crate) fn set_minimized(&self) {
        self.send(WindowCommand::Minimize);
    }

    pub(crate) fn follow_theme_color(&self, theme_color: watch::Receiver<Rgb>) {
        self.send(WindowCommand::FollowThemeColor(theme_color));
    }

    pub(crate) fn request_present(&self) {
        self.pending_present.store(true, Ordering::Release);
        self.wake();
    }
}

/// The decoration mode in effect. `ClientSide` until a decoration configure
/// — or, absent the decoration protocol, an explicit server-side request —
/// grants otherwise.
struct EffectiveState(Mutex<EffectiveDecorations>);

impl EffectiveState {
    fn load(&self) -> EffectiveDecorations {
        *self.0.lock()
    }

    /// Returns true when the stored value changed.
    fn store(&self, mode: EffectiveDecorations) -> bool {
        std::mem::replace(&mut *self.0.lock(), mode) != mode
    }
}

struct RootState {
    rt: &'static WlRuntime,
    registry_state: RegistryState,
    output_state: OutputState,
    conn: Connection,
    window: Window,
    decorations_negotiated: bool,
    // Single-owner protocol objects for window-control commands, owned by this
    // thread. `seat` also drives interactive move/resize grabs.
    seat: Option<WlSeat>,
    #[cfg(feature = "kde-palette")]
    palette: Option<OrgKdeKwinServerDecorationPalette>,
    shm_pool: SlotPool,
    viewport: WpViewport,
    bg: [u8; 3],
    theme_color: watch::Receiver<Rgb>,
    // Held alive so the compositor keeps delivering preferred_scale.
    #[allow(dead_code)]
    frac_mgr: Option<WpFractionalScaleManagerV1>,
    #[allow(dead_code)]
    frac_scale: Option<WpFractionalScaleV1>,

    pending_w: Option<NonZeroI32>,
    pending_h: Option<NonZeroI32>,
    mode: crate::window_state::WindowMode,
    suspended: bool,
    floating: FloatingRestore,
    presentation: Presentation,
    handled: Result<(), RootError>,
    pre_fs_maximized: bool,
    stop: Arc<AtomicBool>,
}

impl RootState {
    fn surface(&self) -> &WlSurface {
        self.window.wl_surface()
    }
}

mod floating_restore {
    use crate::window_state::{WindowMode, WindowSize};

    #[derive(Clone, Copy)]
    pub(super) struct FloatingRestore(Option<WindowSize>);

    impl FloatingRestore {
        pub(super) const EMPTY: Self = Self(None);

        pub(super) const fn size(self) -> Option<WindowSize> {
            self.0
        }

        pub(super) fn record(&mut self, mode: WindowMode, w: i32, h: i32) {
            if mode.uses_floating_restore() {
                self.0 = WindowSize::new(w, h);
            }
        }
    }
}
use floating_restore::FloatingRestore;

/// Buffer attach/commit take a [`Presented`], mintable only by [`acked`] from a
/// [`WindowConfigure`] — so "never commit a buffer before acking a configure" is
/// a type error rather than a review comment.
mod present_cap {
    use super::WindowConfigure;

    #[derive(Clone, Copy)]
    pub(super) struct Presented(());

    pub(super) const fn acked(_: &WindowConfigure) -> Presented {
        Presented(())
    }
}
use present_cap::Presented;

enum Presentation {
    Unconfigured,
    Configured(Presented),
    Mapped {
        present: Presented,
        size: WindowSize,
        background: SlotBuffer,
    },
}

impl Presentation {
    const fn size(&self) -> Option<WindowSize> {
        match self {
            Self::Unconfigured | Self::Configured(_) => None,
            Self::Mapped { size, .. } => Some(*size),
        }
    }

    fn configured(&mut self, acked: Presented) {
        match self {
            Self::Unconfigured | Self::Configured(_) => *self = Self::Configured(acked),
            Self::Mapped { present, .. } => *present = acked,
        }
    }
}

/// Pure presentation state machine. Given what the root window currently
/// knows — mapped or not, pending configure or not, scale known or not, and
/// the resolvable logical size — [`presentation::plan`] decides the next step.
/// All Wayland I/O and cross-subsystem notifications stay in the effect layer
/// ([`RootState::try_present`] / [`RootState::execute_present`]).
mod presentation {
    use std::num::NonZeroI32;

    use crate::window_state::{WindowMode, WindowSize};

    /// Everything `plan` needs, free of protocol objects so it is unit-testable.
    #[derive(Clone, Copy)]
    pub(super) struct Inputs {
        pub(super) mapped: bool,
        pub(super) pending_configure: bool,
        pub(super) size: Option<WindowSize>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Step {
        /// Nothing presentable: no configure yet, or no resolvable size.
        Wait,
        /// Consume the pending configure (if any), update geometry, and request
        /// the root commit.
        Present,
    }

    pub(super) const fn plan(i: Inputs) -> Step {
        // Never commit a buffer before a configure was acked (protocol
        // violation); before the first map that means waiting for one.
        if !i.pending_configure && !i.mapped {
            return Step::Wait;
        }
        if i.size.is_none() {
            return Step::Wait;
        }
        Step::Present
    }

    pub(super) fn resolve_logical_size(
        pending: (Option<NonZeroI32>, Option<NonZeroI32>),
        cur: Option<WindowSize>,
        floating: Option<WindowSize>,
        mode: WindowMode,
    ) -> Option<WindowSize> {
        let pick =
            |pending: Option<NonZeroI32>, cur: Option<i32>, floating: Option<i32>| -> Option<i32> {
                pending.map_or_else(
                    || {
                        if mode.uses_floating_restore() {
                            floating
                        } else {
                            cur.or(floating)
                        }
                    },
                    |p| Some(p.get()),
                )
            };
        let w = pick(
            pending.0,
            cur.map(super::super::window_state::WindowSize::w),
            floating.map(super::super::window_state::WindowSize::w),
        )?;
        let h = pick(
            pending.1,
            cur.map(super::super::window_state::WindowSize::h),
            floating.map(super::super::window_state::WindowSize::h),
        )?;
        WindowSize::new(w, h)
    }
}
use presentation::resolve_logical_size;

impl RootState {
    fn resolve_logical(&self) -> Option<WindowSize> {
        resolve_logical_size(
            (self.pending_w, self.pending_h),
            self.presentation.size(),
            self.floating.size(),
            self.mode,
        )
    }

    /// Effect layer around the pure [`presentation::plan`]: gathers inputs and
    /// runs the decided step's Wayland I/O and notifications. May run inside an
    /// event callback, so it must never block.
    fn try_present(&mut self) -> Result<(), RootError> {
        let size = self.resolve_logical();
        let step = presentation::plan(presentation::Inputs {
            mapped: matches!(self.presentation, Presentation::Mapped { .. }),
            pending_configure: matches!(self.presentation, Presentation::Configured(_)),
            size,
        });
        match (step, size) {
            (presentation::Step::Present, Some(size)) => self.execute_present(size),
            (presentation::Step::Present, None) | (presentation::Step::Wait, _) => Ok(()),
        }
    }

    fn execute_present(&mut self, size: WindowSize) -> Result<(), RootError> {
        let (w, h) = (size.w(), size.h());
        self.rt
            .window()
            .representable(size)
            .map_err(|source| PublishError::Extent { w, h, source })?;

        match &mut self.presentation {
            Presentation::Unconfigured => return Ok(()),
            Presentation::Configured(present) => {
                let present = *present;
                let background = self.attach_background()?;
                self.presentation = Presentation::Mapped {
                    present,
                    size,
                    background,
                };
                tracing::info!(target: "Main", "root window: first configure {w}x{h} (app toplevel is live)");
            }
            Presentation::Mapped { size: shown, .. } => *shown = size,
        }
        // Never commit the root here: the loop's latch drain issues the one root
        // commit that presents geometry with the overlay/video subtree.
        self.window.xdg_surface().set_window_geometry(0, 0, w, h);
        self.viewport.set_destination(w, h);
        crate::wl_state::damage_all(self.surface());
        self.floating.record(self.mode, w, h);

        // Pass logical (not physical) size: mpv and the overlay apply scale
        // themselves, so a physical size here would double-scale.
        self.rt.proxy().set_window_size(size);
        self.rt.window().publish(self.rt, size, self.mode)?;

        self.rt
            .root()
            .pending_present
            .store(true, Ordering::Release);
        Ok(())
    }

    fn present_transaction(&self, _present: Presented) {
        self.surface().commit();
    }

    fn set_theme_color(&mut self, color: Rgb) -> Result<(), RootError> {
        let [_, r, g, b] = color.packed().to_be_bytes();
        let bg = [r, g, b];
        if bg != self.bg {
            self.bg = bg;
            if matches!(self.presentation, Presentation::Mapped { .. }) {
                let repainted = self.attach_background()?;
                if let Presentation::Mapped { background, .. } = &mut self.presentation {
                    *background = repainted;
                }
                crate::wl_state::damage_all(self.surface());
                self.rt.root().request_present();
            }
        }
        #[cfg(feature = "kde-palette")]
        if let Some(titlebar) = &self.palette {
            crate::kde_palette::set_color(self.rt, titlebar, color)?;
        }
        Ok(())
    }

    fn attach_background(&mut self) -> Result<SlotBuffer, RootError> {
        let [r, g, b] = self.bg;
        let background = crate::wl_state::draw_argb8888(&mut self.shm_pool, 1, 1, |dst| {
            // ARGB8888 little-endian byte order = [B, G, R, A].
            dst.copy_from_slice(&[b, g, r, 0xFF]);
            Ok(())
        })?;
        background.attach_to(self.surface())?;
        Ok(background)
    }
}

/// Opaque handle to the app root `wl_surface`, carrying the live `wl_proxy`
/// pointer — the only representation valid across the two wayland-client
/// `Backend`s that share this one `wl_display` — so `wl_state` can rebuild the
/// surface under its own `Backend` via `ObjectId::from_ptr`.
#[derive(Copy, Clone)]
pub struct RootSurfaceHandle(std::ptr::NonNull<c_void>);

// Process-lifetime `wl_proxy` owned by the root thread; the handle only
// republishes it for reconstruction and never destroys it.
unsafe impl Send for RootSurfaceHandle {}
unsafe impl Sync for RootSurfaceHandle {}

impl RootSurfaceHandle {
    pub(crate) const fn as_ptr(self) -> *mut c_void {
        self.0.as_ptr()
    }
}

// Window-control requests queued here and applied on the root thread by
// `apply_command`. The toplevel/seat proxies are single-owner and live on that
// thread, so requests cross this queue rather than caching proxy clones that
// could be used after teardown. Move/resize carry the input serial captured at
// request time. Mode toggles resolve against `RootState.mode` on that thread
// — its sole mutator/reader — so a configure can't flip the mode between the
// read and the protocol request.
enum WindowCommand {
    Move { serial: u32 },
    Resize { serial: u32, edge: u32 },
    Fullscreen(ModeRequest),
    Maximized(ModeRequest),
    Minimize,
    FollowThemeColor(watch::Receiver<Rgb>),
}

/// A requested window mode: explicit, or the opposite of the current one.
#[derive(Copy, Clone)]
enum ModeRequest {
    Set(bool),
    Toggle,
}

impl ModeRequest {
    const fn resolve(self, current: bool) -> bool {
        match self {
            Self::Set(on) => on,
            Self::Toggle => !current,
        }
    }
}

fn apply_command(state: &mut RootState, cmd: WindowCommand) -> Result<(), RootError> {
    use crate::window_state::WindowMode;
    match cmd {
        WindowCommand::Move { serial } => {
            let seat = state.seat.as_ref().ok_or(RootError::NoSeat("move"))?;
            state.window.move_(seat, serial);
        }
        WindowCommand::Resize { serial, edge } => {
            let seat = state.seat.as_ref().ok_or(RootError::NoSeat("resize"))?;
            let edge = xdg_toplevel::ResizeEdge::try_from(edge)
                .map_err(|()| RootError::ResizeEdge(edge))?;
            state.window.resize(seat, serial, edge);
        }
        WindowCommand::Fullscreen(request) => {
            let on = request.resolve(matches!(state.mode, WindowMode::Fullscreen));
            apply_fullscreen(state, on);
        }
        WindowCommand::Maximized(request) => {
            if request.resolve(matches!(state.mode, WindowMode::Maximized)) {
                state.window.set_maximized();
            } else {
                state.window.unset_maximized();
            }
        }
        WindowCommand::Minimize => state.window.set_minimized(),
        WindowCommand::FollowThemeColor(theme_color) => state.theme_color = theme_color,
    }
    Ok(())
}

fn apply_fullscreen(state: &mut RootState, on: bool) {
    if on {
        // A fullscreen-enter received while already fullscreen must not overwrite
        // the saved restore mode, so capture it only when entering from another mode.
        if !matches!(state.mode, crate::window_state::WindowMode::Fullscreen) {
            state.pre_fs_maximized =
                matches!(state.mode, crate::window_state::WindowMode::Maximized);
        }
        state.window.set_fullscreen(None);
    } else {
        state.window.unset_fullscreen();
        // The compositor need not restore the pre-fullscreen maximized state, so
        // re-request it (the final mode is still confirmed via a configure).
        if state.pre_fs_maximized {
            state.window.set_maximized();
            state.pre_fs_maximized = false;
        }
    }
}

// The root `wl_surface.commit` is issued by exactly one owner — this dispatch
// thread. Every other producer (CEF paint paths, mpv) that needs to present
// requests it here, so geometry, overlay and video always land in one
// uninterruptible root commit; no other thread can commit the root between a
// geometry change and its children.
// Teardown handle for the dispatch thread. Without it the thread sleeps in
// its wait holding a `wl_display` read barrier; when no video ever played the
// display is quiet, so the barrier is never released and mpv's VO-teardown
// roundtrip hangs forever. `cleanup` signals + joins before that roundtrip.
struct RootThread {
    stop: Arc<AtomicBool>,
    handle: Mutex<Option<JoinHandle<Result<(), RootError>>>>,
}
/// Stop and join the dispatch thread, releasing its `wl_display` read barrier.
/// Must run before mpv's VO teardown, or that roundtrip deadlocks on the barrier.
/// An error is what ended that thread, its panic included.
pub fn cleanup(rt: &'static WlRuntime) -> Result<(), DetachError> {
    let Some(t) = rt.root().thread.get() else {
        return Ok(());
    };
    t.stop.store(true, Ordering::Relaxed);
    rt.root().wake();
    let handle = t.handle.lock().take();
    handle.map_or(Ok(()), |thread| {
        DetachError::finished("Wayland root window", thread.join())
    })
}

struct Required {
    compositor: CompositorState,
    shm: ShmGlobal,
    xdg_shell: XdgShell,
    viewporter: WpViewporter,
}

fn bind_required(
    globals: &wayland_client::globals::GlobalList,
    qh: &QueueHandle<RootState>,
) -> Result<Required, InitError> {
    Ok(Required {
        compositor: CompositorState::bind(globals, qh).map_err(bind_error("wl_compositor"))?,
        shm: ShmGlobal::new(globals.bind(qh, 1..=1, ()).map_err(bind_error("wl_shm"))?),
        xdg_shell: XdgShell::bind(globals, qh).map_err(bind_error("xdg_wm_base"))?,
        viewporter: globals
            .bind(qh, 1..=1, ())
            .map_err(bind_error("wp_viewporter"))?,
    })
}

pub async fn ensure_started(rt: &'static WlRuntime) -> Result<(), RootError> {
    let display = crate::app_conn::app_display(rt)?;

    let backend =
        unsafe { wayland_backend::client::Backend::from_foreign_display(display.as_ptr().cast()) };
    let conn = Connection::from_backend(backend);
    let (globals, queue) = registry_queue_init::<RootState>(&conn).map_err(InitError::from)?;
    let qh = queue.handle();

    let Required {
        compositor,
        shm,
        xdg_shell,
        viewporter,
    } = bind_required(&globals, &qh)?;
    let decoration_request = rt.root().decoration_request();
    let window = xdg_shell.create_window(
        compositor.create_surface(&qh),
        decoration_request.to_sctk(),
        &qh,
    );
    let surface = window.wl_surface().clone();
    // Publish the root wl_proxy so wl_state can parent its CEF overlay under
    // this surface.
    let proxy = std::ptr::NonNull::new(surface.id().as_ptr().cast()).ok_or(RootError::NoProxy)?;
    rt.root()
        .root_surface
        .set(RootSurfaceHandle(proxy))
        .map_err(|_| RootError::AlreadyCreated)?;
    window.set_title(TITLE);
    window.set_app_id(APP_ID);

    let boot = rt.root().boot_geometry();
    if boot.maximized {
        window.set_maximized();
    }

    let viewport = viewporter.get_viewport(&surface, &qh, ());

    let FractionalScale {
        manager: frac_mgr,
        scale: frac_scale,
    } = bind_fractional_scale(rt, &globals, &qh, &surface).await?;
    let decorations_negotiated = negotiate_decorations(rt, &globals, decoration_request);

    #[cfg(feature = "kde-palette")]
    let palette: Option<OrgKdeKwinServerDecorationPalette> = advertised(
        globals.bind::<OrgKdeKwinServerDecorationPaletteManager, _, _>(&qh, 1..=1, ()),
        "org_kde_kwin_server_decoration_palette_manager",
    )?
    .map(|manager| manager.create(&surface, &qh, ()));
    #[cfg(feature = "kde-palette")]
    if palette.is_some() {
        crate::kde_palette::init(rt)?;
    }

    let seat: Option<WlSeat> = advertised(globals.bind(&qh, 1..=8, ()), "wl_seat")?;

    window
        .xdg_surface()
        .set_window_geometry(0, 0, boot.w, boot.h);
    // A commit with no buffer, to elicit the first `xdg_surface.configure`. It
    // must not wait for a scale: some compositors send `preferred_scale` only
    // in response to a commit.
    surface.commit();

    rt.root()
        .window
        .set(window.clone())
        .map_err(|_| RootError::AlreadyCreated)?;

    let stop = Arc::new(AtomicBool::new(false));
    let mut floating = FloatingRestore::EMPTY;
    floating.record(crate::window_state::WindowMode::Floating, boot.w, boot.h);

    let state = RootState {
        rt,
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        conn: conn.clone(),
        window,
        decorations_negotiated,
        seat,
        #[cfg(feature = "kde-palette")]
        palette,
        shm_pool: new_slot_pool(&shm)?,
        viewport,
        bg: BG,
        theme_color: watch::channel(Rgb::from_packed(0)).1,
        frac_mgr,
        frac_scale,
        pending_w: None,
        pending_h: None,
        mode: crate::window_state::WindowMode::Floating,
        suspended: false,
        floating,
        presentation: Presentation::Unconfigured,
        handled: Ok(()),
        pre_fs_maximized: false,
        stop: stop.clone(),
    };

    spawn_root_thread(rt, conn, queue, state, stop)
}

/// The fractional-scale objects for the root surface, when the compositor
/// offers the protocol.
struct FractionalScale {
    manager: Option<WpFractionalScaleManagerV1>,
    scale: Option<WpFractionalScaleV1>,
}

/// Binds fractional scale for `surface` and seeds the window's scale from the
/// scale probe.
async fn bind_fractional_scale(
    rt: &'static WlRuntime,
    globals: &wayland_client::globals::GlobalList,
    qh: &QueueHandle<RootState>,
    surface: &WlSurface,
) -> Result<FractionalScale, RootError> {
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
    let probed =
        crate::scale_probe::scale_probed(crate::scale_probe::ProbeTarget::FirstOutput).await;
    match probed {
        Ok(scale) => rt.window().seed_scale(scale),
        Err(ScaleProbeError::NoUsableOutput) if manager.is_some() => {
            tracing::info!(
                target: "Main",
                "root window: no output stated a scale; waiting for preferred_scale"
            );
        }
        Err(e) => return Err(e.into()),
    }
    Ok(FractionalScale { manager, scale })
}

/// Whether the decoration protocol will negotiate the mode. Without it a
/// server-side request is honored blind — no titlebar is drawn — and anything
/// else stays client-side.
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
            rt.root().effective.store(EffectiveDecorations::ServerSide);
        } else {
            tracing::warn!(target: "Main", "root window: no zxdg_decoration_manager_v1; client-side decorations");
        }
    }
    negotiated
}

fn spawn_root_thread(
    rt: &'static WlRuntime,
    conn: Connection,
    queue: EventQueue<RootState>,
    state: RootState,
    stop: Arc<AtomicBool>,
) -> Result<(), RootError> {
    let handle = thread::Builder::new()
        .name("wl-root".into())
        .spawn(move || root_loop(&conn, queue, state))?;
    rt.root()
        .thread
        .set(RootThread {
            stop,
            handle: Mutex::new(Some(handle)),
        })
        .map_err(|_| RootError::AlreadyCreated)
}

// Apply queued window-control requests. Runs on the root thread each
// iteration before it waits, so a request enqueued while it was busy is
// serviced without waiting for another event.
fn service_root_requests(state: &mut RootState) -> Result<bool, RootError> {
    let mut applied = false;
    // The receiver lock is released before each command is applied, so a
    // command queued by an applied command's own effects is serviced in this
    // same pass.
    let root: &'static RootShared = state.rt.root();
    loop {
        let Ok(cmd) = root.commands_rx.lock().try_recv() else {
            break;
        };
        applied = true;
        apply_command(state, cmd)?;
    }
    Ok(applied)
}

impl RootState {
    /// Repeats the pre-wait steps until none makes progress: one step's
    /// effects can be work for another.
    fn settle(&mut self) -> Result<(), RootError> {
        loop {
            let mut progressed = false;
            // An event handler may have queued a command during dispatch.
            progressed |= service_root_requests(self)?;
            // An event handler may have raised the latch during dispatch.
            // An unmapped window leaves the request latched.
            if let Presentation::Mapped { present, .. } = self.presentation
                && self
                    .rt
                    .root()
                    .pending_present
                    .swap(false, Ordering::Acquire)
            {
                self.present_transaction(present);
                progressed = true;
            }
            if !progressed {
                break;
            }
        }
        match self.conn.flush() {
            // The compositor is behind on our requests; the next turn flushes
            // again.
            Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
            flushed => flushed.map_err(RootError::from),
        }
    }
}

/// Dispatch everything already queued for the root queue.
fn dispatch_queued(
    queue: &mut EventQueue<RootState>,
    state: &mut RootState,
) -> Result<(), RootError> {
    loop {
        let dispatched = queue.dispatch_pending(state)?;
        std::mem::replace(&mut state.handled, Ok(()))?;
        // This thread is the sole reader of the shared display; the read that
        // woke us distributed events to every queue on it. Pump the CEF
        // overlay queue so its `wl_buffer.release` events are processed and
        // retired buffers get destroyed.
        crate::wl_state::pump_events(state.rt)?;
        if dispatched == 0 {
            return Ok(());
        }
    }
}

// Drives the root queue with prepare_read, wait, read: other readers share the
// display fd, and a blocking dispatch here would deadlock them. The prepared
// read is dropped when a wake arrives first, which releases the `wl_display`
// read barrier at shutdown.
async fn drive(
    conn: &Connection,
    queue: &mut EventQueue<RootState>,
    state: &mut RootState,
) -> Result<(), RootError> {
    let root: &'static RootShared = state.rt.root();
    // A dup of the display fd, so dropping the registration leaves the
    // connection's fd open.
    let fd = conn.as_fd().try_clone_to_owned().and_then(|fd| {
        // SAFETY: the registration owns the dup, so the fd stays open until
        // the registration drops.
        unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }
            .map_err(std::io::Error::from)
    })?;
    loop {
        state.settle()?;
        if state.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        // No guard means events are already queued: handle them instead of
        // waiting on the socket.
        let Some(guard) = queue.prepare_read() else {
            dispatch_queued(queue, state)?;
            continue;
        };
        tokio::select! {
            () = root.wake.notified() => drop(guard),
            Ok(()) = state.theme_color.changed() => {
                drop(guard);
                let color = *state.theme_color.borrow_and_update();
                state.set_theme_color(color)?;
            }
            ready = fd.readable() => {
                let mut ready = ready?;
                match guard.read() {
                    Ok(_) => {}
                    // Another reader on the shared display got there first.
                    Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e.into()),
                }
                // tokio reports readiness once per arrival, so it is cleared
                // only once the socket is seen empty.
                if let Ok(Err(e)) =
                    ready.try_io(|fd| crate::input::socket_pending(fd.get_ref()))
                {
                    return Err(e.into());
                }
                dispatch_queued(queue, state)?;
            }
        }
    }
}

fn root_loop(
    conn: &Connection,
    mut queue: EventQueue<RootState>,
    mut state: RootState,
) -> Result<(), RootError> {
    let driven = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .map_err(RootError::from)
        .and_then(|runtime| runtime.block_on(drive(conn, &mut queue, &mut state)));
    // This loop is the only dispatcher of compositor acknowledgements; once it
    // is gone none can ever resolve, so every waiter is released here.
    state.rt.callbacks().close();
    // Do not drain the bg's release here: this thread shares the wl_display fd
    // with the other readers, so a blocking roundtrip would deadlock them.
    state.presentation = Presentation::Unconfigured;
    driven.inspect_err(|_| state.rt.playback().shutdown().request())
}

/// Scaling is owned by `wp_fractional_scale_v1`, which SCTK does not implement,
/// so every compositor callback here is deliberately inert.
impl CompositorHandler for RootState {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: i32,
    ) {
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

impl RootState {
    fn report_output_refresh(&self, output: &WlOutput) {
        // `wl_output`'s mode refresh is in mHz.
        if let Some(refresh) = self
            .output_state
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

impl OutputHandler for RootState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: WlOutput) {
        self.report_output_refresh(&output);
    }
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: WlOutput) {
        self.report_output_refresh(&output);
    }
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
}

impl WindowHandler for RootState {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.rt.playback().shutdown().request();
    }

    /// SCTK has already acked the serial and coalesced the toplevel size,
    /// states, and decoration mode into `configure`.
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &Window,
        configure: WindowConfigure,
        _: u32,
    ) {
        if self.handled.is_err() {
            return;
        }
        let (w, h) = configure.new_size;
        let extents = w
            .map(NonZeroI32::try_from)
            .transpose()
            .and_then(|w| Ok((w, h.map(NonZeroI32::try_from).transpose()?)));
        (self.pending_w, self.pending_h) = match extents {
            Ok(extents) => extents,
            Err(e) => {
                self.handled = Err(RootError::ConfiguredExtent(e));
                return;
            }
        };

        self.mode = if configure.is_fullscreen() {
            crate::window_state::WindowMode::Fullscreen
        } else if configure.is_maximized() {
            crate::window_state::WindowMode::Maximized
        } else if configure.state.intersects(WindowState::TILED) {
            // Any single tiled edge means compositor-tiled; `is_tiled` demands
            // all four.
            crate::window_state::WindowMode::Tiled
        } else {
            crate::window_state::WindowMode::Floating
        };

        let suspended = configure.state.contains(WindowState::SUSPENDED);
        if suspended != self.suspended {
            self.suspended = suspended;
            self.rt
                .playback()
                .lifecycle()
                .report(LifecycleEvent::Visible(!suspended));
        }

        // Absent the decoration protocol SCTK reports its client-side default,
        // which would overwrite the boot-time decision.
        if self.decorations_negotiated {
            let effective = match configure.decoration_mode {
                sctk_window::DecorationMode::Client => EffectiveDecorations::ClientSide,
                sctk_window::DecorationMode::Server => EffectiveDecorations::ServerSide,
            };
            if self.rt.root().effective.store(effective) {
                tracing::info!(target: "Main", "decorations: compositor set {effective:?}");
            }
        }

        self.presentation.configured(present_cap::acked(&configure));
        self.handled = self.try_present();
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for RootState {
    fn event(
        state: &mut Self,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            if state.handled.is_err() {
                return;
            }
            let Some(scale) = crate::scale::Scale120::from_wire(scale) else {
                state.handled = Err(RootError::PreferredScale(scale));
                return;
            };
            state.rt.window().report_scale(scale);
            // Scale arrives without a configure (output change, or the first
            // scale completing a withheld configure), so drive a present here too.
            state.handled = state.try_present();
        }
    }
}

macro_rules! noop_dispatch {
    ($($ty:ty),+ $(,)?) => {
        $(impl Dispatch<$ty, ()> for RootState {
            fn event(
                _: &mut Self,
                _: &$ty,
                _: <$ty as Proxy>::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {}
        })+
    };
}

noop_dispatch!(
    WlShm,
    WpViewporter,
    WpViewport,
    WpFractionalScaleManagerV1,
    WlSeat,
);

#[cfg(feature = "kde-palette")]
impl Dispatch<OrgKdeKwinServerDecorationPaletteManager, ()> for RootState {
    fn event(
        _: &mut Self,
        _: &OrgKdeKwinServerDecorationPaletteManager,
        _: <OrgKdeKwinServerDecorationPaletteManager as Proxy>::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(feature = "kde-palette")]
impl Dispatch<OrgKdeKwinServerDecorationPalette, ()> for RootState {
    fn event(
        _: &mut Self,
        _: &OrgKdeKwinServerDecorationPalette,
        _: <OrgKdeKwinServerDecorationPalette as Proxy>::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl ProvidesRegistryState for RootState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState];
}

delegate_dispatch2!(RootState);
delegate_registry!(RootState);

#[cfg(test)]
mod tests {
    use super::ModeRequest;
    use super::presentation::{Inputs, Step, plan};
    use super::resolve_logical_size;
    use crate::window_state::{WindowMode, WindowSize};
    use std::num::NonZeroI32;

    #[test]
    fn set_ignores_the_current_mode_and_toggle_negates_it() {
        for current in [false, true] {
            assert!(ModeRequest::Set(true).resolve(current));
            assert!(!ModeRequest::Set(false).resolve(current));
            assert_eq!(ModeRequest::Toggle.resolve(current), !current);
        }
    }

    fn inputs(mapped: bool, pending_configure: bool, size: bool) -> Inputs {
        Inputs {
            mapped,
            pending_configure,
            size: size.then(|| WindowSize::new(1280, 720)).flatten(),
        }
    }

    #[test]
    fn no_configure_and_unmapped_waits() {
        // Whatever else is known, nothing may happen before the first configure.
        for size in [false, true] {
            assert_eq!(plan(inputs(false, false, size)), Step::Wait);
        }
    }

    #[test]
    fn unresolvable_size_waits() {
        assert_eq!(plan(inputs(false, true, false)), Step::Wait);
        assert_eq!(plan(inputs(true, false, false)), Step::Wait);
    }

    #[test]
    fn presents_once_configured_and_sized() {
        assert_eq!(plan(inputs(false, true, true)), Step::Present);
        assert_eq!(plan(inputs(true, true, true)), Step::Present);
        // Re-present without a new configure (size change after map).
        assert_eq!(plan(inputs(true, false, true)), Step::Present);
    }

    const NONE: (Option<NonZeroI32>, Option<NonZeroI32>) = (None, None);

    fn pending(w: i32, h: i32) -> (Option<NonZeroI32>, Option<NonZeroI32>) {
        (NonZeroI32::new(w), NonZeroI32::new(h))
    }

    fn size(w: i32, h: i32) -> Option<WindowSize> {
        WindowSize::new(w, h)
    }

    #[test]
    fn maximized_without_any_size_uses_floating() {
        assert_eq!(
            resolve_logical_size(NONE, None, size(1280, 720), WindowMode::Maximized),
            size(1280, 720)
        );
        assert_eq!(
            resolve_logical_size(NONE, None, size(1280, 720), WindowMode::Fullscreen),
            size(1280, 720)
        );
    }

    #[test]
    fn tiled_without_any_size_uses_floating() {
        assert_eq!(
            resolve_logical_size(NONE, None, size(1280, 720), WindowMode::Tiled),
            size(1280, 720)
        );
        assert!(!WindowMode::Tiled.uses_floating_restore());
    }

    #[test]
    fn floating_without_compositor_size_uses_floating() {
        assert_eq!(
            resolve_logical_size(NONE, None, size(1280, 720), WindowMode::Floating),
            size(1280, 720)
        );
    }

    #[test]
    fn unmaximize_uses_floating_not_stale_cur() {
        assert_eq!(
            resolve_logical_size(NONE, size(1920, 1080), size(800, 600), WindowMode::Floating),
            size(800, 600)
        );
    }

    #[test]
    fn compositor_size_wins_for_every_mode() {
        for mode in [
            WindowMode::Floating,
            WindowMode::Tiled,
            WindowMode::Maximized,
            WindowMode::Fullscreen,
        ] {
            assert_eq!(
                resolve_logical_size(pending(2560, 1440), size(800, 600), size(1280, 720), mode),
                size(2560, 1440)
            );
        }
    }

    #[test]
    fn last_completed_size_bridges_a_bare_configure() {
        assert_eq!(
            resolve_logical_size(
                NONE,
                size(2560, 1440),
                size(1280, 720),
                WindowMode::Maximized
            ),
            size(2560, 1440)
        );
    }
}
