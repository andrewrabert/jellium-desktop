//! X11 host-window creation, init/cleanup/clamp, and helpers for atom
//! interning, ARGB visual discovery, parent geometry queries, and overlay
//! repositioning.

use parking_lot::Mutex;
use x11rb::connection::Connection as X11rbConnection;
use x11rb::properties::{WmSizeHints, WmSizeHintsSpecification};
use x11rb::protocol::shm::ConnectionExt as X11rbShmConnection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as X11rbXprotoConnection, CreateWindowAux, EventMask, PropMode, Screen,
    VisualClass, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as X11rbWrapperConnection;

use jfn_platform_abi::BootGeometry;

use crate::x11_state::{
    Atoms, HostServices, PaintServices, PublishedParent, X11RB_CONN, host, set_host_services,
    set_paint_services,
};

/// Must match `StartupWMClass` in `net.nullsum.JelliumDesktop.desktop` so the
/// DE resolves the window to that desktop file for the taskbar icon.
const WM_CLASS_VALUE: &[u8] = b"net.nullsum.JelliumDesktop\0net.nullsum.JelliumDesktop\0";
const APP_TITLE: &[u8] = b"Jellium Desktop";

/// Advertise the app top-level's identity and, when the full `XSync` handshake can
/// be established, the `_NET_WM_SYNC_REQUEST` protocol. Returns the created sync
/// counter id, or 0 if sync could not be set up (then the protocol is NOT
/// advertised — a WM must never wait on a counter we would never set).
fn set_toplevel_identity(conn: &RustConnection, win: u32, atoms: &Atoms) -> u32 {
    let _ = conn.change_property8(
        PropMode::REPLACE,
        win,
        u32::from(AtomEnum::WM_CLASS),
        u32::from(AtomEnum::STRING),
        WM_CLASS_VALUE,
    );
    let _ = conn.change_property8(
        PropMode::REPLACE,
        win,
        u32::from(AtomEnum::WM_NAME),
        u32::from(AtomEnum::STRING),
        APP_TITLE,
    );
    let utf8 = intern_atom(conn, b"UTF8_STRING");
    let net_wm_name = intern_atom(conn, b"_NET_WM_NAME");
    if utf8 != 0 && net_wm_name != 0 {
        let _ = conn.change_property8(PropMode::REPLACE, win, net_wm_name, utf8, APP_TITLE);
    }

    let sync_counter = setup_sync_counter(conn, win, atoms);

    // Keep WM_DELETE_WINDOW; add _NET_WM_SYNC_REQUEST only when the counter is
    // real (all-or-nothing).
    let mut protocols = vec![atoms.wm_delete_window];
    if sync_counter != 0 && atoms.net_wm_sync_request != 0 {
        protocols.push(atoms.net_wm_sync_request);
    }
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.wm_protocols,
        u32::from(AtomEnum::ATOM),
        &protocols,
    );
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.net_wm_window_type,
        u32::from(AtomEnum::ATOM),
        &[atoms.net_wm_window_type_normal],
    );
    let _ = conn.flush();
    sync_counter
}

