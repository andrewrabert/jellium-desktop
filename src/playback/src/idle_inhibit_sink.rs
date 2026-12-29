//! Idle-inhibit sink. Watches phase + `media_type` transitions and drives
//! the platform idle-inhibit level.

use jfn_platform_abi::{IdleInhibitLevel, LivePlatform};

use crate::types::{MediaType, PlaybackEvent, PlaybackEventKind, PlaybackPhase, PlaybackSnapshot};

fn apply(platform: &LivePlatform, snap: &PlaybackSnapshot) {
    let level = if snap.phase != PlaybackPhase::Playing {
        IdleInhibitLevel::None
    } else if snap.media_type == MediaType::Audio {
        IdleInhibitLevel::System
    } else {
        IdleInhibitLevel::Display
    };
    if let Some(lease) = platform.lease()
        && let Err(error) = lease.platform().set_idle_inhibit(level)
    {
        tracing::error!("idle inhibit: {error}");
    }
}

pub(crate) fn deliver(platform: &LivePlatform, ev: &PlaybackEvent) {
    match ev.kind {
        PlaybackEventKind::Started { .. }
        | PlaybackEventKind::Paused { .. }
        | PlaybackEventKind::Finished { .. }
        | PlaybackEventKind::Canceled { .. }
        | PlaybackEventKind::Error { .. }
        | PlaybackEventKind::MediaTypeChanged => apply(platform, &ev.snapshot),
        _ => {}
    }
}
