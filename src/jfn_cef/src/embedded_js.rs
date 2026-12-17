//! Embedded JS shim sources, included at compile time from `src/web/*.js`.

use crate::injection::InjectedScript;

pub const fn get(script: InjectedScript) -> &'static str {
    match script {
        InjectedScript::NativeShim => include_str!("../../web/native-shim.js"),
        InjectedScript::MpvPlayerBase => include_str!("../../web/mpv-player-base.js"),
        InjectedScript::MpvVideoPlayer => include_str!("../../web/mpv-video-player.js"),
        InjectedScript::MpvAudioPlayer => include_str!("../../web/mpv-audio-player.js"),
        InjectedScript::InputPlugin => include_str!("../../web/input-plugin.js"),
        InjectedScript::SelectMenu => include_str!("../../web/select-menu.js"),
    }
}
