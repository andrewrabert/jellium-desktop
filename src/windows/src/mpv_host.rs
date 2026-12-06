//! Windows [`MpvHost`]: pre-create environment only.

use jfn_platform_abi::{LocalBoxFuture, MpvHost, WindowDecorations};

pub(crate) struct WindowsMpvHost;

impl MpvHost for WindowsMpvHost {
    fn prepare<'a>(
        &'a self,
        _configured: Option<WindowDecorations>,
        _gpu: &'a jfn_gpu_paint::Surfaces,
    ) -> LocalBoxFuture<'a, Result<(), jfn_platform_abi::PlatformInitError>> {
        unsafe {
            std::env::set_var("MPV_WINDOW_ICON", "IDI_ICON1");
        }
        Box::pin(std::future::ready(Ok(())))
    }

    /// Windows publishes no exact logical size; mpv's `osd-dimensions` is the
    /// authority here.
    fn logical_content_size(&self) -> Option<jfn_platform_abi::LogicalSize> {
        None
    }
}
