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

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, ControlError>>>>>;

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
                        if let Some(waiter) = reader_pending.lock().unwrap().remove(&id) {
                            let _ = waiter.send(result);
                        }
                    }
                    ServerLine::Event(event) => {
                        let _ = events_tx.send(event);
                    }
                    ServerLine::Unknown => {}
                }
            }
            // Dropping the waiters tells every caller the connection is gone.
            reader_pending.lock().unwrap().clear();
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
        self.pending.lock().unwrap().insert(id, tx);
        if self.out.send(encode_request(id, &request)).is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err(gone());
        }
        rx.await.map_err(|_| gone())?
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

    pub async fn settings(&self) -> Result<Settings, ControlError> {
        self.call(Request::GetSettings).await
    }

    pub async fn set_settings(&self, settings: SettingsPatch) -> Result<Settings, ControlError> {
        self.call(Request::SetSettings { settings }).await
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

    /// Starts the event stream. Only the first call gets the receiver.
    pub async fn subscribe(&self) -> Result<Option<mpsc::UnboundedReceiver<Event>>, ControlError> {
        self.request(Request::Subscribe).await?;
        Ok(self.events.lock().unwrap().take())
    }
}
