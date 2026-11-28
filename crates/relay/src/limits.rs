//! How much the relay does for whom.
//!
//! The protocol's server, as it comes, does whatever it is asked: it keeps a note for an hour of
//! every request that did not prove an account, opens as many relays as are asked for, and
//! passes on as much as is sent. Each of those is here given a bound.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A budget that refills at a steady rate up to a ceiling.
pub struct Bucket {
    tokens: f64,
    ceiling: f64,
    per_second: f64,
    last: Instant,
}

impl Bucket {
    pub fn new(per_second: f64, ceiling: f64) -> Self {
        Self { tokens: ceiling, ceiling, per_second, last: Instant::now() }
    }

    fn refill(&mut self, now: Instant) {
        let passed = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + passed * self.per_second).min(self.ceiling);
        self.last = now;
    }

    /// Takes `amount` if it is there.
    pub fn take(&mut self, amount: f64, now: Instant) -> bool {
        self.refill(now);
        if self.tokens >= amount {
            self.tokens -= amount;
            true
        } else {
            false
        }
    }

    /// Whether nothing has been taken for long enough that the bucket is full again: it then
    /// holds nothing worth remembering.
    fn idle(&mut self, now: Instant) -> bool {
        self.refill(now);
        self.tokens >= self.ceiling
    }
}

/// A rate and what may be used at once: `per_second` each second, up to `burst` together.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rate {
    pub per_second: f64,
    pub burst: f64,
}

/// The addresses remembered at once. Past this, old ones that are at rest are forgotten, and
/// if none are, new addresses are held to the total alone.
const MAX_ADDRESSES: usize = 10_000;
const ADDRESS_REST: Duration = Duration::from_secs(60);

/// Limits the requests the server answers: so many in all, and so many from one address.
///
/// "Requests" are the protocol's messages that ask for something (an allocation, a refresh, a
/// permission). Each one that does not prove an account leaves a note in the server for an
/// hour, so their number is what the server's memory is bounded by. What a relay carries is not
/// a request and does not pass through here.
pub struct RequestLimiter {
    total: Mutex<Bucket>,
    per_address: Rate,
    addresses: Mutex<Table<IpAddr, Bucket>>,
}

/// A table that is cleared of what is at rest when it is full, and not more often than once a
/// second: clearing walks all of it, and when it is full of entries that are not at rest,
/// walking it for every newcomer is work the newcomers could be sent to cause.
struct Table<K, V> {
    entries: HashMap<K, V>,
    cleared: Option<Instant>,
}

impl<K: std::hash::Hash + Eq, V> Table<K, V> {
    fn new() -> Self {
        Self { entries: HashMap::new(), cleared: None }
    }

    /// Whether there is room for one more, after clearing if that is due.
    fn room(&mut self, max: usize, now: Instant, at_rest: impl FnMut(&K, &mut V) -> bool) -> bool {
        if self.entries.len() < max {
            return true;
        }
        if self.cleared.is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(1)) {
            return false;
        }
        self.cleared = Some(now);
        let mut at_rest = at_rest;
        self.entries.retain(|key, value| !at_rest(key, value));
        self.entries.len() < max
    }
}

/// The address a limit is counted under: an IPv4 address, or the /64 an IPv6 address is in,
/// since whoever has one address of a /64 has all of them.
fn counted_as(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => {
            let mut segments = v6.segments();
            segments[4..].fill(0);
            IpAddr::from(segments)
        }
    }
}

impl RequestLimiter {
    pub fn new(total: Rate, per_address: Rate) -> Self {
        Self {
            total: Mutex::new(Bucket::new(total.per_second, total.burst)),
            per_address,
            addresses: Mutex::new(Table::new()),
        }
    }

    /// Whether a request that costs `cost` is answered. A request costs as much as it asks the
    /// server to keep: one, or one for each peer it names.
    pub fn admit(&self, from: IpAddr, cost: f64) -> bool {
        self.admit_at(from, cost, Instant::now())
    }

