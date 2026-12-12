//! Ordered Wayland seat and popup dispatch on the application's display.
//!
//! Protocol destinations own input delivery. The content adapter translates
//! resolved events into the application's input callbacks; popup contents
//! register their own adapter on the same queue.

use crate::popup_protocol::{PopupCommand, Popups};
use crate::protocol::{InputTarget, SeatInput, SurfacePoint};
use nix::sys::socket::{MsgFlags, recv};
use parking_lot::Mutex;
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::xdg::XdgShell;
use std::ffi::{c_int, c_void};
use std::io::ErrorKind;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::Instant;
use wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter;

use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::keyboard::{
    KeyEvent, KeyboardHandler, Keymap, Keysym, Modifiers, RawModifiers, RepeatInfo,
};
use smithay_client_toolkit::seat::pointer::{
    PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer,
};
use smithay_client_toolkit::seat::touch::TouchHandler;
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{delegate_dispatch2, delegate_registry, registry_handlers};
use wayland_backend::client::{Backend, WaylandError};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface, wl_touch};
use wayland_client::{Connection, Dispatch, DispatchError, EventQueue, Proxy, QueueHandle};
use xkbcommon::xkb;

use jfn_input::buttons::{BTN_BACK, BTN_EXTRA, BTN_FORWARD, BTN_SIDE};
use jfn_input::{HistoryDirection, PointerFocus, TouchPhase};
use jfn_platform_abi::WindowPoint;
use jfn_platform_abi::event_flags::{
    EVENTFLAG_ALT_DOWN, EVENTFLAG_CONTROL_DOWN, EVENTFLAG_SHIFT_DOWN,
};

use crate::runtime::WlRuntime;
use jfn_platform_abi::cursor::CursorShape;

/// Input serials published for requests from application callbacks.
pub struct SeatShared {
    // Interactive move/resize requires the serial of the pointer press or
    // touch down whose implicit grab drives the drag — a later key press
    // serial would be rejected.
    last_button_serial: AtomicU32,
    // xdg_popup.grab accepts the serial of any press-type input event; tracking
    // key presses too keeps the serial fresh for keyboard-opened `<select>`s
    // (Enter/Space), which grab without any button press to cite.
    last_input_serial: AtomicU32,
}

impl SeatShared {
    pub(crate) fn new() -> Self {
        Self {
            last_button_serial: AtomicU32::new(0),
            last_input_serial: AtomicU32::new(0),
        }
    }

    pub(crate) fn last_button_serial(&self) -> u32 {
        self.last_button_serial.load(Ordering::Acquire)
    }

    pub(crate) fn last_input_serial(&self) -> u32 {
        self.last_input_serial.load(Ordering::Acquire)
    }
}

pub type MouseMoveFn = fn(focus: &mut PointerFocus, p: WindowPoint, mods: u32);
pub type MouseLeaveFn = fn(focus: &mut PointerFocus, p: WindowPoint, mods: u32);
pub type MouseButtonFn = fn(button: u32, pressed: c_int, p: WindowPoint, mods: u32);
pub type PointerCancelFn = fn();
pub type ScrollFn = fn(p: WindowPoint, dx: i32, dy: i32, mods: u32);
pub type HistoryNavFn = fn(direction: HistoryDirection);
pub type KbFocusFn = fn(gained: c_int);
pub type KeyFn = fn(keysym: u32, native_code: u32, mods: u32, pressed: c_int);
pub type CharFn = fn(codepoint: u32, mods: u32, native_code: u32);
pub type TouchFn = fn(id: i32, phase: TouchPhase, p: WindowPoint, mods: u32);

#[derive(Clone, Copy)]
pub struct Callbacks {
    pub mouse_move: Option<MouseMoveFn>,
    pub mouse_leave: Option<MouseLeaveFn>,
    pub mouse_button: Option<MouseButtonFn>,
    pub pointer_cancel: Option<PointerCancelFn>,
    pub scroll: Option<ScrollFn>,
    pub history_nav: Option<HistoryNavFn>,
    pub kb_focus: Option<KbFocusFn>,
    pub key: Option<KeyFn>,
    pub char_: Option<CharFn>,
    pub touch: Option<TouchFn>,
}

