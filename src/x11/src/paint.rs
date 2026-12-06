//! Resolved X11 paint tier (dmabuf → gpu → shm).
//!
//! [`resolve_and_store`] probes the X display's EGL, so it must run before
//! [`crate::mpv_proxy::start`] repoints `DISPLAY`: the probe has to reach the
//! real server, not the proxy. The result is stashed in [`RESOLVED`] and read
//! by the platform from then on.

use std::sync::OnceLock;

use jfn_gpu_paint::Surfaces;

use crate::paint_override::X11PaintOverride;

/// The paint tier, resolved once at startup by [`resolve_and_store`].
static RESOLVED: OnceLock<PaintTier> = OnceLock::new();

/// The app's compositor tier, resolved down the dmabuf → gpu → shm chain.
pub(crate) struct PaintTier {
    /// Whether CEF should produce shared textures: both halves of the question
    /// answered yes.
    pub use_dmabuf: bool,
}

impl PaintTier {
    /// The SHM tier: software presents only.
    const SHM: Self = Self { use_dmabuf: false };

    /// Resolves the paint tier. `--platform-paint` picks the entry tier, and an
    /// unusable tier degrades to the next: dmabuf → gpu → shm.
    fn resolve(gpu: &Surfaces) -> Self {
        use X11PaintOverride as Req;
        let requested = crate::paint_override::paint_override();
        let want_gpu = !matches!(requested, Some(Req::Shm));
        let want_dmabuf = matches!(requested, None | Some(Req::Dmabuf));

        let (tier, resolved) = if want_gpu {
            // `can_import_shared` covers only our device; CEF's producer is
            // broken on NVIDIA proprietary X11.
            let use_dmabuf = want_dmabuf && gpu.can_import_shared() && cef_dmabuf_producer_ok();
            if use_dmabuf {
                tracing::info!("paint: dmabuf import");
            } else {
                tracing::info!("paint: GPU pixel-upload");
            }
            let entry = if use_dmabuf { Req::Dmabuf } else { Req::Gpu };
            (Self { use_dmabuf }, entry)
        } else {
            tracing::info!("paint: using SHM");
            (Self::SHM, Req::Shm)
        };

        if let Some(req) = requested
            && req != resolved
        {
            tracing::warn!(
                "--platform-paint={} unavailable; using {}",
                paint_name(req),
                paint_name(resolved)
            );
        }
        tier
    }
}

/// Resolve the paint tier and store it. Must run before the mpv proxy repoints
/// `DISPLAY` — see module docs. Idempotent.
pub(crate) fn resolve_and_store(gpu: &Surfaces) {
    let _ = RESOLVED.set(PaintTier::resolve(gpu));
}

/// The resolved paint tier, set once and never replaced.
pub(crate) fn resolved() -> Option<&'static PaintTier> {
    RESOLVED.get()
}

/// Whether the paint tier has been resolved. Used as an ordering tripwire.
pub(crate) fn is_resolved() -> bool {
    RESOLVED.get().is_some()
}

fn paint_name(mode: X11PaintOverride) -> &'static str {
    match mode {
        X11PaintOverride::Dmabuf => "dmabuf",
        X11PaintOverride::Gpu => "gpu",
        X11PaintOverride::Shm => "shm",
    }
}

fn cef_dmabuf_producer_ok() -> bool {
    unsafe {
        jfn_linux_util::dmabuf_probe::jfn_wl_dmabuf_probe(c"x11".as_ptr(), std::ptr::null_mut())
    }
}
