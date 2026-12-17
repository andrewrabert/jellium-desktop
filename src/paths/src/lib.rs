//! Per-user filesystem locations.
//!
//! - Linux: XDG Base Directory (config/cache/state).
//! - macOS: `~/.config` for config (matches existing installs), `~/Library`
//!   for cache/logs.
//! - Windows: `%APPDATA%` for config, `%LOCALAPPDATA%` for cache/logs.
//!
//! Each directory getter creates the directory (and parents) if missing
//! before returning.

use parking_lot::{Mutex, MutexGuard};
use std::fs;
use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};

const APP_DIR_NAME: &str = "jellium-desktop";
const LOG_FILE_NAME: &str = "jellium-desktop.log";

struct Overrides {
    config_dir: Option<PathBuf>,
    cache_dir: Option<PathBuf>,
}

static OVERRIDES: Mutex<Overrides> = Mutex::new(Overrides {
    config_dir: None,
    cache_dir: None,
});

fn overrides() -> MutexGuard<'static, Overrides> {
    OVERRIDES.lock()
}

pub fn set_config_dir_override(path: PathBuf) {
    overrides().config_dir = Some(path);
}

pub fn set_cache_dir_override(path: PathBuf) {
    overrides().cache_dir = Some(path);
}

struct NoDirectory;

impl From<NoDirectory> for io::Error {
    fn from(_: NoDirectory) -> Self {
        Self::new(
            io::ErrorKind::NotFound,
            "the user has no home directory to keep files in",
        )
    }
}

fn ensure(path: PathBuf) -> io::Result<PathBuf> {
    fs::create_dir_all(&path)
        .map_err(|e| io::Error::new(e.kind(), format!("create {}: {e}", path.display())))?;
    Ok(path)
}

/// # Errors
/// Fails when the temporary file cannot be created, written, synced or
/// renamed over `path`.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

/// `Ok(false)` means another process won the race and created `path` first.
///
/// # Errors
/// Fails when the temporary file cannot be created, written or synced, or
/// the rename fails for any reason other than `path` already existing.
pub fn write_atomic_noclobber(path: &Path, bytes: &[u8]) -> io::Result<bool> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    match tmp.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(err.error),
    }
}

/// # Errors
/// Fails when the user has no home directory or the directory cannot be
/// created.
pub fn config_dir() -> io::Result<PathBuf> {
    let overridden = overrides().config_dir.clone();
    if let Some(path) = overridden {
        return ensure(path);
    }
    ensure(imp::config_base()?.join(APP_DIR_NAME))
}

/// # Errors
/// Fails when the user has no home directory or the directory cannot be
/// created.
pub fn cache_dir() -> io::Result<PathBuf> {
    let overridden = overrides().cache_dir.clone();
    if let Some(path) = overridden {
        return ensure(path);
    }
    ensure(imp::cache_base()?.join(APP_DIR_NAME))
}

/// # Errors
/// Fails when the user has no home directory or the directory cannot be
/// created.
pub fn log_dir() -> io::Result<PathBuf> {
    ensure(imp::log_dir_path()?)
}

/// # Errors
/// Fails when [`config_dir`] fails or the directory cannot be created.
pub fn mpv_home() -> io::Result<PathBuf> {
    ensure(config_dir()?.join("mpv"))
}

/// # Errors
/// Fails when the directory `XDG_RUNTIME_DIR` names cannot be created, or it
/// is unset and the `/tmp` directory that stands in for it cannot be created
/// or is not a private directory owned by this user.
#[cfg(unix)]
pub fn runtime_dir() -> io::Result<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return ensure(PathBuf::from(dir));
    }
    private_dir(PathBuf::from(format!(
        "/tmp/{APP_DIR_NAME}-{}",
        nix::unistd::getuid()
    )))
}

/// `/tmp` is world-writable and the name is predictable, so a squatter can
/// pre-create the directory and then own every socket placed inside it.
/// Accept the path only if we just created it 0700, or it is still a real
/// directory owned by us that nobody else can reach into.
#[cfg(unix)]
fn private_dir(path: PathBuf) -> io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    match fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => return Ok(path),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = fs::symlink_metadata(&path)?;
    if !meta.is_dir() || meta.uid() != nix::unistd::getuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not a private directory we own", path.display()),
        ));
    }
    Ok(path)
}

/// # Errors
/// On Unix, fails when [`runtime_dir`] fails.
pub fn instance_listener_path(id: impl std::fmt::Display) -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        Ok(runtime_dir()?.join(format!("{APP_DIR_NAME}-{id}")))
    }
    #[cfg(windows)]
    {
        Ok(PathBuf::from(format!(r"\\.\pipe\{APP_DIR_NAME}-{id}")))
    }
}

/// # Errors
/// Fails when [`log_dir`] fails.
pub fn log_path() -> io::Result<PathBuf> {
    Ok(log_dir()?.join(LOG_FILE_NAME))
}

const DEFAULT_LOG_TO_FILE: bool = cfg!(not(target_os = "linux"));

/// Where logs go when no log file was requested explicitly. Linux: `None` —
/// stderr/journalctl is the norm. macOS/Windows: GUI processes have no
/// user-visible stderr, so default to the platform log file.
///
/// # Errors
/// Fails when [`log_path`] fails.
pub fn default_log_file() -> io::Result<Option<PathBuf>> {
    DEFAULT_LOG_TO_FILE.then(log_path).transpose()
}

#[cfg_attr(target_os = "linux", path = "imp_linux.rs")]
#[cfg_attr(target_os = "macos", path = "imp_macos.rs")]
#[cfg_attr(windows, path = "imp_windows.rs")]
mod imp;
