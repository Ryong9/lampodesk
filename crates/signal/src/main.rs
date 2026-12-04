//! lampodesk-signal: the rendezvous server.
//!
//! It does three things and nothing else: remembers which hosts are online, introduces a viewer
//! to a host, and relays their SDP/ICE messages until they have a direct path. It never sees
//! media, input or the access password, and a compromised server cannot impersonate a host
//! because the peers authenticate each other end to end (see `lampodesk_core::auth`).
//!
//! It speaks plain WebSocket. Put it behind a TLS-terminating reverse proxy (Caddy, nginx) to
//! serve `wss://`.

mod access;
mod admin;
mod keys;

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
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
/// Machines the server remembers the owner of. Nothing is ever forgotten, and every new one
/// rewrites the whole state file, so without a limit whoever may register could make both grow
/// without end.
const MAX_OWNERS: usize = 10_000;
/// Files the server keeps open besides its connections: listeners, the key and state files,
/// the log.
const FILES_BESIDES_CONNECTIONS: usize = 64;

/// How many connections to serve at once: [`MAX_CONNECTIONS`], or fewer when the system will not
/// let this process open that many files. macOS starts a process with 256, below the cap, so the
/// limit is raised first; without that the server would run out of sockets before the cap ever
/// turned anyone away.
fn connection_cap() -> usize {
    let wanted = MAX_CONNECTIONS + FILES_BESIDES_CONNECTIONS;
    match open_file_limit(wanted) {
        Some(limit) if limit < wanted => {
            let cap = limit.saturating_sub(FILES_BESIDES_CONNECTIONS).max(1);
            log::warn!("the system lets this process open {limit} files; serving at most {cap} connections at once");
            cap
        }
        _ => MAX_CONNECTIONS,
    }
}

/// Raises this process's limit on open files towards `wanted` and returns the limit it then has.
#[cfg(unix)]
fn open_file_limit(wanted: usize) -> Option<usize> {
    // SAFETY: plain calls with a structure of the type they take.
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
            return None;
        }
        let wanted = wanted as libc::rlim_t;
        if limit.rlim_cur < wanted {
            let raised = libc::rlimit { rlim_cur: wanted.min(limit.rlim_max), rlim_max: limit.rlim_max };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &raised) == 0 {
                limit = raised;
            }
        }
        Some(usize::try_from(limit.rlim_cur).unwrap_or(usize::MAX))
    }
}

/// Windows has no such limit to speak of.
#[cfg(not(unix))]
fn open_file_limit(_wanted: usize) -> Option<usize> {
    None
}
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

/// How often the keys' file is looked at for keys revoked since, and written with when keys were
/// last used. A connection whose key was revoked is dropped within this time.
const KEY_SWEEP: Duration = Duration::from_secs(15);

