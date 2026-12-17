//! DirectComposition presenter.
//!
//! Every frame CEF produces is presented 1:1 under a composition visual whose
//! target is the app's top-level HWND, composed above its child windows (mpv's
//! embedded VO window among them). The renderer holds no size state: a mis-sized frame
//! is corrected by the next paint after the window-changed wakeup resizes CEF.
//!
//! Threading. Every visual-tree call, swapchain build and present happens under
//! [`Renderer`]'s mutex, and each entry point takes it once. No window-message thread may
//! enter this module: that would put a GPU wait in front of the window's
//! message queue.

mod device;
mod layer;

use std::ffi::c_int;
use std::sync::Arc;

use jfn_gpu_paint::{FrameSize, Pixels, PresentFailed, WindowTarget};
use jfn_platform_abi::{
    Ack, Content, DetachError, PaintFrame, Presented, SurfaceHandle, SurfaceSize, Unrepresentable,
    Visibility, VisibilityCommit, WindowStateError,
};
use jfn_playback::Shutdown;
use parking_lot::Mutex;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::DirectComposition::IDCompositionVisual;

use crate::render::device::Devices;
use crate::render::layer::Layer;

/// Which of a surface's two visuals a call addresses.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum Part {
    /// The browser view, filling the window.
    Content,
    /// The OSR dropdown, nested under the content visual.
    Popup,
}

/// A live surface's identity. Handed to CEF packed into a [`SurfaceHandle`]
/// and never dereferenced; ids start at 1 and are never reused, so a stale
/// handle resolves to nothing.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) struct SurfaceId(u64);

/// One CEF surface: a content visual parented to the root, with the popup
/// visual nested under it.
struct Entry {
    id: SurfaceId,
    content: Layer,
    popup: Layer,
}

impl Entry {
    fn create(
        devices: &Devices,
        id: SurfaceId,
        overlay: jfn_platform_abi::Overlay,
    ) -> windows_core::Result<Entry> {
        let content = devices.new_visual()?;
        let popup = devices.new_visual()?;
        unsafe {
            content.AddVisual(&popup, true, None::<&IDCompositionVisual>)?;
            devices.root().AddVisual(
                &content,
                overlay != jfn_platform_abi::Overlay::Shell,
                None::<&IDCompositionVisual>,
            )?;
        }
        Ok(Entry {
            id,
            content: Layer::new(content, Arc::clone(devices.paint_device())),
            popup: Layer::new(popup, Arc::clone(devices.paint_device())),
        })
    }

    fn layer_mut(&mut self, part: Part) -> &mut Layer {
        match part {
            Part::Content => &mut self.content,
            Part::Popup => &mut self.popup,
        }
    }

    /// Unparents the content visual from `root`; the popup goes with it.
    fn unparent(&self, root: &IDCompositionVisual) -> windows_core::Result<()> {
        unsafe { root.RemoveVisual(self.content.visual()) }
    }
}

