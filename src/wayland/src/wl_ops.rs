//! Surface lifecycle + paint ops.
//!
//! Entry points run under the runtime's `WlState` mutex, and each wakes the
//! root thread before it returns, which flushes the connection.

use jfn_platform_abi::{
    Ack, AllocError, Content, Overlay, PaintFrame, PlatformError, Presented, Unrepresentable,
    Visibility, VisibilityCommit,
};
use wayland_client::backend::InvalidId;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;

use crate::layer::{LayerSurface, SurfaceRef, ViewportState};
use crate::layer_actor::{LayerActor, LayerBackend};
use crate::runtime::WlRuntime;
use crate::wl_state::{PlatformSurface, WlState};

fn core(rt: &WlRuntime) -> Option<parking_lot::MutexGuard<'_, WlState>> {
    rt.try_core().map(parking_lot::Mutex::lock)
}

// =====================================================================
// Lifetime helpers
// =====================================================================

unsafe fn drop_boxed(p: *mut PlatformSurface) {
    if !p.is_null() {
        drop(unsafe { Box::from_raw(p) });
    }
}

unsafe fn surface_mut<'a>(p: *mut PlatformSurface) -> &'a mut PlatformSurface {
    unsafe { &mut *p }
}

// =====================================================================
// alloc / free / restack
// =====================================================================

pub fn alloc_surface(
    rt: &'static WlRuntime,
    overlay: jfn_platform_abi::Overlay,
) -> Result<*mut PlatformSurface, jfn_platform_abi::AllocError> {
    let mut st = core(rt).ok_or(AllocError::Uninitialized)?;
    let placement = rt
        .window()
        .window_extent()
        .map(|extent| covered(overlay, extent))
        .transpose()
        .map_err(AllocError::backend)?;
    let empty = st.empty_region().map_err(AllocError::backend)?;
    let mut s = Box::new(PlatformSurface::new(Visibility::Hidden, overlay));

    let surface = st.compositor.create_surface(&st.qh, ());

    // No input region on subsurface — keystrokes/clicks go to parent only.
    surface.set_input_region(Some(empty.wl_region()));

    let viewport = st.viewporter.get_viewport(&surface, &st.qh, ());

    surface.commit();

    s.layer_actor =
        Some(build_actor(rt, &st, &surface, &viewport, s.visibility).map_err(AllocError::backend)?);
    s.surface = Some(SurfaceRef::new(surface, viewport));
    let ptr = Box::into_raw(s);
    crate::wl_state::parent_layer_locked(&st, ptr);
    if let Some(placement) = &placement {
        // SAFETY: ptr is freshly heap-allocated; no aliases yet.
        place(unsafe { surface_mut(ptr) }, placement);
    }

    crate::scene::dispatch(
        rt,
        &mut st,
        crate::scene::SceneEvent::LayerAdded(crate::scene::LayerId(ptr as usize)),
    );
    match overlay {
        jfn_platform_abi::Overlay::Web => st.stack.insert(0, ptr),
        jfn_platform_abi::Overlay::Shell => st.stack.push(ptr),
    }
    let order = st
        .stack
        .iter()
        .map(|p| crate::scene::LayerId(*p as usize))
        .collect();
    crate::scene::dispatch(rt, &mut st, crate::scene::SceneEvent::Order(order));
    drop(st);
    rt.root().request_present();
    Ok(ptr)
}

