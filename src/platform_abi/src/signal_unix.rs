use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};

pub struct SignalGuard {
    prev_int: Option<SigAction>,
    prev_term: Option<SigAction>,
}

impl Default for SignalGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl SignalGuard {
    #[must_use]
    pub fn new() -> Self {
        Self {
            prev_int: snapshot(Signal::SIGINT),
            prev_term: snapshot(Signal::SIGTERM),
        }
    }
}

// Reads a disposition the only way sigaction offers: install SIG_IGN, then put
// the reported action straight back.
fn snapshot(signal: Signal) -> Option<SigAction> {
    let probe = SigAction::new(SigHandler::SigIgn, SaFlags::empty(), SigSet::empty());
    let prev = unsafe { sigaction(signal, &probe) }
        .inspect_err(|e| tracing::error!("signal guard: reading {signal}: {e}"))
        .ok()?;
    restore(signal, &prev);
    Some(prev)
}

fn restore(signal: Signal, prev: &SigAction) {
    if let Err(e) = unsafe { sigaction(signal, prev) } {
        tracing::error!("signal guard: restoring {signal}: {e}");
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        if let Some(prev) = &self.prev_int {
            restore(Signal::SIGINT, prev);
        }
        if let Some(prev) = &self.prev_term {
            restore(Signal::SIGTERM, prev);
        }
    }
}
