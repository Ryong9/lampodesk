use super::*;
use crate::rtp::FrameAssembler;
use rtc::interceptor::{Attribute, AttributedPacket, NackResponderBuilder, RTCPFeedback};

fn stream(ssrc: u32) -> StreamInfo {
    StreamInfo {
        ssrc,
        rtcp_feedback: vec![RTCPFeedback {
            typ: "nack".into(),
            parameter: String::new(),
        }],
        ..Default::default()
    }
}

fn rtp(now: Instant, ssrc: u32, seq: u16) -> TaggedPacket {
    let mut packet = rtc::rtp::Packet::default();
    packet.header.version = 2;
    packet.header.ssrc = ssrc;
    packet.header.sequence_number = seq;
    packet.header.timestamp = u32::from(seq);
    packet.header.marker = true;
    packet.payload = bytes::Bytes::from_static(&[0x41, 0x9a, 0x02, 0x05]);
    TaggedPacket {
        now,
        transport: Default::default(),
        message: AttributedPacket::new(Packet::Rtp(packet)),
    }
}

fn receive(rx: &mut impl Interceptor, msg: TaggedPacket) -> rtc::rtp::Packet {
    rx.handle_read(msg).unwrap();
    let Packet::Rtp(p) = rx.poll_read().unwrap().message.packet else {
        panic!()
    };
    p
}

fn scan(rx: &mut impl Interceptor, now: Instant) -> Vec<(u32, u16)> {
    rx.handle_timeout(now).unwrap();
    let mut requests = vec![];
    while let Some(msg) = rx.poll_write() {
        let Packet::Rtcp(packets) = msg.message.packet else {
            panic!()
        };
        assert!(!packets.is_empty());
        for p in packets {
            let nack = p.as_any().downcast_ref::<TransportLayerNack>().unwrap();
            assert!(!nack.nacks.is_empty());
            for seq in nack.nacks.iter().copied().flatten() {
                requests.push((nack.media_ssrc, seq));
            }
        }
    }
    requests.sort_unstable();
    requests
}

fn viewer(policy: &Policy) -> impl Interceptor {
    let registry = policy.install(
        Registry::new()
            .with(Slot::NackGenerator, NackGeneratorBuilder::new().build())
            .with(Slot::NackResponder, NackResponderBuilder::new().build()),
    );
    assert_eq!(registry.slots().len(), 2);
    let mut rx = registry.build();
    rx.bind_remote_stream(&stream(1));
    rx
}

#[test]
fn first_scan_then_one_spaced_retry_only_for_still_missing_packets() {
    let policy = Policy::new(true);
    let mut rx = viewer(&policy);
    let t = Instant::now();
    receive(&mut rx, rtp(t, 1, 10));
    receive(&mut rx, rtp(t, 1, 13));
    assert_eq!(rx.poll_timeout(), Some(t + Duration::from_millis(20)));
    assert!(scan(&mut rx, t + Duration::from_millis(19)).is_empty());
    assert_eq!(scan(&mut rx, t + SCAN), [(1, 11), (1, 12)]);
    receive(&mut rx, rtp(t + SCAN, 1, 11));
    receive(&mut rx, rtp(t + SCAN, 1, 15));
    assert!(scan(&mut rx, t + Duration::from_millis(25)).is_empty());
    assert_eq!(scan(&mut rx, t + SCAN * 2), [(1, 14)]);
    assert!(scan(&mut rx, t + SCAN * 3).is_empty());
    assert_eq!(scan(&mut rx, t + SCAN * 4), [(1, 12)]);
    assert_eq!(scan(&mut rx, t + SCAN * 5), [(1, 14)]);
    for n in 6..=100 {
        assert!(scan(&mut rx, t + SCAN * n).is_empty());
    }
    let mut line = String::new();
    policy.report(&mut line);
    assert!(line.contains("reports=4 first=3 retries=2"));
    line.clear();
    policy.report(&mut line);
    assert!(line.contains("reports=0 first=0 retries=0"));
}

