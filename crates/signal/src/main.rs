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
mod device_policy;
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
/// How often ids that no machine has used for long are looked for.
const OWNER_SWEEP: Duration = Duration::from_secs(6 * 3600);
/// Seconds in a day: ids are remembered by the day they were last used.
const DAY: u64 = 24 * 3600;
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
#[command(name = "lampodesk-signal", about = "lampodesk rendezvous server", version = lampodesk_buildinfo::VERSION)]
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
    /// Forget a device id when its machine has not connected for this many days. The id is
    /// then free: its machine registers it again if nobody took it meanwhile, and is given
    /// another if somebody did. 0 forgets none.
    #[arg(long, default_value_t = 180)]
    forget_after_days: u64,
    /// The key file made by `init`. With it, only apps that show one of its keys are served.
    /// Without it, anybody is: that is for testing.
    #[arg(long)]
    keys: Option<PathBuf>,
    /// Registered device public keys. Defaults to <key file>.devices.json.
    #[arg(long, requires = "keys")]
    device_policy: Option<PathBuf>,
    /// Explicit unauthenticated loopback development server. Never expose through a proxy.
    #[arg(long, conflicts_with = "keys")]
    local_test: bool,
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
    /// Print the connection code of a shared key again.
    Code { id: String },
    /// Remove the records of revoked keys.
    Prune,
}

type ConnId = u64;

/// The way to send to one client.
#[derive(Clone)]
struct Tx {
    device_public: Option<String>,
    /// Let in by a device key, which is tied to this device's signing key: the key vouches for
    /// the device, and the device registry is not asked.
    own_key: bool,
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
            device_public: None,
            own_key: false,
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
    /// Present for every production server: its public address, which devices sign, and the
    /// devices the administrator registered. A device that came with a device key of its own
    /// needs no entry there. A missing or broken registry denies every other device.
    devices: Option<(String, device_policy::Policy)>,
    next_conn: ConnId,
    conns: HashMap<ConnId, Tx>,
    /// device id → connection of the registered host.
    hosts: HashMap<String, ConnId>,
    sessions: HashMap<String, Session>,
    /// Host ID → token hash (legacy) or the verified device key and token hash.
    owners: HashMap<String, String>,
    /// device id → the day (since 1970) its host was last connected. Kept in a file of its own
    /// beside the state file, so that the state file stays one an older server reads.
    seen: HashMap<String, u64>,
    /// An id whose host has not connected for this many days is forgotten. Zero keeps all.
    forget_after_days: u64,
    state_file: Option<PathBuf>,
}

/// Days since 1970.
fn today() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs() / DAY)
}

/// An id no machine has: nine digits, as the apps draw them.
fn free_device_id(owners: &HashMap<String, String>) -> String {
    loop {
        let id = (100_000_000 + rand::random::<u32>() % 900_000_000).to_string();
        if !owners.contains_key(&id) {
            return id;
        }
    }
}

impl State {
    /// Passes on what another client caused. False if the receiver has no room or is gone.
    fn send(&self, to: ConnId, msg: SignalMsg) -> bool {
        self.conns.get(&to).is_some_and(|tx| tx.offer(&msg))
    }

    fn persist_owners(&self) -> Result<()> {
        let Some(path) = &self.state_file else { return Ok(()) };
        let bytes = serde_json::to_vec_pretty(&self.owners)?;
        let partial = keys::beside(path, ".partial");
        tokio::task::block_in_place(|| std::fs::write(&partial, bytes).and_then(|()| std::fs::rename(&partial, path)))?;
        Ok(())
    }

    fn verified_device(&self, tx: &Tx) -> bool {
        self.devices.as_ref().is_none_or(|(_, registry)| tx.own_key || tx.device_public.as_deref().is_some_and(|k| registry.known(k)))
    }

    /// Where the days ids were last used are kept.
    fn seen_file(&self) -> Option<PathBuf> {
        self.state_file.as_ref().map(|path| keys::beside(path, ".seen"))
    }

    fn persist_seen(&self) {
        let Some(path) = self.seen_file() else { return };
        match serde_json::to_vec_pretty(&self.seen) {
            Ok(bytes) => {
                let partial = keys::beside(&path, ".partial");
                let written = tokio::task::block_in_place(|| std::fs::write(&partial, bytes).and_then(|()| std::fs::rename(&partial, &path)));
                if let Err(e) = written {
                    log::warn!("could not persist {}: {e}", path.display());
                }
            }
            Err(e) => log::warn!("could not serialise when ids were last used: {e}"),
        }
    }

    /// Notes that the host of `device_id` is connected on `day`. True when that is news.
    fn touch(&mut self, device_id: &str, day: u64) -> bool {
        self.seen.insert(device_id.to_string(), day) != Some(day)
    }

