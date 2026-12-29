//! Opens URLs and filesystem paths through `xdg-open`.

use std::ffi::OsStr;
use std::process::Stdio;

use tokio::process::Command;
use tokio::runtime::Handle;

#[derive(Clone, Copy)]
pub enum WaylandDisplay<'a> {
    Inherit,
    Set(&'a str),
    Unset,
}

pub struct XdgOpen {
    rt: Handle,
}

impl XdgOpen {
    #[must_use]
    pub const fn new(rt: Handle) -> Self {
        Self { rt }
    }

    pub fn open(&self, target: impl AsRef<OsStr>, wayland_display: WaylandDisplay<'_>) {
        let mut command = Command::new("xdg-open");
        command
            .arg(target.as_ref())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        match wayland_display {
            WaylandDisplay::Inherit => {}
            WaylandDisplay::Set(display) => {
                command.env("WAYLAND_DISPLAY", display);
            }
            WaylandDisplay::Unset => {
                command.env_remove("WAYLAND_DISPLAY");
            }
        }
        drop(self.rt.spawn(async move {
            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(error) => {
                    tracing::error!(?error, "starting xdg-open failed");
                    return;
                }
            };
            match child.wait().await {
                Ok(status) if status.success() => {}
                Ok(status) => tracing::error!(?status, "xdg-open failed"),
                Err(error) => {
                    tracing::error!(?error, "waiting for xdg-open failed");
                    if let Err(error) = child.kill().await {
                        tracing::error!(?error, "killing xdg-open failed");
                    }
                }
            }
        }));
    }
}
