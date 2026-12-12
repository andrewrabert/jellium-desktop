//! Lifecycle glue for the X11 input thread.
//!
//! Holds the per-thread `Handle` in a static `Mutex<Option<...>>` so the
//! Platform-vtable cursor setter and the cleanup path can reach it from
//! any thread.

use crate::input::{Handle, set_cursor, start as start_thread};
use jfn_platform_abi::cursor::CursorShape;
use parking_lot::Mutex;

static G: Mutex<Option<Handle>> = Mutex::new(None);

pub fn start(parent: u32) {
    let screen_num = crate::x11_state::host().map_or(0, |h| h.screen_num);
    if let Some(handle) = start_thread(screen_num, parent) {
        *G.lock() = Some(handle);
    }
}

/// An error is the panic of an input thread.
pub fn cleanup() -> std::thread::Result<()> {
    let mut g = G.lock();
    let joined = g.as_mut().map_or(Ok(()), super::input::Handle::join);
    *g = None;
    joined
}

pub fn set_cursor_active(shape: CursorShape) {
    let g = G.lock();
    if let Some(h) = g.as_ref() {
        set_cursor(h, shape);
    }
}
