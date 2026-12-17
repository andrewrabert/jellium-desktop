//! macOS [`CefHost`]: external message pump on the
//! main CFRunLoop + CADisplayLink-driven BeginFrame.

use std::sync::Arc;

use jfn_platform_abi::{CefHost, PlatformError};
use jfn_playback::Shutdown;

use crate::cef_pump::MessagePump;
use crate::init::PlayerWindow;

pub(crate) struct MacosCefHost {
    pub(crate) pump: MessagePump,
    pub(crate) window: Arc<PlayerWindow>,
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
        self.window.stop_frame_driver();
    }

    fn start_frame_driver(&self, driver: Arc<dyn Fn() + Send + Sync>) -> Result<(), PlatformError> {
        self.window
            .start_frame_driver(driver, &self.shutdown)
            .map_err(|error| PlatformError::new("CADisplayLink", error))
    }
}
