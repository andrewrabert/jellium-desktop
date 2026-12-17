pub struct SignalGuard;

impl SignalGuard {
    pub fn new() -> std::io::Result<Self> {
        Ok(Self)
    }
}
