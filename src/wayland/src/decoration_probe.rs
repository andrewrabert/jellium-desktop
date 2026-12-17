//! Registry probe for decoration-related globals.

use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::{delegate_registry, registry_handlers};
use wayland_client::globals::{GlobalError, registry_queue_init};
use wayland_client::{ConnectError, Connection};

#[derive(Copy, Clone, Debug)]
pub struct DecorationGlobals {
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

#[derive(Debug, thiserror::Error)]
pub enum DecorationProbeError {
    #[error("decoration probe connection: {0}")]
    Connect(#[from] ConnectError),
    #[error("decoration probe registry: {0}")]
    Registry(#[from] GlobalError),
    #[error("decoration probe thread: {0}")]
    Thread(#[from] std::io::Error),
    #[error("the decoration probe ended without an answer")]
    Unanswered,
    #[error("the decoration probe was not started")]
    NotStarted,
    #[error("the decoration probe has already answered")]
    AlreadyAnswered,
}

fn probe() -> Result<DecorationGlobals, DecorationProbeError> {
    let conn = Connection::connect_to_env()?;
    let (globals, _queue) = registry_queue_init::<ProbeState>(&conn)?;
    Ok(DecorationGlobals {
        kde_palette: RegistryState::new(&globals)
            .globals_by_interface(KDE_PALETTE_MANAGER)
            .next()
            .is_some(),
    })
}

/// The answer of a [`probe`] that is under way on its own thread.
pub type Pending = tokio::sync::oneshot::Receiver<Result<DecorationGlobals, DecorationProbeError>>;

pub fn start() -> Result<Pending, DecorationProbeError> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("wl-deco-probe".into())
        .spawn(move || tx.send(probe()))?;
    Ok(rx)
}

pub async fn answer(pending: Pending) -> Result<DecorationGlobals, DecorationProbeError> {
    pending
        .await
        .map_err(|_| DecorationProbeError::Unanswered)?
}
