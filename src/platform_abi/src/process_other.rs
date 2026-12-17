pub fn install_shutdown(
    _rt: &tokio::runtime::Handle,
    _on_shutdown: Box<dyn Fn() + Send + Sync>,
) -> std::io::Result<()> {
    Ok(())
}
