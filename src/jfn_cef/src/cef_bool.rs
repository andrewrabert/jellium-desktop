//! The `int` CEF's C API passes for a yes or no.

use std::ffi::c_int;

/// CEF's C boolean: zero is false, every other value is true.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CefBool {
    False,
    True,
}

/// CEF answered a request with false.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("CEF refused the request")]
pub struct Refused;

impl CefBool {
    pub const fn accepted(self) -> Result<(), Refused> {
        match self {
            Self::False => Err(Refused),
            Self::True => Ok(()),
        }
    }
}

impl From<c_int> for CefBool {
    fn from(answer: c_int) -> Self {
        if answer == 0 { Self::False } else { Self::True }
    }
}

impl From<bool> for CefBool {
    fn from(answer: bool) -> Self {
        if answer { Self::True } else { Self::False }
    }
}

impl From<CefBool> for c_int {
    fn from(answer: CefBool) -> Self {
        match answer {
            CefBool::False => 0,
            CefBool::True => 1,
        }
    }
}

/// What a handler's return value tells CEF to do with the event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handling {
    /// CEF runs its default implementation.
    Default,
    /// The handler dealt with the event; CEF does nothing more.
    Handled,
}

impl From<Handling> for c_int {
    fn from(handling: Handling) -> Self {
        CefBool::from(handling == Handling::Handled).into()
    }
}
