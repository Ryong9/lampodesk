//! The protocol's server takes its sockets from outside: the one it listens on, and one for
//! each relay it opens. The limits are put there, around those sockets, and the server itself
//! is left as it is.
//!
//! One thing here leans on how that server works inside: it takes one datagram from the
//! listening socket, deals with it to the end, and only then takes the next. So when it asks
//! for a relay socket, the client it is asking for is the one whose datagram it was handed
//! last. That is how a relay is tied to its client here, and it is why the `turn` crate is held
//! to one exact version.

use std::any::Any;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use turn::relay::RelayAddressGenerator;
use webrtc_util::Conn;

use crate::limits::{Bucket, Clients, RequestLimiter, Stats};
use crate::policy::PeerPolicy;

type UtilResult<T> = std::result::Result<T, webrtc_util::Error>;

/// The longest request the server is shown. One that asks for a relay, with the account's name
/// and the proof of its password, is a couple of hundred bytes.
const MAX_REQUEST_BYTES: usize = 1280;
/// The most peers one request may name. A client names one at a time, or a handful.
const MAX_PEERS_IN_REQUEST: usize = 16;
/// What a packet costs on the wire beyond what it carries: the IP and UDP headers. Without
/// it, packets that carry nothing would cost nothing.
const PACKET_OVERHEAD: usize = 28;

const MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];
const ATTR_XOR_PEER_ADDRESS: u16 = 0x0012;
const ATTR_EVEN_PORT: u16 = 0x0018;
const ATTR_RESERVATION_TOKEN: u16 = 0x0022;

/// What a datagram that arrived at the listening socket is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Datagram {
    /// A message that asks the server for something. It costs as much as it asks the server to
    /// keep: one, or one for each peer it names.
    Request { cost: f64 },
    /// What a relay in use is made of: data for a peer, by channel or by indication.
    Carried,
    /// Nothing this server answers.
    Other,
}

/// Tells what a datagram is by its first bytes, and for a request by what it carries.
pub fn classify(datagram: &[u8]) -> Datagram {
    let Some(&first) = datagram.first() else { return Datagram::Other };
    // Channel data begins with a channel number, 0x4000 to 0x7fff, and a length.
    if (0x40..0x80).contains(&first) {
        return if datagram.len() >= 4 { Datagram::Carried } else { Datagram::Other };
    }
    // A STUN message begins with two zero bits, is 20 bytes of header at least, and carries
    // the cookie that tells it from the protocol's first version, which is not spoken here.
    if first & 0xc0 != 0 || datagram.len() < 20 || datagram[4..8] != MAGIC_COOKIE {
        return Datagram::Other;
    }
    // The class is two bits spread over the message type: both clear is a request, the lower
    // one alone an indication. The other two are answers, and a server asks nothing.
    match u16::from_be_bytes([datagram[0], datagram[1]]) & 0x0110 {
        0x0000 => request(datagram),
        0x0010 => Datagram::Carried,
        _ => Datagram::Other,
    }
}

fn request(datagram: &[u8]) -> Datagram {
    let declared = usize::from(u16::from_be_bytes([datagram[2], datagram[3]]));
    if datagram.len() > MAX_REQUEST_BYTES || declared % 4 != 0 || 20 + declared != datagram.len() {
        return Datagram::Other;
    }
    let mut peers = 0usize;
    let mut rest = &datagram[20..];
    while !rest.is_empty() {
        if rest.len() < 4 {
            return Datagram::Other;
        }
        let kind = u16::from_be_bytes([rest[0], rest[1]]);
        let len = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
        // Each attribute is padded to four bytes.
        let padded = 4 + len.div_ceil(4) * 4;
        if padded > rest.len() {
            return Datagram::Other;
        }
        match kind {
            ATTR_XOR_PEER_ADDRESS => peers += 1,
            // Asking for a port of a given parity, and for the port next to it to be kept: for
            // a kind of telephony that this server's clients do not do. The server would try
            // up to a hundred sockets to answer one such request.
            ATTR_EVEN_PORT | ATTR_RESERVATION_TOKEN => return Datagram::Other,
            _ => {}
        }
        rest = &rest[padded..];
    }
    // Each peer named becomes a permission the server keeps for five minutes, with a timer of
    // its own.
    if peers > MAX_PEERS_IN_REQUEST {
        return Datagram::Other;
    }
    Datagram::Request { cost: peers.max(1) as f64 }
}

