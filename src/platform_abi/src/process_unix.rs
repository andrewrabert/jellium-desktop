use tokio::signal::unix::{Signal, SignalKind, signal};

/// Receives SIGINT/SIGTERM on `rt` and calls `on_shutdown` for every delivery.
/// Both streams exist before this returns, so no later signal takes the
/// default disposition.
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
