//! Page-derived chrome inputs.
//!
//! Held below both jfn-cef, which writes them from jellyfin-web's bindings,
//! and the application shell, which draws the titlebar from them.

use tokio::sync::watch;

use crate::types::{PlaybackEvent, PlaybackEventKind};

#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub struct ChromeState {
    pub video_active: bool,
    pub osd_visible: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Chrome(watch::Sender<ChromeState>);

impl Chrome {
    pub fn set_video_active(&self, active: bool) {
        self.update(|s| s.video_active = active);
    }

    pub fn set_osd_visible(&self, visible: bool) {
        self.update(|s| s.osd_visible = visible);
    }

    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<ChromeState> {
        self.0.subscribe()
    }

    pub(crate) fn deliver(&self, ev: &PlaybackEvent) {
        match ev.kind {
            PlaybackEventKind::Finished { .. }
            | PlaybackEventKind::Canceled { .. }
            | PlaybackEventKind::Error { .. } => {
                self.set_video_active(false);
                self.set_osd_visible(false);
            }
            _ => {}
        }
    }

    fn update(&self, f: impl FnOnce(&mut ChromeState)) {
        self.0.send_if_modified(|state| {
            let before = *state;
            f(state);
            *state != before
        });
    }
}