unsafe impl Send for Callbacks {}
unsafe impl Sync for Callbacks {}

// Safety: State is only ever accessed from the input thread after the
// worker is spawned. xkbcommon's raw pointers are not Send by default; this
// crate restricts them to the worker thread by construction.
unsafe impl Send for State {}

/// The armed key-repeat timer: the key it repeats, when it next fires, and the
/// period it re-arms with.
struct KeyRepeat {
    key: KeyEvent,
    deadline: Instant,
    period: Duration,
}

pub(crate) struct State {
    pub(crate) rt: &'static WlRuntime,
    cb: Callbacks,
    registry: RegistryState,
    seats: SeatState,
    outputs: OutputState,
    pub(crate) compositor: CompositorState,
    shm: Shm,
    pointer: Option<ThemedPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    touch: Option<wl_touch::WlTouch>,

    pub(crate) qh: QueueHandle<Self>,
    pub(crate) seat: wl_seat::WlSeat,
    pub(crate) popups: Popups,
    pub(crate) protocol: SeatInput,
    popup_commands: UnboundedReceiver<PopupCommand>,
    pointer_serial: u32,

    // Scroll accumulation across a single pointer frame.
    scroll_dx: f64,
    scroll_dy: f64,
    scroll_v120_x: i32,
    scroll_v120_y: i32,
    scroll_have_v120: bool,

    xkb_ctx: xkb::Context,
    xkb_kmap: Option<xkb::Keymap>,
    modifiers: u32,

    // Latest desired cursor (re-applied on pointer enter).
    cursor_type: Arc<AtomicU32>,

    /// Set by [`InputThread::shutdown`]; the loop ends on the wake after it.
    stop: Arc<AtomicBool>,
    /// Bumped by every arm/disarm; a firing that finds the generation changed
    /// under it leaves the timer as the arm/disarm set it instead of re-arming.
    repeat_generation: u64,
    repeat_rate: i32,
    repeat_delay: i32,
    /// The loop sleeps until its deadline; `None` is a disarmed timer.
    repeat: Option<KeyRepeat>,
    /// The last key press, so a `Repeated` event carrying no UTF-8 can stand
    /// for the text the press carried.
    pressed_key: Option<KeyEvent>,
    pub(crate) selection: crate::selection::SelectionState,
}

impl State {
    fn key_repeats(&self, raw_code: u32) -> bool {
        self.xkb_kmap
            .as_ref()
            .is_some_and(|km| km.key_repeats((raw_code + 8).into()))
    }

    fn apply_cursor(&mut self, conn: &Connection) {
        let cef = CursorShape::from_cef(self.cursor_type.load(Ordering::Relaxed).cast_signed())
            .unwrap_or(CursorShape::Pointer);
        let Some(pointer) = &self.pointer else { return };
        // set_cursor/hide_cursor reuse the pointer's last enter serial, so they
        // are a protocol error until the pointer has entered one of our surfaces.
        if self.pointer_serial == 0 {
            return;
        }
        let _ = if cef == CursorShape::None {
            pointer.hide_cursor()
        } else {
            pointer.set_cursor(conn, jfn_linux_util::cursor::icon_for(cef))
        };
    }

    fn arm_repeat(&mut self, key: KeyEvent) {
        if self.repeat_rate <= 0 {
            self.disarm_repeat();
            return;
        }
        self.disarm_repeat();
        // A zero delay would fire the first repeat in the same breath as the
        // press, so a reported delay/rate of 0 must not reach 0ms.
        let period = Duration::from_millis(u64::from(
            (1000u32 / self.repeat_rate.cast_unsigned()).max(1),
        ));
        let delay = Duration::from_millis(self.repeat_delay.max(1) as u64);
        self.repeat = Some(KeyRepeat {
            key,
            deadline: Instant::now() + delay,
            period,
        });
    }

    fn disarm_repeat(&mut self) {
        self.repeat = None;
        self.repeat_generation = self.repeat_generation.wrapping_add(1);
    }

