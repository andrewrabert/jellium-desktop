pub struct SignalGuard;

impl SignalGuard {
    /// # Errors
    /// Always succeeds on platforms without POSIX signal handling.
    pub const fn new() -> std::io::Result<Self> {
        Ok(Self)
    }

    /// # Errors
    /// Always succeeds because this guard changes no signal handlers.
    pub const fn restore(self) -> std::io::Result<()> {
        Ok(())
    }
}
