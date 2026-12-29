//! KDE/KWin per-window titlebar color support.
//!
//! Writing and removing the `.colors` scheme files happens off the Wayland
//! client thread via `tokio::task::spawn_blocking`, then the resulting path is
//! sent back to `wl-client` to issue `org_kde_kwin_server_decoration_palette.set_palette`.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use tokio::sync::{Notify, watch};

use jfn_color::Rgb;
use jfn_platform_abi::PlatformError;

use crate::runtime::WlRuntime;

const COLOR_SCHEME_TEMPLATE: &str = include_str!("kde_palette_template.ini");

#[derive(Debug, thiserror::Error)]
pub enum PaletteError {
    #[error("XDG_RUNTIME_DIR is not set, so the color scheme has no directory")]
    RuntimeDirUnset,
    #[error("color scheme {}: {source}", .path.display())]
    File {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("color scheme path {} is not UTF-8", .0.display())]
    PathEncoding(PathBuf),
    #[error("a titlebar color was asked for before the color scheme directory exists")]
    Uninitialized,
}

struct PaletteState {
    colors_dir: PathBuf,
    current_path: Option<PathBuf>,
}

impl PaletteState {
    fn remove_current(&mut self) -> Result<(), PaletteError> {
        let Some(path) = self.current_path.take() else {
            return Ok(());
        };
        match fs::remove_file(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            removed => removed.map_err(|source| PaletteError::File { path, source }),
        }
    }
}

pub struct Palette {
    state: Mutex<Option<PaletteState>>,
    stop: Notify,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Palette {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(None),
            stop: Notify::new(),
            task: Mutex::new(None),
        }
    }

    fn is_initialized(&self) -> bool {
        self.state.lock().is_some()
    }
}

fn write_color_scheme(r: u8, g: u8, b: u8, path: &Path) -> io::Result<()> {
    let bg = format!("{r},{g},{b}");

    // BT.709 luminance — choose readable foreground.
    let lum = 0.0722f64.mul_add(
        f64::from(b) / 255.0,
        0.7152f64.mul_add(f64::from(g) / 255.0, 0.2126 * (f64::from(r) / 255.0)),
    );
    let active_fg = if lum < 0.5 { "252,252,252" } else { "35,38,41" };
    let inactive_fg = if lum < 0.5 { "126,126,126" } else { "35,38,41" };

    let content = COLOR_SCHEME_TEMPLATE
        .replace("%HEADER_BG%", &bg)
        .replace("%INACTIVE_BG%", &bg)
        .replace("%ACTIVE_FG%", active_fg)
        .replace("%INACTIVE_FG%", inactive_fg);

    fs::write(path, content)
}

fn make_colors_dir() -> Result<PathBuf, PaletteError> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|dir| !dir.is_empty())
        .ok_or(PaletteError::RuntimeDirUnset)?;
    let dir = PathBuf::from(runtime).join("jellium-desktop");
    let made = fs::create_dir_all(&dir)
        .and_then(|()| fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)));
    match made {
        Ok(()) => Ok(dir),
        Err(source) => Err(PaletteError::File { path: dir, source }),
    }
}

pub fn init(rt: &WlRuntime) -> Result<(), PaletteError> {
    let colors_dir = make_colors_dir()?;
    *rt.palette().state.lock() = Some(PaletteState {
        colors_dir,
        current_path: None,
    });
    Ok(())
}

/// Writes a `.colors` file for `color` and removes the previous one. Returns
/// `Ok(None)` when the color matches the scheme already on disk.
fn write_color(rt: &WlRuntime, color: Rgb) -> Result<Option<String>, PaletteError> {
    let [_, r, g, b] = color.packed().to_be_bytes();

    let mut guard = rt.palette().state.lock();
    let state = guard.as_mut().ok_or(PaletteError::Uninitialized)?;

    let path = state
        .colors_dir
        .join(format!("JelliumDesktop-{:06x}.colors", color.packed()));
    if state.current_path.as_ref() == Some(&path) {
        return Ok(None);
    }
    let Some(name) = path.to_str().map(str::to_owned) else {
        return Err(PaletteError::PathEncoding(path));
    };

    if let Err(source) = write_color_scheme(r, g, b, &path) {
        return Err(PaletteError::File { path, source });
    }
    state.remove_current()?;
    state.current_path = Some(path);
    drop(guard);
    Ok(Some(name))
}

/// Follows `theme_color` on `handle`, writing `.colors` files via
/// `spawn_blocking` and sending each path to `wl-client`. No-op when the
/// compositor did not advertise the KDE palette manager.
pub fn follow(
    rt: &'static WlRuntime,
    handle: &tokio::runtime::Handle,
    mut theme_color: watch::Receiver<Rgb>,
) {
    if !rt.palette().is_initialized() {
        return;
    }
    let task = handle.spawn(async move {
        let shutdown = rt.playback().shutdown().clone();
        loop {
            tokio::select! {
                biased;
                () = rt.palette().stop.notified() => return,
                changed = theme_color.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
            let color = *theme_color.borrow_and_update();
            match tokio::task::spawn_blocking(move || write_color(rt, color)).await {
                Ok(Ok(Some(name))) => rt.client().set_titlebar_palette(name),
                Ok(Ok(None)) => {}
                Ok(Err(error)) => {
                    shutdown.fail(PlatformError::new("KDE titlebar palette", error));
                    return;
                }
                Err(error) => {
                    shutdown.fail(PlatformError::new("KDE titlebar palette", error));
                    return;
                }
            }
        }
    });
    let previous = rt.palette().task.lock().replace(task);
    if let Some(previous) = previous {
        previous.abort();
    }
}

/// Stops the palette writer task and waits for any in-flight file write to
/// complete before `post_window_cleanup` removes the scheme file.
pub async fn stop(rt: &WlRuntime) {
    rt.palette().stop.notify_one();
    let task = rt.palette().task.lock().take();
    if let Some(task) = task {
        let _ = task.await;
    }
}

pub fn post_window_cleanup(rt: &WlRuntime) -> Result<(), PaletteError> {
    rt.palette()
        .state
        .lock()
        .as_mut()
        .map_or(Ok(()), PaletteState::remove_current)
}