#[derive(Parser)]
#[command(name = "lampodesk-signal", about = "lampodesk rendezvous server", version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Address to listen on. The default is this machine only: the server speaks plain
    /// WebSocket and belongs behind a TLS proxy. Name another address to face a network.
    #[arg(long, default_value = "127.0.0.1:8443")]
    listen: SocketAddr,
    /// File that remembers which token owns which device id across restarts.
    #[arg(long)]
    state: Option<PathBuf>,
    /// The key file made by `init`. With it, only apps that show one of its keys are served.
    /// Without it, anybody is: that is for testing.
    #[arg(long)]
    keys: Option<PathBuf>,
    /// Where the administrator's page for the keys is served. An address of this machine only;
    /// reach it from elsewhere through an SSH port forward. `lampodesk-signal admin-url` prints
    /// the address to open.
    #[arg(long, default_value = "127.0.0.1:8444")]
    admin: SocketAddr,
    /// Do not serve the administrator's page. Keys are then managed with `key` commands.
    #[arg(long)]
    no_admin: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Set up the keys of a new server: makes the key file, and with `--mode shared` the one
    /// key and its connection code.
    Init {
        /// Where the key file goes. It must not exist yet.
        #[arg(long)]
        file: PathBuf,
        /// Where apps will reach this server, e.g. wss://signal.example.com. It goes into
        /// every connection code.
        #[arg(long)]
        public_url: String,
        /// One key for everybody, or a key for each device.
        #[arg(long, value_enum)]
        mode: KeyMode,
    },
    /// Print the address of the administrator's page of a running server. Whoever opens it can
    /// issue and revoke keys.
    AdminUrl {
        /// The key file the server was started with.
        #[arg(long)]
        keys: PathBuf,
        /// The address the server was told to serve the page on.
        #[arg(long, default_value = "127.0.0.1:8444")]
        admin: SocketAddr,
    },
    /// Say which relay server apps are to use. It goes into every connection code made from
    /// then on.
    Relay {
        /// The key file made by `init`.
        #[arg(long)]
        file: PathBuf,
        #[command(subcommand)]
        action: RelayAction,
    },
    /// Issue, list and revoke keys. Works on the key file, beside a running server or not.
    Key {
        /// The key file made by `init`.
        #[arg(long)]
        file: PathBuf,
        #[command(subcommand)]
        action: KeyAction,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum KeyMode {
    /// One key that every app uses.
    Shared,
    /// A key for each device, issued one at a time.
    PerDevice,
}

#[derive(Subcommand)]
enum RelayAction {
    /// Take the line `lampodesk-relay init` printed, typed at a prompt or read from standard
    /// input. It holds the relay's account, so it is never an argument.
    Set,
    /// Stop putting a relay into connection codes.
    Clear,
    /// Show where the relay is. Its account is not shown.
    Show,
}

#[derive(Subcommand)]
enum KeyAction {
    /// Make a key and print its connection code. A device key's code is printed this once.
    Add {
        /// Whose key it is, e.g. "Kim's laptop".
        name: String,
        /// Make a key any number of devices can use, instead of one that belongs to a device.
        #[arg(long)]
        shared: bool,
    },
    /// Show the keys: who, which kind, whether a device has taken it, when it was last used.
    List,
    /// Stop a key from letting anything in, for good.
    Revoke { id: String },
    /// Let a device key be taken by the next device that shows it.
    Unbind { id: String },
    /// Print the connection code of a shared key again.
    Code { id: String },
    /// Remove the records of revoked keys.
    Prune,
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
    /// The key this client was let in by, on a server that keeps keys.
    key: Option<String>,
    /// Told when that key was revoked.
    revoked: Arc<Notify>,
}

impl Tx {
    #[cfg(test)]
    fn new() -> (Self, mpsc::Receiver<String>) {
        Self::with_key(None)
    }

    fn with_key(key: Option<String>) -> (Self, mpsc::Receiver<String>) {
        let (queue, rx) = mpsc::channel(OUTGOING_QUEUE);
        let tx = Self {
            queue,
            queued: Arc::new(AtomicUsize::new(0)),
            overflowed: Arc::new(Notify::new()),
            key,
            revoked: Arc::new(Notify::new()),
        };
        (tx, rx)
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
                let partial = keys::beside(path, ".partial");
                // File work, on a thread that may wait for it rather than one the connections
                // share.
                let written = tokio::task::block_in_place(|| std::fs::write(&partial, bytes).and_then(|()| std::fs::rename(&partial, path)));
                if let Err(e) = written {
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

fn init(file: &std::path::Path, public_url: &str, mode: KeyMode) -> Result<()> {
    let (_, code) = keys::Store::create(file, public_url, matches!(mode, KeyMode::Shared))?;
    println!("Key file: {}", file.display());
    println!("Start the server with: lampodesk-signal --keys {}", file.display());
    match code {
        Some(code) => {
            println!();
            println!("One key for everybody. Enter this connection code in each app:");
            println!("{code}");
            println!();
            println!("Whoever has the code can use this server. `key list` shows the key, `key code` prints the code again.");
        }
        None => {
            println!();
            println!("A key for each device. Issue one with:");
            println!("  lampodesk-signal key --file {} add \"<whose device>\"", file.display());
        }
    }
    Ok(())
}

/// How long ago, in the largest unit that fits.
fn ago(then: u64, now: u64) -> String {
    let seconds = now.saturating_sub(then);
    match seconds {
        0..=59 => "just now".into(),
        60..=3599 => format!("{}m ago", seconds / 60),
        3600..=86_399 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86_400),
    }
}

fn relay_command(file: &std::path::Path, action: RelayAction) -> Result<()> {
    use std::io::IsTerminal;

    let mut store = keys::Store::open(file)?;
    let show = |store: &mut keys::Store| match store.relay_urls() {
        Some(urls) => println!("Relay: {}", urls.join(", ")),
        None => println!("Relay: none. Apps connect directly or not at all."),
    };
    match action {
        RelayAction::Set => {
            let line = if std::io::stdin().is_terminal() {
                rpassword::prompt_password("Relay line: ").context("reading the relay line")?
            } else {
                let mut line = String::new();
                std::io::stdin().read_line(&mut line).context("reading the relay line")?;
                line
            };
            store.set_relay(Some(lampodesk_enroll::Relay::decode(&line)?))?;
            show(&mut store);
            println!("Connection codes made from now on carry it. Apps that already have a code learn of it from a new one.");
        }
        RelayAction::Clear => {
            store.set_relay(None)?;
            show(&mut store);
        }
        RelayAction::Show => show(&mut store),
    }
    Ok(())
}

fn key_command(file: &std::path::Path, action: KeyAction) -> Result<()> {
    let mut store = keys::Store::open(file)?;
    match action {
        KeyAction::Add { name, shared } => {
            let kind = if shared { keys::Kind::Shared } else { keys::Kind::Device };
            let (record, code) = store.add(&name, kind)?;
            println!("Key {} for \"{}\". Its connection code:", record.id, record.name);
            println!("{code}");
            if kind == keys::Kind::Device {
                println!();
                println!("This code is shown this once. It works on the first device that enters it, and on no other.");
            }
        }
        KeyAction::List => {
            println!("Server: {}", store.public_url());
            if let Some(urls) = store.relay_urls() {
                println!("Relay:  {}", urls.join(", "));
            }
            let keys = store.list();
            if keys.is_empty() {
                println!("No keys. This server lets nobody in until one is added.");
            }
            let now = keys::now();
            for key in keys {
                let kind = match key.kind {
                    keys::Kind::Shared => "shared",
                    keys::Kind::Device if key.bound() => "device, taken",
                    keys::Kind::Device => "device, not used yet",
                };
                let used = match (&key.last_used, &key.last_addr) {
                    (Some(at), Some(addr)) => format!("last used {} from {addr}", ago(*at, now)),
                    _ => "never used".into(),
                };
                let state = if key.revoked { "REVOKED  " } else { "" };
                println!("{}  {state}{}  ({kind}; made {}; {used})", key.id, key.name, ago(key.created, now));
            }
        }
        KeyAction::Revoke { id } => {
            let record = store.revoke(&id)?;
            println!("Key {} (\"{}\") is revoked. A running server drops its connections within {}s.", record.id, record.name, KEY_SWEEP.as_secs());
        }
        KeyAction::Unbind { id } => {
            let record = store.unbind(&id)?;
            println!("Key {} (\"{}\") belongs to the next device that enters its code.", record.id, record.name);
        }
        KeyAction::Code { id } => println!("{}", store.code(&id)?),
        KeyAction::Prune => println!("Removed the records of {} revoked keys.", store.prune()?),
    }
    Ok(())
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
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        // At its most talkative the WebSocket library prints each request with its headers,
        // and those carry the apps' keys. Whatever level was asked for, that part of the
        // library only warns.
        .filter_module("tungstenite::handshake", log::LevelFilter::Warn)
        .init();
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Init { file, public_url, mode }) => return init(&file, &public_url, mode),
        Some(Command::Key { file, action }) => return key_command(&file, action),
        Some(Command::Relay { file, action }) => return relay_command(&file, action),
        Some(Command::AdminUrl { keys, admin }) => {
            println!("{}", admin::url(&keys, admin)?);
            return Ok(());
        }
        None => {}
    }
    // It holds a few hundred bytes for each machine it knows of and each connection.
    lampodesk_guard::watch("lampodesk-signal", 1024);

    let gate = match &cli.keys {
        Some(path) => {
            let mut store = keys::Store::open(path)?;
            log::info!("serving apps that show one of {} keys from {}", store.live().len(), path.display());
            Arc::new(access::Gate::new(Some(store)))
        }
        None => {
            // Said for this machine's own address too: that is where a server behind a proxy
            // listens, and the proxy lets in whoever asks.
            log::warn!(
                "no --keys file: this server serves anybody who can reach it, directly or through a proxy. That is for \
                 testing. `lampodesk-signal init` makes the keys of a server that is to face a network"
            );
            Arc::new(access::Gate::new(None))
        }
    };

    if let (Some(keys), Some(state)) = (&cli.keys, &cli.state) {
        anyhow::ensure!(keys != state, "--keys and --state name the same file; they are two different files");
    }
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

    // Keys revoked while their apps are connected: the connection is ended, not left until it
    // happens to drop. A host keeps one open for days.
    {
        let (gate, state) = (gate.clone(), state.clone());
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(KEY_SWEEP);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                // Reads and writes the key file: not on a thread the connections share.
                let sweeper = gate.clone();
                let live = match tokio::task::spawn_blocking(move || sweeper.sweep()).await {
                    Ok(Some(live)) => live,
                    Ok(None) => return,
                    // A sweep that panicked is not a reason to stop sweeping.
                    Err(e) => {
                        log::warn!("checking for revoked keys failed: {e}");
                        continue;
                    }
                };
                drop_revoked(&*state.lock().await, &live);
            }
        });
    }

    if let (Some(keys_path), true) = (&cli.keys, cli.no_admin) {
        admin::forget_token(keys_path);
    }
    if let (Some(keys_path), false) = (&cli.keys, cli.no_admin) {
        // The port first, the token after: a second server started by mistake fails here, and
        // has not replaced the token of the one that is running.
        let admin_listener =
            TcpListener::bind(cli.admin).await.with_context(|| format!("bind {} for the administrator's page", cli.admin))?;
        let token = admin::new_token(keys_path)?;
        let page = Arc::new(admin::Admin::new(gate.clone(), state.clone(), token, cli.admin)?);
        #[cfg(windows)]
        log::warn!(
            "on Windows the key file, its lock and the page's token take the permissions of their folder. Keep them in \
             a folder only the server's account can read"
        );
        log::info!(
            "the administrator's page is on {}; `lampodesk-signal admin-url --keys {}` prints the address to open",
            cli.admin,
            keys_path.display()
        );
        tokio::spawn(admin::serve(admin_listener, page));
    }

    let max_connections = connection_cap();
    let slots = Arc::new(Semaphore::new(max_connections));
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
            log::debug!("{addr}: turned away, {max_connections} connections are open");
            continue;
        };
        let (state, gate) = (state.clone(), gate.clone());
        tokio::spawn(async move {
            let _slot = slot;
            if let Err(e) = serve(stream, addr, state, gate).await {
                log::debug!("{addr}: {e:#}");
            }
        });
    }
}