/// Whether a failure to receive says nothing about the socket: a note from the network about
/// something sent earlier (on Windows, a datagram that was refused where it arrived comes back
/// as an error of the next receive), or an interruption.
fn passing(error: &webrtc_util::Error) -> bool {
    use std::io::ErrorKind::{ConnectionAborted, ConnectionRefused, ConnectionReset, Interrupted, WouldBlock};
    matches!(error, webrtc_util::Error::Io(io) if matches!(io.0.kind(), ConnectionReset | ConnectionRefused | ConnectionAborted | Interrupted | WouldBlock))
}

/// The client whose datagram the server was handed last, and so the one it is working for.
pub type Asking = Arc<Mutex<Option<SocketAddr>>>;

/// The socket the server listens on, with what it is handed kept to what it should see.
pub struct Listener {
    inner: Arc<dyn Conn + Send + Sync>,
    limiter: Arc<RequestLimiter>,
    clients: Arc<Clients>,
    asking: Asking,
    /// How often a failure to receive is written to the log.
    complaints: Mutex<Bucket>,
    stats: Arc<Stats>,
}

impl Listener {
    pub fn new(inner: Arc<dyn Conn + Send + Sync>, limiter: Arc<RequestLimiter>, clients: Arc<Clients>, asking: Asking, stats: Arc<Stats>) -> Self {
        Self { inner, limiter, clients, asking, complaints: Mutex::new(Bucket::new(1.0 / 60.0, 3.0)), stats }
    }

    /// Whether the server is shown a datagram.
    fn shown(&self, datagram: &[u8], from: SocketAddr) -> bool {
        match classify(datagram) {
            // A client with a relay has its own share of requests, so that its relay does not
            // lapse while strangers use up what the server answers.
            Datagram::Request { cost } => {
                let admitted = self.clients.admit(from, cost).unwrap_or_else(|| self.limiter.admit(from.ip(), cost));
                if !admitted {
                    Stats::add(&self.stats.dropped_requests, 1);
                }
                admitted
            }
            // Data for a relay means something only from the client of one.
            Datagram::Carried if self.clients.has(from) => true,
            Datagram::Carried | Datagram::Other => {
                Stats::add(&self.stats.dropped_datagrams, 1);
                false
            }
        }
    }
}

#[async_trait]
impl Conn for Listener {
    async fn connect(&self, addr: SocketAddr) -> UtilResult<()> {
        self.inner.connect(addr).await
    }

    async fn recv(&self, buf: &mut [u8]) -> UtilResult<usize> {
        self.inner.recv(buf).await
    }

