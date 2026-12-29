//! Wayland-backend `Platform::init` / `Platform::cleanup` body.

use std::ffi::c_void;

use jfn_linux_util::dmabuf_probe::jfn_wl_dmabuf_probe;
use jfn_linux_util::egl;

fn dmabuf_available(native_display: *mut c_void) -> Result<bool, String> {
    let egl = egl::load()?;
    let display = unsafe { egl.get_display(native_display.cast()) }
        .ok_or("EGL has no display for the Wayland connection")?;
    egl.initialize(display)
        .map_err(|e| format!("EGL initialization: {e}"))?;
    let available = unsafe { jfn_wl_dmabuf_probe("wayland", display.as_ptr()) };
    let terminated = egl
        .terminate(display)
        .map_err(|e| format!("EGL termination: {e}"));
    available.and_then(|available| terminated.map(|()| available))
}

pub fn init(
    rt: &'static crate::runtime::WlRuntime,
    gpu: std::sync::Arc<jfn_gpu_paint::Surfaces>,
) -> Result<crate::paint_override::WlPaintOverride, jfn_platform_abi::PlatformInitError> {
    use crate::paint_override::WlPaintOverride as Req;
    use jfn_platform_abi::PlatformInitError as Error;
    let display = crate::app_conn::app_display(rt)
        .map_err(|e| Error::backend("Wayland display acquisition", e))?
        .as_ptr();

    let resolved = match rt.paint_request() {
        Some(Req::Shm) => {
            tracing::info!("paint: using wl_shm");
            Req::Shm
        }
        Some(Req::Gpu) => {
            tracing::info!("paint: Vulkan WSI pixel-upload");
            Req::Gpu
        }
        requested => {
            if dmabuf_available(display).map_err(|e| Error::backend("Wayland paint", e))? {
                tracing::info!("paint: EGL/GBM dmabuf shared texture");
                Req::Dmabuf
            } else if requested.is_some() {
                return Err(Error::backend(
                    "Wayland paint",
                    "--platform-paint=dmabuf is unavailable on this display",
                ));
            } else {
                tracing::info!("paint: EGL dmabuf unavailable; using gpu");
                Req::Gpu
            }
        }
    };

    if resolved == Req::Gpu {
        let overlays = rt
            .try_overlays()
            .ok_or_else(|| Error::backend("Wayland overlays", "client not started"))?;
        overlays.lock().install_gpu_paint(gpu);
    }

    let menu = rt
        .start_menu()
        .map_err(|e| Error::backend("Wayland menus", e))?;
    jfn_platform_abi::MenuHost::warm(menu);

    Ok(resolved)
}

pub fn cleanup(
    rt: &'static crate::runtime::WlRuntime,
) -> Result<(), jfn_platform_abi::DetachError> {
    use jfn_platform_abi::DetachError;
    rt.selections().cleanup();
    // Must precede client shutdown: the menu's teardown ops go through the
    // client thread's queue.
    let menu = rt
        .menu()
        .map_or(Ok(()), jfn_platform_abi::MenuHost::shutdown)
        .map_err(|e| DetachError::new("Wayland menu shutdown", e));
    // Stop the unified client thread before mpv's VO-teardown roundtrip so its
    // wl_display read barrier is released.
    let client = rt.client().shutdown();
    DetachError::first([menu, client])
}
