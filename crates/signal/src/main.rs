//! lampodesk-signal: the rendezvous server.
//!
//! It does three things and nothing else: remembers which hosts are online, introduces a viewer
//! to a host, and relays their SDP/ICE messages until they have a direct path. It never sees
//! media, input or the access password, and a compromised server cannot impersonate a host
//! because the peers authenticate each other end to end (see `lampodesk_core::auth`).
//!
//! It speaks plain WebSocket. Put it behind a TLS-terminating reverse proxy (Caddy, nginx) to
//! serve `wss://`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use lampodesk_proto::SignalMsg;
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex};
use tokio_tungstenite::tungstenite::Message;

/// Largest signaling message accepted. An SDP with a few dozen candidates is a few kilobytes.
const MAX_MESSAGE_BYTES: usize = 64 * 1024;
/// A client that sends nothing for this long is dropped. Clients ping well inside this window.
const IDLE_TIMEOUT: Duration = Duration::from_secs(75);
const MAX_SESSIONS_PER_HOST: usize = 4;

#[derive(Parser)]
#[command(name = "lampodesk-signal", about = "lampodesk rendezvous server")]
struct Cli {
    /// Address to listen on.
    #[arg(long, default_value = "0.0.0.0:8443")]
    listen: SocketAddr,
    /// File that remembers which token owns which device id across restarts.
    #[arg(long)]
    state: Option<PathBuf>,
}

type ConnId = u64;
type Tx = mpsc::UnboundedSender<SignalMsg>;

struct Session {
    host: ConnId,
    viewer: ConnId,
}

#[derive(Default)]
struct State {
    next_conn: ConnId,
    conns: HashMap<ConnId, Tx>,
    /// device id → connection of the registered host.
    hosts: HashMap<String, ConnId>,
    sessions: HashMap<String, Session>,
    /// device id → SHA-256 of the token that first claimed it.
    owners: HashMap<String, String>,
    state_file: Option<PathBuf>,
}

impl State {
    fn send(&self, to: ConnId, msg: SignalMsg) {
        if let Some(tx) = self.conns.get(&to) {
            let _ = tx.send(msg);
        }
    }

    fn persist_owners(&self) {
        let Some(path) = &self.state_file else { return };
        match serde_json::to_vec_pretty(&self.owners) {
            Ok(bytes) => {
                if let Err(e) = std::fs::write(path, bytes) {
                    log::warn!("could not persist {}: {e}", path.display());
                }
            }
            Err(e) => log::warn!("could not serialise owners: {e}"),
        }
    }

    fn peer_of(&self, session: &str, me: ConnId) -> Option<ConnId> {
        let s = self.sessions.get(session)?;
        if s.host == me {
            Some(s.viewer)
        } else if s.viewer == me {
            Some(s.host)
        } else {
            None
        }
    }

    fn drop_conn(&mut self, id: ConnId) {
        self.conns.remove(&id);
        self.hosts.retain(|_, c| *c != id);
        let ended: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, s)| s.host == id || s.viewer == id)
            .map(|(k, _)| k.clone())
            .collect();
        for key in ended {
            if let Some(s) = self.sessions.remove(&key) {
                let other = if s.host == id { s.viewer } else { s.host };
                self.send(other, SignalMsg::Bye { session: key });
            }
        }
    }
}

