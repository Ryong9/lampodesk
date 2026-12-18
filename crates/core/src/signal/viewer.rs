//! One authenticated signaling connection per console viewer. The service retains the
//! enrollment and the device key. Media and peer authentication stay in the user process.
use super::SignalConn;
use crate::config::{valid_device_id, Config, IceServer};
use crate::peer::MAX_REMOTE_CANDIDATES;
use lampodesk_proto::{SdpKind, SignalMsg};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::sync::mpsc;

/// Only the network settings the local WebRTC peer needs. Never serialize Config here.
#[derive(Serialize, Deserialize)]
pub struct ViewerRoute {
    pub signal_url: String,
    pub ice_servers: Vec<IceServer>,
    pub ice_relay_only: bool,
}

impl ViewerRoute {
    pub fn from_config(config: &Config) -> Self {
        Self {
            signal_url: config.signal_url.clone(),
            ice_servers: config.ice_servers.clone(),
            ice_relay_only: config.ice_relay_only,
        }
    }
}

#[derive(Default)]
struct Exchange {
    requested: bool,
    session: Option<String>,
    offered: bool,
    answered: bool,
    candidates: usize,
}

impl Exchange {
    fn outgoing(&mut self, msg: &SignalMsg) -> bool {
        match msg {
            SignalMsg::Connect { device_id } if !self.requested && valid_device_id(device_id) => {
                self.requested = true;
                true
            }
            SignalMsg::Sdp {
                session,
                kind: SdpKind::Answer,
                ..
            } if self.offered && !self.answered && self.session.as_ref() == Some(session) => {
                self.answered = true;
                true
            }
            SignalMsg::Ice { session, .. } if self.session.as_ref() == Some(session) => {
                self.candidates += 1;
                self.candidates <= MAX_REMOTE_CANDIDATES
            }
            SignalMsg::Bye { session } => self.session.as_ref() == Some(session),
            _ => false,
        }
    }

    fn incoming(&mut self, msg: &SignalMsg) -> bool {
        match msg {
            SignalMsg::Accepted { session } if self.requested && self.session.is_none() => {
                self.session = Some(session.clone());
                true
            }
            SignalMsg::Sdp {
                session,
                kind: SdpKind::Offer,
                ..
            } if !self.offered && self.session.as_ref() == Some(session) => {
                self.offered = true;
                true
            }
            SignalMsg::Ice { session, .. } | SignalMsg::Bye { session } => self.session.as_ref() == Some(session),
            SignalMsg::Error { .. } => true,
            _ => false,
        }
    }
}

/// Only setup traffic for one viewer is admitted. In particular a local client cannot
/// register a host or address a session belonging to another connection.
pub async fn relay(mut server: SignalConn, mut input: mpsc::Receiver<String>, output: mpsc::Sender<String>) {
    let mut exchange = Exchange::default();
    let deadline = tokio::time::sleep(Duration::from_secs(30));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline, if !exchange.answered => break,
            _ = output.closed() => break,
            line = input.recv() => {
                let Some(line) = line else { break };
                let Ok(msg) = SignalMsg::from_json(&line) else { break };
                if !exchange.outgoing(&msg) { break; }
                let ended = matches!(msg, SignalMsg::Bye { .. });
                if server.tx.send(msg).is_err() || ended { break; }
            }
            msg = server.rx.recv() => {
                let Some(msg) = msg else { break };
                if !exchange.incoming(&msg) || output.try_send(msg.to_json()).is_err() { break; }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn viewer_introduction_offer_answer_and_hangup_are_forwarded_once() {
        let (to_agent, input) = mpsc::channel(8);
        let (output, mut to_viewer) = mpsc::channel(8);
        let (tx, mut to_server) = mpsc::unbounded_channel();
        let (from_server, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(relay(SignalConn { tx, rx }, input, output));
        let connect = SignalMsg::Connect {
            device_id: "123456789".into(),
        };
        to_agent.send(connect.to_json()).await.unwrap();
        assert_eq!(to_server.recv().await, Some(connect));
        for msg in [
            SignalMsg::Accepted { session: "s".into() },
            SignalMsg::Sdp {
                session: "s".into(),
                kind: SdpKind::Offer,
                sdp: "offer".into(),
            },
        ] {
            from_server.send(msg.clone()).unwrap();
            assert_eq!(to_viewer.recv().await, Some(msg.to_json()));
        }
        for msg in [
            SignalMsg::Sdp {
                session: "s".into(),
                kind: SdpKind::Answer,
                sdp: "answer".into(),
            },
            SignalMsg::Ice {
                session: "s".into(),
                candidate: "ice".into(),
                sdp_mid: None,
                sdp_mline_index: None,
            },
            SignalMsg::Bye { session: "s".into() },
        ] {
            to_agent.send(msg.to_json()).await.unwrap();
            assert_eq!(to_server.recv().await, Some(msg));
        }
        task.await.unwrap();
        assert!(to_viewer.recv().await.is_none());
    }

    #[test]
    fn service_route_excludes_machine_secrets() {
        let mut config = Config::default();
        config.signal_url = "wss://signal.example".into();
        config.signal_key = "test-key".into();
        config.signal_key_url = config.signal_url.clone();
        config.device_secret = "test-device".into();
        config.ice_relay_only = true;
        let value = serde_json::to_value(ViewerRoute::from_config(&config)).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 3);
        assert_eq!(value["signal_url"], config.signal_url);
        assert!(value["ice_relay_only"].as_bool().unwrap());
        assert!(value["ice_servers"].is_array());
    }

    #[test]
    fn viewer_cannot_register_a_host_or_use_another_session() {
        let mut state = Exchange::default();
        let connect = SignalMsg::Connect {
            device_id: "123456789".into(),
        };
        assert!(!state.outgoing(&SignalMsg::Register {
            device_id: "123456789".into(),
            token: String::new(),
            reassign: false
        }));
        assert!(state.outgoing(&connect));
        assert!(!state.outgoing(&connect));
        assert!(state.incoming(&SignalMsg::Accepted { session: "s".into() }));
        assert!(!state.outgoing(&SignalMsg::Bye {
            session: "other".into()
        }));
        let sdp = |kind| SignalMsg::Sdp {
            session: "s".into(),
            kind,
            sdp: String::new(),
        };
        assert!(!state.outgoing(&sdp(SdpKind::Answer)));
        assert!(state.incoming(&sdp(SdpKind::Offer)));
        assert!(!state.outgoing(&sdp(SdpKind::Offer)));
        assert!(state.outgoing(&sdp(SdpKind::Answer)));
        assert!(!state.outgoing(&sdp(SdpKind::Answer)));
        assert!(state.outgoing(&SignalMsg::Bye { session: "s".into() }));
    }
}
