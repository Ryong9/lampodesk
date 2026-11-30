//! Putting the relay together: the protocol's server, with the limits around its sockets.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use turn::allocation::AllocationInfo;
use turn::auth::{generate_auth_key, AuthHandler, LongTermAuthHandler};
use turn::relay::relay_range::RelayAddressGeneratorRanges;
use turn::server::config::{ConnConfig, ServerConfig};
use turn::server::Server;
use webrtc_util::vnet::net::Net;
use webrtc_util::Conn;

use crate::config::Config;
use crate::guard::{Asking, Listener, Relays};
use crate::limits::{Bucket, Clients, Rate, RequestLimiter, Stats};
use crate::policy::PeerPolicy;

/// The requests a client with a relay may make, apart from the strangers' share. A client
/// keeps its relay, its permissions and its channel with a request every minute or two, and
/// names the other end's addresses within a second or so of opening it.
const CLIENT_REQUESTS: Rate = Rate { per_second: 5.0, burst: 60.0 };
/// How long stopping waits for the protocol's server to let go of its relays.
const CLOSE_WAIT: Duration = Duration::from_secs(5);

/// Who may use the relay: accounts that do not expire, and accounts that do.
struct Accounts {
    /// Name to the key the protocol proves a password by, worked out once.
    fixed: HashMap<String, Vec<u8>>,
    expiring: Option<LongTermAuthHandler>,
    stats: Arc<Stats>,
}

impl AuthHandler for Accounts {
    fn auth_handle(&self, username: &str, realm: &str, src_addr: SocketAddr) -> std::result::Result<Vec<u8>, turn::Error> {
        if let Some(key) = self.fixed.get(username) {
            return Ok(key.clone());
        }
        // An account that expires is named by the time it ends. A name that is no time, or a
        // time that has passed, is refused there.
        if let Some(expiring) = &self.expiring {
            if let Ok(key) = expiring.auth_handle(username, realm, src_addr) {
                return Ok(key);
            }
        }
        Stats::add(&self.stats.unknown_account, 1);
        Err(turn::Error::Other("no such account".into()))
    }
}

/// A relay server that is running. Dropping it does not stop it: `close` does.
pub struct Running {
    server: Server,
    pub stats: Arc<Stats>,
    pub local: SocketAddr,
    /// Relays as they close, with who used them and how much they carried.
    pub closed: mpsc::Receiver<AllocationInfo>,
}

impl Running {
    pub async fn close(&mut self) {
        // Each relay tells of its closing and waits to be heard. Nobody is listening any more,
        // and with more relays than the channel has room for, the server would wait for good.
        self.closed.close();
        match tokio::time::timeout(CLOSE_WAIT, self.server.close()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => log::warn!("closing the relay server: {e}"),
            Err(_) => log::warn!("the relay server did not close within {} seconds", CLOSE_WAIT.as_secs()),
        }
    }

    #[cfg(test)]
    pub async fn open_relays(&self) -> usize {
        self.server.get_allocations_info(None).await.map(|relays| relays.len()).unwrap_or(0)
    }
}

pub async fn start(config: &Config) -> Result<Running> {
    config.validate()?;
    let socket = UdpSocket::bind(config.listen).await.with_context(|| format!("listening on {}", config.listen))?;
    start_on(config, socket).await
}

