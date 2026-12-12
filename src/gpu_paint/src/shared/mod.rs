//! Importing shared-texture frames. Each platform has one backend, which opens
//! a device that can take the producer's buffers and turns a frame into a
//! `wgpu::Texture`.

#[cfg(target_os = "linux")]
#[path = "vulkan.rs"]
mod backend;

#[cfg(windows)]
#[path = "dx12.rs"]
mod backend;

#[cfg(target_os = "macos")]
#[path = "metal.rs"]
mod backend;

#[cfg(windows)]
pub(crate) use backend::adapter_luid;
pub(crate) use backend::{Importer, acquire_barrier, open_device};
#[cfg(target_os = "linux")]
pub(crate) use backend::{RenderNode, adapter_matches};

/// A shared-texture import that did not work.
///
/// Deliberately not a [`crate::SurfaceLost`]: a shared frame has no CPU pixels,
/// so there is nothing to fall back to. The frame is logged and dropped and the
/// surface stays usable, which is why this never reaches a caller.
#[derive(Debug, thiserror::Error)]
#[error("shared-texture import failed: {0}")]
pub(crate) struct ImportFailed(pub(crate) &'static str);

/// Turns a producer's frame into a texture. Each backend's importer implements
/// it, whether or not it keeps state across frames.
pub(crate) trait Import {
    fn import(
        &mut self,
        device: &wgpu::Device,
        frame: &crate::SharedTexture,
    ) -> Result<Imported, ImportFailed>;
}

/// One imported frame, ready to sample.
pub(crate) struct Imported {
    pub(crate) texture: wgpu::Texture,
    /// The raw image handle [`acquire_barrier`] needs, where the platform has
    /// a queue-family transfer to do. `None` where it does not.
    pub(crate) acquire: Option<u64>,
    /// `texture` is the importer's cached wrapper from an earlier frame, so
    /// anything the painter built over it (its bind group) is reusable too.
    pub(crate) reused: bool,
}

/// A device opened for painting, and whether it can import at all. That is the
/// consumer half of the shared-texture question; the other half is whether this
/// is the adapter the shared buffers are allocated on.
pub(crate) struct Opened {
    pub(crate) device: wgpu::Device,
    pub(crate) queue: wgpu::Queue,
    pub(crate) import_capable: bool,
}
