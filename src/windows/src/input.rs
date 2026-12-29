//! Windows input: the host window's keyboard, mouse and focus messages,
//! translated into the platform-agnostic [`jfn_input::Router`] dispatches.
//!
//! [`on_message`] runs inside the host window's `WndProc` on the window thread
//! (`crate::host_window`). mpv's embedded VO child is disabled, so Win32
//! routes its input here.

use std::ffi::c_int;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::SystemServices::{
    APPCOMMAND_BROWSER_BACKWARD, APPCOMMAND_BROWSER_FORWARD, MK_CONTROL, MK_LBUTTON, MK_MBUTTON,
    MK_RBUTTON, MK_SHIFT,
};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, MAPVK_VK_TO_CHAR, MapVirtualKeyW, SetFocus, TME_LEAVE, TRACKMOUSEEVENT,
    TrackMouseEvent, VK_ADD, VK_BROWSER_BACK, VK_BROWSER_FORWARD, VK_CAPITAL, VK_CLEAR, VK_CONTROL,
    VK_DECIMAL, VK_DELETE, VK_DIVIDE, VK_DOWN, VK_END, VK_F4, VK_HOME, VK_INSERT, VK_LCONTROL,
    VK_LEFT, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_MULTIPLY, VK_NEXT, VK_NUMLOCK, VK_NUMPAD0,
    VK_NUMPAD1, VK_NUMPAD2, VK_NUMPAD3, VK_NUMPAD4, VK_NUMPAD5, VK_NUMPAD6, VK_NUMPAD7, VK_NUMPAD8,
    VK_NUMPAD9, VK_PRIOR, VK_RCONTROL, VK_RETURN, VK_RIGHT, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
    VK_SUBTRACT, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetCursorPos, GetForegroundWindow, HTCLIENT, IDC_APPSTARTING, IDC_ARROW,
    IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS,
    IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT, KF_EXTENDED, LoadCursorW, SetCursor, WM_APPCOMMAND,
    WM_CHAR, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDBLCLK,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDBLCLK,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SETFOCUS, WM_SYSCHAR, WM_SYSKEYDOWN,
    WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP, XBUTTON2,
};
use windows::core::PCWSTR;

use jfn_input::buttons::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT};
use jfn_platform_abi::cursor::CursorShape;
use jfn_platform_abi::event_flags::{
    EVENTFLAG_ALT_DOWN, EVENTFLAG_CAPS_LOCK_ON, EVENTFLAG_CONTROL_DOWN, EVENTFLAG_IS_KEY_PAD,
    EVENTFLAG_IS_LEFT, EVENTFLAG_IS_RIGHT, EVENTFLAG_LEFT_MOUSE_BUTTON,
    EVENTFLAG_MIDDLE_MOUSE_BUTTON, EVENTFLAG_NUM_LOCK_ON, EVENTFLAG_RIGHT_MOUSE_BUTTON,
    EVENTFLAG_SHIFT_DOWN,
};
use jfn_platform_abi::{LogicalPoint, PhysicalPoint, WindowExtent, WindowStateError};

use jfn_input::HistoryDirection;
use jfn_input::key::{KeyReport, PhysicalKey};

use crate::host_window::{WindowThreadError, WindowThreadState};

#[inline]
const fn loword_u32(v: u32) -> u16 {
    (v & 0xFFFF) as u16
}

#[inline]
const fn hiword_i16(v: u32) -> i16 {
    ((v >> 16) & 0xFFFF) as i16
}

#[inline]
fn get_x_lparam(lp: LPARAM) -> i32 {
    i32::from(lp.0 as i16)
}
#[inline]
fn get_y_lparam(lp: LPARAM) -> i32 {
    i32::from((lp.0 >> 16) as i16)
}

#[inline]
const fn get_xbutton_wparam(wp: WPARAM) -> u16 {
    hiword_i16(wp.0 as u32) as u16
}

#[inline]
const fn get_appcommand_lparam(lp: LPARAM) -> u16 {
    (hiword_i16(lp.0 as u32) as u16) & 0x7FFF
}

