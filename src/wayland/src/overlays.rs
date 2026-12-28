//! Overlay surface management, dmabuf/SHM buffers, and compositor callbacks.
//!
//! All Wayland objects share the single `Connection` and `EventQueue<ClientState>`
//! owned by [`crate::client`]; this module holds no second connection or queue,
//! and addresses surfaces through safe `SlotMap` generational keys rather than
//! raw pointers.

use std::os::fd::BorrowedFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;
use slotmap::{Key, KeyData, SlotMap};
use smithay_client_toolkit::error::GlobalError;
use smithay_client_toolkit::globals::ProvidesBoundGlobal;
use smithay_client_toolkit::shm::CreatePoolError;
use smithay_client_toolkit::shm::slot::{
    ActivateSlotError, Buffer as SlotBuffer, CreateBufferError, SlotPool,
};
use tokio::sync::oneshot;
use wayland_client::backend::ObjectId;
use wayland_client::globals::BindError;
use wayland_client::protocol::{
    wl_buffer::WlBuffer,
    wl_callback::WlCallback,
    wl_compositor::WlCompositor,
    wl_shm::{Format, WlShm},
    wl_subcompositor::WlSubcompositor,
    wl_subsurface::WlSubsurface,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Proxy, QueueHandle};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{Flags as DmabufFlags, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};
use wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter;

use jfn_gpu_paint::Surfaces;
use jfn_platform_abi::{
    Ack, AllocError, Content, DetachError, Overlay, PaintFrame, PlatformError, Presented,
    SurfaceHandle, Unrepresentable, Visibility, VisibilityCommit,
};
use jfn_playback::Shutdown;

use crate::client::ClientState;
use crate::layer::{LayerSurface, SurfaceRef, ViewportState};
use crate::layer_actor::{LayerActor, LayerBackend};
use crate::runtime::WlRuntime;
use crate::scene::{Effect, LayerId, Scene, SceneEvent};

const fn fourcc(a: u8, b: u8, c: u8, d: u8) -> u32 {
    (a as u32) | ((b as u32) << 8) | ((c as u32) << 16) | ((d as u32) << 24)
}

const DRM_FORMAT_ARGB8888: u32 = fourcc(b'A', b'R', b'2', b'4');
const POOL_INITIAL_BYTES: usize = 4 * 1024 * 1024;

slotmap::new_key_type! {
    pub struct SurfaceKey;
}

impl SurfaceKey {
    fn to_handle(self) -> SurfaceHandle {
        SurfaceHandle::from_id(self.data().as_ffi())
    }

    fn from_handle(handle: SurfaceHandle) -> Self {
        Self::from(KeyData::from_ffi(handle.id()))
    }

    fn to_layer_id(self) -> LayerId {
        LayerId(self.data().as_ffi())
    }

    fn from_layer_id(id: LayerId) -> Self {
        Self::from(KeyData::from_ffi(id.0))
    }
}

// =====================================================================
// Globals / protocol init helpers
// =====================================================================

#[derive(Debug, thiserror::Error)]
pub enum InitError {
    #[error("registry init: {0}")]
    Registry(#[from] wayland_client::globals::GlobalError),
    #[error("bind {interface}: {source}")]
    Bind {
        interface: &'static str,
        #[source]
        source: BindError,
    },
}

pub fn bind_error(interface: &'static str) -> impl FnOnce(BindError) -> InitError {
    move |source| InitError::Bind { interface, source }
}

pub fn advertised<I>(
    bound: Result<I, BindError>,
    interface: &'static str,
) -> Result<Option<I>, InitError> {
    match bound {
        Ok(global) => Ok(Some(global)),
        Err(BindError::NotPresent) => Ok(None),
        Err(source) => Err(InitError::Bind { interface, source }),
    }
}

// =====================================================================
// Subsurface + SHM / dmabuf helpers
// =====================================================================

pub struct Subsurface(WlSubsurface);

impl Subsurface {
    fn create(
        subcompositor: &WlSubcompositor,
        surface: &WlSurface,
        parent: &WlSurface,
        qh: &QueueHandle<ClientState>,
    ) -> Self {
        Self(subcompositor.get_subsurface(surface, parent, qh, ()))
    }

    fn set_position(&self, x: i32, y: i32) {
        self.0.set_position(x, y);
    }

    fn place_above(&self, sibling: &WlSurface) {
        self.0.place_above(sibling);
    }

    /// Commits apply on this surface's own commit rather than the parent's.
    ///
    /// A synchronized subsurface only reaches the compositor when its parent
    /// commits, so the frame callbacks a FIFO swapchain throttles on never
    /// arrive and the second present blocks forever.
    fn set_desync(&self) {
        self.0.set_desync();
    }