    /// Forgets the ids whose hosts have not connected for longer than the server keeps them,
    /// and returns how many. A host that is connected now is using its id, however long ago it
    /// registered. An id that is forgotten is free again: its machine registers it anew if
    /// nobody has taken it, and is given another if somebody has.
    fn forget_unused(&mut self, day: u64) -> usize {
        let online: Vec<String> = self.hosts.keys().cloned().collect();
        let mut noted = false;
        for id in online {
            noted |= self.touch(&id, day);
        }
        // An id from before these days were kept counts from the day they began.
        let unknown: Vec<String> = self.owners.keys().filter(|id| !self.seen.contains_key(*id)).cloned().collect();
        for id in unknown {
            noted |= self.touch(&id, day);
        }
        let mut forgotten = 0;
        if self.forget_after_days > 0 {
            let keep = self.forget_after_days;
            let stale: Vec<String> =
                self.seen.iter().filter(|(_, seen)| day.saturating_sub(**seen) > keep).map(|(id, _)| id.clone()).collect();
            for id in stale {
                self.seen.remove(&id);
                if self.owners.remove(&id).is_some() {
                    forgotten += 1;
                }
            }
        }
        // Days of ids the server no longer knows are of no use.
        let before = self.seen.len();
        let owners = &self.owners;
        self.seen.retain(|id, _| owners.contains_key(id));
        if forgotten > 0 {
            if let Err(e) = self.persist_owners() {
                log::warn!("could not persist the ids that are left: {e}");
            }
        }
        if noted || forgotten > 0 || self.seen.len() != before {
            self.persist_seen();
        }
        forgotten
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
        // A host going away was using its id until now.
        let gone: Vec<String> = self.hosts.iter().filter(|(_, c)| **c == id).map(|(device_id, _)| device_id.clone()).collect();
        let day = today();
        let mut noted = false;
        for device_id in &gone {
            noted |= self.touch(device_id, day);
        }
        if noted {
            self.persist_seen();
        }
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
    eprintln!(
        "Device registry: {} (only for devices that use a shared key; a device key registers its device by itself).",
        keys::beside(file, ".devices.json").display()
    );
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
    lampodesk_buildinfo::mark_executable();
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

    anyhow::ensure!(cli.keys.is_some() || (cli.local_test && cli.listen.ip().is_loopback()),
        "specify --keys for a protected server, or --local-test on a loopback address");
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
    let mut state = State { state_file: cli.state.clone(), forget_after_days: cli.forget_after_days, ..Default::default() };
    let policy_path = cli.keys.as_ref().map(|keys| {
        cli.device_policy.clone().unwrap_or_else(|| keys::beside(keys, ".devices.json"))
    });
    if let Some(path) = &policy_path {
        let audience = gate.store().expect("keyed server").public_url().to_owned();
        let policy = device_policy::Policy::load(path).unwrap_or_else(|e| {
            log::warn!(
                "no usable device registry at {}: only devices that come with a device key of their own are served ({e})",
                path.display()
            );
            device_policy::Policy::default()
        });
        state.devices = Some((audience, policy));
    }
    match &cli.state {
        Some(path) => match std::fs::read(path) {
            Ok(bytes) => {
                state.owners = serde_json::from_slice(&bytes)
                    .with_context(|| format!("{} is not a valid state file", path.display()))?;
                log::info!("loaded {} device registrations", state.owners.len());
                // When each was last used. No such file yet means a server from before they were
                // kept: every id then counts from today.
                if let Some(seen) = state.seen_file() {
                    match std::fs::read(&seen) {
                        Ok(bytes) => {
                            state.seen = serde_json::from_slice(&bytes)
                                .with_context(|| format!("{} is not a valid file of when ids were last used", seen.display()))?;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e).with_context(|| format!("reading {}", seen.display())),
                    }
                }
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
    if let Some(path) = policy_path {
        let state = state.clone();
        tokio::spawn(async move {
            let mut previously_valid = true;
            loop {
                tokio::time::sleep(KEY_SWEEP).await;
                let valid = reload_device_policy(&state, path.clone()).await;
                if !valid && previously_valid {
                    log::warn!("device registry unreadable or invalid; denying the devices it registered");
                }
                previously_valid = valid;
            }
        });
    }

    let listener = TcpListener::bind(cli.listen).await.with_context(|| format!("bind {}", cli.listen))?;
    log::info!("listening on ws://{}", cli.listen);

    // Ids no machine has used for long are forgotten: now, and a few times a day from here on.
    {
        let state = state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(OWNER_SWEEP);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let mut state = state.lock().await;
                let forgotten = state.forget_unused(today());
                if forgotten > 0 {
                    log::info!(
                        "forgot {forgotten} device ids not used for more than {} days; {} are kept",
                        state.forget_after_days,
                        state.owners.len()
                    );
                }
            }
        });
    }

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

/// A failed reload replaces earlier grants as well. Existing signaling sockets consult this
/// snapshot on each introduction.
async fn reload_device_policy(state: &Mutex<State>, path: PathBuf) -> bool {
    let update = tokio::task::spawn_blocking(move || device_policy::Policy::load(&path)).await;
    let valid = matches!(&update, Ok(Ok(_)));
    if let Some((_, active)) = &mut state.lock().await.devices {
        *active = update.ok().and_then(Result::ok).unwrap_or_default();
    }
    valid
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
    use lampodesk_enroll::proof;
    let audience = state.lock().await.devices.as_ref().map(|(url, _)| url.clone());
    anyhow::ensure!(gate.requires_key() == audience.is_some(), "invalid device authorization configuration");
    let nonce = proof::challenge();
    let mut pending = None;
    #[allow(clippy::result_large_err)]
    let admit = |request: &access::Request, mut response: access::Response| {
        gate.precheck(request, addr)?;
        if audience.is_some() {
            let mut saved = access::Request::new(());
            for name in [lampodesk_enroll::KEY_HEADER, lampodesk_enroll::DEVICE_HEADER] {
                if let Some(value) = request.headers().get(name) { saved.headers_mut().insert(name, value.clone()); }
            }
            pending = Some(saved);
        }
        let value = if audience.is_some() { nonce.as_str() } else { proof::LOCAL_TEST };
        response.headers_mut().insert(proof::HEADER, value.parse().expect("fixed alphabet"));
        Ok(response)
    };
    let mut ws = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        tokio_tungstenite::accept_hdr_async_with_config(stream, admit, Some(config)),
    )
    .await
    .context("no handshake in time")??;
    let (public, key, own_key) = if let Some(server) = audience {
        let reply = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.next()).await?.transpose()?;
        let Some(Message::Text(text)) = reply else { anyhow::bail!("device proof required") };
        let public = proof::verify(&server, &nonce, text.as_str())?.to_owned();
        let registered = state.lock().await.devices.as_ref().is_some_and(|(_, policy)| policy.known(&public));
        // The key was looked at on the request, before anything was proved. Now that the device
        // has shown its signing key, a device key is tied to it: on the key's first use that
        // is the enrolment, and from then on no other device comes in by that key.
        let request = pending.take().context("missing device admission")?;
        let (key, own_key) = match gate.admit_device(&request, addr, keys::Proven { public: &public, registered }) {
            Ok(admitted) => admitted,
            // Told, so that the app stops asking: neither changes by trying again.
            Err(denied @ (keys::Denied::OtherDevice | keys::Denied::UnknownDevice)) => {
                tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.send(Message::text(proof::REFUSED))).await??;
                anyhow::bail!("device refused: {denied:?}");
            }
            Err(denied) => anyhow::bail!("device enrollment refused: {denied:?}"),
        };
        tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.send(Message::text(proof::ACCEPTED))).await??;
        (Some(public), Some(key), own_key)
    } else { (None, None, false) };
    let (mut sink, mut source) = ws.split();

    let (mut tx, mut rx) = Tx::with_key(key);
    tx.device_public = public;
    tx.own_key = own_key;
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
        SignalMsg::Register { device_id, token, reassign } => {
            if !st.verified_device(tx) {
                tx.reply(SignalMsg::Error { reason: "device registration is no longer valid".into() });
                return;
            }
            if !valid_device_id(&device_id) || token.len() < 16 {
                tx.reply(SignalMsg::Error { reason: "invalid registration".into() });
                return;
            }
            let hash = token_hash(&token);
            let identity = match &tx.device_public {
                Some(key) => format!("v2:{key}:{hash}"),
                None => hash.clone(),
            };
            let no_room = |tx: &Tx| {
                log::warn!("{addr}: rejected registration for {device_id}: {MAX_OWNERS} machines are registered already");
                tx.reply(SignalMsg::Error { reason: "this server has no room for another machine".into() });
            };
            // The id to tie to this machine, if it is not tied to it yet: the one it asked for, or
            // a free one when that one is another machine's and the host takes what it is given.
            let mut assigned = None;
            let claim = match st.owners.get(&device_id) {
                Some(owner) if *owner == identity => None,
                // Neither this device's key nor, from before devices had keys, its token alone.
                Some(owner) if *owner != hash => {
                    if !reassign {
                        log::warn!("{addr}: rejected registration for {device_id}: it is another machine's");
                        tx.reply(SignalMsg::Error { reason: "device id is owned by another host".into() });
                        return;
                    }
                    if st.owners.len() >= MAX_OWNERS {
                        no_room(tx);
                        return;
                    }
                    let free = free_device_id(&st.owners);
                    log::info!("{addr}: {device_id} is another machine's; this one is given {free}");
                    assigned = Some(free.clone());
                    Some(free)
                }
                None if st.owners.len() >= MAX_OWNERS => {
                    no_room(tx);
                    return;
                }
                // A new id, or the id of an owner from before devices had keys, whose token was
                // just checked: its verified key is tied to it from here on.
                _ => Some(device_id.clone()),
            };
            if let Some(claimed) = claim {
                let previous = st.owners.insert(claimed.clone(), identity);
                if let Err(e) = st.persist_owners() {
                    match previous {
                        Some(old) => st.owners.insert(claimed, old),
                        None => st.owners.remove(&claimed),
                    };
                    log::warn!("could not persist host identity: {e}");
                    tx.reply(SignalMsg::Error { reason: "cannot store host registration".into() });
                    return;
                }
            }
            let device_id = assigned.clone().unwrap_or(device_id);
            if st.touch(&device_id, today()) {
                st.persist_seen();
            }
            // A reconnecting host replaces its previous connection.
            st.hosts.insert(device_id.clone(), id);
            log::info!("{addr}: host {device_id} online");
            tx.reply(SignalMsg::Registered { device_id: assigned });
        }
        SignalMsg::Connect { device_id } => {
            if !st.verified_device(tx) {
                tx.reply(SignalMsg::Error { reason: "device registration is no longer valid".into() });
                return;
            }
            let Some(&host) = st.hosts.get(&device_id) else {
                tx.reply(SignalMsg::Error { reason: "host is offline or unknown".into() });
                return;
            };
            if !st.conns.get(&host).is_some_and(|h| st.verified_device(h)) {
                tx.reply(SignalMsg::Error { reason: "host is offline or unknown".into() });
                return;
            }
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
        SignalMsg::Registered { .. }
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
    async fn a_machine_whose_id_is_anothers_is_given_a_free_one_when_it_takes_one() {
        let (host, mut host_rx) = Tx::new();
        let mut state = State::default();
        state.owners.insert("123456789".into(), token_hash(&"a".repeat(16)));
        let state = Arc::new(Mutex::new(state));
        let register = |token: &str, reassign: bool| SignalMsg::Register { device_id: "123456789".into(), token: token.repeat(16), reassign };
        let mut answer = || serde_json::from_str::<SignalMsg>(&host_rx.try_recv().unwrap()).unwrap();
        let addr = "127.0.0.1:1".parse().unwrap();

        // An app from before it could be given one, or that does not ask: refused, as ever.
        handle(1, addr, register("b", false), &state, &host).await;
        assert_eq!(answer(), SignalMsg::Error { reason: "device id is owned by another host".into() });
        assert_eq!(state.lock().await.owners.len(), 1);

        // One that takes what it is given: another id, tied to its token, and it is online.
        handle(1, addr, register("b", true), &state, &host).await;
        let SignalMsg::Registered { device_id: Some(given) } = answer() else { panic!("no id was given") };
        assert_ne!(given, "123456789");
        assert!(given.len() == 9 && given.bytes().all(|b| b.is_ascii_digit()) && !given.starts_with('0'), "{given}");
        {
            let st = state.lock().await;
            assert_eq!(st.owners.get(&given), Some(&token_hash(&"b".repeat(16))));
            assert_eq!(st.owners.get("123456789"), Some(&token_hash(&"a".repeat(16))), "the first machine keeps its id");
            assert_eq!(st.hosts.get(&given), Some(&1));
            assert!(!st.hosts.contains_key("123456789"));
        }

        // The owner of the id is told nothing new, asking or not, and so is the second machine
        // under the id it was given.
        handle(2, addr, register("a", true), &state, &host).await;
        assert_eq!(answer(), SignalMsg::Registered { device_id: None });
        let again = SignalMsg::Register { device_id: given.clone(), token: "b".repeat(16), reassign: true };
        handle(1, addr, again, &state, &host).await;
        assert_eq!(answer(), SignalMsg::Registered { device_id: None });
        assert_eq!(state.lock().await.owners.len(), 2);
    }

    #[tokio::test]
    async fn an_id_is_one_devices_by_its_key_and_a_copy_of_its_configuration_is_given_another() {
        let first = lampodesk_enroll::proof::DeviceKey::from_seed(&[1; 32]).unwrap().public();
        let second = lampodesk_enroll::proof::DeviceKey::from_seed(&[2; 32]).unwrap().public();
        let registry = serde_json::json!({"devices":[first, second]});
        let state = State {
            devices: Some(("test".into(), device_policy::Policy::parse(registry.to_string().as_bytes()).unwrap())),
            ..State::default()
        };
        let state = Arc::new(Mutex::new(state));
        let token = "t".repeat(32);
        let register = |device_id: &str, reassign: bool| SignalMsg::Register { device_id: device_id.into(), token: token.clone(), reassign };
        let (mut tx, mut rx) = Tx::new();
        let mut answer = || SignalMsg::from_json(&rx.try_recv().unwrap()).unwrap();
        let addr = "127.0.0.1:1".parse().unwrap();
        let owner = |key: &str| format!("v2:{key}:{}", token_hash(&token));

        tx.device_public = Some(first.clone());
        handle(1, addr, register("123456789", true), &state, &tx).await;
        assert_eq!(answer(), SignalMsg::Registered { device_id: None });

        // The same id and the same token from a device with another key: a configuration that
        // was copied to a second machine. The token alone does not make the id its own.
        tx.device_public = Some(second.clone());
        handle(2, addr, register("123456789", false), &state, &tx).await;
        assert_eq!(answer(), SignalMsg::Error { reason: "device id is owned by another host".into() });
        handle(2, addr, register("123456789", true), &state, &tx).await;
        let SignalMsg::Registered { device_id: Some(given) } = answer() else { panic!("no id was given") };
        assert_ne!(given, "123456789");
        {
            let st = state.lock().await;
            assert_eq!(st.owners.get("123456789"), Some(&owner(&first)), "the first device keeps its id");
            assert_eq!(st.owners.get(&given), Some(&owner(&second)), "the id given is tied to the key it was given to");
            assert_eq!(st.hosts.get("123456789"), Some(&1), "and the first device stays online under it");
            assert_eq!(st.hosts.get(&given), Some(&2));
        }

        // Each is known by its own id from then on, and neither by the other's.
        handle(2, addr, register(&given, true), &state, &tx).await;
        assert_eq!(answer(), SignalMsg::Registered { device_id: None });
        tx.device_public = Some(first);
        handle(1, addr, register(&given, false), &state, &tx).await;
        assert_eq!(answer(), SignalMsg::Error { reason: "device id is owned by another host".into() });
        assert_eq!(state.lock().await.owners.len(), 2);
    }

    #[tokio::test]
    async fn an_id_is_forgotten_when_its_machine_has_not_connected_for_long() {
        let mut state = State { forget_after_days: 180, ..Default::default() };
        for id in ["100000001", "100000002", "100000003", "100000004"] {
            state.owners.insert(id.into(), "someone".into());
        }
        // Used long ago, used lately, connected now since long ago, and from before the days
        // were kept.
        state.seen.insert("100000001".into(), 1_000);
        state.seen.insert("100000002".into(), 1_100);
        state.seen.insert("100000003".into(), 1_000);
        state.hosts.insert("100000003".into(), 7);

        assert_eq!(state.forget_unused(1_181), 1);
        assert!(!state.owners.contains_key("100000001"), "181 days: forgotten");
        assert!(state.owners.contains_key("100000002"), "81 days: kept");
        assert!(state.owners.contains_key("100000003"), "connected now: in use, however long ago it came");
        assert_eq!(state.seen.get("100000003"), Some(&1_181));
        assert_eq!(state.seen.get("100000004"), Some(&1_181), "an id without a day counts from the day they are kept");
        assert!(!state.seen.contains_key("100000001"));

        // Exactly the limit is kept; the day after is not.
        assert_eq!(state.forget_unused(1_280), 0);
        state.hosts.clear();
        assert_eq!(state.forget_unused(1_281), 1, "the one last used on day 1100");
        assert!(!state.owners.contains_key("100000002"));

        // The id is free again: whoever registers it first has it.
        let state = Arc::new(Mutex::new(state));
        let (host, mut host_rx) = Tx::new();
        let register = SignalMsg::Register { device_id: "100000002".into(), token: "n".repeat(16), reassign: true };
        handle(1, "127.0.0.1:1".parse().unwrap(), register, &state, &host).await;
        assert_eq!(serde_json::from_str::<SignalMsg>(&host_rx.try_recv().unwrap()).unwrap(), SignalMsg::Registered { device_id: None });

        // A server told to forget none keeps the oldest.
        let mut keeper = State::default();
        keeper.owners.insert("100000009".into(), "someone".into());
        keeper.seen.insert("100000009".into(), 1);
        assert_eq!(keeper.forget_unused(1_000_000), 0);
        assert!(keeper.owners.contains_key("100000009"));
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
        let register = |device_id: &str| SignalMsg::Register { device_id: device_id.into(), token: "t".repeat(16), reassign: false };
        let mut answer = || serde_json::from_str::<SignalMsg>(&host_rx.try_recv().unwrap()).unwrap();

        handle(1, "127.0.0.1:1".parse().unwrap(), register("987654321"), &state, &host).await;
        assert!(matches!(answer(), SignalMsg::Error { .. }));
        handle(1, "127.0.0.1:1".parse().unwrap(), register("123456789"), &state, &host).await;
        assert!(matches!(answer(), SignalMsg::Registered { device_id: None }));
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
        let mut initial = State::default();
        if let Some(store) = gate.store() {
            let key = lampodesk_enroll::proof::DeviceKey::from_seed(&[7; 32]).unwrap().public();
            let rules = serde_json::json!({"devices":[key]});
            initial.devices = Some((store.public_url().to_owned(), device_policy::Policy::parse(rules.to_string().as_bytes()).unwrap()));
        }
        let (state, gate) = (Arc::new(Mutex::new(initial)), Arc::new(gate));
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
            Ok((mut client, response)) => {
                use lampodesk_enroll::proof;
                let nonce = response.headers()[proof::HEADER].to_str().unwrap();
                if nonce != proof::LOCAL_TEST {
                    let key = proof::DeviceKey::from_seed(&[7;32]).unwrap();
                    client.send(Message::text(key.prove("wss://signal.example.com", nonce).unwrap())).await.unwrap();
                    let reply = client.next().await.unwrap().unwrap().into_text().unwrap();
                    assert_eq!(reply.as_str(), proof::ACCEPTED);
                }
                Ok(client)
            }
            Err(Error::Http(response)) => {
                let body = response.body().as_deref().map(|b| String::from_utf8_lossy(b).into_owned());
                Err((response.status().as_u16(), body.unwrap_or_default()))
            }
            Err(other) => panic!("neither connected nor refused: {other}"),
        }
    }

    async fn registers(client: &mut Client, device_id: &str) -> bool {
        let register = SignalMsg::Register { device_id: device_id.into(), token: "t".repeat(32), reassign: false };
        client.send(Message::text(register.to_json())).await.unwrap();
        loop {
            match client.next().await {
                Some(Ok(Message::Text(text))) => {
                    return matches!(SignalMsg::from_json(text.as_str()).unwrap(), SignalMsg::Registered { .. });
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn existing_host_ids_keep_their_token_and_pin_the_first_verified_key() {
        let file = key_file("owner-upgrade");
        device_policy::private_test_dir(file.parent().unwrap());
        let id = "123456789";
        let token = "t".repeat(32);
        let legacy = HashMap::from([(id.to_owned(), token_hash(&token))]);
        std::fs::write(&file, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let public = lampodesk_enroll::proof::DeviceKey::from_seed(&[1; 32]).unwrap().public();
        let other = lampodesk_enroll::proof::DeviceKey::from_seed(&[2; 32]).unwrap().public();
        let registry = serde_json::json!({"devices":[public, other]});
        let load_state = || Arc::new(Mutex::new(State {
            owners: serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap(),
            state_file: Some(file.clone()),
            devices: Some(("test".into(), device_policy::Policy::parse(registry.to_string().as_bytes()).unwrap())),
            ..State::default()
        }));
        let (mut tx, mut rx) = Tx::new();
        let register = |token: &str| SignalMsg::Register { device_id: id.into(), token: token.to_owned(), reassign: false };
        let addr = "127.0.0.1:1".parse().unwrap();
        let mut answer = || SignalMsg::from_json(&rx.try_recv().unwrap()).unwrap();
        tx.device_public = Some(public);
        let state = load_state();
        handle(1, addr, register("an-incorrect-token"), &state, &tx).await;
        assert!(matches!(answer(), SignalMsg::Error { .. }));
        state.lock().await.state_file = Some(file.join("invalid-child"));
        handle(1, addr, register(&token), &state, &tx).await;
        assert!(matches!(answer(), SignalMsg::Error { .. }));
        {
            let mut st = state.lock().await;
            assert_eq!(st.owners, legacy, "an unsaved key binding must be rolled back");
            assert!(st.hosts.is_empty());
            st.state_file = Some(file.clone());
        }
        handle(1, addr, register(&token), &state, &tx).await;
        assert!(matches!(answer(), SignalMsg::Registered { device_id: None }));
        let reloaded = load_state();
        handle(2, addr, register(&token), &reloaded, &tx).await;
        assert!(matches!(answer(), SignalMsg::Registered { device_id: None }));
        tx.device_public = Some(other);
        handle(3, addr, register(&token), &reloaded, &tx).await;
        assert!(matches!(answer(), SignalMsg::Error { .. }));
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn verified_devices_are_introduced_without_pair_permissions() {
        use lampodesk_enroll::{key_header_value, proof, ConnectionCode};
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        async fn device(url: &str, credential: &str, signer: &proof::DeviceKey) -> (Client, String) {
            let mut request = url.into_client_request().unwrap();
            request.headers_mut().insert(lampodesk_enroll::KEY_HEADER, credential.parse().unwrap());
            // Each invocation is an independent installation with a fresh enrollment secret.
            request.headers_mut().insert(lampodesk_enroll::DEVICE_HEADER, lampodesk_enroll::new_secret().parse().unwrap());
            let (mut socket, response) = tokio_tungstenite::connect_async(request).await.unwrap();
            let nonce = response.headers()[proof::HEADER].to_str().unwrap();
            let response = signer.prove(url, nonce).unwrap();
            socket.send(Message::text(response)).await.unwrap();
            let verdict = socket.next().await.unwrap().unwrap().into_text().unwrap();
            (socket, verdict.to_string())
        }
        async fn request(socket: &mut Client, id: &str) -> SignalMsg {
            socket.send(Message::text(SignalMsg::Connect { device_id: id.into() }.to_json())).await.unwrap();
            let frame = socket.next().await.unwrap().unwrap().into_text().unwrap();
            SignalMsg::from_json(frame.as_str()).unwrap()
        }
        let file = key_file("authorization");
        device_policy::private_test_dir(file.parent().unwrap());
        let (url, state, _gate) = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}", listener.local_addr().unwrap());
            let (store, _) = keys::Store::create(&file, &url, true).unwrap();
            let gate = Arc::new(access::Gate::new(Some(store)));
            let state = Arc::new(Mutex::new(State::default()));
            let (g, s) = (gate.clone(), state.clone());
            tokio::spawn(async move {
                while let Ok((stream, addr)) = listener.accept().await {
                    tokio::spawn(serve(stream, addr, s.clone(), g.clone()));
                }
            });
            (url, state, gate)
        };
        let mut store = keys::Store::open(&file).unwrap();
        let (_, code) = store.add("test", keys::Kind::Shared).unwrap();
        let credential = key_header_value(&ConnectionCode::decode(&code).unwrap().key);
        let host_key = proof::DeviceKey::from_seed(&[1;32]).unwrap();
        let viewer_key = proof::DeviceKey::from_seed(&[2;32]).unwrap();
        let other_key = proof::DeviceKey::from_seed(&[3;32]).unwrap();
        let unknown = proof::DeviceKey::from_seed(&[4;32]).unwrap();
        let id = "123456789";
        let policy_file = file.with_extension("policy");
        let policy = serde_json::json!({"devices":[host_key.public(), viewer_key.public(), other_key.public()]});
        std::fs::write(&policy_file, policy.to_string()).unwrap();
        state.lock().await.devices = Some((url.clone(), device_policy::Policy::load(&policy_file).unwrap()));
        let (mut host, ok) = device(&url, &credential, &host_key).await;
        assert_eq!(ok, proof::ACCEPTED);
        let (mut other, ok) = device(&url, &credential, &other_key).await;
        assert_eq!(ok, proof::ACCEPTED);
        assert!(registers(&mut host, id).await);
        assert!(!registers(&mut other, id).await, "another verified device cannot take a claimed host ID even with its token");
        assert!(state.lock().await.sessions.is_empty());
        let SignalMsg::Accepted { session } = request(&mut other, id).await else { panic!("verified device was not introduced") };
        let incoming = host.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(matches!(SignalMsg::from_json(incoming.as_str()).unwrap(), SignalMsg::Incoming { session: s } if s == session));
        // Accepted acknowledges only the introduction. The host can still end it.
        host.send(Message::text(SignalMsg::Bye { session: session.clone() }.to_json())).await.unwrap();
        let ended = other.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(matches!(SignalMsg::from_json(ended.as_str()).unwrap(), SignalMsg::Bye { session: s } if s == session));
        let second_id = "987654321";
        assert!(registers(&mut other, second_id).await);
        let (_, refused) = device(&url, &credential, &unknown).await;
        assert_eq!(refused, proof::REFUSED);
        // A device key vouches for its device: the registry is not asked about it.
        let (_, fresh) = store.add("single device", keys::Kind::Device).unwrap();
        let one = key_header_value(&ConnectionCode::decode(&fresh).unwrap().key);
        assert_eq!(device(&url, &one, &unknown).await.1, proof::ACCEPTED);
        let (mut viewer, ok) = device(&url, &credential, &viewer_key).await;
        assert_eq!(ok, proof::ACCEPTED);
        let SignalMsg::Accepted { session } = request(&mut viewer, id).await else { panic!("allowed viewer refused") };
        let first = host.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(matches!(SignalMsg::from_json(first.as_str()).unwrap(), SignalMsg::Incoming { session: incoming } if incoming == session),
            "the second verified viewer reaches the same host");
        let SignalMsg::Accepted { session } = request(&mut viewer, second_id).await else { panic!("second host not introduced") };
        let incoming = other.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(matches!(SignalMsg::from_json(incoming.as_str()).unwrap(), SignalMsg::Incoming { session: s } if s == session));
        // Exercise the actual host/viewer connection function and the on-disk keystore too.
        {
            use lampodesk_core::{config::Config, device, signal};
            let profile = file.with_extension("client.toml");
            let mut config = Config::load(&profile).unwrap();
            config.enroll(&code).unwrap();
            assert!(signal::connect(&config).await.is_err(), "a valid connection code alone must not suffice");
            let key = device::existing_public_key(&profile).unwrap();
            let trusted = serde_json::json!({"devices":[host_key.public(), key]});
            state.lock().await.devices.as_mut().unwrap().1 = device_policy::Policy::parse(trusted.to_string().as_bytes()).unwrap();
            let mut client = signal::connect(&config).await.unwrap();
            client.tx.send(SignalMsg::Connect { device_id: id.into() }).unwrap();
            assert!(matches!(tokio::time::timeout(Duration::from_secs(3), client.rx.recv()).await.unwrap(), Some(SignalMsg::Accepted { .. })));
        }
        assert!(reload_device_policy(&state, policy_file.clone()).await);
        assert!(matches!(request(&mut viewer, id).await, SignalMsg::Accepted { .. }));
        // Removal applies to both ends even if their authenticated sockets are still open.
        for remaining in [host_key.public(), viewer_key.public()] {
            std::fs::write(&policy_file, serde_json::json!({"devices":[remaining]}).to_string()).unwrap();
            assert!(reload_device_policy(&state, policy_file.clone()).await);
            assert!(matches!(request(&mut viewer, id).await, SignalMsg::Error { .. }));
        }
        std::fs::write(&policy_file, policy.to_string()).unwrap();
        assert!(reload_device_policy(&state, policy_file.clone()).await);
        std::fs::write(&policy_file, "{").unwrap();
        assert!(!reload_device_policy(&state, policy_file.clone()).await);
        assert!(matches!(request(&mut viewer, id).await, SignalMsg::Error { .. }), "invalid policy revokes old grants on open sockets");
        std::fs::write(&policy_file, policy.to_string()).unwrap();
        assert!(reload_device_policy(&state, policy_file.clone()).await);
        assert!(matches!(request(&mut viewer, id).await, SignalMsg::Accepted { .. }), "a repaired policy takes effect");
        std::fs::remove_file(&policy_file).unwrap();
        assert!(!reload_device_policy(&state, policy_file).await);
        assert!(matches!(request(&mut viewer, id).await, SignalMsg::Error { .. }));
        drop(store);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[tokio::test]
    async fn the_product_client_does_not_fall_back_to_a_legacy_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            // No registration or connect command may pass through after the old handshake.
            assert!(!matches!(ws.next().await, Some(Ok(Message::Text(_)))));
        });
        let config = lampodesk_core::config::Config { signal_url: url, ..Default::default() };
        let failure = lampodesk_core::signal::connect(&config).await.err().unwrap();
        assert!(failure.to_string().contains("does not support device authentication"));
        tokio::time::timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_device_key_enrols_the_device_that_first_uses_its_code() {
        use lampodesk_enroll::{key_header_value, new_secret, proof, ConnectionCode};
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::Error;

        /// Err is the status the request was refused with; otherwise what the server said to
        /// the proof.
        async fn device(url: &str, credential: &str, secret: &str, signer: &proof::DeviceKey) -> Result<(Client, String), u16> {
            let mut request = url.into_client_request().unwrap();
            request.headers_mut().insert(lampodesk_enroll::KEY_HEADER, credential.parse().unwrap());
            request.headers_mut().insert(lampodesk_enroll::DEVICE_HEADER, secret.parse().unwrap());
            let (mut socket, response) = match tokio_tungstenite::connect_async(request).await {
                Ok(connected) => connected,
                Err(Error::Http(response)) => return Err(response.status().as_u16()),
                Err(other) => panic!("neither connected nor refused: {other}"),
            };
            let nonce = response.headers()[proof::HEADER].to_str().unwrap();
            socket.send(Message::text(signer.prove(url, nonce).unwrap())).await.unwrap();
            let verdict = socket.next().await.unwrap().unwrap().into_text().unwrap();
            Ok((socket, verdict.to_string()))
        }

        let file = key_file("enrols");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (mut store, _) = keys::Store::create(&file, &url, false).unwrap();
        let mut code = |name: &str| {
            let (record, code) = store.add(name, keys::Kind::Device).unwrap();
            (record.id, key_header_value(&ConnectionCode::decode(&code).unwrap().key))
        };
        let ((host_id, host_code), (_, viewer_code), (_, old_code)) = (code("host"), code("viewer"), code("from before"));
        let gate = Arc::new(access::Gate::new(Some(keys::Store::open(&file).unwrap())));
        // Nobody is registered: whoever comes in below comes in by a code alone.
        let state = Arc::new(Mutex::new(State { devices: Some((url.clone(), device_policy::Policy::default())), ..Default::default() }));
        let (g, s) = (gate.clone(), state.clone());
        tokio::spawn(async move {
            while let Ok((stream, addr)) = listener.accept().await {
                tokio::spawn(serve(stream, addr, s.clone(), g.clone()));
            }
        });
        let signer = |seed: u8| proof::DeviceKey::from_seed(&[seed; 32]).unwrap();
        let (host_secret, viewer_secret) = (new_secret(), new_secret());

        // Entering the code is the whole enrolment.
        let (mut host, verdict) = device(&url, &host_code, &host_secret, &signer(1)).await.unwrap();
        assert_eq!(verdict, proof::ACCEPTED);
        assert!(registers(&mut host, "123456789").await);
        // The code is that device's from then on: it comes back by it,
        assert_eq!(device(&url, &host_code, &host_secret, &signer(1)).await.unwrap().1, proof::ACCEPTED);
        // and nobody else does. Not another installation that got hold of the code,
        assert_eq!(device(&url, &host_code, &new_secret(), &signer(2)).await.unwrap_err(), 403);
        // and not a copy of the first one's settings without its signing key.
        assert_eq!(device(&url, &host_code, &host_secret, &signer(2)).await.unwrap().1, proof::REFUSED);
        assert_eq!(device(&url, &host_code, &host_secret, &signer(1)).await.unwrap().1, proof::ACCEPTED, "a stranger's try took nothing");

        // Two devices that each came by a code of their own are introduced to each other.
        let (mut viewer, verdict) = device(&url, &viewer_code, &viewer_secret, &signer(3)).await.unwrap();
        assert_eq!(verdict, proof::ACCEPTED);
        viewer.send(Message::text(SignalMsg::Connect { device_id: "123456789".into() }.to_json())).await.unwrap();
        let answer = viewer.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(matches!(SignalMsg::from_json(answer.as_str()).unwrap(), SignalMsg::Accepted { .. }));

        // A key taken before servers asked for a signing key has its device's secret only. It
        // is tied to the signing key that device proves next.
        let old_secret = new_secret();
        let taken = keys::Store::open(&file).unwrap().check(lampodesk_enroll::key_from_header(&old_code), Some(&old_secret), "127.0.0.1".parse().unwrap());
        assert!(taken.is_ok());
        assert_eq!(device(&url, &old_code, &old_secret, &signer(4)).await.unwrap().1, proof::ACCEPTED);
        assert_eq!(device(&url, &old_code, &old_secret, &signer(5)).await.unwrap().1, proof::REFUSED);

        // Revoking the key is all it takes to put the device out.
        keys::Store::open(&file).unwrap().revoke(&host_id).unwrap();
        assert_eq!(device(&url, &host_code, &host_secret, &signer(1)).await.unwrap_err(), 401);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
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

        // A shared key's code can be asked for again.
        let (_, shared) = http(addr, "POST", "/api/keys", &own, r#"{"name":"everyone","shared":true}"#).await;
        let shared: serde_json::Value = serde_json::from_str(&shared).unwrap();
        let shared_id = shared["id"].as_str().unwrap();
        let (status, again) = http(addr, "GET", &format!("/api/keys/{shared_id}/code"), &own, "").await;
        assert_eq!(status, 200);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&again).unwrap()["code"], shared["code"]);
        // A key is not untied from its device: a device key's code is not shown again, so nobody
        // could take it after.
        assert_eq!(http(addr, "POST", &format!("/api/keys/{shared_id}/unbind"), &own, "").await.0, 404);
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
