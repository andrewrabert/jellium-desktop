//! `CAMetalLayer`-based per-surface compositor.
//!
//! AppKit operations run on the main thread. On this platform CEF's UI thread
//! is the app main thread, so alloc, free, stack and present already run there.
//! `surface_resize` and `set_surface_visibility` arrive from other threads and
//! are dispatched onto the main queue.
//!
//! Pixels go through `jfn-gpu-paint`. Configuring a surface mutates the
//! `CAMetalLayer`, so it happens only inside a main-thread closure: at surface
//! construction and in `Surface::resize`, never in a present.
//!
//! Per-surface state is a `Box<Surface>` whose raw pointer
//! `Compositor::alloc_surface` returns and `Compositor::free_surface` frees.
//! Every entry point resolves its pointer through the registry's live set
//! before dereferencing it, because work deferred through `run_on_main_async`
//! may run after a free.

use parking_lot::Mutex;
use std::ffi::c_void;
use std::ptr;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSAutoresizingMaskOptions, NSView, NSWindowOrderingMode};
use objc2_foundation::{NSDictionary, NSMutableDictionary, NSNull, NSRect, NSString};
use objc2_quartz_core::{CAAction, CAMetalLayer};

use jfn_compositor_core::stack::SurfaceStack;
use jfn_compositor_core::transition::TransitionGate;
use jfn_gpu_paint::{
    FrameSize, Pixels, PresentFailed, SharedTexture, Surface as Painter, Surfaces, WindowTarget,
};
use jfn_platform_abi::{
    Ack, AllocError, DetachError, JfnRect, PhysicalSize, Presented, Visibility, VisibilityCommit,
};

use crate::dispatch::{is_main_thread, run_on_main_async, run_on_main_sync};
use crate::init::{CallbackFailures, PlayerWindow, WindowError};

// =====================================================================
// Per-surface state. One per CefLayer (allocated by
// Compositor::alloc_surface, destroyed by Compositor::free_surface).
// =====================================================================

struct Surface {
    /// NSView hosting `layer`. Owned (+1 retain) when non-null.
    view: *mut AnyObject,
    /// `CAMetalLayer` the painter presents into. Owned by `view`'s layer
    /// property; non-retained here.
    layer: *mut AnyObject,
    /// The process's GPU device, which the painter is built on.
    gpu: Arc<Surfaces>,
    /// `None` until the first present builds it, and again once it is torn
    /// down. Never built for an external surface.
    painter: Mutex<Option<Painter>>,
    /// Set by [`Compositor::window_target`]: the caller presents to this
    /// surface's layer itself, so no painter is ever built for it and every
    /// frame handed here is dropped.
    external: AtomicBool,
}

// `view` and `layer` are written once inside the alloc closure and afterwards
// only read or cleared on the main thread; `painter` is behind the mutex.
unsafe impl Send for Surface {}
unsafe impl Sync for Surface {}

