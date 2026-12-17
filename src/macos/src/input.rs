//! macOS input — NSEvent translation + JellyfinInputView NSView subclass.
//!
//! The NSView is created by `macos_init` via the
//! `jfn_input_macos_create_view` extern "C" thunk;
//! `jfn_input_macos_set_cursor` is wired into the Platform vtable.
//!
//! Event dispatch goes through the [`Router`] implemented in
//! `src/input/src/lib.rs` (active-browser lookup, hotkey classification,
//! CEF forwarding).

use parking_lot::Mutex;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool};
use objc2::{AnyThread, DefinedClass, define_class, extern_class, msg_send};
use objc2_app_kit::NSCursor;
use objc2_foundation::{NSObject, NSPoint, NSRect, NSSize};

// =====================================================================
// NSView shim — `define_class!(super(NSView))` needs an `AnyThread`
// superclass; objc2-app-kit's NSView is main-thread-only.
// =====================================================================

extern_class!(
    #[unsafe(super(NSObject))]
    #[name = "NSView"]
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct NSView;
);

use jfn_input::buttons::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT};
use jfn_input::scroll::ScrollAccum;
use jfn_platform_abi::cursor::CursorShape;
use jfn_platform_abi::event_flags::{
    EVENTFLAG_ALT_DOWN, EVENTFLAG_COMMAND_DOWN, EVENTFLAG_CONTROL_DOWN,
    EVENTFLAG_LEFT_MOUSE_BUTTON, EVENTFLAG_MIDDLE_MOUSE_BUTTON, EVENTFLAG_RIGHT_MOUSE_BUTTON,
    EVENTFLAG_SHIFT_DOWN,
};
use jfn_platform_abi::{DetachError, WindowPoint};

// NSEventModifierFlags (NSEvent.h).
const NSEVENT_MOD_SHIFT: u64 = 1 << 17;
const NSEVENT_MOD_CONTROL: u64 = 1 << 18;
const NSEVENT_MOD_OPTION: u64 = 1 << 19;
const NSEVENT_MOD_COMMAND: u64 = 1 << 20;
const NSEVENT_MOD_CAPSLOCK: u64 = 1 << 16;

// NSEventType values used.
const NSEVENT_TYPE_KEYDOWN: u64 = 10;
const NSEVENT_TYPE_KEYUP: u64 = 11;

// NSEvent buttonNumber for "back"/"forward" side buttons.
const NS_MOUSE_BUTTON_BACK: isize = 3;
const NS_MOUSE_BUTTON_FORWARD: isize = 4;

// NSTrackingArea options (NSTrackingArea.h).
const NS_TRACKING_MOUSE_MOVED: u64 = 0x02;
const NS_TRACKING_MOUSE_ENTERED_AND_EXITED: u64 = 0x01;
const NS_TRACKING_ACTIVE_IN_KEY_WINDOW: u64 = 0x20;
const NS_TRACKING_IN_VISIBLE_RECT: u64 = 0x200;

// =====================================================================
// Cross-crate entry points
// =====================================================================

use jfn_input::key::{KeyReport, PhysicalKey};
use jfn_input::{EditCommand, HistoryDirection, PointerFocus, Router};

use crate::dispatch::post_to_main;
use crate::init::CallbackFailures;

// =====================================================================
// Modifier / key translation
// =====================================================================

fn ns_to_cef_modifiers(flags: u64) -> u32 {
    let mut m = 0u32;
    if flags & NSEVENT_MOD_SHIFT != 0 {
        m |= EVENTFLAG_SHIFT_DOWN;
    }
    if flags & NSEVENT_MOD_CONTROL != 0 {
        m |= EVENTFLAG_CONTROL_DOWN;
    }
    if flags & NSEVENT_MOD_OPTION != 0 {
        m |= EVENTFLAG_ALT_DOWN;
    }
    if flags & NSEVENT_MOD_COMMAND != 0 {
        m |= EVENTFLAG_COMMAND_DOWN;
    }
    m
}

