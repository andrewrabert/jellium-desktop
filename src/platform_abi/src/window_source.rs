/// Wakes everything that follows the window. Callbacks run on the publishing
/// thread, so they post their work without blocking it.
pub use crate::subscriptions::Subscribers as WindowChanges;
pub use crate::subscriptions::Subscription as WindowSubscription;

use crate::geometry::{
    ExtentError, PointsToPixelsError, WindowBasis, WindowExtent, WindowPlacement, WindowPos,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowState {
    pub extent: WindowExtent,
    pub position: Option<WindowPos>,
    pub maximized: bool,
    pub fullscreen: bool,
    pub web_top: std::ffi::c_int,
    pub basis: WindowBasis,
}

#[derive(Clone, Copy, Debug, PartialEq, thiserror::Error)]
pub enum WindowStateError {
    #[error("the window does not exist yet")]
    NoWindow,
    #[error("the window has stated no web offset yet")]
    WebOffsetUnstated,
    #[error(transparent)]
    Extent(#[from] ExtentError),
    #[error("the window DPI is zero")]
    ZeroDpi,
    #[error("the window's client rect could not be read")]
    ClientRect,
    #[error("the window rect could not be read")]
    WindowRect,
    #[error("the window's monitor info could not be read")]
    MonitorInfo,
    #[error("the display scale could not be read")]
    DisplayScale,
    #[error("window position: {0}")]
    Position(#[from] PointsToPixelsError),
    #[error("the platform is gone")]
    NoPlatform,
}

pub trait WindowSource: Send + Sync {
    /// # Errors
    /// Fails when the window does not exist yet or its state is incoherent.
    fn window_state(&self) -> Result<WindowState, WindowStateError>;

    /// # Errors
    /// Fails when [`WindowSource::window_state`] fails.
    fn window_placement(&self) -> Result<Option<WindowPlacement>, WindowStateError> {
        Ok(self
            .window_state()?
            .position
            .map(|position| WindowPlacement::new(None, position)))
    }
}
