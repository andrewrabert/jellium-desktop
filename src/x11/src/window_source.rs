//! Native [`WindowSource`]: the X11 backend owns the toplevel, so live
//! geometry comes from the geometry thread's state, not mpv ingest.

use jfn_platform_abi::{
    AppCreatedWindow, BootGeometry, PhysicalSize, ResizeGate, WindowPos, WindowSource, WindowState,
    WindowStateError,
};

use crate::mpv_host::X11MpvHost;

impl WindowSource for X11MpvHost {
    fn window_state(&self) -> Result<WindowState, WindowStateError> {
        let parent = self
            .services()
            .ok_or(WindowStateError::NoWindow)?
            .parent
            .load();
        let extent = crate::scale::extent(
            PhysicalSize {
                w: parent.width,
                h: parent.height,
            },
            parent.scale,
        )?;
        Ok(WindowState {
            extent,
            position: Some(WindowPos {
                x: parent.origin_x,
                y: parent.origin_y,
            }),
            maximized: parent.maximized,
            fullscreen: parent.fullscreen,
            web_top: 0,
            basis: jfn_platform_abi::WindowBasis::FIXED,
        })
    }
}

impl AppCreatedWindow for X11MpvHost {
    /// The window is created at this geometry, so the seed must land before
    /// [`jfn_platform_abi::MpvHost::ensure_host_window`] runs.
    fn seed_boot_geometry(&self, g: &BootGeometry) {
        *self.boot.lock() = Some(g.clone());
    }
}

/// Captures the published parent size when a transition begins, so a
/// stale-size frame is dropped until the window settles.
impl ResizeGate for X11MpvHost {
    fn begin(&self) {
        let Some(host) = self.services() else {
            tracing::warn!(target: "Platform", "no published geometry; nothing to gate");
            return;
        };
        let parent = host.parent.load();
        self.resize
            .lock()
            .begin_capturing((parent.width, parent.height));
    }

    /// Ends the gate only; the geometry thread is the sole owner of overlay
    /// structure, so nothing is re-applied here.
    fn end(&self) {
        self.resize.lock().end();
    }

    fn in_transition(&self) -> bool {
        self.resize.lock().in_transition()
    }

    fn set_expected(&self, size: PhysicalSize) {
        self.resize.lock().set_expected((size.w, size.h));
    }
}
