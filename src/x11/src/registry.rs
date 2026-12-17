//! Owned surface arena and capability newtypes.
//!
//! # Ownership
//!
//! Each overlay's window is created once and immediately split into two
//! capability handles that never travel together again:
//!
//! - [`StructureSurface`] — place / size / map / restack / override-redirect /
//!   destroy. Held only by the geometry thread (see [`crate::geometry`]); it is
//!   the sole writer of overlay structure. Its ops run on the geometry
//!   connection.
//! - [`ContentSurface`] — pixel upload only (SHM `PutImage` / GPU present). Moved
//!   into the surface's [`OverlayActor`]; it CANNOT configure geometry.
//!
//! The shared [`SurfaceRegistry`] is a generational arena keyed by
//! [`SurfaceId`]; a freed slot's id can never resolve to its reused successor
//! (slotmap generation check). CEF-facing ops update desired/content state in
//! [`Overlays`] and request a resync; the geometry thread is the sole consumer.

use std::sync::Arc;

use parking_lot::Mutex;
use slotmap::{Key, KeyData, SlotMap, new_key_type};
use tokio::sync::{Notify, watch};
use x11rb::errors::ConnectionError;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt as _, Gcontext, StackMode, Window,
};
use x11rb::rust_connection::RustConnection;

use jfn_color::Rgb;
use jfn_platform_abi::{Overlay, SurfaceHandle, Visibility};

use crate::overlay_actor::OverlayActor;
use crate::x11_state::PaintServices;

new_key_type! {
    /// Opaque generational id for one overlay surface. Packs into the ABI
    /// [`SurfaceHandle`] and survives round-trips through CEF's `void*` slot.
    pub struct SurfaceId;
}

impl SurfaceId {
    pub fn to_handle(self) -> SurfaceHandle {
        SurfaceHandle::from_id(self.data().as_ffi())
    }

    pub fn from_handle(h: SurfaceHandle) -> Self {
        Self::from(KeyData::from_ffi(h.id()))
    }
}

/// Structure capability over one overlay window. Held by the geometry thread;
/// every method runs on the geometry connection. This is the ONLY type that may
/// issue `configure_window` / map / unmap against an overlay.
pub struct StructureSurface {
    window: Window,
}

impl StructureSurface {
    pub(crate) const fn window(&self) -> Window {
        self.window
    }

    /// Place + size in one request so the overlay never lands at a mismatched
    /// intermediate rect between two separate configures.
    pub(crate) fn place_and_size(
        &self,
        conn: &RustConnection,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> Result<(), ConnectionError> {
        let aux = ConfigureWindowAux::new()
            .x(x)
            .y(y)
            .width(w.max(1).cast_unsigned())
            .height(h.max(1).cast_unsigned());
        conn.configure_window(self.window, &aux)?;
        Ok(())
    }

    pub(crate) fn map(&self, conn: &RustConnection) -> Result<(), ConnectionError> {
        conn.map_window(self.window)?;
        Ok(())
    }

    pub(crate) fn unmap(&self, conn: &RustConnection) -> Result<(), ConnectionError> {
        conn.unmap_window(self.window)?;
        Ok(())
    }

    /// Stack this window immediately above `sibling`.
    pub(crate) fn restack_above(
        &self,
        conn: &RustConnection,
        sibling: Window,
    ) -> Result<(), ConnectionError> {
        let aux = ConfigureWindowAux::new()
            .sibling(sibling)
            .stack_mode(StackMode::ABOVE);
        conn.configure_window(self.window, &aux)?;
        Ok(())
    }

    /// Raise to the top of the stack (no sibling).
    pub(crate) fn raise(&self, conn: &RustConnection) -> Result<(), ConnectionError> {
        let aux = ConfigureWindowAux::new().stack_mode(StackMode::ABOVE);
        conn.configure_window(self.window, &aux)?;
        Ok(())
    }

    pub(crate) fn set_override_redirect(
        &self,
        conn: &RustConnection,
        v: bool,
    ) -> Result<(), ConnectionError> {
        conn.unmap_window(self.window)?;
        let aux = ChangeWindowAttributesAux::new().override_redirect(u32::from(v));
        conn.change_window_attributes(self.window, &aux)?;
        Ok(())
    }

    /// Destroy the window. Consumes the handle so structure teardown happens
    /// exactly once.
    pub(crate) fn destroy(self, conn: &RustConnection) -> Result<(), ConnectionError> {
        conn.destroy_window(self.window)?;
        Ok(())
    }
}

/// Content capability over one overlay window: the window + its GC, usable for
/// pixel upload only. Exposes the raw ids the SHM/GPU present paths need but no
/// structure op — the sole-writer grep guard (see the test at the bottom of
/// [`crate::geometry`]) asserts no `configure_window` reaches a content module.
pub struct ContentSurface {
    window: Window,
    gc: Gcontext,
}

// Raw server ids; the surface is moved onto the actor thread.
unsafe impl Send for ContentSurface {}

impl ContentSurface {
    pub(crate) const fn window(&self) -> Window {
        self.window
    }

