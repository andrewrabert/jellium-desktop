//! One visual and the painter bound to it. The content view and the OSR popup
//! are each a layer.

use std::ptr::NonNull;
use std::sync::Arc;

use jfn_gpu_paint::{FrameSize, Surface as Painter, SurfaceLost, Surfaces, WindowTarget};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::DirectComposition::IDCompositionVisual;
use windows_core::Interface;

/// What draws a layer's visual.
enum Presenter {
    /// No frame has come yet; the first one's size builds the painter.
    AwaitingFrame,
    Painter(Box<Painter>),
    /// The caller of [`Layer::window_target`] presents to the visual itself,
    /// so no painter is ever built and no frame is ever accepted here.
    WindowTargetHolder,
}

pub struct Layer {
    visual: IDCompositionVisual,
    /// The process's wgpu device, which the painter is built on.
    gpu: Arc<Surfaces>,
    presenter: Presenter,
}

impl Layer {
    pub(crate) const fn new(visual: IDCompositionVisual, gpu: Arc<Surfaces>) -> Self {
        Self {
            visual,
            gpu,
            presenter: Presenter::AwaitingFrame,
        }
    }

    pub(crate) const fn visual(&self) -> &IDCompositionVisual {
        &self.visual
    }

    /// Physical-pixel offset of the visual inside its parent.
    pub(crate) fn set_offset(&self, x: f32, y: f32) -> windows_core::Result<()> {
        unsafe {
            self.visual.SetOffsetX2(x)?;
            self.visual.SetOffsetY2(y)
        }
    }

    /// Severs the visual's content and marks the painter for a rebind: wgpu
    /// binds the swapchain to the visual only inside `configure`.
    pub(crate) fn detach(&mut self) -> windows_core::Result<()> {
        unsafe { self.visual.SetContent(None::<&windows_core::IUnknown>) }?;
        if let Presenter::Painter(painter) = &mut self.presenter {
            painter.content_detached();
        }
        Ok(())
    }

    /// Sets the visual's visibility by clipping it to nothing, because
    /// `SetVisible` is tier-3-only (see `device.rs`). Clipping leaves the
    /// content binding alone, so a layer shown again presents into the visual
    /// it was already bound to.
    pub(crate) fn set_visible(&self, visible: bool) -> windows_core::Result<()> {
        unsafe {
            if visible {
                self.visual.SetClip(
                    None::<&windows::Win32::Graphics::DirectComposition::IDCompositionClip>,
                )
            } else {
                self.visual.SetClip2(&D2D_RECT_F::default())
            }
        }
    }

    /// The content `IDCompositionVisual` for this layer.
    ///
    /// From the first call on the layer builds no painter and accepts no
    /// frame.
    pub(crate) fn window_target(&mut self) -> Option<WindowTarget> {
        self.presenter = Presenter::WindowTargetHolder;
        let visual = NonNull::new(self.visual.as_raw())?;
        Some(WindowTarget::CompositionVisual { visual })
    }

    pub(crate) fn painter(&mut self, size: FrameSize) -> Result<Option<&mut Painter>, SurfaceLost> {
        if matches!(self.presenter, Presenter::AwaitingFrame) {
            let Some(visual) = NonNull::new(self.visual.as_raw()) else {
                return Ok(None);
            };
            self.presenter = Presenter::Painter(Box::new(
                self.gpu
                    .new_surface(WindowTarget::CompositionVisual { visual }, size)?,
            ));
        }
        match &mut self.presenter {
            Presenter::Painter(painter) => Ok(Some(painter)),
            Presenter::AwaitingFrame | Presenter::WindowTargetHolder => Ok(None),
        }
    }
}
