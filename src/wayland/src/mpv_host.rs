//! Wayland [`MpvHost`]: starts the proxy mpv connects to in place of the
//! compositor, and drives the app-owned root window.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use crate::mpv_proxy::start;
use crate::runtime::WlRuntime;
use jfn_platform_abi::{LocalBoxFuture, MpvHost, PlatformInitError, WindowDecorations};

pub struct WaylandMpvHost {
    rt: &'static WlRuntime,
}

impl WaylandMpvHost {
    pub(crate) const fn new(rt: &'static WlRuntime) -> Self {
        Self { rt }
    }
}

impl MpvHost for WaylandMpvHost {
    fn prepare<'a>(
        &'a self,
        configured: Option<WindowDecorations>,
        _gpu: &'a jfn_gpu_paint::Surfaces,
    ) -> LocalBoxFuture<'a, Result<(), PlatformInitError>> {
        Box::pin(start_proxy(self.rt, configured))
    }

    fn host_ready(&self) -> bool {
        self.rt.window().stated_scale().is_some()
    }

    // the compositor's configure, not the OS, is the authority for this
    // window's size; mpv's `osd-dimensions` is what ingest reads
    fn logical_content_size(&self) -> Option<jfn_platform_abi::LogicalSize> {
        None
    }

    fn ensure_host_window(&self) -> LocalBoxFuture<'_, Result<(), PlatformInitError>> {
        Box::pin(async {
            crate::root_window::ensure_started(self.rt)
                .await
                .map_err(|e| PlatformInitError::backend("Wayland root window", e))
        })
    }

    fn detach(&self) {}
}

/// The app's own Wayland connection runs through the proxy, so without it
/// there is no display to initialize the platform on.
async fn start_proxy(
    rt: &'static WlRuntime,
    configured: Option<WindowDecorations>,
) -> Result<(), PlatformInitError> {
    let proxy = start(rt)
        .await
        .and_then(|proxy| rt.proxy().set_proxy(proxy))
        .map_err(|e| PlatformInitError::backend("Wayland mpv proxy start", e))?;
    let socket_name = OsStr::from_bytes(proxy.display_name().to_bytes());
    tracing::info!(target: "Main", "proxy listening on {}", socket_name.display());
    rt.root().set_decorations(configured);
    unsafe { std::env::set_var("WAYLAND_DISPLAY", socket_name) };
    Ok(())
}