    /// What the server is not to see gets no answer and leaves nothing behind: the next
    /// datagram is waited for instead.
    ///
    /// A failure is not handed on either. The server stops for good at the first one, and the
    /// socket is still there after it.
    async fn recv_from(&self, buf: &mut [u8]) -> UtilResult<(usize, SocketAddr)> {
        loop {
            let (len, from) = match self.inner.recv_from(buf).await {
                Ok(received) => received,
                Err(e) => {
                    Stats::add(&self.stats.socket_errors, 1);
                    if passing(&e) {
                        tokio::task::yield_now().await;
                        continue;
                    }
                    let say = self.complaints.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take(1.0, Instant::now());
                    if say {
                        log::warn!("receiving on the listening socket failed: {e}");
                    }
                    // Whatever it is, not in a tight loop.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            if !self.shown(&buf[..len], from) {
                continue;
            }
            *self.asking.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(from);
            return Ok((len, from));
        }
    }

    async fn send(&self, buf: &[u8]) -> UtilResult<usize> {
        self.inner.send(buf).await
    }

    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> UtilResult<usize> {
        self.inner.send_to(buf, target).await
    }

    fn local_addr(&self) -> UtilResult<SocketAddr> {
        self.inner.local_addr()
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        self.inner.remote_addr()
    }

    /// The server closes "its" socket when a relay ends, and this one is everybody's.
    async fn close(&self) -> UtilResult<()> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}

/// The socket of one relay: what it sends to peers and takes from them.
pub struct Relay {
    inner: Arc<dyn Conn + Send + Sync>,
    port: u16,
    /// Whose relay this is.
    client: SocketAddr,
    policy: Arc<PeerPolicy>,
    /// Bytes this relay may send to peers, and bytes it may take from them.
    outgoing: Mutex<Bucket>,
    incoming: Mutex<Bucket>,
    /// Bytes all relays together may carry, if that is bounded.
    total: Option<Arc<Mutex<Bucket>>>,
    clients: Arc<Clients>,
    stats: Arc<Stats>,
}

impl Relay {
    /// Whether a packet of `len` bytes is within what this relay, and all of them, may carry.
    fn within(&self, budget: &Mutex<Bucket>, len: usize) -> bool {
        let cost = (len + PACKET_OVERHEAD) as f64;
        let now = Instant::now();
        if !budget.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take(cost, now) {
            return false;
        }
        match &self.total {
            Some(total) => total.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take(cost, now),
            None => true,
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.policy.unregister(self.port, &self.inner);
        self.stats.open.fetch_sub(1, Ordering::Relaxed);
        self.clients.close(self.client);
    }
}

#[async_trait]
impl Conn for Relay {
    async fn connect(&self, addr: SocketAddr) -> UtilResult<()> {
        self.inner.connect(addr).await
    }

    async fn recv(&self, buf: &mut [u8]) -> UtilResult<usize> {
        self.inner.recv(buf).await
    }

    /// What a peer sends is held to the same bounds as what is sent to it: anybody can send
    /// to a relay's port, and what arrives there is work for the server before it is known
    /// whether the relay's client wants it.
    async fn recv_from(&self, buf: &mut [u8]) -> UtilResult<(usize, SocketAddr)> {
        loop {
            let (len, from) = match self.inner.recv_from(buf).await {
                Ok(received) => received,
                // The server ends the relay at the first failure, and this is none.
                Err(e) if passing(&e) => {
                    Stats::add(&self.stats.socket_errors, 1);
                    tokio::task::yield_now().await;
                    continue;
                }
                Err(e) => return Err(e),
            };
            if self.policy.authorize(from).is_none() {
                Stats::add(&self.stats.dropped_address, 1);
                continue;
            }
            if !self.within(&self.incoming, len) {
                Stats::add(&self.stats.dropped_rate, 1);
                continue;
            }
            Stats::add(&self.stats.from_peers, len as u64);
            return Ok((len, from));
        }
    }

    async fn send(&self, buf: &[u8]) -> UtilResult<usize> {
        self.inner.send(buf).await
    }

    /// What may not go, for where it is going or for how much has gone already, is dropped as
    /// the network might have dropped it: the sender is told it went. An error here would be
    /// written to the log for every packet, and the picture's rate control is what is meant
    /// to notice instead.
    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> UtilResult<usize> {
        let Some(_allowed_peer) = self.policy.authorize(target) else {
            Stats::add(&self.stats.dropped_address, 1);
            return Ok(buf.len());
        };
        if !self.within(&self.outgoing, buf.len()) {
            Stats::add(&self.stats.dropped_rate, 1);
            return Ok(buf.len());
        }
        // A packet the network would not take is a packet lost, like any other.
        match self.inner.send_to(buf, target).await {
            Ok(sent) => Stats::add(&self.stats.to_peers, sent as u64),
            Err(_) => Stats::add(&self.stats.socket_errors, 1),
        }
        Ok(buf.len())
    }

    fn local_addr(&self) -> UtilResult<SocketAddr> {
        self.inner.local_addr()
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        self.inner.remote_addr()
    }

