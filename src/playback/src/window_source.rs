//! The mpv-backed [`WindowSource`] macOS uses: live geometry comes from the
//! ingest extent cell that mpv's property observations feed. Windows, X11 and
//! Wayland own their windows and have their own sources.

use jfn_platform_abi::{
    MpvCreatedWindow, WindowPlacement, WindowSource, WindowState, WindowStateError,
};

pub struct MpvWindowSource;

pub static MPV_WINDOW_SOURCE: MpvWindowSource = MpvWindowSource;

impl WindowSource for MpvWindowSource {
    fn window_state(&self) -> Result<WindowState, WindowStateError> {
        let Some(extent) = crate::ingest_driver::jfn_playback_window_extent() else {
            return Err(WindowStateError::NoWindow);
        };
        let lease = jfn_platform_abi::try_lease().ok_or(WindowStateError::NoPlatform)?;
        Ok(WindowState {
            extent,
            position: lease.platform().window_position()?.map(|p| p.position()),
            maximized: crate::ingest_driver::jfn_playback_window_maximized(),
            fullscreen: crate::ingest_driver::jfn_playback_fullscreen(),
            web_top: 0,
            basis: jfn_platform_abi::WindowBasis::FIXED,
        })
    }

    fn window_placement(&self) -> Result<Option<WindowPlacement>, WindowStateError> {
        let lease = jfn_platform_abi::try_lease().ok_or(WindowStateError::NoPlatform)?;
        lease.platform().window_position()
    }
}

impl MpvCreatedWindow for MpvWindowSource {}
