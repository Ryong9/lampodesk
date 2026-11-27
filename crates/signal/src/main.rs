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
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use lampodesk_proto::SignalMsg;
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex, Notify, Semaphore};
use tokio_tungstenite::tungstenite::Message;

/// Largest signaling message accepted. An SDP with a few dozen candidates is a few kilobytes.
const MAX_MESSAGE_BYTES: usize = 64 * 1024;
/// A client that sends nothing for this long is dropped. Clients ping well inside this window.
const IDLE_TIMEOUT: Duration = Duration::from_secs(75);
const MAX_SESSIONS_PER_HOST: usize = 4;
/// How long a new connection has to finish the WebSocket handshake. Without a limit a
/// connection that says nothing is held for ever.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Connections served at once. Further ones are turned away, which keeps the server inside the
/// number of sockets the system allows a process: running out of those used to end it.
const MAX_CONNECTIONS: usize = 512;
/// Messages that may wait to be written to one client. Without a limit the server would hold
/// everything addressed to a client that had stopped reading, its own answers to that client
/// included.
const OUTGOING_QUEUE: usize = 256;
/// The same limit in bytes, which is what counts: a message may be 64 KiB, and 256 of those for
/// each of 512 clients would be far more than this server allows itself. With this, everything
/// waiting for every client together stays near a quarter of a gigabyte.
const MAX_QUEUED_BYTES: usize = 512 * 1024;
/// How long the last messages for a client that has gone get to be written out.
const WRITER_GRACE: Duration = Duration::from_secs(5);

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

/// The way to send to one client.
#[derive(Clone)]
struct Tx {
    /// Messages as they go on the wire.
    queue: mpsc::Sender<String>,
    /// The bytes waiting in `queue`.
    queued: Arc<AtomicUsize>,
    /// Told when this client did not take its own answers and is to be dropped.
    overflowed: Arc<Notify>,
}

impl Tx {
    fn new() -> (Self, mpsc::Receiver<String>) {
        let (queue, rx) = mpsc::channel(OUTGOING_QUEUE);
        (Self { queue, queued: Arc::new(AtomicUsize::new(0)), overflowed: Arc::new(Notify::new()) }, rx)
    }

    /// Queues a message for this client if there is room for it. This is for what somebody else
    /// caused to be sent here: a client must not be made to lose its connection by what others
    /// send it, so the message is refused and the client is left alone.
    fn offer(&self, msg: &SignalMsg) -> bool {
        let text = msg.to_json();
        let size = text.len();
        if self.queued.load(Ordering::Relaxed) + size > MAX_QUEUED_BYTES {
            return false;
        }
        self.queued.fetch_add(size, Ordering::Relaxed);
        if self.queue.try_send(text).is_err() {
            self.queued.fetch_sub(size, Ordering::Relaxed);
            return false;
        }
        true
    }

