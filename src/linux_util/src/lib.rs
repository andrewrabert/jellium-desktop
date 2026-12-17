//! Linux-only platform helpers shared by the X11 and Wayland backends.
//!
//! The whole crate is `#![cfg(target_os = "linux")]`, so it's an empty rlib
//! elsewhere and the workspace builds uniformly on every platform.

#![cfg(target_os = "linux")]

pub mod cli;
pub mod cursor;
pub mod dbus;
pub mod dmabuf_probe;
pub mod egl;
mod idle_inhibit;
pub mod input;
mod keysym;
pub mod menu;
pub mod mesa;
pub mod mpris;
pub mod open_url;
pub mod xkb;

use std::os::unix::ffi::OsStrExt as _;

use jfn_platform_abi::{CefPaths, WindowDecorations};

/// # Errors
/// Fails when the executable path cannot be resolved or names no directory.
pub fn cef_paths() -> std::io::Result<CefPaths> {
    let exe = std::fs::canonicalize("/proc/self/exe")?;
    let res_dir = match option_env!("CEF_RESOURCES_DIR") {
        Some(dir) => std::path::PathBuf::from(dir),
        None => exe
            .parent()
            .ok_or_else(|| std::io::Error::other(format!("{} is in no directory", exe.display())))?
            .to_path_buf(),
    };
    Ok(CefPaths {
        browser_subprocess_path: Some(exe),
        locales_dir_path: Some(res_dir.join("locales")),
        resources_dir_path: Some(res_dir),
        ..Default::default()
    })
}

/// Default *preference*: KDE draws its own server-side decorations and lets
/// us tint them via the palette protocol; elsewhere we draw our own
/// client-side titlebar.
///
/// Whether server-side decorations are available at all
/// is decided per-backend (Wayland probes the compositor's protocols), not
/// here.
#[must_use]
pub fn default_window_decorations() -> WindowDecorations {
    let kde = std::env::var_os("XDG_CURRENT_DESKTOP").is_some_and(|v| {
        v.as_bytes()
            .split(|b| *b == b':')
            .any(|s| s.eq_ignore_ascii_case(b"KDE"))
    });
    if kde {
        WindowDecorations::ServerThemed
    } else {
        WindowDecorations::Csd
    }
}
