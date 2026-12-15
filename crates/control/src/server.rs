//! The agent's side of one control connection.

use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc};

use crate::wire::*;

/// Lines waiting to be written to one controller. A controller that stops reading is dropped
/// rather than allowed to pile up events in the agent's memory.
const OUTGOING_QUEUE: usize = 256;

/// Who is on the other end of a control connection. The transport has already made sure it is
/// this user; this is what else is known about it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Peer {
    /// The client runs with administrator rights. On Windows: its token's integrity level is
    /// high or above, as it is for an app started with "Run as administrator". Always false on
    /// other systems.
    pub elevated: bool,
    /// The Windows session the client runs in: the one of a user's sign-in, which fast user
    /// switching and Remote Desktop keep apart from the one at the screen. As Windows saw it when
    /// the client connected. `None` on other systems, or when Windows could not say.
    pub session: Option<u32>,
}

/// Private, single-connection signaling channel. Never publish it to subscribers.
pub struct ViewerChannel {
    pub setup: Value,
    pub to_agent: mpsc::Sender<String>,
    pub from_agent: mpsc::Receiver<String>,
}

/// What the agent does with requests. `hello` and `subscribe` are handled by the connection.
#[async_trait::async_trait]
pub trait Handler: Send + Sync + 'static {
    fn hello(&self) -> HelloReply;
    /// Whether `peer` may make `request` at all, asked before [`Handler::handle`]. Everything is
    /// allowed unless the agent says otherwise.
    fn admit(&self, _request: &Request, _peer: Peer) -> Result<(), ControlError> {
        Ok(())
    }
    async fn handle(&self, request: Request) -> Result<Value, ControlError>;
    async fn open_viewer(&self) -> Result<ViewerChannel, ControlError> {
        Err(ControlError::new(ControlError::UNSUPPORTED, "viewer signaling requires the Windows service"))
    }
    fn events(&self) -> broadcast::Receiver<Event>;
}

pub(crate) async fn read_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    let read = (&mut *reader).take(MAX_LINE_BYTES as u64 + 1).read_until(b'\n', &mut buf).await?;
    if read == 0 {
        return Ok(None);
    }
    if buf.len() > MAX_LINE_BYTES {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "line too long"));
    }
    String::from_utf8(buf).map(Some).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "not UTF-8"))
}

/// Serves one controller until it disconnects or breaks the protocol.
pub async fn serve_connection<S>(stream: S, handler: Arc<dyn Handler>, peer: Peer)
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (read, mut write) = tokio::io::split(stream);
    let mut reader = BufReader::new(read);
    let (out, mut outgoing) = mpsc::channel::<String>(OUTGOING_QUEUE);

    let writer = tokio::spawn(async move {
        while let Some(line) = outgoing.recv().await {
            if write.write_all(line.as_bytes()).await.is_err() || write.write_all(b"\n").await.is_err() {
                break;
            }
        }
        let _ = write.shutdown().await;
    });

    let mut greeted = false;
    let mut forwarder: Option<tokio::task::JoinHandle<()>> = None;
    loop {
        let line = match read_line(&mut reader).await {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(e) => {
                let error = ControlError::new(ControlError::BAD_REQUEST, e.to_string());
                let _ = out.send(encode_response(0, &Err(error))).await;
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let (id, request) = match decode_request(&line) {
            Ok(decoded) => decoded,
            Err(error) => {
                let _ = out.send(encode_response(0, &Err(error))).await;
                continue;
            }
        };
        let result = match request {
            Err(error) => Err(error),
            Ok(Request::Hello { protocol }) if protocol == PROTOCOL => {
                greeted = true;
                Ok(serde_json::to_value(handler.hello()).expect("hello serialises"))
            }
            Ok(Request::Hello { protocol }) => {
                let error = ControlError::new(
                    ControlError::UNSUPPORTED_PROTOCOL,
                    format!("this agent speaks control protocol {PROTOCOL}, not {protocol}"),
                );
                let _ = out.send(encode_response(id, &Err(error))).await;
                break;
            }
            Ok(_) if !greeted => Err(ControlError::new(ControlError::BAD_REQUEST, "the first request must be hello")),
            Ok(Request::OpenViewer) if forwarder.is_some() => {
                Err(ControlError::new(ControlError::BAD_REQUEST, "use a dedicated viewer connection"))
            }
            Ok(Request::OpenViewer) => {
                let opened = match handler.admit(&Request::OpenViewer, peer) {
                    Ok(()) => handler.open_viewer().await,
                    Err(e) => Err(e),
                };
                let mut bridge = match opened {
                    Ok(bridge) => bridge,
                    Err(e) => {
                        let _ = out.send(encode_response(id, &Err(e))).await;
                        break;
                    }
                };
                let response = encode_response(id, &Ok(bridge.setup));
                if response.len() >= MAX_LINE_BYTES || out.send(response).await.is_err() {
                    break;
                }
                // A line read must not be cancelled and resumed halfway through a message.
                let upload = async {
                    while let Ok(Some(line)) = read_line(&mut reader).await {
                        if bridge.to_agent.send(line).await.is_err() { break; }
                    }
                };
                let download = async {
                    while let Some(line) = bridge.from_agent.recv().await {
                        if line.len() >= MAX_LINE_BYTES || out.send(line).await.is_err() { break; }
                    }
                };
                tokio::select! { _ = upload => {}, _ = download => {}, _ = out.closed() => {} }
                break;
            }
            Ok(Request::Subscribe) => {
                if forwarder.is_none() {
                    let mut events = handler.events();
                    let out = out.clone();
                    forwarder = Some(tokio::spawn(async move {
                        loop {
                            match events.recv().await {
                                Ok(event) => {
                                    if out.try_send(encode_event(&event)).is_err() {
                                        break;
                                    }
                                }
                                // Missed events are not replayed; `status` is the way to catch up.
                                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(broadcast::error::RecvError::Closed) => break,
                            }
                        }
                    }));
                }
                Ok(json!({}))
            }
            Ok(request) => match handler.admit(&request, peer) {
                Ok(()) => handler.handle(request).await,
                Err(refused) => Err(refused),
            },
        };
        if out.send(encode_response(id, &result)).await.is_err() {
            break;
        }
    }

    if let Some(forwarder) = forwarder {
        forwarder.abort();
    }
    drop(out);
    let _ = writer.await;
}
