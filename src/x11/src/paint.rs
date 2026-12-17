//! The X11 paint tier: how overlay frames reach their windows.

use jfn_gpu_paint::Surfaces;

use crate::paint_override::X11PaintOverride;
use crate::x11_state::AlreadyInitialized;

#[derive(Debug, thiserror::Error)]
pub enum PaintTierError {
    #[error("dmabuf probe: {0}")]
    Probe(String),
    #[error("--platform-paint=dmabuf is not available on this display")]
    DmabufUnavailable,
    #[error("paint tier: {0}")]
    Stored(#[from] AlreadyInitialized),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaintTier {
    Dmabuf,
    Gpu,
    Shm,
}

impl PaintTier {
    /// The tier the display supports, or the one `--platform-paint` requests.
    ///
    /// Probes the EGL of the X display `DISPLAY` names, so it runs while that
    /// is still the real server.
    pub fn resolve(
        gpu: &Surfaces,
        requested: Option<X11PaintOverride>,
    ) -> Result<Self, PaintTierError> {
        let tier = match requested {
            Some(X11PaintOverride::Shm) => Self::Shm,
            // `can_import_shared` covers only our device; CEF's producer is
            // broken on NVIDIA proprietary X11.
            None | Some(X11PaintOverride::Dmabuf)
                if gpu.can_import_shared() && cef_dmabuf_producer_ok()? =>
            {
                Self::Dmabuf
            }
            Some(X11PaintOverride::Dmabuf) => return Err(PaintTierError::DmabufUnavailable),
            Some(X11PaintOverride::Gpu) | None => Self::Gpu,
        };
        match tier {
            Self::Dmabuf => tracing::info!("paint: dmabuf import"),
            Self::Gpu => tracing::info!("paint: GPU pixel-upload"),
            Self::Shm => tracing::info!("paint: using SHM"),
        }
        Ok(tier)
    }
}

fn cef_dmabuf_producer_ok() -> Result<bool, PaintTierError> {
    unsafe { jfn_linux_util::dmabuf_probe::jfn_wl_dmabuf_probe("x11", std::ptr::null_mut()) }
        .map_err(PaintTierError::Probe)
}
