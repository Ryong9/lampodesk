//! macOS can keep reporting the old screen recording decision for the life of a process.
//! Only a fresh, non-prompting preflight can tell us when restarting will help.

use std::process::Command;
use std::sync::Weak;
use std::time::Duration;

use lampodesk_control::{
    AgentState, SCREEN_RECORDING_READY, SCREEN_RECORDING_RELAUNCH_ENV, SCREEN_RECORDING_REQUIRED, SCREEN_RECORDING_RESTART,
};

use super::{Agent, Inner};

pub const PROBE: &str = "--check-screen-recording";

pub(super) fn watch(agent: Weak<Agent>, generation: u64) -> &'static str {
    // If the probe and the relaunched host disagree, never enter a restart loop.
    if std::env::var_os(SCREEN_RECORDING_RELAUNCH_ENV).is_some() {
        return SCREEN_RECORDING_RESTART;
    }
    let Ok(exe) = std::env::current_exe() else { return SCREEN_RECORDING_RESTART };
    tokio::spawn(async move {
        for attempt in 0.. {
            // Back off if the person leaves sharing enabled without granting access.
            let seconds = match attempt {
                0..30 => 2,
                30..54 => 10,
                _ => 60,
            };
            tokio::time::sleep(Duration::from_secs(seconds)).await;
            let Some(agent) = agent.upgrade() else { return };
            if !pending(&agent.inner.lock().unwrap(), generation) {
                return;
            }
            let mut probe = Command::new(&exe);
            probe.arg(PROBE);
            let granted = tokio::task::spawn_blocking(move || probe.status()).await;
            let mut inner = agent.inner.lock().unwrap();
            // A controller may have stopped sharing, changed the configuration, or asked
            // us to exit during the probe.
            if !pending(&inner, generation) {
                return;
            }
            // Replacing this process in place can leave its local network connections
            // blocked by macOS. Let the controller start a new child with a fresh PID.
            let help = match granted {
                Ok(Ok(status)) if status.success() => SCREEN_RECORDING_READY,
                Ok(Ok(status)) if status.code() == Some(1) => continue,
                _ => SCREEN_RECORDING_RESTART,
            };
            inner.detail = Some(format!("{}{help}", lampodesk_control::HOST_START_ERROR));
            agent.emit_state(&inner);
            return;
        }
    });
    SCREEN_RECORDING_REQUIRED
}

pub(super) fn pending(inner: &Inner, generation: u64) -> bool {
    inner.generation == generation && inner.state == AgentState::Error && inner.config.host.sharing
}
