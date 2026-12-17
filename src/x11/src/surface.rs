//! CEF-facing per-surface ops.
//!
//! Every structure change is expressed as desired
//! state in [`Overlays`] plus a resync request to the geometry thread (the sole
//! structure writer); pixel presents route to the surface's [`OverlayActor`].
//!
//! None of these entry points configures, maps, or sizes an overlay window —
//! that authority lives entirely in [`crate::geometry`].

use std::ffi::c_int;
use std::sync::Arc;

use jfn_platform_abi::{
    Ack, AllocError, Content, PaintFrame, Presented, Visibility, VisibilityCommit,
};

use crate::overlay_actor::OverlayActor;
use crate::registry::{Overlays, Presenter, SurfaceId, SurfaceRecord};
use crate::x11_state::{NoNativeHandle, PaintServices};

pub use jfn_platform_abi::JfnRect;

use jfn_compositor_core::transition::{PresentDecision, TransitionGate};
use jfn_playback::Shutdown;
use parking_lot::Mutex;

/// Returns synchronously; the window lands
/// shortly after and the actor drops frames until it does.
///
/// # Errors
/// Fails when the surface's content actor cannot be started.
pub fn alloc_surface(
    overlays: &Overlays,
    overlay: jfn_platform_abi::Overlay,
    gpu: Arc<jfn_gpu_paint::Surfaces>,
    paint: Arc<PaintServices>,
    shutdown: Shutdown,
) -> Result<SurfaceId, AllocError> {
    let actor =
        OverlayActor::new(gpu, Arc::clone(&paint), shutdown).map_err(AllocError::backend)?;
    let id = overlays.surfaces().lock().insert(SurfaceRecord {
        actor,
        paint,
        overlay,
        visibility: Visibility::Hidden,
        presenter: Presenter::Actor,
        window: None,
        target_ready: Vec::new(),
        top_physical: 0,
    });
    overlays.request_resync();
    Ok(id)
}

/// Stop the content actor, invalidate the id, then ask the geometry thread to
/// destroy the window.
///
/// Order: (1) remove from the registry (invalidates the
/// public id), (2) stop+join the actor (frees content resources), (3) request
/// structure teardown from the geometry owner.
///
/// # Errors
///
/// Returns the content actor's failure or panic.
pub fn free_surface(
    overlays: &Overlays,
    id: SurfaceId,
) -> Result<(), jfn_platform_abi::DetachError> {
    let record = overlays.surfaces().lock().remove(id);
    let joined = record.map_or(Ok(()), |record| record.actor.shutdown());
    overlays.request_resync();
    joined
}

/// Hand `frame` to this surface's content actor.
///
/// The frame is given back when the surface has no commit stream for it: it
/// is gone, externally presented, the process is shutting down, an
/// accelerated frame is at a size the resize gate rejects, or a software
/// frame's pixels do not cover its size.
///
/// # Errors
///
/// Returns `frame` unpresented in each of the cases above.
pub fn present<'a>(
    overlays: &Overlays,
    gate: &Mutex<TransitionGate>,
    shutdown: &Shutdown,
    id: SurfaceId,
    frame: PaintFrame<'a>,
) -> Result<Presented, PaintFrame<'a>> {
    if shutdown.is_requested() {
        return Err(frame);
    }
    if !presentable(gate, frame.content()) {
        return Err(frame);
    }

    let g = overlays.surfaces().lock();
    let Some(record) = g.get(id) else {
        return Err(frame);
    };
    if record.presenter == Presenter::TargetHolder {
        return Err(frame);
    }
    // Taken before the frame is consumed: the actor holds a frame the swapchain
    // could not take, and only the producer named here is owed its successor.
    let source = frame.source();
    let presented = frame.present(|content| {
        match content {
            Content::Accelerated(texture) => record.actor.present_shared(texture, source),
            Content::Software {
                size,
                pixels,
                dirty,
            } => record
                .actor
                .present_software(dirty, pixels, size.w, size.h, source),
        }
        Presented::issued()
    });
    drop(g);
    Ok(presented)
}

/// Whether the content can reach the screen at all, checked before the frame is
/// consumed so a rejection can hand it back.
fn presentable(gate: &Mutex<TransitionGate>, content: &Content<'_>) -> bool {
    match content {
        // Gate on the visible size; the coded size can be padded.
        Content::Accelerated(texture) => {
            let visible = texture.visible();
            gate.lock().main_present_decision((visible.w, visible.h)) != PresentDecision::Reject
        }
        Content::Software {
            size,
            pixels,
            dirty: _,
        } => {
            if size.w <= 0 || size.h <= 0 {
                return false;
            }
            let stride = (size.w as usize).saturating_mul(4);
            (size.h as usize)
                .checked_mul(stride)
                .is_some_and(|len| pixels.len() >= len)
        }
    }
}

/// Reserve `top_physical` pixels at the top of the window for the shell
/// overlay. The geometry thread applies it on the next reconcile.
pub fn surface_set_top_inset(overlays: &Overlays, id: SurfaceId, top_physical: c_int) {
    if let Some(record) = overlays.surfaces().lock().get_mut(id) {
        record.top_physical = top_physical;
    }
    overlays.request_resync();
}

/// The swapchain target for `id`, or `None` until the geometry thread has
/// created its window.
///
/// The first call makes the caller the surface's presenter, and frames handed
/// to [`present`] are given back from then on.
///
/// # Errors
/// Fails when no swapchain can be bound to the window that was created.
pub fn window_target(
    overlays: &Overlays,
    id: SurfaceId,
) -> Result<Option<jfn_gpu_paint::WindowTarget>, NoNativeHandle> {
    let (first, window, paint) = {
        let mut g = overlays.surfaces().lock();
        let Some(record) = g.get_mut(id) else {
            return Ok(None);
        };
        let first = record.presenter == Presenter::Actor;
        record.presenter = Presenter::TargetHolder;
        let (window, paint) = (record.window, Arc::clone(&record.paint));
        drop(g);
        (first, window, paint)
    };
    if first {
        overlays.request_resync();
    }
    window.map(|window| paint.window_target(window)).transpose()
}

/// Registers under the same lock used to publish the native window.
pub fn on_target_ready(overlays: &Overlays, id: SurfaceId, ready: Box<dyn FnOnce() + Send>) {
    {
        let mut g = overlays.surfaces().lock();
        if let Some(record) = g.get_mut(id)
            && record.window.is_none()
        {
            record.target_ready.push(ready);
            return;
        }
    }
    ready();
}

/// Request the map/unmap; the returned commit is acknowledged once the
/// geometry thread (the sole owner of map state) has applied it and its server
/// round trip has returned.
pub fn set_visibility(
    overlays: &Overlays,
    id: SurfaceId,
    visibility: Visibility,
) -> VisibilityCommit {
    if let Some(record) = overlays.surfaces().lock().get_mut(id) {
        record.visibility = visibility;
    }
    let applied = overlays.applied(overlays.request_resync());
    VisibilityCommit::issued(visibility, Ack::deferred(applied))
}
