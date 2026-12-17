use tokio::sync::mpsc::UnboundedSender;

use crate::shutdown::Shutdown;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifecycleEvent {
    Visible(bool),
    Suspend,
    Resume,
}

#[derive(Clone, Debug)]
pub struct Lifecycle {
    events: UnboundedSender<LifecycleEvent>,
    shutdown: Shutdown,
}

impl Lifecycle {
    #[must_use]
    pub const fn new(events: UnboundedSender<LifecycleEvent>, shutdown: Shutdown) -> Self {
        Self { events, shutdown }
    }

    pub fn report(&self, event: LifecycleEvent) {
        if self.events.send(event).is_err() {
            self.shutdown.request();
        }
    }
}