    async fn close(&self) -> UtilResult<()> {
        self.policy.unregister(self.port, &self.inner);
        self.inner.close().await
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}

/// Opens the socket of each relay, and refuses when as many as allowed are open.
pub struct Relays<G> {
    pub inner: G,
    pub policy: Arc<PeerPolicy>,
    pub max_open: u64,
    /// Bytes a relay may send to peers each second, and take from them.
    pub bytes_per_second: f64,
    /// Bytes all relays together may carry each second, if that is bounded.
    pub total: Option<Arc<Mutex<Bucket>>>,
    pub clients: Arc<Clients>,
    pub asking: Asking,
    pub stats: Arc<Stats>,
}

#[async_trait]
impl<G: RelayAddressGenerator + Send + Sync> RelayAddressGenerator for Relays<G> {
    fn validate(&self) -> std::result::Result<(), turn::Error> {
        self.inner.validate()
    }

    fn supports_family(&self, use_ipv4: bool) -> bool {
        self.inner.supports_family(use_ipv4)
    }

    async fn allocate_conn(&self, use_ipv4: bool, requested_port: u16) -> std::result::Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), turn::Error> {
        let asking = *self.asking.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(client) = asking else {
            return Err(turn::Error::Other("a relay was asked for by nobody".into()));
        };
        // Counted before it is opened, so that two requests at once do not both find room for
        // the last one.
        if self.stats.open.fetch_add(1, Ordering::Relaxed) >= self.max_open {
            self.stats.open.fetch_sub(1, Ordering::Relaxed);
            Stats::add(&self.stats.refused_full, 1);
            return Err(turn::Error::Other(format!("all {} relays are in use", self.max_open)));
        }
        if !self.clients.open(client) {
            self.stats.open.fetch_sub(1, Ordering::Relaxed);
            Stats::add(&self.stats.refused_address, 1);
            return Err(turn::Error::Other(format!("{} has as many relays open as one address may", client.ip())));
        }
        match self.inner.allocate_conn(use_ipv4, requested_port).await {
            Ok((inner, address)) => {
                Stats::add(&self.stats.opened, 1);
                // One second of what it may carry can go at once: a keyframe is a burst.
                let budget = || Mutex::new(Bucket::new(self.bytes_per_second, self.bytes_per_second));
                self.policy.register(address.port(), &inner);
                let relay = Relay {
                    port: address.port(),
                    inner,
                    client,
                    policy: self.policy.clone(),
                    outgoing: budget(),
                    incoming: budget(),
                    total: self.total.clone(),
                    clients: self.clients.clone(),
                    stats: self.stats.clone(),
                };
                Ok((Arc::new(relay), address))
            }
            Err(e) => {
                self.stats.open.fetch_sub(1, Ordering::Relaxed);
                self.clients.close(client);
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(kind: u16, attributes: &[(u16, usize)]) -> Vec<u8> {
        let mut bytes = vec![0u8; 20];
        bytes[..2].copy_from_slice(&kind.to_be_bytes());
        bytes[4..8].copy_from_slice(&MAGIC_COOKIE);
        for (attribute, len) in attributes {
            bytes.extend_from_slice(&attribute.to_be_bytes());
            bytes.extend_from_slice(&(*len as u16).to_be_bytes());
            bytes.resize(bytes.len() + len.div_ceil(4) * 4, 0);
        }
        let declared = (bytes.len() - 20) as u16;
        bytes[2..4].copy_from_slice(&declared.to_be_bytes());
        bytes
    }

    #[test]
    fn requests_are_told_from_what_a_relay_carries() {
        // Allocate, Refresh, CreatePermission, ChannelBind and Binding requests.
        for request in [0x0003, 0x0004, 0x0008, 0x0009, 0x0001] {
            assert_eq!(classify(&message(request, &[])), Datagram::Request { cost: 1.0 }, "{request:#06x}");
        }
        // Send and Data indications.
        for carried in [0x0016, 0x0017] {
            assert_eq!(classify(&message(carried, &[])), Datagram::Carried, "{carried:#06x}");
        }
        // Channel data begins with a channel number, 0x4000 and up.
        assert_eq!(classify(&[0x40, 0x00, 0x00, 0x04, 1, 2, 3, 4]), Datagram::Carried);
        assert_eq!(classify(&[0x7f, 0xff, 0x00, 0x00]), Datagram::Carried);
    }

    #[test]
    fn what_the_server_does_not_answer_is_not_shown_to_it() {
        // Success and error responses: a server asks nothing, so nothing answers it.
        for answer in [0x0103, 0x0113] {
            assert_eq!(classify(&message(answer, &[])), Datagram::Other, "{answer:#06x}");
        }
        // Too short to be a message, or to be channel data.
        assert_eq!(classify(&[]), Datagram::Other);
        assert_eq!(classify(&[0x00, 0x03]), Datagram::Other);
        assert_eq!(classify(&[0x40, 0x00]), Datagram::Other);
        // Not the protocol at all: the first two bits say so.
        assert_eq!(classify(&[0x80; 40]), Datagram::Other);
        assert_eq!(classify(&[0xff; 40]), Datagram::Other);
        // A request without the cookie is the protocol's first version.
        let mut old = message(0x0003, &[]);
        old[4] = 0;
        assert_eq!(classify(&old), Datagram::Other);
        // A length that is not the datagram's, either way, and one that is not a multiple of four.
        let mut short = message(0x0003, &[(0x0006, 8)]);
        short.truncate(short.len() - 4);
        assert_eq!(classify(&short), Datagram::Other);
        let mut long = message(0x0003, &[]);
        long.extend_from_slice(&[0; 4]);
        assert_eq!(classify(&long), Datagram::Other);
        let mut odd = message(0x0003, &[]);
        odd.extend_from_slice(&[0; 3]);
        odd[3] = 3;
        assert_eq!(classify(&odd), Datagram::Other);
        // An attribute that says it is longer than what is left.
        let mut lying = message(0x0003, &[(0x0006, 8)]);
        lying[23] = 200;
        assert_eq!(classify(&lying), Datagram::Other);
        // Longer than any request a client makes.
        assert_eq!(classify(&message(0x0003, &[(0x0006, 1300)])), Datagram::Other);
        // Asking for a port by parity, or for one kept earlier.
        assert_eq!(classify(&message(0x0003, &[(ATTR_EVEN_PORT, 1)])), Datagram::Other);
        assert_eq!(classify(&message(0x0003, &[(ATTR_RESERVATION_TOKEN, 8)])), Datagram::Other);
    }

    #[test]
    fn a_request_costs_as_much_as_it_asks_to_be_kept() {
        let peers = |count: usize| {
            let mut attributes = vec![(0x0006, 9), (0x0014, 9)];
            attributes.extend(std::iter::repeat_n((ATTR_XOR_PEER_ADDRESS, 8), count));
            attributes.push((0x0008, 20));
            message(0x0008, &attributes)
        };
        assert_eq!(classify(&peers(0)), Datagram::Request { cost: 1.0 });
        assert_eq!(classify(&peers(1)), Datagram::Request { cost: 1.0 });
        assert_eq!(classify(&peers(5)), Datagram::Request { cost: 5.0 });
        assert_eq!(classify(&peers(MAX_PEERS_IN_REQUEST)), Datagram::Request { cost: MAX_PEERS_IN_REQUEST as f64 });
        // More than a client ever names at once: each would be a timer in the server.
        assert_eq!(classify(&peers(MAX_PEERS_IN_REQUEST + 1)), Datagram::Other);
        assert_eq!(classify(&peers(100)), Datagram::Other);
    }

    #[test]
    fn a_note_from_the_network_is_told_from_a_broken_socket() {
        let error = |kind: std::io::ErrorKind| webrtc_util::Error::from(std::io::Error::from(kind));
        assert!(passing(&error(std::io::ErrorKind::ConnectionReset)));
        assert!(passing(&error(std::io::ErrorKind::Interrupted)));
        assert!(!passing(&error(std::io::ErrorKind::PermissionDenied)));
        assert!(!passing(&error(std::io::ErrorKind::NotConnected)));
    }
}
