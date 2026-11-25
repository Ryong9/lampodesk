//! Keeps the host registered with the signaling server and starts a session for every viewer
//! the server introduces.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use lampodesk_core::config::format_device_id;
use lampodesk_core::signal::{self, SignalConn};
use lampodesk_proto::SignalMsg;
use tokio::sync::mpsc;

use crate::session::{self, Shared};

const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Runs until the process is stopped. Network trouble is retried with backoff; only errors that
/// retrying cannot fix (the server refusing this host's identity) end the loop.
pub async fn run(shared: Arc<Shared>) -> Result<()> {
    let mut backoff = Duration::from_secs(1);
    loop {
        match serve(&shared).await {
            Ok(Disconnect::Lost) => backoff = Duration::from_secs(1),
            Ok(Disconnect::Refused(reason)) => bail!("the signaling server refused this host: {reason}"),
            Err(e) => log::warn!("signaling: {e:#}"),
        }
        log::info!("reconnecting to the signaling server in {}s", backoff.as_secs());
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

enum Disconnect {
    /// The connection dropped after a successful registration.
    Lost,
    /// The server rejected the registration.
    Refused(String),
}

async fn serve(shared: &Arc<Shared>) -> Result<Disconnect> {
    let config = &shared.config;
    let SignalConn { tx, mut rx } = signal::connect(&config.signal_url).await?;
    let _ = tx.send(SignalMsg::Register {
        device_id: config.host.device_id.clone(),
        token: config.host.token.clone(),
    });

    let mut registered = false;
    let mut sessions: HashMap<String, mpsc::UnboundedSender<SignalMsg>> = HashMap::new();

    while let Some(msg) = rx.recv().await {
        match msg {
            SignalMsg::Registered => {
                registered = true;
                log::info!("online as {} via {}", format_device_id(&config.host.device_id), config.signal_url);
            }
            SignalMsg::Error { reason } if !registered => return Ok(Disconnect::Refused(reason)),
            SignalMsg::Error { reason } => log::debug!("signaling error: {reason}"),
            SignalMsg::Incoming { session } => {
                sessions.retain(|_, to_session| !to_session.is_closed());
                let (to_session, from_viewer) = mpsc::unbounded_channel();
                sessions.insert(session.clone(), to_session);
                log::info!("[{session}] incoming viewer");
                let (shared, signal) = (shared.clone(), tx.clone());
                tokio::spawn(async move {
                    let id = session.clone();
                    if let Err(e) = session::run(session, shared, signal, from_viewer).await {
                        log::warn!("[{id}] ended: {e:#}");
                    }
                });
            }
            SignalMsg::Sdp { ref session, .. } | SignalMsg::Ice { ref session, .. } | SignalMsg::Bye { ref session } => {
                if let Some(to_session) = sessions.get(session) {
                    let _ = to_session.send(msg);
                }
            }
            _ => {}
        }
    }
    if registered {
        Ok(Disconnect::Lost)
    } else {
        bail!("connection closed before registration completed")
    }
}
