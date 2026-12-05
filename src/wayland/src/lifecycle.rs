//! Wayland-backend `Platform::init` / `Platform::cleanup` body.
//!
//! Drives the per-process Wayland subsystems in order: read mpv's
//! wayland-display and -surface handles, prime the cached fullscreen,
//! wire input, bring up the core state, install mpv's close-cb
//! trampoline, init EGL, probe dmabuf support, attach the KDE palette
//! manager, start the input thread, and bring up the clipboard reader.

use std::ffi::c_void;

use jfn_linux_util::egl;

// =====================================================================
// FFI declarations consumed during init/cleanup.
// =====================================================================

use jfn_linux_util::dmabuf_probe::jfn_wl_dmabuf_probe;

// =====================================================================
// Helpers
// =====================================================================

fn paint_name(mode: crate::paint_override::WlPaintOverride) -> &'static str {
    use crate::paint_override::WlPaintOverride as M;
    match mode {
        M::Dmabuf => "dmabuf",
        M::Gpu => "gpu",
        M::Shm => "shm",
    }
}

struct ProbeDisplay<'a> {
    egl: &'a egl::Egl,
    display: egl::Display,
}

impl ProbeDisplay<'_> {
    fn init(egl: &egl::Egl, native: egl::NativeDisplayType) -> Option<ProbeDisplay<'_>> {
        // SAFETY: `native` is mpv's live `wl_display`.
        let display = unsafe { egl.get_display(native) }?;
        egl.initialize(display).ok()?;
        Some(ProbeDisplay { egl, display })
    }
}

impl Drop for ProbeDisplay<'_> {
    fn drop(&mut self) {
        let _ = self.egl.terminate(self.display);
    }
}

fn dmabuf_available(native_display: *mut c_void) -> bool {
    let Ok(egl) = egl::load() else {
        return false;
    };
    let Some(probe) = ProbeDisplay::init(&egl, native_display.cast()) else {
        return false;
    };
    unsafe { jfn_wl_dmabuf_probe(c"wayland".as_ptr(), probe.display.as_ptr()) }
}

// =====================================================================
// init / cleanup
// =====================================================================

pub(crate) async fn init(
    rt: &'static crate::runtime::WlRuntime,
) -> Result<(), jfn_platform_abi::PlatformInitError> {
    use jfn_platform_abi::PlatformInitError as Error;
    let Some(display) = crate::app_conn::app_display(rt) else {
        return Err(Error::backend(
            "Wayland display acquisition",
            "app display unavailable",
        ));
    };
    let display = display.as_ptr();

    // Prepare the input layer first so its xkb context is ready before
    // any seat_caps wires up keyboard listeners that need xkb.
    crate::input_lifecycle::lifecycle_init(rt, display);

    let mut core = match unsafe { crate::wl_state::init(rt, display) } {
        Ok(state) => state,
        Err(e) => {
            return Err(Error::backend("Wayland core initialization", e));
        }
    };

    // Seed Rust state with mpv's current fullscreen — first configure
    // after this point won't start a spurious transition.
    core.was_fullscreen = jfn_playback::ingest_driver::jfn_playback_fullscreen();

    use crate::paint_override::WlPaintOverride as Req;
    let requested = rt.paint_request();
    let explicit = requested.is_some();
    let entry = requested.unwrap_or(Req::Dmabuf);

    let mut want_gpu_paint = false;
    let mut resolved = Req::Shm;
    match entry {
        Req::Shm => {
            tracing::info!("paint: using wl_shm");
            // SAFETY: backend initialization owns native lifecycle authority.
            unsafe { jfn_platform_abi::get() }.set_shared_texture_unsupported();
        }
        Req::Gpu => {
            tracing::info!("paint: Vulkan WSI pixel-upload");
            // SAFETY: backend initialization owns native lifecycle authority.
            unsafe { jfn_platform_abi::get() }.set_shared_texture_unsupported();
            want_gpu_paint = true;
            resolved = Req::Gpu;
        }
        Req::Dmabuf => {
            if dmabuf_available(display) {
                tracing::info!("paint: EGL/GBM dmabuf shared texture");
                resolved = Req::Dmabuf;
            } else {
                tracing::info!("paint: EGL dmabuf unavailable; trying gpu");
                // SAFETY: backend initialization owns native lifecycle authority.
                unsafe { jfn_platform_abi::get() }.set_shared_texture_unsupported();
                want_gpu_paint = true;
                resolved = Req::Gpu;
            }
        }
    }

    if want_gpu_paint {
        match jfn_gpu_paint::Surfaces::init(None).await {
            Some(gpu) => core.install_gpu_paint(gpu),
            None => {
                tracing::info!("paint: no usable GPU device; using wl_shm");
                resolved = Req::Shm;
            }
        }
    }

    if rt.set_core(core).is_err() {
        return Err(Error::backend(
            "Wayland core installation",
            "already initialized",
        ));
    }

    if explicit
        && let Some(req) = requested
        && req != resolved
    {
        tracing::warn!(
            "--platform-paint={} unavailable; using {}",
            paint_name(req),
            paint_name(resolved)
        );
    }

    #[cfg(feature = "kde-palette")]
    crate::kde_palette::init(rt);

    match rt.start_menu() {
        Ok(menu) => jfn_platform_abi::MenuHost::warm(menu),
        Err(e) => tracing::error!("{e}; menus disabled"),
    }

    Ok(())
}

pub(crate) async fn cleanup(
    rt: &'static crate::runtime::WlRuntime,
) -> Result<(), jfn_platform_abi::MenuShutdownError> {
    // KDE palette: KWin atomically drops the palette object with the
    // window. The scheme file is unlinked separately via
    // kde_palette::post_window_cleanup after mpv tears down the surface.
    jfn_linux_util::dbus::shutdown().await;
    rt.selections().cleanup();
    // Must precede root_window::cleanup: the menu's teardown ops go through
    // the root thread's queue.
    let menu = rt
        .menu()
        .map_or(Ok(()), jfn_platform_abi::MenuHost::shutdown);
    // Stop the app-owned toplevel thread before mpv's VO-teardown roundtrip;
    // otherwise it holds a wl_display read barrier and the roundtrip hangs when
    // no video ever played (a quiet display never wakes its poll).
    crate::root_window::cleanup(rt);
    crate::input_lifecycle::lifecycle_cleanup(rt);
    // Rust-side WlState lives until process exit (mirrors C++ globals).
    menu
}
