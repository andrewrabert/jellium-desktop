//! Wayland-backend `Platform::init` / `Platform::cleanup` body.

use std::ffi::c_void;

use jfn_linux_util::egl;

// =====================================================================
// FFI declarations consumed during init/cleanup.
// =====================================================================

use jfn_linux_util::dmabuf_probe::jfn_wl_dmabuf_probe;

// =====================================================================
// Helpers
// =====================================================================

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

// =====================================================================
// init / cleanup
// =====================================================================

pub fn init(
    rt: &'static crate::runtime::WlRuntime,
    gpu: std::sync::Arc<jfn_gpu_paint::Surfaces>,
) -> Result<crate::paint_override::WlPaintOverride, jfn_platform_abi::PlatformInitError> {
    use crate::paint_override::WlPaintOverride as Req;
    use jfn_platform_abi::PlatformInitError as Error;
    let display = crate::app_conn::app_display(rt)
        .map_err(|e| Error::backend("Wayland display acquisition", e))?
        .as_ptr();

    // Prepare the input layer first so its xkb context is ready before
    // any seat_caps wires up keyboard listeners that need xkb.
    crate::input_lifecycle::lifecycle_init(rt, display)
        .map_err(|e| Error::backend("Wayland input", e))?;

    let mut core = unsafe { crate::wl_state::init(rt, display) }
        .map_err(|e| Error::backend("Wayland core initialization", e))?;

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
        core.install_gpu_paint(gpu);
    }

    rt.set_core(core)
        .map_err(|()| Error::backend("Wayland core installation", "already initialized"))?;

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
    // KDE palette: KWin atomically drops the palette object with the
    // window. The scheme file is unlinked separately via
    // kde_palette::post_window_cleanup after mpv tears down the surface.
    rt.selections().cleanup();
    // Must precede root_window::cleanup: the menu's teardown ops go through
    // the root thread's queue.
    let menu = rt
        .menu()
        .map_or(Ok(()), jfn_platform_abi::MenuHost::shutdown)
        .map_err(|e| DetachError::new("Wayland menu shutdown", e));
    // Stop the app-owned toplevel thread before mpv's VO-teardown roundtrip;
    // otherwise it holds a wl_display read barrier and the roundtrip hangs when
    // no video ever played (a quiet display never wakes its poll).
    let root = crate::root_window::cleanup(rt);
    let input = rt
        .input()
        .map_or(Ok(()), crate::input::InputThread::shutdown);
    // WlState lives until process exit.
    DetachError::first([menu, root, input])
}
