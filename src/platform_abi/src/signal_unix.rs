use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};

pub struct SignalGuard {
    prev_int: SigAction,
    prev_term: SigAction,
}

impl SignalGuard {
    /// # Errors
    /// Fails when the disposition of SIGINT or SIGTERM cannot be read.
    pub fn new() -> std::io::Result<Self> {
        Ok(Self {
            prev_int: snapshot(Signal::SIGINT)?,
            prev_term: snapshot(Signal::SIGTERM)?,
        })
    }
}

// Reads a disposition the only way sigaction offers: install SIG_IGN, then put
// the reported action straight back.
fn snapshot(signal: Signal) -> nix::Result<SigAction> {
    let probe = SigAction::new(SigHandler::SigIgn, SaFlags::empty(), SigSet::empty());
    let prev = unsafe { sigaction(signal, &probe) }?;
    unsafe { sigaction(signal, &prev) }?;
    Ok(prev)
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        for (signal, prev) in [
            (Signal::SIGINT, &self.prev_int),
            (Signal::SIGTERM, &self.prev_term),
        ] {
            if let Err(e) = unsafe { sigaction(signal, prev) } {
                tracing::error!("signal guard: restoring {signal}: {e}");
                std::process::exit(1);
            }
        }
    }
}
