//! The protocol's server takes its sockets from outside: the one it listens on, and one for
//! each relay it opens. The limits are put there, around those sockets, and the server itself
//! is left as it is.

use std::any::Any;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use turn::relay::RelayAddressGenerator;
use webrtc_util::Conn;

use crate::limits::{Bucket, RequestLimiter, Stats};
use crate::policy::PeerPolicy;

type UtilResult<T> = std::result::Result<T, webrtc_util::Error>;

/// Whether a datagram is a request of the relay protocol: a STUN message of the class
/// "request". Indications and channel data, which is what a relay in use is made of, are not.
pub fn is_request(datagram: &[u8]) -> bool {
    // A STUN header is 20 bytes and begins with two zero bits; the class is two bits spread
    // over the message type, and both are clear for a request.
    datagram.len() >= 20 && datagram[0] & 0xc0 == 0 && u16::from_be_bytes([datagram[0], datagram[1]]) & 0x0110 == 0
}

/// The socket the server listens on, with the requests it is handed kept within a rate.
pub struct Listener {
    inner: Arc<dyn Conn + Send + Sync>,
    limiter: Arc<RequestLimiter>,
    stats: Arc<Stats>,
}

impl Listener {
    pub fn new(inner: Arc<dyn Conn + Send + Sync>, limiter: Arc<RequestLimiter>, stats: Arc<Stats>) -> Self {
        Self { inner, limiter, stats }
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

    /// A request over the rate is not handed to the server: it gets no answer, and leaves
    /// nothing behind. The next datagram is waited for instead.
    async fn recv_from(&self, buf: &mut [u8]) -> UtilResult<(usize, SocketAddr)> {
        loop {
            let (len, from) = self.inner.recv_from(buf).await?;
            if is_request(&buf[..len]) && !self.limiter.admit(from.ip()) {
                Stats::add(&self.stats.dropped_requests, 1);
                continue;
            }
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
    policy: PeerPolicy,
    /// Bytes this relay may send to peers.
    budget: Mutex<Bucket>,
    stats: Arc<Stats>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stats.open.fetch_sub(1, Ordering::Relaxed);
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

    async fn recv_from(&self, buf: &mut [u8]) -> UtilResult<(usize, SocketAddr)> {
        loop {
            let (len, from) = self.inner.recv_from(buf).await?;
            if !self.policy.allows(from.ip()) {
                Stats::add(&self.stats.dropped_address, 1);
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
    /// the network might have dropped it: the sender is told it went. An error here would end
    /// the relay, and the picture's rate control is what is meant to notice instead.
    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> UtilResult<usize> {
        if !self.policy.allows(target.ip()) {
            Stats::add(&self.stats.dropped_address, 1);
            return Ok(buf.len());
        }
        let within = self.budget.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take(buf.len() as f64, Instant::now());
        if !within {
            Stats::add(&self.stats.dropped_rate, 1);
            return Ok(buf.len());
        }
        let sent = self.inner.send_to(buf, target).await?;
        Stats::add(&self.stats.to_peers, sent as u64);
        Ok(sent)
    }

    fn local_addr(&self) -> UtilResult<SocketAddr> {
        self.inner.local_addr()
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        self.inner.remote_addr()
    }

    async fn close(&self) -> UtilResult<()> {
        self.inner.close().await
    }

    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}

/// Opens the socket of each relay, and refuses when as many as allowed are open.
pub struct Relays<G> {
    pub inner: G,
    pub policy: PeerPolicy,
    pub max_open: u64,
    /// Bytes a relay may send to peers each second.
    pub bytes_per_second: f64,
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
        // Counted before it is opened, so that two requests at once do not both find room for
        // the last one.
        if self.stats.open.fetch_add(1, Ordering::Relaxed) >= self.max_open {
            self.stats.open.fetch_sub(1, Ordering::Relaxed);
            Stats::add(&self.stats.refused_full, 1);
            return Err(turn::Error::Other(format!("all {} relays are in use", self.max_open)));
        }
        match self.inner.allocate_conn(use_ipv4, requested_port).await {
            Ok((inner, address)) => {
                Stats::add(&self.stats.opened, 1);
                // One second of what it may send can go at once: a keyframe is a burst.
                let budget = Mutex::new(Bucket::new(self.bytes_per_second, self.bytes_per_second));
                let relay = Relay { inner, policy: self.policy, budget, stats: self.stats.clone() };
                Ok((Arc::new(relay), address))
            }
            Err(e) => {
                self.stats.open.fetch_sub(1, Ordering::Relaxed);
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_told_from_what_a_relay_carries() {
        let message = |kind: u16| {
            let mut bytes = vec![0u8; 20];
            bytes[..2].copy_from_slice(&kind.to_be_bytes());
            bytes
        };
        // Allocate, Refresh, CreatePermission, ChannelBind and Binding requests.
        for request in [0x0003, 0x0004, 0x0008, 0x0009, 0x0001] {
            assert!(is_request(&message(request)), "{request:#06x}");
        }
        // Send and Data indications, success and error responses.
        for other in [0x0016, 0x0017, 0x0103, 0x0113] {
            assert!(!is_request(&message(other)), "{other:#06x}");
        }
        // Channel data begins with a channel number, 0x4000 and up.
        assert!(!is_request(&[0x40, 0x00, 0x00, 0x04, 1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
        // Too short to be a message at all.
        assert!(!is_request(&[0x00, 0x03]));
        assert!(!is_request(&[]));
    }
}
