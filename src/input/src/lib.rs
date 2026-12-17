//! Input dispatch. Translates platform key/pointer events into events for
//! whichever consumer [`route`] names — jellyfin-web's CEF layer or the shell
//! overlay.

use jfn_platform_abi::event_flags::EVENTFLAG_PRECISION_SCROLLING_DELTA;
use jfn_platform_abi::{
    LivePlatform, Platform, PlatformError, WebPoint, WindowBasis, WindowPoint, WindowState,
    WindowStateError,
};
use jfn_playback::CoordinatorHandle;
use jfn_playback::HotkeyAction;
use parking_lot::Mutex;
use std::os::raw::c_int;
use std::sync::OnceLock;

pub mod buttons;
pub mod cursor;
pub mod key;
pub mod route;
pub mod scroll;
pub mod sink;
pub mod text;
pub mod touch;

pub use route::{Routing, ShellHit, ShellState, Target};
pub use sink::{ConsumerInstalled, EditCommand, FieldEdit, FieldText, ShellInput, WebInput};
pub use touch::TouchPhase;

use route::{from_web_point, is_text, route_key, route_pointer, to_web_point};

/// # Errors
/// Fails when the window state cannot be read.
pub fn web_to_window_point(
    platform: &dyn Platform,
    p: WebPoint,
) -> Result<(WindowPoint, WindowBasis), WindowStateError> {
    let state = platform.window_owner().source().window_state()?;
    Ok((from_web_point(p, state.web_top), state.basis))
}

const KEYEVENT_RAWKEYDOWN: c_int = 0;
const KEYEVENT_KEYUP: c_int = 2;
const KEYEVENT_CHAR: c_int = 3;
const MBT_LEFT: c_int = 0;
const MBT_MIDDLE: c_int = 1;
const MBT_RIGHT: c_int = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryDirection {
    Back,
    Forward,
}

#[derive(Debug, Default)]
pub struct PointerFocus {
    hovered: Option<Target>,
}

impl PointerFocus {
    #[must_use]
    pub const fn new() -> Self {
        Self { hovered: None }
    }
}

pub struct Router {
    platform: LivePlatform,
    playback: CoordinatorHandle,
    web: OnceLock<Box<dyn WebInput>>,
    shell: OnceLock<Box<dyn ShellInput>>,
    shell_state: Mutex<Option<ShellState>>,
    web_focus: Mutex<sink::WebFocus>,
    field_edit: Mutex<Option<FieldEdit>>,
    pointer: Mutex<cursor::Pointer>,
    touches: Mutex<touch::Touches>,
    /// The UTF-16 pairing state of the typed-character stream. The platform
    /// delivers a non-BMP character as two units, and only the pair is a
    /// character the shell overlay can insert.
    typed: Mutex<text::Utf16>,
}

impl Router {
    #[must_use]
    pub fn new(platform: LivePlatform, playback: CoordinatorHandle) -> Self {
        Self {
            platform,
            playback,
            web: OnceLock::new(),
            shell: OnceLock::new(),
            shell_state: Mutex::new(None),
            web_focus: Mutex::new(sink::WebFocus::ACTIVATED),
            field_edit: Mutex::new(None),
            pointer: Mutex::new(cursor::Pointer::new()),
            touches: Mutex::new(touch::Touches::new()),
            typed: Mutex::new(text::Utf16::new()),
        }
    }

    fn report_window_state(&self, error: WindowStateError) {
        match error {
            WindowStateError::NoWindow
            | WindowStateError::WebOffsetUnstated
            | WindowStateError::NoPlatform => {
                tracing::trace!(target: "Main", "input: window state: {error}");
            }
            error => {
                if let Some(lease) = self.platform.lease() {
                    lease.failed(PlatformError::new("input: window state", error));
                }
            }
        }
    }

    fn routing(&self) -> Result<Option<Routing>, WindowStateError> {
        let Some(shell) = self.shell_state() else {
            return Ok(None);
        };
        let lease = self.platform.lease().ok_or(WindowStateError::NoPlatform)?;
        let state: WindowState = lease.platform().window_owner().source().window_state()?;
        Ok(Some(Routing {
            shell,
            window: state.extent.logical(),
            web_top: state.web_top,
        }))
    }

