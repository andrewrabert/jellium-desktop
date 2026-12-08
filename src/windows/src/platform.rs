//! Windows platform helpers: the system scale and the boot-geometry clamp.
//!
//! The window itself, its state and its mode live in [`crate::host_window`].

use std::ffi::c_void;

use windows::Win32::Foundation::RECT;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::{
    SPI_GETWORKAREA, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};

use jfn_platform_abi::geometry::{
    Bounds, ClampError, PlacedGeometry, WindowGeometry, clamp_to_screen,
};

use crate::monitor::Monitor;

pub(crate) fn win_display_scale() -> jfn_platform_abi::Scale {
    crate::scale::report_dpi("GetDpiForSystem", unsafe { GetDpiForSystem() })
}

pub(crate) fn win_early_init() {}

pub(crate) fn win_clamp_window_geometry(g: &WindowGeometry) -> Result<PlacedGeometry, ClampError> {
    clamp_to_screen(g, Monitor::find, || primary_work_bounds().map(Some))
}

fn primary_work_bounds() -> Result<Bounds, ClampError> {
    let mut work = RECT::default();
    unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut RECT as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .map_err(|_| ClampError::WorkArea)?;
    let vw = work.right - work.left;
    let vh = work.bottom - work.top;
    Ok(Bounds { w: vw, h: vh })
}
