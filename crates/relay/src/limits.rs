//! How much the relay does for whom.
//!
//! The protocol's server, as it comes, does whatever it is asked: it keeps a note for an hour of
//! every request that did not prove an account, opens as many relays as are asked for, and
//! passes on as much as is sent. Each of those is here given a bound.

use std::collections::HashMap;
use std::net::IpAddr;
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
    addresses: Mutex<HashMap<IpAddr, Bucket>>,
}

impl RequestLimiter {
    pub fn new(total: Rate, per_address: Rate) -> Self {
        Self {
            total: Mutex::new(Bucket::new(total.per_second, total.burst)),
            per_address,
            addresses: Mutex::new(HashMap::new()),
        }
    }

    pub fn admit(&self, from: IpAddr) -> bool {
        self.admit_at(from, Instant::now())
    }

    fn admit_at(&self, from: IpAddr, now: Instant) -> bool {
        let mut addresses = self.addresses.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // An address that has used up its own share is refused without touching the total: one
        // address asking too much does not use up what the others may ask.
        if let Some(bucket) = addresses.get_mut(&from) {
            if !bucket.take(1.0, now) {
                return false;
            }
        } else if !self.remember(&mut addresses, from, now) {
            // No room to remember it: the total decides alone.
        }
        self.total.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take(1.0, now)
    }

    /// Starts counting for an address, with its first request taken. False if the table is full
    /// of addresses that are all still busy.
    fn remember(&self, addresses: &mut HashMap<IpAddr, Bucket>, from: IpAddr, now: Instant) -> bool {
        if addresses.len() >= MAX_ADDRESSES {
            addresses.retain(|_, bucket| !(now.saturating_duration_since(bucket.last) >= ADDRESS_REST && bucket.idle(now)));
            if addresses.len() >= MAX_ADDRESSES {
                return false;
            }
        }
        let mut bucket = Bucket::new(self.per_address.per_second, self.per_address.burst);
        bucket.take(1.0, now);
        addresses.insert(from, bucket);
        true
    }

    #[cfg(test)]
    fn remembered(&self) -> usize {
        self.addresses.lock().unwrap().len()
    }
}

/// What the server has done, for the log.
#[derive(Default)]
pub struct Stats {
    /// Relays open now.
    pub open: AtomicU64,
    /// Relays opened since the start.
    pub opened: AtomicU64,
    /// Relays refused because as many as allowed were open.
    pub refused_full: AtomicU64,
    /// Requests left unanswered to keep within the rate.
    pub dropped_requests: AtomicU64,
    /// Bytes passed on to peers, and from peers.
    pub to_peers: AtomicU64,
    pub from_peers: AtomicU64,
    /// Packets not passed on because of where they were going or coming from.
    pub dropped_address: AtomicU64,
    /// Packets not passed on because one relay was sending more than it may.
    pub dropped_rate: AtomicU64,
    /// Requests naming an account this server does not have.
    pub unknown_account: AtomicU64,
}

impl Stats {
    pub fn add(counter: &AtomicU64, amount: u64) {
        counter.fetch_add(amount, Ordering::Relaxed);
    }

    /// The counters as one line, and as numbers to tell a change by.
    pub fn snapshot(&self) -> ([u64; 9], String) {
        let get = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let numbers = [
            get(&self.open),
            get(&self.opened),
            get(&self.refused_full),
            get(&self.dropped_requests),
            get(&self.to_peers),
            get(&self.from_peers),
            get(&self.dropped_address),
            get(&self.dropped_rate),
            get(&self.unknown_account),
        ];
        let megabytes = |bytes: u64| bytes as f64 / 1_048_576.0;
        let line = format!(
            "{} relays open ({} opened, {} refused for being full); {:.1} MB to peers, {:.1} MB from peers; not passed on: {} \
             for the address, {} for the rate; {} requests left unanswered; {} for unknown accounts",
            numbers[0],
            numbers[1],
            numbers[2],
            megabytes(numbers[4]),
            megabytes(numbers[5]),
            numbers[6],
            numbers[7],
            numbers[3],
            numbers[8]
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
        let greedy = (0..1000).filter(|_| limiter.admit_at(ip(1), now)).count();
        assert_eq!(greedy, 10, "its own share and no more");
        // The others still get theirs, out of the total the greedy one did not drain.
        assert!((0..10).all(|_| limiter.admit_at(ip(2), now)));
        assert!(!limiter.admit_at(ip(2), now));
    }

    #[test]
    fn the_total_bounds_everyone_together() {
        let now = Instant::now();
        let limiter = RequestLimiter::new(Rate { per_second: 50.0, burst: 100.0 }, Rate { per_second: 10.0, burst: 60.0 });
        // Many addresses, each within its own share: the total is what stops them.
        let admitted = (0..=255u8).flat_map(|n| std::iter::repeat_n(n, 4)).filter(|n| limiter.admit_at(ip(*n), now)).count();
        assert_eq!(admitted, 100);
        // A second later fifty more may pass, and no more.
        let later = now + Duration::from_secs(1);
        let admitted = (0..=255u8).filter(|n| limiter.admit_at(ip(*n), later)).count();
        assert_eq!(admitted, 50);
    }

    #[test]
    fn the_table_of_addresses_stays_bounded() {
        let now = Instant::now();
        let limiter = RequestLimiter::new(Rate { per_second: 1e9, burst: 1e9 }, Rate { per_second: 1.0, burst: 2.0 });
        let address = |n: u32| IpAddr::from(n.to_be_bytes());
        for n in 0..(MAX_ADDRESSES as u32 + 500) {
            limiter.admit_at(address(n), now);
        }
        assert_eq!(limiter.remembered(), MAX_ADDRESSES, "no more are remembered than the bound");
        // Addresses past the bound are still served, by the total alone.
        assert!(limiter.admit_at(address(4_000_000_000), now));
        // Once those remembered have rested, they make room.
        let later = now + ADDRESS_REST + Duration::from_secs(5);
        assert!(limiter.admit_at(address(4_000_000_001), later));
        assert!(limiter.remembered() <= 2);
    }
}
