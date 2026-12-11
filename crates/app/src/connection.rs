//! Connection indicators for the controller. The viewer's server socket and its
//! peer-to-peer session have independent lifetimes.
use lampodesk_control::{viewer_progress::ViewerProgress, AgentState, Status};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Server {
    #[default]
    Offline,
    SharingOff,
    ScreenRecording,
    Connecting,
    Online,
    Failed,
}

impl Server {
    pub fn from_host(status: Option<&Status>) -> Self {
        let Some(status) = status else { return Self::Offline };
        match status.state {
            // Saving a connection code does not open a host socket while sharing is off.
            AgentState::Off if status.host_supported => Self::SharingOff,
            AgentState::Off => Self::Offline,
            // The agent keeps trying a server it lost or has not reached yet, so it is still
            // connecting; why the last try failed is told beside it (`host_retrying`).
            AgentState::Connecting => Self::Connecting,
            AgentState::InSession if status.detail.is_some() => Self::Connecting,
            AgentState::Waiting | AgentState::InSession => Self::Online,
            AgentState::Error if lampodesk_control::screen_recording_ready(status) => Self::Connecting,
            AgentState::Error if lampodesk_control::screen_recording_blocked(status) => Self::ScreenRecording,
            AgentState::Error if status.detail.as_deref().is_some_and(|s| s.starts_with(lampodesk_control::HOST_START_ERROR)) => Self::Offline,
            AgentState::Error => Self::Failed,
        }
    }
}