/// The physical key `lparam` names: the scancode, `0xE0`-prefixed when the
/// extended bit is set.
const fn physical_key(lparam: LPARAM) -> PhysicalKey {
    let scancode = ((lparam.0 >> 16) as u32 & 0xff) as u16;
    let extended = ((lparam.0 >> 16) as u32 & KF_EXTENDED) != 0;
    PhysicalKey::Windows(if extended {
        0xE000 | scancode
    } else {
        scancode
    })
}

/// The character `vk` produces with no modifier applied, through
/// `MapVirtualKeyW(MAPVK_VK_TO_CHAR)` with the dead-key bit cleared.
fn logical_char(vk: u16) -> Option<char> {
    let mapped = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_CHAR) };
    // The high bit marks a dead key; the character it names is still the one
    // the key produces.
    jfn_input::key::logical_char(mapped & 0x7fff_ffff)
}

/// Whether the host window's top-level ancestor is the foreground window.
/// A menu's tracking loop leaves it unchanged.
fn toplevel_active(hwnd: HWND) -> bool {
    let toplevel = unsafe { GetAncestor(hwnd, GA_ROOT) };
    !toplevel.is_invalid() && toplevel == unsafe { GetForegroundWindow() }
}

#[inline]
fn is_key_down(vk: u16) -> bool {
    let s = unsafe { GetKeyState(i32::from(vk)) };
    (s as u16 & 0x8000) != 0
}

fn mouse_modifiers(wp: WPARAM) -> u32 {
    let mut m = 0u32;
    let w = wp.0 as u32;
    if w & MK_CONTROL.0 != 0 {
        m |= EVENTFLAG_CONTROL_DOWN;
    }
    if w & MK_SHIFT.0 != 0 {
        m |= EVENTFLAG_SHIFT_DOWN;
    }
    if is_key_down(VK_MENU.0) {
        m |= EVENTFLAG_ALT_DOWN;
    }
    if w & MK_LBUTTON.0 != 0 {
        m |= EVENTFLAG_LEFT_MOUSE_BUTTON;
    }
    if w & MK_RBUTTON.0 != 0 {
        m |= EVENTFLAG_RIGHT_MOUSE_BUTTON;
    }
    if w & MK_MBUTTON.0 != 0 {
        m |= EVENTFLAG_MIDDLE_MOUSE_BUTTON;
    }
    m
}

fn keyboard_modifiers(wp: WPARAM, lp: LPARAM) -> u32 {
    let mut m = 0u32;
    if is_key_down(VK_SHIFT.0) {
        m |= EVENTFLAG_SHIFT_DOWN;
    }
    if is_key_down(VK_CONTROL.0) {
        m |= EVENTFLAG_CONTROL_DOWN;
    }
    if is_key_down(VK_MENU.0) {
        m |= EVENTFLAG_ALT_DOWN;
    }
    if (unsafe { GetKeyState(i32::from(VK_NUMLOCK.0)) } & 1) != 0 {
        m |= EVENTFLAG_NUM_LOCK_ON;
    }
    if (unsafe { GetKeyState(i32::from(VK_CAPITAL.0)) } & 1) != 0 {
        m |= EVENTFLAG_CAPS_LOCK_ON;
    }

    let extended = ((lp.0 >> 16) as u32 & KF_EXTENDED) != 0;
    let vk = wp.0 as u16;
    match vk {
        v if v == VK_RETURN.0 && extended => {
            m |= EVENTFLAG_IS_KEY_PAD;
        }
        v if !extended
            && (v == VK_INSERT.0
                || v == VK_DELETE.0
                || v == VK_HOME.0
                || v == VK_END.0
                || v == VK_PRIOR.0
                || v == VK_NEXT.0
                || v == VK_UP.0
                || v == VK_DOWN.0
                || v == VK_LEFT.0
                || v == VK_RIGHT.0) =>
        {
            m |= EVENTFLAG_IS_KEY_PAD;
        }
        v if v == VK_NUMLOCK.0
            || v == VK_NUMPAD0.0
            || v == VK_NUMPAD1.0
            || v == VK_NUMPAD2.0
            || v == VK_NUMPAD3.0
            || v == VK_NUMPAD4.0
            || v == VK_NUMPAD5.0
            || v == VK_NUMPAD6.0
            || v == VK_NUMPAD7.0
            || v == VK_NUMPAD8.0
            || v == VK_NUMPAD9.0
            || v == VK_DIVIDE.0
            || v == VK_MULTIPLY.0
            || v == VK_SUBTRACT.0
            || v == VK_ADD.0
            || v == VK_DECIMAL.0
            || v == VK_CLEAR.0 =>
        {
            m |= EVENTFLAG_IS_KEY_PAD;
        }
        v if v == VK_SHIFT.0 => {
            if is_key_down(VK_LSHIFT.0) {
                m |= EVENTFLAG_IS_LEFT;
            } else if is_key_down(VK_RSHIFT.0) {
                m |= EVENTFLAG_IS_RIGHT;
            }
        }
        v if v == VK_CONTROL.0 => {
            if is_key_down(VK_LCONTROL.0) {
                m |= EVENTFLAG_IS_LEFT;
            } else if is_key_down(VK_RCONTROL.0) {
                m |= EVENTFLAG_IS_RIGHT;
            }
        }
        v if v == VK_MENU.0 => {
            if is_key_down(VK_LMENU.0) {
                m |= EVENTFLAG_IS_LEFT;
            } else if is_key_down(VK_RMENU.0) {
                m |= EVENTFLAG_IS_RIGHT;
            }
        }
        v if v == VK_LWIN.0 => m |= EVENTFLAG_IS_LEFT,
        v if v == VK_RWIN.0 => m |= EVENTFLAG_IS_RIGHT,
        _ => {}
    }
    m
}

