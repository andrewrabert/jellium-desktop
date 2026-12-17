//! The app's host window and the paint services: their creation, and the atom
//! interning and ARGB visual discovery both need.

use std::sync::Arc;

use arc_swap::ArcSwap;
use parking_lot::Mutex;
use x11rb::connection::Connection as X11rbConnection;
use x11rb::errors::{ConnectError, ConnectionError, ReplyError, ReplyOrIdError};
use x11rb::properties::{WmSizeHints, WmSizeHintsSpecification};
use x11rb::protocol::shm::ConnectionExt as X11rbShmConnection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as X11rbXprotoConnection, CreateWindowAux, EventMask, PropMode,
    Screen, VisualClass, Visualid, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as X11rbWrapperConnection;

use jfn_platform_abi::BootGeometry;
use jfn_playback::CoordinatorHandle;

use crate::mpv_proxy::{EmbedContext, SharedEmbed};
use crate::paint::PaintTier;
use crate::registry::Overlays;
use crate::x11_state::{
    AlreadyInitialized, Atoms, HostServices, PaintServices, PublishedParent, RealDisplay,
    ResizeSync, ScreenNumber,
};

/// Must match `StartupWMClass` in `net.nullsum.JelliumDesktop.desktop` so the
/// DE resolves the window to that desktop file for the taskbar icon.
const WM_CLASS_VALUE: &[u8] = b"net.nullsum.JelliumDesktop\0net.nullsum.JelliumDesktop\0";
const APP_TITLE: &[u8] = b"Jellium Desktop";

fn set_toplevel_identity(
    conn: &RustConnection,
    win: Window,
    atoms: &Atoms,
) -> Result<ResizeSync, HostWindowError> {
    conn.change_property8(
        PropMode::REPLACE,
        win,
        u32::from(AtomEnum::WM_CLASS),
        u32::from(AtomEnum::STRING),
        WM_CLASS_VALUE,
    )?;
    conn.change_property8(
        PropMode::REPLACE,
        win,
        u32::from(AtomEnum::WM_NAME),
        u32::from(AtomEnum::STRING),
        APP_TITLE,
    )?;
    let net_wm_name = intern_atom(conn, b"_NET_WM_NAME")?;
    conn.change_property8(
        PropMode::REPLACE,
        win,
        net_wm_name,
        atoms.utf8_string,
        APP_TITLE,
    )?;

    let sync = setup_sync_counter(conn, win, atoms)?;

    // Keep WM_DELETE_WINDOW; add _NET_WM_SYNC_REQUEST only when the counter is
    // real (all-or-nothing).
    let mut protocols = vec![atoms.wm_delete_window];
    if matches!(sync, ResizeSync::Advertised { .. }) {
        protocols.push(atoms.net_wm_sync_request);
    }
    conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.wm_protocols,
        u32::from(AtomEnum::ATOM),
        &protocols,
    )?;
    conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.net_wm_window_type,
        u32::from(AtomEnum::ATOM),
        &[atoms.net_wm_window_type_normal],
    )?;
    conn.flush()?;
    Ok(sync)
}

/// Create the resize-sync `XSync` counter and set `_NET_WM_SYNC_REQUEST_COUNTER`
/// on the top-level.
fn setup_sync_counter(
    conn: &RustConnection,
    win: Window,
    atoms: &Atoms,
) -> Result<ResizeSync, HostWindowError> {
    use x11rb::protocol::sync::{ConnectionExt as _, Int64};

    match conn.sync_initialize(3, 0) {
        Ok(initialized) => initialized.reply()?,
        Err(ConnectionError::UnsupportedExtension) => return Ok(ResizeSync::Unadvertised),
        Err(e) => return Err(e.into()),
    };
    let counter = conn.generate_id()?;
    conn.sync_create_counter(counter, Int64 { hi: 0, lo: 0 })?
        .check()?;
    conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.net_wm_sync_request_counter,
        atoms.cardinal,
        &[counter],
    )?
    .check()?;
    Ok(ResizeSync::Advertised { counter })
}

/// The depth of a visual with eight bits each of red, green, blue and alpha.
const ARGB_DEPTH: u8 = 32;

/// Find a 32-bit `TrueColor` visual.
fn find_argb_visual(screen: &Screen) -> Option<Visualid> {
    screen
        .allowed_depths
        .iter()
        .filter(|d| d.depth == ARGB_DEPTH)
        .flat_map(|d| d.visuals.iter())
        .find(|v| v.class == VisualClass::TRUE_COLOR)
        .map(|v| v.visual_id)
}

