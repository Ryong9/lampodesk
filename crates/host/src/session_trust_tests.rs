//! Two real WebRTC peers; only signaling is in memory. The host never captures the desktop.
use super::*;
use lampodesk_core::{
    auth::{SessionBinding, ViewerAuth},
    device,
};
use lampodesk_trust::{read, HostDevices};
use std::path::Path;
use webrtc::peer_connection::PeerConnection;

struct Viewer {
    candidates: mpsc::UnboundedSender<RTCIceCandidateInit>,
    channels: mpsc::UnboundedSender<Arc<dyn DataChannel>>,
}
#[async_trait::async_trait]
impl PeerConnectionEventHandler for Viewer {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        if let Ok(candidate) = event.candidate.to_json() {
            let _ = self.candidates.send(candidate);
        }
    }
    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        if dc.label().await.ok().as_deref() == Some(channel::CONTROL) {
            let _ = self.channels.send(dc);
        }
    }
}

async fn next_body(dc: &Arc<dyn DataChannel>) -> Body {
    loop {
        match dc.poll().await.expect("open channel") {
            DataChannelEvent::OnMessage(m) => {
                return Envelope::decode_bytes(&m.data).unwrap().body.unwrap()
            }
            DataChannelEvent::OnClose => panic!("closed before the expected reply"),
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Case {
    Legacy,
    Timeout,
    Decline,
    Permissive,
    Allow,
    Trust,
    Known,
    WrongPassword,
}

async fn attempt(path: &Path, viewer_file: &Path, case: Case) {
    let password = "only a test fixture";
    let mut config = Config::load(path).unwrap();
    config.ice_servers.clear();
    config.host.password = password.into();
    config.host.require_consent = case != Case::Permissive;
    config.host.allow_input = false;
    config.host.allow_file_transfer = false;
    config.host.allow_clipboard = false;
    let (reports, mut events) = mpsc::unbounded_channel();
    let (_stop, stopping) = watch::channel(false);
    let host = Arc::new(Shared {
        config,
        guard: AuthGuard::new(),
        active: Default::default(),
        display: 0,
        stopping,
        sessions: Default::default(),
        consents: Default::default(),
        update_notices: Default::default(),
        skip_capture: true,
        events: Events(Mutex::new(Some(Box::new(move |e| {
            let _ = reports.send(e);
        })))),
    });
    let (host_tx, mut from_host) = mpsc::unbounded_channel();
    let (to_host, host_rx) = mpsc::unbounded_channel();
    let host_job = tokio::spawn(run("session".into(), host.clone(), host_tx, host_rx));
    let (candidates, mut ice) = mpsc::unbounded_channel();
    let (channels, mut control) = mpsc::unbounded_channel();
    let viewer: Arc<dyn PeerConnection> = peer::build_peer(
        &[],
        false,
        Arc::new(Viewer {
            candidates,
            channels,
        }),
        Bitrates::default(),
    )
    .await
    .unwrap()
    .pc;
    let mut queued = Vec::new();
    let offer = loop {
        match from_host.recv().await.unwrap() {
            SignalMsg::Sdp { sdp, .. } => break sdp,
            SignalMsg::Ice {
                candidate,
                sdp_mid,
                sdp_mline_index,
                ..
            } => queued.push(RTCIceCandidateInit {
                candidate,
                sdp_mid,
                sdp_mline_index,
                ..Default::default()
            }),
            _ => {}
        }
    };
    viewer
        .set_remote_description(RTCSessionDescription::offer(offer.clone()).unwrap())
        .await
        .unwrap();
    for candidate in queued {
        viewer.add_ice_candidate(candidate).await.unwrap();
    }
    let answer = viewer.create_answer(None).await.unwrap();
    viewer.set_local_description(answer).await.unwrap();
    let answer = viewer.local_description().await.unwrap().sdp.clone();
    let transcript = Transcript::from_sdp(&offer, &answer).unwrap();
    to_host
        .send(SignalMsg::Sdp {
            session: "session".into(),
            kind: SdpKind::Answer,
            sdp: answer,
        })
        .unwrap();
    let relay = tokio::spawn({
        let viewer = viewer.clone();
        let to_host = to_host.clone();
        async move {
            loop {
                tokio::select! {
                    Some(c) = ice.recv() => { let _ = to_host.send(SignalMsg::Ice { session: "session".into(), candidate: c.candidate, sdp_mid: c.sdp_mid, sdp_mline_index: c.sdp_mline_index }); }
                    Some(msg) = from_host.recv() => if let SignalMsg::Ice { candidate, sdp_mid, sdp_mline_index, .. } = msg {
                        let _ = viewer.add_ice_candidate(RTCIceCandidateInit { candidate, sdp_mid, sdp_mline_index, ..Default::default() }).await;
                    },
                    else => break,
                }
            }
        }
    });
    let dc = control.recv().await.unwrap();
    loop {
        if matches!(dc.poll().await.unwrap(), DataChannelEvent::OnOpen) {
            break;
        }
    }
    let key = device::load_key(viewer_file).unwrap();
    let (viewer_auth, spake) = ViewerAuth::start(if case == Case::WrongPassword {
        "another test password"
    } else {
        password
    });
    peer::send(
        &dc,
        Body::AuthHello(proto::AuthHello {
            protocol: if case == Case::Legacy { 1 } else { 2 },
            spake,
        }),
    )
    .await
    .unwrap();
    if case == Case::Legacy {
        assert!(
            matches!(next_body(&dc).await, Body::AuthFail(f) if f.reason == proto::UPDATE_REQUIRED)
        );
        assert!(matches!(
            events.recv().await,
            Some(HostEvent::UpdateRequired { .. })
        ));
    } else {
        let Body::AuthChallenge(c) = next_body(&dc).await else {
            panic!("expected challenge")
        };
        let proof = viewer_auth.finish(&c.spake, &c.confirm, &transcript);
        if case == Case::WrongPassword {
            assert!(proof.is_err());
        } else {
            let proof: SessionBinding = proof.unwrap();
            let description = proof
                .sign(Role::Viewer, &key, "Fixture viewer".into(), "test".into())
                .unwrap();
            peer::send(
                &dc,
                Body::AuthFinish(proto::AuthFinish {
                    confirm: proof.confirmation().to_owned(),
                    device: Some(description),
                }),
            )
            .await
            .unwrap();
            if !matches!(case, Case::Known | Case::Permissive) {
                let Body::AuthPending(p) = next_body(&dc).await else {
                    panic!("unknown device should wait")
                };
                assert_eq!(p.timeout_secs, 30);
                assert_eq!(
                    proof.verify(Role::Host, p.device.as_ref()).unwrap().key,
                    device::public_key(path).unwrap()
                );
                let Some(HostEvent::ConsentRequested {
                    session,
                    device: Some(d),
                    ..
                }) = events.recv().await
                else {
                    panic!("missing consent request")
                };
                assert_eq!(d.key, key.public());
                assert!(!host.consents.answer(&session, true, Some("a stale device")));
                if case != Case::Timeout {
                    assert!(host.consents.answer(
                        &session,
                        case != Case::Decline,
                        (case == Case::Trust).then_some(d.key.as_str())
                    ));
                }
            }
            if matches!(case, Case::Decline | Case::Timeout) {
                assert!(matches!(next_body(&dc).await, Body::AuthFail(_)));
            } else {
                let Body::AuthOk(ok) = next_body(&dc).await else {
                    panic!("expected admitted")
                };
                assert_eq!(
                    proof.verify(Role::Host, ok.device.as_ref()).unwrap().key,
                    device::public_key(path).unwrap()
                );
                loop {
                    if let HostEvent::SessionStarted {
                        device: Some(d), ..
                    } = events.recv().await.unwrap()
                    {
                        assert_eq!(d.key, key.public());
                        break;
                    }
                }
            }
        }
    }
    let _ = to_host.send(SignalMsg::Bye {
        session: "session".into(),
    });
    let _ = host_job.await.unwrap();
    relay.abort();
    let _ = viewer.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "uses local UDP sockets for two real WebRTC peers"]
async fn trusted_devices_over_webrtc() {
    let dir = std::env::temp_dir().join(format!("ldk-v2-peers-{:016x}", rand::random::<u64>()));
    let profile = dir.join("host.toml");
    let viewer = dir.join("viewer.toml");
    for (case, count, trusted) in [
        (Case::Legacy, 0, false),
        (Case::Decline, 0, false),
        (Case::Timeout, 0, false),
        (Case::Permissive, 1, false),
        (Case::Allow, 2, false),
        (Case::Trust, 3, true),
        (Case::Known, 4, true),
        (Case::WrongPassword, 4, true),
    ] {
        tokio::time::timeout(Duration::from_secs(45), attempt(&profile, &viewer, case))
            .await
            .unwrap();
        let list: HostDevices = read(&profile).unwrap();
        assert_eq!(list.entries.first().map_or(0, |e| e.connections), count);
        assert_eq!(list.trusts(&device::public_key(&viewer).unwrap()), trusted);
    }
    std::fs::remove_dir_all(dir).unwrap();
}
