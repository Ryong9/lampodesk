//! What the controller knows and how it words it. No drawing and no I/O, so it can be tested.

use lampodesk_control::{AgentState, Settings, SettingsPatch, Status};

/// The languages the controller speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Ko,
    En,
}

impl Lang {
    /// Picks one of two wordings.
    pub fn pick(self, ko: &'static str, en: &'static str) -> &'static str {
        match self {
            Lang::Ko => ko,
            Lang::En => en,
        }
    }
}

/// Accepts `123456789`, `123-456-789` or `123 456 789`.
pub fn normalize_device_id(input: &str) -> String {
    input.chars().filter(|c| !c.is_whitespace() && *c != '-').collect()
}

/// Nine digits are shown grouped as `123-456-789`; anything else as it is.
pub fn format_device_id(id: &str) -> String {
    if id.len() == 9 && id.bytes().all(|b| b.is_ascii_digit()) {
        format!("{}-{}-{}", &id[0..3], &id[3..6], &id[6..9])
    } else {
        id.to_string()
    }
}

/// Whether `input` could be a host ID at all. The signaling server has the last word.
pub fn plausible_device_id(input: &str) -> bool {
    let id = normalize_device_id(input);
    (6..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// How a state reads on the home screen: a short label and a line of explanation.
pub fn describe_state(status: &Status, lang: Lang) -> (&'static str, String) {
    let viewers = status.sessions.len();
    match status.state {
        AgentState::Off => (
            lang.pick("꺼짐", "Off"),
            lang.pick("접속을 받지 않습니다.", "Not accepting connections.").to_string(),
        ),
        AgentState::Connecting => (
            lang.pick("서버에 연결 중", "Connecting"),
            lang.pick("시그널링 서버에 연결하고 있습니다.", "Reaching the signaling server.").to_string(),
        ),
        AgentState::Waiting => (
            lang.pick("대기 중", "Waiting"),
            lang.pick("접속을 받을 수 있습니다.", "Ready for a viewer.").to_string(),
        ),
        AgentState::InSession => (
            lang.pick("세션 중", "In a session"),
            match lang {
                Lang::Ko => format!("뷰어 {viewers}명이 접속해 있습니다."),
                Lang::En => format!("{viewers} viewer(s) connected."),
            },
        ),
        AgentState::Error => (
            lang.pick("공유할 수 없음", "Cannot share"),
            status.detail.clone().unwrap_or_else(|| lang.pick("원인을 알 수 없습니다.", "Unknown reason.").to_string()),
        ),
    }
}

/// The settings screen's working copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsDraft {
    pub signal_url: String,
    pub allow_input: bool,
    pub allow_clipboard: bool,
    pub allow_file_transfer: bool,
}

impl SettingsDraft {
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            signal_url: settings.signal_url.clone(),
            allow_input: settings.allow_input,
            allow_clipboard: settings.allow_clipboard,
            allow_file_transfer: settings.allow_file_transfer,
        }
    }

    /// Only what differs from `saved`, so that saving an untouched form changes nothing and
    /// disconnects nobody.
    pub fn changes_from(&self, saved: &Settings) -> Option<SettingsPatch> {
        let url = self.signal_url.trim();
        let patch = SettingsPatch {
            signal_url: (url != saved.signal_url).then(|| url.to_string()),
            allow_input: (self.allow_input != saved.allow_input).then_some(self.allow_input),
            allow_clipboard: (self.allow_clipboard != saved.allow_clipboard).then_some(self.allow_clipboard),
            allow_file_transfer: (self.allow_file_transfer != saved.allow_file_transfer)
                .then_some(self.allow_file_transfer),
        };
        (patch != SettingsPatch::default()).then_some(patch)
    }
}

/// Shortest access password the agent accepts; checked here only to say so before asking it.
pub const MIN_PASSWORD_LEN: usize = 8;

/// Why a new password cannot be sent to the agent yet, if it cannot.
pub fn password_problem(first: &str, second: &str, lang: Lang) -> Option<&'static str> {
    if first.trim().chars().count() < MIN_PASSWORD_LEN {
        Some(lang.pick("8자 이상이어야 합니다.", "Use at least 8 characters."))
    } else if first != second {
        Some(lang.pick("두 입력이 서로 다릅니다.", "The two entries differ."))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use lampodesk_control::{Mode, SessionInfo};

    use super::*;

    fn status(state: AgentState) -> Status {
        Status {
            state,
            detail: None,
            device_id: "123456789".into(),
            signal_url: "wss://signal.example.com".into(),
            sharing: state != AgentState::Off,
            host_supported: true,
            sessions: Vec::new(),
            agent_version: "0.1.0".into(),
            mode: Mode::User,
        }
    }

    fn saved() -> Settings {
        Settings {
            signal_url: "wss://signal.example.com".into(),
            allow_input: true,
            allow_clipboard: true,
            allow_file_transfer: false,
        }
    }

    #[test]
    fn device_ids_are_normalised_and_grouped() {
        assert_eq!(normalize_device_id(" 123-456 789 "), "123456789");
        assert_eq!(format_device_id("123456789"), "123-456-789");
        assert_eq!(format_device_id("office-pc"), "office-pc");
        assert!(plausible_device_id("123-456-789"));
        assert!(!plausible_device_id("12-34"));
        assert!(!plausible_device_id("123 456 78!"));
        assert!(!plausible_device_id(""));
    }

    #[test]
    fn every_state_has_a_label_in_both_languages() {
        for state in [AgentState::Off, AgentState::Connecting, AgentState::Waiting, AgentState::InSession, AgentState::Error] {
            for lang in [Lang::Ko, Lang::En] {
                let (label, detail) = describe_state(&status(state), lang);
                assert!(!label.is_empty() && !detail.is_empty(), "{state:?} {lang:?}");
            }
        }
    }

    #[test]
    fn a_session_says_how_many_and_an_error_says_why() {
        let mut in_session = status(AgentState::InSession);
        in_session.sessions.push(SessionInfo { session: "s".into(), address: "203.0.113.24".into(), started_unix: 0 });
        assert!(describe_state(&in_session, Lang::En).1.starts_with("1 viewer"));

        let mut failed = status(AgentState::Error);
        failed.detail = Some("device id is owned by another host".into());
        assert_eq!(describe_state(&failed, Lang::Ko).1, "device id is owned by another host");
    }

    #[test]
    fn an_untouched_settings_form_changes_nothing() {
        let draft = SettingsDraft::from_settings(&saved());
        assert_eq!(draft.changes_from(&saved()), None);
        // Stray whitespace around the address is not a change either.
        let padded = SettingsDraft { signal_url: " wss://signal.example.com ".into(), ..draft };
        assert_eq!(padded.changes_from(&saved()), None);
    }

    #[test]
    fn only_edited_settings_are_sent() {
        let mut draft = SettingsDraft::from_settings(&saved());
        draft.allow_input = false;
        assert_eq!(
            draft.changes_from(&saved()),
            Some(SettingsPatch { allow_input: Some(false), ..Default::default() })
        );
        draft.signal_url = "wss://other.example.com".into();
        let patch = draft.changes_from(&saved()).unwrap();
        assert_eq!(patch.signal_url.as_deref(), Some("wss://other.example.com"));
        assert_eq!(patch.allow_clipboard, None);
    }

    #[test]
    fn new_passwords_are_checked_before_they_are_sent() {
        assert!(password_problem("short", "short", Lang::En).is_some());
        assert!(password_problem("long enough", "long enough!", Lang::En).is_some());
        assert_eq!(password_problem("long enough", "long enough", Lang::Ko), None);
    }
}
