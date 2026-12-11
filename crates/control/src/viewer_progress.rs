//! Optional status reports on a local viewer child's stdout. These never travel over
//! the agent socket or to a peer. Stderr remains available for diagnostics.
use std::io::{self, Write};

use serde::{Deserialize, Serialize};

pub const REPORT_ENV: &str = "LAMPODESK_VIEWER_PROGRESS";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewerProgress {
    Contacting(String),
    ServerConnected,
    ServerFailed,
    ServerLost,
    AuthFailed,
    WaitingForConsent,
    HostIdChanged { previous: String, current: String },
    Picture { view_only: bool },
    Interrupted,
    Restored,
}

impl ViewerProgress {
    pub fn report(self) {
        if std::env::var_os(REPORT_ENV).is_some() {
            let mut out = io::stdout().lock();
            if serde_json::to_writer(&mut out, &self).is_ok() {
                let _ = writeln!(out);
            }
        }
    }

    pub fn parse(line: &str) -> Option<Self> {
        serde_json::from_str(line).ok()
    }
}

/// The label may be shown or reported locally. Omit user info, paths and query strings.
pub fn server_authority(url: &str) -> &str {
    let Some((_, rest)) = url.split_once("://") else { return "" };
    rest.split(['/', '?', '#']).next().unwrap_or("").rsplit('@').next().unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displayed_authority_omits_credentials_and_path() {
        assert_eq!(server_authority("wss://user:example@host.test:8443/path?q#fragment"), "host.test:8443");
        assert_eq!(server_authority("ws://[::1]:8000"), "[::1]:8000");
    }
}