pub fn free_surface(
    rt: &'static WlRuntime,
    ptr: *mut PlatformSurface,
) -> Result<(), jfn_platform_abi::DetachError> {
    if ptr.is_null() {
        return Ok(());
    }

    // Shut the actor down before taking the lock: Vulkan WSI swapchain teardown
    // dispatches Wayland events, which would deadlock against the held lock.
    let joined = {
        let s = unsafe { surface_mut(ptr) };
        s.layer_actor.take().map_or(Ok(()), LayerActor::shutdown)
    };

    {
        let Some(mut st) = core(rt) else {
            return joined;
        };
        // Drop from stack if still present.
        st.stack.retain(|p| *p != ptr);

        // Update the scene before tearing down wl objects: dismissing a menu
        // anchored here requires this layer's surface to still be alive.
        crate::scene::dispatch(
            rt,
            &mut st,
            crate::scene::SceneEvent::LayerRemoved(crate::scene::LayerId(ptr as usize)),
        );

        // SAFETY: stack drop above guarantees no aliases via stack;
        // caller (C++) guarantees no concurrent use of `ptr`.
        let s = unsafe { surface_mut(ptr) };
        if let Some(sub) = s.subsurface.take() {
            sub.destroy();
        }
        if let Some(surface) = s.surface.take() {
            surface.destroy();
        }
    }
    rt.root().wake();
    unsafe { drop_boxed(ptr) };
    joined
}

// =====================================================================
// visibility
// =====================================================================

/// Sets the surface's visibility and returns its commit. Await the commit
/// with the lock released.
pub fn set_visibility(
    rt: &'static WlRuntime,
    ptr: *mut PlatformSurface,
    visibility: Visibility,
) -> VisibilityCommit {
    if ptr.is_null() {
        return VisibilityCommit::issued(visibility, Ack::immediate());
    }
    let Some(st) = core(rt) else {
        return VisibilityCommit::issued(visibility, Ack::immediate());
    };
    let s = unsafe { surface_mut(ptr) };
    s.visibility = visibility;
    let Some(actor) = s.layer_actor.as_ref() else {
        return VisibilityCommit::issued(visibility, Ack::immediate());
    };
    let commit = actor.apply_visibility(visibility);
    // The actor thread needs the lock to service the request.
    drop(st);
    rt.root().request_present();
    commit
}

// =====================================================================
// resize / window target
// =====================================================================

struct Covered {
    top: i32,
    lw: i32,
    lh: i32,
    pw: i32,
    ph: i32,
}

fn covered(
    overlay: Overlay,
    extent: crate::window_state::PublishedWindow,
) -> Result<Covered, Unrepresentable> {
    let (logical, physical) = (extent.logical(), extent.physical());
    let top = match overlay {
        Overlay::Shell => 0,
        Overlay::Web => extent.web_top().unwrap_or(0).clamp(0, logical.h()),
    };
    let top_physical = extent.scale().to_physical(top)?.clamp(0, physical.h());
    Ok(Covered {
        top,
        lw: logical.w(),
        lh: (logical.h() - top).max(1),
        pw: physical.w(),
        ph: (physical.h() - top_physical).max(1),
    })
}

fn place(s: &PlatformSurface, c: &Covered) {
    if let Some(sub) = s.subsurface.as_ref() {
        sub.set_position(0, c.top);
    }
    if let Some(surface) = s.surface.as_ref() {
        surface.set_destination(c.lw, c.lh);
    }
    if let Some(actor) = s.layer_actor.as_ref() {
        actor.resize(c.lw, c.lh, c.pw, c.ph);
    }
}

fn place_all(
    surfaces: &[*mut PlatformSurface],
    extent: crate::window_state::PublishedWindow,
) -> Result<(), Unrepresentable> {
    for &p in surfaces.iter().filter(|p| !p.is_null()) {
        let s = unsafe { surface_mut(p) };
        place(s, &covered(s.overlay, extent)?);
    }
    Ok(())
}

/// Marks the surface external, desynchronizes it, and hands back its swapchain
/// target.
///
/// Takes the `WlState` lock. Desync lets the surface's own commits reach the
/// compositor without a parent commit, so its frame callbacks arrive.
pub fn window_target(
    rt: &'static WlRuntime,
    ptr: *mut PlatformSurface,
) -> Option<jfn_gpu_paint::WindowTarget> {
    if ptr.is_null() {
        return None;
    }
    let st = core(rt)?;
    let s = unsafe { surface_mut(ptr) };
    s.external = true;
    if let Some(sub) = s.subsurface.as_ref() {
        sub.set_desync();
    }
    let target = s.surface.as_ref()?.window_target();
    drop(st);
    rt.root().wake();
    match target {
        Ok(target) => Some(target),
        Err(error) => {
            rt.playback()
                .shutdown()
                .fail(PlatformError::new("Wayland overlay", error));
            None
        }
    }
}

