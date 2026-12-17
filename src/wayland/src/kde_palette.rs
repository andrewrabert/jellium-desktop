//! KDE/KWin per-window titlebar color support.

use parking_lot::Mutex;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use wayland_protocols_plasma::server_decoration_palette::client::org_kde_kwin_server_decoration_palette::OrgKdeKwinServerDecorationPalette;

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
}

impl Palette {
    pub(crate) const fn new() -> Self {
        Self {
            state: Mutex::new(None),
        }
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

pub fn init(rt: &crate::runtime::WlRuntime) -> Result<(), PaletteError> {
    let colors_dir = make_colors_dir()?;
    *rt.palette().state.lock() = Some(PaletteState {
        colors_dir,
        current_path: None,
    });
    Ok(())
}

pub fn set_color(
    rt: &crate::runtime::WlRuntime,
    titlebar: &OrgKdeKwinServerDecorationPalette,
    color: jfn_color::Rgb,
) -> Result<(), PaletteError> {
    let [_, r, g, b] = color.packed().to_be_bytes();

    let mut guard = rt.palette().state.lock();
    let state = guard.as_mut().ok_or(PaletteError::Uninitialized)?;

    let path = state
        .colors_dir
        .join(format!("JelliumDesktop-{:06x}.colors", color.packed()));
    if state.current_path.as_ref() == Some(&path) {
        return Ok(());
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
    titlebar.set_palette(name);
    Ok(())
}

pub fn post_window_cleanup(rt: &crate::runtime::WlRuntime) -> Result<(), PaletteError> {
    rt.palette()
        .state
        .lock()
        .as_mut()
        .map_or(Ok(()), PaletteState::remove_current)
}
