//! Static-version queries that need a transient mpv handle: create a
//! handle, initialize it, read `mpv-version` and `ffmpeg-version`, tear
//! it down.

use crate::handle::{Handle, ReadError};
use std::io::{self, Write};

const PROPS: &[&str] = &["mpv-version", "ffmpeg-version"];

#[derive(Debug, thiserror::Error)]
pub enum VersionInfoError {
    #[error("mpv version: {0}")]
    Mpv(#[from] ReadError),
    #[error("version output: {0}")]
    Output(#[from] io::Error),
}

/// Spin up a throwaway handle and return `(property_name, value)` pairs
/// for the static-version properties libmpv exposes.
///
/// # Errors
/// Fails when the handle cannot be created or initialized, or when a property
/// cannot be read.
pub fn version_info() -> Result<Vec<(&'static str, String)>, ReadError> {
    let handle = Handle::create()?;
    handle.initialize()?;
    PROPS
        .iter()
        .map(|name| Ok((*name, handle.get_property_string(name)?)))
        .collect()
}

/// Prints each `"<name> <value>\n"` line to stdout.
///
/// # Errors
/// Fails when mpv reports no versions or stdout refuses them.
pub fn jfn_mpv_print_version_info() -> Result<(), VersionInfoError> {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for (name, value) in version_info()? {
        writeln!(out, "{name} {value}")?;
    }
    Ok(out.flush()?)
}