    fn target_for_pointer(
        &self,
        p: WindowPoint,
    ) -> Result<(Target, Option<Routing>), WindowStateError> {
        let routing = match self.routing() {
            Ok(Some(routing)) => routing,
            Ok(None) => {
                self.set_owner(Target::None);
                return Ok((Target::None, None));
            }
            Err(e) => {
                self.set_owner(Target::None);
                return Err(e);
            }
        };
        let target = route_pointer(routing, p);
        self.set_owner(target);
        Ok((target, Some(routing)))
    }

    /// The routing target for a key, or `Target::None` with no published state.
    fn target_for_key(&self) -> Target {
        self.shell_state().map_or(Target::None, route_key)
    }

    fn send_mouse_leave(
        &self,
        target: Target,
        routing: Option<Routing>,
        p: WindowPoint,
        mods: u32,
    ) {
        match (target, routing) {
            (Target::Shell, _) => self.with_shell(|s| s.send_mouse_leave(p, mods)),
            (Target::Web, Some(routing)) => {
                let w = to_web_point(p, routing.web_top);
                self.with_web(|b| b.send_mouse_leave(w, mods));
            }
            _ => {}
        }
    }

    pub fn mouse_move(&self, focus: &mut PointerFocus, p: WindowPoint, mods: u32) {
        let (target, routing) = match self.target_for_pointer(p) {
            Ok(routed) => routed,
            Err(e) => {
                self.report_window_state(e);
                return;
            }
        };
        let entered = match target {
            Target::None => None,
            target => Some(target),
        };
        let left = focus.hovered;
        if let Some(left) = left
            && Some(left) != entered
        {
            self.send_mouse_leave(left, routing, p, mods);
        }
        match (target, routing) {
            (Target::Shell, _) => self.with_shell(|s| s.send_mouse_move(p, mods)),
            (Target::Web, Some(routing)) => {
                let w = to_web_point(p, routing.web_top);
                self.with_web(|b| b.send_mouse_move(w, mods));
            }
            _ => {}
        }
        focus.hovered = entered;
    }

    pub fn mouse_leave(&self, focus: &mut PointerFocus, p: WindowPoint, mods: u32) {
        let Some(left) = focus.hovered.take() else {
            return;
        };
        let routing = match self.routing() {
            Ok(routing) => routing,
            Err(e) => {
                self.report_window_state(e);
                None
            }
        };
        self.send_mouse_leave(left, routing, p, mods);
    }

    /// A right press routed to [`Target::Shell`] calls
    /// [`sink::ShellInput::context_menu`] for every [`ShellHit`] but
    /// [`ShellHit::Miss`], so the app menu is reachable from a modal view as well
    /// as from the titlebar.
    pub fn mouse_button(&self, button_code: u32, pressed: c_int, p: WindowPoint, mods: u32) {
        let btn = match button_code {
            buttons::BTN_LEFT => MBT_LEFT,
            buttons::BTN_RIGHT => MBT_RIGHT,
            buttons::BTN_MIDDLE => MBT_MIDDLE,
            _ => return,
        };
        let routing = match self.routing() {
            Ok(Some(routing)) => routing,
            Ok(None) => {
                self.set_owner(Target::None);
                return;
            }
            Err(e) => {
                self.set_owner(Target::None);
                self.report_window_state(e);
                return;
            }
        };
        let hit = route::hit(routing, p);
        let target = match hit {
            ShellHit::Miss => Target::Web,
            _ => Target::Shell,
        };
        self.set_owner(target);
        if target == Target::Web {
            let w = to_web_point(p, routing.web_top);
            self.with_web(|b| b.send_mouse_click(w, mods, btn, pressed == 0, 1));
            return;
        }
        if pressed != 0 && btn == MBT_RIGHT {
            self.with_shell(|s| s.context_menu(p));
            return;
        }
        if pressed != 0 && btn == MBT_MIDDLE {
            self.with_shell(|s| s.primary_paste(p));
            return;
        }
        // The window gestures are press gestures and never reach the widget tree;
        // the window controls are buttons and act on release like every other one.
        if pressed != 0 && btn == MBT_LEFT && matches!(hit, ShellHit::Drag | ShellHit::Grip(_)) {
            self.with_shell(|s| s.window_gesture(hit));
            return;
        }
        self.with_shell(|s| s.send_mouse_click(p, mods, btn, pressed == 0, 1));
    }