    fn admit_at(&self, from: IpAddr, cost: f64, now: Instant) -> bool {
        let from = counted_as(from);
        let mut addresses = self.addresses.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // An address that has used up its own share is refused without touching the total: one
        // address asking too much does not use up what the others may ask.
        if let Some(bucket) = addresses.entries.get_mut(&from) {
            if !bucket.take(cost, now) {
                return false;
            }
        } else if addresses.room(MAX_ADDRESSES, now, |_, bucket| {
            now.saturating_duration_since(bucket.last) >= ADDRESS_REST && bucket.idle(now)
        }) {
            let mut bucket = Bucket::new(self.per_address.per_second, self.per_address.burst);
            if !bucket.take(cost, now) {
                return false;
            }
            addresses.entries.insert(from, bucket);
        }
        // With no room to remember the address, the total decides alone.
        drop(addresses);
        self.total.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take(cost, now)
    }

    #[cfg(test)]
    fn remembered(&self) -> usize {
        self.addresses.lock().unwrap().entries.len()
    }
}

/// Clients that have a relay open.
///
/// Their requests are counted apart from strangers'. A relay stays open only as long as its
/// client's refreshes are answered, every few minutes; counted with the strangers, those
/// refreshes would be left unanswered whenever somebody sent the server more requests than it
/// answers, and every relay in use would lapse within minutes. A client here proved an account
/// from the address and port it is known by.
///
/// How many relays one address has open is counted here as well.
pub struct Clients {
    table: Mutex<ClientTable>,
    per_client: Rate,
    max_per_address: u64,
}

#[derive(Default)]
struct ClientTable {
    /// What each client may still ask, and how many relays it has open.
    clients: HashMap<SocketAddr, (Bucket, u32)>,
    per_address: HashMap<IpAddr, u64>,
}

impl Clients {
    pub fn new(per_client: Rate, max_per_address: u64) -> Self {
        Self { table: Mutex::new(ClientTable::default()), per_client, max_per_address }
    }

    fn table(&self) -> std::sync::MutexGuard<'_, ClientTable> {
        self.table.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A relay is about to be opened for `client`. False if its address has as many open as
    /// one address may; nothing is counted then.
    pub fn open(&self, client: SocketAddr) -> bool {
        let mut table = self.table();
        let address = counted_as(client.ip());
        let open = table.per_address.get(&address).copied().unwrap_or(0);
        if open >= self.max_per_address {
            return false;
        }
        table.per_address.insert(address, open + 1);
        let per_client = self.per_client;
        table.clients.entry(client).or_insert_with(|| (Bucket::new(per_client.per_second, per_client.burst), 0)).1 += 1;
        true
    }

    /// A relay of `client` is gone.
    pub fn close(&self, client: SocketAddr) {
        let mut table = self.table();
        let address = counted_as(client.ip());
        match table.per_address.get_mut(&address) {
            Some(open) if *open > 1 => *open -= 1,
            _ => drop(table.per_address.remove(&address)),
        }
        match table.clients.get_mut(&client) {
            Some((_, relays)) if *relays > 1 => *relays -= 1,
            _ => drop(table.clients.remove(&client)),
        }
    }

    pub fn has(&self, client: SocketAddr) -> bool {
        self.table().clients.contains_key(&client)
    }

    /// Whether a request from `client` is answered: `None` when it has no relay, and is to be
    /// counted with everybody else.
    pub fn admit(&self, client: SocketAddr, cost: f64) -> Option<bool> {
        self.admit_at(client, cost, Instant::now())
    }

    fn admit_at(&self, client: SocketAddr, cost: f64, now: Instant) -> Option<bool> {
        self.table().clients.get_mut(&client).map(|(bucket, _)| bucket.take(cost, now))
    }
}

/// What the server has done, for the log.
#[derive(Default)]
pub struct Stats {
    /// Relays open now.
    pub open: AtomicU64,
    /// Relays opened since the start.
    pub opened: AtomicU64,
    /// Relays refused because as many as allowed were open: in all, and for one address.
    pub refused_full: AtomicU64,
    pub refused_address: AtomicU64,
    /// Requests left unanswered to keep within the rate.
    pub dropped_requests: AtomicU64,
    /// Datagrams the server was not shown: no request it answers, and not from a client that
    /// has a relay.
    pub dropped_datagrams: AtomicU64,
    /// Bytes passed on to peers, and from peers.
    pub to_peers: AtomicU64,
    pub from_peers: AtomicU64,
    /// Packets not passed on because of where they were going or coming from.
    pub dropped_address: AtomicU64,
    /// Packets not passed on because one relay was sending more than it may.
    pub dropped_rate: AtomicU64,
    /// Requests naming an account this server does not have.
    pub unknown_account: AtomicU64,
    /// Times receiving on a socket failed.
    pub socket_errors: AtomicU64,
}