fn intern_atom(conn: &RustConnection, name: &[u8]) -> Result<Atom, ReplyError> {
    Ok(conn.intern_atom(false, name)?.reply()?.atom)
}

fn intern_atoms(conn: &RustConnection) -> Result<Atoms, ReplyError> {
    Ok(Atoms {
        net_wm_window_type: intern_atom(conn, b"_NET_WM_WINDOW_TYPE")?,
        net_wm_window_type_normal: intern_atom(conn, b"_NET_WM_WINDOW_TYPE_NORMAL")?,
        net_wm_state: intern_atom(conn, b"_NET_WM_STATE")?,
        net_wm_state_skip_taskbar: intern_atom(conn, b"_NET_WM_STATE_SKIP_TASKBAR")?,
        net_wm_state_skip_pager: intern_atom(conn, b"_NET_WM_STATE_SKIP_PAGER")?,
        net_wm_state_fullscreen: intern_atom(conn, b"_NET_WM_STATE_FULLSCREEN")?,
        net_wm_state_maximized_vert: intern_atom(conn, b"_NET_WM_STATE_MAXIMIZED_VERT")?,
        net_wm_state_maximized_horz: intern_atom(conn, b"_NET_WM_STATE_MAXIMIZED_HORZ")?,
        wm_protocols: intern_atom(conn, b"WM_PROTOCOLS")?,
        wm_delete_window: intern_atom(conn, b"WM_DELETE_WINDOW")?,
        net_wm_sync_request: intern_atom(conn, b"_NET_WM_SYNC_REQUEST")?,
        net_wm_sync_request_counter: intern_atom(conn, b"_NET_WM_SYNC_REQUEST_COUNTER")?,
        cardinal: u32::from(AtomEnum::CARDINAL),
        motif_wm_hints: intern_atom(conn, b"_MOTIF_WM_HINTS")?,
        net_active_window: intern_atom(conn, b"_NET_ACTIVE_WINDOW")?,
        clipboard: intern_atom(conn, b"CLIPBOARD")?,
        primary: u32::from(AtomEnum::PRIMARY),
        targets: intern_atom(conn, b"TARGETS")?,
        timestamp: intern_atom(conn, b"TIMESTAMP")?,
        utf8_string: intern_atom(conn, b"UTF8_STRING")?,
        text: intern_atom(conn, b"TEXT")?,
        text_plain_utf8: intern_atom(conn, b"text/plain;charset=utf-8")?,
        incr: intern_atom(conn, b"INCR")?,
        jfn_selection: intern_atom(conn, b"JFN_SELECTION")?,
    })
}

/// The app's WM toplevel and the video-host child mpv embeds into.
struct HostWindows {
    toplevel: Window,
    video_host: Window,
    sync: ResizeSync,
}

