//! X11 input thread.

use std::ffi::c_int;
use std::sync::Arc;

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{Notify, watch};

use x11rb::connection::Connection as X11rbConnection;
use x11rb::cursor::Handle as X11rbCursorHandle;
use x11rb::errors::{ConnectionError, ReplyError, ReplyOrIdError};
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux as X11rbChangeWindowAttributesAux,
    ConnectionExt as X11rbXprotoConnection, Cursor, Window,
};
use x11rb::resource_manager::new_from_default;
use x11rb::rust_connection::RustConnection;
use xcb::{Xid, XidNew, x};
use xkbcommon::xkb::{self, x11 as xkb_x11};

use jfn_input::{HistoryDirection, PointerFocus, Router};
use jfn_linux_util::input::{Compose, ComposeError, jfn_input_dispatch_key_raw};
use jfn_playback::Shutdown;

use crate::conn_source::{XcbSource, XcbSourceError};
use crate::selection::{SelectionError, Selections};
use crate::x11_state::{HostServices, PaintServices};

use jfn_input::buttons;
use jfn_linux_util::xkb::to_cef_mods;
use jfn_platform_abi::cursor::CursorShape;
use jfn_platform_abi::event_flags::{
    EVENTFLAG_LEFT_MOUSE_BUTTON, EVENTFLAG_MIDDLE_MOUSE_BUTTON, EVENTFLAG_RIGHT_MOUSE_BUTTON,
};
use jfn_platform_abi::{DetachError, ExtentError};

const XKB_KEY_XF86BACK: u32 = 0x1008_ff26;
const XKB_KEY_XF86FORWARD: u32 = 0x1008_ff27;

#[derive(Clone)]
pub struct CursorChannel {
    latest: watch::Sender<CursorShape>,
}

impl CursorChannel {
    fn new() -> (Self, watch::Receiver<CursorShape>) {
        let (latest, shapes) = watch::channel(CursorShape::Pointer);
        (Self { latest }, shapes)
    }

    fn set(&self, shape: CursorShape) -> Result<(), InputError> {
        self.latest
            .send(shape)
            .map_err(|_| InputError::CursorClosed)
    }

    fn resend_latest(&self) -> Result<(), InputError> {
        let shape = *self.latest.borrow();
        self.set(shape)
    }
}

pub struct Handle {
    join: std::thread::JoinHandle<Result<(), InputError>>,
    cursor_join: std::thread::JoinHandle<Result<(), InputError>>,
    input_join: std::thread::JoinHandle<Result<(), InputError>>,
    cursor: CursorChannel,
    dispatch: UnboundedSender<QueuedInputEvent>,
    /// Ends the input loop. A stored permit covers a loop that has not reached
    /// its wait yet.
    stop: Arc<Notify>,
}

impl Handle {
    pub fn set_cursor(&self, shape: CursorShape) -> Result<(), InputError> {
        self.cursor.set(shape)
    }

    pub fn join(self) -> Result<(), DetachError> {
        let Self {
            join,
            cursor_join,
            input_join,
            cursor,
            dispatch,
            stop,
        } = self;
        stop.notify_one();
        // The input thread is the producer for both channels, so it must be
        // gone before either sender drops — otherwise a queued event is lost.
        let input = DetachError::finished("X11 input", join.join());
        drop(cursor);
        drop(dispatch);
        DetachError::first([
            input,
            DetachError::finished("X11 cursor", cursor_join.join()),
            DetachError::finished("X11 input dispatch", input_join.join()),
        ])
    }
}