/// Windows VK code for CefKeyEvent.windows_key_code.
fn ns_keycode_to_vkey(kc: u16) -> i32 {
    match kc {
        // Letters (VK_A = 0x41 .. VK_Z = 0x5A)
        0x00 => b'A' as i32,
        0x0B => b'B' as i32,
        0x08 => b'C' as i32,
        0x02 => b'D' as i32,
        0x0E => b'E' as i32,
        0x03 => b'F' as i32,
        0x05 => b'G' as i32,
        0x04 => b'H' as i32,
        0x22 => b'I' as i32,
        0x26 => b'J' as i32,
        0x28 => b'K' as i32,
        0x25 => b'L' as i32,
        0x2E => b'M' as i32,
        0x2D => b'N' as i32,
        0x1F => b'O' as i32,
        0x23 => b'P' as i32,
        0x0C => b'Q' as i32,
        0x0F => b'R' as i32,
        0x01 => b'S' as i32,
        0x11 => b'T' as i32,
        0x20 => b'U' as i32,
        0x09 => b'V' as i32,
        0x0D => b'W' as i32,
        0x07 => b'X' as i32,
        0x10 => b'Y' as i32,
        0x06 => b'Z' as i32,
        // Digits (VK_0 = 0x30 .. VK_9 = 0x39)
        0x1D => b'0' as i32,
        0x12 => b'1' as i32,
        0x13 => b'2' as i32,
        0x14 => b'3' as i32,
        0x15 => b'4' as i32,
        0x17 => b'5' as i32,
        0x16 => b'6' as i32,
        0x1A => b'7' as i32,
        0x1C => b'8' as i32,
        0x19 => b'9' as i32,
        // Function keys (VK_F1 = 0x70 .. VK_F12 = 0x7B)
        0x7A => 0x70,
        0x78 => 0x71,
        0x63 => 0x72,
        0x76 => 0x73,
        0x60 => 0x74,
        0x61 => 0x75,
        0x62 => 0x76,
        0x64 => 0x77,
        0x65 => 0x78,
        0x6D => 0x79,
        0x67 => 0x7A,
        0x6F => 0x7B,
        // Navigation
        0x7B => 0x25,
        0x7E => 0x26,
        0x7C => 0x27,
        0x7D => 0x28,
        0x73 => 0x24,
        0x77 => 0x23,
        0x74 => 0x21,
        0x79 => 0x22,
        // Editing
        0x30 => 0x09,
        0x24 => 0x0D,
        0x35 => 0x1B,
        0x33 => 0x08,
        0x75 => 0x2E,
        0x31 => 0x20,
        0x72 => 0x2D,
        // Modifiers
        0x38 | 0x3C => 0x10,
        0x3B | 0x3E => 0x11,
        0x3A | 0x3D => 0x12,
        0x36 | 0x37 => 0x5B,
        0x39 => 0x14,
        // OEM punctuation
        0x29 => 0xBA,
        0x18 => 0xBB,
        0x2B => 0xBC,
        0x1B => 0xBD,
        0x2F => 0xBE,
        0x2C => 0xBF,
        0x32 => 0xC0,
        0x21 => 0xDB,
        0x2A => 0xDC,
        0x1E => 0xDD,
        0x27 => 0xDE,
        _ => 0,
    }
}

// =====================================================================
// Cursor state
// =====================================================================

/// The cursor the input view shows. Its shape is set from any thread and
/// applied on the main one.
pub(crate) struct Cursor {
    shape: CursorShape,
    inside: bool,
    hidden: bool,
}

impl Cursor {
    pub(crate) const fn new() -> Self {
        Self {
            shape: CursorShape::Pointer,
            inside: false,
            hidden: false,
        }
    }

    fn apply(&mut self) {
        if self.shape == CursorShape::None && self.inside {
            if !self.hidden {
                NSCursor::hide();
                self.hidden = true;
            }
        } else {
            if self.hidden {
                NSCursor::unhide();
                self.hidden = false;
            }
            if self.inside && self.shape != CursorShape::None {
                ns_cursor_for(self.shape).set();
            }
        }
    }
}