    /// The repeat deadline passed: sends the repeat and re-arms one period
    /// from now, unless sending it armed or disarmed the timer.
    fn repeat_due(&mut self) {
        let generation = self.repeat_generation;
        self.fire_key_repeat();
        if self.repeat_generation != generation {
            return;
        }
        if let Some(repeat) = self.repeat.as_mut() {
            repeat.deadline = Instant::now() + repeat.period;
        }
    }

    fn send_key(&mut self, event: &KeyEvent, pressed: bool) {
        self.protocol.key(event, pressed, self.modifiers);
    }

    /// The [`KeyEvent`] a `Repeated` key event stands for: a version 10
    /// compositor reports the repeat with no UTF-8, so the pressed key's text
    /// is substituted when the raw codes match.
    fn repeated(&self, event: KeyEvent) -> KeyEvent {
        if event.utf8.is_some() {
            return event;
        }
        let Some(pressed) = self.pressed_key.as_ref() else {
            return event;
        };
        if pressed.raw_code != event.raw_code {
            return event;
        }
        KeyEvent {
            utf8: pressed.utf8.clone(),
            ..event
        }
    }

    fn fire_key_repeat(&mut self) {
        let Some(event) = self.repeat.as_ref().map(|repeat| repeat.key.clone()) else {
            return;
        };
        self.send_key(&event, true);
    }
}

impl ProvidesRegistryState for State {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![SeatState, OutputState];
}

impl SeatHandler for State {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if seat != self.seat {
            return;
        }
        match capability {
            Capability::Pointer if self.pointer.is_none() => {
                let cursor_surface = self.compositor.create_surface(qh);
                self.pointer = self
                    .seats
                    .get_pointer_with_theme::<_, ()>(
                        qh,
                        &seat,
                        self.shm.wl_shm(),
                        cursor_surface,
                        ThemeSpec::default(),
                    )
                    .inspect_err(|e| tracing::error!(target: "Main", "input: themed pointer: {e}"))
                    .ok();
            }
            Capability::Keyboard if self.keyboard.is_none() => {
                self.keyboard = self.seats.get_keyboard(qh, &seat, None).ok();
            }
            Capability::Touch if self.touch.is_none() => {
                self.touch = self
                    .seats
                    .get_touch(qh, &seat)
                    .inspect_err(|e| tracing::error!(target: "Main", "input: touch: {e}"))
                    .ok();
            }
            _ => {}
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if seat != self.seat {
            return;
        }
        match capability {
            Capability::Pointer => {
                self.protocol.cancel_pointer();
                if let Some(themed) = self.pointer.take()
                    && themed.pointer().version() >= 3
                {
                    themed.pointer().release();
                }
                self.pointer_serial = 0;
            }
            Capability::Keyboard => {
                self.protocol.cancel_keyboard(self.modifiers);
                self.reconcile_keyboard_focus();
                self.disarm_repeat();
                if let Some(keyboard) = self.keyboard.take()
                    && keyboard.version() >= 3
                {
                    keyboard.release();
                }
            }
            Capability::Touch => {
                self.protocol.cancel_touch(self.modifiers);
                if let Some(touch) = self.touch.take()
                    && touch.version() >= 3
                {
                    touch.release();
                }
            }
            _ => {}
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if seat == self.seat {
            self.disarm_repeat();
            self.protocol.cancel_pointer();
            self.protocol.cancel_keyboard(self.modifiers);
            self.protocol.cancel_touch(self.modifiers);
            self.reconcile_keyboard_focus();
        }
    }
}

impl OutputHandler for State {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ShmHandler for State {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl CompositorHandler for State {
    fn scale_factor_changed(
        &mut self,
        conn: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
        self.apply_cursor(conn);
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl PointerHandler for State {
    fn pointer_frame(
        &mut self,
        conn: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        let mut axis_at: Option<SurfacePoint> = None;
        for event in events {
            // Axis groups belong to the focus under which they arrived.
            match event.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Leave { .. } => {
                    self.flush_scroll(axis_at.take());
                    self.scroll_dx = 0.0;
                    self.scroll_dy = 0.0;
                }
                PointerEventKind::Axis { .. } => {
                    axis_at = Some(SurfacePoint::from_event(&event.surface, event.position));
                }
                _ => {}
            }
            self.pointer_event(conn, event);
            self.drain_popup_commands();
        }
        self.flush_scroll(axis_at);
    }
}

impl State {
    fn pointer_event(&mut self, conn: &Connection, event: &PointerEvent) {
        let modifiers = self.modifiers;
        let at = SurfacePoint::from_event(&event.surface, event.position);
        match event.kind {
            PointerEventKind::Enter { serial } => {
                self.pointer_serial = serial;
                self.protocol.motion(&at, modifiers);
                self.apply_cursor(conn);
            }
            PointerEventKind::Leave { .. } => {
                self.protocol.leave(&at, modifiers);
            }
            PointerEventKind::Motion { .. } => {
                self.protocol.motion(&at, modifiers);
            }
            PointerEventKind::Press { button, serial, .. }
            | PointerEventKind::Release { button, serial, .. } => {
                let pressed = matches!(event.kind, PointerEventKind::Press { .. });
                if pressed {
                    self.rt
                        .seat()
                        .last_button_serial
                        .store(serial, Ordering::Release);
                    self.rt
                        .seat()
                        .last_input_serial
                        .store(serial, Ordering::Release);
                }
                let dismiss = if pressed {
                    self.protocol.outside_press(&event.surface)
                } else {
                    Vec::new()
                };
                let consumed = !dismiss.is_empty();
                for generation in dismiss {
                    self.dismiss_popup(generation);
                }
                self.protocol
                    .button(&at, button, pressed, consumed, self.modifiers);
            }
            PointerEventKind::Axis {
                horizontal,
                vertical,
                ..
            } => {
                if vertical.stop {
                    self.scroll_dy = 0.0;
                } else {
                    self.scroll_dy += vertical.absolute;
                }
                if horizontal.stop {
                    self.scroll_dx = 0.0;
                } else {
                    self.scroll_dx += horizontal.absolute;
                }
                if vertical.value120 != 0 || horizontal.value120 != 0 {
                    self.scroll_have_v120 = true;
                    self.scroll_v120_y += vertical.value120;
                    self.scroll_v120_x += horizontal.value120;
                }
            }
        }
    }