enum QueuedInputEvent {
    KeyRaw {
        sym: u32,
        native: u32,
        modifiers: u32,
        pressed: c_int,
    },
    Char {
        cp: u32,
        modifiers: u32,
        native: u32,
    },
    Text {
        text: String,
        modifiers: u32,
    },
    HistoryNav {
        direction: HistoryDirection,
    },
    KeyboardFocus {
        gained: bool,
    },
    MouseButton {
        code: u32,
        pressed: c_int,
        x: i32,
        y: i32,
        modifiers: u32,
    },
    MouseMove {
        x: i32,
        y: i32,
        modifiers: u32,
    },
    MouseLeave {
        x: i32,
        y: i32,
        modifiers: u32,
    },
    Scroll {
        x: i32,
        y: i32,
        dx: i32,
        dy: i32,
        modifiers: u32,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum KeymapError {
    #[error("no usable XKB extension")]
    Extension,
    #[error("no core keyboard device")]
    Keyboard,
    #[error("no keymap for the xkb device")]
    Keymap,
    #[error("no keyboard state for the xkb device")]
    State,
}

#[derive(Debug, thiserror::Error)]
pub enum InputError {
    #[error("thread or runtime: {0}")]
    Runtime(#[from] std::io::Error),
    #[error(transparent)]
    Keymap(#[from] KeymapError),
    #[error(transparent)]
    Extent(#[from] ExtentError),
    #[error("input dispatch thread gone")]
    DispatchClosed,
    #[error("cursor thread gone")]
    CursorClosed,
    #[error("the input threads are not running")]
    NotRunning,
    #[error("input request: {0:?}")]
    Request(#[from] xcb::ConnError),
    #[error("input events: {0}")]
    Source(#[from] XcbSourceError),
    #[error(transparent)]
    Selection(#[from] SelectionError),
    #[error(transparent)]
    Compose(#[from] ComposeError),
    #[error("cursor request: {0}")]
    CursorRequest(#[from] ConnectionError),
    #[error("cursor theme: {0}")]
    CursorTheme(#[from] ReplyError),
    #[error("cursor: {0}")]
    Cursor(#[from] ReplyOrIdError),
}

#[derive(Debug, thiserror::Error)]
pub enum OverlayInputError {
    #[error("selecting pointer events: {0:?}")]
    Select(#[source] xcb::ProtocolError),
    #[error("grabbing buttons: {0:?}")]
    Grab(#[source] xcb::ProtocolError),
}

fn queue(
    dispatch: &UnboundedSender<QueuedInputEvent>,
    ev: QueuedInputEvent,
) -> Result<(), InputError> {
    dispatch.send(ev).map_err(|_| InputError::DispatchClosed)
}

struct State {
    conn: Arc<xcb::Connection>,
    host: Arc<HostServices>,
    selections: Arc<Selections>,
    xkb_ctx: xkb::Context,
    xkb_kmap: Option<xkb::Keymap>,
    xkb_st: Option<xkb::State>,
    xkb_device_id: i32,
    xkb_base_event: u8,
    modifiers: u32,
    compose: Compose,

    ptr_x: i32,
    ptr_y: i32,
    mouse_button_modifiers: u32,

    cursor: CursorChannel,
    dispatch: UnboundedSender<QueuedInputEvent>,
}

unsafe impl Send for State {}

fn setup_xkb(conn: &xcb::Connection, st: &mut State) -> Result<(), KeymapError> {
    let mut major = 0u16;
    let mut minor = 0u16;
    let mut base_event = 0u8;
    let mut base_error = 0u8;
    if !xkb_x11::setup_xkb_extension(
        conn,
        xkb_x11::MIN_MAJOR_XKB_VERSION,
        xkb_x11::MIN_MINOR_XKB_VERSION,
        xkb_x11::SetupXkbExtensionFlags::NoFlags,
        &mut major,
        &mut minor,
        &mut base_event,
        &mut base_error,
    ) {
        return Err(KeymapError::Extension);
    }
    st.xkb_base_event = base_event;

    let device_id = xkb_x11::get_core_keyboard_device_id(conn);
    if device_id < 0 {
        return Err(KeymapError::Keyboard);
    }
    st.xkb_device_id = device_id;

    let kmap =
        xkb_x11::keymap_new_from_device(&st.xkb_ctx, conn, device_id, xkb::KEYMAP_COMPILE_NO_FLAGS);
    if kmap.get_raw_ptr().is_null() {
        return Err(KeymapError::Keymap);
    }
    let state = xkb_x11::state_new_from_device(&kmap, conn, device_id);
    if state.get_raw_ptr().is_null() {
        return Err(KeymapError::State);
    }
    st.xkb_kmap = Some(kmap);
    st.xkb_st = Some(state);

    let required_map = xcb::xkb::MapPart::KEY_TYPES
        | xcb::xkb::MapPart::KEY_SYMS
        | xcb::xkb::MapPart::MODIFIER_MAP
        | xcb::xkb::MapPart::EXPLICIT_COMPONENTS
        | xcb::xkb::MapPart::KEY_ACTIONS
        | xcb::xkb::MapPart::VIRTUAL_MODS
        | xcb::xkb::MapPart::VIRTUAL_MOD_MAP;
    let required_events = xcb::xkb::EventType::STATE_NOTIFY
        | xcb::xkb::EventType::MAP_NOTIFY
        | xcb::xkb::EventType::NEW_KEYBOARD_NOTIFY;

    conn.send_request(&xcb::xkb::SelectEvents {
        device_spec: device_id as xcb::xkb::DeviceSpec,
        affect_which: required_events,
        clear: xcb::xkb::EventType::empty(),
        select_all: required_events,
        affect_map: required_map,
        map: required_map,
        details: &[],
    });
    Ok(())
}

fn update_keymap(conn: &xcb::Connection, st: &mut State) -> Result<(), KeymapError> {
    let kmap = xkb_x11::keymap_new_from_device(
        &st.xkb_ctx,
        conn,
        st.xkb_device_id,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    );
    if kmap.get_raw_ptr().is_null() {
        return Err(KeymapError::Keymap);
    }
    let new_state = xkb_x11::state_new_from_device(&kmap, conn, st.xkb_device_id);
    if new_state.get_raw_ptr().is_null() {
        return Err(KeymapError::State);
    }
    st.xkb_kmap = Some(kmap);
    st.xkb_st = Some(new_state);
    Ok(())
}

fn window_point(x: i32, y: i32) -> jfn_platform_abi::WindowPoint {
    jfn_platform_abi::WindowPoint::from_window(f64::from(x), f64::from(y))
}

const fn cef_modifiers(st: &State) -> u32 {
    st.modifiers | st.mouse_button_modifiers
}

/// The pointer position in the space the window's logical size names.
fn view_point(
    host: &HostServices,
    x: i32,
    y: i32,
) -> Result<jfn_platform_abi::LogicalPoint, ExtentError> {
    let parent = host.parent.load();
    let extent = crate::scale::extent(
        jfn_platform_abi::PhysicalSize {
            w: parent.width,
            h: parent.height,
        },
        parent.scale,
    )?;
    Ok(extent.to_logical_point(jfn_platform_abi::PhysicalPoint { x, y }))
}

fn handle_key(st: &mut State, detail: u8, pressed: bool) -> Result<(), InputError> {
    let Some(xst) = st.xkb_st.as_mut() else {
        return Ok(());
    };
    let kc_raw = u32::from(detail);
    let kc = xkb::Keycode::new(kc_raw);
    let sym: u32 = xst.key_get_one_sym(kc).raw();

    if sym == XKB_KEY_XF86BACK || sym == XKB_KEY_XF86FORWARD {
        let queued = if pressed {
            queue(
                &st.dispatch,
                QueuedInputEvent::HistoryNav {
                    direction: match sym {
                        XKB_KEY_XF86FORWARD => HistoryDirection::Forward,
                        _ => HistoryDirection::Back,
                    },
                },
            )
        } else {
            Ok(())
        };
        xst.update_key(
            kc,
            if pressed {
                xkb::KeyDirection::Down
            } else {
                xkb::KeyDirection::Up
            },
        );
        return queued;
    }

    let native = kc_raw.cast_signed() - 8; // X keycode → linux input code
    let mut queued = queue(
        &st.dispatch,
        QueuedInputEvent::KeyRaw {
            sym,
            native: native.cast_unsigned(),
            modifiers: st.modifiers,
            pressed: c_int::from(pressed),
        },
    );

    if pressed && queued.is_ok() {
        if let Some(text) = st.compose.feed(sym) {
            queued = queue(
                &st.dispatch,
                QueuedInputEvent::Text {
                    text,
                    modifiers: st.modifiers,
                },
            );
        } else if !st.compose.pending() {
            let cp = xst.key_get_utf32(kc);
            if cp > 0 {
                queued = queue(
                    &st.dispatch,
                    QueuedInputEvent::Char {
                        cp,
                        modifiers: st.modifiers,
                        native: native.cast_unsigned(),
                    },
                );
            }
        }
    }

    xst.update_key(
        kc,
        if pressed {
            xkb::KeyDirection::Down
        } else {
            xkb::KeyDirection::Up
        },
    );
    st.modifiers = to_cef_mods(xst);
    queued
}

fn handle_button(
    st: &mut State,
    detail: u8,
    event_x: i16,
    event_y: i16,
    pressed: bool,
) -> Result<(), InputError> {
    let button = u32::from(detail);
    let point = view_point(&st.host, i32::from(event_x), i32::from(event_y));

    if (4..=7).contains(&button) {
        if !pressed {
            return Ok(());
        }
        let point = point?;
        let (dx, dy) = match button {
            4 => (0, 120),
            5 => (0, -120),
            6 => (120, 0),
            7 => (-120, 0),
            _ => (0, 0),
        };
        return queue(
            &st.dispatch,
            QueuedInputEvent::Scroll {
                x: point.x,
                y: point.y,
                dx,
                dy,
                modifiers: cef_modifiers(st),
            },
        );
    }

    if button == 8 || button == 9 {
        if pressed {
            return queue(
                &st.dispatch,
                QueuedInputEvent::HistoryNav {
                    direction: match button {
                        9 => HistoryDirection::Forward,
                        _ => HistoryDirection::Back,
                    },
                },
            );
        }
        return Ok(());
    }

    let flag = match button {
        1 => EVENTFLAG_LEFT_MOUSE_BUTTON,
        2 => EVENTFLAG_MIDDLE_MOUSE_BUTTON,
        3 => EVENTFLAG_RIGHT_MOUSE_BUTTON,
        _ => return Ok(()),
    };
    if pressed {
        st.mouse_button_modifiers |= flag;
    } else {
        st.mouse_button_modifiers &= !flag;
    }

    // Browser bridge expects linux/input-event-codes.h button codes.
    let code: u32 = match button {
        1 => buttons::BTN_LEFT,
        2 => buttons::BTN_MIDDLE,
        3 => buttons::BTN_RIGHT,
        _ => return Ok(()),
    };
    let point = point?;
    if pressed {
        activate_parent(st)?;
    }
    queue(
        &st.dispatch,
        QueuedInputEvent::MouseButton {
            code,
            pressed: c_int::from(pressed),
            x: point.x,
            y: point.y,
            modifiers: cef_modifiers(st),
        },
    )
}

fn activate_parent(st: &State) -> Result<(), xcb::ConnError> {
    let ev = x::ClientMessageEvent::new(
        x::Window::new(st.host.toplevel),
        x::Atom::new(st.host.atoms.net_active_window),
        x::ClientMessageData::Data32([2, 0, 0, 0, 0]),
    );
    st.conn.send_request(&x::SendEvent {
        propagate: false,
        destination: x::SendEventDest::Window(x::Window::new(st.host.root)),
        event_mask: x::EventMask::SUBSTRUCTURE_NOTIFY | x::EventMask::SUBSTRUCTURE_REDIRECT,
        event: &ev,
    });
    st.conn.flush()
}

fn handle_motion(st: &mut State, ev: &xcb::x::MotionNotifyEvent) -> Result<(), InputError> {
    let point = view_point(&st.host, i32::from(ev.event_x()), i32::from(ev.event_y()))?;
    st.ptr_x = point.x;
    st.ptr_y = point.y;
    queue(
        &st.dispatch,
        QueuedInputEvent::MouseMove {
            x: st.ptr_x,
            y: st.ptr_y,
            modifiers: cef_modifiers(st),
        },
    )
}

fn handle_enter(st: &mut State, ev: &xcb::x::EnterNotifyEvent) -> Result<(), InputError> {
    st.cursor.resend_latest()?;
    let point = view_point(&st.host, i32::from(ev.event_x()), i32::from(ev.event_y()))?;
    st.ptr_x = point.x;
    st.ptr_y = point.y;
    queue(
        &st.dispatch,
        QueuedInputEvent::MouseMove {
            x: st.ptr_x,
            y: st.ptr_y,
            modifiers: cef_modifiers(st),
        },
    )
}

fn handle_leave(st: &State, ev: &xcb::x::LeaveNotifyEvent) -> Result<(), InputError> {
    let point = view_point(&st.host, i32::from(ev.event_x()), i32::from(ev.event_y()))?;
    queue(
        &st.dispatch,
        QueuedInputEvent::MouseLeave {
            x: point.x,
            y: point.y,
            modifiers: cef_modifiers(st),
        },
    )
}

fn handle_xkb_state_notify(st: &mut State, ev: &xcb::xkb::StateNotifyEvent) {
    if let Some(xst) = st.xkb_st.as_mut() {
        xst.update_mask(
            ev.base_mods().bits(),
            ev.latched_mods().bits(),
            ev.locked_mods().bits(),
            ev.base_group() as u32,
            ev.latched_group() as u32,
            ev.locked_group() as u32,
        );
        st.modifiers = to_cef_mods(xst);
    }
}

struct CursorState {
    conn: Arc<RustConnection>,
    host: Arc<HostServices>,
    // Never freed: `load_cursor` caches by name and hands back the same id, so
    // freeing leaves a dangling id the next lookup would re-hand out.
    cache: std::collections::HashMap<CursorShape, Cursor>,
    cursor_handle: X11rbCursorHandle,
}

unsafe impl Send for CursorState {}

fn apply_cursor(st: &mut CursorState, shape: CursorShape) -> Result<(), InputError> {
    let conn = &st.conn;
    // Pointer sits over the grabbed overlay windows, so the cursor must be set on
    // them, not the mpv window beneath.
    let windows = st.host.overlay_windows.load_full();
    if windows.is_empty() {
        return Ok(());
    }

    let cursor_id = if let Some(&id) = st.cache.get(&shape) {
        id
    } else {
        let id = if shape == CursorShape::None {
            let pix = conn.generate_id()?;
            conn.create_pixmap(1, pix, st.host.toplevel, 1, 1)?;
            let blank = conn.generate_id()?;
            conn.create_cursor(blank, pix, pix, 0, 0, 0, 0, 0, 0, 0, 0)?;
            conn.free_pixmap(pix)?;
            blank
        } else {
            let name = jfn_linux_util::cursor::icon_for(shape).name();
            let id = st.cursor_handle.load_cursor(&**conn, name)?;
            if id == x11rb::NONE {
                return Ok(());
            }
            id
        };
        st.cache.insert(shape, id);
        id
    };

    for w in windows.iter() {
        let aux = X11rbChangeWindowAttributesAux::new().cursor(cursor_id);
        conn.change_window_attributes(*w, &aux)?;
    }
    conn.flush()?;
    Ok(())
}

fn input_thread_body(mut st: State, stop: &Notify, shutdown: &Shutdown) -> Result<(), InputError> {
    setup_xkb(&st.conn.clone(), &mut st)?;

    // No STRUCTURE_NOTIFY here: window structure (geometry/map state) is watched
    // on a separate connection by the geometry thread. Select these events on
    // the same xcb connection this thread polls; event masks are per-client.
    let mask = x::EventMask::KEY_PRESS
        | x::EventMask::KEY_RELEASE
        | x::EventMask::BUTTON_PRESS
        | x::EventMask::BUTTON_RELEASE
        | x::EventMask::POINTER_MOTION
        | x::EventMask::ENTER_WINDOW
        | x::EventMask::LEAVE_WINDOW
        | x::EventMask::FOCUS_CHANGE;
    st.conn.send_request(&x::ChangeWindowAttributes {
        window: x::Window::new(st.host.toplevel),
        value_list: &[x::Cw::EventMask(mask)],
    });
    st.conn.flush()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;
    runtime.block_on(async {
        let mut source = XcbSource::new(st.conn.clone())?;

        loop {
            tokio::select! {
                ev = source.next() => handle_event(&mut st, ev?)?,
                () = shutdown.teardown() => return Ok(()),
                () = stop.notified() => return Ok(()),
            }
        }
    })
}

fn cursor_thread_body(
    host: Arc<HostServices>,
    paint: &PaintServices,
    mut shapes: watch::Receiver<CursorShape>,
) -> Result<(), InputError> {
    let conn = Arc::clone(&paint.control);
    let resources = new_from_default(&*conn)?;
    let cursor_handle = X11rbCursorHandle::new(&*conn, paint.screen.into(), &resources)?.reply()?;

    let mut st = CursorState {
        conn,
        host,
        cache: std::collections::HashMap::new(),
        cursor_handle,
    };

    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    runtime.block_on(async {
        while shapes.changed().await.is_ok() {
            let shape = *shapes.borrow_and_update();
            apply_cursor(&mut st, shape)?;
        }
        Ok(())
    })
}

fn dispatch_input_event(router: &Router, focus: &mut PointerFocus, ev: QueuedInputEvent) {
    match ev {
        QueuedInputEvent::KeyRaw {
            sym,
            native,
            modifiers,
            pressed,
        } => jfn_input_dispatch_key_raw(router, sym, native, modifiers, pressed),
        QueuedInputEvent::Char {
            cp,
            modifiers,
            native,
        } => router.typed(cp, modifiers, native),
        QueuedInputEvent::Text { text, modifiers } => {
            router.composed(&text, modifiers);
        }
        QueuedInputEvent::HistoryNav { direction } => router.history_nav(direction),
        QueuedInputEvent::KeyboardFocus { gained } => {
            router.keyboard_focus(c_int::from(gained));
        }
        QueuedInputEvent::MouseButton {
            code,
            pressed,
            x,
            y,
            modifiers,
        } => router.mouse_button(code, pressed, window_point(x, y), modifiers),
        QueuedInputEvent::MouseMove { x, y, modifiers } => {
            router.mouse_move(focus, window_point(x, y), modifiers);
        }
        QueuedInputEvent::MouseLeave { x, y, modifiers } => {
            router.mouse_leave(focus, window_point(x, y), modifiers);
        }
        QueuedInputEvent::Scroll {
            x,
            y,
            dx,
            dy,
            modifiers,
        } => router.scroll(window_point(x, y), dx, dy, modifiers),
    }
}

fn input_dispatch_thread_body(
    router: &Router,
    mut events: UnboundedReceiver<QueuedInputEvent>,
) -> Result<(), InputError> {
    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    let mut focus = PointerFocus::new();
    runtime.block_on(async {
        while let Some(ev) = events.recv().await {
            dispatch_input_event(router, &mut focus, ev);
        }
    });
    Ok(())
}

/// A focus change the window itself took or lost. A `NotifyGrab` or
/// `NotifyUngrab` mode is the menu's keyboard grab and changes nothing, and so
/// is a `NotifyPointer`, `NotifyPointerRoot` or `NotifyInferior` detail.
fn handle_focus(
    st: &State,
    mode: x::NotifyMode,
    detail: x::NotifyDetail,
    gained: bool,
) -> Result<(), InputError> {
    if matches!(mode, x::NotifyMode::Grab | x::NotifyMode::Ungrab) {
        return Ok(());
    }
    if matches!(
        detail,
        x::NotifyDetail::Pointer | x::NotifyDetail::PointerRoot | x::NotifyDetail::Inferior
    ) {
        return Ok(());
    }
    queue(&st.dispatch, QueuedInputEvent::KeyboardFocus { gained })
}

fn handle_event(st: &mut State, ev: xcb::Event) -> Result<(), InputError> {
    use xcb::Event;
    match ev {
        Event::X(x::Event::KeyPress(e)) => handle_key(st, e.detail(), true),
        Event::X(x::Event::KeyRelease(e)) => handle_key(st, e.detail(), false),
        Event::X(x::Event::ButtonPress(e)) => {
            handle_button(st, e.detail(), e.event_x(), e.event_y(), true)
        }
        Event::X(x::Event::ButtonRelease(e)) => {
            handle_button(st, e.detail(), e.event_x(), e.event_y(), false)
        }
        Event::X(x::Event::MotionNotify(e)) => handle_motion(st, &e),
        Event::X(x::Event::FocusIn(e)) => handle_focus(st, e.mode(), e.detail(), true),
        Event::X(x::Event::FocusOut(e)) => handle_focus(st, e.mode(), e.detail(), false),
        Event::X(x::Event::SelectionRequest(e)) => Ok(st.selections.on_selection_request(&e)?),
        Event::X(x::Event::SelectionNotify(e)) => Ok(st.selections.on_selection_notify(&e)?),
        Event::X(x::Event::SelectionClear(e)) => {
            st.selections.on_selection_clear(&e);
            Ok(())
        }
        Event::X(x::Event::EnterNotify(e)) => handle_enter(st, &e),
        Event::X(x::Event::LeaveNotify(e)) => handle_leave(st, &e),
        Event::Xkb(xkb_ev) => {
            use xcb::xkb;
            match xkb_ev {
                xkb::Event::StateNotify(e) => {
                    handle_xkb_state_notify(st, &e);
                    Ok(())
                }
                xkb::Event::MapNotify(_) | xkb::Event::NewKeyboardNotify(_) => {
                    let conn = st.conn.clone();
                    Ok(update_keymap(&conn, st)?)
                }
                _ => Ok(()),
            }
        }
        _ => Ok(()),
    }
}

/// Any of the threads failing requests the shutdown.
pub fn start(
    host: Arc<HostServices>,
    paint: Arc<PaintServices>,
    selections: Arc<Selections>,
    router: Arc<Router>,
    shutdown: &Shutdown,
) -> Result<Handle, InputError> {
    let (cursor, cursor_shapes) = CursorChannel::new();
    let (dispatch, dispatch_events) = unbounded_channel();
    let st = State {
        conn: Arc::clone(&paint.input),
        host: Arc::clone(&host),
        selections,
        xkb_ctx: xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
        xkb_kmap: None,
        xkb_st: None,
        xkb_device_id: -1,
        xkb_base_event: 0,
        modifiers: 0,
        compose: Compose::for_locale()?,
        ptr_x: 0,
        ptr_y: 0,
        mouse_button_modifiers: 0,
        cursor: cursor.clone(),
        dispatch: dispatch.clone(),
    };

    let input_join = std::thread::Builder::new()
        .name("jfn-x11-input-dispatch".into())
        .spawn({
            let shutdown = shutdown.clone();
            move || {
                input_dispatch_thread_body(&router, dispatch_events)
                    .inspect_err(|_| shutdown.request())
            }
        })?;

    let cursor_join = std::thread::Builder::new()
        .name("jfn-x11-cursor".into())
        .spawn({
            move || {
                cursor_thread_body(host, &paint, cursor_shapes)
                    .inspect_err(|error| tracing::error!(%error, "X11 cursor worker failed"))
            }
        })?;

    let stop = Arc::new(Notify::new());
    let loop_stop = stop.clone();
    let join = std::thread::Builder::new()
        .name("jfn-x11-input".into())
        .spawn({
            let shutdown = shutdown.clone();
            move || input_thread_body(st, &loop_stop, &shutdown).inspect_err(|_| shutdown.request())
        })?;

    Ok(Handle {
        join,
        cursor_join,
        input_join,
        cursor,
        dispatch,
        stop,
    })
}

/// Capture pointer input directly on a WM-managed overlay.
///
/// Buttons go through a *passive grab* (`GrabButton`), not event selection,
/// because only one client may select `ButtonPress` on a window and the WM may
/// already hold it — a grab is independent of selection and cannot conflict.
/// Must use the same xcb connection the input thread polls.
pub fn grab_overlay_input(conn: &xcb::Connection, window: Window) -> Result<(), OverlayInputError> {
    let w = x::Window::new(window);
    let mask =
        x::EventMask::POINTER_MOTION | x::EventMask::ENTER_WINDOW | x::EventMask::LEAVE_WINDOW;
    let attr_cookie = conn.send_request_checked(&x::ChangeWindowAttributes {
        window: w,
        value_list: &[x::Cw::EventMask(mask)],
    });
    let grab_cookie = conn.send_request_checked(&x::GrabButton {
        owner_events: true,
        grab_window: w,
        event_mask: x::EventMask::BUTTON_PRESS
            | x::EventMask::BUTTON_RELEASE
            | x::EventMask::POINTER_MOTION,
        pointer_mode: x::GrabMode::Async,
        keyboard_mode: x::GrabMode::Async,
        confine_to: x::Window::none(),
        cursor: x::Cursor::none(),
        button: x::ButtonIndex::Any,
        modifiers: x::ModMask::ANY,
    });
    conn.check_request(attr_cookie)
        .map_err(OverlayInputError::Select)?;
    conn.check_request(grab_cookie)
        .map_err(OverlayInputError::Grab)
}
