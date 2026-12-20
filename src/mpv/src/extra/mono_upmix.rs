use std::thread;

use crate::api::WAIT_FOREVER;
use crate::command::Command;
use crate::event::Event;
use crate::handle::WeakClient;
use crate::sys::mpv_format::MPV_FORMAT_INT64;

const AUDIO_TRACK: u64 = 1;

pub fn run(mpv: WeakClient) {
    thread::spawn(move || {
        if let Err(error) =
            mpv.observe_property(AUDIO_TRACK, "current-tracks/audio/id", MPV_FORMAT_INT64)
        {
            tracing::error!("{error}");
            return;
        }
        let mut applied = false;
        loop {
            match mpv.wait_event(WAIT_FOREVER) {
                Ok(Event::Shutdown) => return,
                Ok(
                    Event::FileLoaded
                    | Event::PropertyChange {
                        id: AUDIO_TRACK, ..
                    },
                ) => {
                    let count = mpv.get_property::<i64>("track-list/count").unwrap_or(0);
                    let mono = (0..count)
                        .find(|i| {
                            mpv.get_property_string(&format!("track-list/{i}/type"))
                                .is_ok_and(|kind| kind == "audio")
                                && mpv
                                    .get_property_flag(&format!("track-list/{i}/selected"))
                                    .unwrap_or(false)
                        })
                        .and_then(|i| {
                            mpv.get_property::<i64>(&format!("track-list/{i}/demux-channel-count"))
                                .ok()
                        })
                        == Some(1);
                    if mono && !applied {
                        let _ = Command::new([
                            "af",
                            "append",
                            "@monoupmix:lavfi=[pan=stereo|c0=c0|c1=c0]",
                        ])
                        .map(|command| mpv.command(&command));
                        applied = true;
                        tracing::debug!("mono source detected -> duplicating to stereo");
                    } else if !mono && applied {
                        let _ = Command::new(["af", "remove", "@monoupmix"])
                            .map(|command| mpv.command(&command));
                        applied = false;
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
