mod projection;
pub(crate) mod service;

use std::sync::Arc;

use jfn_platform_abi::PlatformError;
use jfn_playback::CoordinatorHandle;

use crate::dbus::{Dbus, DbusError};

const BASE_SERVICE_NAME: &str = "org.mpris.MediaPlayer2.JelliumDesktop";

pub struct MprisSink {
    playback: CoordinatorHandle,
    dbus: Arc<Dbus>,
}

impl MprisSink {
    #[must_use]
    pub const fn new(playback: CoordinatorHandle, dbus: Arc<Dbus>) -> Self {
        Self { playback, dbus }
    }
}

impl jfn_platform_abi::MediaSink for MprisSink {
    fn start(&self, instance: &jfn_platform_abi::Instance) -> Result<(), PlatformError> {
        self.dbus
            .mpris(service::Work::Start {
                service_name: format!("{BASE_SERVICE_NAME}.instance_{}", instance.id()),
                playback: self.playback.clone(),
            })
            .and_then(|()| {
                self.dbus
                    .mpris_subscribe_once(|| self.playback.subscribe_events())
            })
            .map_err(|e| PlatformError::new("media session", e))
    }

    fn stop(&self) -> Result<(), PlatformError> {
        match self.dbus.mpris(service::Work::Stop) {
            Ok(()) | Err(DbusError::NotRunning | DbusError::MprisEnded) => Ok(()),
            Err(e) => Err(PlatformError::new("media session", e)),
        }
    }
}