    /// Queues an answer to something this client itself sent. A client that does not read its
    /// own answers is dropped.
    fn reply(&self, msg: SignalMsg) {
        if !self.offer(&msg) {
            self.overflowed.notify_one();
        }
    }
}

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
    /// Passes on what another client caused. False if the receiver has no room or is gone.
    fn send(&self, to: ConnId, msg: SignalMsg) -> bool {
        self.conns.get(&to).is_some_and(|tx| tx.offer(&msg))
    }

    fn persist_owners(&self) {
        let Some(path) = &self.state_file else { return };
        match serde_json::to_vec_pretty(&self.owners) {
            Ok(bytes) => {
                // Written beside the file and moved over it: a server that stops halfway
                // through a write must not leave a file the next start cannot read.
                let partial = path.with_extension("partial");
                if let Err(e) = std::fs::write(&partial, bytes).and_then(|()| std::fs::rename(&partial, path)) {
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
                let _ = self.send(other, SignalMsg::Bye { session: key });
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
    match &cli.state {
        Some(path) => match std::fs::read(path) {
            Ok(bytes) => {
                state.owners = serde_json::from_slice(&bytes)
                    .with_context(|| format!("{} is not a valid state file", path.display()))?;
                log::info!("loaded {} device registrations", state.owners.len());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            // Any other failure is not "no registrations yet". Starting empty would let whoever
            // registers an ID first take it, and the next write would replace the file.
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        },
        None => log::warn!(
            "no --state file: which host owns which ID is forgotten when this server stops, and after a restart \
             whoever registers an ID first gets it"
        ),
    }
    let state = Arc::new(Mutex::new(state));

    let listener = TcpListener::bind(cli.listen).await.with_context(|| format!("bind {}", cli.listen))?;
    log::info!("listening on ws://{}", cli.listen);

    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        // A failed accept is the system being short of something, sockets as a rule. That passes;
        // ending the server over it would take every host offline.
        let (stream, addr) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                log::warn!("could not accept a connection: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            log::debug!("{addr}: turned away, {MAX_CONNECTIONS} connections are open");
            continue;
        };
        let state = state.clone();
        tokio::spawn(async move {
            let _slot = slot;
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
    let ws = tokio::time::timeout(HANDSHAKE_TIMEOUT, tokio_tungstenite::accept_async_with_config(stream, Some(config)))
        .await
        .context("no handshake in time")??;
    let (mut sink, mut source) = ws.split();

    let (tx, mut rx) = Tx::new();
    let overflowed = tx.overflowed.clone();
    let queued = tx.queued.clone();
    let id = {
        let mut st = state.lock().await;
        st.next_conn += 1;
        let id = st.next_conn;
        st.conns.insert(id, tx.clone());
        id
    };
    log::debug!("{addr}: connected as #{id}");

    let writer = tokio::spawn(async move {
        while let Some(text) = rx.recv().await {
            queued.fetch_sub(text.len(), Ordering::Relaxed);
            if sink.send(Message::text(text)).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });

    let result: Result<()> = async {
        loop {
            let next = tokio::select! {
                _ = overflowed.notified() => anyhow::bail!("not reading what it is sent"),
                next = tokio::time::timeout(IDLE_TIMEOUT, source.next()) => next,
            };
            let frame = match next {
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
                    tx.reply(SignalMsg::Error { reason: format!("bad message: {e}") });
                    continue;
                }
            };
            handle(id, addr, msg, &state, &tx).await;
        }
    }
    .await;

    state.lock().await.drop_conn(id);
    drop(tx);
    // The writer ends once the queue is written out. A client that stopped reading would keep
    // it, the socket and the queue for ever.
    let mut writer = writer;
    if tokio::time::timeout(WRITER_GRACE, &mut writer).await.is_err() {
        writer.abort();
    }
    log::debug!("{addr}: #{id} disconnected");
    result
}

async fn handle(id: ConnId, addr: SocketAddr, msg: SignalMsg, state: &Arc<Mutex<State>>, tx: &Tx) {
    let mut st = state.lock().await;
    match msg {
        SignalMsg::Ping => {
            tx.reply(SignalMsg::Pong);
        }
        SignalMsg::Register { device_id, token } => {
            if !valid_device_id(&device_id) || token.len() < 16 {
                tx.reply(SignalMsg::Error { reason: "invalid registration".into() });
                return;
            }
            let hash = token_hash(&token);
            match st.owners.get(&device_id) {
                Some(owner) if *owner != hash => {
                    log::warn!("{addr}: rejected registration for {device_id}: token mismatch");
                    tx.reply(SignalMsg::Error { reason: "device id is owned by another host".into() });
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
            tx.reply(SignalMsg::Registered);
        }
        SignalMsg::Connect { device_id } => {
            let Some(&host) = st.hosts.get(&device_id) else {
                tx.reply(SignalMsg::Error { reason: "host is offline or unknown".into() });
                return;
            };
            if st.sessions.values().filter(|s| s.host == host).count() >= MAX_SESSIONS_PER_HOST {
                tx.reply(SignalMsg::Error { reason: "host is busy".into() });
                return;
            }
            let session = new_session_id();
            if !st.send(host, SignalMsg::Incoming { session: session.clone() }) {
                // The host is not taking what it is sent. Its own pings will get it dropped.
                tx.reply(SignalMsg::Error { reason: "host is busy".into() });
                return;
            }
            st.sessions.insert(session.clone(), Session { host, viewer: id });
            log::info!("{addr}: viewer → {device_id} (session {session})");
            tx.reply(SignalMsg::Accepted { session });
        }
        SignalMsg::Sdp { ref session, .. } | SignalMsg::Ice { ref session, .. } => {
            match st.peer_of(session, id) {
                Some(peer) => {
                    let session = session.clone();
                    if !st.send(peer, msg) {
                        // The other end has no room: it is slow, or it is being sent too much.
                        // Either way it is this session that ends, not that end's connection,
                        // which may be a host that others still want to reach.
                        st.sessions.remove(&session);
                        tx.reply(SignalMsg::Bye { session });
                    }
                }
                None => {
                    tx.reply(SignalMsg::Error { reason: "unknown session".into() });
                }
            }
        }
        SignalMsg::Bye { ref session } => {
            if let Some(peer) = st.peer_of(session, id) {
                st.sessions.remove(session);
                let _ = st.send(peer, msg);
            }
        }
        // Server-originated messages are never valid from a client.
        SignalMsg::Registered
        | SignalMsg::Incoming { .. }
        | SignalMsg::Accepted { .. }
        | SignalMsg::Error { .. }
        | SignalMsg::Pong => {
            tx.reply(SignalMsg::Error { reason: "unexpected message".into() });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ice(bytes: usize) -> SignalMsg {
        SignalMsg::Ice { session: "s".into(), candidate: "c".repeat(bytes), sdp_mid: None, sdp_mline_index: None }
    }

    #[tokio::test]
    async fn a_client_is_dropped_for_not_reading_its_own_answers_and_not_for_what_others_send_it() {
        let (tx, mut rx) = Tx::new();
        let dropped = || tokio::time::timeout(Duration::from_millis(20), tx.overflowed.notified());

        // Others may send it as much as there is room for, and no more; that never drops it.
        let mut passed_on = 0;
        while tx.offer(&ice(60_000)) {
            passed_on += 1;
        }
        assert!((1..=MAX_QUEUED_BYTES / 60_000).contains(&passed_on), "{passed_on} messages of 60 kB fitted");
        assert!(tx.queued.load(Ordering::Relaxed) <= MAX_QUEUED_BYTES);
        assert!(dropped().await.is_err(), "a full queue from other clients' messages is not its fault");

        // An answer it asked for and has no room for is.
        tx.reply(ice(60_000));
        assert!(dropped().await.is_ok());

        // What was queued is still delivered, and taking it makes room again.
        assert!(rx.recv().await.is_some());
        assert_eq!(rx.len(), passed_on - 1);
    }

    #[tokio::test]
    async fn a_full_host_queue_ends_only_the_session_being_relayed() {
        let (host, _host_rx) = Tx::new();
        let (viewer, mut viewer_rx) = Tx::new();
        let mut state = State::default();
        state.hosts.insert("123456789".into(), 1);
        state.conns.insert(1, host.clone());
        state.sessions.insert("s".into(), Session { host: 1, viewer: 2 });
        state.sessions.insert("other".into(), Session { host: 1, viewer: 3 });
        // Model a writer with no byte budget left. A single normal relay is sufficient.
        host.queued.store(MAX_QUEUED_BYTES, Ordering::Relaxed);
        let state = Arc::new(Mutex::new(state));
        handle(2, "127.0.0.1:1".parse().unwrap(), ice(32), &state, &viewer).await;

        let message: SignalMsg = serde_json::from_str(&viewer_rx.try_recv().unwrap()).unwrap();
        assert!(matches!(message, SignalMsg::Bye { session } if session == "s"));
        let state = state.lock().await;
        assert!(!state.sessions.contains_key("s"));
        assert_eq!(state.peer_of("other", 3), Some(1));
        assert_eq!(state.hosts.get("123456789"), Some(&1));
        assert!(state.conns.contains_key(&1));
        assert!(tokio::time::timeout(Duration::from_millis(20), host.overflowed.notified()).await.is_err());
    }

    #[tokio::test]
    async fn small_messages_are_limited_by_their_number() {
        let (tx, _rx) = Tx::new();
        let fitted = (0..OUTGOING_QUEUE * 2).filter(|_| tx.offer(&SignalMsg::Pong)).count();
        assert_eq!(fitted, OUTGOING_QUEUE);
    }
}
