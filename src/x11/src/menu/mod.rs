use std::ffi::c_int;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::time::Sleep;
use x11rb::connection::Connection;
use x11rb::errors::{ConnectError, ConnectionError, ReplyError, ReplyOrIdError};
use x11rb::protocol::Event;
use x11rb::protocol::shm::ConnectionExt as ShmConnectionExt;
use x11rb::protocol::xinput::{self, ConnectionExt as _, XIEventMask};
use x11rb::protocol::xproto::{
    Colormap, ConfigureWindowAux, ConnectionExt as XprotoConnectionExt, CreateGCAux,
    CreateWindowAux, EventMask, Gcontext, GrabMode, GrabStatus, ImageFormat, Keysym, StackMode,
    Visualid, Window as XWindow, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use jfn_linux_util::menu::{MenuInputEvent, MenuPoint, MenuSpawnError, SoftwareMenu};
use jfn_platform_abi::{
    DetachError, Generation, MenuClose, MenuHandle, MenuHost, MenuMetrics, MenuOpenError,
    MenuOutcome, MenuPaint, MenuPlacement, MenuRequest, MenuShutdownError, PhysicalSize,
    PopupSurface, Unrepresentable, WindowBasis, WindowPoint,
};

use crate::conn_source::{X11Source, X11SourceError};
use crate::shm::{ShmError, shm_alloc, shm_free};
use crate::x11_state::{AlreadyInitialized, HostServices, PaintServices, ShmBuffer};

// Preserve the former 40 × 5 ms failure bound, without periodic retries.
const GRAB_WAIT: Duration = Duration::from_millis(200);

struct X11Menu {
    engine: Arc<SoftwareMenu>,
    popup: Arc<X11PopupSurface>,
    thread: Mutex<Option<JoinHandle<Result<(), PopupError>>>>,
}

#[derive(Debug, thiserror::Error)]
enum BuildError {
    #[error("the host window's screen is not on the menu's display connection")]
    NoMenuSite,
    #[error(transparent)]
    Anchor(#[from] Unrepresentable),
    #[error(transparent)]
    Id(#[from] ReplyOrIdError),
    #[error(transparent)]
    Connection(#[from] ConnectionError),
    #[error(transparent)]
    Reply(#[from] ReplyError),
    #[error("{cause}; releasing the window failed: {cleanup}")]
    Unwind {
        #[source]
        cause: Box<Self>,
        cleanup: ConnectionError,
    },
}

#[derive(Debug, thiserror::Error)]
enum PopupError {
    #[error("X11 connection: {0}")]
    Connect(#[from] ConnectError),
    #[error("runtime or socket: {0}")]
    Runtime(#[from] std::io::Error),
    #[error("events: {0}")]
    Source(#[from] X11SourceError),
    #[error("window: {0}")]
    Build(#[from] BuildError),
    #[error("pixels: {0}")]
    Shm(#[from] ShmError),
    #[error("{got} bytes of menu pixels do not fill {want}")]
    PixelCount { got: usize, want: usize },
    #[error("request: {0}")]
    Request(#[from] ConnectionError),
    #[error("reply: {0}")]
    Reply(#[from] ReplyError),
    #[error("the server refused the menu's grab: {0:?}")]
    GrabRefused(GrabStatus),
    #[error("another client kept its grab for {wait:?}", wait = GRAB_WAIT)]
    GrabContended,
}

/// The context menu, running between [`Self::start`] and the cleanup.
#[derive(Default)]
pub struct X11MenuHost {
    menu: OnceLock<X11Menu>,
}

#[derive(Debug, thiserror::Error)]
pub enum MenuStartError {
    #[error(transparent)]
    Spawn(#[from] MenuSpawnError),
    #[error("menu: {0}")]
    Started(#[from] AlreadyInitialized),
}

impl X11MenuHost {
    /// # Errors
    ///
    /// Fails when a menu thread cannot be created or the menu runs already.
    pub fn start(
        &self,
        host: Arc<HostServices>,
        paint: Arc<PaintServices>,
    ) -> Result<(), MenuStartError> {
        let (ops, mut queued) = unbounded_channel::<Op>();
        let popup = Arc::new(X11PopupSurface {
            tx: Mutex::new(Some(ops)),
            host: Arc::clone(&host),
        });
        let engine = Arc::new(SoftwareMenu::spawn(
            Arc::clone(&popup) as Arc<dyn PopupSurface>
        )?);
        let thread = std::thread::Builder::new()
            .name("jfn-x11-menu".into())
            .spawn({
                let (popup, engine) = (Arc::clone(&popup), Arc::clone(&engine));
                move || {
                    let ended = popup_thread(&mut queued, host, paint, &engine)
                        .inspect_err(|error| tracing::error!(%error, "X11 popup worker failed"));
                    popup.close(queued);
                    ended
                }
            })
            .map_err(|source| MenuSpawnError::Thread {
                thread: "menu popup",
                source,
            })?;
        engine.warm();
        self.menu
            .set(X11Menu {
                engine,
                popup,
                thread: Mutex::new(Some(thread)),
            })
            .map_err(|_| AlreadyInitialized)?;
        Ok(())
    }

    /// Ends the menu and joins its threads.
    ///
    /// # Errors
    ///
    /// Returns the first menu thread that failed or panicked.
    pub fn release(&self) -> Result<(), DetachError> {
        let Some(menu) = self.menu.get() else {
            return Ok(());
        };
        let engine = menu
            .engine
            .shutdown()
            .map_err(|e| DetachError::new("X11 menu", e));
        *menu.popup.tx.lock() = None;
        let thread = menu.thread.lock().take();
        let popup = thread.map_or(Ok(()), |thread| {
            DetachError::finished("X11 menu popup", thread.join())
        });
        DetachError::first([engine, popup])
    }
}

impl MenuHost for X11MenuHost {
    fn open(&self, req: MenuRequest) -> Result<MenuHandle, MenuOpenError> {
        let Some(menu) = self.menu.get() else {
            req.on_selected.resolve(MenuOutcome::Dismissed);
            return Err(MenuOpenError::EngineUnavailable);
        };
        menu.engine.open(req)
    }

    fn hide(&self, handle: MenuHandle) -> Result<(), jfn_platform_abi::MenuHideError> {
        self.menu
            .get()
            .map_or(Ok(()), |menu| menu.engine.hide(handle))
    }

    fn shutdown(&self) -> Result<(), MenuShutdownError> {
        self.menu
            .get()
            .map_or(Ok(()), |menu| menu.engine.shutdown())
    }
}

struct X11PopupSurface {
    /// `None` once the popup thread takes no more work.
    tx: Mutex<Option<UnboundedSender<Op>>>,
    host: Arc<HostServices>,
}

impl X11PopupSurface {
    fn send(&self, op: Op) {
        let sent = self.tx.lock().as_ref().map(|tx| tx.send(op));
        if !matches!(sent, Some(Ok(()))) {
            tracing::error!("X11 popup worker unavailable");
        }
    }

    fn close(&self, rx: UnboundedReceiver<Op>) {
        *self.tx.lock() = None;
        // Dropping `rx` drops every queued `Op::Create`'s `done` sender.
        drop(rx);
    }
}

impl PopupSurface for X11PopupSurface {
    fn metrics(&self) -> MenuMetrics {
        MenuMetrics {
            scale: self.host.parent.load().scale,
            clamp_ph: None,
        }
    }

    fn window_basis(&self) -> WindowBasis {
        WindowBasis::FIXED
    }

    fn create(&self, generation: Generation, place: MenuPlacement, done: oneshot::Sender<()>) {
        self.send(Op::Create {
            generation,
            place,
            done,
        });
    }

    fn present(&self, paint: MenuPaint) {
        self.send(Op::Present(paint));
    }

    fn destroy(&self, generation: Generation, _reason: MenuClose) {
        self.send(Op::Destroy { generation });
    }
}

enum Op {
    Create {
        generation: Generation,
        place: MenuPlacement,
        done: oneshot::Sender<()>,
    },
    Present(MenuPaint),
    Destroy {
        generation: Generation,
    },
}

/// Runs on the popup thread: a private current-thread runtime waits on the X
/// connection, the op queue and the grab deadline.
fn popup_thread(
    rx: &mut UnboundedReceiver<Op>,
    host: Arc<HostServices>,
    paint: Arc<PaintServices>,
    engine: &SoftwareMenu,
) -> Result<(), PopupError> {
    let (conn, screen) = x11rb::connect(None)?;
    let conn = Arc::new(conn);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    // The socket registers with the runtime entered here, the one that awaits
    // it below.
    let mut source = {
        let _entered = runtime.enter();
        X11Source::new(conn.clone())
    }?;
    // XI 2.1 delivers raw releases even while another client owns the grab.
    // Select before the first attempt, so a release cannot be lost between a
    // failed grab and arming its wakeup. Selection lasts only while waiting.
    let raw_root = match conn.xinput_xi_query_version(2, 1) {
        Ok(version) => {
            let version = version.reply()?;
            ((version.major_version, version.minor_version) >= (2, 1))
                .then(|| conn.setup().roots[screen].root)
        }
        Err(ConnectionError::UnsupportedExtension) => None,
        Err(e) => return Err(e.into()),
    };
    let mut state = PopupLoop {
        keymap: Keymap::query(&conn)?,
        conn,
        host,
        paint,
        engine,
        phase: Phase::Idle,
        raw_root,
        grab_timeout: None,
    };
    tracing::debug!(target: "x11::menu", "popup: started");
    let ended: Result<(), PopupError> = runtime.block_on(async {
        loop {
            tokio::select! {
                event = source.next() => state.on_event(&event?)?,
                op = rx.recv() => match op {
                    Some(op) => state.on_op(op)?,
                    None => return Ok(()),
                },
                generation = grab_deadline(&mut state.grab_timeout) => {
                    state.on_grab_deadline(generation)?;
                }
            }
        }
    });
    let torn_down = state.tear_down();
    ended?;
    Ok(torn_down?)
}

enum Phase {
    Idle,
    Grabbing(Window),
    Open(Window),
}

impl Phase {
    const fn window(&mut self) -> Option<&mut Window> {
        match self {
            Self::Idle => None,
            Self::Grabbing(window) | Self::Open(window) => Some(window),
        }
    }
}

struct Window {
    generation: Generation,
    logical: jfn_platform_abi::LogicalSize,
    win: XWindow,
    gc: Gcontext,
    buf: ShmBuffer,
    /// Held for the lifetime of the popup window; dropping it notifies the menu.
    _done: oneshot::Sender<()>,
}

struct PopupLoop<'a> {
    conn: Arc<RustConnection>,
    host: Arc<HostServices>,
    paint: Arc<PaintServices>,
    engine: &'a SoftwareMenu,
    keymap: Keymap,
    phase: Phase,
    raw_root: Option<XWindow>,
    /// The armed grab deadline and the menu it was armed for.
    grab_timeout: Option<(Generation, Pin<Box<Sleep>>)>,
}

/// Resolves when the armed grab deadline passes, with the menu it was armed
/// for; never while none is armed.
async fn grab_deadline(timeout: &mut Option<(Generation, Pin<Box<Sleep>>)>) -> Generation {
    match timeout {
        Some((generation, deadline)) => {
            deadline.as_mut().await;
            *generation
        }
        None => std::future::pending().await,
    }
}

impl PopupLoop<'_> {
    fn on_op(&mut self, op: Op) -> Result<(), PopupError> {
        match op {
            Op::Create {
                generation,
                place,
                done,
            } => self.create(generation, place, done)?,
            Op::Present(paint) => self.present(&paint)?,
            Op::Destroy { generation } => {
                if self.owns(generation) {
                    self.tear_down()?;
                }
            }
        }
        Ok(())
    }

    fn owns(&mut self, generation: Generation) -> bool {
        self.phase
            .window()
            .is_some_and(|w| w.generation == generation)
    }

    fn create(
        &mut self,
        generation: Generation,
        place: MenuPlacement,
        done: oneshot::Sender<()>,
    ) -> Result<(), PopupError> {
        self.tear_down()?;
        self.phase = Phase::Grabbing(self.build(generation, place, done)?);
        self.watch_releases(true)?;
        self.try_grab()?;
        if matches!(self.phase, Phase::Grabbing(_)) {
            self.grab_timeout = Some((generation, Box::pin(tokio::time::sleep(GRAB_WAIT))));
        }
        Ok(())
    }

    /// The grab deadline armed for `generation` passed. It fires once: the
    /// deadline is disarmed before anything else.
    fn on_grab_deadline(&mut self, generation: Generation) -> Result<(), PopupError> {
        self.grab_timeout = None;
        if self.owns(generation) && matches!(self.phase, Phase::Grabbing(_)) {
            // One final attempt covers owners releasing an explicit grab
            // without a button/key event. This is a failure deadline, not
            // a recurring poll.
            self.try_grab()?;
            if matches!(self.phase, Phase::Grabbing(_)) {
                return Err(PopupError::GrabContended);
            }
        }
        Ok(())
    }

    fn watch_releases(&self, enabled: bool) -> Result<(), ReplyError> {
        let Some(root) = self.raw_root else {
            return Ok(());
        };
        let mask = if enabled {
            vec![XIEventMask::RAW_BUTTON_RELEASE | XIEventMask::RAW_KEY_RELEASE]
        } else {
            Vec::new()
        };
        let masks = [xinput::EventMask {
            deviceid: xinput::Device::ALL_MASTER.into(),
            mask,
        }];
        self.conn.xinput_xi_select_events(root, &masks)?.check()
    }

    fn finish_grab_wait(&mut self) -> Result<(), ReplyError> {
        self.grab_timeout = None;
        self.watch_releases(false)
    }

    fn build(
        &self,
        generation: Generation,
        place: MenuPlacement,
        done: oneshot::Sender<()>,
    ) -> Result<Window, BuildError> {
        let (anchor, extent) = (place.anchor, place.view.physical());
        let site = self.menu_site().ok_or(BuildError::NoMenuSite)?;
        let (wx, wy) = Self::place(&site, anchor, extent)?;
        let win = self.conn.generate_id()?;
        let aux = CreateWindowAux::new()
            .background_pixel(0)
            .border_pixel(0)
            .override_redirect(1)
            .event_mask(EventMask::EXPOSURE)
            .colormap(site.colormap);
        self.conn.create_window(
            site.depth,
            win,
            site.root,
            wx as i16,
            wy as i16,
            extent.w as u16,
            extent.h as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            site.visual,
            &aux,
        )?;
        let gc = match self.conn.generate_id() {
            Ok(gc) => gc,
            Err(e) => return Err(self.unwind(e.into(), win, None)),
        };
        if let Err(e) = self.realize(win, gc) {
            return Err(self.unwind(e, win, Some(gc)));
        }
        tracing::debug!(target: "x11::menu", "build: window 0x{win:x} created+mapped");
        Ok(Window {
            generation,
            logical: place.view.logical(),
            win,
            gc,
            buf: ShmBuffer::empty(),
            _done: done,
        })
    }

    fn unwind(&self, cause: BuildError, win: XWindow, gc: Option<Gcontext>) -> BuildError {
        let released = gc
            .map_or(Ok(()), |gc| self.conn.free_gc(gc).map(drop))
            .and_then(|()| self.conn.destroy_window(win).map(drop));
        match released {
            Ok(()) => cause,
            Err(cleanup) => BuildError::Unwind {
                cause: Box::new(cause),
                cleanup,
            },
        }
    }

    fn realize(&self, win: XWindow, gc: Gcontext) -> Result<(), BuildError> {
        let conn = &*self.conn;
        let create_gc = conn.create_gc(gc, win, &CreateGCAux::new())?;
        let map = conn.map_window(win)?;
        let raise =
            conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))?;
        conn.get_geometry(win)
            .map_err(ReplyError::from)
            .and_then(x11rb::cookie::Cookie::reply)?;
        create_gc.check()?;
        map.check()?;
        raise.check()?;
        Ok(())
    }

    /// Where a menu window opens, or `None` when the host window's screen is not
    /// on this connection.
    fn menu_site(&self) -> Option<MenuSite> {
        let (host, paint) = (&self.host, &self.paint);
        let parent = host.parent.load();
        let screen = self
            .conn
            .setup()
            .roots
            .iter()
            .find(|s| s.root == host.root)?;
        Some(MenuSite {
            visual: paint.argb_visual,
            depth: paint.argb_depth,
            colormap: paint.colormap,
            root: host.root,
            parent_x: parent.origin_x,
            parent_y: parent.origin_y,
            scale: parent.scale,
            root_w: i32::from(screen.width_in_pixels),
            root_h: i32::from(screen.height_in_pixels),
        })
    }

    /// The root-relative top-left of a window of `extent` whose anchor is
    /// `anchor`, kept inside the root.
    fn place(
        site: &MenuSite,
        anchor: WindowPoint,
        extent: PhysicalSize,
    ) -> Result<(i32, i32), Unrepresentable> {
        let (w, h) = (extent.w, extent.h);
        let (anchor_x, anchor_y) = anchor.floor();
        let mut x = site.parent_x + site.scale.to_physical(anchor_x)?;
        let mut y = site.parent_y + site.scale.to_physical(anchor_y)?;
        if x + w > site.root_w {
            x = (site.root_w - w).max(0);
        }
        if y + h > site.root_h {
            let above = y - h;
            y = if above >= 0 {
                above
            } else {
                (site.root_h - h).max(0)
            };
        }
        Ok((x.max(0), y.max(0)))
    }

    fn present(&mut self, paint: &MenuPaint) -> Result<(), PopupError> {
        if !self.owns(paint.generation) {
            return Ok(());
        }
        let conn = Arc::clone(&self.conn);
        let Some(window) = self.phase.window() else {
            return Ok(());
        };
        let (w, h) = (paint.buffer.w.max(1), paint.buffer.h.max(1));
        shm_alloc(&mut window.buf, &conn, w, h)?;
        let pixels = window.buf.pixels_mut();
        if pixels.len() != paint.pixels.len() {
            return Err(PopupError::PixelCount {
                got: paint.pixels.len(),
                want: pixels.len(),
            });
        }
        pixels.copy_from_slice(&paint.pixels);
        conn.shm_put_image(
            window.win,
            window.gc,
            w as u16,
            h as u16,
            0,
            0,
            w as u16,
            h as u16,
            0,
            0,
            32,
            u8::from(ImageFormat::Z_PIXMAP),
            false,
            window.buf.seg(),
            0,
        )?;
        Ok(conn.flush()?)
    }

    fn try_grab(&mut self) -> Result<(), PopupError> {
        let Phase::Grabbing(window) = &self.phase else {
            return Ok(());
        };
        let (generation, logical) = (window.generation, window.logical);
        match grab_modal(&self.conn, window.win)? {
            GrabAttempt::Ready => {
                self.finish_grab_wait()?;
                let Phase::Grabbing(window) = std::mem::replace(&mut self.phase, Phase::Idle)
                else {
                    return Ok(());
                };
                self.phase = Phase::Open(window);
                tracing::debug!(target: "x11::menu", "grab: menu is modal");
                self.engine.on_ready(generation, logical);
                Ok(())
            }
            GrabAttempt::Busy => Ok(()),
        }
    }

    fn on_event(&mut self, ev: &Event) -> Result<(), PopupError> {
        if matches!(self.phase, Phase::Grabbing(_))
            && matches!(
                ev,
                Event::XinputRawButtonRelease(_) | Event::XinputRawKeyRelease(_)
            )
        {
            return self.try_grab();
        }
        let Phase::Open(window) = &self.phase else {
            return Ok(());
        };
        let pointer = |x: i16, y: i16, press: bool| MenuInputEvent::Pointer {
            at: MenuPoint::Physical {
                x: c_int::from(x),
                y: c_int::from(y),
            },
            press,
        };
        let event = match ev {
            Event::Expose(_) => MenuInputEvent::Expose,
            Event::MotionNotify(e) => pointer(e.event_x, e.event_y, false),
            Event::ButtonPress(e) => pointer(e.event_x, e.event_y, true),
            Event::KeyPress(e) => MenuInputEvent::Key(self.keymap.lookup(e.detail)),
            _ => return Ok(()),
        };
        self.engine.input(window.generation, event);
        Ok(())
    }

    fn tear_down(&mut self) -> Result<(), ReplyError> {
        let unwatched = self.finish_grab_wait();
        let (Phase::Grabbing(mut window) | Phase::Open(mut window)) =
            std::mem::replace(&mut self.phase, Phase::Idle)
        else {
            return unwatched;
        };
        let pointer = self.conn.ungrab_pointer(x11rb::CURRENT_TIME).map(drop);
        let keyboard = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME).map(drop);
        let detached = shm_free(&mut window.buf, &self.conn);
        let gc = self.conn.free_gc(window.gc).map(drop);
        let destroyed = self.conn.destroy_window(window.win).map(drop);
        let flushed = self.conn.flush();
        tracing::debug!(target: "x11::menu", "tear_down: window 0x{:x} gone", window.win);
        unwatched?;
        detached?;
        pointer.and(keyboard).and(gc).and(destroyed).and(flushed)?;
        Ok(())
    }
}

struct MenuSite {
    visual: Visualid,
    depth: u8,
    colormap: Colormap,
    root: XWindow,
    parent_x: i32,
    parent_y: i32,
    scale: jfn_platform_abi::Scale,
    root_w: i32,
    root_h: i32,
}

#[derive(Debug, PartialEq, Eq)]
enum GrabAttempt {
    Ready,
    Busy,
}

const fn grab_status(status: GrabStatus) -> Result<GrabAttempt, PopupError> {
    match status {
        GrabStatus::SUCCESS => Ok(GrabAttempt::Ready),
        GrabStatus::ALREADY_GRABBED | GrabStatus::FROZEN => Ok(GrabAttempt::Busy),
        refused => Err(PopupError::GrabRefused(refused)),
    }
}

fn grab_modal(conn: &RustConnection, win: XWindow) -> Result<GrabAttempt, PopupError> {
    let pointer = conn
        .grab_pointer(
            false,
            win,
            EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            x11rb::CURRENT_TIME,
        )?
        .reply()?;
    if grab_status(pointer.status)? == GrabAttempt::Busy {
        return Ok(GrabAttempt::Busy);
    }
    let keyboard = conn
        .grab_keyboard(
            false,
            win,
            x11rb::CURRENT_TIME,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )?
        .reply()?;
    let keyboard = grab_status(keyboard.status)?;
    if keyboard == GrabAttempt::Busy {
        // Do not hold half a modal grab while waiting for another owner.
        conn.ungrab_pointer(x11rb::CURRENT_TIME)?;
        conn.flush()?;
    }
    Ok(keyboard)
}

struct Keymap {
    min_keycode: u8,
    per: u8,
    syms: Vec<Keysym>,
}

impl Keymap {
    fn query(conn: &RustConnection) -> Result<Self, ReplyError> {
        let setup = conn.setup();
        let min = setup.min_keycode;
        let max = setup.max_keycode;
        let count = max - min + 1;
        let mapping = conn.get_keyboard_mapping(min, count)?.reply()?;
        Ok(Self {
            min_keycode: min,
            per: mapping.keysyms_per_keycode,
            syms: mapping.keysyms,
        })
    }

    fn lookup(&self, keycode: u8) -> Keysym {
        if self.per == 0 || keycode < self.min_keycode {
            return 0;
        }
        let idx = (keycode - self.min_keycode) as usize * self.per as usize;
        self.syms.get(idx).copied().unwrap_or(0)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod grab_tests {
    use super::*;
    use x11rb::protocol::xtest::ConnectionExt as _;

    #[test]
    #[ignore = "requires an isolated X11 server with XInput 2.1 and XTEST"]
    fn contention_release_wakeup_and_partial_grab_cleanup() {
        let (owner, screen) = x11rb::connect(None).unwrap();
        let (popup, _) = x11rb::connect(None).unwrap();
        let popup = Arc::new(popup);
        let root = owner.setup().roots[screen].root;
        let win = popup.generate_id().unwrap();
        popup
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                win,
                root,
                0,
                0,
                20,
                20,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().override_redirect(1),
            )
            .unwrap()
            .check()
            .unwrap();
        popup.map_window(win).unwrap().check().unwrap();
        let version = popup
            .xinput_xi_query_version(2, 1)
            .unwrap()
            .reply()
            .unwrap();
        assert!((version.major_version, version.minor_version) >= (2, 1));
        popup
            .xinput_xi_select_events(
                root,
                &[xinput::EventMask {
                    deviceid: xinput::Device::ALL_MASTER.into(),
                    mask: vec![XIEventMask::RAW_BUTTON_RELEASE],
                }],
            )
            .unwrap()
            .check()
            .unwrap();

        assert_eq!(grab_modal(&owner, root).unwrap(), GrabAttempt::Ready);
        assert_eq!(grab_modal(&popup, win).unwrap(), GrabAttempt::Busy);
        // Raw release must reach the waiting client even while the other
        // connection owns the pointer. A core ButtonRelease cannot do this.
        for event in [
            x11rb::protocol::xproto::BUTTON_PRESS_EVENT,
            x11rb::protocol::xproto::BUTTON_RELEASE_EVENT,
        ] {
            owner
                .xtest_fake_input(event, 1, x11rb::CURRENT_TIME, root, 0, 0, 0)
                .unwrap()
                .check()
                .unwrap();
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut source = X11Source::new(Arc::clone(&popup)).unwrap();
            let woken = async {
                while !matches!(
                    source.next().await.unwrap(),
                    Event::XinputRawButtonRelease(_) | Event::XinputRawKeyRelease(_)
                ) {}
            };
            tokio::time::timeout(Duration::from_secs(5), woken)
                .await
                .unwrap();
        });

        owner
            .ungrab_pointer(x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        // The keyboard is still held: a failed keyboard grab must release
        // the pointer it just acquired, so another client can take it.
        assert_eq!(grab_modal(&popup, win).unwrap(), GrabAttempt::Busy);
        assert_eq!(grab_modal(&owner, root).unwrap(), GrabAttempt::Ready);
        owner
            .ungrab_pointer(x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        owner
            .ungrab_keyboard(x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        assert_eq!(grab_modal(&popup, win).unwrap(), GrabAttempt::Ready);
        popup
            .ungrab_pointer(x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        popup
            .ungrab_keyboard(x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        popup.destroy_window(win).unwrap().check().unwrap();
    }
}
