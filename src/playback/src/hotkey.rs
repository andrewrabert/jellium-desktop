//! Hotkey decision logic.
//!
//! Pure classifier: the input dispatcher hands us a key-down's
//! `windows_key_code` + CEF modifier mask and we return the action to
//! perform. Bindings live here so platform translators stay generic.
//!
//! Fullscreen is only meaningful when the video player is the active
//! content. Music playback ignores fullscreen hotkeys; a paused video
//! still counts as "active" because the user may want to toggle
//! fullscreen while paused.

use crate::types::{MediaType, PlaybackPhase, PlaybackSnapshot, PlayerPresence};

/// What a key-down does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyAction {
    Shutdown,
    ToggleFullscreen,
    /// No hotkey: the key belongs to whichever view has the focus.
    Forward,
}

// Stable Windows VK codes (also what CefKeyEvent.windows_key_code carries).
const VK_F: i32 = 0x46;
const VK_F4: i32 = 0x73;
const VK_F11: i32 = 0x7A;

// Mirror of CEF's EVENTFLAG_ALT_DOWN (include/internal/cef_types.h).
const EVENTFLAG_ALT_DOWN: u32 = 1 << 3;

fn video_player_active(s: &PlaybackSnapshot) -> bool {
    s.media_type == MediaType::Video
        && s.presence == PlayerPresence::Present
        && s.phase != PlaybackPhase::Stopped
}

impl HotkeyAction {
    #[must_use]
    pub fn of_keydown(windows_key_code: i32, modifiers: u32, playback: &PlaybackSnapshot) -> Self {
        match windows_key_code {
            VK_F4 if (modifiers & EVENTFLAG_ALT_DOWN) != 0 => Self::Shutdown,
            VK_F | VK_F11 if video_player_active(playback) => Self::ToggleFullscreen,
            _ => Self::Forward,
        }
    }
}
