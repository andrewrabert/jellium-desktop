//! The mpv-backed [`WindowSource`] macOS uses: live geometry comes from the
//! ingest extent cell that mpv's property observations feed. Windows, X11 and
//! Wayland own their windows and have their own sources.

use jfn_platform_abi::{
    MpvCreatedWindow, WindowPlacement, WindowSource, WindowState, WindowStateError,
};

use crate::coordinator::CoordinatorHandle;

pub struct MpvWindowSource {
    playback: CoordinatorHandle,
}

impl MpvWindowSource {
    #[must_use]
    pub const fn new(playback: CoordinatorHandle) -> Self {
        Self { playback }
    }
}

impl WindowSource for MpvWindowSource {
    fn window_state(&self) -> Result<WindowState, WindowStateError> {
        let observed = self.playback.observed();
        let Some(extent) = observed.window_extent() else {
            return Err(WindowStateError::NoWindow);
        };
        let lease = self
            .playback
            .platform()
            .lease()
            .ok_or(WindowStateError::NoPlatform)?;
        Ok(WindowState {
            extent,
            position: lease.platform().window_position()?.map(|p| p.position()),
            maximized: observed.window_maximized(),
            fullscreen: observed.fullscreen(),
            web_top: 0,
            basis: jfn_platform_abi::WindowBasis::FIXED,
        })
    }

    fn window_placement(&self) -> Result<Option<WindowPlacement>, WindowStateError> {
        let lease = self
            .playback
            .platform()
            .lease()
            .ok_or(WindowStateError::NoPlatform)?;
        lease.platform().window_position()
    }
}

impl MpvCreatedWindow for MpvWindowSource {}
