//! The shell overlay's swapchain, iced engine and renderer.
//!
//! Everything here runs on the render actor's thread, which is the only writer
//! of the swapchain and of the platform layer behind it.

use std::sync::Arc;

use iced_core::renderer::Renderer as _;
use iced_core::{Color, Element, Size};
use iced_runtime::user_interface::{Cache, UserInterface};
use iced_wgpu::graphics::{Antialiasing, Shell, Viewport};
use iced_wgpu::{Engine, Renderer};
use jfn_gpu_paint::{FrameSize, Presented, SurfaceLost, Surfaces, Swapchain, WindowTarget};
use jfn_platform_abi::WindowExtent;

use crate::shell::theme::Theme;

pub struct Painter {
    swapchain: Swapchain,
    renderer: Renderer,
    viewport: Viewport,
    size: FrameSize,
    cache: Cache,
}

struct Waker(Arc<dyn Fn() + Send + Sync>);

impl iced_wgpu::graphics::shell::Notifier for Waker {
    fn tick(&self) {
        (self.0)();
    }

    fn request_redraw(&self) {
        (self.0)();
    }

    fn invalidate_layout(&self) {
        (self.0)();
    }
}

impl Painter {
    /// # Errors
    ///
    /// Returns [`SurfaceLost`] when no swapchain can be created on `target`.
    pub fn new(
        gpu: &Arc<Surfaces>,
        target: WindowTarget,
        extent: WindowExtent,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, SurfaceLost> {
        let size = frame_size(extent);
        let swapchain = gpu.new_swapchain(target, size)?;
        let engine = Engine::new(
            gpu.adapter(),
            gpu.device().clone(),
            gpu.queue().clone(),
            jfn_gpu_paint::FORMAT,
            Some(Antialiasing::MSAAx4),
            Shell::new(Waker(wake)),
        );
        let mut renderer = Renderer::new(
            engine,
            iced_core::renderer::Settings {
                font: crate::shell::theme::FONT,
                ..iced_core::renderer::Settings::default()
            },
        );
        hint_scale(&mut renderer, extent);
        Ok(Self {
            swapchain,
            renderer,
            viewport: viewport(extent),
            size,
            cache: Cache::new(),
        })
    }

    pub fn build<'a, Message: 'a>(
        &mut self,
        view: Element<'a, Message, Theme, Renderer>,
        bounds: Size,
    ) -> UserInterface<'a, Message, Theme, Renderer> {
        UserInterface::build(
            view,
            bounds,
            std::mem::take(&mut self.cache),
            &mut self.renderer,
        )
    }

    pub fn retain<Message>(&mut self, ui: UserInterface<'_, Message, Theme, Renderer>) {
        self.cache = ui.into_cache();
    }

    pub fn sync_swapchain(&mut self) {
        self.swapchain.resize(self.size);
    }

    pub fn resize(&mut self, extent: WindowExtent) {
        self.size = frame_size(extent);
        if !cfg!(windows) {
            self.swapchain.resize(self.size);
        }
        self.viewport = viewport(extent);
        hint_scale(&mut self.renderer, extent);
    }

    pub const fn renderer(&mut self) -> &mut Renderer {
        &mut self.renderer
    }

    pub const fn viewport(&self) -> &Viewport {
        &self.viewport
    }

    /// Acquires one frame with no gate held. A stale or occluded swapchain
    /// hands back the retry it owes instead.
    ///
    /// # Errors
    ///
    /// Returns [`SurfaceLost`] when the swapchain is not valid to acquire from.
    pub fn acquire(&mut self) -> Result<jfn_gpu_paint::Acquired, SurfaceLost> {
        self.swapchain.acquire()
    }

