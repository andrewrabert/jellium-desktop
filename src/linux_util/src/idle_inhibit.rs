use std::os::fd::OwnedFd;

use tokio::sync::mpsc::UnboundedReceiver;
use zbus::Connection;
use zbus::OwnedFd as ZOwnedFd;

use jfn_platform_abi::IdleInhibitLevel;

#[derive(Debug, thiserror::Error)]
pub enum IdleInhibitError {
    #[error("system bus connection: {0}")]
    Connect(#[source] zbus::Error),
    #[error("logind Inhibit call: {0}")]
    Inhibit(#[source] zbus::Error),
    #[error("logind Inhibit reply holds no descriptor: {0}")]
    Reply(#[source] zbus::Error),
}

pub async fn run(mut rx: UnboundedReceiver<IdleInhibitLevel>) -> Result<(), IdleInhibitError> {
    let mut bus: Option<Connection> = None;
    let mut held: Option<OwnedFd> = None;
    while let Some(level) = rx.recv().await {
        drop(held.take());
        let what = match level {
            IdleInhibitLevel::System => "sleep",
            IdleInhibitLevel::Display => "idle:sleep",
            IdleInhibitLevel::None => continue,
        };

        let conn = match &mut bus {
            Some(conn) => conn,
            None => bus.insert(
                Connection::system()
                    .await
                    .map_err(IdleInhibitError::Connect)?,
            ),
        };

        let reply = conn
            .call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "Inhibit",
                &(what, "Jellium Desktop", "Media playback", "block"),
            )
            .await
            .map_err(IdleInhibitError::Inhibit)?;
        let fd = reply
            .body()
            .deserialize::<ZOwnedFd>()
            .map_err(IdleInhibitError::Reply)?;
        held = Some(fd.into());
    }
    drop(held.take());
    Ok(())
}