impl Stats {
    pub fn add(counter: &AtomicU64, amount: u64) {
        counter.fetch_add(amount, Ordering::Relaxed);
    }

    /// The counters as one line, and as numbers to tell a change by.
    pub fn snapshot(&self) -> ([u64; 12], String) {
        let get = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let numbers = [
            get(&self.open),
            get(&self.opened),
            get(&self.refused_full),
            get(&self.refused_address),
            get(&self.to_peers),
            get(&self.from_peers),
            get(&self.dropped_address),
            get(&self.dropped_rate),
            get(&self.dropped_requests),
            get(&self.dropped_datagrams),
            get(&self.unknown_account),
            get(&self.socket_errors),
        ];
        let megabytes = |bytes: u64| bytes as f64 / 1_048_576.0;
        let line = format!(
            "{} relays open ({} opened; refused: {} for being full, {} for one address having too many); {:.1} MB to peers, \
             {:.1} MB from peers; not passed on: {} for the address, {} for the rate; left unanswered: {} requests over the \
             rate, {} other datagrams; {} for unknown accounts; {} socket errors",
            numbers[0],
            numbers[1],
            numbers[2],
            numbers[3],
            megabytes(numbers[4]),
            megabytes(numbers[5]),
            numbers[6],
            numbers[7],
            numbers[8],
            numbers[9],
            numbers[10],
            numbers[11]
        );
        (numbers, line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(last: u8) -> IpAddr {
        IpAddr::from([203, 0, 113, last])
    }

    #[test]
    fn a_bucket_gives_its_burst_and_then_its_rate() {
        let start = Instant::now();
        let mut bucket = Bucket::new(10.0, 5.0);
        assert!((0..5).all(|_| bucket.take(1.0, start)));
        assert!(!bucket.take(1.0, start), "the burst is used up");
        // A tenth of a second later there is one more, and no more than that.
        let later = start + Duration::from_millis(100);
        assert!(bucket.take(1.0, later));
        assert!(!bucket.take(1.0, later));
        // However long it rests, it never holds more than its ceiling.
        let much_later = start + Duration::from_secs(3600);
        assert!((0..5).all(|_| bucket.take(1.0, much_later)));
        assert!(!bucket.take(1.0, much_later));
        // A clock that steps back takes nothing away and gives nothing.
        assert!(!bucket.take(1.0, start));
    }

    #[test]
    fn one_address_cannot_use_up_what_the_others_may_ask() {
        let now = Instant::now();
        let limiter = RequestLimiter::new(Rate { per_second: 50.0, burst: 100.0 }, Rate { per_second: 1.0, burst: 10.0 });
        let greedy = (0..1000).filter(|_| limiter.admit_at(ip(1), 1.0, now)).count();
        assert_eq!(greedy, 10, "its own share and no more");
        // The others still get theirs, out of the total the greedy one did not drain.
        assert!((0..10).all(|_| limiter.admit_at(ip(2), 1.0, now)));
        assert!(!limiter.admit_at(ip(2), 1.0, now));
        // A request that asks for more costs more: one naming eight peers is eight requests.
        assert!(limiter.admit_at(ip(3), 8.0, now));
        assert!(!limiter.admit_at(ip(3), 8.0, now), "two left of ten");
        assert!(limiter.admit_at(ip(3), 2.0, now));
        // One /64 of IPv6 is one address, however many addresses of it are used.
        let v6 = |last: u16| IpAddr::from([0x2001, 0xdb8, 1, 2, 0, 0, 0, last]);
        let from_one_network = (0..1000u16).filter(|n| limiter.admit_at(v6(*n), 1.0, now)).count();
        assert_eq!(from_one_network, 10);
    }

    #[test]
    fn the_total_bounds_everyone_together() {
        let now = Instant::now();
        let limiter = RequestLimiter::new(Rate { per_second: 50.0, burst: 100.0 }, Rate { per_second: 10.0, burst: 60.0 });
        // Many addresses, each within its own share: the total is what stops them.
        let admitted = (0..=255u8).flat_map(|n| std::iter::repeat_n(n, 4)).filter(|n| limiter.admit_at(ip(*n), 1.0, now)).count();
        assert_eq!(admitted, 100);
        // A second later fifty more may pass, and no more.
        let later = now + Duration::from_secs(1);
        let admitted = (0..=255u8).filter(|n| limiter.admit_at(ip(*n), 1.0, later)).count();
        assert_eq!(admitted, 50);
    }

    #[test]
    fn the_table_of_addresses_stays_bounded() {
        let now = Instant::now();
        let limiter = RequestLimiter::new(Rate { per_second: 1e9, burst: 1e9 }, Rate { per_second: 1.0, burst: 2.0 });
        let address = |n: u32| IpAddr::from(n.to_be_bytes());
        for n in 0..(MAX_ADDRESSES as u32 + 500) {
            limiter.admit_at(address(n), 1.0, now);
        }
        assert_eq!(limiter.remembered(), MAX_ADDRESSES, "no more are remembered than the bound");
        // Addresses past the bound are still served, by the total alone.
        assert!(limiter.admit_at(address(4_000_000_000), 1.0, now));
        // The full table is walked once a second at most, however many newcomers there are.
        let cleared = limiter.addresses.lock().unwrap().cleared;
        assert!(cleared.is_some());
        limiter.admit_at(address(4_000_000_002), 1.0, now + Duration::from_millis(500));
        assert_eq!(limiter.addresses.lock().unwrap().cleared, cleared);
        // Once those remembered have rested, they make room.
        let later = now + ADDRESS_REST + Duration::from_secs(5);
        assert!(limiter.admit_at(address(4_000_000_001), 1.0, later));
        assert!(limiter.remembered() <= 2);
    }

    #[test]
    fn a_client_with_a_relay_is_counted_apart_from_strangers() {
        let now = Instant::now();
        let clients = Clients::new(Rate { per_second: 1.0, burst: 5.0 }, 3);
        let client = |port: u16| SocketAddr::new(ip(9), port);
        assert_eq!(clients.admit_at(client(1000), 1.0, now), None, "nobody is a client before a relay is opened");
        assert!(!clients.has(client(1000)));

        assert!(clients.open(client(1000)));
        assert!(clients.has(client(1000)));
        assert!((0..5).all(|_| clients.admit_at(client(1000), 1.0, now) == Some(true)));
        assert_eq!(clients.admit_at(client(1000), 1.0, now), Some(false), "its own share and no more");
        assert_eq!(clients.admit_at(client(1000), 1.0, now + Duration::from_secs(2)), Some(true));
        // Another port of the same address is another client, and still a stranger.
        assert_eq!(clients.admit_at(client(1001), 1.0, now), None);

        // A stranger again once its relay is gone, and nothing is kept of it.
        clients.close(client(1000));
        assert_eq!(clients.admit_at(client(1000), 1.0, now), None);
        assert!(clients.table().clients.is_empty() && clients.table().per_address.is_empty());
        // Closing what was never opened changes nothing.
        clients.close(client(1000));
        assert!(clients.open(client(1000)));
    }

    #[test]
    fn one_address_opens_no_more_relays_than_it_may() {
        let clients = Clients::new(Rate { per_second: 1.0, burst: 5.0 }, 3);
        let client = |port: u16| SocketAddr::new(ip(9), port);
        assert!((1..=3).all(|port| clients.open(client(port))));
        assert!(!clients.open(client(4)), "the fourth from one address");
        assert!(!clients.has(client(4)), "and nothing is counted for it");
        // Another address has its own count.
        assert!(clients.open(SocketAddr::new(ip(10), 1)));
        // One closes, and there is room for one.
        clients.close(client(2));
        assert!(clients.open(client(4)));
        assert!(!clients.open(client(5)));
        // A client that opens a second relay before its first is gone is counted twice, and
        // stays a client until both are gone.
        let other = SocketAddr::new(ip(11), 1);
        assert!(clients.open(other) && clients.open(other));
        clients.close(other);
        assert!(clients.has(other));
        clients.close(other);
        assert!(!clients.has(other));
        // One /64 of IPv6 is one address.
        let v6 = |last: u16| SocketAddr::new(IpAddr::from([0x2001, 0xdb8, 1, 2, 0, 0, 0, last]), 1);
        assert!((1..=3).all(|n| clients.open(v6(n))));
        assert!(!clients.open(v6(4)));
    }
}