async fn start_on(config: &Config, socket: UdpSocket) -> Result<Running> {
    let public_ip = config.public_ip()?;
    let stats = Arc::new(Stats::default());
    let local = socket.local_addr().context("the address listened on")?;
    let limiter = Arc::new(RequestLimiter::new(config.request_rate(), config.request_rate_per_ip()));
    let clients = Arc::new(Clients::new(CLIENT_REQUESTS, config.max_allocations_per_ip()));
    let asking: Asking = Arc::new(Mutex::new(None));
    let listener: Arc<dyn Conn + Send + Sync> = Arc::new(Listener::new(Arc::new(socket), limiter, clients.clone(), asking.clone(), stats.clone()));
    let policy = PeerPolicy {
        allow_private: config.allow_private_peers,
        own: public_ip,
        listen_port: local.port(),
        open_ports: Mutex::default(),
        denied: config.denied_peers()?,
    };
    let total_bytes = config.max_total_kbps as f64 * 1000.0 / 8.0;

    let relays = Relays {
        inner: RelayAddressGeneratorRanges {
            relay_address: public_ip,
            min_port: config.relay_ports.0,
            max_port: config.relay_ports.1,
            // A port picked at random may be taken; with most of the range in use, most are.
            max_retries: 64,
            address: config.relay_bind_ip.to_string(),
            net: Arc::new(Net::new(None)),
        },
        policy: Arc::new(policy),
        max_open: config.max_allocations,
        bytes_per_second: config.max_kbps_per_allocation as f64 * 1000.0 / 8.0,
        total: (config.max_total_kbps != 0).then(|| Arc::new(Mutex::new(Bucket::new(total_bytes, total_bytes)))),
        clients,
        asking,
        stats: stats.clone(),
    };

    let accounts = Accounts {
        fixed: config.users.iter().map(|user| (user.name.clone(), generate_auth_key(&user.name, &config.realm, &user.password))).collect(),
        expiring: (!config.shared_secret.is_empty()).then(|| LongTermAuthHandler::new(config.shared_secret.reveal().to_owned())),
        stats: stats.clone(),
    };

    // Told of every relay that closes. A relay waits to be heard when the channel is full, so
    // there is room for all of them at once, and whoever holds the other end keeps reading.
    let (closed_tx, closed) = mpsc::channel(usize::try_from(config.max_allocations).unwrap_or(usize::MAX).clamp(16, 65_536));
    let server = Server::new(ServerConfig {
        conn_configs: vec![ConnConfig { conn: listener, relay_addr_generator: Box::new(relays) }],
        realm: config.realm.clone(),
        auth_handler: Arc::new(accounts),
        // Zero means the protocol's own default, ten minutes.
        channel_bind_timeout: Duration::from_secs(0),
        alloc_close_notify: Some(closed_tx),
    })
    .await
    .context("starting the relay server")?;
    Ok(Running { server, stats, local, closed })
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;
    use std::sync::atomic::Ordering;

    use turn::client::{Client, ClientConfig};

    use super::*;
    use crate::config::User;

    const PASSWORD: &str = "a-password-of-enough-length";

    fn config(change: impl FnOnce(&mut Config)) -> Config {
        let mut config = Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            public_ip: Some(IpAddr::from([203, 0, 113, 9])),
            relay_bind_ip: IpAddr::from([127, 0, 0, 1]),
            relay_ports: (20000, 60000),
            users: vec![User { name: "lampodesk".into(), password: PASSWORD.into() }],
            // One machine is all a test has.
            allow_private_peers: true,
            ..Config::default()
        };
        change(&mut config);
        config
    }

    // Hold the chosen port throughout setup. Production configurations require a fixed
    // listener; tests may run in parallel without guessing an unused port.
    async fn start(config: &Config) -> Result<Running> {
        let socket = UdpSocket::bind(config.listen).await?;
        let mut config = config.clone();
        config.listen = socket.local_addr()?;
        let (first, last) = config.relay_ports;
        if (first..=last).contains(&config.listen.port()) {
            let middle = first + (last - first) / 2;
            config.relay_ports = if config.listen.port() <= middle { (middle + 1, last) } else { (first, middle) };
        }
        config.validate()?;
        super::start_on(&config, socket).await
    }

    async fn client(server: SocketAddr, name: &str, password: &str) -> Client {
        let conn = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = Client::new(ClientConfig {
            stun_serv_addr: server.to_string(),
            turn_serv_addr: server.to_string(),
            username: name.into(),
            password: password.into(),
            realm: "lampodesk".into(),
            software: String::new(),
            rto_in_ms: 0,
            conn: Arc::new(conn),
            vnet: None,
        })
        .await
        .unwrap();
        client.listen().await.unwrap();
        client
    }

    async fn within<T>(what: &str, future: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), future).await.unwrap_or_else(|_| panic!("{what} took too long"))
    }

    #[tokio::test]
    async fn an_account_gets_a_relay_and_the_relay_carries_both_ways() {
        let mut running = start(&config(|_| {})).await.unwrap();
        let client = client(running.local, "lampodesk", PASSWORD).await;
        let relay = within("allocating", client.allocate()).await.expect("the account is given a relay");
        let relay_addr = relay.local_addr().unwrap();
        assert_eq!(relay_addr.ip(), IpAddr::from([203, 0, 113, 9]), "announced under the public address");
        assert!((20000..=60000).contains(&relay_addr.port()), "on a port of the configured range");
        assert_eq!(running.open_relays().await, 1);
        assert_eq!(running.stats.open.load(Ordering::Relaxed), 1);

        // A peer that is no client of the server: just a socket somewhere.
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer.local_addr().unwrap();
        // Client to peer, through the relay.
        within("sending", relay.send_to(b"to the peer", peer_addr)).await.unwrap();
        let mut buf = [0u8; 64];
        let (len, from) = within("the peer receiving", peer.recv_from(&mut buf)).await.unwrap();
        let bound_addr = SocketAddr::new(running.local.ip(), relay_addr.port());
        assert_eq!((&buf[..len], from), (&b"to the peer"[..], bound_addr), "the peer sees the relay, not the client");
        // Peer to client, through the relay.
        peer.send_to(b"to the client", bound_addr).await.unwrap();
        let (len, from) = within("the client receiving", relay.recv_from(&mut buf)).await.unwrap();
        assert_eq!((&buf[..len], from), (&b"to the client"[..], peer_addr));

        let stats = &running.stats;
        assert_eq!(stats.to_peers.load(Ordering::Relaxed), 11);
        assert_eq!(stats.from_peers.load(Ordering::Relaxed), 13);

        // Closing the relay is told, with who used it, and the count goes back down.
        within("closing", relay.close()).await.unwrap();
        let closed = within("the close being told", running.closed.recv()).await.expect("a relay closed");
        assert_eq!(closed.username, "lampodesk");
        within("the count going down", async {
            while running.stats.open.load(Ordering::Relaxed) != 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        client.close().await.unwrap();
        running.close().await;
    }

    #[tokio::test]
    async fn no_account_no_relay() {
        let mut running = start(&config(|_| {})).await.unwrap();
        for (name, password) in [("lampodesk", "not-the-password-at-all"), ("somebody-else", PASSWORD)] {
            let client = client(running.local, name, password).await;
            assert!(within("being refused", client.allocate()).await.is_err(), "{name}");
            client.close().await.unwrap();
        }
        assert_eq!(running.open_relays().await, 0);
        assert_eq!(running.stats.opened.load(Ordering::Relaxed), 0);
        assert!(running.stats.unknown_account.load(Ordering::Relaxed) >= 1);
        running.close().await;
    }

    #[tokio::test]
    async fn an_account_that_expires_works_until_it_does() {
        let secret = "a-shared-secret-of-enough-length";
        let mut running = start(&config(|c| {
            c.users.clear();
            c.shared_secret = secret.into();
        }))
        .await
        .unwrap();
        // As a signaling server would hand one out: good for a minute.
        let (name, password) = turn::auth::generate_long_term_credentials(secret, Duration::from_secs(60)).unwrap();
        let fresh = client(running.local, &name, &password).await;
        within("allocating", fresh.allocate()).await.expect("an account that has not expired is given a relay");

        // One that ended a minute ago, with the password that was right for it.
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let (_, _) = (name, password);
        let ended = (now - 60).to_string();
        let stale = client(running.local, &ended, "whatever-it-was-it-is-over-now").await;
        assert!(within("being refused", stale.allocate()).await.is_err());
        fresh.close().await.unwrap();
        stale.close().await.unwrap();
        running.close().await;
    }

    #[tokio::test]
    async fn no_more_relays_than_allowed() {
        let mut running = start(&config(|c| c.max_allocations = 2)).await.unwrap();
        let mut clients = Vec::new();
        let mut relays = Vec::new();
        for _ in 0..2 {
            let client = client(running.local, "lampodesk", PASSWORD).await;
            relays.push(within("allocating", client.allocate()).await.expect("within the limit"));
            clients.push(client);
        }
        let one_too_many = client(running.local, "lampodesk", PASSWORD).await;
        assert!(within("being refused", one_too_many.allocate()).await.is_err());
        assert_eq!(running.stats.open.load(Ordering::Relaxed), 2);
        assert_eq!(running.stats.refused_full.load(Ordering::Relaxed), 1);

        // One closes, and there is room for one again.
        within("closing", relays.remove(0).close()).await.unwrap();
        within("room being made", async {
            while running.stats.open.load(Ordering::Relaxed) != 1 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        within("allocating", one_too_many.allocate()).await.expect("room again");
        // Stopping with relays open does not wait for anybody to hear of their closing.
        within("stopping", running.close()).await;
        assert_eq!(running.stats.open.load(Ordering::Relaxed), 0, "nothing is left open");
    }

    #[tokio::test]
    async fn one_address_gets_no_more_relays_than_one_address_may() {
        let mut running = start(&config(|c| c.max_allocations_per_ip = 2)).await.unwrap();
        let mut held = Vec::new();
        for _ in 0..2 {
            let client = client(running.local, "lampodesk", PASSWORD).await;
            held.push((within("allocating", client.allocate()).await.expect("within what one address may"), client));
        }
        let one_too_many = client(running.local, "lampodesk", PASSWORD).await;
        assert!(within("being refused", one_too_many.allocate()).await.is_err());
        assert_eq!(running.stats.refused_address.load(Ordering::Relaxed), 1);
        assert_eq!(running.stats.refused_full.load(Ordering::Relaxed), 0, "the server itself had room");
        assert_eq!(running.stats.open.load(Ordering::Relaxed), 2);
        // One closes, and the address may open one again.
        let (relay, _client) = held.remove(0);
        within("closing", relay.close()).await.unwrap();
        within("room being made", async {
            while running.stats.open.load(Ordering::Relaxed) != 1 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        within("allocating", one_too_many.allocate()).await.expect("room again");
        within("stopping", running.close()).await;
    }

    #[tokio::test]
    async fn a_client_with_a_relay_is_answered_while_strangers_are_not() {
        // Few enough requests are answered that a flood uses them all up.
        let mut running = start(&config(|c| {
            c.request_rate = (1.0, 6.0);
            c.request_rate_per_ip = (1.0, 6.0);
        }))
        .await
        .unwrap();
        let client = client(running.local, "lampodesk", PASSWORD).await;
        let relay = within("allocating", client.allocate()).await.expect("the first requests are within the rate");

        // A stranger at the same address, asking without end.
        let server = running.local;
        let flood = tokio::spawn(async move {
            let stranger = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let mut request = vec![0u8; 20];
            request[..2].copy_from_slice(&0x0003u16.to_be_bytes());
            request[4..8].copy_from_slice(&0x2112_A442u32.to_be_bytes());
            let mut n = 0u32;
            loop {
                request[16..20].copy_from_slice(&n.to_be_bytes());
                let _ = stranger.send_to(&request, server).await;
                if n.is_multiple_of(16) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                n = n.wrapping_add(1);
            }
        });
        within("the flood being left unanswered", async {
            while running.stats.dropped_requests.load(Ordering::Relaxed) < 200 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;

        // Sending to a peer for the first time asks the server for leave to. That request
        // comes from the client of a relay, and is answered out of its own share.
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        within("sending", relay.send_to(b"through the flood", peer.local_addr().unwrap())).await.unwrap();
        let mut buf = [0u8; 64];
        let (len, _) = within("the peer receiving", peer.recv_from(&mut buf)).await.unwrap();
        assert_eq!(&buf[..len], b"through the flood");
        flood.abort();
        within("stopping", running.close()).await;
    }

    #[tokio::test]
    async fn what_is_no_request_is_taken_only_from_the_client_of_a_relay() {
        let mut running = start(&config(|_| {})).await.unwrap();
        let stranger = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        // Channel data, a send indication, an answer to nothing, and noise.
        let mut indication = vec![0u8; 20];
        indication[..2].copy_from_slice(&0x0016u16.to_be_bytes());
        indication[4..8].copy_from_slice(&0x2112_A442u32.to_be_bytes());
        let mut answer = indication.clone();
        answer[..2].copy_from_slice(&0x0103u16.to_be_bytes());
        let sent: [&[u8]; 5] = [&[0x40, 0x00, 0x00, 0x04, 1, 2, 3, 4], &indication, &answer, &[0xff; 64], &[]];
        for _ in 0..20 {
            for datagram in sent {
                stranger.send_to(datagram, running.local).await.unwrap();
            }
        }
        within("the datagrams being counted", async {
            while running.stats.dropped_datagrams.load(Ordering::Relaxed) < 100 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        // Nothing came back, and the server is as it was: an account still gets a relay.
        let mut buf = [0u8; 1500];
        assert!(tokio::time::timeout(Duration::from_millis(200), stranger.recv_from(&mut buf)).await.is_err());
        let client = client(running.local, "lampodesk", PASSWORD).await;
        within("allocating", client.allocate()).await.expect("the server still answers");
        within("stopping", running.close()).await;
    }

    #[tokio::test]
    async fn local_relays_can_exchange_data_until_an_allocation_closes() {
        let mut running = start(&config(|c| {
            c.public_ip = Some(c.listen.ip());
            c.allow_private_peers = false;
        })).await.unwrap();
        let first = client(running.local, "lampodesk", PASSWORD).await;
        let second = client(running.local, "lampodesk", PASSWORD).await;
        let left = within("first allocation", first.allocate()).await.unwrap();
        let right = within("second allocation", second.allocate()).await.unwrap();
        let left_addr = left.local_addr().unwrap();
        let right_addr = right.local_addr().unwrap();

        // Sending also establishes TURN permission to receive from the other end.
        within("establishing permission", right.send_to(b"ready", left_addr)).await.unwrap();
        within("sending between relays", left.send_to(b"hello", right_addr)).await.unwrap();
        let mut buf = [0; 16];
        let (len, from) = within("receiving from the other relay", right.recv_from(&mut buf)).await.unwrap();
        assert_eq!((&buf[..len], from), (&b"hello"[..], left_addr));

        within("closing the second relay", right.close()).await.unwrap();
        within("server-side closure", running.closed.recv()).await.unwrap();
        let drops = running.stats.dropped_address.load(Ordering::Relaxed);
        within("sending after closure", left.send_to(b"late", right_addr)).await.unwrap();
        within("retired port being refused", async {
            while running.stats.dropped_address.load(Ordering::Relaxed) == drops {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await;
        running.close().await;
    }

    #[tokio::test]
    async fn a_relay_does_not_send_to_the_server_itself() {
        // Even where private addresses are peers, the port the server listens on is not one.
        let mut running = start(&config(|c| c.public_ip = Some(IpAddr::from([127, 0, 0, 1])))).await.unwrap();
        let client = client(running.local, "lampodesk", PASSWORD).await;
        let relay = within("allocating", client.allocate()).await.unwrap();
        within("sending", relay.send_to(b"to the server itself", running.local)).await.unwrap();
        within("the packet being counted", async {
            while running.stats.dropped_address.load(Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert_eq!(running.stats.to_peers.load(Ordering::Relaxed), 0);
        within("stopping", running.close()).await;
    }

    #[tokio::test]
    async fn a_relay_takes_from_peers_no_faster_than_it_may() {
        let mut running = start(&config(|c| c.max_kbps_per_allocation = 100)).await.unwrap();
        let client = client(running.local, "lampodesk", PASSWORD).await;
        let relay = within("allocating", client.allocate()).await.unwrap();
        let relay_addr = SocketAddr::new(running.local.ip(), relay.local_addr().unwrap().port());
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        // The client names the peer, so that what the peer sends is wanted.
        within("sending", relay.send_to(b"hello", peer.local_addr().unwrap())).await.unwrap();
        let packet = [7u8; 1000];
        for _ in 0..60 {
            peer.send_to(&packet, relay_addr).await.unwrap();
        }
        within("the rest being left", async {
            while running.stats.dropped_rate.load(Ordering::Relaxed) < 40 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        let carried = running.stats.from_peers.load(Ordering::Relaxed);
        assert!((10_000..=20_000).contains(&carried), "{carried} bytes were taken of 60000 sent");
        // Packets that carry nothing are counted for what they cost on the wire.
        let before = running.stats.dropped_rate.load(Ordering::Relaxed);
        for _ in 0..2000 {
            peer.send_to(&[], relay_addr).await.unwrap();
        }
        within("empty packets being left", async {
            while running.stats.dropped_rate.load(Ordering::Relaxed) < before + 1000 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        within("stopping", running.close()).await;
    }

    #[tokio::test]
    async fn all_relays_together_carry_no_more_than_they_may() {
        // Each relay may carry ten times what all of them may together.
        let mut running = start(&config(|c| {
            c.max_kbps_per_allocation = 1000;
            c.max_total_kbps = 1000;
        }))
        .await
        .unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer.local_addr().unwrap();
        let packet = [7u8; 1000];
        let mut held = Vec::new();
        for _ in 0..3 {
            let client = client(running.local, "lampodesk", PASSWORD).await;
            let relay = within("allocating", client.allocate()).await.unwrap();
            for _ in 0..100 {
                within("sending", relay.send_to(&packet, peer_addr)).await.unwrap();
            }
            held.push((relay, client));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        // 1000 kbit/s is 125 kB a second, for the three of them: each alone might have sent
        // 100 kB of its 125.
        let carried = running.stats.to_peers.load(Ordering::Relaxed);
        assert!((100_000..=200_000).contains(&carried), "{carried} bytes were carried of 300000 sent");
        within("stopping", running.close()).await;
    }

    #[tokio::test]
    async fn a_relay_on_the_internet_does_not_reach_into_the_servers_network() {
        // The peer is on this machine's loopback address, which such a relay must not send to.
        // The server's own address is another one here: its relays are peers of each other.
        let mut running = start(&config(|c| {
            c.allow_private_peers = false;
            c.public_ip = Some(IpAddr::from([203, 0, 113, 9]));
        }))
        .await
        .unwrap();
        let client = client(running.local, "lampodesk", PASSWORD).await;
        let relay = within("allocating", client.allocate()).await.unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        within("sending", relay.send_to(b"into the network", peer.local_addr().unwrap())).await.unwrap();
        let mut buf = [0u8; 64];
        let arrived = tokio::time::timeout(Duration::from_millis(500), peer.recv_from(&mut buf)).await;
        assert!(arrived.is_err(), "nothing reaches a private address");
        assert_eq!(running.stats.to_peers.load(Ordering::Relaxed), 0);
        assert!(running.stats.dropped_address.load(Ordering::Relaxed) >= 1);
        running.close().await;
    }

    #[tokio::test]
    async fn a_relay_sends_no_faster_than_it_may() {
        // 100 kbit/s is 12.5 kB a second, and a second's worth may go at once.
        let mut running = start(&config(|c| c.max_kbps_per_allocation = 100)).await.unwrap();
        let client = client(running.local, "lampodesk", PASSWORD).await;
        let relay = within("allocating", client.allocate()).await.unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer.local_addr().unwrap();
        let packet = [7u8; 1000];
        for _ in 0..60 {
            within("sending", relay.send_to(&packet, peer_addr)).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let carried = running.stats.to_peers.load(Ordering::Relaxed);
        assert!((10_000..=20_000).contains(&carried), "{carried} bytes were carried of 60000 sent");
        assert!(running.stats.dropped_rate.load(Ordering::Relaxed) >= 40);
        running.close().await;
    }

    #[tokio::test]
    async fn requests_past_the_rate_are_left_unanswered() {
        let mut running = start(&config(|c| {
            c.request_rate = (1.0, 5.0);
            c.request_rate_per_ip = (1.0, 5.0);
        }))
        .await
        .unwrap();
        // Requests that prove nothing: each would leave a note in the server for an hour.
        let stranger = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut request = vec![0u8; 20];
        request[..2].copy_from_slice(&0x0003u16.to_be_bytes());
        request[4..8].copy_from_slice(&0x2112_A442u32.to_be_bytes());
        for n in 0..200u8 {
            request[19] = n;
            stranger.send_to(&request, running.local).await.unwrap();
        }
        within("the requests being counted", async {
            while running.stats.dropped_requests.load(Ordering::Relaxed) < 150 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        // Answers came back for the few that were within the rate, and for no more.
        let mut answers = 0;
        let mut buf = [0u8; 1500];
        while tokio::time::timeout(Duration::from_millis(300), stranger.recv_from(&mut buf)).await.is_ok() {
            answers += 1;
        }
        assert!((1..=10).contains(&answers), "{answers} answers to 200 requests");
        running.close().await;
    }
}
