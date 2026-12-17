use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};

#[must_use = "the caller's dispositions come back only through `restore`"]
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

    /// Puts both dispositions back.
    ///
    /// # Errors
    /// Fails with every disposition that could not be put back.
    pub fn restore(self) -> std::io::Result<()> {
        let interrupt = unsafe { sigaction(Signal::SIGINT, &self.prev_int) };
        let terminate = unsafe { sigaction(Signal::SIGTERM, &self.prev_term) };
        match (interrupt, terminate) {
            (Ok(_), Ok(_)) => Ok(()),
            (Err(e), Ok(_)) | (Ok(_), Err(e)) => Err(e.into()),
            (Err(interrupt), Err(terminate)) => Err(std::io::Error::other(format!(
                "SIGINT: {interrupt}; SIGTERM: {terminate}"
            ))),
        }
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