    fn destroy(&self) {
        self.0.destroy();
    }
}

#[derive(Clone)]
pub struct ShmGlobal(WlShm);

impl ShmGlobal {
    pub(crate) const fn new(shm: WlShm) -> Self {
        Self(shm)
    }
}

impl ProvidesBoundGlobal<WlShm, 1> for ShmGlobal {
    fn bound_global(&self) -> Result<WlShm, GlobalError> {
        Ok(self.0.clone())
    }
}

pub fn new_slot_pool(shm: &ShmGlobal) -> Result<SlotPool, CreatePoolError> {
    SlotPool::new(POOL_INITIAL_BYTES, shm)
}

#[derive(Debug, thiserror::Error)]
pub enum DrawError {
    #[error("no ARGB8888 buffer can be {w}x{h}")]
    Extent { w: i32, h: i32 },
    #[error("shm buffer: {0}")]
    Buffer(#[from] CreateBufferError),
    #[error("{have} bytes of pixels for a buffer of {need}")]
    ShortPixels { have: usize, need: usize },
    #[error("the {w}x{h} damage at {x},{y} lies outside its frame")]
    Damage { x: i32, y: i32, w: i32, h: i32 },
}

pub fn draw_argb8888(
    pool: &mut SlotPool,
    w: i32,
    h: i32,
    fill: impl FnOnce(&mut [u8]) -> Result<(), DrawError>,
) -> Result<SlotBuffer, DrawError> {
    let extent = || DrawError::Extent { w, h };
    let stride = w.checked_mul(4).ok_or_else(extent)?;
    if stride <= 0 || h <= 0 {
        return Err(extent());
    }
    // The pool rounds slots up to a 64-byte boundary, so the canvas it hands
    // back can be longer than the buffer's pixel data. Trim it to what the
    // compositor will actually read.
    let len = (h as usize)
        .checked_mul(stride as usize)
        .ok_or_else(extent)?;
    let (buffer, canvas) = pool.create_buffer(w, h, stride, Format::Argb8888)?;
    fill(canvas.get_mut(..len).ok_or_else(extent)?)?;
    Ok(buffer)
}

pub fn draw_from_pixels(
    pool: &mut SlotPool,
    pixels: &[u8],
    w: i32,
    h: i32,
) -> Result<SlotBuffer, DrawError> {
    draw_argb8888(pool, w, h, |dst| {
        let need = dst.len();
        let drawn = pixels.get(..need).ok_or(DrawError::ShortPixels {
            have: pixels.len(),
            need,
        })?;
        dst.copy_from_slice(drawn);
        Ok(())
    })
}

pub fn damage_all(surface: &WlSurface) {
    surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
}

// =====================================================================
// Dmabuf buffer tracking
// =====================================================================

pub struct DmabufBuffer {
    buf: WlBuffer,
    registry: &'static DmabufRegistry,
}

impl DmabufBuffer {
    fn id(&self) -> ObjectId {
        self.buf.id()
    }

    /// Marks the buffer in-use until its next release.
    pub(crate) fn attach_to(&self, surface: &WlSurface) {
        self.registry.mark_attached(&self.id());
        surface.attach(Some(&self.buf), 0, 0);
    }
}

impl Drop for DmabufBuffer {
    fn drop(&mut self) {
        self.registry.retire(self.buf.clone());
    }
}

pub struct DmabufBuf {
    pub id: (u64, u64),
    pub w: i32,
    pub h: i32,
    pub stride: u32,
    pub modifier: u64,
    pub buf: DmabufBuffer,
}

#[derive(Clone, Copy)]
pub enum FrameBuffer<'a> {
    Shm(&'a SlotBuffer),
    Dmabuf(&'a DmabufBuffer),
}

impl FrameBuffer<'_> {
    pub(crate) fn attach_to(&self, surface: &WlSurface) -> Result<(), ActivateSlotError> {
        match self {
            Self::Shm(buf) => buf.attach_to(surface),
            Self::Dmabuf(buf) => {
                buf.attach_to(surface);
                Ok(())
            }
        }
    }
}

struct ManagedBuffer {
    id: ObjectId,
    released: bool,
    doomed: Option<WlBuffer>,
}

pub struct DmabufRegistry {
    managed: Mutex<Vec<ManagedBuffer>>,
    shutdown: Shutdown,
}

impl DmabufRegistry {
    pub(crate) const fn new(shutdown: Shutdown) -> Self {
        Self {
            managed: Mutex::new(Vec::new()),
            shutdown,
        }
    }