fn create_host_windows(
    conn: &RustConnection,
    screen: &Screen,
    atoms: &Atoms,
    boot: &BootGeometry,
) -> Result<HostWindows, HostWindowError> {
    let (boot_w, boot_h) = (boot.physical().w.max(1), boot.physical().h.max(1));
    let (boot_x, boot_y) = boot.position().map_or((0, 0), |p| (p.x, p.y));

    let toplevel = conn.generate_id()?;
    let win_aux = CreateWindowAux::new()
        .background_pixel(screen.black_pixel)
        .event_mask(EventMask::EXPOSURE);
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        toplevel,
        screen.root,
        boot_x as i16,
        boot_y as i16,
        boot_w as u16,
        boot_h as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &win_aux,
    )?;
    let sync = set_toplevel_identity(conn, toplevel, atoms)?;
    if boot.position().is_some() {
        // User-specified hints make the WM honor the restored position
        // instead of applying its own placement policy.
        let mut hints = WmSizeHints::new();
        hints.position = Some((WmSizeHintsSpecification::UserSpecified, boot_x, boot_y));
        hints.size = Some((WmSizeHintsSpecification::UserSpecified, boot_w, boot_h));
        hints.set_normal_hints(conn, toplevel)?;
    }

    let video_host = conn.generate_id()?;
    let host_aux = CreateWindowAux::new().background_pixel(screen.black_pixel);
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        video_host,
        toplevel,
        0,
        0,
        boot_w as u16,
        boot_h as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &host_aux,
    )?;

    if boot.maximized() {
        // Pre-map EWMH: the WM reads the initial `_NET_WM_STATE` when it maps
        // the window; client messages only apply to already-mapped windows.
        conn.change_property32(
            PropMode::REPLACE,
            toplevel,
            atoms.net_wm_state,
            u32::from(AtomEnum::ATOM),
            &[
                atoms.net_wm_state_maximized_vert,
                atoms.net_wm_state_maximized_horz,
            ],
        )?;
    }
    conn.map_window(video_host)?;
    conn.map_window(toplevel)?;
    conn.flush()?;
    Ok(HostWindows {
        toplevel,
        video_host,
        sync,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum HostWindowError {
    #[error("no boot geometry is seeded")]
    BootGeometryMissing,
    #[error("display connection: {0}")]
    Connect(#[from] ConnectError),
    #[error("screen {0} is not on the display")]
    ScreenMissing(usize),
    #[error("screen index: {0}")]
    ScreenIndex(#[from] std::num::TryFromIntError),
    #[error("request: {0}")]
    Request(#[from] ConnectionError),
    #[error("reply: {0}")]
    Reply(#[from] ReplyError),
    #[error("window id: {0}")]
    WindowId(#[from] ReplyOrIdError),
    #[error("display scale: {0}")]
    Scale(#[from] crate::scale::DisplayScaleError),
    #[error("the new top-level is gone")]
    ToplevelGone,
    #[error("host window: {0}")]
    Created(#[from] AlreadyInitialized),
    #[error("geometry thread: {0}")]
    Thread(#[from] std::io::Error),
}

/// The app's created host window.
pub(crate) struct AppWindow {
    pub(crate) services: Arc<HostServices>,
    /// `None` once the geometry thread has been joined.
    pub(crate) geometry: Mutex<Option<crate::geometry::Handle>>,
    /// Keeps the top-level's connection open past the geometry thread's exit:
    /// the server destroys the top-level and all its children — including
    /// mpv's embedded sub-window — the moment this connection closes, so it is
    /// dropped only once mpv is gone.
    pub(crate) toplevel_connection: Mutex<Option<Arc<RustConnection>>>,
}

impl AppWindow {
    /// Create the app-owned WM toplevel and the video-host child mpv embeds
    /// into (`--wid`), at the boot geometry, and start the geometry thread.
    /// Runs before mpv init — while the proxy has `DISPLAY` repointed — so
    /// every connection here targets the real display.
    pub(crate) fn create(
        boot: &BootGeometry,
        display: &RealDisplay,
        proxied: &Arc<SharedEmbed>,
        overlays: &Arc<Overlays>,
        playback: &CoordinatorHandle,
    ) -> Result<Self, HostWindowError> {
        // The top-level is created on the connection the geometry thread owns and
        // polls: the WM delivers `WM_DELETE` (empty-mask SendEvent) only to the
        // creating client, so that client must be the one watching for the close.
        let (conn, screen_index) = display.connect()?;
        let geo_conn = Arc::new(conn);
        let screen = geo_conn
            .setup()
            .roots
            .get(screen_index)
            .ok_or(HostWindowError::ScreenMissing(screen_index))?;
        let root = screen.root;
        let atoms = intern_atoms(&geo_conn)?;
        let scale = crate::scale::query_display_scale(display)?;

        let HostWindows {
            toplevel,
            video_host,
            sync,
        } = create_host_windows(&geo_conn, screen, &atoms, boot)?;

        let (parent_x, parent_y, pw, ph) =
            crate::geometry::query_geometry(&geo_conn, toplevel, root)?
                .ok_or(HostWindowError::ToplevelGone)?;

        let services = Arc::new(HostServices {
            screen: ScreenNumber::try_from(screen_index)?,
            root,
            toplevel,
            video_host,
            atoms,
            sync,
            parent: ArcSwap::from_pointee(PublishedParent {
                origin_x: parent_x,
                origin_y: parent_y,
                width: pw,
                height: ph,
                fullscreen: false,
                maximized: false,
                scale,
            }),
            overlay_windows: ArcSwap::from_pointee(Vec::new()),
        });

        let xfixes = geo_conn
            .query_extension(x11rb::protocol::xfixes::X11_EXTENSION_NAME.as_bytes())?
            .reply()?;
        proxied.set_context(EmbedContext {
            video_host,
            net_wm_state: atoms.net_wm_state,
            xfixes_opcode: xfixes.present.then_some(xfixes.major_opcode),
            published: (pw.max(1) as u16, ph.max(1) as u16),
        });

        let geometry = crate::geometry::start(
            Arc::clone(&geo_conn),
            Arc::clone(&services),
            display.clone(),
            Arc::clone(proxied),
            Arc::clone(overlays),
            playback.clone(),
        )?;
        tracing::info!(
            target: "Main",
            "x11 host window created (toplevel=0x{toplevel:x} video_host=0x{video_host:x})"
        );
        Ok(Self {
            services,
            geometry: Mutex::new(Some(geometry)),
            toplevel_connection: Mutex::new(Some(geo_conn)),
        })
    }
}

pub(crate) const COMPOSITOR_NOT_DETECTED_MSG: &str =
    "X11 compositing manager not detected. CEF overlays will not be transparent";
pub(crate) const COMPOSITOR_DETECTED_MSG: &str = "X11 compositing manager detected";

pub(crate) fn cm_atom_name(screen: ScreenNumber) -> String {
    format!("_NET_WM_CM_S{screen}")
}

fn compositor_present(conn: &RustConnection, screen: ScreenNumber) -> Result<bool, ReplyError> {
    let atom = intern_atom(conn, cm_atom_name(screen).as_bytes())?;
    Ok(conn.get_selection_owner(atom)?.reply()?.owner != x11rb::NONE)
}

impl PaintServices {
    /// Opens the control and input connections, finds the ARGB visual and
    /// creates its colormap.
    ///
    /// # Errors
    ///
    /// Returns a backend error when a connection, the screen, the ARGB visual,
    /// a required extension or the colormap cannot be obtained.
    pub(crate) fn open(
        display: &RealDisplay,
        tier: PaintTier,
    ) -> Result<Self, jfn_platform_abi::PlatformInitError> {
        use jfn_platform_abi::PlatformInitError as Error;
        let (control, screen_num) = display
            .connect()
            .map_err(|e| Error::backend("X11 control connection", e))?;
        let (input, _) = xcb::Connection::connect(None)
            .map_err(|e| Error::backend("X11 input connection", format!("{e:?}")))?;
        let screen = control.setup().roots.get(screen_num).ok_or_else(|| {
            Error::backend(
                "X11 screen selection",
                format!("screen {screen_num} missing"),
            )
        })?;
        let screen_number = ScreenNumber::try_from(screen_num).map_err(|_| {
            Error::backend(
                "X11 screen selection",
                format!("screen {screen_num} out of range"),
            )
        })?;
        if !compositor_present(&control, screen_number)
            .map_err(|e| Error::backend("X11 compositor query", e))?
        {
            tracing::error!(target: "Platform", "{COMPOSITOR_NOT_DETECTED_MSG}");
        }
        let argb_visual = find_argb_visual(screen)
            .ok_or_else(|| Error::backend("X11 visual selection", "no 32-bit ARGB visual"))?;
        let colormap = control
            .generate_id()
            .map_err(|e| Error::backend("X11 colormap ID allocation", e))?;
        control
            .create_colormap(
                x11rb::protocol::xproto::ColormapAlloc::NONE,
                colormap,
                screen.root,
                argb_visual,
            )
            .map_err(|e| Error::backend("X11 colormap creation", e))?
            .check()
            .map_err(|e| Error::backend("X11 colormap creation", e))?;
        let shm = control
            .shm_query_version()
            .map_err(|e| Error::backend("X11 MIT-SHM query", e))?
            .reply()
            .map_err(|e| Error::backend("X11 MIT-SHM reply", e))?;
        if (shm.major_version, shm.minor_version) < (1, 2) {
            return Err(Error::backend(
                "X11 MIT-SHM version",
                "version 1.2 required",
            ));
        }
        Ok(Self {
            tier,
            screen: screen_number,
            control: Arc::new(control),
            input: Arc::new(input),
            argb_visual,
            argb_depth: ARGB_DEPTH,
            colormap,
        })
    }

    pub(crate) fn free_colormap(&self) -> Result<(), ConnectionError> {
        self.control.free_colormap(self.colormap)?;
        self.control.flush()
    }
}

/// The primary screen's pixel extent, read on a short-lived connection to the
/// real display.
///
/// Runs before [`PaintServices::open`], so it opens its own connection.
///
/// # Errors
/// Fails when the display cannot be reached or has no such screen.
pub fn screen_bounds(
    display: &RealDisplay,
) -> Result<jfn_platform_abi::geometry::Bounds, HostWindowError> {
    let (conn, screen_num) = display.connect()?;
    let root = conn
        .setup()
        .roots
        .get(screen_num)
        .ok_or(HostWindowError::ScreenMissing(screen_num))?;
    Ok(jfn_platform_abi::geometry::Bounds {
        w: i32::from(root.width_in_pixels),
        h: i32::from(root.height_in_pixels),
    })
}