    fn flush_scroll(&mut self, at: Option<SurfacePoint>) {
        let (mut dx, mut dy) = (0i32, 0i32);
        if self.scroll_have_v120 {
            dx = -self.scroll_v120_x;
            dy = -self.scroll_v120_y;
            self.scroll_dx = 0.0;
            self.scroll_dy = 0.0;
        } else if self.scroll_dx != 0.0 || self.scroll_dy != 0.0 {
            let scaled_x = -self.scroll_dx * 12.0;
            let scaled_y = -self.scroll_dy * 12.0;
            dx = scaled_x as i32;
            dy = scaled_y as i32;
            // Carry the sub-step remainder into the next frame; zeroing it
            // rounds slow continuous scrolling away to nothing.
            self.scroll_dx = -(scaled_x - f64::from(dx)) / 12.0;
            self.scroll_dy = -(scaled_y - f64::from(dy)) / 12.0;
        } else {
            self.scroll_dx = 0.0;
            self.scroll_dy = 0.0;
        }
        self.scroll_v120_x = 0;
        self.scroll_v120_y = 0;
        self.scroll_have_v120 = false;
        if dx == 0 && dy == 0 {
            return;
        }
        if let Some(at) = at {
            self.protocol.scroll(&at, dx, dy, self.modifiers);
        }
    }
}

impl TouchHandler for State {
    fn down(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        serial: u32,
        _: u32,
        surface: wl_surface::WlSurface,
        id: i32,
        position: (f64, f64),
    ) {
        self.rt
            .seat()
            .last_button_serial
            .store(serial, Ordering::Release);
        self.rt
            .seat()
            .last_input_serial
            .store(serial, Ordering::Release);
        let dismiss = self.protocol.outside_press(&surface);
        let consumed = !dismiss.is_empty();
        for generation in dismiss {
            self.dismiss_popup(generation);
        }
        self.protocol.touch_down(
            SurfacePoint::from_event(&surface, position),
            id,
            consumed,
            self.modifiers,
        );
        self.drain_popup_commands();
    }