    fn adopt(&'static self, buf: WlBuffer) -> DmabufBuffer {
        self.managed.lock().push(ManagedBuffer {
            id: buf.id(),
            released: true,
            doomed: None,
        });
        DmabufBuffer {
            buf,
            registry: self,
        }
    }

    fn mark_attached(&self, id: &ObjectId) {
        let mut mgd = self.managed.lock();
        if let Some(m) = mgd.iter_mut().find(|m| &m.id == id) {
            m.released = false;
        }
    }

    pub(crate) fn is_idle(&self, buf: &DmabufBuffer) -> bool {
        let id = buf.id();
        self.managed
            .lock()
            .iter()
            .find(|m| m.id == id)
            .is_some_and(|m| m.released && m.doomed.is_none())
    }

    fn retire(&self, buf: WlBuffer) {
        let id = buf.id();
        let mut mgd = self.managed.lock();
        match mgd.iter().position(|m| m.id == id) {
            Some(pos) if mgd[pos].released => {
                mgd.swap_remove(pos);
                buf.destroy();
            }
            Some(pos) => mgd[pos].doomed = Some(buf),
            None => self.shutdown.fail(PlatformError::new(
                "dmabuf buffer",
                "an untracked buffer was dropped; its release may have been missed",
            )),
        }
        drop(mgd);
    }

    pub(crate) fn note_release(&self, buffer: &WlBuffer) {
        let id = buffer.id();
        let mut mgd = self.managed.lock();
        if let Some(pos) = mgd.iter().position(|m| m.id == id) {
            if mgd[pos].doomed.is_some() {
                if let Some(doomed) = mgd.swap_remove(pos).doomed {
                    doomed.destroy();
                }
            } else {
                mgd[pos].released = true;
            }
        }
    }
}

#[derive(Clone, Copy)]
pub struct DmabufPlane<'a> {
    pub(crate) fd: BorrowedFd<'a>,
    pub(crate) stride: u32,
    pub(crate) modifier: u64,
    pub(crate) w: i32,
    pub(crate) h: i32,
}

/// Create a dmabuf-backed `wl_buffer` from a single-plane fd.
pub fn create_dmabuf_buffer(
    reg: &'static DmabufRegistry,
    dmabuf: &ZwpLinuxDmabufV1,
    qh: &QueueHandle<ClientState>,
    plane: DmabufPlane<'_>,
) -> DmabufBuffer {
    let params: ZwpLinuxBufferParamsV1 = dmabuf.create_params(qh, ());
    params.add(
        plane.fd,
        0,
        0,
        plane.stride,
        (plane.modifier >> 32) as u32,
        (plane.modifier & 0xffff_ffff) as u32,
    );
    let buf = params.create_immed(
        plane.w,
        plane.h,
        DRM_FORMAT_ARGB8888,
        DmabufFlags::empty(),
        qh,
        (),
    );
    params.destroy();
    reg.adopt(buf)
}

// =====================================================================
// Compositor acknowledgements
// =====================================================================

/// The `wl_callback`s the app waits on: the `wl_surface.frame` of a commit
/// that carries a buffer, the `wl_display.sync` of one that empties the
/// surface.
pub struct Callbacks {
    armed: Mutex<Vec<(ObjectId, oneshot::Sender<()>)>>,
    closed: AtomicBool,
}

impl Callbacks {
    pub(crate) const fn new() -> Self {
        Self {
            armed: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        }
    }

    pub(crate) fn arm(&'static self, request: impl FnOnce() -> WlCallback) -> Acked {
        let (resolve, resolved) = oneshot::channel();
        let mut armed = self.armed.lock();
        if self.closed.load(Ordering::Acquire) {
            return Acked { resolved };
        }
        armed.push((request().id(), resolve));
        drop(armed);
        Acked { resolved }
    }

    /// Resolves the armed waiter for `id`. Returns `false` when no waiter was
    /// armed and the registry is still open.
    pub(crate) fn complete(&self, id: &ObjectId) -> bool {
        let mut armed = self.armed.lock();
        let Some(pos) = armed.iter().position(|(armed_id, _)| armed_id == id) else {
            return self.closed.load(Ordering::Acquire);
        };
        let (_, resolve) = armed.swap_remove(pos);
        drop(armed);
        let _ = resolve.send(());
        true
    }

