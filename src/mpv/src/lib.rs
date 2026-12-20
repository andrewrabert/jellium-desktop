//! Safe Rust bindings for libmpv (`mpv/client.h`).
//!
//! Scope is the control plane: handle lifecycle, options, properties,
//! commands, events, logging. Render APIs (`mpv/render.h`,
//! `mpv/render_gl.h`) are intentionally excluded — the desktop client uses
//! the mpv-as-window model where mpv owns its own window/GPU and libmpv is
//! only the control surface.

#![warn(unsafe_op_in_unsafe_fn)]

pub mod sys;

mod command;
mod error;
mod event;
mod event_loop;
mod extra;
mod handle;
mod log;
mod node;
mod property;

pub mod api;
pub mod boot;
pub mod capabilities;
pub mod color;
pub mod probe;

pub use command::Command;
pub use error::{Error, Result, check};
pub use event::{
    EndFileReason, Event, FIRE_AND_FORGET_REPLY, LogMessage, ObserveId, PropertyValue,
    ReplyUserdata,
};
pub use event_loop::{EventLoop, EventLoopError};
pub use handle::{ClientError, Handle, ReadError, WakeupCallback};
pub use log::{LogLevel, forward_to_tracing as forward_log_to_tracing};
pub use node::{DecodeError, Node, NodeArray, NodeMap};
pub use property::Format;
