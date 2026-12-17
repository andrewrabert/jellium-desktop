//! Spawn `xdg-open <url>` detached. Caller ensures the URL is non-empty and
//! doesn't start with '-'. Also used to open local paths (xdg-open handles
//! both URLs and filesystem paths).

use std::ffi::OsStr;
use std::io;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;

use jfn_platform_abi::DetachError;
use jfn_playback::Shutdown;
use parking_lot::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// Before launching `xdg-open`, determine how to handle the `WAYLAND_DISPLAY` environment variable.
#[derive(Clone, Copy)]
enum WaylandDisplay<'a> {
    /// Use the current value of `WAYLAND_DISPLAY` from the environment.
    Inherit,
    /// Override the current value of `WAYLAND_DISPLAY` with the given string.
    Set(&'a str),
    /// Remove `WAYLAND_DISPLAY` from the environment.
    Unset,
}

#[derive(Debug, thiserror::Error)]
pub enum XdgOpenError {
    #[error("xdg-open could not be awaited: {0}")]
    Wait(#[from] io::Error),
    #[error("xdg-open failed: {0}")]
    Exit(ExitStatus),
}

pub struct XdgOpen {
    failures: UnboundedSender<XdgOpenError>,
    failed: Mutex<UnboundedReceiver<XdgOpenError>>,
    shutdown: Shutdown,
}

impl XdgOpen {
    /// An `xdg-open` that does not open its target requests `shutdown`;
    /// [`XdgOpen::finish`] returns why.
    #[must_use]
    pub fn new(shutdown: Shutdown) -> Self {
        let (failures, failed) = unbounded_channel();
        Self {
            failures,
            failed: Mutex::new(failed),
            shutdown,
        }
    }

    /// # Errors
    /// Fails when `xdg-open` or the thread awaiting it cannot be started.
    pub fn open(&self, target: impl AsRef<OsStr>) -> io::Result<()> {
        self.spawn(target.as_ref(), WaylandDisplay::Inherit)
    }

    /// Open the given URL using `xdg-open`, with optional control over the `WAYLAND_DISPLAY` environment variable.
    ///
    /// # Errors
    /// Fails when `xdg-open` or the thread awaiting it cannot be started.
    pub fn open_with_wayland_display(
        &self,
        target: impl AsRef<OsStr>,
        wayland_display: Option<&str>,
    ) -> io::Result<()> {
        let display = wayland_display.map_or(WaylandDisplay::Unset, WaylandDisplay::Set);
        self.spawn(target.as_ref(), display)
    }

    /// # Errors
    /// Fails with every `xdg-open` that did not open its target.
    pub fn finish(&self) -> Result<(), DetachError> {
        let mut failed = self.failed.lock();
        DetachError::first(
            std::iter::from_fn(|| failed.try_recv().ok())
                .map(|error| Err(DetachError::new("opening a link", error))),
        )
    }

    fn spawn(&self, target: &OsStr, wayland_display: WaylandDisplay<'_>) -> io::Result<()> {
        let mut command = Command::new("xdg-open");
        command
            .arg(target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        // apply the WAYLAND_DISPLAY handling as specified by the caller.
        match wayland_display {
            WaylandDisplay::Inherit => {}
            WaylandDisplay::Set(display) => {
                command.env("WAYLAND_DISPLAY", display);
            }
            WaylandDisplay::Unset => {
                command.env_remove("WAYLAND_DISPLAY");
            }
        }

        // spawn the process
        let mut child = command.spawn()?;
        let failures = self.failures.clone();
        let shutdown = self.shutdown.clone();
        // xdg-open exits quickly after daemonizing the real handler; reap it.
        thread::Builder::new()
            .name("jfn-xdg-open".into())
            .spawn(move || {
                let error = match child.wait() {
                    Ok(status) if status.success() => return,
                    Ok(status) => XdgOpenError::Exit(status),
                    Err(error) => XdgOpenError::Wait(error),
                };
                if let Err(unowned) = failures.send(error) {
                    tracing::error!("{}", unowned.0);
                    std::process::exit(1);
                }
                shutdown.request();
            })?;
        Ok(())
    }
}
