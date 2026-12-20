//! Windows presentation: Dolby Vision content needs DWM-composited, non-flip
//! presentation (`d3d11-flip=no`, `target-colorspace-hint=no`) for DWM to
//! signal real Dolby Vision over HDMI; everything else needs the flip-model
//! swapchain, or DWM upconverts HDR10/SDR into Dolby Vision too. This is the
//! sole writer of both options. They are plain globals because
//! `file-local-options` auto-revert races the VO recreate a `d3d11-flip`
//! change triggers.

use std::thread;
use std::time::{Duration, Instant};

use crate::api::WAIT_FOREVER;
use crate::event::{Event, FIRE_AND_FORGET_REPLY};
use crate::handle::WeakClient;

// After a Dolby Vision file, the display stays stuck in Dolby Vision in
// fullscreen until fullscreen is left and re-entered (LG G5, every time). The
// first delay lets the VO recreate from the `d3d11-flip` change settle.
const FULLSCREEN_KICK_DELAY: Duration = Duration::from_secs(1);
const FULLSCREEN_KICK_REENTER_DELAY: Duration = Duration::from_millis(350);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Presentation {
    Default,
    DolbyVision,
}

enum FullscreenKick {
    Idle,
    Leave(Instant),
    Reenter(Instant),
}

pub fn run(mpv: WeakClient) {
    if let Err(error) = mpv.hook_add(FIRE_AND_FORGET_REPLY, "on_preloaded", 0) {
        tracing::error!("{error}");
        return;
    }

    thread::spawn(move || {
        let mut applied: Option<(Presentation, Option<String>)> = None;
        let mut kick = FullscreenKick::Idle;
        loop {
            let timeout = match kick {
                FullscreenKick::Idle => WAIT_FOREVER,
                FullscreenKick::Leave(at) | FullscreenKick::Reenter(at) => {
                    at.saturating_duration_since(Instant::now()).as_secs_f64()
                }
            };
            match mpv.wait_event(timeout) {
                Ok(Event::Shutdown) => return,
                Ok(Event::Hook { reply: hook, .. }) => {
                    // Tracks are all unselected this early, so any video track
                    // with Dolby Vision metadata classifies the whole file.
                    let presentation = if mpv
                        .get_property_node("track-list")
                        .inspect_err(|error| tracing::error!("track-list: {error}"))
                        .ok()
                        .as_ref()
                        .and_then(|tracks| tracks.as_array())
                        .is_some_and(|tracks| {
                            tracks.iter().any(|track| {
                                track.get("type").and_then(|kind| kind.as_str()) == Some("video")
                                    && track.get("dolby-vision-profile").is_some()
                            })
                        }) {
                        Presentation::DolbyVision
                    } else {
                        Presentation::Default
                    };
                    let path = mpv
                        .get_property_string("path")
                        .inspect_err(|error| tracing::error!("path: {error}"))
                        .ok();

                    // Rewriting d3d11-flip to its current value still recreates
                    // the VO, so a file that loops by reloading itself is
                    // skipped. A different file always gets a fresh assertion:
                    // one write does not reliably take effect on the display.
                    if applied.as_ref() != Some(&(presentation, path.clone())) {
                        let value = match presentation {
                            Presentation::Default => "yes",
                            Presentation::DolbyVision => "no",
                        };
                        for option in ["target-colorspace-hint", "d3d11-flip"] {
                            if let Err(error) = mpv.set_property_string(option, value) {
                                tracing::error!("{option}={value}: {error}");
                            }
                        }
                        tracing::info!("target-colorspace-hint={value} d3d11-flip={value}");

                        if presentation == Presentation::Default
                            && matches!(applied, Some((Presentation::DolbyVision, _)))
                        {
                            kick = FullscreenKick::Leave(Instant::now() + FULLSCREEN_KICK_DELAY);
                        }
                        applied = Some((presentation, path));
                    }

                    if let Err(error) = mpv.hook_continue(hook) {
                        tracing::error!("{error}");
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::error!("{error}");
                    return;
                }
            }

            match kick {
                FullscreenKick::Leave(at) if at <= Instant::now() => {
                    kick = if mpv
                        .get_property_flag("fullscreen")
                        .inspect_err(|error| tracing::error!("fullscreen: {error}"))
                        .unwrap_or(false)
                    {
                        tracing::info!("cycling fullscreen to clear a stuck Dolby Vision output");
                        if let Err(error) = mpv.set_property_flag("fullscreen", false) {
                            tracing::error!("fullscreen=no: {error}");
                        }
                        FullscreenKick::Reenter(Instant::now() + FULLSCREEN_KICK_REENTER_DELAY)
                    } else {
                        FullscreenKick::Idle
                    };
                }
                FullscreenKick::Reenter(at) if at <= Instant::now() => {
                    if let Err(error) = mpv.set_property_flag("fullscreen", true) {
                        tracing::error!("fullscreen=yes: {error}");
                    }
                    kick = FullscreenKick::Idle;
                }
                _ => {}
            }
        }
    });
}