/// Create the resize-sync `XSync` counter and set `_NET_WM_SYNC_REQUEST_COUNTER`
/// on the top-level. Returns 0 on any failure so the caller withholds the
/// protocol advertisement.
fn setup_sync_counter(conn: &RustConnection, win: u32, atoms: &Atoms) -> u32 {
    use x11rb::protocol::sync::{ConnectionExt as _, Int64};

    if atoms.net_wm_sync_request_counter == 0 {
        return 0;
    }
    let sync_ok = conn
        .sync_initialize(3, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some();
    if !sync_ok {
        return 0;
    }
    let Ok(counter) = conn.generate_id() else {
        return 0;
    };
    let created = conn
        .sync_create_counter(counter, Int64 { hi: 0, lo: 0 })
        .ok()
        .and_then(|c| c.check().ok())
        .is_some();
    if !created {
        return 0;
    }
    let advertised = conn
        .change_property32(
            PropMode::REPLACE,
            win,
            atoms.net_wm_sync_request_counter,
            atoms.cardinal,
            &[counter],
        )
        .ok()
        .and_then(|c| c.check().ok())
        .is_some();
    if !advertised {
        let _ = conn.sync_destroy_counter(counter);
        return 0;
    }
    counter
}

/// Find a 32-bit `TrueColor` visual.
fn find_argb_visual(screen: &Screen) -> Option<u32> {
    screen
        .allowed_depths
        .iter()
        .filter(|d| d.depth == 32)
        .flat_map(|d| d.visuals.iter())
        .find(|v| v.class == VisualClass::TRUE_COLOR)
        .map(|v| v.visual_id)
}

fn intern_atom(conn: &RustConnection, name: &[u8]) -> u32 {
    conn.intern_atom(false, name)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map_or(0, |r| r.atom)
}

static BOOT_GEOMETRY: Mutex<Option<BootGeometry>> = Mutex::new(None);

pub(crate) fn set_boot_geometry(g: BootGeometry) {
    *BOOT_GEOMETRY.lock() = Some(g);
}

fn intern_atoms(conn: &RustConnection) -> Atoms {
    Atoms {
        net_wm_window_type: intern_atom(conn, b"_NET_WM_WINDOW_TYPE"),
        net_wm_window_type_normal: intern_atom(conn, b"_NET_WM_WINDOW_TYPE_NORMAL"),
        net_wm_state: intern_atom(conn, b"_NET_WM_STATE"),
        net_wm_state_skip_taskbar: intern_atom(conn, b"_NET_WM_STATE_SKIP_TASKBAR"),
        net_wm_state_skip_pager: intern_atom(conn, b"_NET_WM_STATE_SKIP_PAGER"),
        net_wm_state_fullscreen: intern_atom(conn, b"_NET_WM_STATE_FULLSCREEN"),
        net_wm_state_maximized_vert: intern_atom(conn, b"_NET_WM_STATE_MAXIMIZED_VERT"),
        net_wm_state_maximized_horz: intern_atom(conn, b"_NET_WM_STATE_MAXIMIZED_HORZ"),
        wm_protocols: intern_atom(conn, b"WM_PROTOCOLS"),
        wm_delete_window: intern_atom(conn, b"WM_DELETE_WINDOW"),
        net_wm_sync_request: intern_atom(conn, b"_NET_WM_SYNC_REQUEST"),
        net_wm_sync_request_counter: intern_atom(conn, b"_NET_WM_SYNC_REQUEST_COUNTER"),
        cardinal: u32::from(AtomEnum::CARDINAL),
        motif_wm_hints: intern_atom(conn, b"_MOTIF_WM_HINTS"),
        net_active_window: intern_atom(conn, b"_NET_ACTIVE_WINDOW"),
        clipboard: intern_atom(conn, b"CLIPBOARD"),
        primary: u32::from(AtomEnum::PRIMARY),
        targets: intern_atom(conn, b"TARGETS"),
        timestamp: intern_atom(conn, b"TIMESTAMP"),
        utf8_string: intern_atom(conn, b"UTF8_STRING"),
        text: intern_atom(conn, b"TEXT"),
        text_plain_utf8: intern_atom(conn, b"text/plain;charset=utf-8"),
        incr: intern_atom(conn, b"INCR"),
        jfn_selection: intern_atom(conn, b"JFN_SELECTION"),
    }
}

/// The app's WM toplevel and the video-host child mpv embeds into.
struct HostWindows {
    toplevel: u32,
    video_host: u32,
    sync_counter: u32,
}

/// Creates both host windows at the boot geometry and maps them; the error
/// names the step that failed.
fn create_host_windows(
    conn: &RustConnection,
    screen: &Screen,
    atoms: &Atoms,
    boot: &BootGeometry,
) -> Result<HostWindows, &'static str> {
    let (boot_w, boot_h) = (boot.physical().w.max(1), boot.physical().h.max(1));
    let (boot_x, boot_y) = boot.position().map_or((0, 0), |p| (p.x, p.y));

    let Ok(toplevel) = conn.generate_id() else {
        return Err("failed to allocate top-level window id");
    };
    let win_aux = CreateWindowAux::new()
        .background_pixel(screen.black_pixel)
        .event_mask(EventMask::EXPOSURE);
    if conn
        .create_window(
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
        )
        .is_err()
    {
        return Err("failed to create top-level window");
    }
    let sync_counter = set_toplevel_identity(conn, toplevel, atoms);
    if boot.position().is_some() {
        // User-specified hints make the WM honor the restored position
        // instead of applying its own placement policy.
        let mut hints = WmSizeHints::new();
        hints.position = Some((WmSizeHintsSpecification::UserSpecified, boot_x, boot_y));
        hints.size = Some((WmSizeHintsSpecification::UserSpecified, boot_w, boot_h));
        let _ = hints.set_normal_hints(conn, toplevel);
    }

    let Ok(video_host) = conn.generate_id() else {
        return Err("failed to allocate video-host window id");
    };
    let host_aux = CreateWindowAux::new().background_pixel(screen.black_pixel);
    if conn
        .create_window(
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
        )
        .is_err()
    {
        return Err("failed to create video-host window");
    }

    if boot.maximized() {
        // Pre-map EWMH: the WM reads the initial `_NET_WM_STATE` when it maps
        // the window; client messages only apply to already-mapped windows.
        let _ = conn.change_property32(
            PropMode::REPLACE,
            toplevel,
            atoms.net_wm_state,
            u32::from(AtomEnum::ATOM),
            &[
                atoms.net_wm_state_maximized_vert,
                atoms.net_wm_state_maximized_horz,
            ],
        );
    }
    let _ = conn.map_window(video_host);
    let _ = conn.map_window(toplevel);
    let _ = conn.flush();
    Ok(HostWindows {
        toplevel,
        video_host,
        sync_counter,
    })
}

