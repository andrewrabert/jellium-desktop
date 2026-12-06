use tokio::signal::unix::{Signal, SignalKind, signal};

/// Spawns a task on `rt` that calls `on_shutdown` each time it receives SIGINT
/// or SIGTERM. A signal whose stream cannot be installed is logged and never
/// received.
pub fn install_shutdown(rt: &tokio::runtime::Handle, on_shutdown: fn()) {
    let _entered = rt.enter();
    let mut interrupt = stream(SignalKind::interrupt());
    let mut terminate = stream(SignalKind::terminate());
    rt.spawn(async move {
        loop {
            tokio::select! {
                Some(()) = delivery(&mut interrupt) => {}
                Some(()) = delivery(&mut terminate) => {}
                else => break,
            }
            on_shutdown();
        }
    });
}

fn stream(kind: SignalKind) -> Option<Signal> {
    match signal(kind) {
        Ok(stream) => Some(stream),
        Err(error) => {
            tracing::error!("shutdown signal {}: {error}", kind.as_raw_value());
            None
        }
    }
}

async fn delivery(stream: &mut Option<Signal>) -> Option<()> {
    stream.as_mut()?.recv().await
}