    pub(crate) const fn gc(&self) -> Gcontext {
        self.gc
    }

    /// Free the GC on the content connection. Called from the actor's teardown.
    pub(crate) fn free_gc(&self, conn: &RustConnection) -> Result<(), ConnectionError> {
        conn.free_gc(self.gc)?;
        Ok(())
    }
}

/// Build both capability handles from a freshly-created window + GC. This is
/// the single split point; no caller retains the raw `(window, gc)` pair.
pub const fn split_capabilities(
    window: Window,
    gc: Gcontext,
) -> (StructureSurface, ContentSurface) {
    (StructureSurface { window }, ContentSurface { window, gc })
}

/// Who puts pixels into a surface's window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presenter {
    /// The surface's content actor.
    Actor,
    /// The holder of the target `Platform::surface_window_target` gave out.
    /// The geometry thread gives the window an empty `XShape` input region and
    /// issues no `GrabButton` on it.
    TargetHolder,
}

pub struct SurfaceRecord {
    pub(crate) actor: OverlayActor,
    pub(crate) paint: Arc<PaintServices>,
    pub(crate) overlay: Overlay,
    pub(crate) visibility: Visibility,
    pub(crate) presenter: Presenter,
    pub(crate) window: Option<Window>,
    pub(crate) target_ready: Vec<Box<dyn FnOnce() + Send>>,
    pub(crate) top_physical: i32,
}

pub struct SurfaceRegistry {
    surfaces: SlotMap<SurfaceId, SurfaceRecord>,
}

impl SurfaceRegistry {
    fn new() -> Self {
        Self {
            surfaces: SlotMap::with_key(),
        }
    }

    pub(crate) fn insert(&mut self, record: SurfaceRecord) -> SurfaceId {
        self.surfaces.insert(record)
    }

    pub(crate) fn get(&self, id: SurfaceId) -> Option<&SurfaceRecord> {
        self.surfaces.get(id)
    }

    pub(crate) fn get_mut(&mut self, id: SurfaceId) -> Option<&mut SurfaceRecord> {
        self.surfaces.get_mut(id)
    }

    /// Remove and return the record, invalidating the public id.
    pub(crate) fn remove(&mut self, id: SurfaceId) -> Option<SurfaceRecord> {
        self.surfaces.remove(id)
    }

    pub(crate) fn overlays(&self) -> Vec<(SurfaceId, Overlay, Arc<PaintServices>)> {
        self.surfaces
            .iter()
            .map(|(id, record)| (id, record.overlay, Arc::clone(&record.paint)))
            .collect()
    }

    pub(crate) fn drain(&mut self) -> impl Iterator<Item = SurfaceRecord> + use<> {
        std::mem::take(&mut self.surfaces)
            .into_iter()
            .map(|(_, record)| record)
    }
}

