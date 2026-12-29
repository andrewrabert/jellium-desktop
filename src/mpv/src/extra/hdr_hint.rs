use std::thread;

use crate::api::WAIT_FOREVER;
use crate::event::Event;
use crate::handle::WeakClient;

pub fn run(mpv: WeakClient) {
    thread::spawn(move || {
        loop {
            match mpv.wait_event(WAIT_FOREVER) {
                Ok(Event::Shutdown) => return,
                Ok(Event::FileLoaded) => {
                    match mpv.set_property_string_async(0, "target-colorspace-hint", "yes") {
                        Ok(()) => tracing::info!("target-colorspace-hint=yes"),
                        Err(error) => tracing::warn!("target-colorspace-hint=yes: {error}"),
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::error!("{error}");
                    return;
                }
            }
        }
    });
}
