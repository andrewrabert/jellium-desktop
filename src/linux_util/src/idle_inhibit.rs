use std::os::fd::OwnedFd;

use tokio::sync::mpsc::UnboundedReceiver;
use zbus::Connection;
use zbus::OwnedFd as ZOwnedFd;

const LEVEL_SYSTEM: u32 = 1;
const LEVEL_DISPLAY: u32 = 2;

const fn what_for(level: u32) -> Option<&'static str> {
    match level {
        LEVEL_SYSTEM => Some("sleep"),
        LEVEL_DISPLAY => Some("idle:sleep"),
        _ => None,
    }
}

pub fn set(level: u32) {
    crate::dbus::inhibit(level);
}

pub(crate) async fn run(mut rx: UnboundedReceiver<u32>) {
    let mut bus: Option<Connection> = None;
    let mut held: Option<OwnedFd> = None;
    while let Some(level) = rx.recv().await {
        drop(held.take());
        let Some(what) = what_for(level) else {
            continue;
        };

        if bus.is_none() {
            match Connection::system().await {
                Ok(c) => bus = Some(c),
                Err(e) => {
                    tracing::error!("idle_inhibit: system bus connect failed: {}", e);
                    continue;
                }
            }
        }
        let Some(conn) = bus.as_ref() else {
            continue;
        };

        let reply = conn
            .call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "Inhibit",
                &(what, "Jellium Desktop", "Media playback", "block"),
            )
            .await;
        match reply {
            Ok(msg) => match msg.body().deserialize::<ZOwnedFd>() {
                Ok(fd) => held = Some(fd.into()),
                Err(e) => tracing::error!("idle_inhibit: Inhibit reply not fd: {}", e),
            },
            Err(e) => tracing::error!("idle_inhibit: Inhibit call failed: {}", e),
        }
    }
    drop(held.take());
}