/// Whether the agent could not reach the signaling server, or lost it, and is trying again.
pub fn host_retrying(status: Option<&Status>) -> bool {
    status.is_some_and(|s| matches!(s.state, AgentState::Connecting | AgentState::InSession) && s.detail.is_some())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Remote {
    #[default]
    Idle,
    Connecting,
    Consent,
    Active,
    ViewOnly,
    Interrupted,
    AuthFailed,
    Failed,
}

#[derive(Default)]
pub struct Connection {
    pub target: String,
    pub authority: String,
    pub server: Option<Server>,
    pub remote: Remote,
    picture: Option<bool>,
    interrupted: bool,
}

impl Connection {
    pub fn begin(target: String) -> Self {
        Self { target, remote: Remote::Connecting, ..Self::default() }
    }

    pub fn progress(&mut self, event: ViewerProgress) {
        match event {
            ViewerProgress::Contacting(authority) => {
                self.authority = authority;
                self.server = Some(Server::Connecting);
            }
            ViewerProgress::ServerConnected => self.server = Some(Server::Online),
            ViewerProgress::ServerFailed | ViewerProgress::ServerLost => self.server = Some(Server::Failed),
            ViewerProgress::HostIdChanged { .. } => {}
            ViewerProgress::WaitingForConsent => self.remote = Remote::Consent,
            ViewerProgress::AuthFailed => self.remote = Remote::AuthFailed,
            ViewerProgress::Picture { view_only } => {
                self.picture = Some(view_only);
                self.update_picture();
            }
            ViewerProgress::Interrupted | ViewerProgress::Restored => {
                self.interrupted = event == ViewerProgress::Interrupted;
                self.update_picture();
            }
        }
    }

    fn update_picture(&mut self) {
        self.remote = match (self.interrupted, self.picture) {
            (true, _) => Remote::Interrupted,
            (false, None) => Remote::Connecting,
            (false, Some(true)) => Remote::ViewOnly,
            (false, Some(false)) => Remote::Active,
        };
    }

    pub fn ended(&mut self, failed: bool) {
        if !failed {
            *self = Self::default();
        } else if self.server == Some(Server::Failed) && self.picture.is_none() {
            self.remote = Remote::Idle;
        } else {
            // The child closed its socket. The agent now supplies any live server status.
            self.server = None;
            if self.remote != Remote::AuthFailed {
                self.remote = Remote::Failed;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ViewerProgress::*;

    fn status(state: AgentState, detail: Option<&str>) -> Status {
        Status {
            state,
            detail: detail.map(Into::into),
            device_id: String::new(),
            signal_url: String::new(),
            sharing: state != AgentState::Off,
            host_supported: true,
            sessions: Vec::new(),
            consent_requests: Vec::new(),
            agent_version: String::new(),
            mode: lampodesk_control::Mode::User,
            elevated: false,
        }
    }

    #[test]
    fn screen_recording_is_distinct_from_offline_and_server_refusal() {
        use lampodesk_control::{HOST_START_ERROR, SCREEN_RECORDING_REQUIRED, SCREEN_RECORDING_RESTART};
        for help in [SCREEN_RECORDING_REQUIRED, SCREEN_RECORDING_RESTART] {
            let blocked = status(AgentState::Error, Some(&format!("{HOST_START_ERROR}{help}")));
            assert_eq!(Server::from_host(Some(&blocked)), Server::ScreenRecording);
            assert!(!host_retrying(Some(&blocked)));
        }
        let other = status(AgentState::Error, Some(&format!("{HOST_START_ERROR}no usable encoder")));
        assert_eq!(Server::from_host(Some(&other)), Server::Offline);
        let mut ready = status(AgentState::Error, Some(&format!("{HOST_START_ERROR}{}", lampodesk_control::SCREEN_RECORDING_READY)));
        assert_eq!(Server::from_host(Some(&ready)), Server::Connecting);
        assert!(!host_retrying(Some(&ready)));
        ready.sharing = false;
        assert!(!lampodesk_control::screen_recording_ready(&ready));
        ready.sharing = true;
        ready.mode = lampodesk_control::Mode::Service;
        assert!(!lampodesk_control::screen_recording_ready(&ready));
        assert_eq!(Server::from_host(Some(&status(AgentState::Waiting, None))), Server::Online);
    }

    #[test]
    fn sharing_off_is_distinct_from_a_missing_or_unsupported_host() {
        let mut host = status(AgentState::Off, None);
        assert_eq!(Server::from_host(Some(&host)), Server::SharingOff);
        assert!(!host_retrying(Some(&host)));
        host.host_supported = false;
        assert_eq!(Server::from_host(Some(&host)), Server::Offline);
        assert_eq!(Server::from_host(None), Server::Offline);
    }

    #[test]
    fn an_agent_trying_the_server_again_is_connecting() {
        let retrying = status(AgentState::Connecting, Some("signaling connection unavailable; retrying"));
        assert_eq!(Server::from_host(Some(&retrying)), Server::Connecting);
        assert!(host_retrying(Some(&retrying)));
        let first_try = status(AgentState::Connecting, None);
        assert_eq!(Server::from_host(Some(&first_try)), Server::Connecting);
        assert!(!host_retrying(Some(&first_try)));
        let in_session = status(AgentState::InSession, Some("signaling connection unavailable; retrying"));
        assert_eq!(Server::from_host(Some(&in_session)), Server::Connecting);
        assert!(host_retrying(Some(&in_session)));
        let refused = status(AgentState::Error, Some("device id is owned by another host"));
        assert_eq!(Server::from_host(Some(&refused)), Server::Failed);
        assert!(!host_retrying(Some(&refused)));
    }

    #[test]
    fn server_failure_and_peer_auth_failure_are_distinct() {
        let mut connection = Connection::begin("test".into());
        connection.progress(ServerFailed);
        connection.ended(true);
        assert_eq!((connection.server, connection.remote), (Some(Server::Failed), Remote::Idle));
        connection = Connection::begin("test".into());
        connection.progress(ServerConnected);
        connection.progress(AuthFailed);
        connection.ended(true);
        assert_eq!((connection.server, connection.remote), (None, Remote::AuthFailed));
    }

    #[test]
    fn a_live_picture_and_signaling_have_separate_lifetimes() {
        let mut connection = Connection::begin("test".into());
        connection.progress(ServerConnected);
        assert_eq!(connection.remote, Remote::Connecting);
        connection.progress(Picture { view_only: true });
        connection.progress(ServerLost);
        assert_eq!((connection.server, connection.remote), (Some(Server::Failed), Remote::ViewOnly));
        connection.progress(Interrupted);
        connection.progress(Picture { view_only: false });
        assert_eq!(connection.remote, Remote::Interrupted);
        connection.progress(Restored);
        assert_eq!(connection.remote, Remote::Active);
        connection.ended(false);
        assert_eq!((connection.server, connection.remote), (None, Remote::Idle));
    }
}
