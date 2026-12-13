//! Composition root for the `Platform` backend: the only place that
//! decides which backend a build installs, and when.
//!
//! Windows and macOS have exactly one backend, known at compile time;
//! Linux picks Wayland or X11 at runtime. That difference also dictates
//! ordering — see the two install functions.

#[cfg(target_os = "linux")]
use jfn_platform_abi::{DisplayBackend, Platform};

/// Install the backend on OSes with a single compile-time backend
/// (Windows, macOS). Must run before CEF subprocess dispatch: CEF subprocesses
/// bail out of the browser-process flow but may still query the
/// platform. Linux has no early install ([`install_from_cli`] runs there
/// instead).
#[cfg(not(target_os = "linux"))]
pub fn install_early() {
    #[cfg(target_os = "windows")]
    {
        jfn_platform_abi::install(jfn_windows::make_windows_platform());
        // SAFETY: installation is process-owner wiring before runtime acquisition.
        unsafe { jfn_platform_abi::get() }.early_init();
    }
    #[cfg(target_os = "macos")]
    {
        jfn_platform_abi::install(jfn_macos::make_macos_platform());
        // SAFETY: installation is process-owner wiring before runtime acquisition.
        unsafe { jfn_platform_abi::get() }.early_init();
    }
}

/// Install the backend on Linux, where Wayland vs X11 is chosen at
/// runtime from `--platform` / session env, and return the display server
/// that choice names. Runs after logging init so the backend choice is
/// logged. `rt` is the shared runtime, which the X11 backend is constructed
/// with.
#[cfg(target_os = "linux")]
pub async fn install_from_cli(
    cli: &crate::cli::Cli,
    rt: &tokio::runtime::Handle,
) -> jfn_gpu_paint::DisplayServer {
    let backend = match cli.linux.platform {
        Some(jfn_linux_util::cli::PlatformArg::Wayland) => DisplayBackend::Wayland,
        Some(jfn_linux_util::cli::PlatformArg::X11) => DisplayBackend::X11,
        None => {
            let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
            let has_display = std::env::var_os("DISPLAY").is_some();
            if has_wayland || !has_display {
                DisplayBackend::Wayland
            } else {
                DisplayBackend::X11
            }
        }
    };
    if backend == DisplayBackend::X11
        && let Some(p) = cli.linux.platform_paint
    {
        jfn_x11::set_paint_override(match p {
            jfn_linux_util::cli::Paint::Dmabuf => jfn_x11::X11PaintOverride::Dmabuf,
            jfn_linux_util::cli::Paint::Gpu => jfn_x11::X11PaintOverride::Gpu,
            jfn_linux_util::cli::Paint::Shm => jfn_x11::X11PaintOverride::Shm,
        });
    }

    // `early_started` is what the backend's `early_init` starts and
    // cannot itself wait for.
    let (p, early_started, display): (Box<dyn Platform>, _, _) = match backend {
        DisplayBackend::Wayland => {
            let paint = cli.linux.platform_paint.map(|p| match p {
                jfn_linux_util::cli::Paint::Dmabuf => jfn_wayland::WlPaintOverride::Dmabuf,
                jfn_linux_util::cli::Paint::Gpu => jfn_wayland::WlPaintOverride::Gpu,
                jfn_linux_util::cli::Paint::Shm => jfn_wayland::WlPaintOverride::Shm,
            });
            let (p, decorations_probed) = jfn_wayland::make_platform::make_wayland_platform(paint);
            (
                p,
                Some(decorations_probed),
                jfn_gpu_paint::DisplayServer::Wayland,
            )
        }
        DisplayBackend::X11 => (
            jfn_x11::make_platform::make_x11_platform(rt),
            None,
            jfn_gpu_paint::DisplayServer::X11,
        ),
        _ => unreachable!(),
    };
    jfn_platform_abi::install(p);
    // SAFETY: installation is process-owner wiring before runtime acquisition.
    unsafe { jfn_platform_abi::get() }.early_init();
    // Startup stays at this point until the probe has answered, as it did
    // inside `early_init` when that call could block.
    if let Some(early_started) = early_started {
        early_started.await;
    }
    tracing::info!(target: "Main", "Display backend: {}",
        if backend == DisplayBackend::Wayland { "wayland" } else { "x11" });
    display
}

/// No-op on OSes whose backend [`install_early`] already installed.
#[cfg(not(target_os = "linux"))]
pub async fn install_from_cli(cli: &crate::cli::Cli, rt: &tokio::runtime::Handle) {
    let _ = (cli, rt);
}
