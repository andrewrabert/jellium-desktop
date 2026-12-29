use jfn_gpu_paint::RefreshRate;
use jfn_platform_abi::geometry::{Bounds, ClampError, MpvScreen, ScreenName, TargetScreen};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
    QueryDisplayConfig,
};
use windows::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HWND, LPARAM, POINT, RECT,
};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW,
    HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MONITORINFOEXW,
    MonitorFromPoint, MonitorFromWindow,
};
use windows::core::{BOOL, PCWSTR};

pub struct Monitor {
    handle: HMONITOR,
    info: MONITORINFOEXW,
}

impl Monitor {
    pub(crate) fn of(handle: HMONITOR) -> windows::core::Result<Self> {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        unsafe { GetMonitorInfoW(handle, std::ptr::from_mut(&mut info).cast::<MONITORINFO>()) }
            .ok()?;
        Ok(Self { handle, info })
    }

    pub(crate) fn for_window(hwnd: HWND) -> windows::core::Result<Self> {
        let handle = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        Self::of(handle)
    }

    pub(crate) const fn handle(&self) -> HMONITOR {
        self.handle
    }

    pub(crate) fn name(&self) -> Result<Option<ScreenName>, std::string::FromUtf16Error> {
        Ok(ScreenName::new(String::from_utf16(c_wide_slice(
            &self.info.szDevice,
        ))?))
    }

    pub(crate) const fn work_area(&self) -> RECT {
        self.info.monitorInfo.rcWork
    }

    pub(crate) const fn monitor_rect(&self) -> RECT {
        self.info.monitorInfo.rcMonitor
    }

    /// Current display refresh rate for this monitor.
    ///
    /// Queries `QueryDisplayConfig` for the monitor's exact rational refresh
    /// rate, logging and falling back to `EnumDisplaySettingsW`'s integer mode
    /// rate if CCD cannot supply one.
    pub(crate) fn refresh_rate(&self) -> Option<RefreshRate> {
        match display_config_refresh_rate(c_wide_slice(&self.info.szDevice)) {
            Ok(rate) => return Some(rate),
            Err(error) => {
                tracing::warn!(
                    target: "platform",
                    "QueryDisplayConfig refresh rate unavailable, falling back to EnumDisplaySettingsW: {error}"
                );
            }
        }
        let mut mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let ok = unsafe {
            EnumDisplaySettingsW(
                PCWSTR::from_raw(self.info.szDevice.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &raw mut mode,
            )
        }
        .as_bool();
        if !ok {
            tracing::warn!(target: "platform", "EnumDisplaySettingsW failed for monitor");
            return None;
        }
        let rate = (mode.dmDisplayFrequency > 1)
            .then_some(mode.dmDisplayFrequency)
            .and_then(|hz| RefreshRate::from_hz(f64::from(hz)));
        if rate.is_none() {
            tracing::warn!(
                target: "platform",
                frequency = mode.dmDisplayFrequency,
                "EnumDisplaySettingsW reported an unusable display frequency"
            );
        }
        rate
    }

    /// The monitor `screen` names: an index in `EnumDisplayMonitors` order,
    /// or a device name. The primary monitor when `screen` is `None` or names
    /// no connected monitor.
    pub(crate) fn resolve(screen: Option<&MpvScreen>) -> Result<Self, ClampError> {
        let handles = enumerate()?;
        let named = match screen {
            Some(MpvScreen::Index(index)) => handles.get(*index).copied(),
            Some(MpvScreen::Name(name)) => {
                let mut found = None;
                for handle in &handles {
                    let monitor = Self::of(*handle).map_err(|_| ClampError::MonitorInfo)?;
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
        Self::of(handle).map_err(|_| ClampError::MonitorInfo)
    }

    const fn work_bounds(&self) -> Bounds {
        let work = self.work_area();
        Bounds {
            w: work.right - work.left,
            h: work.bottom - work.top,
        }
    }

    pub(crate) fn find(name: &ScreenName) -> Result<Option<TargetScreen>, ClampError> {
        for (index, handle) in enumerate()?.into_iter().enumerate() {
            let monitor = Self::of(handle).map_err(|_| ClampError::MonitorInfo)?;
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

#[derive(Debug, thiserror::Error)]
enum DisplayConfigError {
    #[error("GetDisplayConfigBufferSizes: {0}")]
    BufferSizes(#[source] windows::core::Error),
    #[error("QueryDisplayConfig: {0}")]
    Query(#[source] windows::core::Error),
    #[error("DisplayConfigGetDeviceInfo: status {0}")]
    DeviceInfo(i32),
    #[error("no active display-config path matched monitor")]
    NoMatchingPath,
    #[error("active display-config path reported refresh rate {numerator}/{denominator}")]
    InvalidRate { numerator: u32, denominator: u32 },
}

fn c_wide_slice(buf: &[u16]) -> &[u16] {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    &buf[..end]
}

fn display_config_refresh_rate(device: &[u16]) -> Result<RefreshRate, DisplayConfigError> {
    let mut last_error = None;
    for path in active_display_paths()? {
        let source_name = match source_device_name(&path) {
            Ok(name) => name,
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        };
        if c_wide_slice(&source_name) != device {
            continue;
        }
        let rate = path.targetInfo.refreshRate;
        if rate.Denominator != 0
            && let Some(hz) =
                RefreshRate::from_hz(f64::from(rate.Numerator) / f64::from(rate.Denominator))
        {
            return Ok(hz);
        }
        last_error = Some(DisplayConfigError::InvalidRate {
            numerator: rate.Numerator,
            denominator: rate.Denominator,
        });
    }
    Err(last_error.unwrap_or(DisplayConfigError::NoMatchingPath))
}

fn active_display_paths() -> Result<Vec<DISPLAYCONFIG_PATH_INFO>, DisplayConfigError> {
    loop {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        let sized = unsafe {
            GetDisplayConfigBufferSizes(
                QDC_ONLY_ACTIVE_PATHS,
                &raw mut path_count,
                &raw mut mode_count,
            )
        };
        if sized != ERROR_SUCCESS {
            return Err(DisplayConfigError::BufferSizes(windows::core::Error::from(
                sized,
            )));
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        let queried = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &raw mut path_count,
                paths.as_mut_ptr(),
                &raw mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if queried == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if queried != ERROR_SUCCESS {
            return Err(DisplayConfigError::Query(windows::core::Error::from(
                queried,
            )));
        }
        paths.truncate(path_count as usize);
        return Ok(paths);
    }
}

fn source_device_name(path: &DISPLAYCONFIG_PATH_INFO) -> Result<[u16; 32], DisplayConfigError> {
    let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        },
        viewGdiDeviceName: [0; 32],
    };
    let status = unsafe { DisplayConfigGetDeviceInfo(&raw mut source.header) };
    if u32::try_from(status) == Ok(ERROR_SUCCESS.0) {
        Ok(source.viewGdiDeviceName)
    } else {
        Err(DisplayConfigError::DeviceInfo(status))
    }
}