    fn up(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: u32,
        _: u32,
        id: i32,
    ) {
        self.protocol.touch_up(id, self.modifiers);
        self.drain_popup_commands();
    }

    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: u32,
        id: i32,
        position: (f64, f64),
    ) {
        self.protocol.touch_motion(id, position, self.modifiers);
    }

    fn shape(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: i32,
        _: f64,
        _: f64,
    ) {
    }

    fn orientation(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: i32,
        _: f64,
    ) {
    }

    fn cancel(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch) {
        self.protocol.cancel_touch(self.modifiers);
    }
}

impl KeyboardHandler for State {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        surface: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        self.protocol.keyboard_enter(surface);
        self.reconcile_keyboard_focus();
    }

    fn leave(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        surface: &wl_surface::WlSurface,
        _: u32,
    ) {
        self.disarm_repeat();
        self.protocol.keyboard_leave(surface, self.modifiers);
        // Enter may be in a later event group. A sync on this queue observes
        // the focus transition without inferring focus from popup close reasons.
        conn.display()
            .sync(qh, FocusBarrier(self.protocol.focus_epoch));
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        self.rt
            .seat()
            .last_input_serial
            .store(serial, Ordering::Release);
        self.pressed_key = Some(event.clone());
        self.send_key(&event, true);
        // A version-10 compositor repeats keys itself and delivers them through
        // `repeat_key`; arming the timer as well would double every repeat.
        if keyboard.version() < 10 && self.key_repeats(event.raw_code) {
            self.arm_repeat(event);
        }
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        let armed = self.repeat.as_ref().map(|repeat| repeat.key.raw_code);
        self.send_key(&event, false);
        if armed == Some(event.raw_code) {
            self.disarm_repeat();
        }
    }

    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        let event = self.repeated(event);
        self.send_key(&event, true);
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: RawModifiers,
        _: u32,
    ) {
        let mut m = 0u32;
        if modifiers.shift {
            m |= EVENTFLAG_SHIFT_DOWN;
        }
        if modifiers.ctrl {
            m |= EVENTFLAG_CONTROL_DOWN;
        }
        if modifiers.alt {
            m |= EVENTFLAG_ALT_DOWN;
        }
        self.modifiers = m;
    }

    fn update_repeat_info(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        info: RepeatInfo,
    ) {
        match info {
            RepeatInfo::Repeat { rate, delay } => {
                self.repeat_rate = rate.get().cast_signed();
                self.repeat_delay = delay.cast_signed();
            }
            RepeatInfo::Disable => {
                self.repeat_rate = 0;
                self.disarm_repeat();
            }
        }
    }

