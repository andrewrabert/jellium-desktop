use super::{APP_DIR_NAME, NoDirectory};
use std::path::PathBuf;

pub fn config_base() -> Result<PathBuf, NoDirectory> {
    dirs::config_dir().ok_or(NoDirectory)
}

pub fn cache_base() -> Result<PathBuf, NoDirectory> {
    dirs::data_local_dir().ok_or(NoDirectory)
}

pub fn log_dir_path() -> Result<PathBuf, NoDirectory> {
    Ok(cache_base()?.join(APP_DIR_NAME).join("Logs"))
}
