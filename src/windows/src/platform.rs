//! Windows platform helpers: the system scale and the boot-geometry clamp.
//!
//! The window itself, its state and its mode live in [`crate::host_window`].

use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};
use windows::Win32::UI::HiDpi::GetDpiForSystem;

use jfn_platform_abi::geometry::{
    Bounds, ClampError, PlacedGeometry, WindowGeometry, clamp_to_screen,
};

use jfn_platform_abi::{Scale, WindowStateError};

use crate::monitor::Monitor;

pub(crate) fn win_display_scale() -> Result<Scale, WindowStateError> {
    crate::scale::scale_from_dpi(unsafe { GetDpiForSystem() }).ok_or(WindowStateError::ZeroDpi)
}

pub(crate) fn win_clamp_window_geometry(g: &WindowGeometry) -> Result<PlacedGeometry, ClampError> {
    clamp_to_screen(g, Monitor::find, || primary_work_bounds().map(Some))
}

/// The primary monitor's work area, from `MonitorFromPoint` at the origin
/// (which the primary monitor always contains) and `GetMonitorInfoW`.
fn primary_work_bounds() -> Result<Bounds, ClampError> {
    let primary = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
    let work = Monitor::of(primary)
        .map_err(|_| ClampError::WorkArea)?
        .work_area();
    let vw = work.right - work.left;
    let vh = work.bottom - work.top;
    Ok(Bounds { w: vw, h: vh })
}