    pub fn pointer_cancel(&self) {
        self.with_shell(|s| s.pointer_cancel());
        self.with_web(|b| b.capture_lost());
    }

    pub fn scroll_precise(&self, p: WindowPoint, dx: i32, dy: i32, mods: u32, precise: c_int) {
        let mods = if precise != 0 {
            mods | EVENTFLAG_PRECISION_SCROLLING_DELTA
        } else {
            mods
        };
        self.scroll(p, dx, dy, mods);
    }

    pub fn scroll(&self, p: WindowPoint, dx: i32, dy: i32, mods: u32) {
        match self.target_for_pointer(p) {
            Ok((Target::Shell, _)) => self.with_shell(|s| s.send_mouse_wheel(p, mods, dx, dy)),
            Ok((Target::Web, Some(routing))) => {
                let w = to_web_point(p, routing.web_top);
                self.with_web(|b| b.send_mouse_wheel(w, mods, dx, dy));
            }
            Ok(_) => {}
            Err(e) => self.report_window_state(e),
        }
    }

    pub fn touch(&self, id: i32, phase: TouchPhase, p: WindowPoint, mods: u32) {
        let routing = match self.routing() {
            Ok(routing) => routing,
            Err(e) => {
                self.report_window_state(e);
                None
            }
        };
        let delivery =
            self.touches
                .lock()
                .route(id, phase, routing.map(|routing| route::hit(routing, p)));
        match delivery {
            touch::Delivery::Web(phase) => {
                let Some(routing) = routing else {
                    return;
                };
                let w = to_web_point(p, routing.web_top);
                self.with_web(|b| b.send_touch_event(id, w, mods, phase));
            }
            touch::Delivery::ShellButton(phase) => self.with_shell(|s| match phase {
                TouchPhase::Pressed => {
                    s.send_mouse_move(p, mods);
                    s.send_mouse_click(p, mods, MBT_LEFT, false, 1);
                }
                TouchPhase::Moved => s.send_mouse_move(p, mods),
                // No cursor stays behind a lifted finger to hover anything.
                TouchPhase::Released => {
                    s.send_mouse_click(p, mods, MBT_LEFT, true, 1);
                    s.send_mouse_leave(p, mods);
                }
                TouchPhase::Cancelled => s.cancel_press(MBT_LEFT),
            }),
            touch::Delivery::WindowGesture(hit) => self.with_shell(|s| s.window_gesture(hit)),
            touch::Delivery::Drop => {}
        }
    }

    /// Routed like a key: dropped while a modal owns input.
    pub fn history_nav(&self, direction: HistoryDirection) {
        if self.target_for_key() == Target::Web {
            self.with_web(|b| match direction {
                HistoryDirection::Back => b.go_back(),
                HistoryDirection::Forward => b.go_forward(),
            });
        }
    }

    /// The window gained or lost the keyboard focus. The shell overlay is told
    /// directly. The web overlay has the focus only while no modal is open.
    pub fn keyboard_focus(&self, gained: c_int) {
        self.with_shell(|s| s.set_focus(gained != 0));
        self.set_window_focused(gained != 0);
    }

    /// One UTF-16 code unit the platform typed: Windows' `WM_CHAR`/`WM_SYSCHAR`
    /// and macOS's `-characters`.
    ///
    /// jellyfin-web is sent every unit. The shell overlay is sent a whole
    /// character once its last unit has arrived, if [`route::is_text`] accepts it.
    pub fn utf16(&self, unit: u16, modifiers: u32, native_code: u32, is_system_key: bool) {
        if unit == 0 {
            return;
        }
        let paired = self.typed.lock().feed(unit);
        match self.target_for_key() {
            Target::Shell => {
                if let Some(ch) = paired {
                    self.shell_text(ch, modifiers, is_system_key);
                }
            }
            Target::Web => self.with_web(|b| {
                b.send_key_event(
                    KEYEVENT_CHAR,
                    modifiers,
                    c_int::from(unit),
                    native_code.cast_signed(),
                    is_system_key,
                    unit,
                    unit,
                );
            }),
            Target::None => {}
        }
    }