#[derive(Debug, thiserror::Error)]
enum RenderError {
    #[error("DirectComposition: {0}")]
    Composition(#[from] windows_core::Error),
    #[error(transparent)]
    Present(#[from] PresentFailed),
    #[error("the frame carries no picture")]
    NoPicture,
    #[error("popup placement: {0}")]
    Popup(#[from] PopupPlaceError),
}

struct Registry {
    devices: Option<Devices>,
    /// Live surfaces, bottom-to-top: exactly the root visual's children, in
    /// the root's child order.
    surfaces: Vec<Entry>,
    next_id: u64,
    failure: Option<RenderError>,
    shutdown: Shutdown,
}

impl Registry {
    fn find_mut(&mut self, h: SurfaceHandle) -> Option<&mut Entry> {
        let id = h.id();
        self.surfaces.iter_mut().find(|e| e.id.0 == id)
    }

    fn commit(&self) -> windows_core::Result<()> {
        self.devices.as_ref().map_or(Ok(()), Devices::commit)
    }

    fn fail(&mut self, error: RenderError) {
        if self.failure.is_some() {
            tracing::error!(target: "platform", "{error}");
        } else {
            self.failure = Some(error);
        }
        self.shutdown.request();
    }
}

// SAFETY: `Registry` holds DirectComposition interface pointers. DComp objects
// are free-threaded, so moving them across threads is sound, and `Renderer`'s
// mutex serializes every use.
unsafe impl Send for Registry {}

/// The overlay surfaces and the DirectComposition objects they are shown with.
pub(crate) struct Renderer(Mutex<Registry>);

impl Renderer {
    pub(crate) const fn new(shutdown: Shutdown) -> Renderer {
        Renderer(Mutex::new(Registry {
            devices: None,
            surfaces: Vec::new(),
            next_id: 1,
            failure: None,
            shutdown,
        }))
    }

    /// Build the DComp device, the target for the top-level `hwnd` (composed
    /// above its child windows), and root visual, and take the
    /// process's wgpu device `gpu` for every layer's swapchain. Partial device
    /// state is dropped on failure; errors retain the native operation's cause.
    pub(crate) fn init(
        &self,
        hwnd: HWND,
        gpu: Arc<jfn_gpu_paint::Surfaces>,
    ) -> Result<(), jfn_platform_abi::PlatformInitError> {
        use jfn_platform_abi::PlatformInitError as Error;
        let mut st = self.0.lock();
        if st.devices.is_some() {
            return Err(Error::backend(
                "DirectComposition initialization",
                "already initialized",
            ));
        }
        st.devices = Some(
            Devices::create(hwnd, gpu)
                .map_err(|e| Error::backend("DirectComposition device creation", e))?,
        );
        Ok(())
    }

    /// Drop every remaining surface, then the devices. Runs after the
    /// window-changed notifier has stopped; the window itself outlives this.
    pub(crate) fn cleanup(&self) -> Result<(), DetachError> {
        let mut st = self.0.lock();
        let failed = st
            .failure
            .take()
            .map_or(Ok(()), |e| Err(DetachError::new("overlay rendering", e)));
        let removed = st.devices.as_ref().map_or(Ok(()), |devices| unsafe {
            devices.root().RemoveAllVisuals()
        });
        st.surfaces.clear();
        let committed = st.commit();
        st.devices = None;
        DetachError::first([
            failed,
            removed.map_err(|e| DetachError::new("DirectComposition visuals", e)),
            committed.map_err(|e| DetachError::new("DirectComposition commit", e)),
        ])
    }

    pub(crate) fn alloc(
        &self,
        overlay: jfn_platform_abi::Overlay,
    ) -> Result<SurfaceHandle, jfn_platform_abi::AllocError> {
        let mut st = self.0.lock();
        let id = SurfaceId(st.next_id);
        let devices = st
            .devices
            .as_ref()
            .ok_or(jfn_platform_abi::AllocError::Uninitialized)?;
        let entry =
            Entry::create(devices, id, overlay).map_err(jfn_platform_abi::AllocError::backend)?;
        devices
            .commit()
            .map_err(jfn_platform_abi::AllocError::backend)?;
        st.next_id += 1;
        st.surfaces.push(entry);
        drop(st);
        let s = SurfaceHandle::from_id(id.0);
        let _applied = self.set_visibility(s, Visibility::Hidden);
        Ok(s)
    }

    /// Unparent and drop a surface, its visuals and its painters.
    pub(crate) fn free(&self, h: SurfaceHandle) -> Result<(), DetachError> {
        let mut st = self.0.lock();
        let id = h.id();
        let Some(pos) = st.surfaces.iter().position(|e| e.id.0 == id) else {
            return Ok(());
        };
        let entry = st.surfaces.remove(pos);
        let Some(devices) = st.devices.as_ref() else {
            return Ok(());
        };
        DetachError::first([
            entry
                .unparent(devices.root())
                .map_err(|e| DetachError::new("DirectComposition surface", e)),
            devices
                .commit()
                .map_err(|e| DetachError::new("DirectComposition commit", e)),
        ])
    }

    /// Set a surface's content visual to `visibility`, publish it, and wait for
    /// the composition engine to process the commit. Nothing here moves the visual
    /// or touches its content binding.
    pub(crate) fn set_visibility(
        &self,
        h: SurfaceHandle,
        visibility: Visibility,
    ) -> VisibilityCommit {
        let mut st = self.0.lock();
        let applied = st
            .find_mut(h)
            .map_or(Ok(()), |entry| {
                entry.content.set_visible(visibility.is_shown())
            })
            .and_then(|()| st.devices.as_ref().map_or(Ok(()), Devices::commit_and_wait));
        if let Err(e) = applied {
            st.fail(e.into());
        }
        VisibilityCommit::issued(visibility, Ack::immediate())
    }

    /// Present one frame to `part`. The frame comes back undischarged when the
    /// surface is gone, the caller presents to it directly, or the frame did not
    /// reach the swapchain.
    pub(crate) fn present<'a>(
        &self,
        h: SurfaceHandle,
        part: Part,
        frame: PaintFrame<'a>,
    ) -> Result<Presented, PaintFrame<'a>> {
        let mut st = self.0.lock();
        match present_content(&mut st, h, part, frame.content()) {
            Ok(Some(())) => Ok(frame.present(|_content| Presented::issued())),
            // The surface is fine and the frame never entered a commit stream, so
            // its producer owes the successor.
            Ok(None) | Err(RenderError::Present(PresentFailed::Deferred(_))) => Err(frame),
            Err(e) => {
                st.fail(e);
                Err(frame)
            }
        }
    }

    pub(crate) fn resize(&self, h: SurfaceHandle, _size: SurfaceSize) {
        let mut st = self.0.lock();
        let Some(entry) = st.find_mut(h) else {
            return;
        };
        let placed = entry
            .content
            .set_offset(0.0, 0.0)
            .and_then(|()| st.commit());
        if let Err(e) = placed {
            st.fail(e.into());
        }
    }

    /// The content `IDCompositionVisual` for `h`.
    ///
    /// The first call marks the surface external: its [`Layer`] builds no painter
    /// and drops every present.
    pub(crate) fn window_target(&self, h: SurfaceHandle) -> Option<WindowTarget> {
        let mut st = self.0.lock();
        st.find_mut(h)?.content.window_target()
    }

    /// Place the popup visual at `x`, `y` — logical pixels inside the owning
    /// surface, at the window's `scale`. The popup shows itself with its first frame.
    pub(crate) fn popup_show(
        &self,
        h: SurfaceHandle,
        scale: Result<jfn_platform_abi::Scale, WindowStateError>,
        x: c_int,
        y: c_int,
    ) {
        let mut st = self.0.lock();
        let offset = scale
            .map_err(PopupPlaceError::from)
            .and_then(|scale| Ok((scale.to_physical(x)?, scale.to_physical(y)?)));
        let (px, py) = match offset {
            Ok(offset) => offset,
            Err(e) => return st.fail(e.into()),
        };
        let Some(entry) = st.find_mut(h) else {
            return;
        };
        let placed = entry
            .popup
            .set_offset(px as f32, py as f32)
            .and_then(|()| st.commit());
        if let Err(e) = placed {
            st.fail(e.into());
        }
    }

    /// Detach the popup visual's content, so reopening it cannot flash the frame
    /// it was closed with.
    pub(crate) fn popup_hide(&self, h: SurfaceHandle) {
        let mut st = self.0.lock();
        let Some(entry) = st.find_mut(h) else {
            return;
        };
        let hidden = entry.popup.detach().and_then(|()| st.commit());
        if let Err(e) = hidden {
            st.fail(e.into());
        }
    }
}

/// The extent a frame's content asks the swapchain for, or `None` when the
/// content carries nothing presentable.
fn frame_extent(content: &Content<'_>) -> Option<FrameSize> {
    match content {
        Content::Accelerated(tex) => (!tex.handle().is_null()).then(|| tex.coded()),
        Content::Software { size, pixels, .. } => (!pixels.is_empty() && size.w > 0 && size.h > 0)
            .then_some(FrameSize {
                w: size.w,
                h: size.h,
            }),
    }
}

fn present_content(
    st: &mut Registry,
    h: SurfaceHandle,
    part: Part,
    content: &Content<'_>,
) -> Result<Option<()>, RenderError> {
    if st.devices.is_none() {
        return Ok(None);
    }
    let Some(entry) = st.find_mut(h) else {
        return Ok(None);
    };
    let size = frame_extent(content).ok_or(RenderError::NoPicture)?;
    let Some(painter) = entry
        .layer_mut(part)
        .painter(size)
        .map_err(PresentFailed::from)?
    else {
        return Ok(None);
    };
    match content {
        Content::Accelerated(tex) => painter.present_shared(tex, || {}),
        Content::Software { pixels, dirty, .. } => painter.present_pixels(
            &Pixels {
                size,
                stride: size.w as u32 * 4,
                bgra: pixels,
                dirty,
            },
            || {},
        ),
    }?;
    if painter.take_configured() {
        st.commit()?;
    }
    Ok(Some(()))
}

#[derive(Copy, Clone, Debug, PartialEq, thiserror::Error)]
pub(crate) enum PopupPlaceError {
    #[error(transparent)]
    Scale(#[from] WindowStateError),
    #[error(transparent)]
    Offset(#[from] Unrepresentable),
}
