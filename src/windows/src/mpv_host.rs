//! Windows [`MpvHost`]: the app creates the top-level window before mpv
//! starts, and mpv embeds into it through `wid`.

use jfn_platform_abi::{LocalBoxFuture, MpvHost, WindowDecorations};

use crate::host_window::HostWindow;

impl MpvHost for HostWindow {
    /// Creates the host window at the seeded boot geometry. A failure stops
    /// startup.
    fn prepare<'a>(
        &'a self,
        _configured: Option<WindowDecorations>,
        gpu: &'a jfn_gpu_paint::Surfaces,
    ) -> LocalBoxFuture<'a, Result<(), jfn_platform_abi::PlatformInitError>> {
        Box::pin(self.create(gpu.refresh().clone()))
    }

    fn host_ready(&self) -> bool {
        self.hwnd().is_ok()
    }

    fn embed_wid(&self) -> Option<i64> {
        self.wid()
    }

    // osd-dimensions is not observed on Windows; the host window's own sample
    // is the size authority
    fn logical_content_size(&self) -> Option<jfn_platform_abi::LogicalSize> {
        None
    }
}
