//! Playback state machine + coordinator.

pub mod chrome;
mod coordinator;
pub mod hotkey;
pub mod idle_inhibit_sink;
mod ingest;
pub mod ingest_driver;
pub mod lifecycle;
mod player;
pub mod shutdown;
pub mod sink_core;
mod state_machine;
mod types;
pub mod window_source;

pub use coordinator::{CoordinatorError, CoordinatorHandle, Input, PlaybackCoordinator};
pub use hotkey::*;
pub use ingest_driver::MpvIngestion;
pub use player::Player;
pub use shutdown::Shutdown;
pub use state_machine::PlaybackStateMachine;
pub use types::*;
