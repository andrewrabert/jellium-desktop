use std::ffi::c_int;

use jfn_platform_abi::{OsrPopupSurface, PaintFrame, Presented, SurfaceHandle};

use crate::host_window::HostWindow;
use crate::render::Part;

impl OsrPopupSurface for HostWindow {
    fn show(&self, s: SurfaceHandle, x: c_int, y: c_int, _lw: c_int, _lh: c_int) {
        self.renderer.popup_show(s, self.scale(), x, y);
    }

    fn hide(&self, s: SurfaceHandle) {
        self.renderer.popup_hide(s);
    }

    fn present<'a>(
        &self,
        s: SurfaceHandle,
        frame: PaintFrame<'a>,
        _lw: c_int,
        _lh: c_int,
    ) -> Result<Presented, PaintFrame<'a>> {
        self.renderer.present(s, Part::Popup, frame)
    }
}
