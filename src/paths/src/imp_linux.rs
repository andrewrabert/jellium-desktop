use super::{APP_DIR_NAME, NoDirectory};
use std::path::PathBuf;

pub fn config_base() -> Result<PathBuf, NoDirectory> {
    dirs::config_dir().ok_or(NoDirectory)
}

pub fn cache_base() -> Result<PathBuf, NoDirectory> {
    dirs::cache_dir().ok_or(NoDirectory)
}

pub fn log_dir_path() -> Result<PathBuf, NoDirectory> {
    Ok(dirs::state_dir().ok_or(NoDirectory)?.join(APP_DIR_NAME))
}
