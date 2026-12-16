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
use jfn_color::Rgb;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;

pub struct EventLoop {
    handle: Arc<Handle>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    color_wake: tokio::task::JoinHandle<()>,
}

impl EventLoop {
    /// Spawn the drain thread. Returns the loop owner and an
    /// [`UnboundedReceiver`] for typed events. The wakeup callback on
    /// `handle` is left untouched — `mpv_wait_event(-1)` blocks until libmpv
    /// has something to deliver.
    ///
    /// # Errors
    /// The I/O error from spawning the drain thread.
    pub fn spawn(
        handle: Arc<Handle>,
        rt: &tokio::runtime::Handle,
        mut theme_color: watch::Receiver<Rgb>,
    ) -> std::io::Result<(Self, UnboundedReceiver<Event>)> {
        let mut color_changes = theme_color.clone();
        theme_color.mark_changed();
        let (tx, rx) = unbounded_channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let handle = Arc::clone(&handle);
            let stop = Arc::clone(&stop);
            thread::Builder::new()
                .name("jfn-mpv-events".into())
                .spawn(move || drain(&handle, &stop, &tx, &mut theme_color))?
        };
        let waking = Arc::downgrade(&handle);
        let color_wake = rt.spawn(async move {
            while color_changes.changed().await.is_ok() {
                let Some(handle) = waking.upgrade() else {
                    return;
                };
                handle.wakeup();
            }
        });
        Ok((
            Self {
                handle,
                stop,
                thread: Some(thread),
                color_wake,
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
        self.color_wake.abort();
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

fn drain(
    handle: &Handle,
    stop: &AtomicBool,
    tx: &UnboundedSender<Event>,
    theme_color: &mut watch::Receiver<Rgb>,
) {
    loop {
        if stop.load(Ordering::Acquire) {
            return;
        }
        if theme_color.has_changed().unwrap_or(false) {
            let color = theme_color.borrow_and_update().to_string();
            if let Err(e) = handle.set_property_string_async(0, "background-color", &color) {
                tracing::warn!(target: "mpv", "background-color {color}: {e}");
            }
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
