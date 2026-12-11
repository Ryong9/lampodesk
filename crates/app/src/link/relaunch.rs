//! macOS may keep denying LAN connections for the original agent even after a grant.
//! The controller starts a fresh process only on a grant or an explicit server action.
use super::{Client, Command, Duration, Status};
use lampodesk_control::{AgentState, Event, Mode, SettingsPatch};
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reason {
    ScreenRecording,
    Server,
}

pub(super) fn connects(command: &Command) -> bool {
    matches!(
        command,
        Command::Enroll(_) | Command::SaveSettings(SettingsPatch { signal_url: Some(_), .. })
    )
}

pub(super) fn reason(status: &Status, requested: bool) -> Option<Reason> {
    if lampodesk_control::screen_recording_ready(status) {
        return Some(Reason::ScreenRecording);
    }
    if requested && status.mode == Mode::User && status.sharing
        && !matches!(status.state, AgentState::Off | AgentState::InSession)
        && status.sessions.is_empty() && status.consent_requests.is_empty()
        && !lampodesk_control::screen_recording_blocked(status)
    {
        return Some(Reason::Server);
    }
    None
}

pub(super) async fn restart(
    client: &Client,
    events: &mut mpsc::UnboundedReceiver<Event>,
    reason: Reason,
) -> anyhow::Result<()> {
    // Like Settings > Agent > Restart, leave sharing and the saved enrollment intact.
    // The reply precedes process exit. Wait for EOF before starting the sibling.
    client.shutdown().await?;
    tokio::time::timeout(Duration::from_secs(15), async {
        while events.recv().await.is_some() {}
    }).await.map_err(|_| anyhow::anyhow!("the previous agent did not stop"))?;
    match reason {
        Reason::ScreenRecording => crate::launch::start_after_screen_recording(),
        Reason::Server => crate::launch::start_agent(crate::launch::Rights::Normal).map(|_| ()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lampodesk_control::{HOST_START_ERROR, SCREEN_RECORDING_READY, SCREEN_RECORDING_REQUIRED};

    #[test]
    fn only_explicit_server_changes_trigger_a_fresh_agent() {
        assert!(connects(&Command::Enroll(String::new())));
        assert!(connects(&Command::SaveSettings(SettingsPatch {
            signal_url: Some("wss://signal.example".into()), ..Default::default()
        })));
        assert!(!connects(&Command::SaveSettings(SettingsPatch { fps: Some(30), ..Default::default() })));
        assert!(!connects(&Command::StopAgent));
        assert!(!connects(&Command::SetSharing(false)));
    }

    #[test]
    fn retries_do_not_loop_or_interrupt_a_session() {
        let mut status = Status {
            state: AgentState::Connecting,
            detail: Some("signaling connection unavailable; retrying".into()),
            device_id: String::new(), signal_url: String::new(), agent_version: String::new(),
            sharing: true, host_supported: true, mode: Mode::User, elevated: false,
            sessions: Vec::new(), consent_requests: Vec::new(),
        };
        assert_eq!(reason(&status, false), None);
        assert_eq!(reason(&status, true), Some(Reason::Server));
        status.state = AgentState::InSession;
        assert_eq!(reason(&status, true), None);
        status.state = AgentState::Error;
        status.detail = Some(format!("{HOST_START_ERROR}{SCREEN_RECORDING_REQUIRED}"));
        assert_eq!(reason(&status, true), None);
        status.detail = Some(format!("{HOST_START_ERROR}{SCREEN_RECORDING_READY}"));
        assert_eq!(reason(&status, false), Some(Reason::ScreenRecording));
        assert_eq!(reason(&status, true), Some(Reason::ScreenRecording));
        status.sharing = false;
        assert_eq!(reason(&status, true), None);
    }
}