/// AppKit exposes no non-deprecated directional resize cursors; CEF's
/// cursor set maps onto these.
#[allow(deprecated)]
fn ns_cursor_for(shape: CursorShape) -> Retained<NSCursor> {
    use CursorShape::*;
    match shape {
        Cross => NSCursor::crosshairCursor(),
        Hand => NSCursor::pointingHandCursor(),
        IBeam => NSCursor::IBeamCursor(),
        VerticalText => NSCursor::IBeamCursorForVerticalLayout(),
        EastResize => NSCursor::resizeRightCursor(),
        WestResize => NSCursor::resizeLeftCursor(),
        NorthResize => NSCursor::resizeUpCursor(),
        SouthResize => NSCursor::resizeDownCursor(),
        NorthSouthResize | RowResize => NSCursor::resizeUpDownCursor(),
        EastWestResize | ColumnResize => NSCursor::resizeLeftRightCursor(),
        Move | Grab => NSCursor::openHandCursor(),
        Grabbing => NSCursor::closedHandCursor(),
        NoDrop | NotAllowed => NSCursor::operationNotAllowedCursor(),
        Copy => NSCursor::dragCopyCursor(),
        Alias => NSCursor::dragLinkCursor(),
        ContextMenu => NSCursor::contextualMenuCursor(),
        _ => NSCursor::arrowCursor(),
    }
}

/// Platform::set_cursor — safe to call from any thread.
pub(crate) fn jfn_input_macos_set_cursor(cursor: &Arc<Mutex<Cursor>>, shape: CursorShape) {
    cursor.lock().shape = shape;
    let cursor = Arc::clone(cursor);
    post_to_main(move || cursor.lock().apply());
}

// =====================================================================
// Scroll accumulator — coalesces wheel/trackpad deltas onto a single
// flush per runloop cycle. All fields touched from main thread only.
// =====================================================================

fn flush_scroll_accumulator(scroll: &Mutex<ScrollAccum>, router: &Router) {
    let flush = scroll.lock().flush();
    if let Some(f) = flush {
        router.scroll_precise(
            WindowPoint::from_window(f64::from(f.x), f64::from(f.y)),
            f.dx,
            f.dy,
            f.mods,
            if f.precise { 1 } else { 0 },
        );
    }
}

// =====================================================================
// JellyfinInputView — transparent NSView capturing input for CEF.
// =====================================================================

struct ViewIvars {
    router: Arc<Router>,
    tracking_area: Mutex<Option<Retained<AnyObject>>>,
    pointer_focus: Mutex<PointerFocus>,
    cursor: Arc<Mutex<Cursor>>,
    /// Mouse-button bits to OR into modifier masks (so CEF sees the buttons
    /// held during drags). Touched only from the main thread.
    held_buttons: AtomicU32,
    scroll: Arc<Mutex<ScrollAccum>>,
    failures: CallbackFailures,
}