    fn update_keymap(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        keymap: Keymap<'_>,
    ) {
        self.xkb_kmap = xkb::Keymap::new_from_string(
            &self.xkb_ctx,
            keymap.as_string(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        );
    }
}

delegate_dispatch2!(State);
delegate_registry!(State);

impl Dispatch<wl_surface::WlSurface, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

pub struct InputThread {
    cursor_type: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    wake: Arc<Notify>,
    worker: Mutex<Option<JoinHandle<()>>>,
    popup_commands: UnboundedSender<PopupCommand>,
}

/// Dispatches what the queue holds, serving the popup commands each batch
/// produced, until a pass finds the queue empty.
fn dispatch_queued(queue: &mut EventQueue<State>, state: &mut State) -> Result<(), DispatchError> {
    loop {
        let dispatched = queue.dispatch_pending(state);
        state.drain_popup_commands();
        if dispatched? == 0 {
            return Ok(());
        }
    }
}

/// Resolves when the armed key-repeat timer is due; never while it is disarmed.
async fn repeat_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Peeks one byte of the display socket without blocking.
pub(crate) fn socket_pending(fd: &OwnedFd) -> std::io::Result<usize> {
    let mut probe = [0u8; 1];
    recv(
        fd.as_raw_fd(),
        &mut probe,
        MsgFlags::MSG_PEEK | MsgFlags::MSG_DONTWAIT,
    )
    .map_err(std::io::Error::from)
}

// The display fd is shared with other readers; a blocking dispatch here would
// deadlock them, so the loop holds a read guard only while it waits and reads
// only once the socket is readable. The guard is dropped before any other
// wake is handled.
async fn input_loop(
    conn: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
    socket: &AsyncFd<OwnedFd>,
    wake: &Notify,
) {
    let rt = state.rt;
    let selections = rt.selections();
    let qh = queue.handle();
    loop {
        // WouldBlock means the compositor is behind on our requests; the next
        // turn flushes again.
        if let Err(WaylandError::Io(e)) = queue.flush()
            && e.kind() != ErrorKind::WouldBlock
        {
            tracing::error!(target: "Main", "input: event loop: {e}");
            return;
        }
        // No guard means events are already queued: dispatch before waiting.
        let Some(guard) = queue.prepare_read() else {
            if let Err(e) = dispatch_queued(queue, state) {
                tracing::error!(target: "Main", "input: event loop: {e}");
                return;
            }
            continue;
        };
        let repeat_at = state.repeat.as_ref().map(|repeat| repeat.deadline);
        tokio::select! {
            ready = socket.readable() => {
                let mut ready = match ready {
                    Ok(ready) => ready,
                    Err(e) => {
                        tracing::error!(target: "Main", "input: event loop: {e}");
                        return;
                    }
                };
                match guard.read() {
                    Ok(_) => {}
                    // Another reader of the shared display got there first.
                    Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(e) => {
                        tracing::error!(target: "Main", "input: event loop: {e}");
                        return;
                    }
                }
                // tokio reports readiness once per arrival, and the read above
                // may leave bytes behind or find them taken by another reader.
                // Readiness is cleared only once the socket is seen empty.
                let _ = ready.try_io(|socket| socket_pending(socket.get_ref()));
                if let Err(e) = dispatch_queued(queue, state) {
                    tracing::error!(target: "Main", "input: event loop: {e}");
                    return;
                }
            }
            () = wake.notified() => {
                drop(guard);
                state.drain_popup_commands();
                state.apply_cursor(conn);
                let _ = conn.flush();
                if state.stop.load(Ordering::Relaxed) {
                    return;
                }
            }
            () = selections.woken() => {
                drop(guard);
                state.serve_selections(&qh);
            }
            ready = state.selection.pipe_ready() => {
                drop(guard);
                state.serve_pipe(ready);
            }
            () = repeat_deadline(repeat_at) => {
                drop(guard);
                state.repeat_due();
            }
        }
    }
}

fn run_input_loop(
    conn: &Connection,
    mut queue: EventQueue<State>,
    mut state: State,
    wake: &Arc<Notify>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            tracing::error!(target: "Main", "input: event loop: {e}");
            return;
        }
    };
    let registered = {
        let _context = runtime.enter();
        conn.as_fd().try_clone_to_owned().and_then(|fd| {
            // SAFETY: the registration owns the dup, so the fd stays open,
            // and the same one, until the registration drops.
            unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }
                .map_err(std::io::Error::from)
        })
    };
    let socket = match registered {
        Ok(socket) => socket,
        Err(e) => {
            tracing::error!(target: "Main", "input: wayland source: {e}");
            return;
        }
    };
    runtime.block_on(input_loop(conn, &mut queue, &mut state, &socket, wake));
    state.protocol.cancel_pointer();
    state.protocol.cancel_keyboard(state.modifiers);
    state.protocol.cancel_touch(state.modifiers);
    state.drain_selection_reads();
    // The pipes `state` still holds are registered with `runtime`, so they go
    // first.
    drop(state);
    drop(socket);
}

