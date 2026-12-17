use super::{APP_DIR_NAME, NoDirectory};
use std::path::PathBuf;

fn home() -> Result<PathBuf, NoDirectory> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .ok_or(NoDirectory)
}

pub(super) fn config_base() -> Result<PathBuf, NoDirectory> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|config| !config.is_empty())
        .map_or_else(
            || Ok(home()?.join(".config")),
            |config| Ok(PathBuf::from(config)),
        )
}

pub(super) fn cache_base() -> Result<PathBuf, NoDirectory> {
    Ok(home()?.join("Library/Caches"))
}

pub(super) fn log_dir_path() -> Result<PathBuf, NoDirectory> {
    Ok(home()?.join("Library/Logs").join(APP_DIR_NAME))
}
