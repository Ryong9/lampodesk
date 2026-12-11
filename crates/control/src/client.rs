//! The controller's side of a control connection.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::server::read_line;
use crate::wire::*;

/// How long the agent has to answer one request. Everything it is asked is answered from
/// memory or after one small file write; an agent that takes longer is stuck, and a caller that
/// waited on it for ever would show its last answer as the state of things for ever.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The requests that wait for their replies.
#[derive(Default)]
struct Waiting {
    waiters: HashMap<u64, oneshot::Sender<Result<Value, ControlError>>>,
    /// Set when the connection has ended. A request made after that would wait for a reply
    /// that nobody is there to read.
    closed: bool,
}

type Pending = Arc<Mutex<Waiting>>;

/// A connection to the agent, past the `hello` exchange.
pub struct Client {
    out: mpsc::UnboundedSender<String>,
    pending: Pending,
    next_id: AtomicU64,
    events: Mutex<Option<mpsc::UnboundedReceiver<Event>>>,
    /// What the agent said about itself.
    pub agent: HelloReply,
}

impl Client {
    /// Takes over a connected stream and greets the agent.
    pub async fn over<S>(stream: S) -> Result<Self>
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (read, mut write) = tokio::io::split(stream);
        let (out, mut outgoing) = mpsc::unbounded_channel::<String>();
        let (events_tx, events_rx) = mpsc::unbounded_channel::<Event>();
        let pending: Pending = Arc::default();

        tokio::spawn(async move {
            while let Some(line) = outgoing.recv().await {
                if write.write_all(line.as_bytes()).await.is_err() || write.write_all(b"\n").await.is_err() {
                    break;
                }
            }
            let _ = write.shutdown().await;
        });

        let reader_pending = pending.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(read);
            while let Ok(Some(line)) = read_line(&mut reader).await {
                match decode_server_line(&line) {
                    ServerLine::Response { id, result } => {
                        if let Some(waiter) = reader_pending.lock().unwrap().waiters.remove(&id) {
                            let _ = waiter.send(result);
                        }
                    }
                    ServerLine::Event(event) => {
                        let _ = events_tx.send(event);
                    }
                    ServerLine::Unknown => {}
                }
            }
            // Dropping the waiters tells every caller the connection is gone, and the mark tells
            // those who ask from now on.
            let mut waiting = reader_pending.lock().unwrap();
            waiting.closed = true;
            waiting.waiters.clear();
        });

        let mut client = Self {
            out,
            pending,
            next_id: AtomicU64::new(1),
            events: Mutex::new(Some(events_rx)),
            agent: HelloReply { protocol: 0, agent_version: String::new(), mode: Mode::User },
        };
        client.agent = client
            .call(Request::Hello { protocol: PROTOCOL })
            .await
            .map_err(|e| anyhow!("the agent refused the connection: {e}"))?;
        Ok(client)
    }

    /// Sends one request and waits for its reply.
    pub async fn request(&self, request: Request) -> Result<Value, ControlError> {
        let gone = || ControlError::new(ControlError::DISCONNECTED, "the connection to the agent was lost");
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut waiting = self.pending.lock().unwrap();
            if waiting.closed {
                return Err(gone());
            }
            waiting.waiters.insert(id, tx);
        }
        if self.out.send(encode_request(id, &request)).is_err() {
            self.pending.lock().unwrap().waiters.remove(&id);
            return Err(gone());
        }
        match tokio::time::timeout(REQUEST_TIMEOUT, rx).await {
            Ok(reply) => reply.map_err(|_| gone())?,
            Err(_) => {
                self.pending.lock().unwrap().waiters.remove(&id);
                Err(ControlError::new(ControlError::DISCONNECTED, "the agent did not answer in time"))
            }
        }
    }

    async fn call<T: DeserializeOwned>(&self, request: Request) -> Result<T, ControlError> {
        let value = self.request(request).await?;
        serde_json::from_value(value)
            .map_err(|e| ControlError::new(ControlError::INTERNAL, format!("unexpected reply from the agent: {e}")))
    }

    pub async fn status(&self) -> Result<Status, ControlError> {
        self.call(Request::Status).await
    }

    pub async fn set_sharing(&self, on: bool) -> Result<(), ControlError> {
        self.request(Request::SetSharing { on }).await.map(|_| ())
    }

    pub async fn devices(&self) -> Result<(String, Vec<lampodesk_trust::Seen>), ControlError> {
        let mut entries = Vec::new();
        let mut offset = 0;
        loop {
            let page: crate::DevicePage = self.call(Request::GetDevices { offset }).await?;
            entries.extend(page.entries);
            match page.next {
                None => return Ok((page.own_code, entries)),
                Some(next) if next > offset && next == entries.len() => offset = next,
                _ => return Err(ControlError::new(ControlError::INVALID, "invalid trusted device page")),
            }
        }
    }

    pub async fn settings(&self) -> Result<Settings, ControlError> {
        self.call(Request::GetSettings).await
    }

    pub async fn set_settings(&self, settings: SettingsPatch) -> Result<Settings, ControlError> {
        self.call(Request::SetSettings { settings }).await
    }

    /// Enters a connection code: the agent uses the server the code names from now on.
    pub async fn enroll(&self, code: String) -> Result<Settings, ControlError> {
        self.call(Request::Enroll { code }).await
    }

    /// Replaces the access password. With `None` the agent generates one and returns it; that is
    /// the only time it can be read.
    pub async fn set_password(&self, password: Option<String>) -> Result<PasswordReply, ControlError> {
        self.call(Request::SetPassword { password }).await
    }

    /// The connection log, newest first.
    pub async fn recent_log(&self) -> Result<LogReply, ControlError> {
        self.call(Request::RecentLog).await
    }

    /// Ends the agent. It answers before it goes; the connection closes afterwards.
    pub async fn shutdown(&self) -> Result<(), ControlError> {
        self.request(Request::Shutdown).await.map(|_| ())
    }

    /// Starts the event stream. Only the first call gets the receiver.
    pub async fn subscribe(&self) -> Result<Option<mpsc::UnboundedReceiver<Event>>, ControlError> {
        self.request(Request::Subscribe).await?;
        Ok(self.events.lock().unwrap().take())
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncBufReadExt;

    use super::*;

    #[tokio::test]
    async fn a_request_made_after_the_agent_went_away_fails_at_once() {
        let (ours, theirs) = tokio::io::duplex(4096);
        // An agent that greets and then goes.
        let agent = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(theirs);
            let mut lines = BufReader::new(read).lines();
            let hello = lines.next_line().await.unwrap().unwrap();
            let id = serde_json::from_str::<Value>(&hello).unwrap()["id"].as_u64().unwrap();
            let greeting = serde_json::json!({ "protocol": PROTOCOL, "agent_version": "test", "mode": "user" });
            let line = encode_response(id, &Ok(greeting));
            write.write_all(line.as_bytes()).await.unwrap();
            write.write_all(b"\n").await.unwrap();
        });
        let client = Client::over(ours).await.unwrap();
        agent.await.unwrap();
        // Let the reader notice that the other end has closed.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let asked = tokio::time::timeout(std::time::Duration::from_secs(1), client.status()).await;
        let error = asked.expect("no reply will come, and the request must not wait for one").unwrap_err();
        assert_eq!(error.code, ControlError::DISCONNECTED);
    }
}
