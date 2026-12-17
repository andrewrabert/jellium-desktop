//! jellyfin-web's half of the input router.
//!
//! Every command upgrades the overlay's weak client reference at the point of use. Commands remain no-ops while no browser client is available.

use std::os::raw::c_int;
use std::sync::Weak;

use jfn_input::{TouchPhase, WebInput};
use jfn_platform_abi::WebPoint;

use crate::client::Inner;
use crate::web_overlay::Overlay;

pub struct WebSink {
    overlay: Weak<Overlay>,
}

impl WebSink {
    pub(crate) const fn new(overlay: Weak<Overlay>) -> Self {
        Self { overlay }
    }

    fn with_client<R>(&self, f: impl FnOnce(&Inner) -> R) -> Option<R> {
        self.overlay.upgrade()?.with_client(f)
    }
}

impl WebInput for WebSink {
    fn send_key_event(
        &self,
        type_: c_int,
        modifiers: u32,
        windows_key_code: c_int,
        native_key_code: c_int,
        is_system_key: bool,
        character: u16,
        unmodified_character: u16,
    ) {
        self.with_client(|client| {
            client.send_key_event(
                type_,
                modifiers,
                windows_key_code,
                native_key_code,
                is_system_key,
                character,
                unmodified_character,
            );
        });
    }

    fn send_mouse_click(
        &self,
        p: WebPoint,
        modifiers: u32,
        button: c_int,
        mouse_up: bool,
        click_count: c_int,
    ) {
        let (x, y) = p.floor();
        self.with_client(|client| {
            client.send_mouse_click(x, y, modifiers, button, mouse_up, click_count);
        });
    }

    fn send_mouse_move(&self, p: WebPoint, modifiers: u32) {
        let (x, y) = p.floor();
        self.with_client(|client| {
            client.send_mouse_move(x, y, modifiers);
        });
    }

    fn send_mouse_leave(&self, p: WebPoint, modifiers: u32) {
        let (x, y) = p.floor();
        self.with_client(|client| {
            client.send_mouse_leave(x, y, modifiers);
        });
    }

    fn send_mouse_wheel(&self, p: WebPoint, modifiers: u32, delta_x: c_int, delta_y: c_int) {
        let (x, y) = p.floor();
        self.with_client(|client| {
            client.send_mouse_wheel(x, y, modifiers, delta_x, delta_y);
        });
    }

    fn send_touch_event(&self, id: c_int, p: WebPoint, modifiers: u32, phase: TouchPhase) {
        self.with_client(|client| {
            client.send_touch_event(id, p.x() as f32, p.y() as f32, modifiers, phase);
        });
    }

    fn capture_lost(&self) {
        self.with_client(|client| {
            client.send_capture_lost();
        });
    }

    fn set_focus(&self, focus: bool) {
        self.with_client(|client| {
            client.set_focus(focus);
        });
    }

    fn go_back(&self) {
        self.with_client(|client| {
            if client.can_go_back() {
                client.go_back();
            }
        });
    }

    fn go_forward(&self) {
        self.with_client(|client| {
            if client.can_go_forward() {
                client.go_forward();
            }
        });
    }

    fn undo(&self) {
        self.with_client(|client| {
            client.frame_undo();
        });
    }

    fn redo(&self) {
        self.with_client(|client| {
            client.frame_redo();
        });
    }

    fn cut(&self) {
        self.with_client(|client| {
            client.frame_cut();
        });
    }

    fn copy(&self) {
        self.with_client(|client| {
            client.frame_copy();
        });
    }

    fn paste(&self) {
        self.with_client(|client| {
            client.frame_paste();
        });
    }

    fn select_all(&self) {
        self.with_client(|client| {
            client.frame_select_all();
        });
    }

    fn is_alive(&self) -> bool {
        self.with_client(Inner::browser_alive).unwrap_or(false)
    }
}
