//! The CEF ABI boundary for accelerated-paint frames.
//!
//! CEF releases the resources backing a frame to its internal pool when the
//! paint callback returns, so anything that outlives the callback — X11 and
//! Wayland both hand the frame to an actor thread — must be acquired before
//! then. This module is the one place that acquisition happens; downstream the
//! frame is an owned [`SharedTexture`] and everything is safe code.

use cef::AcceleratedPaintInfo;

use jfn_gpu_paint::{FrameSize, SharedTexture};

#[derive(Debug, thiserror::Error)]
pub enum UnusableFrame {
    #[error("CEF painted a frame of {w}x{h}")]
    Size { w: i32, h: i32 },
    #[error("CEF painted a frame without pixels")]
    NoPixels,
    #[cfg(target_os = "linux")]
    #[error("CEF painted a frame in pixel format {0:?}")]
    Format(cef::sys::cef_color_type_t),
    #[cfg(target_os = "linux")]
    #[error("CEF painted a frame of {0} planes")]
    Planes(i32),
    #[cfg(target_os = "linux")]
    #[error("duplicating a frame's plane: {0}")]
    Duplicate(#[from] nix::Error),
}

/// Take ownership of one accelerated-paint frame.
///
/// Call this only once the frame is going to be presented — it costs a `dup`
/// per plane on Linux, and the callers ahead of it drop frames.
#[cfg(target_os = "linux")]
pub fn acquire(info: &AcceleratedPaintInfo) -> Result<SharedTexture, UnusableFrame> {
    use std::os::fd::BorrowedFd;

    use jfn_gpu_paint::{DmabufFormat, DmabufPlane};

    let format = match info.format.into() {
        cef::sys::cef_color_type_t::CEF_COLOR_TYPE_BGRA_8888 => DmabufFormat::Bgra8,
        cef::sys::cef_color_type_t::CEF_COLOR_TYPE_RGBA_8888 => DmabufFormat::Rgba8,
        other => return Err(UnusableFrame::Format(other)),
    };
    let coded = FrameSize {
        w: info.extra.coded_size.width,
        h: info.extra.coded_size.height,
    };
    if coded.w <= 0 || coded.h <= 0 {
        return Err(UnusableFrame::Size {
            w: coded.w,
            h: coded.h,
        });
    }
    // Include every memory plane the modifier uses; DCC/CCS modifiers add an
    // auxiliary plane beyond the color plane.
    let frame_planes = usize::try_from(info.plane_count)
        .ok()
        .filter(|count| *count > 0)
        .and_then(|count| info.planes.get(..count))
        .ok_or(UnusableFrame::Planes(info.plane_count))?;
    let mut planes = Vec::with_capacity(frame_planes.len());
    for p in frame_planes {
        // SAFETY: `p.fd` is a live dmabuf fd for the duration of this
        // callback; CEF reclaims it when we return, which is why we dup.
        let borrowed = unsafe { BorrowedFd::borrow_raw(p.fd) };
        planes.push(DmabufPlane {
            fd: nix::unistd::dup(borrowed)?,
            offset: p.offset,
            stride: p.stride,
        });
    }
    Ok(SharedTexture::new(
        coded,
        FrameSize {
            w: info.extra.visible_rect.width.max(0),
            h: info.extra.visible_rect.height.max(0),
        },
        format,
        info.modifier,
        planes,
    ))
}

/// The compositor opens the shared handle inline, within this callback, so
/// there is nothing to acquire.
#[cfg(windows)]
pub(crate) fn acquire(info: &AcceleratedPaintInfo) -> Result<SharedTexture, UnusableFrame> {
    if info.shared_texture_handle.is_null() {
        return Err(UnusableFrame::NoPixels);
    }
    let (coded, visible_rect) = extents(info)?;
    Ok(SharedTexture::new(
        info.shared_texture_handle,
        coded,
        visible_rect,
    ))
}

/// The compositor wraps the `IOSurface` in an `MTLTexture` inline, within this
/// callback, so there is nothing to acquire.
#[cfg(target_os = "macos")]
pub(crate) fn acquire(info: &AcceleratedPaintInfo) -> Result<SharedTexture, UnusableFrame> {
    if info.shared_texture_io_surface.is_null() {
        return Err(UnusableFrame::NoPixels);
    }
    let (coded, visible_rect) = extents(info)?;
    Ok(SharedTexture::new(
        info.shared_texture_io_surface,
        coded,
        visible_rect,
    ))
}

/// The pair CEF states about every frame, on the platforms whose payload does
/// not carry its own size.
#[cfg(not(target_os = "linux"))]
fn extents(info: &AcceleratedPaintInfo) -> Result<(FrameSize, FrameSize), UnusableFrame> {
    let coded = FrameSize {
        w: info.extra.coded_size.width,
        h: info.extra.coded_size.height,
    };
    if coded.w <= 0 || coded.h <= 0 {
        return Err(UnusableFrame::Size {
            w: coded.w,
            h: coded.h,
        });
    }
    let visible_rect = FrameSize {
        w: info.extra.visible_rect.width.max(0),
        h: info.extra.visible_rect.height.max(0),
    };
    Ok((coded, visible_rect))
}