/// Tells every connection that was let in by a key no longer in `live` to end.
fn drop_revoked(state: &State, live: &HashSet<String>) {
    for tx in state.conns.values() {
        if tx.key.as_ref().is_some_and(|key| !live.contains(key)) {
            tx.revoked.notify_one();
        }
    }
}

async fn serve(stream: TcpStream, addr: SocketAddr, state: Arc<Mutex<State>>, gate: Arc<access::Gate>) -> Result<()> {
    stream.set_nodelay(true).ok();
    let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_MESSAGE_BYTES));
    // Decided on the request itself: a caller that is refused never becomes a connection.
    let mut key = None;
    #[allow(clippy::result_large_err)]
    let admit = |request: &access::Request, response: access::Response| {
        key = gate.admit(request, addr)?;
        Ok(response)
    };
    let ws = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        tokio_tungstenite::accept_hdr_async_with_config(stream, admit, Some(config)),
    )
    .await
    .context("no handshake in time")??;
    let (mut sink, mut source) = ws.split();

    let (tx, mut rx) = Tx::with_key(key);
    let overflowed = tx.overflowed.clone();
    let revoked = tx.revoked.clone();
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
                _ = revoked.notified() => anyhow::bail!("its key was revoked"),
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
                None if st.owners.len() >= MAX_OWNERS => {
                    log::warn!("{addr}: rejected registration for {device_id}: {MAX_OWNERS} machines are registered already");
                    tx.reply(SignalMsg::Error { reason: "this server has no room for another machine".into() });
                    return;
                }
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
    async fn a_full_server_takes_no_new_machine_but_still_its_known_ones() {
        let (host, mut host_rx) = Tx::new();
        let mut state = State::default();
        for n in 0..MAX_OWNERS {
            state.owners.insert(format!("{:09}", n + 100_000_000), "someone".into());
        }
        state.owners.insert("123456789".into(), token_hash(&"t".repeat(16)));
        state.owners.remove("100000000");
        assert_eq!(state.owners.len(), MAX_OWNERS);
        let state = Arc::new(Mutex::new(state));
        let register = |device_id: &str| SignalMsg::Register { device_id: device_id.into(), token: "t".repeat(16) };
        let mut answer = || serde_json::from_str::<SignalMsg>(&host_rx.try_recv().unwrap()).unwrap();

        handle(1, "127.0.0.1:1".parse().unwrap(), register("987654321"), &state, &host).await;
        assert!(matches!(answer(), SignalMsg::Error { .. }));
        handle(1, "127.0.0.1:1".parse().unwrap(), register("123456789"), &state, &host).await;
        assert!(matches!(answer(), SignalMsg::Registered));
        assert_eq!(state.lock().await.owners.len(), MAX_OWNERS);
    }

    #[test]
    fn the_connection_cap_fits_the_files_the_system_allows() {
        let cap = connection_cap();
        assert!((1..=MAX_CONNECTIONS).contains(&cap));
    }

    /// A server on a port of its own, serving until the test ends.
    async fn serving(gate: access::Gate) -> (String, Arc<Mutex<State>>, Arc<access::Gate>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (state, gate) = (Arc::new(Mutex::new(State::default())), Arc::new(gate));
        let (accept_state, accept_gate) = (state.clone(), gate.clone());
        tokio::spawn(async move {
            while let Ok((stream, addr)) = listener.accept().await {
                tokio::spawn(serve(stream, addr, accept_state.clone(), accept_gate.clone()));
            }
        });
        (url, state, gate)
    }

    type Client = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

    /// Connects as an app would, with the headers given. Err is the status and the reason the
    /// server refused with.
    async fn connect(url: &str, headers: &[(&'static str, String)]) -> Result<Client, (u16, String)> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::Error;

        let mut request = url.into_client_request().unwrap();
        for (name, value) in headers {
            request.headers_mut().insert(*name, value.parse().unwrap());
        }
        match tokio_tungstenite::connect_async(request).await {
            Ok((client, _)) => Ok(client),
            Err(Error::Http(response)) => {
                let body = response.body().as_deref().map(|b| String::from_utf8_lossy(b).into_owned());
                Err((response.status().as_u16(), body.unwrap_or_default()))
            }
            Err(other) => panic!("neither connected nor refused: {other}"),
        }
    }

    async fn registers(client: &mut Client, device_id: &str) -> bool {
        let register = SignalMsg::Register { device_id: device_id.into(), token: "t".repeat(32) };
        client.send(Message::text(register.to_json())).await.unwrap();
        loop {
            match client.next().await {
                Some(Ok(Message::Text(text))) => {
                    return matches!(SignalMsg::from_json(text.as_str()).unwrap(), SignalMsg::Registered);
                }
                Some(Ok(_)) => continue,
                _ => return false,
            }
        }
    }

    fn key_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lampodesk-signal-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("keys.json")
    }

    #[tokio::test]
    async fn a_server_without_keys_serves_anybody_but_a_web_page() {
        let (url, _, _) = serving(access::Gate::new(None)).await;
        let mut app = connect(&url, &[]).await.expect("an app is let in");
        assert!(registers(&mut app, "111-111-111").await);
        // An app that was given a key for some other server is not turned away for showing it.
        let key = lampodesk_enroll::key_header_value(&lampodesk_enroll::new_secret());
        assert!(connect(&url, &[("authorization", key)]).await.is_ok());

        let refused = connect(&url, &[("origin", "https://evil.example".into())]).await.unwrap_err();
        assert_eq!(refused, (403, "origin-not-allowed".into()));
    }

    #[tokio::test]
    async fn a_server_with_keys_serves_the_device_a_key_belongs_to() {
        use lampodesk_enroll::{key_header_value, new_secret, ConnectionCode};

        let path = key_file("device");
        let (mut store, _) = keys::Store::create(&path, "wss://signal.example.com", false).unwrap();
        let (record, code) = store.add("a", keys::Kind::Device).unwrap();
        let key = key_header_value(&ConnectionCode::decode(&code).unwrap().key);
        let (url, state, gate) = serving(access::Gate::new(Some(store))).await;
        let with = |device: &str| vec![("authorization", key.clone()), ("x-lampodesk-device", device.to_string())];
        let (mine, theirs) = (new_secret(), new_secret());

        assert_eq!(connect(&url, &[]).await.unwrap_err(), (401, "key-required".into()));
        assert_eq!(
            connect(&url, &[("authorization", key_header_value(&new_secret()))]).await.unwrap_err(),
            (401, "key-invalid".into())
        );
        // Whoever is refused has left nothing behind.
        assert!(state.lock().await.conns.is_empty());

        // The device that enrols, as its host and as its viewer at once.
        let mut host = connect(&url, &with(&mine)).await.expect("the first device is let in");
        assert!(registers(&mut host, "222-222-222").await);
        let _viewer = connect(&url, &with(&mine)).await.expect("and again, from the same device");
        assert_eq!(connect(&url, &with(&theirs)).await.unwrap_err(), (403, "key-other-device".into()));

        // Revoked while connected: the connections end, and the key lets nothing in.
        let mut command = keys::Store::open(&path).unwrap();
        command.revoke(&record.id).unwrap();
        drop_revoked(&*state.lock().await, &gate.sweep().unwrap());
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(frame)) = host.next().await {
                if frame.is_close() {
                    break;
                }
            }
        })
        .await;
        assert!(ended.is_ok(), "the host's connection was not ended");
        assert_eq!(connect(&url, &with(&mine)).await.unwrap_err(), (401, "key-invalid".into()));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !state.lock().await.hosts.is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the revoked device's host is off the server");
    }

    /// One request to the administrator's page, as a browser or anything else would make it.
    async fn http(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut stream = TcpStream::connect(addr).await.unwrap();
        let mut request = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        request.push_str("\r\n");
        request.push_str(body);
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut answer)).await;
        let answer = String::from_utf8_lossy(&answer).into_owned();
        let status = answer.split_whitespace().nth(1).and_then(|code| code.parse().ok()).unwrap_or(0);
        (status, answer.split_once("\r\n\r\n").map(|(_, body)| body.to_string()).unwrap_or_default())
    }

    #[tokio::test]
    async fn the_administrators_page_answers_its_owner_and_nobody_else() {
        use lampodesk_enroll::{key_header_value, new_secret, ConnectionCode};

        let path = key_file("admin");
        let (store, _) = keys::Store::create(&path, "wss://signal.example.com", false).unwrap();
        let (url, state, gate) = serving(access::Gate::new(Some(store))).await;
        let token = admin::new_token(&path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let page = Arc::new(admin::Admin::new(gate.clone(), state.clone(), token.clone(), addr).unwrap());
        tokio::spawn(admin::serve(listener, page));
        let host = addr.to_string();
        let local = format!("localhost:{}", addr.port());
        let own = [("Host", host.as_str()), ("x-lampodesk-admin", token.as_str())];

        // The token is its owner's alone, and the address to open carries it after the '#'.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(admin::token_path(&path)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(admin::url(&path, addr).unwrap(), format!("http://{addr}/#{token}"));
        assert!(admin::Admin::new(gate.clone(), state.clone(), token.clone(), "0.0.0.0:8444".parse().unwrap()).is_err());

        // The page itself is not a secret and holds none; what it asks for is.
        let (status, page_text) = http(addr, "GET", "/", &[("Host", &host)], "").await;
        assert_eq!(status, 200);
        assert!(page_text.contains("lampodesk") && !page_text.contains(&token));
        assert_eq!(http(addr, "GET", "/", &[("Host", &local)], "").await.0, 403, "not by the name localhost, which may be another address");
        assert_eq!(http(addr, "GET", "/api/keys", &[("Host", &host)], "").await.0, 401);
        assert_eq!(http(addr, "GET", "/api/keys", &[("Host", &host), ("x-lampodesk-admin", "guess")], "").await.0, 401);
        // A page from elsewhere: by a name of its own for this address, or through the browser.
        let rebound = [("Host", "evil.example:8444"), ("x-lampodesk-admin", token.as_str())];
        assert_eq!(http(addr, "GET", "/api/keys", &rebound, "").await.0, 403);
        let cross = [("Host", host.as_str()), ("Origin", "https://evil.example"), ("x-lampodesk-admin", token.as_str())];
        assert_eq!(http(addr, "POST", "/api/keys", &cross, r#"{"name":"x"}"#).await.0, 403);
        assert_eq!(http(addr, "GET", "/", &[], "").await.0, 403, "no Host is nobody's page");
        assert_eq!(http(addr, "GET", "/api/nothing", &own, "").await.0, 404);
        assert_eq!(http(addr, "POST", "/api/keys", &own, &format!(r#"{{"name":"{}"}}"#, "x".repeat(8000))).await.0, 413);
        assert_eq!(http(addr, "POST", "/api/keys", &own, r#"{"name":""}"#).await.0, 400);
        assert!(keys::Store::open(&path).unwrap().list().is_empty(), "none of that made a key");

        // Issued from the page, a key is listed without anything it could be worked out from.
        let (status, issued) = http(addr, "POST", "/api/keys", &own, r#"{"name":"Kim's laptop"}"#).await;
        assert_eq!(status, 200);
        let issued: serde_json::Value = serde_json::from_str(&issued).unwrap();
        let code = ConnectionCode::decode(issued["code"].as_str().unwrap()).unwrap();
        assert_eq!(code.signal_url, "wss://signal.example.com");
        let id = issued["id"].as_str().unwrap().to_string();
        let (_, list) = http(addr, "GET", "/api/keys", &own, "").await;
        assert!(list.contains("Kim's laptop") && !list.contains(&code.key) && !list.contains("hash"), "{list}");
        assert_eq!(http(addr, "GET", &format!("/api/keys/{id}/code"), &own, "").await.0, 400, "a device key's code is shown once");

        // The device enrols; revoking from the page ends its connection at once.
        let device = new_secret();
        let headers = [("authorization", key_header_value(&code.key)), ("x-lampodesk-device", device)];
        let mut app = connect(&url, &headers).await.expect("the key issued from the page lets its device in");
        let (_, list) = http(addr, "GET", "/api/keys", &own, "").await;
        assert!(list.contains(r#""taken":true"#), "{list}");
        assert_eq!(http(addr, "POST", &format!("/api/keys/{id}/revoke"), &own, "").await.0, 200);
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(frame)) = app.next().await {
                if frame.is_close() {
                    break;
                }
            }
        })
        .await;
        assert!(ended.is_ok(), "the revoked key's connection was not ended");
        assert_eq!(connect(&url, &headers).await.unwrap_err(), (401, "key-invalid".into()));

        // A shared key's code can be asked for again; untying is for device keys.
        let (_, shared) = http(addr, "POST", "/api/keys", &own, r#"{"name":"everyone","shared":true}"#).await;
        let shared: serde_json::Value = serde_json::from_str(&shared).unwrap();
        let shared_id = shared["id"].as_str().unwrap();
        let (status, again) = http(addr, "GET", &format!("/api/keys/{shared_id}/code"), &own, "").await;
        assert_eq!(status, 200);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&again).unwrap()["code"], shared["code"]);
        assert_eq!(http(addr, "POST", &format!("/api/keys/{shared_id}/unbind"), &own, "").await.0, 400);
        let (status, pruned) = http(addr, "POST", "/api/prune", &own, "").await;
        assert_eq!(status, 200);
        assert!(!pruned.contains("Kim's laptop") && pruned.contains("everyone"));
    }

    #[tokio::test]
    async fn a_shared_key_serves_every_device_that_has_it() {
        use lampodesk_enroll::{key_header_value, new_secret, ConnectionCode};

        let path = key_file("shared");
        let (store, code) = keys::Store::create(&path, "wss://signal.example.com", true).unwrap();
        let key = key_header_value(&ConnectionCode::decode(&code.unwrap()).unwrap().key);
        let (url, _, _) = serving(access::Gate::new(Some(store))).await;
        for _ in 0..3 {
            let device = new_secret();
            assert!(connect(&url, &[("authorization", key.clone()), ("x-lampodesk-device", device)]).await.is_ok());
        }
        assert_eq!(connect(&url, &[]).await.unwrap_err(), (401, "key-required".into()));
    }

    #[tokio::test]
    async fn small_messages_are_limited_by_their_number() {
        let (tx, _rx) = Tx::new();
        let fitted = (0..OUTGOING_QUEUE * 2).filter(|_| tx.offer(&SignalMsg::Pong)).count();
        assert_eq!(fitted, OUTGOING_QUEUE);
    }
}
