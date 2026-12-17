use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use jfn_color::Rgb;
use tokio::sync::{Notify, watch};
use x11rb::connection::Connection;
use x11rb::errors::{ConnectionError, ReplyError, ReplyOrIdError};
use x11rb::protocol::shape::{ConnectionExt as _, SK as ShapeSk, SO as ShapeSo};
use x11rb::protocol::sync::{ConnectionExt as _, Int64};
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClientMessageData, ClientMessageEvent, ClipOrdering,
    ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, Gcontext,
    PropMode, Window, WindowClass,
};
use x11rb::protocol::{ErrorKind, Event};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use jfn_platform_abi::Overlay;
use jfn_playback::CoordinatorHandle;
use jfn_playback::lifecycle::LifecycleEvent;

use crate::conn_source::{X11Source, X11SourceError};
use crate::input::OverlayInputError;
use crate::mpv_proxy::SharedEmbed;
use crate::overlay_fsm::{self, Effect, Geom, OverlayState};
use crate::registry::{Overlays, Presenter, StructureSurface, SurfaceId, split_capabilities};
use crate::scale::DisplayScaleError;
use crate::x11_state::{HostServices, PaintServices, PublishedParent, RealDisplay, ResizeSync};

#[derive(Debug, thiserror::Error)]
pub enum GeometryError {
    #[error("geometry runtime: {0}")]
    Runtime(#[from] std::io::Error),
    #[error("geometry event source: {0}")]
    Source(#[from] X11SourceError),
    #[error("geometry request: {0}")]
    Request(#[from] ConnectionError),
    #[error("geometry reply: {0}")]
    Reply(#[from] ReplyError),
    #[error("geometry window id: {0}")]
    WindowId(#[from] ReplyOrIdError),
    #[error("overlay input: {0}")]
    Input(#[from] OverlayInputError),
    #[error("display scale: {0}")]
    Scale(#[from] DisplayScaleError),
    #[error("the host window does not exist yet")]
    HostMissing,
    #[error("the control connection is not open yet")]
    ControlConnectionMissing,
}

pub struct Handle {
    join: std::thread::JoinHandle<Result<(), GeometryError>>,
    /// Stops the geometry loop. A stored permit covers a loop that has not
    /// reached its wait yet.
    stop: Arc<Notify>,
}

impl Handle {
    /// Stops and joins the geometry thread.
    ///
    /// # Errors
    ///
    /// Returns the geometry thread's failure or panic.
    pub fn join(self) -> Result<(), jfn_platform_abi::DetachError> {
        self.stop.notify_one();
        jfn_platform_abi::DetachError::finished("X11 geometry", self.join.join())
    }
}

/// App-side fullscreen setter: mirror the requested state onto the WM-managed
/// top-level, then trigger a reconcile.
///
/// # Errors
/// Fails when the request cannot be sent.
pub fn set_parent_fullscreen(
    conn: &RustConnection,
    host: &HostServices,
    overlays: &Overlays,
    fs: bool,
) -> Result<(), ConnectionError> {
    // data: [action, prop1, prop2, source, 0]; action ADD=1 / REMOVE=0, source=app.
    let ev = ClientMessageEvent::new(
        32,
        host.toplevel,
        host.atoms.net_wm_state,
        ClientMessageData::from([u32::from(fs), host.atoms.net_wm_state_fullscreen, 0, 1, 0]),
    );
    conn.send_event(
        false,
        host.root,
        EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT,
        ev,
    )?;
    conn.flush()?;
    overlays.request_resync();
    Ok(())
}

// `parent` is the WM-managed app top-level; `video_host` is the app-owned child
// mpv embeds into (`--wid`). `conn` must be the connection that *created*
// `parent` — the WM delivers its `WM_DELETE` only to the creating client.
/// # Errors
/// Fails when the geometry thread cannot be started.
pub fn start(
    conn: Arc<RustConnection>,
    host: Arc<HostServices>,
    display: RealDisplay,
    proxied: Arc<SharedEmbed>,
    overlays: Arc<Overlays>,
    playback: CoordinatorHandle,
) -> std::io::Result<Handle> {
    let stop = Arc::new(Notify::new());
    let loop_stop = stop.clone();
    let join = std::thread::Builder::new()
        .name("jfn-x11-geometry".into())
        .spawn(move || {
            let shutdown = playback.shutdown().clone();
            geometry_thread_body(
                conn, host, display, proxied, &overlays, playback, &loop_stop,
            )
            .inspect_err(|_| shutdown.request())
        })?;
    Ok(Handle { join, stop })
}

// ===================================================================
// Geometry-thread working state (owned; no lock)
// ===================================================================

struct GeoWork {
    parent_x: i32,
    parent_y: i32,
    pw: i32,
    ph: i32,
    fullscreen: bool,
    maximized: bool,
    scale: jfn_platform_abi::Scale,
    structures: HashMap<SurfaceId, StructureSurface>,
    fsm: HashMap<SurfaceId, OverlayState>,
    passthrough: HashSet<SurfaceId>,
    /// Bottom-to-top overlay z-order.
    order: Vec<SurfaceId>,
    sync: ResizeSync,
    sync_request: SyncRequest,
    theme_color: watch::Receiver<Rgb>,
}

#[derive(Clone, Copy)]
enum SyncRequest {
    Answered,
    Latched(Int64),
    Configured(Int64),
}

impl GeoWork {
    fn new(sync: ResizeSync, boot: &PublishedParent) -> Self {
        Self {
            parent_x: boot.origin_x,
            parent_y: boot.origin_y,
            pw: boot.width,
            ph: boot.height,
            fullscreen: boot.fullscreen,
            maximized: boot.maximized,
            scale: boot.scale,
            structures: HashMap::new(),
            fsm: HashMap::new(),
            passthrough: HashSet::new(),
            order: Vec::new(),
            sync,
            sync_request: SyncRequest::Answered,
            theme_color: watch::channel(Rgb::from_packed(0)).1,
        }
    }

    /// The counter write tells the WM our configures for this resize are done,
    /// so it must be queued behind them on the same connection.
    fn commit_resize(&mut self, conn: &RustConnection) -> Result<(), ConnectionError> {
        conn.flush()?;
        if let (ResizeSync::Advertised { counter }, SyncRequest::Configured(value)) =
            (self.sync, self.sync_request)
        {
            conn.sync_set_counter(counter, value)?;
            conn.flush()?;
            self.sync_request = SyncRequest::Answered;
        }
        Ok(())
    }

    fn publish(&self, host: &HostServices) {
        host.parent.store(Arc::new(PublishedParent {
            origin_x: self.parent_x,
            origin_y: self.parent_y,
            width: self.pw,
            height: self.ph,
            fullscreen: self.fullscreen,
            maximized: self.maximized,
            scale: self.scale,
        }));
    }

    /// Republish the live overlay window ids (bottom-to-top) for the cursor
    /// thread.
    fn publish_windows(&self, host: &HostServices) {
        let windows: Vec<Window> = self
            .order
            .iter()
            .filter_map(|id| self.structures.get(id).map(StructureSurface::window))
            .collect();
        host.overlay_windows.store(Arc::new(windows));
    }
}

// ===================================================================
// Overlay window creation (structure module — the only place overlay
// ConfigureWindow / create is permitted)
// ===================================================================

/// `at` is the parent's root-relative geometry the overlay is born into.
fn create_overlay_window(
    conn: &RustConnection,
    host: &HostServices,
    paint: &PaintServices,
    fullscreen: bool,
    at: Geom,
) -> Result<Window, GeometryError> {
    let (x, y, w, h) = at;
    let win = conn.generate_id()?;
    let aux = CreateWindowAux::new()
        .background_pixel(0)
        .border_pixel(0)
        // Managed transient when windowed; unmanaged only when born into
        // fullscreen, where the WM would otherwise strut-clamp it.
        .override_redirect(u32::from(fullscreen))
        .event_mask(EventMask::EXPOSURE)
        .colormap(paint.colormap);
    conn.create_window(
        paint.argb_depth,
        win,
        host.root,
        x as i16,
        y as i16,
        w.max(1) as u16,
        h.max(1) as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        paint.argb_visual,
        &aux,
    )?;

    // Tie the overlay to the app top-level so the WM raises/lowers/covers them
    // together. It stays a separate top-level (not a child): sibling children
    // don't alpha-blend over the video on X11.
    conn.change_property32(
        PropMode::REPLACE,
        win,
        u32::from(AtomEnum::WM_TRANSIENT_FOR),
        u32::from(AtomEnum::WINDOW),
        &[host.toplevel],
    )?;
    conn.change_property32(
        PropMode::REPLACE,
        win,
        host.atoms.net_wm_window_type,
        u32::from(AtomEnum::ATOM),
        &[host.atoms.net_wm_window_type_normal],
    )?;
    conn.change_property32(
        PropMode::REPLACE,
        win,
        host.atoms.net_wm_state,
        u32::from(AtomEnum::ATOM),
        &[
            host.atoms.net_wm_state_skip_taskbar,
            host.atoms.net_wm_state_skip_pager,
        ],
    )?;
    // Motif hints: flags=MWM_HINTS_DECORATIONS, decorations=0.
    conn.change_property32(
        PropMode::REPLACE,
        win,
        host.atoms.motif_wm_hints,
        host.atoms.motif_wm_hints,
        &[2_u32, 0, 0, 0, 0],
    )?;
    // WM_HINTS: InputHint set, input=false; focus should stay on mpv.
    conn.change_property32(
        PropMode::REPLACE,
        win,
        u32::from(AtomEnum::WM_HINTS),
        u32::from(AtomEnum::WM_HINTS),
        &[1_u32, 0, 0, 0, 0, 0, 0, 0, 0],
    )?;
    conn.change_property32(
        PropMode::REPLACE,
        win,
        host.atoms.wm_protocols,
        u32::from(AtomEnum::ATOM),
        &[host.atoms.wm_delete_window],
    )?;
    conn.flush()?;
    Ok(win)
}

/// Create the content GC for `win` on the content connection `conn`.
fn create_content_gc(conn: &RustConnection, win: Window) -> Result<Gcontext, GeometryError> {
    let gc = conn.generate_id()?;
    conn.create_gc(gc, win, &CreateGCAux::new())?;
    conn.flush()?;
    Ok(gc)
}

// ===================================================================
// Overlay creation and destruction
// ===================================================================

impl GeoLoop {
    fn create_overlay(
        &mut self,
        id: SurfaceId,
        overlay: Overlay,
        paint: &PaintServices,
    ) -> Result<(), GeometryError> {
        let conn = &*self.conn;
        let host = &*self.host;
        let work = &mut self.work;
        let win = create_overlay_window(
            conn,
            host,
            paint,
            work.fullscreen,
            (work.parent_x, work.parent_y, work.pw, work.ph),
        )?;
        // Round-trip so the window exists server-side before the content connection
        // and the input connection reference it.
        conn.get_input_focus()?.reply()?;
        let gc = create_content_gc(&paint.control, win)?;
        let (structure, content) = split_capabilities(win, gc);
        work.structures.insert(id, structure);
        // Born unmapped: the FSM maps it on the next reconcile (and sets
        // override_redirect stacking if fullscreen).
        work.fsm.insert(
            id,
            OverlayState {
                mapped: false,
                unmanaged: work.fullscreen,
            },
        );
        match overlay {
            Overlay::Web => work.order.insert(0, id),
            Overlay::Shell => work.order.push(id),
        }
        let mut prev = host.toplevel;
        for id in &work.order {
            if let Some(structure) = work.structures.get(id) {
                structure.restack_above(conn, prev)?;
                prev = structure.window();
            }
        }
        conn.flush()?;

        let mut surfaces = self.overlays.surfaces().lock();
        let Some(record) = surfaces.get_mut(id) else {
            return Ok(());
        };
        record.window = Some(win);
        record.actor.attach_content(content);
        let presenter = record.presenter;
        let target_ready = std::mem::take(&mut record.target_ready);
        drop(surfaces);
        if presenter == Presenter::Actor {
            crate::input::grab_overlay_input(&paint.input, win)?;
        }
        for ready in target_ready {
            ready();
        }
        Ok(())
    }

    fn destroy_overlay(&mut self, id: SurfaceId) -> Result<(), GeometryError> {
        self.work.order.retain(|x| *x != id);
        self.work.fsm.remove(&id);
        self.work.passthrough.remove(&id);
        if let Some(structure) = self.work.structures.remove(&id) {
            structure.unmap(&self.conn)?;
            structure.destroy(&self.conn)?;
            self.conn.flush()?;
        }
        Ok(())
    }

    fn follow_overlays(&mut self) -> Result<(), GeometryError> {
        let overlays = self.overlays.surfaces().lock().overlays();
        let gone: Vec<SurfaceId> = self
            .work
            .structures
            .keys()
            .filter(|id| !overlays.iter().any(|(live, ..)| live == *id))
            .copied()
            .collect();
        for id in gone {
            self.destroy_overlay(id)?;
        }
        for (id, overlay, paint) in overlays {
            if !self.work.structures.contains_key(&id) {
                self.create_overlay(id, overlay, &paint)?;
            }
        }
        self.work.publish_windows(&self.host);
        Ok(())
    }
}

// ===================================================================
// Watches and queries
// ===================================================================

fn window_reply<T>(reply: Result<T, ReplyError>) -> Result<Option<T>, ReplyError> {
    match reply {
        Ok(reply) => Ok(Some(reply)),
        Err(ReplyError::X11Error(e))
            if matches!(e.error_kind, ErrorKind::Window | ErrorKind::Drawable) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn find_frame(conn: &RustConnection, mut w: Window, root: Window) -> Result<Window, ReplyError> {
    loop {
        let Some(tree) = window_reply(conn.query_tree(w)?.reply())? else {
            return Ok(w);
        };
        if tree.parent == x11rb::NONE || tree.parent == root {
            return Ok(w);
        }
        w = tree.parent;
    }
}

fn watch_window(
    conn: &RustConnection,
    window: Window,
    mask: EventMask,
) -> Result<(), ConnectionError> {
    let aux = ChangeWindowAttributesAux::new().event_mask(mask);
    conn.change_window_attributes(window, &aux)?;
    Ok(())
}

fn watch_compositor(conn: &RustConnection, host: &HostServices) -> Result<(), ReplyError> {
    match conn.xfixes_query_version(5, 0) {
        Ok(version) => version.reply()?,
        Err(ConnectionError::UnsupportedExtension) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let atom = conn
        .intern_atom(
            false,
            crate::lifecycle::cm_atom_name(host.screen).as_bytes(),
        )?
        .reply()?
        .atom;
    let mask = SelectionEventMask::SET_SELECTION_OWNER
        | SelectionEventMask::SELECTION_WINDOW_DESTROY
        | SelectionEventMask::SELECTION_CLIENT_CLOSE;
    conn.xfixes_select_selection_input(host.root, atom, mask)?;
    Ok(())
}

pub(crate) fn query_geometry(
    conn: &RustConnection,
    window: Window,
    root: Window,
) -> Result<Option<Geom>, ReplyError> {
    let Some(geo) = window_reply(conn.get_geometry(window)?.reply())? else {
        return Ok(None);
    };
    let Some(trans) = window_reply(conn.translate_coordinates(window, root, 0, 0)?.reply())? else {
        return Ok(None);
    };
    Ok(Some((
        i32::from(trans.dst_x),
        i32::from(trans.dst_y),
        i32::from(geo.width),
        i32::from(geo.height),
    )))
}

/// Read the top-level's `_NET_WM_STATE`: (fullscreen, maximized-both-axes).
fn read_wm_state(conn: &RustConnection, host: &HostServices) -> Result<(bool, bool), ReplyError> {
    let a = &host.atoms;
    let property = conn
        .get_property(false, host.toplevel, a.net_wm_state, AtomEnum::ATOM, 0, 64)?
        .reply();
    let (mut fs, mut mv, mut mh) = (false, false, false);
    if let Some(property) = window_reply(property)?
        && let Some(atoms) = property.value32()
    {
        for atom in atoms {
            fs |= atom == a.net_wm_state_fullscreen;
            mv |= atom == a.net_wm_state_maximized_vert;
            mh |= atom == a.net_wm_state_maximized_horz;
        }
    }
    Ok((fs, mv && mh))
}

/// An empty `XShape` input region: the window accepts no pointer events of its
/// own, so everything falls through to the app top-level below it.
fn set_empty_input_region(conn: &RustConnection, window: Window) -> Result<(), ConnectionError> {
    conn.shape_rectangles(
        ShapeSo::SET,
        ShapeSk::INPUT,
        ClipOrdering::UNSORTED,
        window,
        0,
        0,
        &[],
    )?;
    conn.flush()
}

/// Apply the FSM effects for one overlay. `Effect::Place` reasserts position +
/// size together (the geometry thread is the sole sizer).
fn apply_overlay_effects(
    conn: &RustConnection,
    structure: &StructureSurface,
    effects: &[Effect],
    parent_geom: Geom,
    top_physical: i32,
    presenter: Presenter,
    paint: &PaintServices,
) -> Result<(), GeometryError> {
    let (px, py, pw, ph) = parent_geom;
    let top = top_physical.max(0);
    for e in effects {
        match *e {
            Effect::Place => structure.place_and_size(conn, px, py + top, pw, ph - top)?,
            Effect::SetOverrideRedirect(v) => structure.set_override_redirect(conn, v)?,
            Effect::MapAndRaise => {
                structure.map(conn)?;
                match presenter {
                    Presenter::TargetHolder => set_empty_input_region(conn, structure.window())?,
                    // The passive button grab may not survive the remap — re-grab.
                    Presenter::Actor => {
                        crate::input::grab_overlay_input(&paint.input, structure.window())?;
                    }
                }
                structure.raise(conn)?;
            }
            Effect::Unmap => structure.unmap(conn)?,
        }
    }
    Ok(())
}

fn activate_parent(conn: &RustConnection, host: &HostServices) -> Result<(), ConnectionError> {
    let ev = ClientMessageEvent::new(
        32,
        host.toplevel,
        host.atoms.net_active_window,
        ClientMessageData::from([2, 0, 0, 0, 0]),
    );
    conn.send_event(
        false,
        host.root,
        EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT,
        ev,
    )?;
    conn.flush()
}

// ===================================================================
// Reconcile
// ===================================================================

impl GeoLoop {
    fn reconcile(&mut self, pending: Pending) -> Result<(), GeometryError> {
        let reassert_stack = pending >= Pending::Restack;
        let conn = &*self.conn;
        let work = &mut self.work;
        let host = &*self.host;
        let (embed, parent_mapped) = (self.embed, self.parent_mapped);
        let root = host.root;
        let Some(parent_geom) = query_geometry(conn, host.toplevel, root)? else {
            return Ok(());
        };
        let (state_fs, parent_max) = read_wm_state(conn, host)?;
        let parent_fs = state_fs || geometric_fullscreen(conn, root, parent_geom)?;

        // The video host is a child, so it fills the client area in local coords
        // (0,0). Publish before the ConfigureWindow reaches the server so the proxy
        // forwards mpv only the ConfigureNotify matching the published size.
        let (fill_w, fill_h) = (parent_geom.2.max(1), parent_geom.3.max(1));
        self.proxied
            .publish_host_geometry(fill_w as u16, fill_h as u16);
        let fill = ConfigureWindowAux::new()
            .x(0)
            .y(0)
            .width(fill_w.cast_unsigned())
            .height(fill_h.cast_unsigned());
        conn.configure_window(host.video_host, &fill)?;
        if let Some(embed) = embed {
            conn.configure_window(embed, &fill)?;
        }

        let changed = (work.parent_x, work.parent_y, work.pw, work.ph)
            != (parent_geom.0, parent_geom.1, parent_geom.2, parent_geom.3)
            || work.fullscreen != parent_fs
            || work.maximized != parent_max;
        work.parent_x = parent_geom.0;
        work.parent_y = parent_geom.1;
        work.pw = parent_geom.2;
        work.ph = parent_geom.3;
        work.fullscreen = parent_fs;
        work.maximized = parent_max;
        work.publish(host);
        if changed {
            self.playback.window_changes().notify();
        }

        let ids: Vec<SurfaceId> = work.order.clone();
        for id in ids {
            let Some(structure) = work.structures.get(&id) else {
                continue;
            };
            let window = structure.window();
            let observed = query_geometry(conn, window, root)?;
            if observed.is_some() {
                watch_window(conn, window, EventMask::STRUCTURE_NOTIFY)?;
            }
            let observed_mapped = window_reply(conn.get_window_attributes(window)?.reply())?
                .map(|r| r.map_state != x11rb::protocol::xproto::MapState::UNMAPPED);

            let (shown, top_physical, presenter, paint) = {
                let g = self.overlays.surfaces().lock();
                let Some(record) = g.get(id) else {
                    continue;
                };
                let top = record.top_physical.max(0);
                // Feed the actor the authoritative swapchain target in lockstep.
                record.actor.resize(parent_geom.2, parent_geom.3 - top);
                let shown = record.visibility.is_shown();
                let (presenter, paint) = (record.presenter, Arc::clone(&record.paint));
                drop(g);
                (shown, top, presenter, paint)
            };
            if presenter == Presenter::TargetHolder && work.passthrough.insert(id) {
                set_empty_input_region(conn, window)?;
            }

            let mut state = work.fsm.get(&id).copied().unwrap_or(OverlayState {
                mapped: false,
                unmanaged: parent_fs,
            });
            let inputs = overlay_fsm::Inputs {
                parent_geom,
                parent_fullscreen: parent_fs,
                want_visible: shown && parent_mapped,
                observed,
                observed_mapped,
            };
            let effects = overlay_fsm::step(&mut state, &inputs);
            apply_overlay_effects(
                conn,
                structure,
                &effects,
                parent_geom,
                top_physical,
                presenter,
                &paint,
            )?;
            if reassert_stack && state.unmanaged && state.mapped {
                structure.raise(conn)?;
            }
            work.fsm.insert(id, state);
        }
        work.commit_resize(conn)?;
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Pending {
    Idle,
    Reconcile,
    Restack,
    Refocus,
}

enum Phase {
    Running(Pending),
    Stopping,
}

#[derive(Clone, Copy)]
enum Fence {
    Clear,
    Raised(u64),
}

struct GeoLoop {
    conn: Arc<RustConnection>,
    host: Arc<HostServices>,
    display: RealDisplay,
    /// What the mpv proxy knows of the window mpv embeds into.
    proxied: Arc<SharedEmbed>,
    overlays: Arc<Overlays>,
    playback: CoordinatorHandle,
    work: GeoWork,
    frame: Window,
    embed: Option<Window>,
    parent_mapped: bool,
    phase: Phase,
    fence: Fence,
}

impl GeoLoop {
    fn new(
        conn: Arc<RustConnection>,
        host: Arc<HostServices>,
        display: RealDisplay,
        proxied: Arc<SharedEmbed>,
        overlays: Arc<Overlays>,
        playback: CoordinatorHandle,
    ) -> Result<Self, GeometryError> {
        let watch_mask = EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE;
        watch_window(&conn, host.toplevel, watch_mask)?;
        watch_window(&conn, host.video_host, EventMask::SUBSTRUCTURE_NOTIFY)?;
        let frame = find_frame(&conn, host.toplevel, host.root)?;
        if frame != host.toplevel {
            watch_window(&conn, frame, watch_mask)?;
        }
        watch_window(&conn, host.root, EventMask::PROPERTY_CHANGE)?;
        watch_compositor(&conn, &host)?;
        conn.flush()?;

        Ok(Self {
            conn,
            display,
            proxied,
            overlays,
            playback,
            work: GeoWork::new(host.sync, &host.parent.load()),
            host,
            frame,
            embed: None,
            parent_mapped: true,
            phase: Phase::Running(Pending::Restack),
            fence: Fence::Clear,
        })
    }

    fn settle(&mut self) -> Result<(), GeometryError> {
        let Phase::Running(pending) = self.phase else {
            return Ok(());
        };
        if pending == Pending::Idle {
            return Ok(());
        }
        self.phase = Phase::Running(Pending::Idle);
        self.reconcile(pending)?;
        if pending >= Pending::Refocus {
            activate_parent(&self.conn, &self.host)?;
        }
        self.release_fence()
    }

    /// Round-trip the applied structure changes, then release everyone waiting
    /// on a change that landed in this pass.
    fn release_fence(&mut self) -> Result<(), GeometryError> {
        if let Fence::Raised(mark) = self.fence {
            self.conn.get_input_focus()?.reply()?;
            self.fence = Fence::Clear;
            self.overlays.publish_applied(mark);
        }
        Ok(())
    }

    fn on_event(&mut self, ev: &Event) -> Result<(), GeometryError> {
        let pending = handle_event(self, ev)?;
        self.raise_to(pending);
        Ok(())
    }

    /// The WM closes the top-level, or announces a resize it waits for.
    fn on_wm_protocol(&mut self, [protocol, _, lo, hi, _]: [u32; 5]) {
        let atoms = &self.host.atoms;
        if protocol == atoms.wm_delete_window {
            self.playback.shutdown().request();
        } else if protocol == atoms.net_wm_sync_request
            && matches!(self.work.sync, ResizeSync::Advertised { .. })
        {
            self.work.sync_request = SyncRequest::Latched(Int64 {
                hi: hi.cast_signed(),
                lo,
            });
        }
    }

    fn raise_to(&mut self, pending: Pending) {
        if let Phase::Running(cur) = self.phase {
            self.phase = Phase::Running(cur.max(pending));
        }
    }

    fn on_resync(&mut self) -> Result<(), GeometryError> {
        self.fence = Fence::Raised(self.overlays.requested());
        self.follow_overlays()?;
        self.raise_to(Pending::Restack);
        Ok(())
    }

    fn set_background(&self, color: Rgb) -> Result<(), ConnectionError> {
        let aux = ChangeWindowAttributesAux::new().background_pixel(color.packed());
        for window in [self.host.toplevel, self.host.video_host] {
            self.conn.change_window_attributes(window, &aux)?;
            self.conn.clear_area(false, window, 0, 0, 0, 0)?;
        }
        self.conn.flush()
    }

    fn shutdown(&mut self) -> Result<(), ConnectionError> {
        // The loop ends once it sees this phase.
        self.phase = Phase::Stopping;
        self.conn.unmap_window(self.host.toplevel)?;
        self.conn.flush()
    }

    fn unmap_overlays(&self) -> Result<(), ConnectionError> {
        for structure in self.work.structures.values() {
            structure.unmap(&self.conn)?;
        }
        self.conn.flush()
    }

    /// Republishes on any change; [`Scale`] compares exactly, so there is no
    /// tolerance to pick.
    fn refresh_display_scale(&mut self) -> Result<Pending, GeometryError> {
        let scale = crate::scale::query_display_scale(&self.display)?;
        if self.work.scale == scale {
            return Ok(Pending::Idle);
        }
        self.work.scale = scale;
        self.work.publish(&self.host);
        tracing::info!(target: "Platform", "display scale changed: {scale}");
        self.playback.window_changes().notify();
        Ok(Pending::Reconcile)
    }
}

impl Drop for GeoLoop {
    fn drop(&mut self) {
        self.overlays.publish_applied(u64::MAX);
        self.playback
            .lifecycle()
            .report(LifecycleEvent::Visible(false));
    }
}

fn geometric_fullscreen(
    conn: &RustConnection,
    root: Window,
    geom: Geom,
) -> Result<bool, ReplyError> {
    let rgeo = conn.get_geometry(root)?.reply()?;
    Ok(geom.2 >= i32::from(rgeo.width) && geom.3 >= i32::from(rgeo.height))
}

fn handle_event(state: &mut GeoLoop, ev: &Event) -> Result<Pending, GeometryError> {
    let parent = state.host.toplevel;
    let frame = state.frame;
    let is_parentish = |w: Window| w == parent || w == frame;
    let pending = match ev {
        Event::CreateNotify(e) if e.parent == state.host.video_host => {
            state.embed = Some(e.window);
            Pending::Reconcile
        }
        Event::ConfigureNotify(e) => {
            if is_parentish(e.window) {
                if e.window == parent
                    && let SyncRequest::Latched(value) = state.work.sync_request
                {
                    state.work.sync_request = SyncRequest::Configured(value);
                }
                Pending::Restack
            } else {
                Pending::Reconcile
            }
        }
        Event::CirculateNotify(e) => {
            if is_parentish(e.window) {
                Pending::Restack
            } else {
                Pending::Reconcile
            }
        }
        Event::PropertyNotify(e) => {
            if e.window == parent {
                Pending::Restack
            } else if e.window == state.host.root && e.atom == u32::from(AtomEnum::RESOURCE_MANAGER)
            {
                state.refresh_display_scale()?
            } else {
                Pending::Idle
            }
        }
        Event::ReparentNotify(e) if e.window == parent => {
            let new_frame = find_frame(&state.conn, parent, state.host.root)?;
            if new_frame != parent {
                watch_window(
                    &state.conn,
                    new_frame,
                    EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE,
                )?;
            }
            state.frame = new_frame;
            state.conn.flush()?;
            Pending::Restack
        }
        Event::MapNotify(e) if e.window == parent => {
            state.parent_mapped = true;
            state
                .playback
                .lifecycle()
                .report(LifecycleEvent::Visible(true));
            Pending::Refocus
        }
        Event::UnmapNotify(e) => {
            if e.window == parent {
                state.parent_mapped = false;
                state
                    .playback
                    .lifecycle()
                    .report(LifecycleEvent::Visible(false));
            }
            Pending::Reconcile
        }
        Event::DestroyNotify(e) => {
            if e.window == parent {
                state.playback.shutdown().request();
            }
            if Some(e.window) == state.embed {
                state.embed = None;
            }
            Pending::Idle
        }
        Event::ClientMessage(e) => {
            if e.window == parent && e.type_ == state.host.atoms.wm_protocols {
                state.on_wm_protocol(e.data.as_data32());
            }
            Pending::Idle
        }
        Event::XfixesSelectionNotify(e) => {
            if e.owner == x11rb::NONE {
                tracing::error!(target: "Platform", "{}", crate::lifecycle::COMPOSITOR_NOT_DETECTED_MSG);
                Pending::Idle
            } else {
                tracing::debug!(target: "Platform", "{}", crate::lifecycle::COMPOSITOR_DETECTED_MSG);
                Pending::Restack
            }
        }
        _ => Pending::Idle,
    };
    Ok(pending)
}

async fn drain_ready(source: &mut X11Source, state: &mut GeoLoop) -> Result<(), GeometryError> {
    loop {
        tokio::select! {
            biased;
            ev = source.next() => state.on_event(&ev?)?,
            () = std::future::ready(()) => return Ok(()),
        }
    }
}

fn geometry_thread_body(
    conn: Arc<RustConnection>,
    host: Arc<HostServices>,
    display: RealDisplay,
    proxied: Arc<SharedEmbed>,
    overlays: &Arc<Overlays>,
    playback: CoordinatorHandle,
    stop: &Notify,
) -> Result<(), GeometryError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;
    runtime.block_on(async {
        let shutdown = playback.shutdown().clone();
        let mut followed = overlays.followed_theme_color();
        let mut state = GeoLoop::new(
            conn.clone(),
            host,
            display,
            proxied,
            Arc::clone(overlays),
            playback,
        )?;
        let mut source = X11Source::new(conn)?;

        state.settle()?;
        while matches!(state.phase, Phase::Running(_)) {
            tokio::select! {
                ev = source.next() => {
                    state.on_event(&ev?)?;
                    drain_ready(&mut source, &mut state).await?;
                }
                () = shutdown.teardown() => state.shutdown()?,
                () = stop.notified() => state.shutdown()?,
                () = overlays.resync_requested() => state.on_resync()?,
                Ok(()) = followed.changed() => {
                    state.work.theme_color = followed.borrow_and_update().clone();
                }
                Ok(()) = state.work.theme_color.changed() => {
                    let color = *state.work.theme_color.borrow_and_update();
                    state.set_background(color)?;
                }
            }
            state.settle()?;
        }
        state.unmap_overlays()?;
        Ok(())
    })
}