// =====================================================================
// Present (dmabuf / software)
// =====================================================================

fn build_actor(
    rt: &'static WlRuntime,
    st: &WlState,
    surface: &WlSurface,
    viewport: &WpViewport,
    visibility: Visibility,
) -> std::io::Result<LayerActor> {
    let backend = match (st.use_gpu_paint, st.gpu.as_ref()) {
        (true, Some(ctx)) => LayerBackend::Gpu(std::sync::Arc::clone(ctx)),
        _ => LayerBackend::Shm,
    };
    let layer = LayerSurface::new(st.conn.clone(), surface.clone(), viewport.clone());
    LayerActor::new(
        backend,
        crate::layer_actor::LayerDeps {
            rt,
            qh: st.qh.clone(),
            shm: st.shm.clone(),
            dmabuf: st.dmabuf.clone(),
        },
        layer,
        window_viewport(rt),
        visibility,
    )
}

/// The viewport the published window extent names, or
/// [`ViewportState::UNPUBLISHED`] before the first publish.
fn window_viewport(rt: &WlRuntime) -> ViewportState {
    rt.window()
        .window_extent()
        .map_or(ViewportState::UNPUBLISHED, |ext| ViewportState {
            lw: ext.logical().w(),
            lh: ext.logical().h(),
            pw: ext.physical().w(),
            ph: ext.physical().h(),
        })
}

/// The window extent a frame may be presented against, or `None` when this
/// surface has no commit stream for it right now.
///
/// Asked before the frame is consumed. A window that has published no extent
/// rejects every frame.
fn accepts(
    rt: &'static WlRuntime,
    s: &PlatformSurface,
) -> Option<crate::window_state::PublishedWindow> {
    if s.surface.is_none() || !s.visibility.is_shown() || s.external {
        return None;
    }
    rt.window().window_extent()
}

/// Hands `frame` to the surface's actor, or back to its producer when this
/// surface has no commit stream for it.
pub fn present<'a>(
    rt: &'static WlRuntime,
    ptr: *mut PlatformSurface,
    frame: PaintFrame<'a>,
) -> Result<Presented, PaintFrame<'a>> {
    if ptr.is_null() {
        return Err(frame);
    }
    let Some(_st) = core(rt) else {
        return Err(frame);
    };
    let s = unsafe { surface_mut(ptr) };
    let (Some(extent), Some(actor)) = (accepts(rt, s), s.layer_actor.as_ref()) else {
        return Err(frame);
    };
    let c = match covered(s.overlay, extent) {
        Ok(c) => c,
        Err(e) => {
            actor.fail(e.into());
            return Err(frame);
        }
    };
    actor.resize(c.lw, c.lh, c.pw, c.ph);
    // Taken before the frame is consumed: it names the producer owed a
    // successor.
    let source = frame.source();
    Ok(frame.present(|content| {
        match content {
            Content::Accelerated(tex) => actor.present_dmabuf(tex, source),
            Content::Software {
                size,
                pixels,
                dirty,
            } => actor.present_software(pixels, size.w, size.h, dirty, source),
        }
        Presented::issued()
    }))
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PlacementError {
    #[error(transparent)]
    Extent(#[from] Unrepresentable),
    #[error("overlay root surface: {0}")]
    Root(#[from] InvalidId),
}

pub fn on_configure(rt: &'static WlRuntime, fullscreen: bool) -> Result<(), PlacementError> {
    let Some(ext) = rt.window().window_extent() else {
        return Ok(());
    };

    let Some(mut st) = core(rt) else {
        return Ok(());
    };

    st.was_fullscreen = fullscreen;

    crate::wl_state::ensure_root_locked(rt, &mut st)?;
    place_all(&st.stack, ext)?;
    drop(st);

    rt.root().wake();
    Ok(())
}
