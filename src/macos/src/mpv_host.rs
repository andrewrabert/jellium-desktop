//! macOS [`MpvHost`]: pre-create environment (bundle marker, MoltenVK
//! heap workaround) and a VO wait loop that keeps the main CFRunLoop
//! serviced while mpv brings its window up.

use std::sync::Arc;

use jfn_platform_abi::{LocalBoxFuture, MpvHost, VoPump, VoWait, WindowDecorations};
use objc2_metal::{MTLCreateSystemDefaultDevice, MTLDevice, MTLGPUFamily};

/// Whether MoltenVK may use MTLHeap. Without the Mac2 GPU family the Apple
/// driver aborts on the first libplacebo upload.
fn metal_has_mac2_family() -> bool {
    // MTLCreateSystemDefaultDevice resolves through CoreGraphics.
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {}

    match MTLCreateSystemDefaultDevice() {
        Some(device) => device.supportsFamily(MTLGPUFamily::Mac2),
        // No Metal device to probe: keep the fast path.
        None => true,
    }
}

pub struct MacosMpvHost {
    pub(crate) playback: jfn_playback::CoordinatorHandle,
    pub(crate) window: Arc<crate::init::PlayerWindow>,
}

impl MpvHost for MacosMpvHost {
    fn prepare<'a>(
        &'a self,
        _configured: Option<WindowDecorations>,
        _gpu: &'a jfn_gpu_paint::Surfaces,
    ) -> LocalBoxFuture<'a, Result<(), jfn_platform_abi::PlatformInitError>> {
        unsafe {
            // Used by mpv's macOS Cocoa Common to locate the bundle.
            let key = c"MPVBUNDLE";
            let val = c"true";
            if libc::setenv(key.as_ptr(), val.as_ptr(), 1) != 0 {
                let refused = std::io::Error::last_os_error();
                return Box::pin(std::future::ready(Err(
                    jfn_platform_abi::PlatformInitError::backend("MPVBUNDLE", refused),
                )));
            }

            if metal_has_mac2_family() {
                tracing::debug!(
                    target: "Platform",
                    "Metal Mac2 family present; keeping MoltenVK MTLHeap path"
                );
            } else {
                let key = c"MVK_CONFIG_USE_MTLHEAP";
                let val = c"0";
                if libc::setenv(key.as_ptr(), val.as_ptr(), 1) != 0 {
                    let refused = std::io::Error::last_os_error();
                    return Box::pin(std::future::ready(Err(
                        jfn_platform_abi::PlatformInitError::backend(
                            "MVK_CONFIG_USE_MTLHEAP",
                            refused,
                        ),
                    )));
                }
                tracing::info!(
                    target: "Platform",
                    "legacy Metal GPU without Mac2 family; disabled MoltenVK MTLHeap (MVK_CONFIG_USE_MTLHEAP=0)"
                );
            }
        }
        Box::pin(std::future::ready(Ok(())))
    }

    fn run_vo_wait<'a>(
        &'a self,
        pump: &'a mut dyn VoPump,
    ) -> LocalBoxFuture<'a, Result<(), jfn_platform_abi::PlatformInitError>> {
        Box::pin(async move {
            let mpv = self.playback.player().mpv().map_err(|error| {
                jfn_platform_abi::PlatformInitError::backend("macOS mpv window wait", error)
            })?;
            mpv.set_wakeup_callback(crate::dispatch::wake_main_queue);
            // Wait in the main run loop: mpv's blocking wait would starve it.
            loop {
                // Pump first: pumping after the check could consume the last wake.
                crate::macos_pump();
                if pump.turn(VoWait::Drain).await.is_break() {
                    break;
                }
                crate::backend::macos_wait_for_source();
            }
            mpv.set_wakeup_callback(|| {});
            Ok(())
        })
    }

    fn logical_content_size(&self) -> Option<jfn_platform_abi::LogicalSize> {
        self.window.logical_content_size()
    }
}

pub async fn follow_mpv_display_refresh(
    mut events: tokio::sync::mpsc::UnboundedReceiver<jfn_playback::PlaybackEvent>,
    display: jfn_gpu_paint::DisplayRefresh,
) {
    while let Some(event) = events.recv().await {
        if event.kind == jfn_playback::PlaybackEventKind::DisplayHzChanged
            && let Some(rate) = jfn_gpu_paint::RefreshRate::from_hz(event.snapshot.display_hz)
        {
            tracing::info!(target: "Main", "Display refresh rate changed: {} Hz", rate.hz());
            display.report(rate);
        }
    }
}