    /// The shell overlay's focused widget inserts whole characters.
    fn shell_text(&self, ch: char, mods: u32, is_system_key: bool) {
        if !is_text(ch, mods, is_system_key) {
            return;
        }
        let mut utf8 = [0u8; 4];
        self.with_shell(|s| s.send_text(ch.encode_utf8(&mut utf8)));
    }

    /// A whole codepoint the platform typed; the Wayland and X11 paths, which
    /// deliver UTF-8 and never a lone surrogate.
    pub fn typed(&self, codepoint: u32, mods: u32, native_code: u32) {
        let Some(ch) = char::from_u32(codepoint) else {
            return;
        };
        match self.target_for_key() {
            Target::Shell => self.shell_text(ch, mods, false),
            Target::Web => {
                let mut units = [0u16; 2];
                for unit in ch.encode_utf16(&mut units) {
                    let unit = *unit;
                    self.with_web(|b| {
                        b.send_key_event(
                            KEYEVENT_CHAR,
                            mods,
                            c_int::from(unit),
                            native_code.cast_signed(),
                            false,
                            unit,
                            unit,
                        );
                    });
                }
            }
            Target::None => {}
        }
    }

    /// Composed text from an xkb compose sequence or a dead key; routed as text,
    /// never as a synthetic key.
    pub fn composed(&self, text: &str, mods: u32) {
        match self.target_for_key() {
            Target::Shell => self.with_shell(|s| s.send_text(text)),
            Target::Web => {
                for ch in text.chars() {
                    self.typed(ch as u32, mods, 0);
                }
            }
            Target::None => {}
        }
    }

    /// Classifies the hotkeys first, then routes: the shell overlay's focused
    /// widget takes [`key::ShellKey`], jellyfin-web takes CEF's `KeyEvent`.
    pub fn key(&self, report: key::KeyReport) {
        if report.pressed {
            match HotkeyAction::of_keydown(
                report.windows_key_code,
                report.modifiers,
                &self.playback.snapshot(),
            ) {
                HotkeyAction::Shutdown => {
                    self.playback.shutdown().request();
                    return;
                }
                HotkeyAction::ToggleFullscreen => {
                    if let Some(lease) = self.platform.lease()
                        && let Err(error) = lease.platform().toggle_fullscreen()
                    {
                        lease.failed(error);
                    }
                    return;
                }
                HotkeyAction::Forward => {}
            }
        }
        match self.target_for_key() {
            Target::Shell => self.with_shell(|s| s.send_key(report.shell_key())),
            Target::Web => self.with_web(|b| {
                b.send_key_event(
                    if report.pressed {
                        KEYEVENT_RAWKEYDOWN
                    } else {
                        KEYEVENT_KEYUP
                    },
                    report.modifiers,
                    report.windows_key_code,
                    report.native_key_code,
                    report.is_system_key,
                    report.character,
                    report.unmodified_character,
                );
            }),
            Target::None => {}
        }
    }

    /// Each routed by [`route_key`]: to the shell overlay's focused widget while a
    /// modal owns input, to jellyfin-web otherwise.
    pub fn edit(&self, command: EditCommand) {
        match self.target_for_key() {
            Target::Shell => self.with_shell(|s| s.edit(command)),
            Target::Web => self.with_web(|b| match command {
                EditCommand::Undo => b.undo(),
                EditCommand::Redo => b.redo(),
                EditCommand::Cut => b.cut(),
                EditCommand::Copy => b.copy(),
                EditCommand::Paste => b.paste(),
                EditCommand::SelectAll => b.select_all(),
            }),
            Target::None => {}
        }
    }
}
