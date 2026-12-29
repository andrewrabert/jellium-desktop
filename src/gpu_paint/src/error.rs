use crate::FrameSize;
use thiserror::Error;

/// The surface can no longer present, so its owner must drop it.
///
/// The cause is private; `Display` prints it. A failure after which the
/// surface still works is another arm of [`crate::PresentFailed`].
#[derive(Debug, Error)]
#[error("{0}")]
pub struct SurfaceLost(Kind);

#[derive(Debug, Error)]
pub enum Kind {
    #[error("no usable adapter available")]
    NoAdapter,
    #[cfg(target_os = "linux")]
    #[error("the X display's render node: {0}")]
    RenderNode(String),
    #[cfg(target_os = "linux")]
    #[error("{query}: {source}")]
    DeviceQuery {
        query: &'static str,
        source: ash::vk::Result,
    },
    #[cfg(target_os = "linux")]
    #[error("device open failed: {0}")]
    DeviceOpen(#[from] wgpu_hal::DeviceError),
    #[cfg(windows)]
    #[error("adapter description: {0}")]
    AdapterDescription(#[from] windows::core::Error),
    #[error("device request failed: {0}")]
    DeviceRequest(#[from] wgpu::RequestDeviceError),
    #[error("shared-frame device wait failed: {0}")]
    DevicePoll(#[from] wgpu::PollError),
    #[error("surface creation failed: {0}")]
    SurfaceCreate(#[from] wgpu::CreateSurfaceError),
    #[error("adapter does not support requested surface")]
    SurfaceUnsupported,
    #[error("swapchain acquire failed: {0}")]
    Acquire(&'static str),
    #[error("invalid frame dimensions: {}x{}", .0.w, .0.h)]
    BadDimensions(FrameSize),
    #[error(
        "frame buffer does not cover {}x{} at stride {stride}: {len} bytes",
        .size.w, .size.h
    )]
    BadPixelBuffer {
        size: FrameSize,
        stride: u32,
        len: usize,
    },
}

#[derive(Debug, Error)]
pub enum DeviceFailure {
    #[error("device lost ({reason:?}): {message}")]
    Lost {
        reason: wgpu::DeviceLostReason,
        message: String,
    },
    #[error("{0}")]
    Uncaptured(#[from] wgpu::Error),
}

impl<E: Into<Kind>> From<E> for SurfaceLost {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}
