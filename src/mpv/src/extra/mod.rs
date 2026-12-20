mod dv_detect;
mod hdr_hint;
mod mono_upmix;

use crate::handle::{ClientError, Handle};

pub fn spawn(handle: &Handle) -> Result<(), ClientError> {
    mono_upmix::run(handle.weak_client("mono_upmix")?);

    if cfg!(target_os = "macos") {
        hdr_hint::run(handle.weak_client("hdr_hint")?);
    }

    if cfg!(target_os = "windows") {
        dv_detect::run(handle.weak_client("dv_detect")?);
    }

    Ok(())
}