fn init_impl(rt: &'static WlRuntime, display: *mut c_void, cb: Callbacks) -> Option<InputThread> {
    if display.is_null() {
        return None;
    }
    let wake = Arc::new(Notify::new());
    let backend = unsafe { Backend::from_foreign_display(display.cast()) };
    let conn = Connection::from_backend(backend);
    let (globals, queue) = registry_queue_init::<State>(&conn)
        .inspect_err(|e| tracing::error!(target: "Main", "input: registry: {e}"))
        .ok()?;
    let qh = queue.handle();

    let seat_state = SeatState::new(&globals, &qh);
    let seat = seat_state.seats().next()?;
    let output_state = OutputState::new(&globals, &qh);
    let compositor = CompositorState::bind(&globals, &qh)
        .inspect_err(|e| tracing::error!(target: "Main", "input: wl_compositor: {e}"))
        .ok()?;
    let shm = Shm::bind(&globals, &qh)
        .inspect_err(|e| tracing::error!(target: "Main", "input: wl_shm: {e}"))
        .ok()?;

    let cursor_type = Arc::new(AtomicU32::new(
        CursorShape::Pointer.as_raw().cast_unsigned(),
    ));
    let stop = Arc::new(AtomicBool::new(false));
    let (popup_tx, popup_commands) = unbounded_channel();
    let xdg_shell = XdgShell::bind(&globals, &qh)
        .inspect_err(|e| tracing::error!(target: "Main", "input: xdg_wm_base: {e}"))
        .ok()?;
    let viewporter: WpViewporter = globals
        .bind(&qh, 1..=1, ())
        .inspect_err(|e| tracing::error!(target: "Main", "input: wp_viewporter: {e}"))
        .ok()?;
    let pool = smithay_client_toolkit::shm::slot::SlotPool::new(4 * 1024 * 1024, &shm)
        .inspect_err(|e| tracing::error!(target: "Main", "input: popup shm pool: {e}"))
        .ok();
    let mut protocol = SeatInput::default();
    let window = rt.root().window()?;
    protocol.register(
        window.wl_surface().clone(),
        Arc::new(ContentInput {
            cb,
            root: std::sync::OnceLock::new(),
            focus: Mutex::new(PointerFocus::new()),
        }),
    );

    let state = State {
        rt,
        cb,
        registry: RegistryState::new(&globals),
        seats: seat_state,
        outputs: output_state,
        compositor,
        shm,
        pointer: None,
        keyboard: None,
        touch: None,
        qh: qh.clone(),
        seat: seat.clone(),
        popups: Popups::new(xdg_shell, viewporter, pool),
        protocol,
        popup_commands,
        pointer_serial: 0,
        scroll_dx: 0.0,
        scroll_dy: 0.0,
        scroll_v120_x: 0,
        scroll_v120_y: 0,
        scroll_have_v120: false,
        xkb_ctx: xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
        xkb_kmap: None,
        modifiers: 0,
        cursor_type: cursor_type.clone(),
        stop: stop.clone(),
        repeat_generation: 0,
        repeat_rate: 0,
        repeat_delay: 0,
        repeat: None,
        pressed_key: None,
        selection: crate::selection::SelectionState::bind(rt.selections(), &globals, &qh, &seat),
    };

    let loop_wake = wake.clone();
    let worker = thread::spawn(move || run_input_loop(&conn, queue, state, &loop_wake));
    Some(InputThread {
        cursor_type,
        stop,
        wake,
        worker: Mutex::new(Some(worker)),
        popup_commands: popup_tx,
    })
}

pub fn init(
    rt: &'static WlRuntime,
    display: *mut c_void,
    callbacks: &Callbacks,
) -> Option<InputThread> {
    init_impl(rt, display, *callbacks)
}

impl InputThread {
    pub(crate) fn popup(&self, command: PopupCommand) {
        if self.popup_commands.send(command).is_ok() {
            self.wake.notify_one();
        }
    }

    pub(crate) fn set_cursor(&self, cef_cursor_type: u32) {
        self.cursor_type.store(cef_cursor_type, Ordering::Release);
        self.wake.notify_one();
    }

    /// Stop the worker and join it. Idempotent: a second call finds the join
    /// handle already taken. An error is the worker's panic.
    pub(crate) fn shutdown(&self, _rt: &'static WlRuntime) -> thread::Result<()> {
        self.stop.store(true, Ordering::Relaxed);
        self.wake.notify_one();
        let worker = self.worker.lock().take();
        worker.map_or(Ok(()), JoinHandle::join)
    }
}

