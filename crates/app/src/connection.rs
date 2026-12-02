//! Connection indicators for the controller. The viewer's server socket and its
//! peer-to-peer session have independent lifetimes.
use lampodesk_control::{viewer_progress::ViewerProgress, AgentState, Status};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Server {
    #[default]
    Offline,
    Connecting,
    Online,
    Failed,
}

impl Server {
    pub fn from_host(status: Option<&Status>) -> Self {
        let Some(status) = status else { return Self::Offline };
        match status.state {
            AgentState::Off => Self::Offline,
            AgentState::Connecting | AgentState::InSession if status.detail.is_some() => Self::Failed,
            AgentState::Connecting => Self::Connecting,
            AgentState::Waiting | AgentState::InSession => Self::Online,
            AgentState::Error if status.detail.as_deref().is_some_and(|s| s.starts_with(lampodesk_control::HOST_START_ERROR)) => Self::Offline,
            AgentState::Error => Self::Failed,
        }
    }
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
