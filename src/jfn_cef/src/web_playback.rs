use std::sync::Weak;

use serde::Serialize;
use tokio::sync::mpsc::UnboundedReceiver;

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

fn emit_signal(load_id: Option<u64>, signal: &str) -> String {
    load_id.map_or_else(
        || format!("window._nativeEmit('{signal}')"),
        |id| format!("window._nativeEmitForLoad({id},'{signal}')"),
    )
}

fn event_script(event: &PlaybackEvent) -> Result<Option<String>, serde_json::Error> {
    let snapshot = &event.snapshot;
    Ok(Some(match &event.kind {
        PlaybackEventKind::Started { load_id } => emit_signal(*load_id, "playing"),
        PlaybackEventKind::Paused { load_id } => emit_signal(*load_id, "paused"),
        PlaybackEventKind::Finished { load_id } => emit_signal(*load_id, "finished"),
        PlaybackEventKind::Canceled { load_id } => emit_signal(*load_id, "canceled"),
        PlaybackEventKind::Error { load_id, message } => {
            let message = if message.is_empty() {
                "Playback error"
            } else {
                message.as_str()
            };
            let message = jfn_js_json::to_js_json(message)?;
            load_id.map_or_else(
                || format!("window._nativeEmit('error',{message})"),
                |id| format!("window._nativeEmitForLoad({id},'error',{message})"),
            )
        }
        PlaybackEventKind::SeekingChanged {
            load_id,
            seeking: true,
        } => emit_signal(*load_id, "seeking"),
        // Variant switch (same Jellyfin Id): JS's playerLoad path doesn't
        // fire its own pause UI, so drive the pause indicator from here.
        // Cleared on first-frame Started via the Started → 'playing' emit.
        PlaybackEventKind::TrackLoaded { load_id } if snapshot.variant_switch_pending => {
            emit_signal(*load_id, "paused")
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
        PlaybackEventKind::SeekingChanged { .. }
        | PlaybackEventKind::TrackLoaded { .. }
        | PlaybackEventKind::DisplayHzChanged
        | PlaybackEventKind::BufferingChanged { .. }
        | PlaybackEventKind::MediaTypeChanged
        | PlaybackEventKind::MetadataChanged(_)
        | PlaybackEventKind::ArtworkChanged(_)
        | PlaybackEventKind::QueueCapsChanged { .. }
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

#[cfg(test)]
mod tests {
    use super::*;
    use jfn_playback::PlaybackSnapshot;

    fn event(kind: PlaybackEventKind) -> PlaybackEvent {
        PlaybackEvent {
            kind,
            snapshot: PlaybackSnapshot::default(),
        }
    }

    #[test]
    fn event_script_uses_load_scoped_emit_when_load_id_is_present() {
        let started = event(PlaybackEventKind::Started { load_id: Some(7) });
        assert_eq!(
            event_script(&started).expect("script").as_deref(),
            Some("window._nativeEmitForLoad(7,'playing')")
        );

        let canceled = event(PlaybackEventKind::Canceled { load_id: Some(3) });
        assert_eq!(
            event_script(&canceled).expect("script").as_deref(),
            Some("window._nativeEmitForLoad(3,'canceled')")
        );

        let error = event(PlaybackEventKind::Error {
            load_id: Some(9),
            message: "decode failed".into(),
        });
        assert_eq!(
            event_script(&error).expect("script").as_deref(),
            Some("window._nativeEmitForLoad(9,'error',\"decode failed\")")
        );

        let mut variant = event(PlaybackEventKind::TrackLoaded { load_id: Some(4) });
        variant.snapshot.variant_switch_pending = true;
        assert_eq!(
            event_script(&variant).expect("script").as_deref(),
            Some("window._nativeEmitForLoad(4,'paused')")
        );
    }
}
