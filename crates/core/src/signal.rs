//! Client side of the signaling WebSocket.

use std::time::Duration;

use anyhow::{Context, Result};
use lampodesk_proto::SignalMsg;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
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

pub async fn connect(url: &str) -> Result<SignalConn> {
    // rustls needs a process-wide crypto provider before the first TLS handshake. Installing it
    // twice is an error we can ignore.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let limits = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_MESSAGE_BYTES));
    let (ws, _) = tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async_with_config(url, Some(limits), false))
        .await
        .with_context(|| format!("timed out connecting to {url}"))?
        .with_context(|| format!("connecting to {url}"))?;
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