define_class!(
    #[unsafe(super(NSView))]
    #[name = "JellyfinInputView"]
    #[ivars = ViewIvars]
    struct InputView;

    impl InputView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> Bool { Bool::YES }

        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> Bool { Bool::YES }

        #[unsafe(method(isOpaque))]
        fn is_opaque(&self) -> Bool { Bool::NO }

        #[unsafe(method(hitTest:))]
        fn hit_test(&self, point_in_super: NSPoint) -> *mut AnyObject {
            // Makes the title-bar overlay strip click-through so AppKit's frame view receives the
            // clicks and natively handles window-drag and double-click-to-zoom.
            unsafe {
                let window: *mut AnyObject = msg_send![self, window];
                if !window.is_null() && point_is_in_titlebar(window, point_in_super) {
                    return std::ptr::null_mut();
                }
                msg_send![super(self), hitTest: point_in_super]
            }
        }

        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas(&self) {
            unsafe {
                let _: () = msg_send![super(self), updateTrackingAreas];
                let mut slot = self.ivars().tracking_area.lock();
                if let Some(old) = slot.take() {
                    let _: () = msg_send![self, removeTrackingArea: &*old];
                }
                let bounds: NSRect = msg_send![self, bounds];
                let cls = objc2::class!(NSTrackingArea);
                let area: *mut AnyObject = msg_send![cls, alloc];
                let opts: u64 = NS_TRACKING_MOUSE_MOVED
                    | NS_TRACKING_MOUSE_ENTERED_AND_EXITED
                    | NS_TRACKING_ACTIVE_IN_KEY_WINDOW
                    | NS_TRACKING_IN_VISIBLE_RECT;
                let area: *mut AnyObject = msg_send![
                    area,
                    initWithRect: bounds,
                    options: opts,
                    owner: self,
                    userInfo: std::ptr::null_mut::<AnyObject>(),
                ];
                if area.is_null() {
                    let failures = self.ivars().failures.clone();
                    post_to_main(move || {
                        failures.fail(DetachError::new(
                            "mouse tracking",
                            "AppKit created no tracking area",
                        ));
                    });
                    return;
                }
                let _: () = msg_send![self, addTrackingArea: area];
                *slot = Retained::from_raw(area);
            }
        }

        // ---- Mouse buttons ----
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &AnyObject) {
            dispatch_mouse_button(self, event, BTN_LEFT, true);
        }
        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &AnyObject) {
            dispatch_mouse_button(self, event, BTN_LEFT, false);
        }
        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &AnyObject) {
            dispatch_mouse_button(self, event, BTN_RIGHT, true);
        }
        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, event: &AnyObject) {
            dispatch_mouse_button(self, event, BTN_RIGHT, false);
        }
        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &AnyObject) {
            let n: isize = unsafe { msg_send![event, buttonNumber] };
            let direction = match n {
                NS_MOUSE_BUTTON_BACK => Some(HistoryDirection::Back),
                NS_MOUSE_BUTTON_FORWARD => Some(HistoryDirection::Forward),
                _ => None,
            };
            if let Some(direction) = direction {
                self.ivars().router.history_nav(direction);
                return;
            }
            dispatch_mouse_button(self, event, BTN_MIDDLE, true);
        }
        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, event: &AnyObject) {
            let n: isize = unsafe { msg_send![event, buttonNumber] };
            if n == NS_MOUSE_BUTTON_BACK || n == NS_MOUSE_BUTTON_FORWARD {
                return;
            }
            dispatch_mouse_button(self, event, BTN_MIDDLE, false);
        }

        // ---- Mouse move ----
        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &AnyObject) { dispatch_mouse_move(self, event); }
        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &AnyObject) { dispatch_mouse_move(self, event); }
        #[unsafe(method(rightMouseDragged:))]
        fn right_mouse_dragged(&self, event: &AnyObject) { dispatch_mouse_move(self, event); }
        #[unsafe(method(otherMouseDragged:))]
        fn other_mouse_dragged(&self, event: &AnyObject) { dispatch_mouse_move(self, event); }
        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, event: &AnyObject) {
            {
                let mut cursor = self.ivars().cursor.lock();
                cursor.inside = true;
                cursor.apply();
            }
            dispatch_mouse_move(self, event);
        }
        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, event: &AnyObject) {
            {
                let mut cursor = self.ivars().cursor.lock();
                cursor.inside = false;
                cursor.apply();
            }
            dispatch_mouse_leave(self, event);
        }

        // ---- Scroll ----
        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &AnyObject) {
            let loc = mouse_loc_in_view(self, event);
            let precise: Bool = unsafe { msg_send![event, hasPreciseScrollingDeltas] };
            let precise = precise.as_bool();
            let (delta_x, delta_y) = unsafe {
                if precise {
                    let dx: f64 = msg_send![event, scrollingDeltaX];
                    let dy: f64 = msg_send![event, scrollingDeltaY];
                    (dx as f32, dy as f32)
                } else {
                    let dx: f64 = msg_send![event, deltaX];
                    let dy: f64 = msg_send![event, deltaY];
                    (dx as f32, dy as f32)
                }
            };
            let mods_raw: u64 = unsafe { msg_send![event, modifierFlags] };
            let sched = self.ivars().scroll.lock().accumulate(
                loc.x as i32,
                loc.y as i32,
                ns_to_cef_modifiers(mods_raw),
                precise,
                delta_x,
                delta_y,
            );
            if sched {
                let scroll = Arc::clone(&self.ivars().scroll);
                let router = Arc::clone(&self.ivars().router);
                post_to_main(move || flush_scroll_accumulator(&scroll, &router));
            }
        }

        // ---- Keyboard ----
        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &AnyObject) {
            let (vkey, mods, kc, ch, ch_nomod, logical) = key_event_fields(event);
            self.ivars().router.key(KeyReport {
                pressed: true,
                modifiers: mods,
                windows_key_code: vkey,
                native_key_code: kc as i32,
                is_system_key: false,
                character: ch,
                unmodified_character: ch_nomod,
                logical,
                physical: PhysicalKey::MacOS(kc),
            });
            dispatch_characters(&self.ivars().router, event, mods, kc);
        }

        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &AnyObject) {
            let (vkey, mods, kc, ch, ch_nomod, logical) = key_event_fields(event);
            self.ivars().router.key(KeyReport {
                pressed: false,
                modifiers: mods,
                windows_key_code: vkey,
                native_key_code: kc as i32,
                is_system_key: false,
                character: ch,
                unmodified_character: ch_nomod,
                logical,
                physical: PhysicalKey::MacOS(kc),
            });
        }

        #[unsafe(method(flagsChanged:))]
        fn flags_changed(&self, event: &AnyObject) {
            let kc: u16 = unsafe { msg_send![event, keyCode] };
            let raw_flags: u64 = unsafe { msg_send![event, modifierFlags] };
            // Match each modifier key code to its NS bit so we can derive
            // pressed-vs-released. character/unmodified_character left at 0
            // (correct for modifier-key NSEventTypeFlagsChanged path).
            let flag: u64 = match kc {
                56 | 60 => NSEVENT_MOD_SHIFT,
                59 | 62 => NSEVENT_MOD_CONTROL,
                58 | 61 => NSEVENT_MOD_OPTION,
                54 | 55 => NSEVENT_MOD_COMMAND,
                57 => NSEVENT_MOD_CAPSLOCK,
                _ => 0,
            };
            let pressed = if flag != 0 { (raw_flags & flag) != 0 } else { false };
            let vkey = ns_keycode_to_vkey(kc);
            let mods = ns_to_cef_modifiers(raw_flags);
            self.ivars().router.key(KeyReport {
                pressed,
                modifiers: mods,
                windows_key_code: vkey,
                native_key_code: kc as i32,
                is_system_key: false,
                character: 0,
                unmodified_character: 0,
                logical: None,
                physical: PhysicalKey::MacOS(kc),
            });
        }

        // ---- Edit menu actions ----
        // Without an Edit menu in the responder chain, AppKit never sends
        // these. Forward each through the input router.
        #[unsafe(method(undo:))]
        fn undo_action(&self, _sender: *mut AnyObject) {
            self.ivars().router.edit(EditCommand::Undo);
        }
        #[unsafe(method(redo:))]
        fn redo_action(&self, _sender: *mut AnyObject) {
            self.ivars().router.edit(EditCommand::Redo);
        }
        #[unsafe(method(cut:))]
        fn cut_action(&self, _sender: *mut AnyObject) {
            self.ivars().router.edit(EditCommand::Cut);
        }
        #[unsafe(method(copy:))]
        fn copy_action(&self, _sender: *mut AnyObject) {
            self.ivars().router.edit(EditCommand::Copy);
        }
        #[unsafe(method(paste:))]
        fn paste_action(&self, _sender: *mut AnyObject) {
            self.ivars().router.edit(EditCommand::Paste);
        }
        #[unsafe(method(selectAll:))]
        fn select_all_action(&self, _sender: *mut AnyObject) {
            self.ivars().router.edit(EditCommand::SelectAll);
        }

        /// Enabled by [`Router::field_edit`] while a shell field is
        /// focused, and enabled unconditionally while it reports none —
        /// jellyfin-web owns input then, and only the page knows what its
        /// focused element can do.
        #[unsafe(method(validateMenuItem:))]
        fn validate_menu_item(&self, item: *mut AnyObject) -> Bool {
            let Some(field) = self.ivars().router.field_edit() else {
                return Bool::YES;
            };
            if item.is_null() {
                return Bool::YES;
            }
            let action: objc2::runtime::Sel = unsafe { msg_send![item, action] };
            let enabled = if action == objc2::sel!(undo:) {
                field.undo
            } else if action == objc2::sel!(redo:) {
                field.redo
            } else if action == objc2::sel!(cut:) || action == objc2::sel!(copy:) {
                field.text == jfn_input::FieldText::Selected
            } else if action == objc2::sel!(selectAll:) {
                field.text != jfn_input::FieldText::Empty
            } else {
                true
            };
            Bool::from(enabled)
        }
    }
);

