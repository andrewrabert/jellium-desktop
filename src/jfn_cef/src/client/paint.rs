use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::Inner;
use super::accel::UnusableFrame;
use crate::paint_scheduler::Verdict;
use jfn_platform_abi::PlatformError;
use jfn_platform_abi::{PaintFrame, PhysicalSize, Superseded};

impl Inner {
    pub(crate) fn view_size(&self) -> (i32, i32) {
        (
            self.width.load(Ordering::Acquire),
            self.height.load(Ordering::Acquire),
        )
    }

    /// The scale and logical view size CEF's `GetScreenInfo` answers with, or
    /// `None` before a size has been applied.
    pub(crate) fn screen_info_values(&self) -> Option<(jfn_platform_abi::Scale, i32, i32)> {
        let scale = (*self.scale.lock())?;
        Some((
            scale,
            self.width.load(Ordering::Acquire),
            self.height.load(Ordering::Acquire),
        ))
    }

    pub(crate) fn on_paint(
        self: &Arc<Self>,
        is_popup: bool,
        dirty: &[jfn_platform_abi::JfnRect],
        buffer: *const u8,
        w: i32,
        h: i32,
    ) {
        if buffer.is_null() {
            self.surface()
                .platform()
                .failed(PlatformError::new("browser paint", UnusableFrame::NoPixels));
            return;
        }
        let len = usize::try_from(w)
            .ok()
            .and_then(|w| w.checked_mul(usize::try_from(h).ok()?))
            .and_then(|pixels| pixels.checked_mul(4))
            .filter(|len| *len > 0);
        let Some(len) = len else {
            self.surface().platform().failed(PlatformError::new(
                "browser paint",
                UnusableFrame::Size { w, h },
            ));
            return;
        };
        let pixels = unsafe { std::slice::from_raw_parts(buffer, len) };
        let size = PhysicalSize { w, h };
        if is_popup {
            if !matches!(self.dropdown(), jfn_platform_abi::MenuDelivery::Composited) {
                return;
            }
            let (popup_width, popup_height) = self.popup_rect();
            let frame = PaintFrame::software(self.frame_source(), size, pixels, &[]);
            let _: Superseded = match self
                .surface()
                .popup_present(frame, popup_width, popup_height)
            {
                Ok(_presented) => return,
                Err(frame) => frame.supersede(),
            };
            return;
        }
        let navigation = self.witness_navigation();
        let frame = PaintFrame::software(self.frame_source(), size, pixels, dirty);
        let _: Superseded = match self.paint_scheduler.verdict(self) {
            Verdict::Supersede => frame.supersede(),
            Verdict::Present => match self.surface().present(frame) {
                Ok(presented) => {
                    if let Some(navigation) = navigation {
                        self.report_presented(navigation, presented);
                    }
                    return;
                }
                Err(frame) => frame.supersede(),
            },
        };
    }

    pub(crate) fn on_accelerated_paint(
        self: &Arc<Self>,
        is_popup: bool,
        info: &cef::AcceleratedPaintInfo,
    ) {
        if is_popup {
            if !matches!(self.dropdown(), jfn_platform_abi::MenuDelivery::Composited) {
                return;
            }
            let (popup_width, popup_height) = self.popup_rect();
            // Acquire last: this dups a fd per plane, and every gate above drops
            // frames.
            let texture = match super::accel::acquire(info) {
                Ok(texture) => texture,
                Err(e) => {
                    self.surface()
                        .platform()
                        .failed(PlatformError::new("browser accelerated paint", e));
                    return;
                }
            };
            let frame = PaintFrame::accelerated(self.frame_source(), texture);
            let _: Superseded = match self
                .surface()
                .popup_present(frame, popup_width, popup_height)
            {
                Ok(_presented) => return,
                Err(frame) => frame.supersede(),
            };
            return;
        }
        // Acquire last: this dups a fd per plane, and every gate above drops
        // frames.
        let texture = match super::accel::acquire(info) {
            Ok(texture) => texture,
            Err(e) => {
                self.surface()
                    .platform()
                    .failed(PlatformError::new("browser accelerated paint", e));
                return;
            }
        };
        let navigation = self.witness_navigation();
        let frame = PaintFrame::accelerated(self.frame_source(), texture);
        let _: Superseded = match self.paint_scheduler.verdict(self) {
            Verdict::Supersede => frame.supersede(),
            Verdict::Present => match self.surface().present(frame) {
                Ok(presented) => {
                    if let Some(navigation) = navigation {
                        self.report_presented(navigation, presented);
                    }
                    return;
                }
                Err(frame) => frame.supersede(),
            },
        };
    }
}
