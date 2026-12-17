use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// The checkout this xtask was built from.
pub fn repo_root() -> Result<&'static Path> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    // src/xtask → src → repo_root.
    manifest
        .ancestors()
        .nth(2)
        .with_context(|| format!("no repository above {}", manifest.display()))
}

pub fn cef_cache_dir() -> Result<PathBuf> {
    Ok(repo_root()?.join(".cache").join("cef"))
}

pub fn mpv_source_dir() -> Result<PathBuf> {
    Ok(repo_root()?.join("third_party").join("mpv"))
}
