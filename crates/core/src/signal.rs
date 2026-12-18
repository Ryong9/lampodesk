//! Client side of the signaling WebSocket.

#[cfg(windows)]
pub mod viewer;

use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use anyhow::{Context, Result};
use lampodesk_enroll::{key_header_value, refusal, DEVICE_HEADER, KEY_HEADER, REFUSAL_HEADER};
use lampodesk_proto::SignalMsg;
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderValue, Uri};
use tokio_tungstenite::tungstenite::Message;

/// Keep-alive interval. Comfortably inside the server's idle timeout and short enough to keep
/// NAT/proxy mappings for the WebSocket alive.
const PING_INTERVAL: Duration = Duration::from_secs(25);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the server may say nothing before the connection is taken for dead. It answers
/// every ping, so a live one is heard from at least every [`PING_INTERVAL`]; a connection cut
/// without a word (sleep, a network change) would otherwise look alive until TCP gives up,
/// minutes later, with the host shown as online and nobody able to reach it.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(70);
/// The largest message taken from the signaling server. It never sends more than it accepts
/// itself (64 KiB); the library would otherwise allow 64 MiB each.
const MAX_MESSAGE_BYTES: usize = 256 * 1024;

/// A live signaling connection. Dropping it closes the socket. `rx` yields `None` once the
/// connection is gone, which is the cue to reconnect.
pub struct SignalConn {
    pub tx: mpsc::UnboundedSender<SignalMsg>,
    pub rx: mpsc::UnboundedReceiver<SignalMsg>,
}

/// What an app shows a signaling server that keeps keys.
#[derive(Clone)]
pub struct Access {
    pub key: String,
    /// This device's own secret, which is what a key that belongs to one device is tied to.
    pub device: String,
}

/// The server answered, and will not serve this app. Trying again changes nothing: the reason
/// is for a person.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// What to tell a person about a refusal, from the reason the server gave. `None` when the
/// answer is not one of this server's refusals: a proxy in front of it, or something else
/// altogether, saying no in its own words. That may pass, and is tried again like any failure.
fn refusal_text(reason: &str) -> Option<&'static str> {
    Some(match reason.trim() {
        refusal::KEY_REQUIRED => "this server only serves apps that have its connection code. Ask its administrator for one and enter it",
        refusal::KEY_INVALID => "this server does not accept this app's key: it was revoked, or the connection code is for another server. Ask the administrator for a new code",
        refusal::OTHER_DEVICE => "this app's key belongs to another device. Each device needs a connection code of its own: ask the administrator for one",
        refusal::ORIGIN => "the server refuses connections made from web pages",
        _ => return None,
    })
}

/// An installation can give one TLS server an alternate private IP on its home LAN.
fn lan_route(uri: &Uri, setting: &str) -> Option<SocketAddrV4> {
    let (authority, address) = setting.split_once('=')?;
    let ip: Ipv4Addr = address.parse().ok()?;
    if uri.scheme_str() == Some("wss") && uri.authority()?.as_str().eq_ignore_ascii_case(authority) && ip.is_private() {
        Some(SocketAddrV4::new(ip, uri.port_u16().unwrap_or(443)))
    } else {
        None
    }
}

/// Share one destination between the viewer, the host and the macOS recovery probe.
pub fn configured_lan_route(config: &crate::config::Config) -> Option<SocketAddrV4> {
    route_for(config, std::env::var("LAMPODESK_SIGNAL_LAN_ROUTE").ok().as_deref())
}

fn route_for(config: &crate::config::Config, fallback: Option<&str>) -> Option<SocketAddrV4> {
    let uri = config.signal_url.parse::<Uri>().ok()?;
    if config.enrolled() && uri.scheme_str() == Some("wss") && uri.authority().is_some() {
        if let Some(ip) = config.signal_lan_ip.filter(Ipv4Addr::is_private) {
            return Some(SocketAddrV4::new(ip, uri.port_u16().unwrap_or(443)));
        }
    }
    lan_route(&uri, fallback?)
}

