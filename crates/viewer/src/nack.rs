//! Ask for new gaps frequently without retransmitting the same loss every 20 ms.
//! RTC still tracks received sequences, handles wraparound and negotiates NACK.
use std::collections::{HashMap, VecDeque};
use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rtc::interceptor::{
    Interceptor, NackGeneratorBuilder, NackGeneratorInterceptor, Packet, Registry, Slot, StreamInfo,
    TaggedPacket,
};
use rtc::rtcp::transport_feedbacks::transport_layer_nack::{
    nack_pairs_from_sequence_numbers, TransportLayerNack,
};
use rtc::sansio::Protocol;
use rtc::shared::error::Error;

const SCAN: Duration = Duration::from_millis(20);
const RETRY: Duration = Duration::from_millis(60);

#[derive(Default)]
struct Counts {
    first: AtomicU64,
    retries: AtomicU64,
    reports: AtomicU64,
    received: AtomicU64,
    after_request: AtomicU64,
    after_retry: AtomicU64,
}

#[derive(Clone)]
pub struct Policy {
    // None leaves RTC's default 100 ms generator untouched for A/B comparisons.
    counts: Option<Arc<Counts>>,
}

impl Policy {
    pub fn from_env() -> Self {
        Self::new(std::env::var("LAMPODESK_NACK_MODE").as_deref() != Ok("baseline"))
    }

    fn new(fast: bool) -> Self {
        Self {
            counts: fast.then(Arc::default),
        }
    }

    pub fn install(&self, registry: Registry) -> Registry {
        match &self.counts {
            Some(counts) => registry.with(Slot::NackGenerator, Generator::new(counts.clone())),
            None => registry,
        }
    }

    pub fn report(&self, text: &mut String) {
        if let Some(c) = &self.counts {
            write!(
                text,
                "\nkind=nack mode=fast interval_ms={} retry_ms={} reports={} first={} retries={} post_srtp={} after_request={} after_retry={}",
                SCAN.as_millis(),
                RETRY.as_millis(),
                c.reports.swap(0, Ordering::Relaxed),
                c.first.swap(0, Ordering::Relaxed),
                c.retries.swap(0, Ordering::Relaxed),
                c.received.swap(0, Ordering::Relaxed),
                c.after_request.swap(0, Ordering::Relaxed),
                c.after_retry.swap(0, Ordering::Relaxed)
            )
            .unwrap();
        } else {
            text.push_str("\nkind=nack mode=baseline interval_ms=100");
        }
    }
}

type Gaps = HashMap<(u32, u16), Option<Instant>>;

struct Generator {
    inner: NackGeneratorInterceptor,
    // Reuse two maps, each bounded by RTC's 512-packet receive log per stream.
    // Store the first request time, or None once the only retry is spent.
    pending: Gaps,
    previous: Gaps,
    outgoing: VecDeque<TaggedPacket>,
    counts: Arc<Counts>,
}

impl Generator {
    fn new(counts: Arc<Counts>) -> Self {
        Self {
            inner: NackGeneratorBuilder::new()
                .with_size(lampodesk_core::peer::SRTP_WINDOW as u16)
                .with_interval(SCAN)
                .build(),
            pending: Gaps::new(),
            previous: Gaps::new(),
            outgoing: VecDeque::new(),
            counts,
        }
    }

    fn select(&mut self, nack: &TransportLayerNack, now: Instant) -> Option<TransportLayerNack> {
        let mut due = Vec::new();
        let mut retries = 0;
        for seq in nack.nacks.iter().copied().flatten() {
            let key = (nack.media_ssrc, seq);
            let next = match self.previous.get(&key) {
                None => {
                    due.push(seq);
                    Some(now)
                }
                Some(Some(first)) if now.duration_since(*first) >= RETRY => {
                    // A delayed wake-up should not repeat requests for an
                    // old gap after the assembler's wait has already elapsed.
                    if now.duration_since(*first) + SCAN < crate::rtp::REORDER_WAIT {
                        due.push(seq);
                        retries += 1;
                    }
                    None
                }
                Some(next) => *next,
            };
            self.pending.insert(key, next);
        }
        if due.is_empty() {
            return None;
        }
        self.counts
            .first
            .fetch_add(due.len() as u64 - retries, Ordering::Relaxed);
        self.counts.retries.fetch_add(retries, Ordering::Relaxed);
        self.counts.reports.fetch_add(1, Ordering::Relaxed);
        Some(TransportLayerNack {
            sender_ssrc: nack.sender_ssrc,
            media_ssrc: nack.media_ssrc,
            nacks: nack_pairs_from_sequence_numbers(&due),
        })
    }
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for Generator {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Error> {
        if let Packet::Rtp(packet) = &msg.message.packet {
            self.counts.received.fetch_add(1, Ordering::Relaxed);
            // A delayed original is indistinguishable from its repair. Count
            // arrivals for requested gaps without changing the retry policy.
            if let Some(first) = self.pending.get(&(packet.header.ssrc, packet.header.sequence_number)) {
                let counter = if first.is_some() { &self.counts.after_request } else { &self.counts.after_retry };
                counter.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.inner.handle_read(msg)
    }

    fn poll_read(&mut self) -> Option<TaggedPacket> {
        self.inner.poll_read()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
        // Keep unrelated traffic separate from the generator's own feedback.
        self.outgoing.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<TaggedPacket> {
        self.outgoing.pop_front()
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        self.inner.poll_timeout()
    }

    fn handle_timeout(&mut self, now: Instant) -> Result<(), Error> {
        // The chain also wakes for other interceptors. Only an actual scan
        // provides a complete missing set, including when all gaps closed.
        if self.inner.poll_timeout().is_none_or(|due| now < due) {
            return Ok(());
        }
        self.inner.handle_timeout(now)?;
        std::mem::swap(&mut self.previous, &mut self.pending);
        self.pending.clear();
        while let Some(mut msg) = self.inner.poll_write() {
            if let Packet::Rtcp(packets) = &mut msg.message.packet {
                packets.retain_mut(|packet| {
                    let Some(nack) = packet.as_any().downcast_ref::<TransportLayerNack>() else {
                        return true;
                    };
                    let Some(selected) = self.select(nack, now) else {
                        return false;
                    };
                    *packet = Box::new(selected);
                    true
                });
                if packets.is_empty() {
                    continue;
                }
            }
            self.outgoing.push_back(msg);
        }
        Ok(())
    }
}

impl Interceptor for Generator {
    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        self.inner.bind_remote_stream(info);
    }

    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        self.inner.unbind_remote_stream(info);
        self.pending.retain(|&(ssrc, _), _| ssrc != info.ssrc);
        self.previous.retain(|&(ssrc, _), _| ssrc != info.ssrc);
    }

    fn bind_local_stream(&mut self, _: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _: &StreamInfo) {}
}

#[cfg(test)]
mod tests;
