use jfn_platform_abi::{LocalBoxFuture, MpvHost, WindowDecorations};

pub struct X11MpvHost {
    /// The shared runtime: the proxy's accept loop is a task on it.
    rt: tokio::runtime::Handle,
}

impl X11MpvHost {
    pub(crate) fn new(rt: &tokio::runtime::Handle) -> Self {
        Self { rt: rt.clone() }
    }
}

impl MpvHost for X11MpvHost {
    fn prepare<'a>(
        &'a self,
        _configured: Option<WindowDecorations>,
        gpu: &'a jfn_gpu_paint::Surfaces,
    ) -> LocalBoxFuture<'a, Result<(), jfn_platform_abi::PlatformInitError>> {
        Box::pin(async move {
            // Resolve the paint tier before the proxy repoints DISPLAY, so its
            // probe of the X display reaches the real server. The app's device
            // — and with it the app's Vulkan instance — is already open, which
            // is what keeps NVIDIA's ICD lazy global init on the real server
            // and ahead of mpv's VO thread. See `crate::paint`.
            crate::paint::resolve_and_store(gpu);
            if !crate::mpv_proxy::start(&self.rt) {
                tracing::error!(target: "Main", "x11 mpv proxy failed to start; mpv will connect directly");
            }
            Ok(())
        })
    }

    fn ensure_host_window(&self) -> LocalBoxFuture<'_, ()> {
        Box::pin(async {
            if !crate::lifecycle::ensure_host_window() {
                tracing::error!(target: "Main", "x11 host window creation failed");
            }
        })
    }

    fn embed_wid(&self) -> Option<i64> {
        crate::x11_state::host().map(|h| i64::from(h.video_host))
    }

    // mpv is embedded and passive here; its `osd-dimensions` is the authority
    // for the size ingest reads
    fn logical_content_size(&self) -> Option<jfn_platform_abi::LogicalSize> {
        None
    }

    fn host_ready(&self) -> bool {
        crate::x11_state::host().is_some()
    }
}
