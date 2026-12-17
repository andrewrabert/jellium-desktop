//! The app's shutdown: requested once by whoever ends the app, then followed
//! by the teardown of every subsystem.

use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    Running,
    Requested,
    TearingDown,
}

/// The shutdown every subsystem of one app shares. Every clone names the same
/// shutdown, and any thread may request it.
#[derive(Clone, Debug)]
pub struct Shutdown(watch::Sender<Phase>);

impl Default for Shutdown {
    fn default() -> Self {
        Self(watch::Sender::new(Phase::Running))
    }
}

impl Shutdown {
    /// Asks the app to shut down; later requests change nothing.
    pub fn request(&self) {
        self.reach(Phase::Requested);
    }

    #[must_use]
    pub fn is_requested(&self) -> bool {
        *self.0.borrow() >= Phase::Requested
    }

    /// Resolves once the shutdown has been requested.
    pub async fn requested(&self) {
        self.reached(Phase::Requested).await;
    }

    /// Tells every subsystem to end.
    pub fn tear_down(&self) {
        self.reach(Phase::TearingDown);
    }

    /// Resolves once subsystems have been told to end.
    pub async fn teardown(&self) {
        self.reached(Phase::TearingDown).await;
    }

    fn reach(&self, next: Phase) {
        self.0.send_if_modified(|phase| {
            let moved = *phase < next;
            if moved {
                *phase = next;
            }
            moved
        });
    }

    async fn reached(&self, awaited: Phase) {
        let mut phase = self.0.subscribe();
        while *phase.borrow_and_update() < awaited {
            if phase.changed().await.is_err() {
                return;
            }
        }
    }
}
