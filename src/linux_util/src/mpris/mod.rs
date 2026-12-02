mod projection;
pub(crate) mod service;

use std::sync::Once;

use jfn_playback::PlaybackEvent;

const BASE_SERVICE_NAME: &str = "org.mpris.MediaPlayer2.JelliumDesktop";

static REGISTER_SINK: Once = Once::new();

fn on_event(ev: &PlaybackEvent) {
    crate::dbus::mpris(service::Work::Event(Box::new(ev.clone())));
}

pub struct MprisSink;

impl jfn_platform_abi::MediaSink for MprisSink {
    fn start(&self, instance: &jfn_platform_abi::Instance) {
        crate::dbus::mpris(service::Work::Start {
            service_name: format!("{BASE_SERVICE_NAME}.instance_{}", instance.id()),
        });
        REGISTER_SINK.call_once(|| jfn_playback::ffi::register_event_sink(Box::new(on_event)));
    }

    fn stop(&self) {
        crate::dbus::mpris(service::Work::Stop);
    }
}
