use std::sync::{Arc, Weak};

use jfn_mpv::{Error, Handle, Result};
use parking_lot::Mutex;

/// The mpv that playback drives, borrowed from its owner: it answers from
/// [`Player::attach`] until that owner terminates it.
#[derive(Clone, Default)]
pub struct Player(Arc<Mutex<Weak<Handle>>>);

impl Player {
    pub fn attach(&self, mpv: &Arc<Handle>) {
        *self.0.lock() = Arc::downgrade(mpv);
    }

    /// # Errors
    /// `MPV_ERROR_UNINITIALIZED` before mpv is attached and after it ends.
    pub fn mpv(&self) -> Result<Arc<Handle>> {
        self.0.lock().upgrade().ok_or_else(Error::uninitialized)
    }
}
