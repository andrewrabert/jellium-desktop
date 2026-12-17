use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;

use arc_swap::ArcSwap;
use jfn_gpu_paint::WindowTarget;
use memmap2::MmapMut;
use x11rb::errors::ConnectError;
use x11rb::protocol::shm;
use x11rb::protocol::sync::Counter;
use x11rb::protocol::xproto::{Atom, Colormap, Visualid, Window};
use x11rb::rust_connection::RustConnection;

use crate::paint::PaintTier;

/// The X server of the user's session, as `DISPLAY` names it before the mpv
/// proxy repoints the variable at itself.
#[derive(Clone, Debug)]
pub struct RealDisplay(Option<String>);

impl RealDisplay {
    pub fn from_env() -> Self {
        Self(std::env::var("DISPLAY").ok())
    }

    pub fn connect(&self) -> Result<(RustConnection, usize), ConnectError> {
        RustConnection::connect(self.0.as_deref())
    }
}

/// The number of a screen on the display, counted from 0.
#[derive(Copy, Clone, Debug)]
pub struct ScreenNumber(u8);

impl TryFrom<usize> for ScreenNumber {
    type Error = std::num::TryFromIntError;

    fn try_from(index: usize) -> Result<Self, Self::Error> {
        Ok(Self(u8::try_from(index)?))
    }
}

impl From<ScreenNumber> for usize {
    fn from(screen: ScreenNumber) -> Self {
        Self::from(screen.0)
    }
}

impl From<ScreenNumber> for i32 {
    fn from(screen: ScreenNumber) -> Self {
        Self::from(screen.0)
    }
}

impl std::fmt::Display for ScreenNumber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Owns one MIT-SHM segment plus its mapping. Two per surface so the renderer
/// can double-buffer.
pub struct ShmBuffer {
    seg: shm::Seg,
    map: Option<MmapMut>,
    w: i32,
    h: i32,
}

impl ShmBuffer {
    pub const fn empty() -> Self {
        Self {
            seg: 0,
            map: None,
            w: 0,
            h: 0,
        }
    }

    /// The segment registered with the server, or 0 while unmapped.
    pub const fn seg(&self) -> shm::Seg {
        self.seg
    }

    pub const fn is_mapped(&self) -> bool {
        self.map.is_some()
    }

    pub const fn dims(&self) -> (i32, i32) {
        (self.w, self.h)
    }

    /// The live mapping, or an empty slice while unmapped.
    pub fn pixels_mut(&mut self) -> &mut [u8] {
        self.map.as_mut().map_or(&mut [], |m| &mut m[..])
    }

    /// Replaces the mapping; the caller detaches the previous segment first.
    pub fn set(&mut self, seg: shm::Seg, map: MmapMut, w: i32, h: i32) {
        self.seg = seg;
        self.map = Some(map);
        self.w = w;
        self.h = h;
    }

    /// Unmaps and returns the buffer to its empty state.
    pub fn clear(&mut self) {
        *self = Self::empty();
    }
}

impl Default for ShmBuffer {
    fn default() -> Self {
        Self::empty()
    }
}

#[derive(Copy, Clone)]
pub struct Atoms {
    pub net_wm_window_type: Atom,
    pub net_wm_window_type_normal: Atom,
    pub net_wm_state: Atom,
    pub net_wm_state_skip_taskbar: Atom,
    pub net_wm_state_skip_pager: Atom,
    pub net_wm_state_fullscreen: Atom,
    pub net_wm_state_maximized_vert: Atom,
    pub net_wm_state_maximized_horz: Atom,
    pub wm_protocols: Atom,
    pub wm_delete_window: Atom,
    pub net_wm_sync_request: Atom,
    pub net_wm_sync_request_counter: Atom,
    pub cardinal: Atom,
    pub motif_wm_hints: Atom,
    pub net_active_window: Atom,
    pub clipboard: Atom,
    pub primary: Atom,
    pub targets: Atom,
    pub timestamp: Atom,
    pub utf8_string: Atom,
    pub text: Atom,
    pub text_plain_utf8: Atom,
    pub incr: Atom,
    /// The property a conversion is delivered into.
    pub jfn_selection: Atom,
}

#[derive(Copy, Clone, Debug)]
pub enum ResizeSync {
    Unadvertised,
    Advertised { counter: Counter },
}

/// The app's host window on the real display, and the geometry the geometry
/// thread last published for it.
pub struct HostServices {
    pub screen: ScreenNumber,
    pub root: Window,
    /// App-owned WM-managed top-level; carries the identity/title and owns
    /// fullscreen.
    pub toplevel: Window,
    /// App-owned child of [`Self::toplevel`] filling its client area at the
    /// bottom of the stack; mpv embeds into it via `--wid`.
    pub video_host: Window,
    pub atoms: Atoms,
    pub sync: ResizeSync,
    pub parent: ArcSwap<PublishedParent>,
    /// Bottom-to-top live overlay windows, republished by the geometry thread
    /// on every create/destroy for the cursor thread.
    pub overlay_windows: ArcSwap<Vec<Window>>,
}

/// What overlays are painted with: the connections they are drawn over, the
/// visual their windows have and the tier their frames take.
pub struct PaintServices {
    pub tier: PaintTier,
    pub screen: ScreenNumber,
    /// Carries the content requests, the cursor and fullscreen.
    pub control: Arc<RustConnection>,
    /// Carries input, the selections and the GPU swapchains.
    pub input: Arc<xcb::Connection>,
    pub argb_visual: Visualid,
    pub argb_depth: u8,
    pub colormap: Colormap,
}

#[derive(Copy, Clone, Debug, thiserror::Error)]
#[error("the input connection has no native handle")]
pub struct NoNativeHandle;

impl PaintServices {
    /// The swapchain target `window` is.
    pub fn window_target(&self, window: Window) -> Result<WindowTarget, NoNativeHandle> {
        Ok(WindowTarget::Xcb {
            connection: NonNull::new(self.input.get_raw_conn().cast::<c_void>())
                .ok_or(NoNativeHandle)?,
            window,
            screen: self.screen.into(),
            visual: self.argb_visual,
        })
    }
}

#[derive(Copy, Clone, Debug)]
pub struct PublishedParent {
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: i32,
    pub height: i32,
    pub fullscreen: bool,
    pub maximized: bool,
    pub scale: jfn_platform_abi::Scale,
}

#[derive(Debug, thiserror::Error)]
#[error("already initialized")]
pub struct AlreadyInitialized;
