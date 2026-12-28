//! Seat input (pointer, touch, keyboard, key repeat, cursor) attached to the
//! unified Wayland [`ClientState`].

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use smithay_client_toolkit::seat::Capability;
use smithay_client_toolkit::seat::SeatHandler;
use smithay_client_toolkit::seat::SeatState;
use smithay_client_toolkit::seat::keyboard::{
    KeyEvent, KeyboardHandler, Keymap, Keysym, Modifiers, RawModifiers, RepeatInfo,
};
use smithay_client_toolkit::seat::pointer::{
    PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer,
};
use smithay_client_toolkit::seat::touch::TouchHandler;
use tokio::sync::watch;
use tokio::time::Instant;
use wayland_client::protocol::{
    wl_callback, wl_keyboard, wl_pointer, wl_seat, wl_surface, wl_touch,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use xkbcommon::xkb;

use jfn_input::buttons::{BTN_BACK, BTN_EXTRA, BTN_FORWARD, BTN_SIDE};
use jfn_input::{HistoryDirection, PointerFocus, Router, TouchPhase};
use jfn_linux_util::input::{Compose, ComposeError};
use jfn_platform_abi::WindowPoint;
use jfn_platform_abi::cursor::CursorShape;
use jfn_platform_abi::event_flags::{
    EVENTFLAG_ALT_DOWN, EVENTFLAG_CONTROL_DOWN, EVENTFLAG_SHIFT_DOWN,
};

use crate::client::{ClientError, ClientState};
use crate::protocol::{InputTarget, SeatInput, SurfacePoint};
use crate::runtime::WlRuntime;

struct KeyRepeat {
    key: KeyEvent,
    deadline: Instant,
    period: Duration,
}

pub struct InputState {
    router: Arc<Router>,
    pub(crate) seat: Option<wl_seat::WlSeat>,
    pointer: Option<ThemedPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    touch: Option<wl_touch::WlTouch>,
    pub(crate) protocol: SeatInput,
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
    pub(crate) cursor: watch::Receiver<CursorShape>,

    repeat_generation: u64,
    repeat_rate: i32,
    repeat_delay: i32,
    repeat: Option<KeyRepeat>,
    pressed_key: Option<KeyEvent>,
}

impl InputState {
    pub(crate) fn new(
        rt: &'static WlRuntime,
        root_surface: wl_surface::WlSurface,
        seat: Option<wl_seat::WlSeat>,
        cursor: watch::Receiver<CursorShape>,
    ) -> Result<Self, ComposeError> {
        let mut protocol = SeatInput::default();
        protocol.register(
            root_surface,
            Arc::new(ContentInput {
                router: Arc::clone(rt.router()),
                root: std::sync::OnceLock::new(),
                focus: Mutex::new(PointerFocus::new()),
                compose: Mutex::new(Compose::for_locale()?),
            }),
        );
        Ok(Self {
            router: Arc::clone(rt.router()),
            seat,
            pointer: None,
            keyboard: None,
            touch: None,
            protocol,
            pointer_serial: 0,
            scroll_dx: 0.0,
            scroll_dy: 0.0,
            scroll_v120_x: 0,
            scroll_v120_y: 0,
            scroll_have_v120: false,
            xkb_ctx: xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
            xkb_kmap: None,
            modifiers: 0,
            cursor,
            repeat_generation: 0,
            repeat_rate: 0,
            repeat_delay: 0,
            repeat: None,
            pressed_key: None,
        })
    }

    pub(crate) fn repeat_deadline(&self) -> Option<Instant> {
        self.repeat.as_ref().map(|r| r.deadline)
    }

    pub(crate) fn cancel_all(&mut self) {
        self.protocol.cancel_pointer();
        self.protocol.cancel_keyboard(self.modifiers);
        self.protocol.cancel_touch(self.modifiers);
    }

    fn key_repeats(&self, raw_code: u32) -> bool {
        self.xkb_kmap
            .as_ref()
            .is_some_and(|km| km.key_repeats((raw_code + 8).into()))
    }

    fn arm_repeat(&mut self, key: KeyEvent) {
        if self.repeat_rate <= 0 {
            self.disarm_repeat();
            return;
        }
        self.disarm_repeat();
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

impl ClientState {
    pub(crate) fn apply_cursor(&self, conn: &Connection) {
        let shape = *self.input.cursor.borrow();
        let Some(pointer) = &self.input.pointer else {
            return;
        };
        // set_cursor/hide_cursor reuse the pointer's last enter serial, so they
        // are a protocol error until the pointer has entered one of our surfaces.
        if self.input.pointer_serial == 0 {
            return;
        }
        let applied = if shape == CursorShape::None {
            pointer.hide_cursor()
        } else {
            pointer.set_cursor(conn, jfn_linux_util::cursor::icon_for(shape))
        };
        if let Err(e) = applied {
            tracing::error!("cursor: {e}");
        }
    }

    pub(crate) fn repeat_due(&mut self) {
        let generation = self.input.repeat_generation;
        if let Some(event) = self.input.repeat.as_ref().map(|repeat| repeat.key.clone()) {
            self.input.protocol.key(&event, true, self.input.modifiers);
        }
        if self.input.repeat_generation != generation {
            return;
        }
        if let Some(repeat) = self.input.repeat.as_mut() {
            repeat.deadline = Instant::now() + repeat.period;
        }
    }

    fn drain_input_commands(&mut self) {
        if let Err(e) = self.drain_commands() {
            self.failed(e);
        }
    }

    fn reconcile_keyboard_focus(&mut self) {
        let focused = self.input.protocol.has_keyboard_focus();
        if self.input.protocol.focused != focused {
            self.input.protocol.focused = focused;
            self.input.router.keyboard_focus(i32::from(focused));
        }
    }

    fn pointer_event(&mut self, conn: &Connection, event: &PointerEvent) {
        let modifiers = self.input.modifiers;
        let at = SurfacePoint::from_event(&event.surface, event.position);
        match event.kind {
            PointerEventKind::Enter { serial } => {
                self.input.pointer_serial = serial;
                self.input.protocol.motion(&at, modifiers);
                self.apply_cursor(conn);
            }
            PointerEventKind::Leave { .. } => {
                self.input.protocol.leave(&at, modifiers);
            }
            PointerEventKind::Motion { .. } => {
                self.input.protocol.motion(&at, modifiers);
            }
            PointerEventKind::Press { button, serial, .. }
            | PointerEventKind::Release { button, serial, .. } => {
                let pressed = matches!(event.kind, PointerEventKind::Press { .. });
                if pressed {
                    self.rt.client().record_button_serial(serial);
                }
                let dismiss = if pressed {
                    self.input.protocol.outside_press(&event.surface)
                } else {
                    Vec::new()
                };
                let consumed = !dismiss.is_empty();
                for generation in dismiss {
                    self.dismiss_popup(generation);
                }
                self.input
                    .protocol
                    .button(&at, button, pressed, consumed, self.input.modifiers);
            }
            PointerEventKind::Axis {
                horizontal,
                vertical,
                ..
            } => {
                if vertical.stop {
                    self.input.scroll_dy = 0.0;
                } else {
                    self.input.scroll_dy += vertical.absolute;
                }
                if horizontal.stop {
                    self.input.scroll_dx = 0.0;
                } else {
                    self.input.scroll_dx += horizontal.absolute;
                }
                if vertical.value120 != 0 || horizontal.value120 != 0 {
                    self.input.scroll_have_v120 = true;
                    self.input.scroll_v120_y += vertical.value120;
                    self.input.scroll_v120_x += horizontal.value120;
                }
            }
        }
    }
}

impl SeatHandler for ClientState {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }

    fn new_seat(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if self.input.seat.is_none() {
            self.selection.attach_seat(qh, &seat);
            self.input.seat = Some(seat);
        }
    }

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if self.input.seat.is_none() {
            self.selection.attach_seat(qh, &seat);
            self.input.seat = Some(seat.clone());
        }
        if self.input.seat.as_ref() != Some(&seat) {
            return;
        }
        match capability {
            Capability::Pointer if self.input.pointer.is_none() => {
                let cursor_surface = self.compositor.create_surface(qh);
                match self.seats.get_pointer_with_theme::<_, ()>(
                    qh,
                    &seat,
                    self.shm.wl_shm(),
                    cursor_surface,
                    ThemeSpec::default(),
                ) {
                    Ok(pointer) => self.input.pointer = Some(pointer),
                    Err(e) => self.failed(e),
                }
            }
            Capability::Keyboard if self.input.keyboard.is_none() => {
                match self.seats.get_keyboard(qh, &seat, None) {
                    Ok(keyboard) => self.input.keyboard = Some(keyboard),
                    Err(e) => self.failed(e),
                }
            }
            Capability::Touch if self.input.touch.is_none() => {
                match self.seats.get_touch(qh, &seat) {
                    Ok(touch) => self.input.touch = Some(touch),
                    Err(e) => self.failed(e),
                }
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
        if self.input.seat.as_ref() != Some(&seat) {
            return;
        }
        match capability {
            Capability::Pointer => {
                self.input.protocol.cancel_pointer();
                if let Some(themed) = self.input.pointer.take()
                    && themed.pointer().version() >= 3
                {
                    themed.pointer().release();
                }
                self.input.pointer_serial = 0;
            }
            Capability::Keyboard => {
                self.input.protocol.cancel_keyboard(self.input.modifiers);
                self.reconcile_keyboard_focus();
                self.input.disarm_repeat();
                if let Some(keyboard) = self.input.keyboard.take()
                    && keyboard.version() >= 3
                {
                    keyboard.release();
                }
            }
            Capability::Touch => {
                self.input.protocol.cancel_touch(self.input.modifiers);
                if let Some(touch) = self.input.touch.take()
                    && touch.version() >= 3
                {
                    touch.release();
                }
            }
            _ => {}
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if self.input.seat.as_ref() == Some(&seat) {
            self.input.disarm_repeat();
            self.input.cancel_all();
            self.reconcile_keyboard_focus();
            self.input.seat = None;
        }
    }
}

impl PointerHandler for ClientState {
    fn pointer_frame(
        &mut self,
        conn: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        let mut axis_at: Option<SurfacePoint> = None;
        for event in events {
            match event.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Leave { .. } => {
                    self.input.flush_scroll(axis_at.take());
                    self.input.scroll_dx = 0.0;
                    self.input.scroll_dy = 0.0;
                }
                PointerEventKind::Axis { .. } => {
                    axis_at = Some(SurfacePoint::from_event(&event.surface, event.position));
                }
                _ => {}
            }
            self.pointer_event(conn, event);
            self.drain_input_commands();
        }
        self.input.flush_scroll(axis_at);
    }
}

impl TouchHandler for ClientState {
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
        self.rt.client().record_button_serial(serial);
        let dismiss = self.input.protocol.outside_press(&surface);
        let consumed = !dismiss.is_empty();
        for generation in dismiss {
            self.dismiss_popup(generation);
        }
        self.input.protocol.touch_down(
            SurfacePoint::from_event(&surface, position),
            id,
            consumed,
            self.input.modifiers,
        );
        self.drain_input_commands();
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
        self.input.protocol.touch_up(id, self.input.modifiers);
        self.drain_input_commands();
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
        self.input
            .protocol
            .touch_motion(id, position, self.input.modifiers);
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
        self.input.protocol.cancel_touch(self.input.modifiers);
    }
}

impl KeyboardHandler for ClientState {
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
        self.input.protocol.keyboard_enter(surface);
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
        self.input.disarm_repeat();
        self.input
            .protocol
            .keyboard_leave(surface, self.input.modifiers);
        // Enter may be in a later event group. A sync on this queue observes
        // the focus transition without inferring focus from popup close reasons.
        conn.display()
            .sync(qh, FocusBarrier(self.input.protocol.focus_epoch));
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &wl_keyboard::WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        self.rt.client().record_input_serial(serial);
        self.input.pressed_key = Some(event.clone());
        self.input.protocol.key(&event, true, self.input.modifiers);
        // A version-10 compositor repeats keys itself via `repeat_key`.
        if keyboard.version() < 10 && self.input.key_repeats(event.raw_code) {
            self.input.arm_repeat(event);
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
        let armed = self.input.repeat.as_ref().map(|repeat| repeat.key.raw_code);
        self.input.protocol.key(&event, false, self.input.modifiers);
        if armed == Some(event.raw_code) {
            self.input.disarm_repeat();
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
        let event = self.input.repeated(event);
        self.input.protocol.key(&event, true, self.input.modifiers);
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
        self.input.modifiers = m;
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
                self.input.repeat_rate = rate.get().cast_signed();
                self.input.repeat_delay = delay.cast_signed();
            }
            RepeatInfo::Disable => {
                self.input.repeat_rate = 0;
                self.input.disarm_repeat();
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
        self.input.xkb_kmap = xkb::Keymap::new_from_string(
            &self.input.xkb_ctx,
            keymap.as_string(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        );
        if self.input.xkb_kmap.is_none() {
            self.failed(ClientError::Keymap);
        }
    }
}

pub struct FocusBarrier(u64);

impl Dispatch<wl_callback::WlCallback, FocusBarrier> for ClientState {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        barrier: &FocusBarrier,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if barrier.0 == state.input.protocol.focus_epoch {
            state.reconcile_keyboard_focus();
        }
    }
}

struct ContentInput {
    router: Arc<Router>,
    root: std::sync::OnceLock<wl_surface::WlSurface>,
    focus: Mutex<PointerFocus>,
    compose: Mutex<Compose>,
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
        if let Some(p) = self.window_point(at) {
            self.router.mouse_move(&mut self.focus.lock(), p, modifiers);
        }
    }
    fn leave(&self, at: &SurfacePoint, modifiers: u32) {
        if let Some(p) = self.window_point(at) {
            self.router
                .mouse_leave(&mut self.focus.lock(), p, modifiers);
        }
    }
    fn button(&self, button: u32, pressed: bool, at: &SurfacePoint, modifiers: u32) {
        let direction = match button {
            BTN_SIDE | BTN_BACK => Some(HistoryDirection::Back),
            BTN_EXTRA | BTN_FORWARD => Some(HistoryDirection::Forward),
            _ => None,
        };
        if let Some(direction) = direction {
            if pressed {
                self.router.history_nav(direction);
            }
            return;
        }
        if let Some(p) = self.window_point(at) {
            self.router
                .mouse_button(button, i32::from(pressed), p, modifiers);
        }
    }
    fn pointer_cancel(&self) {
        self.router.pointer_cancel();
    }
    fn scroll(&self, at: &SurfacePoint, dx: i32, dy: i32, modifiers: u32) {
        if let Some(p) = self.window_point(at) {
            self.router.scroll(p, dx, dy, modifiers);
        }
    }
    fn touch(&self, id: i32, phase: TouchPhase, at: &SurfacePoint, modifiers: u32) {
        if let Some(p) = self.window_point(at) {
            self.router.touch(id, phase, p, modifiers);
        }
    }
    fn key(&self, event: &KeyEvent, pressed: bool, modifiers: u32) {
        jfn_linux_util::input::jfn_input_dispatch_key_raw(
            &self.router,
            event.keysym.raw(),
            event.raw_code,
            modifiers,
            i32::from(pressed),
        );
        if !pressed {
            return;
        }
        let (composed, pending) = {
            let mut compose = self.compose.lock();
            (compose.feed(event.keysym.raw()), compose.pending())
        };
        if let Some(composed) = composed {
            self.router.composed(&composed, modifiers);
            return;
        }
        if pending {
            return;
        }
        if let Some(text) = &event.utf8 {
            for ch in text.chars() {
                self.router.typed(ch as u32, modifiers, event.raw_code);
            }
        }
    }
}
