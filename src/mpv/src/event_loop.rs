//! Background thread that drains `mpv_wait_event` and delivers owned
//! [`Event`]s to a consumer.
//!
//! libmpv's event queue must be drained from somewhere; the standard pattern
//! is a dedicated thread blocked in `mpv_wait_event`. This module wraps that
//! loop so callers see a typed [`UnboundedReceiver<Event>`] instead of raw FFI.
//! The thread is the interop layer between mpv's event queue and tokio: it
//! owns the blocking wait, and everything downstream sees a tokio channel.
//!
//! The loop exits when:
//! - libmpv delivers `MPV_EVENT_SHUTDOWN` (forwarded to the consumer first), or
//! - [`EventLoop::stop`] is called, or
//! - an event cannot be decoded, or
//! - the consumer drops the receiver (send error breaks the loop).

use crate::api::WAIT_FOREVER;
use crate::event::Event;
use crate::handle::Handle;
use crate::node::DecodeError;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

#[derive(Debug, thiserror::Error)]
pub enum EventLoopError {
    #[error("mpv event: {0}")]
    Decode(#[from] DecodeError),
    #[error("the mpv event thread panicked")]
    Panicked,
}

pub struct EventLoop {
    handle: Arc<Handle>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<(), DecodeError>>>,
}

impl EventLoop {
    /// Spawn the drain thread. Returns the loop owner and an
    /// [`UnboundedReceiver`] for typed events. The wakeup callback on
    /// `handle` is left untouched — `mpv_wait_event(-1)` blocks until libmpv
    /// has something to deliver.
    ///
    /// # Errors
    /// The I/O error from spawning the drain thread.
    pub fn spawn(handle: Arc<Handle>) -> std::io::Result<(Self, UnboundedReceiver<Event>)> {
        let (tx, rx) = unbounded_channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let handle = Arc::clone(&handle);
            let stop = Arc::clone(&stop);
            thread::Builder::new()
                .name("jfn-mpv-events".into())
                .spawn(move || drain(&handle, &stop, &tx))?
        };
        Ok((
            Self {
                handle,
                stop,
                thread: Some(thread),
            },
            rx,
        ))
    }

    /// Signal the loop to exit and wake `mpv_wait_event` so the next
    /// iteration observes the flag. Joins the thread.
    ///
    /// # Errors
    /// What ended the drain thread early.
    pub fn stop(&mut self) -> Result<(), EventLoopError> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        self.stop.store(true, Ordering::Release);
        self.handle.wakeup();
        Ok(thread.join().map_err(|_panic| EventLoopError::Panicked)??)
    }
}

impl Drop for EventLoop {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            tracing::error!(target: "mpv", "{error}");
            std::process::exit(1);
        }
    }
}

fn drain(
    handle: &Handle,
    stop: &AtomicBool,
    tx: &UnboundedSender<Event>,
) -> Result<(), DecodeError> {
    while !stop.load(Ordering::Acquire) {
        match handle.wait_event(WAIT_FOREVER)? {
            // Timeout sentinel; spurious wakeup (e.g. from `Handle::wakeup`).
            Event::None => {}
            // Log messages go straight to tracing; consumers never see them.
            Event::LogMessage(ref m) => crate::log::forward_to_tracing(m),
            event => {
                let last = event == Event::Shutdown;
                if tx.send(event).is_err() || last {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}
