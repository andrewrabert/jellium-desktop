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
    fn prepare(
        &self,
        _configured: Option<WindowDecorations>,
    ) -> LocalBoxFuture<'_, Result<(), jfn_platform_abi::PlatformInitError>> {
        Box::pin(async move {
            // Resolve the paint tier — creating the app's Vulkan instance —
            // before the proxy repoints DISPLAY and before mpv init, so
            // NVIDIA's ICD lazy global init runs against the real server and
            // beats mpv's VO thread to the loader scan. See `crate::paint`.
            crate::paint::resolve_and_store().await;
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
