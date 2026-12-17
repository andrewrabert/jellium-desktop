use tokio::signal::unix::{SignalKind, signal};

/// Spawns a task on `rt` that calls `on_shutdown` each time it receives SIGINT
/// or SIGTERM.
///
/// # Errors
/// Fails when either signal's stream cannot be installed.
pub fn install_shutdown(
    rt: &tokio::runtime::Handle,
    on_shutdown: Box<dyn Fn() + Send + Sync>,
) -> std::io::Result<()> {
    let _entered = rt.enter();
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    rt.spawn(async move {
        loop {
            tokio::select! {
                Some(()) = interrupt.recv() => {}
                Some(()) = terminate.recv() => {}
                else => break,
            }
            on_shutdown();
        }
    });
    Ok(())
}
