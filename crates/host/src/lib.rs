//! The lampodesk host: sharing this machine's screen with authenticated viewers.
//!
//! The command-line tool `lampodesk-host` and the background agent both drive it through
//! [`Host`]: start it with a configuration, watch what happens through [`HostEvent`]s, stop it.

#[cfg(windows)]
mod desktop;
mod files;
pub mod pick;
pub mod input;
pub mod permissions;
pub mod video;

#[cfg(target_os = "macos")]
mod power;
mod service;
mod session;
#[cfg(windows)]
mod user;
#[cfg(windows)]
pub use user::is_system;

use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use lampodesk_core::config::Config;
use tokio::sync::watch;
use tokio::task::JoinHandle;

pub use session::AuthGuard;

/// What a running host reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    /// Registered with the signaling server; viewers can connect.
    Registered,
    /// The signaling connection could not be made or was lost and is being retried. Sessions
    /// that are already connected carry on.
    Reconnecting,
    /// The signaling server refused this host. Retrying would not help, so the host gives up.
    Refused(String),
    /// The id this host registered with is another machine's at the signaling server, which
    /// gave it this one in its place. The host has stopped: whoever runs it writes the id into
    /// the configuration and starts it again.
    IdAssigned(String),
    UpdateRequired { address: String },
    /// A viewer proved the password and waits for [`Host::answer_consent`]. Only reported when
    /// the configuration asks for consent.
    ConsentRequested { session: String, address: String, timeout_secs: u32, previously_connected: bool, device: Option<lampodesk_trust::Device> },
    /// That wait is over. `SessionStarted` follows if the viewer was let in.
    ConsentClosed { session: String, outcome: ConsentOutcome },
    /// A viewer proved the password, was let in, and now sees the screen.
    SessionStarted { session: String, address: String, device: Option<lampodesk_trust::Device> },
    SessionEnded { session: String, reason: String },
    /// A viewer started authenticating and did not prove the password.
    AuthFailed { address: String, recent_failures: u32 },
    /// The viewer of a session sent a file, or tried to: what became of it, without its name.
    FileReceived { session: String, file: lampodesk_core::transfer::Received },
    /// The viewer of a session took a file of this machine, chosen at its screen, or the sending
    /// failed part of the way: what became of it, without its name.
    FileGiven { session: String, file: lampodesk_core::transfer::Received },
}

/// How a request for consent ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsentOutcome {
    Allowed,
    Declined,
    /// Nobody answered in time, or the viewer went away first.
    Unanswered,
}

type Sink = Box<dyn Fn(HostEvent) + Send + Sync>;

/// Where a host's events go, until it is stopped.
pub(crate) struct Events(Mutex<Option<Sink>>);

impl Events {
    pub(crate) fn send(&self, event: HostEvent) {
        if let Some(sink) = &*self.0.lock().unwrap() {
            sink(event);
        }
    }

    /// After this returns nothing is delivered any more, not even an event that was being
    /// produced on another thread.
    fn close(&self) {
        self.0.lock().unwrap().take();
    }
}

#[derive(Default)]
pub struct HostOptions {
    /// Which display to share; 0 is the primary display.
    pub display: usize,
    /// The record of failed authentication attempts. Pass the same one to every start so that
    /// restarting the host (to apply a setting, say) does not hand a guesser a clean slate.
    pub guard: Option<Arc<AuthGuard>>,
}

/// A host that is registering, waiting for viewers or serving them. Dropping it stops it.
pub struct Host {
    shared: Arc<session::Shared>,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<Result<()>>>,
}

impl Host {
    /// Starts sharing. Must be called inside a Tokio runtime; the work happens on that runtime
    /// and `events` is called from it.
    pub fn start(config: Config, options: HostOptions, events: impl Fn(HostEvent) + Send + Sync + 'static) -> Self {
        let (stop, stopping) = watch::channel(false);
        let shared = Arc::new(session::Shared {
            #[cfg(test)]
            skip_capture: false,
            config,
            guard: options.guard.unwrap_or_else(AuthGuard::new),
            active: session::ActiveSession::default(),
            display: options.display,
            events: Events(Mutex::new(Some(Box::new(events)))),
            stopping,
            sessions: session::Sessions::default(),
            consents: session::Consents::default(),
            update_notices: Default::default(),
        });
        let task = tokio::spawn(service::run(shared.clone()));
        Self { shared, stop, task: Some(task) }
    }

    /// Ends one session, or all of them with `None`. The host keeps accepting viewers.
    pub fn disconnect(&self, session: Option<&str>) {
        self.shared.sessions.end(session);
    }

    /// Answers a [`HostEvent::ConsentRequested`]. Returns false when that viewer is no longer
    /// waiting: it was answered already, timed out, or left.
    pub fn answer_consent(&self, session: &str, allow: bool, trust_key: Option<&str>) -> bool {
        self.shared.consents.answer(session, allow, trust_key)
    }

    /// Leaves the signaling server and ends every session. No event is delivered after this
    /// returns; the sessions release what they hold shortly afterwards.
    pub fn stop(&self) {
        self.shared.events.close();
        let _ = self.stop.send(true);
    }

