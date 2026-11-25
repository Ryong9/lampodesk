//! The transport: something only this user on this machine can reach.
//!
//! A TCP port is deliberately not used. Other accounts on the machine, and scripts in web pages,
//! can connect to a port; they cannot open another user's socket.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;

use crate::{Client, Handler};

/// Where the agent listens unless told otherwise.
///
/// On Unix this is a socket file. On Windows it is the place a named pipe's name will be derived
/// from; that transport is not written yet.
pub fn default_endpoint() -> PathBuf {
    dirs::data_local_dir().unwrap_or_else(|| PathBuf::from(".")).join("lampodesk").join("agent.sock")
}

#[cfg(unix)]
mod imp {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    use anyhow::{bail, Context};
    use tokio::net::{UnixListener, UnixStream};

    use super::*;

    /// Binds the socket, replacing one a dead agent left behind and refusing to replace a live
    /// one: there is one agent per user.
    pub(super) async fn bind(endpoint: &Path) -> Result<UnixListener> {
        if let Some(dir) = endpoint.parent() {
            if !dir.exists() {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)
                    .with_context(|| format!("creating {}", dir.display()))?;
            }
        }
        if endpoint.exists() {
            if UnixStream::connect(endpoint).await.is_ok() {
                bail!("an agent is already running on {}", endpoint.display());
            }
            std::fs::remove_file(endpoint).with_context(|| format!("removing stale {}", endpoint.display()))?;
        }
        let listener = UnixListener::bind(endpoint).with_context(|| format!("binding {}", endpoint.display()))?;
        std::fs::set_permissions(endpoint, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("restricting {}", endpoint.display()))?;
        Ok(listener)
    }

    pub(super) async fn serve(endpoint: &Path, handler: Arc<dyn Handler>) -> Result<()> {
        let listener = bind(endpoint).await?;
        let owner = std::fs::metadata(endpoint)?.uid();
        log::info!("control channel on {}", endpoint.display());
        loop {
            let (stream, _) = listener.accept().await.context("accepting a control connection")?;
            // The file mode already keeps other users out; this also covers a socket that was
            // somehow made reachable to them.
            match stream.peer_cred() {
                Ok(peer) if peer.uid() == owner => {}
                Ok(peer) => {
                    log::warn!("refused a control connection from uid {}", peer.uid());
                    continue;
                }
                // Usually a client that hung up straight away, such as a second agent checking
                // whether this one is alive.
                Err(e) => {
                    log::debug!("dropped a control connection whose peer could not be identified: {e}");
                    continue;
                }
            }
            tokio::spawn(crate::serve_connection(stream, handler.clone()));
        }
    }

    pub(super) async fn connect(endpoint: &Path) -> Result<Client> {
        let stream = UnixStream::connect(endpoint)
            .await
            .with_context(|| format!("no agent is listening on {}", endpoint.display()))?;
        Client::over(stream).await
    }
}

#[cfg(not(unix))]
mod imp {
    use anyhow::bail;

    use super::*;

    pub(super) async fn serve(_endpoint: &Path, _handler: Arc<dyn Handler>) -> Result<()> {
        bail!("the named-pipe control channel is not implemented yet")
    }

    pub(super) async fn connect(_endpoint: &Path) -> Result<Client> {
        bail!("the named-pipe control channel is not implemented yet")
    }
}

/// Listens on `endpoint` and serves controllers until it fails. Returns an error straight away
/// if another agent already owns the endpoint.
pub async fn serve(endpoint: &Path, handler: Arc<dyn Handler>) -> Result<()> {
    imp::serve(endpoint, handler).await
}

