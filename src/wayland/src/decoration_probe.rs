//! Registry probe for decoration-related globals.

use std::time::Duration;

use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::{delegate_registry, registry_handlers};
use wayland_client::Connection;
use wayland_client::globals::registry_queue_init;

#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct DecorationGlobals {
    /// `org_kde_kwin_server_decoration_palette_manager` — SSD can be tinted.
    pub(crate) kde_palette: bool,
}

const KDE_PALETTE_MANAGER: &str = "org_kde_kwin_server_decoration_palette_manager";

struct ProbeState {
    registry_state: RegistryState,
}

impl ProvidesRegistryState for ProbeState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![];
}

delegate_registry!(ProbeState);

fn probe() -> DecorationGlobals {
    if std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("WAYLAND_SOCKET").is_none()
    {
        return DecorationGlobals::default();
    }
    let Ok(conn) = Connection::connect_to_env() else {
        return DecorationGlobals::default();
    };
    let Ok((globals, _queue)) = registry_queue_init::<ProbeState>(&conn) else {
        return DecorationGlobals::default();
    };
    DecorationGlobals {
        kde_palette: RegistryState::new(&globals)
            .globals_by_interface(KDE_PALETTE_MANAGER)
            .next()
            .is_some(),
    }
}

/// The answer of a [`probe`] that is under way on its own thread.
pub(crate) type Pending = tokio::sync::oneshot::Receiver<DecorationGlobals>;

/// Starts [`probe`] on a throwaway thread: the round trip blocks indefinitely
/// if the compositor stalls, so it never runs on the thread that started it.
/// `None` when the thread could not be spawned.
pub(crate) fn start() -> Option<Pending> {
    let (tx, rx) = tokio::sync::oneshot::channel::<DecorationGlobals>();
    std::thread::Builder::new()
        .name("wl-deco-probe".into())
        .spawn(move || {
            let _ = tx.send(probe());
        })
        .ok()?;
    Some(rx)
}

/// The answer of a probe that [`start`] started. The probe is abandoned on
/// timeout, and reads as no globals then.
pub(crate) async fn answer(pending: Pending, timeout: Duration) -> DecorationGlobals {
    match tokio::time::timeout(timeout, pending).await {
        Ok(Ok(globals)) => globals,
        Ok(Err(_)) | Err(_) => DecorationGlobals::default(),
    }
}