    /// Releases every waiter, so no acknowledgement outlives the connection.
    pub(crate) fn close(&self) {
        let mut armed = self.armed.lock();
        self.closed.store(true, Ordering::Release);
        armed.clear();
        drop(armed);
    }
}

pub struct Acked {
    resolved: oneshot::Receiver<()>,
}

impl Acked {
    pub(crate) async fn wait(self) {
        let _ = self.resolved.await;
    }
}

// =====================================================================
// Overlay surfaces (safe SlotMap, sharing ClientState's globals)
// =====================================================================

struct PlatformSurface {
    surface: SurfaceRef,
    subsurface: Subsurface,
    visibility: Visibility,
    layer_actor: Option<LayerActor>,
    external: bool,
    overlay: Overlay,
}

impl Drop for PlatformSurface {
    fn drop(&mut self) {
        // Subsurface must be destroyed before its underlying wl_surface.
        self.subsurface.destroy();
        self.surface.destroy_in_place();
    }
}

pub struct OverlayGlobals {
    pub conn: Connection,
    pub qh: QueueHandle<ClientState>,
    pub compositor: WlCompositor,
    pub subcompositor: WlSubcompositor,
    pub shm: ShmGlobal,
    pub dmabuf: Option<ZwpLinuxDmabufV1>,
    pub viewporter: WpViewporter,
    pub root_surface: WlSurface,
}

pub struct Overlays {
    globals: OverlayGlobals,
    surfaces: SlotMap<SurfaceKey, PlatformSurface>,
    stack: Vec<SurfaceKey>,
    /// `Some` when software frames route through each surface's GPU paint
    /// worker (Vulkan WSI) instead of `wl_shm`.
    gpu: Option<Arc<Surfaces>>,
    scene: Scene,
}

impl Overlays {
    pub(crate) fn new(globals: OverlayGlobals) -> Self {
        Self {
            globals,
            surfaces: SlotMap::with_key(),
            stack: Vec::new(),
            gpu: None,
            scene: Scene::default(),
        }
    }

    pub(crate) fn install_gpu_paint(&mut self, gpu: Arc<Surfaces>) {
        self.gpu = Some(gpu);
    }

    fn apply_scene(&mut self, rt: &'static WlRuntime, ev: SceneEvent) {
        for effect in crate::scene::reduce(&mut self.scene, ev) {
            match effect {
                Effect::PlaceAbove { layer, below } => {
                    let layer = SurfaceKey::from_layer_id(layer);
                    let below = SurfaceKey::from_layer_id(below);
                    if let (Some(l), Some(b)) = (self.surfaces.get(layer), self.surfaces.get(below))
                    {
                        l.subsurface.place_above(b.surface.as_arg());
                    }
                }
                Effect::PinVideoBottom => rt.proxy().pin_video_bottom(),
                Effect::CommitParent => rt.client().request_present(),
            }
        }
        rt.client().wake();
    }

    fn build_actor(
        &self,
        rt: &'static WlRuntime,
        surface: &WlSurface,
        viewport: &wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport,
        visibility: Visibility,
    ) -> std::io::Result<LayerActor> {
        let backend = self
            .gpu
            .as_ref()
            .map_or(LayerBackend::Shm, |ctx| LayerBackend::Gpu(Arc::clone(ctx)));
        let layer = LayerSurface::new(self.globals.conn.clone(), surface.clone(), viewport.clone());
        LayerActor::new(
            backend,
            crate::layer_actor::LayerDeps {
                rt,
                qh: self.globals.qh.clone(),
                shm: self.globals.shm.clone(),
                dmabuf: self.globals.dmabuf.clone(),
            },
            layer,
            window_viewport(rt),
            visibility,
        )
    }
}

fn lock(rt: &WlRuntime) -> Option<parking_lot::MutexGuard<'_, Overlays>> {
    rt.try_overlays().map(Mutex::lock)
}

pub fn alloc_surface(
    rt: &'static WlRuntime,
    overlay: Overlay,
) -> Result<SurfaceHandle, AllocError> {
    let mut st = lock(rt).ok_or(AllocError::Uninitialized)?;
    let placement = rt
        .window()
        .window_extent()
        .map(|extent| covered(overlay, extent))
        .transpose()
        .map_err(AllocError::backend)?;

    let surface = st.globals.compositor.create_surface(&st.globals.qh, ());
    // Empty input region on subsurface — keystrokes/clicks go to parent only.
    let empty = st.globals.compositor.create_region(&st.globals.qh, ());
    surface.set_input_region(Some(&empty));
    empty.destroy();

    let viewport = st
        .globals
        .viewporter
        .get_viewport(&surface, &st.globals.qh, ());
    surface.commit();

    let actor = st
        .build_actor(rt, &surface, &viewport, Visibility::Hidden)
        .map_err(AllocError::backend)?;
    let subsurface = Subsurface::create(
        &st.globals.subcompositor,
        &surface,
        &st.globals.root_surface,
        &st.globals.qh,
    );
    subsurface.set_position(0, 0);

    let entry = PlatformSurface {
        surface: SurfaceRef::new(surface, viewport),
        subsurface,
        visibility: Visibility::Hidden,
        layer_actor: Some(actor),
        external: false,
        overlay,
    };
    if let Some(placement) = &placement {
        place(&entry, placement);
    }

    let key = st.surfaces.insert(entry);
    st.apply_scene(rt, SceneEvent::LayerAdded(key.to_layer_id()));
    match overlay {
        Overlay::Web => st.stack.insert(0, key),
        Overlay::Shell => st.stack.push(key),
    }
    let order = st.stack.iter().map(|k| k.to_layer_id()).collect();
    st.apply_scene(rt, SceneEvent::Order(order));
    drop(st);
    rt.client().request_present();
    Ok(key.to_handle())
}

