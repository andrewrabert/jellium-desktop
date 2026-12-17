//! Sampling the host window: the extent, placement and mode Win32 reports
//! for it, and the [`WindowSource`] that reads the latest sample.

use jfn_platform_abi::{
    AppCreatedWindow, BootGeometry, PhysicalSize, WindowExtent, WindowPlacement, WindowPos,
    WindowSource, WindowState, WindowStateError,
};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{ClientToScreen, MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::UI::HiDpi::{
    GetAwarenessFromDpiAwarenessContext, GetDpiForWindow, GetThreadDpiAwarenessContext,
    GetWindowDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetClientRect, GetWindowLongPtrW, GetWindowRect, IsZoomed, WINDOW_STYLE, WS_CAPTION,
    WS_THICKFRAME,
};

use crate::host_window::HostWindow;
use crate::monitor::Monitor;
use crate::scale::ClientExtentError;

/// One sample of the window, as published on the host window's `watch`.
#[derive(Clone)]
pub(crate) struct Sample {
    pub(crate) state: WindowState,
    pub(crate) placement: WindowPlacement,
}

/// True when the window has neither `WS_CAPTION` nor `WS_THICKFRAME`: the
/// style fullscreen leaves, and no windowed style this backend sets.
pub(crate) fn is_fullscreen(hwnd: HWND) -> bool {
    let style = WINDOW_STYLE(unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32);
    (style & (WS_CAPTION | WS_THICKFRAME)).0 == 0
}

/// The window's current state, or `None` while its client area is empty
/// (minimized, or not yet sized).
pub(crate) fn sample(hwnd: HWND) -> Result<Option<Sample>, WindowStateError> {
    let mut rc = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rc) }.map_err(|_| ClientExtentError::ClientRect)?;
    let client = PhysicalSize {
        w: rc.right - rc.left,
        h: rc.bottom - rc.top,
    };
    if client.w <= 0 || client.h <= 0 {
        return Ok(None);
    }
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let extent = crate::scale::extent(client, dpi)?;
    let fullscreen = is_fullscreen(hwnd);
    let placement = window_placement(hwnd)?;
    let state = WindowState {
        extent,
        position: Some(placement.position()),
        maximized: !fullscreen && unsafe { IsZoomed(hwnd) }.as_bool(),
        fullscreen,
        web_top: 0,
        basis: jfn_platform_abi::WindowBasis::FIXED,
    };
    Ok(Some(Sample { state, placement }))
}

/// Window position relative to the monitor's working area (excludes the
/// taskbar), in physical pixels: the coordinate system the boot geometry's
/// position uses.
fn window_placement(hwnd: HWND) -> Result<WindowPlacement, WindowStateError> {
    let mut wr = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut wr) }.map_err(|_| WindowStateError::WindowRect)?;
    let monitor = Monitor::of(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) })
        .map_err(|_| WindowStateError::MonitorInfo)?;
    let work = monitor.work_area();
    Ok(WindowPlacement::new(
        monitor.name().map_err(|_| WindowStateError::MonitorInfo)?,
        WindowPos {
            x: wr.left - work.left,
            y: wr.top - work.top,
        },
    ))
}

/// The client size, the client origin in screen coordinates, the window rect,
/// the DPI the extent was built from, and the DPI awareness of both the window
/// and this thread.
pub(crate) fn log_sample(hwnd: HWND, extent: WindowExtent) -> Result<(), WindowStateError> {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let physical = extent.physical();
    let logical = extent.logical();
    let mut origin = POINT::default();
    unsafe { ClientToScreen(hwnd, &mut origin) }
        .ok()
        .map_err(|_| WindowStateError::ClientRect)?;
    let mut wr = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut wr) }.map_err(|_| WindowStateError::WindowRect)?;
    let window_awareness =
        unsafe { GetAwarenessFromDpiAwarenessContext(GetWindowDpiAwarenessContext(hwnd)) }.0;
    let thread_awareness =
        unsafe { GetAwarenessFromDpiAwarenessContext(GetThreadDpiAwarenessContext()) }.0;
    tracing::debug!(
        target: "platform",
        "window sample: client={}x{} client_origin=({},{}) window=({},{},{},{}) \
         dpi={} logical={}x{} window_awareness={} thread_awareness={}",
        physical.w, physical.h, origin.x, origin.y,
        wr.left, wr.top, wr.right, wr.bottom,
        dpi, logical.w, logical.h, window_awareness, thread_awareness,
    );
    Ok(())
}

impl WindowSource for HostWindow {
    fn window_state(&self) -> Result<WindowState, WindowStateError> {
        Ok(self.sample()?.state)
    }

    fn window_placement(&self) -> Result<Option<WindowPlacement>, WindowStateError> {
        Ok(Some(self.sample()?.placement))
    }
}

impl AppCreatedWindow for HostWindow {
    /// `MpvHost::prepare` creates the window at this geometry, so the seed
    /// must land before it runs.
    fn seed_boot_geometry(&self, g: &BootGeometry) {
        self.seed(g);
    }
}
