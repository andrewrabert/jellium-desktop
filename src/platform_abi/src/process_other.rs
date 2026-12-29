#[expect(
    clippy::unnecessary_wraps,
    reason = "the POSIX implementation can fail during signal registration"
)]
pub fn install_shutdown(
    _rt: &tokio::runtime::Handle,
    _on_shutdown: Box<dyn Fn() + Send + Sync>,
) -> std::io::Result<()> {
    Ok(())
}