    /// Waits until the host gives up on its own, which only happens when the signaling server
    /// refuses it, or until it has been stopped.
    pub async fn finished(&mut self) -> Result<()> {
        let Some(task) = self.task.as_mut() else { return Ok(()) };
        let result = task.await;
        self.task = None;
        result.map_err(|e| anyhow!("the host stopped unexpectedly: {e}"))?
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Call once at process start, before anything touches the screen: opts the process into
/// per-monitor DPI awareness, so screen coordinates are physical pixels — the same units the
/// captured image and the viewer's pointer positions use.
pub fn init_process() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures_util::{SinkExt, StreamExt};
    use lampodesk_proto::SignalMsg;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;

    /// What the fake signaling server does with each host that registers.
    #[derive(Clone, Copy)]
    enum Reply {
        Accept,
        /// Accept, then hang up straight away.
        AcceptThenDrop,
        Refuse,
    }

    /// A signaling server that only knows registration. Reports each connection's device id
    /// when it registers and `None` when that connection ends.
    async fn signaling(replies: Vec<Reply>) -> (String, mpsc::UnboundedReceiver<Option<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (seen, report) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut replies = replies.into_iter();
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                // Past the scripted replies, keep accepting.
                let reply = replies.next().unwrap_or(Reply::Accept);
                let seen = seen.clone();
                tokio::spawn(async move {
                    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
                    let mut socket = tokio_tungstenite::accept_hdr_async(stream, |_: &Request, mut response: Response| {
                        use lampodesk_core::enroll::proof;
                        response.headers_mut().insert(proof::HEADER, proof::LOCAL_TEST.parse().unwrap());
                        Ok(response)
                    }).await.unwrap();
                    while let Some(Ok(frame)) = socket.next().await {
                        let Message::Text(text) = frame else { continue };
                        match SignalMsg::from_json(text.as_str()) {
                            Ok(SignalMsg::Register { device_id, .. }) => {
                                let _ = seen.send(Some(device_id));
                                let answer = match reply {
                                    Reply::Refuse => SignalMsg::Error { reason: "device id is owned by another host".into() },
                                    _ => SignalMsg::Registered { device_id: None },
                                };
                                let _ = socket.send(Message::text(answer.to_json())).await;
                                if matches!(reply, Reply::AcceptThenDrop) {
                                    break;
                                }
                            }
                            Ok(SignalMsg::Ping) => {
                                let _ = socket.send(Message::text(SignalMsg::Pong.to_json())).await;
                            }
                            _ => {}
                        }
                    }
                    let _ = seen.send(None);
                });
            }
        });
        (url, report)
    }

    fn config(url: &str) -> Config {
        let mut config = Config::default();
        config.ensure_host_identity();
        config.signal_url = url.to_string();
        config
    }

    fn start(config: Config) -> (Host, mpsc::UnboundedReceiver<HostEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let host = Host::start(config, HostOptions::default(), move |event| {
            let _ = tx.send(event);
        });
        (host, rx)
    }

    async fn next<T>(from: &mut mpsc::UnboundedReceiver<T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), from.recv()).await.expect("timed out").expect("closed")
    }

    #[tokio::test]
    async fn a_lost_signaling_connection_is_reported_and_retried() {
        let (url, mut server) = signaling(vec![Reply::AcceptThenDrop, Reply::Accept]).await;
        let config = config(&url);
        let id = config.host.device_id.clone();
        let (host, mut events) = start(config);

        assert_eq!(next(&mut server).await.as_deref(), Some(id.as_str()));
        assert_eq!(next(&mut events).await, HostEvent::Registered);
        assert_eq!(next(&mut events).await, HostEvent::Reconnecting);
        assert_eq!(next(&mut events).await, HostEvent::Registered, "the host registers again by itself");
        drop(host);
    }

    #[tokio::test]
    async fn a_refusal_is_reported_and_ends_the_host() {
        let (url, _server) = signaling(vec![Reply::Refuse]).await;
        let (mut host, mut events) = start(config(&url));
        assert_eq!(next(&mut events).await, HostEvent::Refused("device id is owned by another host".into()));
        let error = tokio::time::timeout(Duration::from_secs(10), host.finished()).await.unwrap().unwrap_err();
        assert!(error.to_string().contains("refused"), "{error}");
        // Not retried: nothing more is reported.
        assert!(tokio::time::timeout(Duration::from_millis(1500), events.recv()).await.is_err());
    }

    #[tokio::test]
    async fn stopping_leaves_the_server_and_goes_quiet() {
        let (url, mut server) = signaling(vec![Reply::Accept]).await;
        let (mut host, mut events) = start(config(&url));
        assert!(next(&mut server).await.is_some());
        assert_eq!(next(&mut events).await, HostEvent::Registered);

        host.stop();
        assert_eq!(next(&mut server).await, None, "the host's signaling connection is closed");
        tokio::time::timeout(Duration::from_secs(10), host.finished()).await.unwrap().unwrap();
        // The sink went away with the stop, so the channel closes without a further event.
        assert_eq!(tokio::time::timeout(Duration::from_secs(2), events.recv()).await.unwrap(), None);
        // Stopping twice, and asking a stopped host to disconnect, are harmless.
        host.stop();
        host.disconnect(None);
    }

    #[tokio::test]
    async fn a_server_that_is_not_there_is_retried_until_stopped() {
        // Nothing listens on this port once the listener is gone.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        drop(listener);
        let (mut host, mut events) = start(config(&url));
        assert_eq!(next(&mut events).await, HostEvent::Reconnecting);
        host.stop();
        tokio::time::timeout(Duration::from_secs(10), host.finished()).await.unwrap().unwrap();
    }
}