/// Connects to the agent listening on `endpoint`.
pub async fn connect(endpoint: &Path) -> Result<Client> {
    imp::connect(endpoint).await
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::broadcast;

    use super::*;
    use crate::wire::*;

    struct Echo {
        events: broadcast::Sender<Event>,
    }

    #[async_trait::async_trait]
    impl Handler for Echo {
        fn hello(&self) -> HelloReply {
            HelloReply { protocol: PROTOCOL, agent_version: "test".into(), mode: Mode::User }
        }

        async fn handle(&self, request: Request) -> Result<Value, ControlError> {
            match request {
                Request::SetSharing { on } => {
                    let state = if on { AgentState::Waiting } else { AgentState::Off };
                    let _ = self.events.send(Event::State { state, device_id: "123456789".into(), detail: None });
                    Ok(json!({}))
                }
                Request::GetSettings => Err(ControlError::new(ControlError::NOT_IMPLEMENTED, "later")),
                _ => Ok(json!({})),
            }
        }

        fn events(&self) -> broadcast::Receiver<Event> {
            self.events.subscribe()
        }
    }

    fn endpoint(tag: &str) -> PathBuf {
        // Socket paths are limited to about a hundred bytes; keep this one short.
        std::env::temp_dir().join(format!("ldk-{tag}-{}", std::process::id())).join("a.sock")
    }

    async fn start(tag: &str) -> PathBuf {
        let path = endpoint(tag);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let handler: Arc<dyn Handler> = Arc::new(Echo { events: broadcast::channel(16).0 });
        let serving = path.clone();
        tokio::spawn(async move { serve(&serving, handler).await });
        for _ in 0..200 {
            if path.exists() {
                return path;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the agent did not start listening");
    }

    #[tokio::test]
    async fn requests_replies_and_events_flow_over_the_socket() {
        let path = start("flow").await;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);

        let client = connect(&path).await.unwrap();
        assert_eq!(client.agent.agent_version, "test");
        let mut events = client.subscribe().await.unwrap().expect("the first subscription gets the stream");
        client.set_sharing(true).await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(2), events.recv()).await.unwrap().unwrap();
        assert_eq!(event, Event::State { state: AgentState::Waiting, device_id: "123456789".into(), detail: None });

        // An error from the agent arrives as an error, not as a broken connection.
        assert_eq!(client.settings().await.unwrap_err().code, ControlError::NOT_IMPLEMENTED);
        assert!(client.status().await.is_err(), "an empty reply is not a status");
        client.set_sharing(false).await.unwrap();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn a_second_agent_is_refused_and_a_stale_socket_is_replaced() {
        let path = start("single").await;
        let handler: Arc<dyn Handler> = Arc::new(Echo { events: broadcast::channel(16).0 });
        let error = serve(&path, handler).await.unwrap_err();
        assert!(error.to_string().contains("already running"), "{error}");

        // A socket file nobody listens on, as a crashed agent leaves behind.
        let stale = endpoint("stale");
        let _ = std::fs::remove_dir_all(stale.parent().unwrap());
        std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
        drop(std::os::unix::net::UnixListener::bind(&stale).unwrap());
        assert!(stale.exists());
        let handler: Arc<dyn Handler> = Arc::new(Echo { events: broadcast::channel(16).0 });
        let serving = stale.clone();
        tokio::spawn(async move { serve(&serving, handler).await });
        let mut connected = None;
        for _ in 0..200 {
            if let Ok(client) = connect(&stale).await {
                connected = Some(client);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(connected.is_some(), "the stale socket was not replaced");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let _ = std::fs::remove_dir_all(stale.parent().unwrap());
    }

    /// Talks to the agent in raw lines, the way a broken or hostile local client would.
    async fn raw(path: &Path, lines: &[&str]) -> Vec<Value> {
        let stream = tokio::net::UnixStream::connect(path).await.unwrap();
        let (read, mut write) = stream.into_split();
        for line in lines {
            write.write_all(line.as_bytes()).await.unwrap();
            write.write_all(b"\n").await.unwrap();
        }
        write.shutdown().await.unwrap();
        let mut replies = Vec::new();
        let mut reader = BufReader::new(read).lines();
        while let Ok(Ok(Some(line))) = tokio::time::timeout(Duration::from_secs(2), reader.next_line()).await {
            replies.push(serde_json::from_str(&line).unwrap());
        }
        replies
    }

    #[tokio::test]
    async fn protocol_violations_are_answered_not_obeyed() {
        let path = start("raw").await;

        // Nothing works before hello.
        let replies = raw(&path, &[r#"{"id":1,"req":"set_sharing","on":true}"#]).await;
        assert_eq!(replies[0]["err"]["code"], ControlError::BAD_REQUEST);

        // A different protocol version ends the connection; the request after it is not served.
        let replies = raw(&path, &[r#"{"id":1,"req":"hello","protocol":99}"#, r#"{"id":2,"req":"status"}"#]).await;
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["err"]["code"], ControlError::UNSUPPORTED_PROTOCOL);

        // Junk and unknown requests get an error each and the connection carries on.
        let replies = raw(
            &path,
            &[r#"{"id":1,"req":"hello","protocol":1}"#, "junk", r#"{"id":3,"req":"teleport"}"#, r#"{"id":4,"req":"status"}"#],
        )
        .await;
        assert_eq!(replies.len(), 4);
        assert_eq!(replies[0]["ok"]["protocol"], 1);
        assert_eq!(replies[1]["err"]["code"], ControlError::BAD_REQUEST);
        assert_eq!(replies[2]["err"]["code"], ControlError::UNKNOWN_REQUEST);
        assert!(replies[3].get("ok").is_some());

        // An over-long line is refused and the connection closed, instead of being buffered.
        let long = format!(r#"{{"id":5,"req":"status","pad":"{}"}}"#, "x".repeat(MAX_LINE_BYTES));
        let replies = raw(&path, &[r#"{"id":1,"req":"hello","protocol":1}"#, &long, r#"{"id":6,"req":"status"}"#]).await;
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[1]["err"]["code"], ControlError::BAD_REQUEST);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
