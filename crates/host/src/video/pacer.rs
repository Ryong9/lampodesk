//! Windows sender pacing. Both RTP queues draw from the same dynamic token bucket.
use super::stats::Stats;
use rtc::interceptor::{
    Interceptor, PacerBuilder, PacerInterceptor, StreamInfo, TaggedPacket, PACER_MIN_BURST_BITS,
};
use rtc::sansio::Protocol;
use std::collections::VecDeque;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const BURST: Duration = Duration::from_millis(10);

fn burst_bits(rate: f64) -> f64 {
    (rate * BURST.as_secs_f64()).max(PACER_MIN_BURST_BITS)
}

pub(crate) struct WindowsPacer {
    inner: PacerInterceptor,
    // One timestamp per accepted RTP packet. RTCP bypasses the media queue.
    arrivals: VecDeque<Instant>,
    retry_arrivals: VecDeque<Instant>,
    diagnostics: Arc<OnceLock<Stats>>,
}

impl WindowsPacer {
    pub(crate) fn new(diagnostics: Arc<OnceLock<Stats>>, initial_bps: f64) -> Self {
        Self {
            inner: PacerBuilder::new()
                .with_target_bitrate(initial_bps)
                .with_burst_bits(burst_bits(initial_bps))
                .build()
                .with_retry_priority(),
            arrivals: VecDeque::new(),
            retry_arrivals: VecDeque::new(),
            diagnostics,
        }
    }

    pub(crate) fn target_bps(&self) -> f64 {
        self.inner.pacer().target_bitrate()
    }

    pub(crate) fn burst_bits(&self) -> f64 {
        self.inner.pacer().burst_bits()
    }
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for WindowsPacer {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Time = Instant;
    type Error = rtc::shared::error::Error;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        let old = self.inner.pacer().target_bitrate();
        self.inner.handle_read(msg)?;
        let rate = self.inner.pacer().target_bitrate();
        if rate != old {
            // The builder's fixed limit survives rate changes. Retain the bucket's
            // refill instant and outstanding budget/debt, clamping only its ceiling.
            let bucket = self.inner.pacer().clone().with_burst_bits(burst_bits(rate));
            *self.inner.pacer_mut() = bucket;
            if let Some(stats) = self.diagnostics.get() {
                stats.gcc_changed(old, rate);
            }
        }
        Ok(())
    }
    fn poll_read(&mut self) -> Option<TaggedPacket> {
        self.inner.poll_read()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        let before = self.inner.queued();
        let suppressed = self.inner.suppressed_retries();
        self.inner.handle_write(msg)?;
        if self.inner.queued() > before {
            let arrivals = if self.inner.queued_retries() > self.retry_arrivals.len() {
                &mut self.retry_arrivals
            } else {
                &mut self.arrivals
            };
            arrivals.push_back(Instant::now());
        } else if self.inner.suppressed_retries() > suppressed {
            if let Some(stats) = self.diagnostics.get() {
                stats.retry_suppressed();
            }
        }
        Ok(())
    }
    fn poll_write(&mut self) -> Option<TaggedPacket> {
        self.inner.poll_write()
    }

    fn handle_timeout(&mut self, now: Instant) -> Result<(), Self::Error> {
        let before = self.inner.queued();
        let released_at = Instant::now();
        self.inner.handle_timeout(now)?;
        let remaining = self.inner.queued();
        if remaining < before {
            // Releases need not follow arrival order across classes. The first
            // packet drained from each FIFO has that class's longest wait.
            let retries = self.retry_arrivals.len() - self.inner.queued_retries();
            let normal = before - remaining - retries;
            let wait = |at| released_at.saturating_duration_since(at);
            let normal_wait = self.arrivals.drain(..normal).next().map(wait);
            let retry_wait = self.retry_arrivals.drain(..retries).next().map(wait);
            if let Some(stats) = self.diagnostics.get() {
                stats.paced(
                    released_at,
                    normal_wait,
                    retry_wait,
                    self.inner.pacer().burst_bits() as u64,
                    before,
                    remaining,
                );
            }
        }
        Ok(())
    }
    fn poll_timeout(&mut self) -> Option<Instant> {
        self.inner.poll_timeout()
    }
}

