//! A Mac can lose access to a LAN in one long-running process while a fresh
//! copy of the very same agent can still connect. Do not restart for a server
//! outage, a rejected identity, or a permission denial shared by both copies.

use std::net::{SocketAddrV4, TcpStream};
use std::os::unix::process::{parent_id, CommandExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::Result;
use lampodesk_control::AgentState;
use lampodesk_core::signal::configured_lan_route;

use super::{Agent, BackendEvent, Config, Inner};

pub const PROBE: &str = "--check-lan-access";
const TIMEOUT: Duration = Duration::from_secs(1);
const QUIET: Duration = Duration::from_secs(300);
const FAILURES: u8 = 3;

#[derive(Default)]
pub(super) struct Recovery {
    online_since: Option<Instant>,
    failures: u8,
    last_check: Option<Instant>,
    last_auth_failure: Option<Instant>,
}

impl Recovery {
    #[cfg(test)]
    pub(super) fn age_registration(&mut self) {
        self.online_since = Some(Instant::now() - QUIET);
    }

    pub(super) fn reset(&mut self) {
        self.online_since = None;
        self.failures = 0;
    }

    pub(super) fn observe(&mut self, event: &BackendEvent, now: Instant) -> bool {
        match event {
            BackendEvent::Registered => {
                self.online_since = Some(now);
                self.failures = 0;
            }
            BackendEvent::Refused(_) => self.reset(),
            BackendEvent::AuthFailed { .. } => self.last_auth_failure = Some(now),
            BackendEvent::Reconnecting => {
                // The first event reports loss of registration, not a failed retry.
                // Require a healthy period in each new process before arming again.
                if let Some(since) = self.online_since.take() {
                    if now.duration_since(since) >= QUIET {
                        self.failures = 1;
                    }
                } else if self.failures > 0 {
                    self.failures = self.failures.saturating_add(1);
                }
                return self.failures > FAILURES;
            }
            _ => {}
        }
        false
    }
}

pub(super) fn eligible(inner: &Inner, now: Instant) -> bool {
    inner.lan.failures > FAILURES
        && inner.state == AgentState::Connecting
        && inner.config.host.sharing
        && !inner.registered
        && inner.sessions.is_empty()
        && inner.consents.is_empty()
        // Do not discard a live five-minute authentication failure history.
        && inner.lan.last_auth_failure.is_none_or(|at| now.duration_since(at) >= QUIET)
}

async fn blocked(route: SocketAddrV4) -> bool {
    // This is the specific local connect error seen with NECP drops. It can
    // also mean an ordinary routing failure, so require a successful fresh probe.
    matches!(tokio::time::timeout(TIMEOUT, tokio::net::TcpStream::connect(route)).await,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::HostUnreachable)
}

pub fn probe() -> bool {
    let Some(path) = std::env::args_os().nth(2) else {
        return false;
    };
    let Ok(config) = Config::load(Path::new(&path)) else {
        return false;
    };
    let Some(route) = configured_lan_route(&config) else {
        return false;
    };
    config.host.sharing
        && config.check_host_password().is_ok()
        && lampodesk_host::permissions::screen_recording()
        && TcpStream::connect_timeout(&route.into(), TIMEOUT).is_ok()
}

async fn fresh_can_connect(route: SocketAddrV4, config: &Path) -> Result<bool> {
    if !blocked(route).await {
        return Ok(false);
    }
    let mut child = tokio::process::Command::new(std::env::current_exe()?)
        .arg(PROBE)
        .arg(config)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let fresh = tokio::time::timeout(Duration::from_secs(5), child.wait()).await??;
    // A transient routing outage could have ended while the probe ran.
    Ok(fresh.success() && blocked(route).await)
}

fn same_host(config: &Config, saved: &Config) -> bool {
    saved.host.sharing
        && !saved.host.device_id.is_empty()
        && saved.host.device_id == config.host.device_id
        && saved.host.token == config.host.token
        && saved.signal_url == config.signal_url
        && saved.signal_key == config.signal_key
        && saved.signal_key_url == config.signal_key_url
        && saved.signal_lan_ip == config.signal_lan_ip
        && saved.device_secret == config.device_secret
}

impl Agent {
    /// Completes only once an idle agent has successfully launched its successor.
    pub(crate) async fn recover_lan(&self, endpoint: &Path) {
        loop {
            self.check_lan.notified().await;
            let (generation, route) = {
                let mut inner = self.inner.lock().unwrap();
                let now = Instant::now();
                if !eligible(&inner, now)
                    || inner
                        .lan
                        .last_check
                        .is_some_and(|at| now.duration_since(at) < QUIET)
                {
                    continue;
                }
                let Some(route) = configured_lan_route(&inner.config) else {
                    continue;
                };
                inner.lan.last_check = Some(now);
                (inner.generation, route)
            };
            match fresh_can_connect(route, &self.config_path).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    log::warn!("LAN recovery check failed; continuing signaling retries: {e}");
                    continue;
                }
            }
            // Recheck after the probe. Sharing, registration, or the viewer may have changed.
            let inner = self.inner.lock().unwrap();
            if inner.generation != generation
                || !eligible(&inner, Instant::now())
                || configured_lan_route(&inner.config) != Some(route)
                || !Config::load(&self.config_path).is_ok_and(|saved| same_host(&inner.config, &saved))
            {
                continue;
            }
            match launch(&self.config_path, endpoint) {
                Ok(()) => {
                    log::warn!("LAN signaling failed only in this process; handing the idle agent to a fresh process");
                    return;
                }
                Err(e) => log::warn!("could not restart the idle agent; continuing signaling retries: {e}"),
            }
        }
    }
}