fn token_hash(token: &str) -> String {
    Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn new_session_id() -> String {
    let bytes: [u8; 12] = rand::random();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn valid_device_id(id: &str) -> bool {
    (6..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let cli = Cli::parse();
    // It holds a few hundred bytes for each machine it knows of and each connection.
    lampodesk_guard::watch("lampodesk-signal", 1024);

    let mut state = State { state_file: cli.state.clone(), ..Default::default() };
    if let Some(path) = &cli.state {
        if let Ok(bytes) = std::fs::read(path) {
            state.owners = serde_json::from_slice(&bytes)
                .with_context(|| format!("{} is not a valid state file", path.display()))?;
            log::info!("loaded {} device registrations", state.owners.len());
        }
    }
    let state = Arc::new(Mutex::new(state));

    let listener = TcpListener::bind(cli.listen).await.with_context(|| format!("bind {}", cli.listen))?;
    log::info!("listening on ws://{}", cli.listen);

    loop {
        let (stream, addr) = listener.accept().await?;
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(e) = serve(stream, addr, state).await {
                log::debug!("{addr}: {e:#}");
            }
        });
    }
}

async fn serve(stream: TcpStream, addr: SocketAddr, state: Arc<Mutex<State>>) -> Result<()> {
    stream.set_nodelay(true).ok();
    let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_MESSAGE_BYTES));
    let ws = tokio_tungstenite::accept_async_with_config(stream, Some(config)).await?;
    let (mut sink, mut source) = ws.split();

    let (tx, mut rx) = mpsc::unbounded_channel::<SignalMsg>();
    let id = {
        let mut st = state.lock().await;
        st.next_conn += 1;
        let id = st.next_conn;
        st.conns.insert(id, tx.clone());
        id
    };
    log::debug!("{addr}: connected as #{id}");

    let writer = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if sink.send(Message::text(msg.to_json())).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });

    let result: Result<()> = async {
        loop {
            let frame = match tokio::time::timeout(IDLE_TIMEOUT, source.next()).await {
                Err(_) => anyhow::bail!("idle timeout"),
                Ok(None) => return Ok(()),
                Ok(Some(frame)) => frame?,
            };
            let text = match frame {
                Message::Text(t) => t,
                Message::Close(_) => return Ok(()),
                // tungstenite answers pings itself; binary frames are not part of the protocol.
                _ => continue,
            };
            let msg = match SignalMsg::from_json(text.as_str()) {
                Ok(m) => m,
                Err(e) => {
                    let _ = tx.send(SignalMsg::Error { reason: format!("bad message: {e}") });
                    continue;
                }
            };
            handle(id, addr, msg, &state, &tx).await;
        }
    }
    .await;

    state.lock().await.drop_conn(id);
    drop(tx);
    let _ = writer.await;
    log::debug!("{addr}: #{id} disconnected");
    result
}

async fn handle(id: ConnId, addr: SocketAddr, msg: SignalMsg, state: &Arc<Mutex<State>>, tx: &Tx) {
    let mut st = state.lock().await;
    match msg {
        SignalMsg::Ping => {
            let _ = tx.send(SignalMsg::Pong);
        }
        SignalMsg::Register { device_id, token } => {
            if !valid_device_id(&device_id) || token.len() < 16 {
                let _ = tx.send(SignalMsg::Error { reason: "invalid registration".into() });
                return;
            }
            let hash = token_hash(&token);
            match st.owners.get(&device_id) {
                Some(owner) if *owner != hash => {
                    log::warn!("{addr}: rejected registration for {device_id}: token mismatch");
                    let _ = tx.send(SignalMsg::Error { reason: "device id is owned by another host".into() });
                    return;
                }
                Some(_) => {}
                None => {
                    st.owners.insert(device_id.clone(), hash);
                    st.persist_owners();
                }
            }
            // A reconnecting host replaces its previous connection.
            st.hosts.insert(device_id.clone(), id);
            log::info!("{addr}: host {device_id} online");
            let _ = tx.send(SignalMsg::Registered);
        }
        SignalMsg::Connect { device_id } => {
            let Some(&host) = st.hosts.get(&device_id) else {
                let _ = tx.send(SignalMsg::Error { reason: "host is offline or unknown".into() });
                return;
            };
            if st.sessions.values().filter(|s| s.host == host).count() >= MAX_SESSIONS_PER_HOST {
                let _ = tx.send(SignalMsg::Error { reason: "host is busy".into() });
                return;
            }
            let session = new_session_id();
            st.sessions.insert(session.clone(), Session { host, viewer: id });
            log::info!("{addr}: viewer → {device_id} (session {session})");
            st.send(host, SignalMsg::Incoming { session: session.clone() });
            let _ = tx.send(SignalMsg::Accepted { session });
        }
        SignalMsg::Sdp { ref session, .. } | SignalMsg::Ice { ref session, .. } => {
            match st.peer_of(session, id) {
                Some(peer) => st.send(peer, msg),
                None => {
                    let _ = tx.send(SignalMsg::Error { reason: "unknown session".into() });
                }
            }
        }
        SignalMsg::Bye { ref session } => {
            if let Some(peer) = st.peer_of(session, id) {
                st.sessions.remove(session);
                st.send(peer, msg);
            }
        }
        // Server-originated messages are never valid from a client.
        SignalMsg::Registered
        | SignalMsg::Incoming { .. }
        | SignalMsg::Accepted { .. }
        | SignalMsg::Error { .. }
        | SignalMsg::Pong => {
            let _ = tx.send(SignalMsg::Error { reason: "unexpected message".into() });
        }
    }
}
