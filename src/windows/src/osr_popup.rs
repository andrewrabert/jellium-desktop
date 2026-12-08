use std::ffi::c_int;

use jfn_platform_abi::{OsrPopupSurface, PaintFrame, Presented, SurfaceHandle};

use crate::host_window::HostWindow;
use crate::render::Part;

impl OsrPopupSurface for HostWindow {
    fn show(&self, s: SurfaceHandle, x: c_int, y: c_int, _lw: c_int, _lh: c_int) {
        let placed = self
            .scale()
            .map_err(crate::render::PopupPlaceError::from)
            .and_then(|scale| crate::render::popup_show(s, scale, x, y));
        if let Err(e) = placed {
            tracing::error!(target: "platform", "{e}; popup left unplaced");
        }
    }

    fn hide(&self, s: SurfaceHandle) {
        crate::render::popup_hide(s);
    }

    fn present<'a>(
        &self,
        s: SurfaceHandle,
        frame: PaintFrame<'a>,
        _lw: c_int,
        _lh: c_int,
    ) -> Result<Presented, PaintFrame<'a>> {
        crate::render::present(s, Part::Popup, frame)
    }
}
