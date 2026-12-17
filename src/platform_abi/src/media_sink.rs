//! OS media-session integration (MPRIS / `MPNowPlaying` / SMTC).
//!
//! Sinks are consumers of playback state only — mpv remains the
//! authoritative source; a sink never determines playback state.

pub trait MediaSink: Send + Sync {
    /// Sinks register their event delivery with the playback coordinator here.
    ///
    /// # Errors
    /// Fails when the media session cannot be started.
    fn start(&self, instance: &crate::Instance) -> Result<(), crate::PlatformError>;
    /// # Errors
    /// Fails with what ended the media session early.
    fn stop(&self) -> Result<(), crate::PlatformError>;
}