fn mouse_loc_in_view(view: &InputView, event: &AnyObject) -> NSPoint {
    unsafe {
        let p: NSPoint = msg_send![event, locationInWindow];
        msg_send![view, convertPoint: p, fromView: std::ptr::null_mut::<AnyObject>()]
    }
}

fn point_is_in_titlebar(window: *mut AnyObject, point_in_window: NSPoint) -> bool {
    unsafe {
        let content_layout: NSRect = msg_send![window, contentLayoutRect];
        point_in_window.y > content_layout.origin.y + content_layout.size.height
    }
}

fn dispatch_mouse_button(view: &InputView, event: &AnyObject, button_code: u32, pressed: bool) {
    let flag = match button_code {
        BTN_LEFT => EVENTFLAG_LEFT_MOUSE_BUTTON,
        BTN_RIGHT => EVENTFLAG_RIGHT_MOUSE_BUTTON,
        BTN_MIDDLE => EVENTFLAG_MIDDLE_MOUSE_BUTTON,
        _ => 0,
    };
    let held = &view.ivars().held_buttons;
    let prev = held.load(Ordering::SeqCst);
    let next = if pressed { prev | flag } else { prev & !flag };
    held.store(next, Ordering::SeqCst);

    let loc = mouse_loc_in_view(view, event);
    let raw_flags: u64 = unsafe { msg_send![event, modifierFlags] };
    let _click: isize = unsafe { msg_send![event, clickCount] };
    let mods = ns_to_cef_modifiers(raw_flags) | next;
    view.ivars().router.mouse_button(
        button_code,
        if pressed { 1 } else { 0 },
        WindowPoint::from_window(loc.x, loc.y),
        mods,
    );
}

