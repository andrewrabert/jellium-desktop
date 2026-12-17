use std::sync::Weak;

use serde::Serialize;
use tokio::sync::mpsc::UnboundedReceiver;

use jfn_gpu_paint::{RefreshRate, RefreshSource};
use jfn_platform_abi::PlatformError;
use jfn_playback::{
    CoordinatorHandle, PlaybackAction, PlaybackEvent, PlaybackEventKind, ScreenMode, WebTransport,
};

use crate::web_overlay::Overlay;

pub struct WebPlayback {
    overlay: Weak<Overlay>,
    events: UnboundedReceiver<PlaybackEvent>,
    actions: UnboundedReceiver<PlaybackAction>,
}

#[derive(Serialize)]
struct BufferedRange {
    start: i64,
    end: i64,
}

impl WebPlayback {
    pub(crate) fn new(overlay: Weak<Overlay>, playback: &CoordinatorHandle) -> Self {
        Self {
            overlay,
            events: playback.subscribe_events(),
            actions: playback.subscribe_actions(),
        }
    }

    pub(crate) async fn run(mut self) {
        loop {
            let script = tokio::select! {
                Some(event) = self.events.recv() => {
                    if event.kind == PlaybackEventKind::DisplayHzChanged {
                        let Some(overlay) = self.overlay.upgrade() else {
                            return;
                        };
                        let hz = event.snapshot.display_hz;
                        jfn_logging::log(
                            jfn_logging::Category::Main,
                            jfn_logging::Level::Info,
                            &format!("Display refresh rate changed: {hz} Hz"),
                        );
                        if let Some(rate) = RefreshRate::from_hz(hz) {
                            overlay.display.report(RefreshSource::MpvDisplayFps, rate);
                            overlay.set_refresh_rate(rate);
                        }
                        continue;
                    }
                    event_script(&event)
                }
                Some(action) = self.actions.recv() => Ok(action_script(&action)),
                else => return,
            };
            let Some(overlay) = self.overlay.upgrade() else {
                return;
            };
            match script {
                Ok(Some(script)) => {
                    overlay.with_client(|client| client.exec_js(&script));
                }
                Ok(None) => {}
                Err(e) => {
                    if let Some(platform) = overlay.platform() {
                        platform.failed(PlatformError::new("playback event for the page", e));
                    }
                }
            }
        }
    }
}

fn event_script(event: &PlaybackEvent) -> Result<Option<String>, serde_json::Error> {
    let snapshot = &event.snapshot;
    Ok(Some(match event.kind {
        PlaybackEventKind::Started => "window._nativeEmit('playing')".to_owned(),
        PlaybackEventKind::Paused => "window._nativeEmit('paused')".to_owned(),
        PlaybackEventKind::Finished => "window._nativeEmit('finished')".to_owned(),
        PlaybackEventKind::Canceled => "window._nativeEmit('canceled')".to_owned(),
        PlaybackEventKind::Error => {
            let message = if event.error_message.is_empty() {
                "Playback error"
            } else {
                event.error_message.as_str()
            };
            let message = jfn_js_json::to_js_json(message)?;
            format!("window._nativeEmit('error',{message})")
        }
        PlaybackEventKind::SeekingChanged if event.flag => {
            "window._nativeEmit('seeking')".to_owned()
        }
        // Variant switch (same Jellyfin Id): JS's playerLoad path doesn't
        // fire its own pause UI, so drive the pause indicator from here.
        // Cleared on first-frame Started via the Started → 'playing' emit.
        PlaybackEventKind::TrackLoaded if snapshot.variant_switch_pending => {
            "window._nativeEmit('paused')".to_owned()
        }
        PlaybackEventKind::PositionChanged => {
            format!(
                "window._nativeUpdatePosition({})",
                snapshot.position_us / 1000
            )
        }
        PlaybackEventKind::DurationChanged => {
            format!(
                "window._nativeUpdateDuration({})",
                snapshot.duration_us / 1000
            )
        }
        PlaybackEventKind::RateChanged => format!("window._nativeSetRate({})", snapshot.rate),
        PlaybackEventKind::FullscreenChanged => {
            let fullscreen = matches!(snapshot.screen, ScreenMode::Fullscreen { .. });
            format!("window._nativeFullscreenChanged({fullscreen})")
        }
        PlaybackEventKind::BufferedRangesChanged => {
            let ranges: Vec<BufferedRange> = snapshot
                .buffered
                .iter()
                .map(|range| BufferedRange {
                    start: range.start_ticks,
                    end: range.end_ticks,
                })
                .collect();
            let ranges = jfn_js_json::to_js_json(&ranges)?;
            format!("window._nativeUpdateBufferedRanges({ranges})")
        }
        PlaybackEventKind::SeekingChanged
        | PlaybackEventKind::TrackLoaded
        | PlaybackEventKind::DisplayHzChanged
        | PlaybackEventKind::BufferingChanged
        | PlaybackEventKind::MediaTypeChanged
        | PlaybackEventKind::MetadataChanged
        | PlaybackEventKind::ArtworkChanged
        | PlaybackEventKind::QueueCapsChanged
        | PlaybackEventKind::Seeked => return Ok(None),
    }))
}

fn action_script(action: &PlaybackAction) -> Option<String> {
    match action {
        PlaybackAction::WebTransport(WebTransport::Next) => {
            Some("if(window._nativeHostInput) window._nativeHostInput(['next']);".to_owned())
        }
        PlaybackAction::WebTransport(WebTransport::Previous) => {
            Some("if(window._nativeHostInput) window._nativeHostInput(['previous']);".to_owned())
        }
        PlaybackAction::WebTransport(WebTransport::SeekToMs(ms)) => {
            Some(format!("if(window._nativeSeek) window._nativeSeek({ms});"))
        }
        PlaybackAction::ApplyTrackSelectionAndPlay(_) => None,
    }
}