/// Create the app-owned WM toplevel and the video-host child mpv embeds into
/// (`--wid`), at the boot geometry, and start the geometry thread. Runs
/// before mpv init — while the proxy has `DISPLAY` repointed — so every
/// connection here targets the real display explicitly. Idempotent.
pub(crate) fn ensure_host_window() -> bool {
    if host().is_some() {
        return true;
    }
    let Some(boot) = BOOT_GEOMETRY.lock().clone() else {
        tracing::error!(
            target: "Main",
            "x11: no boot geometry; WindowOwner::apply_boot_geometry must seed it before the host window is created"
        );
        return false;
    };

    // The top-level is created on the connection the geometry thread owns and
    // polls: the WM delivers `WM_DELETE` (empty-mask SendEvent) only to the
    // creating client, so that client must be the one watching for the close.
    let display = crate::mpv_proxy::real_display();
    let (geo_conn, screen_index) = match RustConnection::connect(display.as_deref()) {
        Ok((conn, screen_index)) => (std::sync::Arc::new(conn), screen_index),
        Err(e) => {
            eprintln!("[x11] failed to connect top-level/geometry connection: {e:?}");
            return false;
        }
    };
    let Ok(screen_num) = i32::try_from(screen_index) else {
        eprintln!("[x11] screen index {screen_index} out of range");
        return false;
    };
    let Some(screen) = geo_conn.setup().roots.get(screen_index) else {
        eprintln!("[x11] no screen at index {screen_num}");
        return false;
    };
    let root = screen.root;
    let atoms = intern_atoms(&geo_conn);
    let net_wm_state = atoms.net_wm_state;
    let scale = crate::scale::query_display_scale();

    let (boot_w, boot_h) = (boot.physical().w.max(1), boot.physical().h.max(1));
    let (boot_x, boot_y) = boot.position().map_or((0, 0), |p| (p.x, p.y));
    let HostWindows {
        toplevel,
        video_host,
        sync_counter,
    } = match create_host_windows(&geo_conn, screen, &atoms, &boot) {
        Ok(windows) => windows,
        Err(e) => {
            eprintln!("[x11] {e}");
            return false;
        }
    };

    let (parent_x, parent_y, pw, ph) = query_parent_geometry_x11rb(&geo_conn, toplevel, root)
        .unwrap_or((boot_x, boot_y, boot_w, boot_h));

    if !set_host_services(HostServices {
        screen_num,
        root,
        toplevel,
        video_host,
        atoms,
        sync_counter,
    }) {
        eprintln!("[x11] host services already initialized");
        return false;
    }
    let boot_parent = PublishedParent {
        origin_x: parent_x,
        origin_y: parent_y,
        width: pw,
        height: ph,
        fullscreen: false,
        maximized: false,
        scale,
    };
    crate::x11_state::publish_parent(boot_parent);

    let xfixes_opcode = geo_conn
        .query_extension(x11rb::protocol::xfixes::X11_EXTENSION_NAME.as_bytes())
        .ok()
        .and_then(|c| c.reply().ok())
        .filter(|r| r.present)
        .map(|r| r.major_opcode);
    crate::mpv_proxy::set_embed_context(
        video_host,
        net_wm_state,
        xfixes_opcode,
        pw.max(1) as u16,
        ph.max(1) as u16,
    );

    crate::geometry::start(geo_conn, toplevel, video_host, root, boot_parent);
    eprintln!("[x11] host window created (toplevel=0x{toplevel:x} video_host=0x{video_host:x})");
    true
}