/// Application encoding lives at the registered content endpoint.
struct ContentInput {
    cb: Callbacks,
    root: std::sync::OnceLock<wl_surface::WlSurface>,
    focus: Mutex<PointerFocus>,
}
impl ContentInput {
    fn window_point(&self, at: &SurfacePoint) -> Option<WindowPoint> {
        at.window_point(self.root.get()?)
    }
}
impl InputTarget for ContentInput {
    fn registered(&self, surface: &wl_surface::WlSurface) {
        let _ = self.root.set(surface.clone());
    }
    fn motion(&self, at: &SurfacePoint, modifiers: u32) {
        if let (Some(f), Some(p)) = (self.cb.mouse_move, self.window_point(at)) {
            f(&mut self.focus.lock(), p, modifiers);
        }
    }
    fn leave(&self, at: &SurfacePoint, modifiers: u32) {
        if let (Some(f), Some(p)) = (self.cb.mouse_leave, self.window_point(at)) {
            f(&mut self.focus.lock(), p, modifiers);
        }
    }
    fn button(&self, button: u32, pressed: bool, at: &SurfacePoint, modifiers: u32) {
        let direction = match button {
            BTN_SIDE | BTN_BACK => Some(HistoryDirection::Back),
            BTN_EXTRA | BTN_FORWARD => Some(HistoryDirection::Forward),
            _ => None,
        };
        if let Some(direction) = direction {
            if pressed && let Some(f) = self.cb.history_nav {
                f(direction);
            }
            return;
        }
        if let (Some(f), Some(p)) = (self.cb.mouse_button, self.window_point(at)) {
            f(button, i32::from(pressed), p, modifiers);
        }
    }
    fn pointer_cancel(&self) {
        if let Some(f) = self.cb.pointer_cancel {
            f();
        }
    }
    fn scroll(&self, at: &SurfacePoint, dx: i32, dy: i32, modifiers: u32) {
        if let (Some(f), Some(p)) = (self.cb.scroll, self.window_point(at)) {
            f(p, dx, dy, modifiers);
        }
    }
    fn touch(&self, id: i32, phase: TouchPhase, at: &SurfacePoint, modifiers: u32) {
        if let (Some(f), Some(p)) = (self.cb.touch, self.window_point(at)) {
            f(id, phase, p, modifiers);
        }
    }
    fn key(&self, event: &KeyEvent, pressed: bool, modifiers: u32) {
        if let Some(f) = self.cb.key {
            f(
                event.keysym.raw(),
                event.raw_code,
                modifiers,
                i32::from(pressed),
            );
        }
        if !pressed {
            return;
        }
        if let Some(composed) = jfn_linux_util::input::compose_feed(event.keysym.raw()) {
            jfn_input::jfn_input_dispatch_text(&composed, modifiers);
            return;
        }
        if jfn_linux_util::input::compose_pending() {
            return;
        }
        if let Some(f) = self.cb.char_
            && let Some(text) = &event.utf8
        {
            for ch in text.chars() {
                f(ch as u32, modifiers, event.raw_code);
            }
        }
    }
}

pub(crate) struct FocusBarrier(u64);
impl Dispatch<wayland_client::protocol::wl_callback::WlCallback, FocusBarrier> for State {
    fn event(
        state: &mut Self,
        _: &wayland_client::protocol::wl_callback::WlCallback,
        _: wayland_client::protocol::wl_callback::Event,
        barrier: &FocusBarrier,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if barrier.0 == state.protocol.focus_epoch {
            state.reconcile_keyboard_focus();
        }
    }
}

impl State {
    fn reconcile_keyboard_focus(&mut self) {
        let focused = self.protocol.has_keyboard_focus();
        if self.protocol.focused != focused {
            self.protocol.focused = focused;
            if let Some(f) = self.cb.kb_focus {
                f(i32::from(focused));
            }
        }
    }

    fn drain_popup_commands(&mut self) {
        while let Ok(command) = self.popup_commands.try_recv() {
            match command {
                PopupCommand::Create {
                    generation,
                    place,
                    input,
                    parent,
                } => self.create_popup(generation, place, &input, &parent),
                PopupCommand::Paint(paint) => self.paint_popup(&paint),
                PopupCommand::Destroy { generation } => self.destroy_popup(generation),
            }
        }
    }
}