fn pointer_report(view: &InputView, event: &AnyObject) -> (WindowPoint, u32) {
    let loc = mouse_loc_in_view(view, event);
    let raw_flags: u64 = unsafe { msg_send![event, modifierFlags] };
    let mods = ns_to_cef_modifiers(raw_flags) | view.ivars().held_buttons.load(Ordering::SeqCst);
    (WindowPoint::from_window(loc.x, loc.y), mods)
}

fn dispatch_mouse_move(view: &InputView, event: &AnyObject) {
    let (p, mods) = pointer_report(view, event);
    let mut focus = std::mem::take(&mut *view.ivars().pointer_focus.lock());
    view.ivars().router.mouse_move(&mut focus, p, mods);
    *view.ivars().pointer_focus.lock() = focus;
}

fn dispatch_mouse_leave(view: &InputView, event: &AnyObject) {
    let (p, mods) = pointer_report(view, event);
    let mut focus = std::mem::take(&mut *view.ivars().pointer_focus.lock());
    view.ivars().router.mouse_leave(&mut focus, p, mods);
    *view.ivars().pointer_focus.lock() = focus;
}

/// AppKit names a function key with a code unit from the private-use block
/// `NSEvent.h` reserves for them, `NSUpArrowFunctionKey` through the last
/// defined constant: the arrows, `Home`, `End`, `PageUp`, `PageDown`, `Insert`,
/// forward delete and F1 through F35.
const NS_FUNCTION_KEY_FIRST: u16 = 0xF700;
const NS_FUNCTION_KEY_LAST: u16 = 0xF7FF;
/// `NSDeleteCharacter`, the unit the Delete key types. Forward delete names
/// itself with `NSDeleteFunctionKey`, inside the private-use range above.
const NS_DELETE_CHARACTER: u16 = 0x7F;
/// `CR`, the unit Return types.
const NS_CARRIAGE_RETURN: u16 = 0x0D;
/// The first unit that is not an ASCII control.
const NS_FIRST_NON_CONTROL: u16 = 0x20;