#[test]
fn reordering_wraparound_and_rebinding_are_isolated_per_stream() {
    let mut rx = viewer(&Policy::new(true));
    let t = Instant::now();
    rx.bind_remote_stream(&stream(2));
    for ssrc in [1, 2] {
        for seq in [65534, 1, 0] {
            receive(&mut rx, rtp(t, ssrc, seq));
        }
    }
    receive(&mut rx, rtp(t, 1, 65535));
    assert_eq!(scan(&mut rx, t + SCAN), [(2, 65535)]);
    rx.unbind_remote_stream(&stream(2));
    rx.bind_remote_stream(&stream(2));
    for seq in [65534, 1] {
        receive(&mut rx, rtp(t + SCAN, 2, seq));
    }
    assert_eq!(scan(&mut rx, t + SCAN * 2), [(2, 0), (2, 65535)]);
}

#[test]
fn unnegotiated_streams_and_unrelated_writes_pass_through() {
    let mut rx = viewer(&Policy::new(true));
    rx.bind_remote_stream(&StreamInfo {
        ssrc: 2,
        ..Default::default()
    });
    let t = Instant::now();
    for seq in [10, 12] {
        assert_eq!(receive(&mut rx, rtp(t, 2, seq)).header.sequence_number, seq);
    }
    assert!(rx.poll_timeout().is_none());
    let outgoing = rtp(t, 1, 33);
    let packet = outgoing.message.packet.clone();
    rx.handle_write(outgoing).unwrap();
    assert_eq!(rx.poll_write().unwrap().message.packet, packet);
    assert!(scan(&mut rx, t + SCAN).is_empty());
}

#[test]
fn actual_rtc_responder_repairs_a_gap_before_the_assembler_times_out() {
    // Synthetic clock. Delay from NACK to return includes sender queueing.
    for (fast, first_ms, delay_ms, recovered) in [
        (false, 100, 40, true),
        (false, 100, 70, false),
        (true, 20, 70, true),
        (true, 20, 140, false),
    ] {
        let mut rx = viewer(&Policy::new(fast));
        let mut tx = NackResponderBuilder::new().build();
        tx.bind_local_stream(&stream(1));
        let t = Instant::now();
        let mut assembler = FrameAssembler::new();
        let mut frames = vec![];
        for seq in 1..=3 {
            tx.handle_write(rtp(t, 1, seq)).unwrap();
            let msg = tx.poll_write().unwrap();
            if seq == 2 {
                continue;
            }
            let p = receive(&mut rx, msg);
            assembler.push(seq, p.header.timestamp, true, p.payload, t, &mut frames);
        }
        assert_eq!(frames.len(), 1);
        let first = rx.poll_timeout().unwrap();
        assert_eq!(first - t, Duration::from_millis(first_ms));
        rx.handle_timeout(first).unwrap();
        tx.handle_read(rx.poll_write().unwrap()).unwrap();
        let mut retransmission = tx.poll_write().unwrap();
        assert!(retransmission.message.get(&Attribute::Retransmission).is_some());
        let arrival = first + Duration::from_millis(delay_ms);
        retransmission.now = arrival;
        assembler.poll(arrival, &mut frames);
        let p = receive(&mut rx, retransmission);
        assert_eq!(p.header.sequence_number, 2);
        assembler.push(2, p.header.timestamp, true, p.payload, arrival, &mut frames);
        assert_eq!(frames.len() == 3, recovered);
        assert_eq!(assembler.awaiting_keyframe(), !recovered);
        assert!(scan(&mut rx, arrival + SCAN).is_empty());
    }
}

#[test]
fn delayed_timer_does_not_retry_expired_gaps() {
    let mut rx = viewer(&Policy::new(true));
    let t = Instant::now();
    for seq in [10, 12] {
        receive(&mut rx, rtp(t, 1, seq));
    }
    assert_eq!(scan(&mut rx, t + SCAN), [(1, 11)]);
    let late = t + Duration::from_millis(200);
    receive(&mut rx, rtp(late, 1, 14));
    assert_eq!(scan(&mut rx, late), [(1, 13)]);
}

#[test]
fn persistent_burst_loss_keeps_only_the_receive_window() {
    let mut rx = Generator::new(Arc::default());
    rx.bind_remote_stream(&stream(1));
    let mut t = Instant::now();
    receive(&mut rx, rtp(t, 1, 0));
    for i in 1..=300u32 {
        receive(&mut rx, rtp(t, 1, (i * 300) as u16));
        t += SCAN;
        let requested = scan(&mut rx, t);
        assert_eq!(requested.len(), 299);
        assert!(rx.pending.len() <= 512 && rx.previous.len() <= 512);
    }
    rx.unbind_remote_stream(&stream(1));
    assert!(rx.pending.is_empty() && rx.previous.is_empty());
}