    /// Encodes the renderer's scene into `frame` inside the submit gate and
    /// commits it outside.
    ///
    /// The frame is always cleared fully transparent; opacity is a widget's to
    /// draw.
    pub fn present(&mut self, frame: jfn_gpu_paint::Frame) -> Presented {
        let format = self.swapchain.format();
        let renderer = &mut self.renderer;
        let viewport = &self.viewport;
        frame.present(|view| {
            let _submitted = renderer.present(Some(Color::TRANSPARENT), format, view, viewport);
        })
    }
}

/// The swapchain size an extent names.
#[must_use]
pub const fn frame_size(extent: WindowExtent) -> FrameSize {
    let physical = extent.physical();
    FrameSize {
        w: physical.w,
        h: physical.h,
    }
}

/// The viewport an extent names: its physical size, and the platform's
/// reported scale as iced's window scale, application scale 1.0.
#[must_use]
pub fn viewport(extent: WindowExtent) -> Viewport {
    let size = frame_size(extent);
    Viewport::with_physical_size(
        Size::new(size.w.max(1).cast_unsigned(), size.h.max(1).cast_unsigned()),
        iced_core::renderer::Scale {
            window: extent.scale().as_f32(),
            application: 1.0,
        },
    )
}

/// Text is hinted against the scale it is drawn at, so a scale change
/// re-hints it.
fn hint_scale(renderer: &mut Renderer, extent: WindowExtent) {
    renderer.hint(iced_core::renderer::Scale {
        window: extent.scale().as_f32(),
        application: 1.0,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use jfn_platform_abi::{COVERED_SCALES, ExtentError, LogicalSize, Scale};

    const LOGICAL: LogicalSize = LogicalSize { w: 1280, h: 720 };

    /// One extent per covered scale, each carrying that scale verbatim.
    fn extents() -> Vec<Result<WindowExtent, ExtentError>> {
        COVERED_SCALES
            .into_iter()
            .map(|s| WindowExtent::new(LOGICAL.to_physical(s)?, s, LOGICAL))
            .collect()
    }

    #[test]
    fn the_viewport_carries_the_reported_scale_at_every_covered_scale() {
        let reported: Vec<Result<f32, ExtentError>> = extents()
            .into_iter()
            .map(|e| Ok(viewport(e?).scale().window))
            .collect();
        let expected: Vec<Result<f32, ExtentError>> =
            COVERED_SCALES.into_iter().map(|s| Ok(s.as_f32())).collect();
        assert_eq!(reported, expected);
    }

    #[test]
    fn the_viewport_is_the_extent_s_physical_size_at_every_covered_scale() {
        let sizes: Vec<Result<(u32, u32), ExtentError>> = extents()
            .into_iter()
            .map(|e| {
                let e = e?;
                let size = viewport(e).physical_size();
                Ok((size.width, size.height))
            })
            .collect();
        let expected: Vec<Result<(u32, u32), ExtentError>> = COVERED_SCALES
            .into_iter()
            .map(|s| {
                let p = LOGICAL.to_physical(s)?;
                Ok((p.w.cast_unsigned(), p.h.cast_unsigned()))
            })
            .collect();
        assert_eq!(sizes, expected);
    }

    #[test]
    fn the_swapchain_size_is_the_extent_s_physical_size_at_every_covered_scale() {
        let sizes: Vec<Result<FrameSize, ExtentError>> =
            extents().into_iter().map(|e| Ok(frame_size(e?))).collect();
        let expected: Vec<Result<FrameSize, ExtentError>> = COVERED_SCALES
            .into_iter()
            .map(|s| {
                let p = LOGICAL.to_physical(s)?;
                Ok(FrameSize { w: p.w, h: p.h })
            })
            .collect();
        assert_eq!(sizes, expected);
    }

    #[test]
    fn the_application_scale_is_one_at_every_covered_scale() {
        let applications: Vec<Result<f32, ExtentError>> = extents()
            .into_iter()
            .map(|e| Ok(viewport(e?).scale().application))
            .collect();
        assert_eq!(applications, vec![Ok(1.0); COVERED_SCALES.len()]);
        assert_eq!(Scale::ONE.as_f32(), 1.0);
    }
}
