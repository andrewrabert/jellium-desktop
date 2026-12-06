mod projection;
pub(crate) mod service;

const BASE_SERVICE_NAME: &str = "org.mpris.MediaPlayer2.JelliumDesktop";

pub struct MprisSink;

impl jfn_platform_abi::MediaSink for MprisSink {
    fn start(&self, instance: &jfn_platform_abi::Instance) {
        crate::dbus::mpris(service::Work::Start {
            service_name: format!("{BASE_SERVICE_NAME}.instance_{}", instance.id()),
        });
        crate::dbus::mpris_subscribe_once(jfn_playback::ffi::subscribe_events);
    }

    fn stop(&self) -> std::thread::Result<()> {
        crate::dbus::mpris(service::Work::Stop);
        Ok(())
    }
}