pub struct Overlays {
    surfaces: Mutex<SurfaceRegistry>,
    requested: Mutex<u64>,
    applied: watch::Sender<u64>,
    resync: Notify,
    theme_color: watch::Sender<watch::Receiver<Rgb>>,
}

impl Overlays {
    pub(crate) fn new() -> Self {
        Self {
            surfaces: Mutex::new(SurfaceRegistry::new()),
            requested: Mutex::new(0),
            applied: watch::Sender::new(0),
            resync: Notify::new(),
            theme_color: watch::Sender::new(watch::channel(Rgb::from_packed(0)).1),
        }
    }

    pub(crate) const fn surfaces(&self) -> &Mutex<SurfaceRegistry> {
        &self.surfaces
    }

    pub(crate) fn request_resync(&self) -> u64 {
        let ticket = {
            let mut requested = self.requested.lock();
            *requested += 1;
            *requested
        };
        self.resync.notify_one();
        ticket
    }

    pub(crate) async fn resync_requested(&self) {
        self.resync.notified().await;
    }

    pub(crate) fn requested(&self) -> u64 {
        *self.requested.lock()
    }

    /// Announce that every ticket up to `mark` has been applied and round-tripped.
    /// Called only by the geometry thread.
    pub(crate) fn publish_applied(&self, mark: u64) {
        self.applied.send_if_modified(|applied| {
            if mark > *applied {
                *applied = mark;
                true
            } else {
                false
            }
        });
    }

    /// Resolves once the geometry thread has applied `ticket`.
    ///
    /// The requester awaits it on the runtime it already runs on. The receiver
    /// reads the mark current at the time it asks, so a mark published before or
    /// during the subscription is never missed.
    pub(crate) fn applied(&self, ticket: u64) -> impl Future<Output = ()> + Send + use<> {
        let mut applied = self.applied.subscribe();
        async move {
            while *applied.borrow_and_update() < ticket {
                if applied.changed().await.is_err() {
                    return;
                }
            }
        }
    }

    pub(crate) fn follow_theme_color(&self, theme_color: watch::Receiver<Rgb>) {
        self.theme_color.send_replace(theme_color);
    }

    pub(crate) fn followed_theme_color(&self) -> watch::Receiver<watch::Receiver<Rgb>> {
        let mut followed = self.theme_color.subscribe();
        followed.mark_changed();
        followed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surface_id_handle_round_trips() {
        let mut sm: SlotMap<SurfaceId, u32> = SlotMap::with_key();
        let id = sm.insert(7);
        let handle = id.to_handle();
        assert_eq!(SurfaceId::from_handle(handle), id);
    }

    #[test]
    fn freed_handle_cannot_reach_successor() {
        let mut sm: SlotMap<SurfaceId, u32> = SlotMap::with_key();
        let a = sm.insert(1);
        let a_handle = a.to_handle();
        sm.remove(a);
        let b = sm.insert(2);
        // Reused slot, distinct generation → distinct id.
        assert_ne!(a, b);
        // A's stale handle resolves to nothing, never to B.
        let stale = SurfaceId::from_handle(a_handle);
        assert!(sm.get(stale).is_none());
        assert_eq!(sm.get(b), Some(&2));
    }

    // Sole-writer guard: content modules must never issue `configure_window`
    // against an overlay. Only the structure owner (this module's
    // `StructureSurface`) and the geometry thread may. A textual guard is enough
    // to catch an accidental configure creeping back into a content path.
    #[test]
    fn content_modules_do_not_configure_overlays() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
        for file in ["surface.rs", "overlay_actor.rs"] {
            let path = format!("{dir}/{file}");
            let src = std::fs::read_to_string(&path).unwrap_or_default();
            assert!(
                !src.contains("configure_window"),
                "{file} must not configure overlay windows (structure is owned by the geometry thread)"
            );
        }
    }
}