impl Surface {
    fn new(gpu: Arc<Surfaces>) -> Self {
        Self {
            view: ptr::null_mut(),
            layer: ptr::null_mut(),
            gpu,
            painter: Mutex::new(None),
            external: AtomicBool::new(false),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct SurfacePtr(*mut Surface);
unsafe impl Send for SurfacePtr {}

/// macOS's resize-transition gate: it arms an expected post-transition size
/// and never captures a pre-resize one, because the present path clears the
/// gate on the expected-size match.
pub(crate) struct MacosResizeGate(Mutex<TransitionGate>);

impl jfn_platform_abi::ResizeGate for MacosResizeGate {
    /// Enters the transition without capturing a size.
    fn begin(&self) {
        self.0.lock().begin();
    }

    /// The present path clears the gate on a frame matching the expected
    /// size, so there is nothing for an explicit end to do.
    fn end(&self) {}

    fn in_transition(&self) -> bool {
        self.0.lock().in_transition()
    }

    fn set_expected(&self, size: jfn_platform_abi::PhysicalSize) {
        self.0.lock().set_expected((size.w, size.h));
    }
}

/// The overlay surfaces over mpv's window.
pub(crate) struct Compositor {
    window: Arc<PlayerWindow>,
    /// Current stack order bottom-to-top, plus the live set every entry point
    /// resolves its pointer through. The bottom of the stack is the cef-main
    /// surface the resize gate holds back.
    ///
    /// Holds raw `*mut Surface` (not `Box`) because the same pointer is the
    /// caller's surface handle; only [`Compositor::free_surface`] reclaims it.
    surfaces: Mutex<SurfaceStack<SurfacePtr>>,
    pub(crate) resize_gate: MacosResizeGate,
    /// Whether a present off the main thread was already logged.
    off_main_present_logged: AtomicBool,
}

// =====================================================================
// CAMetalLayer + NSView creation. Called from main-thread context only
// (run_on_main_sync inside Compositor::alloc_surface).
// =====================================================================

unsafe fn create_content_layer(
    content_view: *mut AnyObject,
    frame: NSRect,
    scale: jfn_platform_abi::Scale,
    visibility: Visibility,
) -> (*mut AnyObject, *mut AnyObject) {
    unsafe {
        // SAFETY: callers run inside a main-queue closure.
        let mtm = MainThreadMarker::new_unchecked();

        let view = NSView::initWithFrame(NSView::alloc(mtm), frame);
        // Before the view joins the tree, so a hidden surface never shows a
        // frame it was not asked for.
        view.setHidden(!visibility.is_shown());
        view.setWantsLayer(true);
        view.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );

        // Device, pixel format, colorspace, drawable size and framebuffer-only
        // belong to the painter, which writes them from its first configure and
        // overwrites anything set behind it.
        let layer = CAMetalLayer::layer();
        layer.setFrame(frame);
        layer.setContentsScale(scale.as_f64());

        // Disable implicit animations on property changes — present writes
        // contents every frame and CA shouldn't cross-fade them.
        let actions = NSMutableDictionary::<NSString, AnyObject>::dictionaryWithCapacity(5);
        let null = NSNull::null();
        for key in [
            "bounds",
            "position",
            "contents",
            "anchorPoint",
            "contentsRect",
        ] {
            let key = NSString::from_str(key);
            actions.setObject_forKey(&null, ProtocolObject::from_ref(&*key));
        }
        // SAFETY: NSNull is CoreAnimation's documented "no action" value; the
        // element type is only a Rust-side claim.
        let actions: Retained<NSDictionary<NSString, ProtocolObject<dyn CAAction>>> =
            Retained::cast_unchecked(actions);
        layer.setActions(Some(&actions));

        view.setLayer(Some(&layer));

        // SAFETY: `content_view` is the window's contentView.
        let content_view: &NSView = &*content_view.cast::<NSView>();
        content_view.addSubview_positioned_relativeTo(&view, NSWindowOrderingMode::Above, None);

        // The view keeps its own retain on the layer; ours is dropped here.
        let layer_ptr = Retained::as_ptr(&layer).cast_mut().cast::<AnyObject>();
        (Retained::into_raw(view).cast::<AnyObject>(), layer_ptr)
    }
}

impl Compositor {
    pub(crate) fn new(window: Arc<PlayerWindow>) -> Self {
        Self {
            window,
            surfaces: Mutex::new(SurfaceStack::new()),
            resize_gate: MacosResizeGate(Mutex::new(TransitionGate::new())),
            off_main_present_logged: AtomicBool::new(false),
        }
    }

    /// Whether this pointer is still one of ours. Resolved before every
    /// dereference: a `run_on_main_async` closure may not run until after a free.
    fn is_live(&self, p: *mut Surface) -> bool {
        self.surfaces.lock().live().contains(&SurfacePtr(p))
    }

    fn attach_content_layer(&self) -> Result<(*mut AnyObject, *mut AnyObject), AllocError> {
        let window = self.window.ns_window().ok_or(AllocError::Uninitialized)?;
        let scale = crate::backend::macos_scale(&self.window).map_err(AllocError::backend)?;
        unsafe {
            let content_view: *mut AnyObject = objc2::msg_send![&*window, contentView];
            if content_view.is_null() {
                return Err(AllocError::backend(WindowError::NoContentView));
            }
            let frame: NSRect = objc2::msg_send![content_view, bounds];
            Ok(create_content_layer(
                content_view,
                frame,
                scale,
                Visibility::Hidden,
            ))
        }
    }

    /// `gpu` is the process's GPU device; the surface's painter is built on it.
    pub(crate) fn alloc_surface(
        &self,
        overlay: jfn_platform_abi::Overlay,
        gpu: Arc<Surfaces>,
    ) -> Result<*mut c_void, AllocError> {
        let mut surface = Surface::new(gpu);
        let mut attached = Err(AllocError::Uninitialized);
        run_on_main_sync(|| {
            attached = self.attach_content_layer().map(|(view, layer)| {
                surface.view = view;
                surface.layer = layer;
            });
        });
        attached?;
        let surf_ptr = Box::into_raw(Box::new(surface));
        {
            let mut stack = self.surfaces.lock();
            stack.register(SurfacePtr(surf_ptr));
            let order = match overlay {
                jfn_platform_abi::Overlay::Web => [&[SurfacePtr(surf_ptr)], stack.stack()].concat(),
                jfn_platform_abi::Overlay::Shell => {
                    [stack.stack(), &[SurfacePtr(surf_ptr)]].concat()
                }
            };
            stack.replace_stack(&order);
        }

        let apply = || unsafe {
            let order: Vec<usize> = self
                .surfaces
                .lock()
                .stack()
                .iter()
                .map(|p| p.0 as usize)
                .collect();
            let Some(window) = self.window.ns_window() else {
                return Err(WindowError::NoWindow);
            };
            let content_view: *mut AnyObject = objc2::msg_send![&*window, contentView];
            if content_view.is_null() {
                return Err(WindowError::NoContentView);
            }
            let mut prev: *mut AnyObject = ptr::null_mut();
            for raw in &order {
                let s_ptr = *raw as *mut Surface;
                let view = (*s_ptr).view;
                if view.is_null() {
                    continue;
                }
                let _: () = objc2::msg_send![
                    content_view,
                    addSubview: view,
                    positioned: 1u64,
                    relativeTo: prev,
                ];
                prev = view;
            }
            if let Some(input_view) = self.window.input_view() {
                let _: () = objc2::msg_send![
                    content_view,
                    addSubview: &*input_view,
                    positioned: 1u64,
                    relativeTo: prev,
                ];
            }
            Ok(())
        };
        let mut applied = Ok(());
        run_on_main_sync(|| applied = apply());
        if let Err(error) = applied {
            // The handle reaches no caller, so nobody else would free it.
            self.free_surface(surf_ptr.cast::<c_void>());
            return Err(AllocError::backend(error));
        }
        Ok(surf_ptr as *mut c_void)
    }

    pub(crate) fn free_surface(&self, s: *mut c_void) {
        if s.is_null() {
            return;
        }
        let s_ptr = s as *mut Surface;

        // Leave the registry first, on the calling thread: the pointer stops
        // being resolvable before the bounce, so no entry point will reach it
        // again and there is nothing left to race the `Box::from_raw`.
        // `deregister`, not `remove`: `remove`'s live fallback would name a main
        // surface that is not `stack.first()`.
        self.surfaces.lock().deregister(SurfacePtr(s_ptr));

        let s_addr = s_ptr as usize;
        run_on_main_sync(move || unsafe {
            let surf = &mut *(s_addr as *mut Surface);
            // First, so wgpu releases its CAMetalLayer retain on the main thread.
            drop(surf.painter.lock().take());
            if !surf.view.is_null() {
                let _: () = objc2::msg_send![surf.view, removeFromSuperview];
                let _: () = objc2::msg_send![surf.view, release];
                surf.view = ptr::null_mut();
            }
            // layer is owned by the view; do not release.
            surf.layer = ptr::null_mut();
        });

        // Reclaim the heap allocation.
        unsafe { drop(Box::from_raw(s_ptr)) };
    }

    pub(crate) fn present(
        &self,
        s: *mut c_void,
        tex: &SharedTexture,
        failures: &CallbackFailures,
    ) -> Option<Presented> {
        self.present_frame(s, failures, tex.coded(), |painter| {
            painter.present_shared(tex, || {})
        })
    }

    pub(crate) fn present_software(
        &self,
        s: *mut c_void,
        pixels: &[u8],
        size: PhysicalSize,
        dirty: &[JfnRect],
        failures: &CallbackFailures,
    ) -> Option<Presented> {
        if pixels.is_empty() || size.w <= 0 || size.h <= 0 {
            failures.fail(DetachError::new(
                "overlay rendering",
                "the frame carries no picture",
            ));
            return None;
        }
        self.present_frame(
            s,
            failures,
            FrameSize {
                w: size.w,
                h: size.h,
            },
            |painter| {
                // CEF's OnPaint buffer is tightly packed.
                painter.present_pixels(
                    &Pixels {
                        size: FrameSize {
                            w: size.w,
                            h: size.h,
                        },
                        stride: size.w as u32 * 4,
                        bgra: pixels,
                        dirty,
                    },
                    || {},
                )
            },
        )
    }

    /// Presents inline on the calling thread, which is the main thread: CEF's UI
    /// thread runs there on this platform.
    ///
    /// Configures nothing: the extent is whatever [`Self::resize`] last set.
    /// The painter lock is released before the registry locks are taken again.
    fn present_frame(
        &self,
        s: *mut c_void,
        failures: &CallbackFailures,
        size: FrameSize,
        present: impl FnOnce(&mut Painter) -> Result<Presented, PresentFailed>,
    ) -> Option<Presented> {
        if s.is_null() {
            return None;
        }
        if !is_main_thread() && !self.off_main_present_logged.swap(true, Ordering::Relaxed) {
            tracing::warn!("[GPU] present arrived off the main thread");
        }
        let s_ptr = s as *mut Surface;

        // One lock acquisition resolves liveness and whether this is the bottom of
        // the stack.
        let is_main = {
            let stack = self.surfaces.lock();
            if !stack.live().contains(&SurfacePtr(s_ptr)) {
                return None;
            }
            stack.is_main(SurfacePtr(s_ptr))
        };

        if is_main && self.resize_gate.0.lock().in_transition() {
            return None;
        }

        {
            // SAFETY: the live set says this pointer is still ours.
            let surf = unsafe { &*s_ptr };
            if surf.external.load(Ordering::Acquire) {
                return None;
            }
            let layer = NonNull::new(surf.layer.cast::<c_void>())?;
            let mut painter = surf.painter.lock();
            let built = if painter.is_none() {
                surf.gpu
                    .new_surface(WindowTarget::CoreAnimationLayer { layer }, size)
                    .map(|built| *painter = Some(built))
                    .map_err(PresentFailed::from)
            } else {
                Ok(())
            };
            let presented = built.and_then(|()| painter.as_mut().map(present).transpose());
            drop(painter);
            match presented {
                Ok(Some(_presented)) => {}
                // The frame never entered the commit stream; `None` asks CEF
                // for its successor.
                Ok(None) | Err(PresentFailed::Deferred(_)) => return None,
                Err(e) => {
                    failures.fail(DetachError::new("overlay rendering", e));
                    return None;
                }
            }
        }

        if is_main {
            // Clear the gate when the frame matches the expected post-transition
            // size. `coded` is the allocation size.
            self.resize_gate
                .0
                .lock()
                .note_present_size((size.w, size.h));
        }
        Some(Presented::issued())
    }

    /// The `CAMetalLayer` for `s`, or `None` before it exists.
    ///
    /// The first call marks the surface external: [`Self::present_frame`] builds no
    /// painter for it and drops every frame.
    pub(crate) fn window_target(&self, s: *mut c_void) -> Option<WindowTarget> {
        if s.is_null() {
            return None;
        }
        let s_ptr = s as *mut Surface;
        if !self.is_live(s_ptr) {
            return None;
        }
        // SAFETY: the live set says this pointer is still ours.
        let surf = unsafe { &*s_ptr };
        surf.external.store(true, Ordering::Release);
        drop(surf.painter.lock().take());
        let layer = NonNull::new(surf.layer.cast::<c_void>())?;
        Some(WindowTarget::CoreAnimationLayer { layer })
    }

    pub(crate) fn resize(
        self: &Arc<Self>,
        s: *mut c_void,
        size: jfn_platform_abi::SurfaceSize,
        failures: CallbackFailures,
    ) {
        if s.is_null() {
            return;
        }
        let physical = size.extent.physical();
        let (pw, ph) = (physical.w, physical.h);
        let s_addr = s as usize;
        let compositor = Arc::clone(self);
        run_on_main_async(move || unsafe {
            let s_ptr = s_addr as *mut Surface;
            if !compositor.is_live(s_ptr) {
                return;
            }
            let surf = &*s_ptr;
            if surf.view.is_null() || surf.layer.is_null() {
                return;
            }
            if let Some(window) = compositor.window.ns_window() {
                let content_view: *mut AnyObject = objc2::msg_send![&*window, contentView];
                if content_view.is_null() {
                    failures.fail(DetachError::new(
                        "overlay resize",
                        WindowError::NoContentView,
                    ));
                    return;
                }
                let bounds: objc2_foundation::NSRect = objc2::msg_send![content_view, bounds];
                let _: () = objc2::msg_send![surf.view, setFrame: bounds];
            }
            let _: () =
                objc2::msg_send![surf.layer, setContentsScale: size.extent.scale().as_f64()];
            if pw > 0 && ph > 0 {
                // The drawable resize, on the thread that owns the layer.
                if let Some(painter) = surf.painter.lock().as_mut() {
                    painter.resize(FrameSize { w: pw, h: ph });
                }
            }
        });
    }

    /// Hides or shows `s`'s view, and nothing else: the view keeps its frame and
    /// its place in the stack, so a surface that comes back is exactly where it
    /// was.
    ///
    /// The change is wrapped in an explicit `CATransaction` and flushed before the
    /// main-thread closure returns, so the commit carrying it has been issued by
    /// the time the returned [`VisibilityCommit`] exists — hence
    /// [`Ack::immediate`].
    pub(crate) fn set_visibility(
        &self,
        s: *mut c_void,
        visibility: Visibility,
    ) -> VisibilityCommit {
        if !s.is_null() {
            let s_addr = s as usize;
            run_on_main_sync(move || unsafe {
                let s_ptr = s_addr as *mut Surface;
                if !self.is_live(s_ptr) {
                    return;
                }
                let surf = &*s_ptr;
                if surf.view.is_null() {
                    return;
                }
                let transaction = objc2::class!(CATransaction);
                let _: () = objc2::msg_send![transaction, begin];
                let _: () = objc2::msg_send![surf.view, setHidden: !visibility.is_shown()];
                let _: () = objc2::msg_send![transaction, commit];
                let _: () = objc2::msg_send![transaction, flush];
            });
        }
        VisibilityCommit::issued(visibility, Ack::immediate())
    }

    /// Detaches every surface still stacked and ends any resize transition. Runs
    /// on the main thread.
    pub(crate) fn cleanup(&self) {
        // Detach lingering subviews + release retained AppKit objects.
        let stragglers: Vec<usize> = self
            .surfaces
            .lock()
            .take_stack()
            .iter()
            .map(|e| e.0 as usize)
            .collect();
        for raw in stragglers {
            if raw == 0 {
                continue;
            }
            unsafe {
                let surf = &mut *(raw as *mut Surface);
                // First, for the same retain-release reason as the free path.
                drop(surf.painter.lock().take());
                if !surf.view.is_null() {
                    let _: () = objc2::msg_send![surf.view, removeFromSuperview];
                    let _: () = objc2::msg_send![surf.view, release];
                    surf.view = ptr::null_mut();
                }
                surf.layer = ptr::null_mut();
                // We don't own the Box — Browsers will call free_surface on
                // each surface during its own teardown, which will reclaim
                // the heap allocation. We just zero our cached AppKit refs.
            }
        }

        self.resize_gate.0.lock().end();
    }
}
