//! Being told to stop.
//!
//! A program that ends by returning lets go of what it holds on the way: a host releases the
//! keys and mouse buttons a viewer was holding down on this machine. A program that is killed
//! does not. Ctrl-C was the only request to stop that was heard; closing the terminal window,
//! `kill`, and logging out ask in other ways, and those are heard here too.

/// Resolves when this process has been asked to stop.
pub async fn requested() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let (Ok(mut terminate), Ok(mut hang_up)) = (signal(SignalKind::terminate()), signal(SignalKind::hangup())) else {
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
            _ = hang_up.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