fn launch(config: &Path, endpoint: &Path) -> Result<()> {
    // Keep the same binary, profile, control endpoint and environment. The
    // successor waits for us instead of sending Shutdown to whoever is listening.
    Command::new(std::env::current_exe()?)
        .arg("--config")
        .arg(config)
        .arg("--endpoint")
        .arg(endpoint)
        .arg("run")
        .arg("--resume-after")
        .arg(std::process::id().to_string())
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

pub async fn wait_for_parent(pid: u32) -> Result<()> {
    tokio::time::timeout(crate::HAND_OVER_WAIT, async {
        while parent_id() == pid {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_connect_error_65_is_host_unreachable() {
        assert_eq!(
            std::io::Error::from_raw_os_error(65).kind(),
            std::io::ErrorKind::HostUnreachable
        );
    }

    #[test]
    fn cold_start_and_short_lived_registrations_never_relaunch() {
        let mut r = Recovery::default();
        let t = Instant::now();
        for _ in 0..20 {
            assert!(!r.observe(&BackendEvent::Reconnecting, t));
        }
        r.observe(&BackendEvent::Registered, t);
        for _ in 0..20 {
            assert!(!r.observe(&BackendEvent::Reconnecting, t + Duration::from_secs(20)));
        }
    }

    #[test]
    fn loss_plus_three_retries_arms_and_refusal_or_success_disarms() {
        for stop in [BackendEvent::Refused("denied".into()), BackendEvent::Registered] {
            let mut r = Recovery::default();
            let t = Instant::now();
            r.observe(&BackendEvent::Registered, t);
            for _ in 0..3 {
                assert!(!r.observe(&BackendEvent::Reconnecting, t + QUIET));
            }
            assert!(r.observe(&BackendEvent::Reconnecting, t + QUIET));
            assert!(!r.observe(&stop, t + QUIET));
            for _ in 0..10 {
                assert!(!r.observe(&BackendEvent::Reconnecting, t + QUIET));
            }
        }
    }

    #[test]
    fn changed_identity_registration_or_sharing_blocks_handover() {
        let mut c = Config::default();
        c.ensure_host_identity();
        c.host.sharing = true;
        assert!(same_host(&c, &c));
        let mut different = c.clone();
        different.host.device_id.clear();
        assert!(!same_host(&c, &different));
        different = c.clone();
        different.signal_key.push('x');
        assert!(!same_host(&c, &different));
        different = c.clone();
        different.host.sharing = false;
        assert!(!same_host(&c, &different));
    }
}
