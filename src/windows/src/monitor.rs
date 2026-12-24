use jfn_gpu_paint::RefreshRate;
use jfn_platform_abi::geometry::{Bounds, ClampError, MpvScreen, ScreenName, TargetScreen};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW,
    HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MONITORINFOEXW,
    MonitorFromPoint, MonitorFromWindow,
};
use windows::core::{BOOL, PCWSTR};

pub(crate) struct Monitor {
    handle: HMONITOR,
    info: MONITORINFOEXW,
}

impl Monitor {
    pub(crate) fn of(handle: HMONITOR) -> windows::core::Result<Monitor> {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        unsafe { GetMonitorInfoW(handle, std::ptr::from_mut(&mut info).cast::<MONITORINFO>()) }
            .ok()?;
        Ok(Monitor { handle, info })
    }

    pub(crate) fn handle(&self) -> HMONITOR {
        self.handle
    }

    pub(crate) fn name(&self) -> Result<Option<ScreenName>, std::string::FromUtf16Error> {
        let device = &self.info.szDevice;
        let end = device.iter().position(|&c| c == 0).unwrap_or(device.len());
        Ok(ScreenName::new(String::from_utf16(&device[..end])?))
    }

    pub(crate) fn work_area(&self) -> RECT {
        self.info.monitorInfo.rcWork
    }

    pub(crate) fn monitor_rect(&self) -> RECT {
        self.info.monitorInfo.rcMonitor
    }

    /// Current display refresh rate for this monitor.
    ///
    /// Uses `EnumDisplaySettingsW` for the monitor's own mode rate, refined by
    /// `DwmGetCompositionTimingInfo`'s exact rational rate when DWM matches
    /// that monitor.
    pub(crate) fn refresh_rate(&self) -> Option<RefreshRate> {
        let mut mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let monitor_hz = unsafe {
            EnumDisplaySettingsW(
                PCWSTR::from_raw(self.info.szDevice.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &raw mut mode,
            )
        }
        .as_bool()
        .then_some(mode.dmDisplayFrequency)
        .filter(|&hz| hz > 1);

        let dwm_rate = dwm_refresh_rate();
        match (monitor_hz, dwm_rate) {
            (Some(hz), Some(dwm)) if (dwm.hz() - f64::from(hz)).abs() < 1.0 => Some(dwm),
            (Some(hz), _) => RefreshRate::from_hz(f64::from(hz)),
            (None, dwm) => dwm,
        }
    }

    /// The monitor `screen` names: an index in `EnumDisplayMonitors` order,
    /// or a device name. The primary monitor when `screen` is `None` or names
    /// no connected monitor.
    pub(crate) fn resolve(screen: Option<&MpvScreen>) -> Result<Monitor, ClampError> {
        let handles = enumerate()?;
        let named = match screen {
            Some(MpvScreen::Index(index)) => handles.get(*index).copied(),
            Some(MpvScreen::Name(name)) => {
                let mut found = None;
                for handle in &handles {
                    let monitor = Monitor::of(*handle).map_err(|_| ClampError::MonitorInfo)?;
                    let connected = monitor.name().map_err(|_| ClampError::MonitorInfo)?;
                    if connected.as_ref() == Some(name) {
                        found = Some(*handle);
                        break;
                    }
                }
                found
            }
            None => None,
        };
        let handle = named.unwrap_or_else(|| unsafe {
            MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
        });
        Monitor::of(handle).map_err(|_| ClampError::MonitorInfo)
    }

    fn work_bounds(&self) -> Bounds {
        let work = self.work_area();
        Bounds {
            w: work.right - work.left,
            h: work.bottom - work.top,
        }
    }

    pub(crate) fn find(name: &ScreenName) -> Result<Option<TargetScreen>, ClampError> {
        for (index, handle) in enumerate()?.into_iter().enumerate() {
            let monitor = Monitor::of(handle).map_err(|_| ClampError::MonitorInfo)?;
            let connected = monitor.name().map_err(|_| ClampError::MonitorInfo)?;
            if connected.as_ref() == Some(name) {
                return Ok(Some(TargetScreen {
                    mpv: MpvScreen::Index(index),
                    bounds: monitor.work_bounds(),
                }));
            }
        }
        Ok(None)
    }
}

unsafe extern "system" fn collect(
    monitor: HMONITOR,
    _dc: HDC,
    _clip: *mut RECT,
    found: LPARAM,
) -> BOOL {
    let found = unsafe { &mut *(found.0 as *mut Vec<HMONITOR>) };
    found.push(monitor);
    BOOL::from(true)
}

fn enumerate() -> Result<Vec<HMONITOR>, ClampError> {
    let mut found: Vec<HMONITOR> = Vec::new();
    let data = LPARAM(std::ptr::from_mut(&mut found) as isize);
    unsafe { EnumDisplayMonitors(None, None, Some(collect), data) }
        .ok()
        .map_err(|_| ClampError::Monitors)?;
    Ok(found)
}

pub fn refresh_rate_for_window(hwnd: HWND) -> Option<RefreshRate> {
    let handle = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    Monitor::of(handle).ok()?.refresh_rate()
}

fn dwm_refresh_rate() -> Option<RefreshRate> {
    let mut timing = DWM_TIMING_INFO {
        cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    unsafe { DwmGetCompositionTimingInfo(HWND::default(), &raw mut timing) }.ok()?;
    let ratio = timing.rateRefresh;
    if ratio.uiDenominator == 0 {
        return None;
    }
    RefreshRate::from_hz(f64::from(ratio.uiNumerator) / f64::from(ratio.uiDenominator))
}