pub(crate) const COMPOSITOR_NOT_DETECTED_MSG: &str =
    "X11 compositing manager not detected. CEF overlays will not be transparent";
pub(crate) const COMPOSITOR_DETECTED_MSG: &str = "X11 compositing manager detected";

pub(crate) fn cm_atom_name(screen_num: i32) -> String {
    format!("_NET_WM_CM_S{screen_num}")
}

fn compositor_present(conn: &RustConnection, screen_num: i32) -> bool {
    let atom = intern_atom(conn, cm_atom_name(screen_num).as_bytes());
    match conn
        .get_selection_owner(atom)
        .map(x11rb::cookie::Cookie::reply)
    {
        Ok(Ok(reply)) => reply.owner != x11rb::NONE,
        _ => true,
    }
}

pub(crate) fn query_parent_geometry_x11rb(
    conn: &RustConnection,
    parent: u32,
    root: u32,
) -> Option<(i32, i32, i32, i32)> {
    let geo = conn.get_geometry(parent).ok()?.reply().ok()?;
    let trans = conn
        .translate_coordinates(parent, root, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    Some((
        i32::from(trans.dst_x),
        i32::from(trans.dst_y),
        i32::from(geo.width),
        i32::from(geo.height),
    ))
}

/// Platform init. Opens the control/interop connections, finds the ARGB
/// visual, completes the state seeded by [`ensure_host_window`], and starts
/// the input thread. mpv is already up and embedded in the video host by the time this
/// runs.
///
/// # Errors
///
/// Returns a backend error when the host window is missing, a connection,
/// the screen, the ARGB visual, a required extension or the colormap cannot
/// be obtained, the services are already initialized, or the menu fails to
/// start.
pub fn init() -> Result<(), jfn_platform_abi::PlatformInitError> {
    use jfn_platform_abi::PlatformInitError as Error;
    crate::mpv_proxy::restore_real_display();
    let toplevel = host()
        .map(|h| h.toplevel)
        .ok_or_else(|| Error::backend("X11 host acquisition", "host window missing"))?;
    let (connection, screen_num) =
        RustConnection::connect(None).map_err(|e| Error::backend("X11 control connection", e))?;
    let x11rb_conn = std::sync::Arc::new(connection);
    crate::x11_state::open_xcb_connection()
        .map_err(|e| Error::backend("X11 input connection", e))?;
    let setup = x11rb_conn.setup();
    let screen = setup.roots.get(screen_num).ok_or_else(|| {
        Error::backend(
            "X11 screen selection",
            format!("screen {screen_num} missing"),
        )
    })?;
    let root = screen.root;
    let screen_number = i32::try_from(screen_num).map_err(|_| {
        Error::backend(
            "X11 screen selection",
            format!("screen {screen_num} out of range"),
        )
    })?;
    if !compositor_present(&x11rb_conn, screen_number) {
        tracing::error!(target: "Platform", "{COMPOSITOR_NOT_DETECTED_MSG}");
    }
    let argb_depth = 32;
    let argb_visual = find_argb_visual(screen)
        .ok_or_else(|| Error::backend("X11 visual selection", "no 32-bit ARGB visual"))?;
    let colormap = x11rb_conn
        .generate_id()
        .map_err(|e| Error::backend("X11 colormap ID allocation", e))?;
    x11rb_conn
        .create_colormap(
            x11rb::protocol::xproto::ColormapAlloc::NONE,
            colormap,
            root,
            argb_visual,
        )
        .map_err(|e| Error::backend("X11 colormap creation", e))?
        .check()
        .map_err(|e| Error::backend("X11 colormap creation", e))?;
    let shm = x11rb_conn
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
    if !set_paint_services(PaintServices {
        argb_visual,
        argb_depth,
        colormap,
    }) {
        return Err(Error::backend("X11 paint services", "already initialized"));
    }
    X11RB_CONN.set(x11rb_conn).map_err(|_| {
        Error::backend("X11 control connection installation", "already initialized")
    })?;
    crate::input_lifecycle::start(toplevel);
    crate::menu::start().map_err(|e| Error::backend("X11 menu start", e))?;
    tracing::info!("X11 platform initialized (toplevel=0x{toplevel:x})");
    Ok(())
}

/// Stops the content actors, the D-Bus connection, the geometry and input
/// threads and the mpv proxy, and frees the colormap.
///
/// # Errors
///
/// Returns the first worker that panicked while being joined.
pub async fn cleanup() -> Result<(), jfn_platform_abi::DetachError> {
    use jfn_platform_abi::DetachError;
    if let Some(selections) = crate::selection::selections() {
        selections.cleanup();
    }
    // Stop every surviving content actor (frees content GCs + SHM + GPU
    // resources on the content connection). Structure teardown (unmap/destroy)
    // rides on the geometry thread's shutdown + the top-level connection close.
    let records: Vec<_> = crate::registry::registry()
        .lock()
        .drain()
        .map(|(_, record)| record)
        .collect();
    let actors: Vec<_> = records
        .into_iter()
        .map(|record| DetachError::joined("X11 overlay worker", record.actor.shutdown()))
        .collect();

    jfn_linux_util::dbus::shutdown().await;
    let geometry = DetachError::joined("X11 geometry", crate::geometry::cleanup());
    let input = DetachError::joined("X11 input", crate::input_lifecycle::cleanup());

    if let Some(conn) = crate::x11_state::x11rb_conn() {
        if let Some(colormap) = crate::x11_state::paint().map(|p| p.colormap)
            && colormap != 0
            && let Err(e) = conn.free_colormap(colormap)
        {
            tracing::warn!("x11 cleanup: free colormap: {e}");
        }
        if let Err(e) = conn.flush() {
            tracing::warn!("x11 cleanup: flush: {e}");
        }
    }

    let proxy = DetachError::joined("X11 proxy accept loop", crate::mpv_proxy::stop().await);
    DetachError::first(actors.into_iter().chain([geometry, input, proxy]))
}

/// The primary screen's pixel extent, read on a short-lived connection to the
/// real display. `None` when that connection could not be opened.
///
/// Runs before `init()`, so it opens its own connection — the mpv proxy may
/// have `DISPLAY` repointed by then.
#[must_use]
pub fn screen_bounds() -> Option<jfn_platform_abi::geometry::Bounds> {
    let display = crate::mpv_proxy::real_display();
    let (conn, screen_num) = RustConnection::connect(display.as_deref()).ok()?;
    let root = conn.setup().roots.get(screen_num)?;
    Some(jfn_platform_abi::geometry::Bounds {
        w: i32::from(root.width_in_pixels),
        h: i32::from(root.height_in_pixels),
    })
}