const fn cef_cursor_to_win(shape: CursorShape) -> PCWSTR {
    use CursorShape::{
        ColumnResize, Cross, EastResize, EastWestResize, Grab, Grabbing, Hand, Help, IBeam,
        MiddlePanning, MiddlePanningHorizontal, MiddlePanningVertical, Move, NoDrop,
        NorthEastResize, NorthEastSouthWestResize, NorthResize, NorthSouthResize, NorthWestResize,
        NorthWestSouthEastResize, NotAllowed, Progress, RowResize, SouthEastResize, SouthResize,
        SouthWestResize, Wait, WestResize,
    };
    match shape {
        Cross => IDC_CROSS,
        Hand | Grab | Grabbing => IDC_HAND,
        IBeam => IDC_IBEAM,
        Wait => IDC_WAIT,
        Help => IDC_HELP,
        EastResize | WestResize | EastWestResize | ColumnResize => IDC_SIZEWE,
        NorthResize | SouthResize | NorthSouthResize | RowResize => IDC_SIZENS,
        NorthEastResize | SouthWestResize | NorthEastSouthWestResize => IDC_SIZENESW,
        NorthWestResize | SouthEastResize | NorthWestSouthEastResize => IDC_SIZENWSE,
        Move | MiddlePanning | MiddlePanningVertical | MiddlePanningHorizontal => IDC_SIZEALL,
        Progress => IDC_APPSTARTING,
        NoDrop | NotAllowed => IDC_NO,
        _ => IDC_ARROW,
    }
}

const fn msg_to_button_code(msg: u32) -> u32 {
    match msg {
        WM_RBUTTONDOWN | WM_RBUTTONUP | WM_RBUTTONDBLCLK => BTN_RIGHT,
        WM_MBUTTONDOWN | WM_MBUTTONUP | WM_MBUTTONDBLCLK => BTN_MIDDLE,
        _ => BTN_LEFT,
    }
}

#[inline]
const fn is_button_down(msg: u32) -> bool {
    matches!(msg, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN)
}

/// The pointer position in the space CEF's view was sized in, mapped through
/// the extent the window last published. The identity before the first
/// sample exists.
fn view_point(state: &WindowThreadState, x: i32, y: i32) -> Result<LogicalPoint, WindowStateError> {
    crate::scale::view_point(state.extent(), PhysicalPoint { x, y })
}

fn window_point(p: LogicalPoint) -> jfn_platform_abi::WindowPoint {
    jfn_platform_abi::WindowPoint::from_window(f64::from(p.x), f64::from(p.y))
}

