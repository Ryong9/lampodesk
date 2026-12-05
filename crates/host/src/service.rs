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
use crate::HostEvent;

const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// How long a host that the server will not serve waits before it asks again. Asking sooner
/// would not change the answer: what changes it is somebody acting (a new connection code
/// entered, or the server's administrator untying or restoring a key), and the second of those
/// happens at the server without this machine being told. So the host does ask again, seldom.
const DENIED_RETRY: Duration = Duration::from_secs(300);
/// How long the signaling server has to answer a registration.
const REGISTER_TIMEOUT: Duration = Duration::from_secs(15);
/// Sessions at once, authenticated or not. The signaling server allows four per host; this
/// holds even when a server does not.
const MAX_SESSIONS: usize = 8;

/// Runs until the host is stopped. Network trouble is retried with backoff; only errors that
/// retrying cannot fix (the server refusing this host's identity) end the loop with an error.
pub(crate) async fn run(shared: Arc<Shared>) -> Result<()> {
    let mut stopping = shared.stopping.clone();
    let mut backoff = Duration::from_secs(1);
    loop {
        // Dropping `serve` here closes this host's side of the signaling connection, which is
        // what takes it off the server.
        let served = tokio::select! {
            served = serve(&shared) => served,
            _ = session::stopped(&mut stopping) => return Ok(()),
        };
        match served {
            Ok(Disconnect::Lost) => backoff = Duration::from_secs(1),
            Ok(Disconnect::Refused(reason)) => {
                shared.events.send(HostEvent::Refused(reason.clone()));
                bail!("the signaling server refused this host: {reason}");
            }
            // This host runs on the id it was started with, down to what it tells a viewer.
            // It stops, and is started again with the new one.
            Ok(Disconnect::Reassigned(device_id)) => {
                shared.events.send(HostEvent::IdAssigned(device_id));
                return Ok(());
            }
            Ok(Disconnect::Denied(reason)) => {
                // Reported each time, so that whoever looks sees why this machine is not shared,
                // and not followed by "reconnecting": it is not.
                shared.events.send(HostEvent::Refused(reason.clone()));
                log::error!("the signaling server does not serve this app: {reason}");
                let wait = DENIED_RETRY + Duration::from_secs(rand::random::<u64>() % 60);
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = session::stopped(&mut stopping) => return Ok(()),
                }
                continue;
            }
            Err(e) => log::warn!("signaling: {e:#}"),
        }
        shared.events.send(HostEvent::Reconnecting);
        log::info!("reconnecting to the signaling server in {}s", backoff.as_secs());
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = session::stopped(&mut stopping) => return Ok(()),
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

enum Disconnect {
    /// The connection dropped after a successful registration.
    Lost,
    /// The server rejected the registration.
    Refused(String),
    /// The id is another machine's at this server, which gave this host the one here instead.
    Reassigned(String),
    /// The server would not take the connection at all: this app has no key for it, or the key
    /// is not good any more.
    Denied(String),
}

async fn serve(shared: &Arc<Shared>) -> Result<Disconnect> {
    let config = &shared.config;
    let SignalConn { tx, mut rx } = match signal::connect(config).await {
        Ok(conn) => conn,
        // The server will not serve this app, and says why. Asking again every few seconds
        // would not change its answer; the reason is shown, and a person acts on it.
        Err(e) => match e.downcast::<signal::Refused>() {
            Ok(refused) => return Ok(Disconnect::Denied(refused.0)),
            Err(e) => return Err(e),
        },
    };
    let _ = tx.send(SignalMsg::Register {
        device_id: config.host.device_id.clone(),
        token: config.host.token.clone(),
        // The id was drawn at random, and another machine may have drawn it first.
        reassign: true,
    });

    let mut registered = false;
    let mut sessions: HashMap<String, mpsc::UnboundedSender<SignalMsg>> = HashMap::new();

    loop {
        // A server that takes the connection and then says nothing would otherwise keep the
        // host here, connected and never online, with no retry.
        let msg = if registered {
            rx.recv().await
        } else {
            match tokio::time::timeout(REGISTER_TIMEOUT, rx.recv()).await {
                Ok(msg) => msg,
                Err(_) => bail!("the signaling server did not answer the registration"),
            }
        };
        let Some(msg) = msg else { break };
        match msg {
            SignalMsg::Registered { device_id: Some(given) } if !registered => {
                if !lampodesk_core::config::valid_device_id(&given) || given == config.host.device_id {
                    return Ok(Disconnect::Refused("the signaling server gave this machine an id it cannot use".into()));
                }
                log::warn!(
                    "{} is another machine's id at {}; this one is {} from now on",
                    format_device_id(&config.host.device_id),
                    config.signal_url,
                    format_device_id(&given)
                );
                return Ok(Disconnect::Reassigned(given));
            }
            SignalMsg::Registered { .. } => {
                registered = true;
                log::info!("online as {} via {}", format_device_id(&config.host.device_id), config.signal_url);
                shared.events.send(HostEvent::Registered);
            }
            SignalMsg::Error { reason } if !registered => return Ok(Disconnect::Refused(reason)),
            SignalMsg::Error { reason } => log::debug!("signaling error: {reason}"),
            SignalMsg::Incoming { session } => {
                sessions.retain(|_, to_session| !to_session.is_closed());
                // The server names the session. One name for two sessions would make the second
                // take the first one's place in every table, and the first could then no longer
                // be disconnected by name.
                if sessions.contains_key(&session) {
                    log::warn!("[{session}] the signaling server introduced a session that is already running; ignored");
                    continue;
                }
                // Each session holds a peer connection, its sockets included, for up to the
                // authentication timeout before anyone has said a word. Someone who only knows
                // this machine's ID could otherwise run it out of sockets.
                if sessions.len() >= MAX_SESSIONS {
                    log::warn!("[{session}] turned away: {MAX_SESSIONS} sessions are already open");
                    let _ = tx.send(SignalMsg::Bye { session });
                    continue;
                }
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
