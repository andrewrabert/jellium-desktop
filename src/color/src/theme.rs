//! Window-scoped theme color tracker.
//!
//! Owns the current theme-color (`<meta name="theme-color">` updates),
//! buffers it until the loading overlay dismisses, and switches to the
//! mpv background color while video is playing so resize letterbox gaps
//! match mpv exactly.
//!
//! The two sink callbacks are installed once at process start:
//!   * `on_set_theme_color(rgb)` — optional; only set when the user has
//!     `titlebarThemeColor` enabled, drives the platform titlebar tint.
//!   * `on_set_bg_hex(c_str)` — required; passes `#RRGGBB` to mpv so its
//!     background matches the chrome during resize.

use parking_lot::Mutex;
use std::ffi::c_char;
use std::sync::atomic::{AtomicU32, Ordering};

const DEFAULT_BG_RGB: u32 = 0x0010_1010; // kBgColor

/// The colour `apply` last resolved to. Readable without the instance lock so
/// the titlebar can paint it from its own thread.
static CURRENT: AtomicU32 = AtomicU32::new(DEFAULT_BG_RGB);

type ColorListener = Box<dyn Fn(u32) + Send + Sync>;

static LISTENERS: Mutex<Vec<ColorListener>> = Mutex::new(Vec::new());

/// The colour `apply` last resolved to, `0x101010` before the first apply.
pub fn jfn_theme_color_current() -> u32 {
    CURRENT.load(Ordering::Acquire)
}

/// Registered once at boot; fired on every applied change, on the applying
/// thread. A listener must not call back into this module.
pub fn jfn_theme_color_subscribe<F: Fn(u32) + Send + Sync + 'static>(f: F) {
    LISTENERS.lock().push(Box::new(f));
}

struct ThemeColor {
    on_set_titlebar_tint: Option<unsafe extern "C" fn(u32)>,
    on_set_bg_hex: unsafe extern "C" fn(*const c_char),
    video_bg_rgb: u32,
    current_rgb: u32,
    unlocked: bool,
    video_active: bool,
    last_applied: Option<u32>,
}

impl ThemeColor {
    const fn resolved(&self) -> u32 {
        if self.video_active {
            self.video_bg_rgb
        } else {
            self.current_rgb
        }
    }

    fn apply(&mut self) {
        let rgb = self.resolved();
        if self.last_applied == Some(rgb) {
            return;
        }
        self.last_applied = Some(rgb);
        CURRENT.store(rgb, Ordering::Release);
        for f in LISTENERS.lock().iter() {
            f(rgb);
        }
        if let Some(f) = self.on_set_titlebar_tint {
            unsafe { f(rgb) };
        }
        let mut hex = [0u8; 8];
        format_hex_rgb(rgb, &mut hex);
        unsafe { (self.on_set_bg_hex)(hex.as_ptr().cast::<c_char>()) };
    }
}

fn format_hex_rgb(rgb: u32, out: &mut [u8; 8]) {
    out[0] = b'#';
    for i in 0..6 {
        let nibble = ((rgb >> (20 - i * 4)) & 0xF) as u8;
        out[1 + i] = if nibble < 10 {
            b'0' + nibble
        } else {
            b'a' + (nibble - 10)
        };
    }
    out[7] = 0;
}

static INSTANCE: Mutex<Option<ThemeColor>> = Mutex::new(None);

/// Initialise the process-wide theme color singleton. Calling a second time
/// replaces the previous state — the new sink callbacks take effect on the
/// next `apply()`.
///
/// # Safety
/// Callbacks must be valid for the lifetime of the process.
pub unsafe fn jfn_theme_color_init(
    on_set_theme_color: Option<unsafe extern "C" fn(u32)>,
    on_set_bg_hex: Option<unsafe extern "C" fn(*const c_char)>,
) {
    let Some(on_set_bg_hex) = on_set_bg_hex else {
        return;
    };
    let mut tc = ThemeColor {
        on_set_titlebar_tint: on_set_theme_color,
        on_set_bg_hex,
        video_bg_rgb: DEFAULT_BG_RGB,
        current_rgb: DEFAULT_BG_RGB,
        unlocked: false,
        video_active: false,
        last_applied: None,
    };
    tc.apply();
    *INSTANCE.lock() = Some(tc);
}

pub fn jfn_theme_color_set_video_bg(rgb: u32) {
    let mut g = INSTANCE.lock();
    if let Some(t) = g.as_mut() {
        t.video_bg_rgb = rgb;
        if t.video_active && t.unlocked {
            t.apply();
        }
    }
}

pub fn jfn_theme_color_on_color(rgb: u32) {
    let mut g = INSTANCE.lock();
    if let Some(t) = g.as_mut() {
        t.current_rgb = rgb;
        if t.unlocked {
            t.apply();
        }
    }
}

pub fn jfn_theme_color_on_connect_dismissed() {
    let mut g = INSTANCE.lock();
    if let Some(t) = g.as_mut() {
        t.unlocked = true;
        t.apply();
    }
}

pub fn jfn_theme_color_set_video_mode(active: bool) {
    let mut g = INSTANCE.lock();
    if let Some(t) = g.as_mut() {
        if t.video_active == active {
            return;
        }
        t.video_active = active;
        if t.unlocked {
            t.apply();
        }
    }
}

pub fn jfn_theme_color_shutdown() {
    *INSTANCE.lock() = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_format() {
        let mut buf = [0u8; 8];
        format_hex_rgb(0x0010_1010, &mut buf);
        assert_eq!(&buf[..7], b"#101010");
        format_hex_rgb(0x00ab_cdef, &mut buf);
        assert_eq!(&buf[..7], b"#abcdef");
        format_hex_rgb(0x0000_0000, &mut buf);
        assert_eq!(&buf[..7], b"#000000");
    }
}
