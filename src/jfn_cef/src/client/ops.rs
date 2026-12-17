//! Input and navigation operations on the browser the web overlay drives.

use cef::{
    ImplBrowser, ImplBrowserHost, KeyEvent, MouseButtonType, MouseEvent, PointerType, TouchEvent,
    TouchEventType, sys,
};
use jfn_input::TouchPhase;
use std::os::raw::c_int;

use super::Inner;
use crate::cef_bool::CefBool;

impl Inner {
    pub(crate) fn can_go_back(&self) -> bool {
        self.browser_clone()
            .is_some_and(|b| CefBool::from(b.can_go_back()) == CefBool::True)
    }

    pub(crate) fn can_go_forward(&self) -> bool {
        self.browser_clone()
            .is_some_and(|b| CefBool::from(b.can_go_forward()) == CefBool::True)
    }

    pub(crate) fn go_back(&self) {
        if let Some(b) = self.browser_clone() {
            b.go_back();
        }
    }

    pub(crate) fn go_forward(&self) {
        if let Some(b) = self.browser_clone() {
            b.go_forward();
        }
    }

    pub(crate) fn set_focus(&self, focus: bool) {
        if let Some(host) = self.host() {
            host.set_focus(CefBool::from(focus).into());
        }
    }

    #[allow(clippy::too_many_arguments)] // mirrors CEF's KeyEvent layout 1:1
    pub(crate) fn send_key_event(
        &self,
        type_: c_int,
        modifiers: u32,
        windows_key_code: c_int,
        native_key_code: c_int,
        is_system_key: bool,
        character: u16,
        unmodified_character: u16,
    ) {
        let Some(host) = self.host() else {
            return;
        };
        let raw_type: sys::cef_key_event_type_t =
            unsafe { std::mem::transmute(type_.cast_unsigned()) };
        let ev = KeyEvent {
            type_: raw_type.into(),
            modifiers,
            windows_key_code,
            native_key_code,
            is_system_key: CefBool::from(is_system_key).into(),
            character,
            unmodified_character,
            ..KeyEvent::default()
        };
        host.send_key_event(Some(&ev));
    }

    pub(crate) fn send_mouse_click(
        &self,
        x: c_int,
        y: c_int,
        modifiers: u32,
        button: c_int,
        mouse_up: bool,
        click_count: c_int,
    ) {
        let Some(host) = self.host() else {
            return;
        };
        let me = MouseEvent { x, y, modifiers };
        let raw_btn: sys::cef_mouse_button_type_t =
            unsafe { std::mem::transmute(button.cast_unsigned()) };
        host.send_mouse_click_event(
            Some(&me),
            MouseButtonType::from(raw_btn),
            CefBool::from(mouse_up).into(),
            click_count,
        );
    }

    pub(crate) fn send_mouse_move(&self, x: c_int, y: c_int, modifiers: u32) {
        let Some(host) = self.host() else {
            return;
        };
        let me = MouseEvent { x, y, modifiers };
        host.send_mouse_move_event(Some(&me), CefBool::False.into());
    }

    pub(crate) fn send_mouse_leave(&self, x: c_int, y: c_int, modifiers: u32) {
        let Some(host) = self.host() else {
            return;
        };
        let me = MouseEvent { x, y, modifiers };
        host.send_mouse_move_event(Some(&me), CefBool::True.into());
    }

    pub(crate) fn send_capture_lost(&self) {
        if let Some(host) = self.host() {
            host.send_capture_lost_event();
        }
    }

    pub(crate) fn send_mouse_wheel(
        &self,
        x: c_int,
        y: c_int,
        modifiers: u32,
        dx: c_int,
        dy: c_int,
    ) {
        let Some(host) = self.host() else {
            return;
        };
        let me = MouseEvent { x, y, modifiers };
        host.send_mouse_wheel_event(Some(&me), dx, dy);
    }

    /// Contact shape, rotation and pressure are not forwarded and stay zero.
    pub(crate) fn send_touch_event(
        &self,
        id: c_int,
        x: f32,
        y: f32,
        modifiers: u32,
        phase: TouchPhase,
    ) {
        let Some(host) = self.host() else {
            return;
        };
        let type_ = match phase {
            TouchPhase::Pressed => sys::cef_touch_event_type_t::CEF_TET_PRESSED,
            TouchPhase::Moved => sys::cef_touch_event_type_t::CEF_TET_MOVED,
            TouchPhase::Released => sys::cef_touch_event_type_t::CEF_TET_RELEASED,
            TouchPhase::Cancelled => sys::cef_touch_event_type_t::CEF_TET_CANCELLED,
        };
        let ev = TouchEvent {
            id,
            x,
            y,
            type_: TouchEventType::from(type_),
            modifiers,
            pointer_type: PointerType::from(sys::cef_pointer_type_t::CEF_POINTER_TYPE_TOUCH),
            ..TouchEvent::default()
        };
        host.send_touch_event(Some(&ev));
    }
}
