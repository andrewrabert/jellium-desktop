//! macOS [`CefHost`]: external message pump on the
//! main CFRunLoop + CADisplayLink-driven BeginFrame.

use jfn_platform_abi::{CefHost, PlatformError};
use jfn_playback::Shutdown;

use crate::cef_pump::MessagePump;

pub(crate) struct MacosCefHost {
    pub(crate) pump: MessagePump,
    pub(crate) shutdown: Shutdown,
}

impl CefHost for MacosCefHost {
    fn pump_init(&self) -> Result<(), PlatformError> {
        self.pump.install()
    }

    fn pump_schedule(&self, delay_ms: i64) {
        self.pump.schedule(delay_ms);
    }

    fn pump_shutdown(&self) {
        self.pump.shut_down();
    }

    fn external_begin_frame(&self) -> bool {
        true
    }

    fn stop_frame_driver(&self) {
        crate::init::stop_frame_driver();
    }

    fn start_frame_driver(
        &self,
        driver: std::sync::Arc<dyn Fn() + Send + Sync>,
    ) -> Result<(), PlatformError> {
        crate::init::start_frame_driver(driver, &self.shutdown)
            .map_err(|error| PlatformError::new("CADisplayLink", error))
    }
}
