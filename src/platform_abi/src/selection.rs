//! The selection that exists on two backends out of four.

use tokio::sync::oneshot;

use crate::PlatformError;

/// The seat's primary selection: a distinct selection with its own protocol
/// object, not a second mode of the clipboard.
pub trait PrimarySelection: Send + Sync {
    /// # Errors
    /// Fails when the selection read cannot be started.
    fn read_text_async(&self) -> Result<oneshot::Receiver<Option<String>>, PlatformError>;

    /// A backend that cannot take the selection leaves the previous contents.
    ///
    /// # Errors
    /// Fails when the selection cannot take `text`.
    fn write_text(&self, text: &str) -> Result<(), PlatformError>;
}