pub async fn connect(config: &crate::config::Config) -> Result<SignalConn> {
    use lampodesk_enroll::proof;
    let url = config.signal_url.as_str();
    let access = config.signal_access();
    // rustls needs a process-wide crypto provider before the first TLS handshake. Installing it
    // twice is an error we can ignore.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let limits = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_MESSAGE_BYTES));
    let mut request = url.into_client_request().with_context(|| format!("{url} is not a signaling server's address"))?;
    let uri = request.uri();
    let local_test = uri.scheme_str() == Some("ws") && uri.host().is_some_and(|h| {
        h.eq_ignore_ascii_case("localhost") || h.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
    });
    anyhow::ensure!(uri.scheme_str() == Some("wss") || local_test, "use WSS outside loopback");
    // Open the local keystore before starting the network handshake. The OS may need to unlock it.
    let signing_key = if access.is_some() {
        let profile = config.profile_path.clone().unwrap_or_else(crate::config::Config::default_path);
        Some(tokio::task::spawn_blocking(move || crate::device::load_key(&profile)).await??)
    } else { None };
    if let Some(access) = &access {
        // In the request's headers and not in its address: an address is what proxies log.
        let header = |value: &str| HeaderValue::from_str(value).ok().context("this app's key cannot be sent as it is; enter the connection code again");
        request.headers_mut().insert(KEY_HEADER, header(&key_header_value(&access.key))?);
        request.headers_mut().insert(DEVICE_HEADER, header(&access.device)?);
    }
    let route = configured_lan_route(config);
    let connect_to_server = async {
        if let Some(route) = route {
            // Only the TCP destination changes. The original request supplies the TLS name
            // and Host header, and the ordinary verifier runs before sending device credentials.
            let local = async {
                let socket = TcpStream::connect(route).await?;
                tokio_tungstenite::client_async_tls_with_config(request.clone(), socket, Some(limits), None).await
            };
            match tokio::time::timeout(Duration::from_secs(1), local).await {
                Ok(result @ (Ok(_) | Err(tokio_tungstenite::tungstenite::Error::Http(_)))) => return result,
                _ => {} // Away from home, use the ordinary DNS route.
            }
        }
        tokio_tungstenite::connect_async_with_config(request, Some(limits), false).await
    };
    let connected = tokio::time::timeout(CONNECT_TIMEOUT, connect_to_server)
        .await
        .with_context(|| format!("timed out connecting to {url}"))?;
    let (mut ws, response) = match connected {
        Ok(connected) => connected,
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            let status = response.status().as_u16();
            // The header first: behind a proxy the body may not have come with the status.
            let from_header = response.headers().get(REFUSAL_HEADER).and_then(|value| value.to_str().ok());
            let from_body = response.body().as_deref().map(String::from_utf8_lossy).unwrap_or_default();
            match refusal_text(from_header.unwrap_or(&from_body)) {
                Some(text) => return Err(Refused(text.to_string()).into()),
                None => anyhow::bail!("connecting to {url}: the server answered {status}"),
            }
        }
        Err(e) => return Err(e).with_context(|| format!("connecting to {url}")),
    };
    let challenge = response.headers().get(proof::HEADER).and_then(|h| h.to_str().ok())
        .context("signaling server does not support device authentication; update the server")?;
    if challenge == proof::LOCAL_TEST {
        anyhow::ensure!(access.is_none() && local_test,
            "refusing a signaling server without device authentication");
    } else {
        let key = signing_key.context("enter a connection code for this signaling server")?;
        let signed = key.prove(url, challenge)?;
        tokio::time::timeout(CONNECT_TIMEOUT, async {
            ws.send(Message::text(signed)).await?;
            match ws.next().await.transpose()? {
                Some(Message::Text(answer)) if answer.as_str() == proof::ACCEPTED => Ok(()),
                Some(Message::Text(answer)) if answer.as_str() == proof::REFUSED =>
                    Err(Refused("this device is not authorized by the signaling server".into()).into()),
                _ => anyhow::bail!("signaling server refused device proof; check the device key"),
            }
        }).await.context("signaling device authentication timed out")??;
    }
    let (mut sink, mut source) = ws.split();

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<SignalMsg>();
    let (in_tx, in_rx) = mpsc::unbounded_channel::<SignalMsg>();

    // Writer: application messages plus keep-alive pings. Ends when the application drops `tx`
    // or the socket fails; either way it closes the socket, which ends the reader too.
    tokio::spawn(async move {
        let mut ping = tokio::time::interval(PING_INTERVAL);
        ping.tick().await; // the first tick is immediate
        loop {
            let msg = tokio::select! {
                m = out_rx.recv() => match m {
                    Some(m) => m,
                    None => break,
                },
                _ = ping.tick() => SignalMsg::Ping,
            };
            if sink.send(Message::text(msg.to_json())).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });

    // Reader: ends when the socket closes or the application drops `rx`.
    tokio::spawn(async move {
        loop {
            let frame = match tokio::time::timeout(SILENCE_TIMEOUT, source.next()).await {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(_) => {
                    log::warn!("nothing from the signaling server for {} s; taking the connection for lost", SILENCE_TIMEOUT.as_secs());
                    break;
                }
            };
            let text = match frame {
                Ok(Message::Text(t)) => t,
                Ok(Message::Close(_)) | Err(_) => break,
                Ok(_) => continue,
            };
            match SignalMsg::from_json(text.as_str()) {
                Ok(SignalMsg::Pong) => {}
                Ok(msg) => {
                    if in_tx.send(msg).is_err() {
                        break;
                    }
                }
                Err(e) => log::warn!("ignoring malformed signaling message: {e}"),
            }
        }
    });

    Ok(SignalConn { tx: out_tx, rx: in_rx })
}