#[derive(Debug, thiserror::Error)]
pub enum PointerError {
    #[error(transparent)]
    Win32(#[from] windows::core::Error),
    #[error(transparent)]
    Scale(#[from] WindowStateError),
    #[error(transparent)]
    Busy(#[from] std::cell::BorrowMutError),
}

fn leave_point(state: &WindowThreadState, hwnd: HWND) -> Result<LogicalPoint, PointerError> {
    let mut pt = POINT::default();
    unsafe { GetCursorPos(&raw mut pt) }?;
    unsafe { ScreenToClient(hwnd, &raw mut pt) }.ok()?;
    Ok(view_point(state, pt.x, pt.y)?)
}

/// One debug line per press.
fn log_press(msg: u32, physical: PhysicalPoint, logical: LogicalPoint, extent: WindowExtent) {
    let logical_size = extent.logical();
    let physical_size = extent.physical();
    let scale = extent.scale();
    tracing::debug!(
        target: "platform",
        "press msg=0x{msg:04x} physical=({},{}) logical=({},{}) \
         extent=logical {}x{} physical {}x{} scale {}",
        physical.x, physical.y, logical.x, logical.y,
        logical_size.w, logical_size.h, physical_size.w, physical_size.h, scale,
    );
}

const PROCESSED: LRESULT = LRESULT(0);
const PROCESSED_TRUE: LRESULT = LRESULT(1);

/// Shows `shape` as the cursor. A shape whose cursor fails to load leaves
/// the cursor as it was.
pub fn set_cursor(shape: CursorShape) -> windows::core::Result<()> {
    let cursor = match shape {
        CursorShape::None => None,
        shape => Some(unsafe { LoadCursorW(None, cef_cursor_to_win(shape)) }?),
    };
    unsafe { SetCursor(cursor) };
    Ok(())
}

/// Handles one input message for the host window; `None` leaves it to
/// `DefWindowProcW`.
pub fn on_message(
    state: &WindowThreadState,
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> Option<LRESULT> {
    match msg {
        WM_SETCURSOR if u32::from(loword_u32(lp.0 as u32)) == HTCLIENT => {
            let shape = state.cursor.get();
            match set_cursor(shape) {
                Ok(()) => return Some(PROCESSED_TRUE),
                Err(source) => state.fail(WindowThreadError::Cursor { shape, source }),
            }
        }

        WM_MOUSEMOVE => {
            if !state.leave_tracked.get() {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                match unsafe { TrackMouseEvent(&raw mut track) } {
                    Ok(()) => state.leave_tracked.set(true),
                    Err(e) => state.fail(WindowThreadError::MouseTracking(e)),
                }
            }
            match view_point(state, get_x_lparam(lp), get_y_lparam(lp)) {
                Ok(p) => match state.pointer.try_borrow_mut() {
                    Ok(mut focus) => {
                        state
                            .router
                            .mouse_move(&mut focus, window_point(p), mouse_modifiers(wp));
                    }
                    Err(e) => state.fail(PointerError::from(e).into()),
                },
                Err(e) => state.fail(PointerError::from(e).into()),
            }
            return Some(PROCESSED);
        }

        WM_MOUSELEAVE => {
            state.leave_tracked.set(false);
            match leave_point(state, hwnd) {
                Ok(p) => match state.pointer.try_borrow_mut() {
                    Ok(mut focus) => {
                        state
                            .router
                            .mouse_leave(&mut focus, window_point(p), mouse_modifiers(wp));
                    }
                    Err(e) => state.fail(PointerError::from(e).into()),
                },
                Err(e) => state.fail(e.into()),
            }
            return Some(PROCESSED);
        }

        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP | WM_CHAR | WM_SYSCHAR
        | WM_SETFOCUS | WM_KILLFOCUS => return keyboard_message(state, hwnd, msg, wp, lp),
        _ => return button_message(state, hwnd, msg, wp, lp),
    }
    None
}

fn button_message(
    state: &WindowThreadState,
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> Option<LRESULT> {
    match msg {
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONUP
        | WM_MBUTTONUP => {
            let down = is_button_down(msg);
            if down {
                let _previous = unsafe { SetFocus(Some(hwnd)) };
                if unsafe { GetFocus() } != hwnd {
                    state.fail(WindowThreadError::Focus);
                }
            }
            let physical = PhysicalPoint {
                x: get_x_lparam(lp),
                y: get_y_lparam(lp),
            };
            let sampled = state.extent();
            let p = match crate::scale::view_point(sampled, physical) {
                Ok(p) => p,
                Err(e) => {
                    state.fail(PointerError::from(e).into());
                    return Some(PROCESSED);
                }
            };
            if down && let Ok(extent) = sampled {
                log_press(msg, physical, p, extent);
            }
            state.router.mouse_button(
                msg_to_button_code(msg),
                i32::from(down),
                window_point(p),
                mouse_modifiers(wp),
            );
            return Some(PROCESSED);
        }

        WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let btn = get_xbutton_wparam(wp);
            if msg == WM_XBUTTONDOWN {
                state.router.history_nav(match btn {
                    XBUTTON2 => HistoryDirection::Forward,
                    _ => HistoryDirection::Back,
                });
            }
            return Some(PROCESSED_TRUE);
        }

        WM_APPCOMMAND => {
            let cmd = u32::from(get_appcommand_lparam(lp));
            if cmd == APPCOMMAND_BROWSER_BACKWARD.0 {
                state.router.history_nav(HistoryDirection::Back);
                return Some(PROCESSED_TRUE);
            }
            if cmd == APPCOMMAND_BROWSER_FORWARD.0 {
                state.router.history_nav(HistoryDirection::Forward);
                return Some(PROCESSED_TRUE);
            }
        }

        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let mut pt = POINT {
                x: get_x_lparam(lp),
                y: get_y_lparam(lp),
            };
            if let Err(e) = unsafe { ScreenToClient(hwnd, &raw mut pt) }.ok() {
                state.fail(PointerError::from(e).into());
                return Some(PROCESSED);
            }
            let delta = i32::from(hiword_i16(wp.0 as u32));
            let (dx, dy) = if msg == WM_MOUSEWHEEL {
                (0, delta)
            } else {
                (delta, 0)
            };
            match view_point(state, pt.x, pt.y) {
                Ok(p) => state
                    .router
                    .scroll(window_point(p), dx, dy, mouse_modifiers(wp)),
                Err(e) => state.fail(PointerError::from(e).into()),
            }
            return Some(PROCESSED);
        }

        _ => {}
    }
    None
}

fn keyboard_message(
    state: &WindowThreadState,
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> Option<LRESULT> {
    match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            let vk = wp.0 as u16;
            if vk == VK_F4.0 && msg == WM_SYSKEYDOWN && is_key_down(VK_MENU.0) {
                state.playback.shutdown().request();
                return Some(PROCESSED);
            }
            if vk == VK_BROWSER_BACK.0 || vk == VK_BROWSER_FORWARD.0 {
                if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
                    state.router.history_nav(match vk {
                        v if v == VK_BROWSER_FORWARD.0 => HistoryDirection::Forward,
                        _ => HistoryDirection::Back,
                    });
                }
                return Some(PROCESSED);
            }
            let pressed = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let is_sys = msg == WM_SYSKEYDOWN || msg == WM_SYSKEYUP;
            state.router.key(KeyReport {
                pressed,
                modifiers: keyboard_modifiers(wp, lp),
                windows_key_code: i32::from(vk),
                native_key_code: lp.0 as i32,
                is_system_key: is_sys,
                character: 0,
                unmodified_character: 0,
                logical: logical_char(vk),
                physical: physical_key(lp),
            });
            return Some(PROCESSED);
        }

        WM_CHAR | WM_SYSCHAR => {
            state.router.utf16(
                wp.0 as u16,
                keyboard_modifiers(wp, lp),
                lp.0 as u32,
                msg == WM_SYSCHAR,
            );
            return Some(PROCESSED);
        }

        WM_SETFOCUS | WM_KILLFOCUS => {
            state
                .router
                .keyboard_focus(c_int::from(toplevel_active(hwnd)));
            return Some(PROCESSED);
        }

        _ => {}
    }
    None
}