#[test]
fn rtc_feedback_chain_keeps_one_generator_and_the_same_pacer() {
    use rtc::interceptor::Gcc;
    use rtc::peer_connection::configuration::interceptor_registry::{
        configure_congestion_control, register_default_interceptors, CongestionFeedback,
    };
    use rtc::peer_connection::configuration::media_engine::MediaEngine;
    use rtc::rtp_transceiver::rtp_sender::RtpCodecKind;
    let mut media = MediaEngine::default();
    media
        .register_codec(lampodesk_core::peer::video_codec(), RtpCodecKind::Video)
        .unwrap();
    let gcc = Gcc::new(6_000_000., 500_000., 30_000_000.);
    let registry =
        configure_congestion_control(Registry::new(), gcc, CongestionFeedback::Twcc, &mut media).unwrap();
    let registry = register_default_interceptors(registry, &mut media).unwrap();
    let before = registry.slots();
    let registry = Policy::new(true).install(registry);
    let after = registry.slots();
    assert_eq!(before.len(), after.len());
    assert_eq!(after.iter().filter(|(s, _)| *s == Slot::NackGenerator).count(), 1);
    assert!(before.iter().any(|(s, _)| *s == Slot::Pacer));
    for slot in before {
        if slot.0 != Slot::NackGenerator {
            assert!(after.contains(&slot));
        }
    }
    let mut rx = registry.build();
    rx.bind_remote_stream(&StreamInfo {
        clock_rate: 90_000,
        ..stream(1)
    });
    let t = Instant::now();
    for seq in [1, 3] {
        receive(&mut rx, rtp(t, 1, seq));
    }
    assert_eq!(scan(&mut rx, t + SCAN), [(1, 2)]);
}

#[test]
fn requested_packets_are_counted_at_the_decrypted_boundary() {
    let policy = Policy::new(true);
    let mut rx = viewer(&policy);
    let t = Instant::now();
    for seq in [1, 4] {
        receive(&mut rx, rtp(t, 1, seq));
    }
    assert_eq!(scan(&mut rx, t + SCAN), [(1, 2), (1, 3)]);
    receive(&mut rx, rtp(t + SCAN, 1, 2));
    assert_eq!(scan(&mut rx, t + SCAN + RETRY), [(1, 3)]);
    receive(&mut rx, rtp(t + SCAN + RETRY, 1, 3));
    let mut text = String::new();
    policy.report(&mut text);
    assert!(text.contains("post_srtp=4 after_request=1 after_retry=1"));
    text.clear();
    policy.report(&mut text);
    assert!(text.contains("post_srtp=0 after_request=0 after_retry=0"));
}

#[test]
fn srtp_accepts_delayed_media_once_inside_the_receive_window() {
    use lampodesk_core::peer::SRTP_WINDOW;
    use rtc::shared::marshal::Marshal;
    use rtc::srtp::{context::Context, option::srtp_replay_protection, protection_profile::ProtectionProfile};

    let provider = rtc::crypto::default_provider().unwrap();
    for profile in [ProtectionProfile::AeadAes128Gcm, ProtectionProfile::Aes128CmHmacSha1_80] {
        for distance in [63u16, 64, 96, 98, 189, 511, 512] {
            let context = || Context::new(
                &vec![1; profile.key_len()],
                &vec![2; profile.salt_len()],
                profile,
                Some(srtp_replay_protection(SRTP_WINDOW)),
                None,
                provider.crypto(),
            ).unwrap();
            let (mut sender, mut receiver) = (context(), context());
            let mut delayed = None;
            let now = Instant::now();
            // Cross the 16-bit rollover with a single missing sequence.
            for i in 0..=distance + 1 {
                let Packet::Rtp(p) = rtp(now, 1, 65520u16.wrapping_add(i)).message.packet else { unreachable!() };
                let protected = sender.encrypt_rtp(&p.marshal().unwrap()).unwrap();
                if i == 1 {
                    delayed = Some(protected);
                } else {
                    receiver.decrypt_rtp(&protected).unwrap();
                }
            }
            let delayed = delayed.unwrap();
            let accepted = receiver.decrypt_rtp(&delayed).is_ok();
            assert_eq!(accepted, distance < 512, "distance {distance}");
            assert!(matches!(receiver.decrypt_rtp(&delayed), Err(Error::SrtpSsrcDuplicated(..))));
        }
    }
}