#[cfg(test)]
mod lan_route_tests {
    use super::*;

    #[test]
    fn saved_route_survives_reload_and_is_bound_to_one_enrollment() {
        use crate::config::Config;
        use lampodesk_enroll::{new_secret, ConnectionCode};
        let mut config = Config::default();
        let code = |url: &str| ConnectionCode {
            signal_url: url.into(), key: new_secret(), relay: None,
        }.encode();
        let url = "wss://signal.example:9443/ws";
        config.enroll(&code(url)).unwrap();
        config.signal_lan_ip = Some(Ipv4Addr::new(192, 168, 1, 5));
        let mut saved: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
        let route = |c: &Config| route_for(c, None);
        let fallback = Some("signal.example:9443=10.0.0.7");
        assert_eq!(route_for(&saved, fallback), route(&saved));
        assert_eq!(route(&saved).unwrap().to_string(), "192.168.1.5:9443");
        let mut cleared = saved.clone();
        cleared.signal_lan_ip = None;
        assert_eq!(route_for(&cleared, fallback).unwrap().to_string(), "10.0.0.7:9443");
        assert!(route(&cleared).is_none());
        cleared.signal_url = "ws://127.0.0.1".into();
        cleared.signal_key_url = cleared.signal_url.clone();
        cleared.signal_lan_ip = saved.signal_lan_ip;
        assert!(route(&cleared).is_none());
        saved.signal_url = "wss://another.example".into();
        assert!(route(&saved).is_none());
        saved.enroll(&code(url)).unwrap();
        assert_eq!(route(&saved), route(&config));
        for ip in ["127.0.0.1", "203.0.113.5", "169.254.1.2"] {
            saved.signal_lan_ip = Some(ip.parse().unwrap());
            assert!(route(&saved).is_none());
        }
        saved.enroll(&code("wss://another.example")).unwrap();
        assert!(saved.signal_lan_ip.is_none());
    }

    #[test]
    fn private_route_is_scoped_to_exact_tls_authority_and_keeps_port() {
        let route = |url: &str, mapping| lan_route(&url.parse().unwrap(), mapping);
        let mapping = "signal.example=192.168.1.5";
        assert_eq!(route("wss://signal.example/path", mapping).unwrap().port(), 443);
        assert_eq!(route("wss://signal.example:9443", "signal.example:9443=10.0.0.5").unwrap().port(), 9443);
        for url in ["ws://signal.example", "wss://signal.example:9443", "wss://signal.example.other"] {
            assert!(route(url, mapping).is_none());
        }
        assert!(route("wss://signal.example", "signal.example=203.0.113.5").is_none());
    }
}