pub fn free_surface(rt: &'static WlRuntime, handle: SurfaceHandle) -> Result<(), DetachError> {
    let key = SurfaceKey::from_handle(handle);
    // Shut the actor down before holding the lock across teardown: Vulkan WSI
    // swapchain teardown dispatches Wayland events and must not contend with
    // the overlays lock.
    let actor = {
        let Some(mut st) = lock(rt) else {
            return Ok(());
        };
        st.surfaces.get_mut(key).and_then(|s| s.layer_actor.take())
    };
    let joined = actor.map_or(Ok(()), LayerActor::shutdown);

    {
        let Some(mut st) = lock(rt) else {
            return joined;
        };
        st.stack.retain(|&k| k != key);
        // Update the scene before tearing down wl objects.
        st.apply_scene(rt, SceneEvent::LayerRemoved(key.to_layer_id()));
        st.surfaces.remove(key);
    }
    rt.client().wake();
    joined
}

pub fn set_visibility(
    rt: &'static WlRuntime,
    handle: SurfaceHandle,
    visibility: Visibility,
) -> VisibilityCommit {
    let key = SurfaceKey::from_handle(handle);
    let Some(mut st) = lock(rt) else {
        return VisibilityCommit::issued(visibility, Ack::immediate());
    };
    let Some(s) = st.surfaces.get_mut(key) else {
        return VisibilityCommit::issued(visibility, Ack::immediate());
    };
    s.visibility = visibility;
    let Some(actor) = s.layer_actor.as_ref() else {
        return VisibilityCommit::issued(visibility, Ack::immediate());
    };
    let commit = actor.apply_visibility(visibility);
    drop(st);
    rt.client().request_present();
    commit
}

/// Marks the surface external, desynchronizes it, and hands back its swapchain
/// target.
pub fn window_target(
    rt: &'static WlRuntime,
    handle: SurfaceHandle,
) -> Option<jfn_gpu_paint::WindowTarget> {
    let key = SurfaceKey::from_handle(handle);
    let mut st = lock(rt)?;
    let s = st.surfaces.get_mut(key)?;
    s.external = true;
    s.subsurface.set_desync();
    let target = s.surface.window_target();
    drop(st);
    rt.client().wake();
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

pub fn present<'a>(
    rt: &'static WlRuntime,
    handle: SurfaceHandle,
    frame: PaintFrame<'a>,
) -> Result<Presented, PaintFrame<'a>> {
    let key = SurfaceKey::from_handle(handle);
    let Some(st) = lock(rt) else {
        return Err(frame);
    };
    let Some(s) = st.surfaces.get(key) else {
        return Err(frame);
    };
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

pub fn on_configure(rt: &'static WlRuntime) -> Result<(), Unrepresentable> {
    let Some(ext) = rt.window().window_extent() else {
        return Ok(());
    };
    let Some(st) = lock(rt) else {
        return Ok(());
    };
    for &key in &st.stack {
        if let Some(s) = st.surfaces.get(key) {
            place(s, &covered(s.overlay, ext)?);
        }
    }
    drop(st);
    rt.client().wake();
    Ok(())
}

// =====================================================================
// Placement helpers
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
    s.subsurface.set_position(0, c.top);
    s.surface.set_destination(c.lw, c.lh);
    if let Some(actor) = s.layer_actor.as_ref() {
        actor.resize(c.lw, c.lh, c.pw, c.ph);
    }
}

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

fn accepts(
    rt: &'static WlRuntime,
    s: &PlatformSurface,
) -> Option<crate::window_state::PublishedWindow> {
    if !s.visibility.is_shown() || s.external {
        return None;
    }
    rt.window().window_extent()
}
