use jfn_platform_abi::{DetachError, IdleInhibitLevel};
use jfn_playback::{PlaybackEvent, Shutdown};
use parking_lot::Mutex;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;

use crate::idle_inhibit::{self, IdleInhibitError};
use crate::mpris::service::{self, MprisError};

struct Running {
    mpris: UnboundedSender<service::Work>,
    inhibit: UnboundedSender<IdleInhibitLevel>,
    /// The playback-event subscription is handed to the MPRIS task at most
    /// once, however many times the media sink starts and stops.
    mpris_subscribed: bool,
    mpris_task: JoinHandle<Result<(), MprisError>>,
    inhibit_task: JoinHandle<Result<(), IdleInhibitError>>,
}

enum Phase {
    NotStarted,
    Running(Running),
    Ended,
}

/// The MPRIS service and the idle inhibitor. The platform owns them and stops
/// them.
pub struct Dbus {
    phase: Mutex<Phase>,
    shutdown: Shutdown,
}

impl Dbus {
    #[must_use]
    pub const fn new(shutdown: Shutdown) -> Self {
        Self {
            phase: Mutex::new(Phase::NotStarted),
            shutdown,
        }
    }

    /// Either task failing requests the app's shutdown.
    ///
    /// # Errors
    /// Fails when they were started before.
    pub fn start(&self, rt: &Handle) -> Result<(), DbusError> {
        let mut phase = self.phase.lock();
        if !matches!(*phase, Phase::NotStarted) {
            return Err(DbusError::AlreadyStarted);
        }
        let (mpris, mpris_work) = unbounded_channel();
        let (inhibit, inhibit_levels) = unbounded_channel();
        *phase = Phase::Running(Running {
            mpris,
            inhibit,
            mpris_subscribed: false,
            mpris_task: rt.spawn({
                let shutdown = self.shutdown.clone();
                async move {
                    service::run(mpris_work)
                        .await
                        .inspect_err(|_| shutdown.request())
                }
            }),
            inhibit_task: rt.spawn({
                let shutdown = self.shutdown.clone();
                async move {
                    idle_inhibit::run(inhibit_levels)
                        .await
                        .inspect_err(|_| shutdown.request())
                }
            }),
        });
        drop(phase);
        Ok(())
    }

    /// Returns once both tasks have ended.
    ///
    /// # Errors
    /// Fails with what ended either task early.
    pub async fn stop(&self) -> Result<(), DetachError> {
        let previous = std::mem::replace(&mut *self.phase.lock(), Phase::Ended);
        let Phase::Running(Running {
            mpris,
            inhibit,
            mpris_subscribed: _,
            mpris_task,
            inhibit_task,
        }) = previous
        else {
            return Ok(());
        };
        drop(mpris);
        drop(inhibit);
        let (mpris, inhibit) = (mpris_task.await, inhibit_task.await);
        DetachError::first([
            match mpris {
                Ok(ended) => ended.map_err(|e| DetachError::new("MPRIS service", e)),
                Err(e) => Err(DetachError::new("MPRIS service", e)),
            },
            match inhibit {
                Ok(ended) => ended.map_err(|e| DetachError::new("idle inhibitor", e)),
                Err(e) => Err(DetachError::new("idle inhibitor", e)),
            },
        ])
    }

    /// # Errors
    /// Fails when the idle inhibitor is not running.
    pub fn inhibit(&self, level: IdleInhibitLevel) -> Result<(), DbusError> {
        match &*self.phase.lock() {
            Phase::Running(running) => running
                .inhibit
                .send(level)
                .map_err(|_| DbusError::InhibitConsumerGone),
            Phase::NotStarted | Phase::Ended => Err(DbusError::NotRunning),
        }
    }

    pub(crate) fn mpris(&self, work: service::Work) -> Result<(), DbusError> {
        match &*self.phase.lock() {
            Phase::Running(running) => running.mpris.send(work).map_err(|_| DbusError::MprisEnded),
            Phase::NotStarted | Phase::Ended => Err(DbusError::NotRunning),
        }
    }

    /// Hands the MPRIS task its playback-event subscription the first time it is
    /// called while running; later calls do nothing. `subscribe` runs with no lock
    /// held.
    pub(crate) fn mpris_subscribe_once(
        &self,
        subscribe: impl FnOnce() -> UnboundedReceiver<PlaybackEvent>,
    ) -> Result<(), DbusError> {
        let subscribed = match &mut *self.phase.lock() {
            Phase::Running(running) => std::mem::replace(&mut running.mpris_subscribed, true),
            Phase::NotStarted | Phase::Ended => return Err(DbusError::NotRunning),
        };
        if subscribed {
            return Ok(());
        }
        self.mpris(service::Work::Events(subscribe()))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DbusError {
    #[error("the D-Bus services were already started")]
    AlreadyStarted,
    #[error("the D-Bus services are not running")]
    NotRunning,
    #[error("the MPRIS service has ended")]
    MprisEnded,
    #[error("the idle-inhibit consumer is gone")]
    InhibitConsumerGone,
}
