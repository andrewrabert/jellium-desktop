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
//! - the consumer drops the receiver (send error breaks the loop).

use crate::event::Event;
use crate::handle::Handle;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

pub struct EventLoop {
    handle: Arc<Handle>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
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
    /// iteration observes the flag. Joins the thread; an error is its panic.
    ///
    /// # Errors
    /// The drain thread's panic payload when it panicked.
    pub fn stop(&mut self) -> thread::Result<()> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        self.stop.store(true, Ordering::Release);
        self.handle.wakeup();
        thread.join()
    }
}

impl Drop for EventLoop {
    fn drop(&mut self) {
        if self.stop().is_err() {
            tracing::error!(target: "mpv", "event thread panicked");
        }
    }
}

fn drain(handle: &Handle, stop: &AtomicBool, tx: &UnboundedSender<Event>) {
    loop {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let event = handle.wait_event(-1.0);
        match event {
            // Timeout sentinel; spurious wakeup (e.g. from `Handle::wakeup`).
            Event::None => {}
            // Log messages go straight to tracing; consumers never see them.
            Event::LogMessage(ref m) => crate::log::forward_to_tracing(m),
            Event::Shutdown => {
                // Forward shutdown so consumers can react, then exit.
                let _ = tx.send(Event::Shutdown);
                return;
            }
            other => {
                if tx.send(other).is_err() {
                    return;
                }
            }
        }
    }
}