impl Interceptor for WindowsPacer {
    fn bind_local_stream(&mut self, info: &StreamInfo) {
        self.inner.bind_local_stream(info);
    }
    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        self.inner.unbind_local_stream(info);
    }
    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        self.inner.bind_remote_stream(info);
    }
    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        self.inner.unbind_remote_stream(info);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtc::interceptor::{Attribute, AttributedPacket, Packet};

    fn tagged(at: Instant, message: AttributedPacket) -> TaggedPacket {
        TaggedPacket {
            now: at,
            transport: Default::default(),
            message,
        }
    }

    fn feedback(p: &mut WindowsPacer, at: Instant, rate: u64) {
        let msg =
            AttributedPacket::new(Packet::Rtcp(vec![])).with(Attribute::TargetBitrateChanged {
                bits_per_second: rate as f64,
            });
        p.handle_read(tagged(at, msg)).unwrap();
        assert!(p.poll_read().is_some());
        assert_eq!(p.inner.pacer().target_bitrate(), rate as f64);
    }

    fn media(at: Instant, seq: u16, retry: bool) -> TaggedPacket {
        let mut msg = AttributedPacket::new(Packet::Rtp(rtc::rtp::Packet {
            header: rtc::rtp::Header {
                version: 2,
                ssrc: 0x55551111,
                sequence_number: seq,
                ..Default::default()
            },
            payload: vec![0x55u8; 1188].into(),
            ..Default::default()
        }));
        if retry {
            msg.add(Attribute::Retransmission);
        }
        tagged(at, msg)
    }

    fn tick(p: &mut WindowsPacer, at: Instant) -> usize {
        p.handle_timeout(at).unwrap();
        let mut count = 0;
        while p.poll_write().is_some() {
            count += 1;
        }
        count
    }

    fn released(p: &mut WindowsPacer, at: Instant) -> Vec<u16> {
        p.handle_timeout(at).unwrap();
        let mut sequences = Vec::new();
        while let Some(packet) = p.poll_write() {
            let Packet::Rtp(rtp) = packet.message.packet else { panic!("expected RTP") };
            sequences.push(rtp.header.sequence_number);
        }
        sequences
    }

    #[test]
    fn a_repair_uses_the_next_available_budget_under_keyframe_load() {
        let t = Instant::now();
        let mut p = WindowsPacer::new(Default::default(), 6_000_000.0);
        for seq in 0..192 {
            p.handle_write(media(t, seq, false)).unwrap();
        }
        assert_eq!(released(&mut p, t), [0, 1, 2, 3, 4, 5]);
        let feedback_at = t + Duration::from_millis(20);
        p.handle_write(media(feedback_at, 0, true)).unwrap();
        let batch = released(&mut p, feedback_at);
        assert_eq!(batch, [0, 6, 7, 8, 9, 10]);
        assert_eq!(p.inner.queued_retries(), 0);
        assert_eq!(p.inner.queued(), 181);
        assert!(p.retry_arrivals.is_empty());
        assert_eq!(p.arrivals.len(), 181);
    }

    #[test]
    fn retransmissions_share_the_budget_and_yield_to_waiting_media() {
        let t = Instant::now();
        let mut p = WindowsPacer::new(Default::default(), 500_000.0);
        for seq in 10..=11 {
            p.handle_write(media(t, seq, false)).unwrap();
        }
        for seq in 1..=7 {
            p.handle_write(media(t, seq, true)).unwrap();
        }
        // A single packet fits at this rate. Fairness must span separate ticks.
        for (i, seq) in [1, 2, 3, 10, 4, 5, 6, 11, 7].into_iter().enumerate() {
            let at = t + Duration::from_millis(i as u64 * 20);
            assert_eq!(released(&mut p, at), [seq]);
            assert_eq!(tick(&mut p, at), 0);
        }
        assert!(p.arrivals.is_empty() && p.retry_arrivals.is_empty());
    }

    #[test]
    fn coalesce_duplicates_but_allow_the_viewers_spaced_retry() {
        let mut p = WindowsPacer::new(Default::default(), 6_000_000.0);
        let t = Instant::now();
        for (ms, expected) in [(0, 1), (1, 1), (101, 1)] {
            p.handle_write(media(t + Duration::from_millis(ms), 8, true)).unwrap();
            assert_eq!(p.inner.queued(), expected);
        }
        assert_eq!(tick(&mut p, t + Duration::from_millis(101)), 1);
        for (ms, expected) in [(105, 0), (161, 1), (221, 0), (320, 1)] {
            let at = t + Duration::from_millis(ms);
            p.handle_write(media(at, 8, true)).unwrap();
            assert_eq!(tick(&mut p, at), expected);
        }
        assert_eq!(p.inner.suppressed_retries(), 4);
        assert_eq!(p.inner.dropped(), 0);
    }

    #[test]
    fn priority_keeps_a_single_queue_limit_and_reserves_media_capacity() {
        let mut p = WindowsPacer::new(Default::default(), 6_000_000.0);
        let t = Instant::now();
        for seq in 0..5000 {
            p.handle_write(media(t, seq, true)).unwrap();
        }
        assert_eq!(p.inner.queued_retries(), 1024);
        for seq in 5000..10000 {
            p.handle_write(media(t, seq, false)).unwrap();
        }
        assert_eq!(p.inner.queued(), rtc::interceptor::PACER_DEFAULT_QUEUE_LIMIT);
        assert_eq!(p.arrivals.len() + p.retry_arrivals.len(), p.inner.queued());
        assert_eq!(p.inner.dropped() as usize + p.inner.queued(), 10000);
    }

    #[test]
    fn deadline_follows_the_selected_packet_and_default_pacer_stays_fifo() {
        let t = Instant::now();
        let mut plain = PacerBuilder::new().build();
        plain.handle_write(media(t, 1, false)).unwrap();
        plain.handle_write(media(t, 2, true)).unwrap();
        plain.handle_timeout(t).unwrap();
        assert!(!plain.poll_write().unwrap().message.has(&Attribute::Retransmission));

        let mut p = WindowsPacer::new(Default::default(), 500_000.0);
        p.handle_write(media(t, 0, false)).unwrap();
        assert_eq!(tick(&mut p, t), 1);
        p.handle_write(media(t, 1, false)).unwrap();
        let ordinary = p.poll_timeout().unwrap();
        let mut short = media(t, 2, true);
        if let Packet::Rtp(packet) = &mut short.message.packet {
            packet.payload = vec![0u8; 25].into();
        }
        p.handle_write(short).unwrap();
        assert!(p.poll_timeout().unwrap() < ordinary);
        assert_eq!(released(&mut p, t), [2]);
        assert!(p.poll_timeout().unwrap() > ordinary);
    }

    #[test]
    fn first_keyframe_without_any_feedback_uses_the_initial_rate() {
        for (bps, first_batch) in [
            (500_000, 1),
            (5_000_000, 5),
            (6_000_000, 6),
            (10_000_000, 10),
        ] {
            let t = Instant::now();
            let mut p = WindowsPacer::new(Default::default(), bps as f64);
            assert_eq!(p.inner.pacer().budget_bits(), p.burst_bits());
            for seq in 0..192 {
                p.handle_write(media(t, seq, seq == 191)).unwrap();
            }
            assert_eq!(tick(&mut p, t), first_batch);
            let mut count = first_batch;
            let mut elapsed = 0u64;
            while count < 192 && elapsed < 5000 {
                elapsed += 1;
                count += tick(&mut p, t + Duration::from_millis(elapsed));
            }
            assert_eq!(count, 192);
            assert_eq!(p.inner.dropped(), 0);
            assert!(p.arrivals.is_empty());
            println!("no feedback rate={bps} first_packets={first_batch} key_ms={elapsed}");
        }
    }

    #[test]
    fn compare_old_default_and_configured_pacer_when_gcc_stays_at_the_cap() {
        // 300 packets of 1200 bytes per second = 2.88 Mbps. Same input for both runs.
        for initial in [rtc::interceptor::PACER_DEFAULT_BITRATE, 5_000_000.0] {
            let mut p = WindowsPacer::new(Default::default(), initial);
            let t = Instant::now();
            let mut out = 0;
            let mut peak = 0;
            for ms in 0..42000u64 {
                let at = t + Duration::from_millis(ms);
                if ms % 10 == 0 {
                    for seq in 0..3 {
                        p.handle_write(media(at, (ms / 10 * 3 + seq) as u16, false))
                            .unwrap();
                    }
                }
                peak = peak.max(p.inner.queued());
                out += tick(&mut p, at);
            }
            println!("fixed GCC rate=5000000 pacer={initial} sent={out} peak={peak} remaining={} drops={}",p.inner.queued(),p.inner.dropped());
            if initial == 5_000_000.0 {
                assert_eq!(out, 12600);
                assert_eq!(p.inner.dropped(), 0);
                assert_eq!(p.inner.queued(), 0);
            } else {
                assert_eq!(peak, rtc::interceptor::PACER_DEFAULT_QUEUE_LIMIT);
                assert!(p.inner.dropped() > 0);
            }
        }
    }

    #[test]
    fn oversized_packet_debt_survives_a_rate_change() {
        let t = Instant::now();
        let mut p = WindowsPacer::new(Default::default(), 500_000.0);
        let mut large = media(t, 0, false);
        if let Packet::Rtp(packet) = &mut large.message.packet {
            packet.payload = vec![0u8; 2000].into();
        }
        p.handle_write(large).unwrap();
        assert_eq!(tick(&mut p, t), 1);
        let debt = p.inner.pacer().budget_bits();
        assert!(debt < 0.0);
        feedback(&mut p, t, 10_000_000);
        assert_eq!(p.inner.pacer().budget_bits(), debt);
        p.handle_write(media(t, 1, true)).unwrap();
        assert_eq!(tick(&mut p, t + Duration::from_millis(1)), 0);
        assert_eq!(tick(&mut p, t + Duration::from_millis(2)), 1);
    }

    #[test]
    fn feedback_changes_burst_without_replenishing_or_resetting_the_bucket() {
        let t = Instant::now();
        let mut p = WindowsPacer::new(Default::default(), 500_000.0);
        p.handle_write(media(t, 1, false)).unwrap();
        assert_eq!(tick(&mut p, t), 1);
        let left = p.inner.pacer().budget_bits();
        for (rate, bits) in [
            (5_000_000, 50_000),
            (30_000_000, 300_000),
            (10_000_000, 100_000),
            (500_000, 12000),
        ] {
            feedback(&mut p, t, rate);
            assert_eq!(p.inner.pacer().burst_bits(), bits as f64);
            assert_eq!(p.inner.pacer().budget_bits(), left);
        }
        feedback(&mut p, t, 30_000_000);
        p.handle_write(media(t + Duration::from_secs(1), 2, false))
            .unwrap();
        feedback(&mut p, t, 500_000);
        assert_eq!(p.inner.pacer().budget_bits(), 12000.0);
        assert_eq!(tick(&mut p, t + Duration::from_secs(1)), 1);
    }

    #[test]
    fn repeated_keyframes_and_retransmits_stay_paced_and_drain_at_three_rates() {
        for mbps in [5u64, 10, 30] {
            let t = Instant::now();
            let rate = mbps * 1_000_000;
            let mut p = WindowsPacer::new(Default::default(), rate as f64);
            p.inner.pacer_mut().refill(t);
            let mut sent = 0;
            let mut submitted = 0;
            let mut peak = 0;
            // 192 full RTP packets per second, including a marked retransmission.
            // Normal traffic fills the remaining budget up to 85% of the line rate.
            let normal = (rate * 85 / 100 / 9600) - 192;
            for ms in 0u64..30000 {
                let at = t + Duration::from_millis(1000 + ms);
                let ordinary = ((ms + 1) * normal / 1000) - (ms * normal / 1000);
                let burst = if ms % 1000 == 0 { 192 } else { 0 };
                for i in 0..burst + ordinary {
                    p.handle_write(media(at, submitted as u16, i == 191))
                        .unwrap();
                    submitted += 1;
                }
                let released = tick(&mut p, at);
                peak = peak.max(released);
                sent += released;
                if ms % 1000 == 999 {
                    assert_eq!(p.inner.queued(), 0);
                }
            }
            println!(
                "pacer test rate={rate} packets={sent} peak_batch={peak} drops={}",
                p.inner.dropped()
            );
            assert_eq!(sent, submitted);
            assert!(peak * 9600 <= rate as usize / 100);
            assert_eq!(p.inner.dropped(), 0);
            assert!(p.arrivals.is_empty());
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "measures actual Windows runtime timer scheduling"]
    async fn windows_pacing_clock() {
        let _timer = super::super::capture_timer_for_test();
        let runtime = lampodesk_core::peer::runtime();
        let mut sleeps = Vec::new();
        for _ in 0..64 {
            let now = Instant::now();
            runtime.sleep(Duration::from_millis(1)).await;
            sleeps.push(now.elapsed().as_micros());
        }
        sleeps.sort_unstable();
        println!(
            "timer 1ms median_us={} p95_us={} max_us={}",
            sleeps[32], sleeps[60], sleeps[63]
        );
        for rate in [5_000_000u64, 10_000_000, 30_000_000] {
            let mut p = WindowsPacer::new(Default::default(), rate as f64);
            let t = Instant::now();
            for seq in 0..192 {
                p.handle_write(media(t, seq, seq == 191)).unwrap();
            }
            let mut steps = Vec::new();
            let mut last = None;
            let mut total = 0;
            let mut peak = 0;
            while let Some(deadline) = p.poll_timeout() {
                let wait = deadline.saturating_duration_since(Instant::now());
                if !wait.is_zero() {
                    runtime.sleep(wait).await;
                }
                let now = Instant::now();
                let released = tick(&mut p, now);
                if released > 0 {
                    if let Some(prev) = last {
                        steps.push(now.duration_since(prev).as_micros());
                    }
                    last = Some(now);
                    total += released;
                    peak = peak.max(released);
                }
                assert!(t.elapsed() < Duration::from_secs(10));
            }
            steps.sort_unstable();
            println!("clock rate={rate} packets={total} elapsed_us={} step_median_us={} step_max_us={} peak_batch={peak}",t.elapsed().as_micros(),steps[steps.len()/2],steps.last().unwrap());
            assert_eq!(total, 192);
            assert!(peak * 9600 <= rate as usize / 100);
            assert!(t.elapsed() >= Duration::from_secs_f64(192.0 * 9600.0 / rate as f64) - BURST);
            // Repeated 192-packet keys plus delta frames at 60 Hz. Offer 85% of
            // the selected rate, so the sender must recover between keys.
            let normal = rate * 85 / 100 / 9600 - 192;
            let begin = Instant::now();
            let mut frames = 0;
            let mut injected = 0;
            let mut output = 0;
            let mut max_queue = 0;
            let mut max_wait = Duration::ZERO;
            let mut tails = Vec::new();
            while frames < 240 || p.inner.queued() > 0 {
                let now = Instant::now();
                let next = begin + Duration::from_secs_f64(frames as f64 / 60.0);
                if frames < 240 && now >= next {
                    if frames % 60 == 0 {
                        tails.push(p.inner.queued());
                    }
                    let count = normal * (frames + 1) / 60 - normal * frames / 60;
                    let key = if frames % 60 == 0 { 192 } else { 0 };
                    for i in 0..key + count {
                        p.handle_write(media(now, injected as u16, i == 191))
                            .unwrap();
                        injected += 1;
                    }
                    frames += 1;
                }
                max_queue = max_queue.max(p.inner.queued());
                if let Some(oldest) = p.arrivals.front().into_iter().chain(p.retry_arrivals.front()).min() {
                    max_wait = max_wait.max(oldest.elapsed());
                }
                output += tick(&mut p, now);
                let deadline = begin + Duration::from_secs_f64(frames as f64 / 60.0);
                let wake = match p.poll_timeout() {
                    Some(at) if frames < 240 => at.min(deadline),
                    Some(at) => at,
                    None => deadline,
                };
                let wait = wake.saturating_duration_since(Instant::now());
                if !wait.is_zero() {
                    runtime.sleep(wait).await;
                }
                assert!(begin.elapsed() < Duration::from_secs(10));
            }
            println!("sustained rate={rate} frames={frames} packets={output} queue_peak={max_queue} before_keys={tails:?} max_wait_us={} drops={}",max_wait.as_micros(),p.inner.dropped());
            assert_eq!(injected, output);
            assert_eq!(p.inner.dropped(), 0);
            assert!(tails.iter().all(|&depth| depth < 32));
        }
    }
}