/// Whether a code unit is one a key typed rather than one AppKit uses to name
/// a key the key event already carried.
fn is_typed(unit: u16) -> bool {
    if (NS_FUNCTION_KEY_FIRST..=NS_FUNCTION_KEY_LAST).contains(&unit) || unit == NS_DELETE_CHARACTER
    {
        return false;
    }
    unit == NS_CARRIAGE_RETURN || unit >= NS_FIRST_NON_CONTROL
}

/// Every UTF-16 unit of `-characters` a key typed, in order.
fn dispatch_characters(router: &Router, event: &AnyObject, mods: u32, kc: u16) {
    unsafe {
        let chars: *mut AnyObject = msg_send![event, characters];
        if chars.is_null() {
            return;
        }
        let len: usize = msg_send![chars, length];
        for index in 0..len {
            let unit: u16 = msg_send![chars, characterAtIndex: index];
            if is_typed(unit) {
                router.utf16(unit, mods, u32::from(kc), false);
            }
        }
    }
}

/// Returns (windows_key_code, modifiers, native_keycode, character,
/// unmodified_character, logical).
fn key_event_fields(event: &AnyObject) -> (i32, u32, u16, u16, u16, Option<char>) {
    let kc: u16 = unsafe { msg_send![event, keyCode] };
    let raw_flags: u64 = unsafe { msg_send![event, modifierFlags] };
    let etype: u64 = unsafe { msg_send![event, type] };
    let (mut ch, mut ch_nomod) = (0u16, 0u16);
    if etype == NSEVENT_TYPE_KEYDOWN || etype == NSEVENT_TYPE_KEYUP {
        unsafe {
            let chars: *mut AnyObject = msg_send![event, characters];
            if !chars.is_null() {
                let len: usize = msg_send![chars, length];
                if len > 0 {
                    let c: u16 = msg_send![chars, characterAtIndex: 0usize];
                    ch = c;
                }
            }
            let chars_nm: *mut AnyObject = msg_send![event, charactersIgnoringModifiers];
            if !chars_nm.is_null() {
                let len: usize = msg_send![chars_nm, length];
                if len > 0 {
                    let c: u16 = msg_send![chars_nm, characterAtIndex: 0usize];
                    ch_nomod = c;
                }
            }
        }
    }
    (
        ns_keycode_to_vkey(kc),
        ns_to_cef_modifiers(raw_flags),
        kc,
        ch,
        ch_nomod,
        jfn_input::key::logical_char(u32::from(ch_nomod)),
    )
}

// =====================================================================
// Public entry — create the input NSView. Called from C++ macos_init
// after locating mpv's NSWindow.
// =====================================================================

/// Returns a +1-retained NSView pointer (transfers ownership to the
/// caller). The caller adds it to the window's content view subtree.
pub(crate) fn jfn_input_macos_create_view(
    router: Arc<Router>,
    cursor: Arc<Mutex<Cursor>>,
    failures: CallbackFailures,
) -> *mut c_void {
    let zero_rect = NSRect {
        origin: NSPoint { x: 0.0, y: 0.0 },
        size: NSSize {
            width: 0.0,
            height: 0.0,
        },
    };
    let view = InputView::alloc().set_ivars(ViewIvars {
        router,
        tracking_area: Mutex::new(None),
        pointer_focus: Mutex::new(PointerFocus::new()),
        cursor,
        held_buttons: AtomicU32::new(0),
        scroll: Arc::new(Mutex::new(ScrollAccum::new())),
        failures,
    });
    let view: Retained<InputView> = unsafe { msg_send![super(view), initWithFrame: zero_rect] };
    // Retain across the FFI boundary; caller owns the +1.
    Retained::into_raw(view) as *mut c_void
}
