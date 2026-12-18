//! What the controller knows and how it words it. No drawing and no I/O, so it can be tested.

use std::collections::HashSet;

use chrono::{DateTime, Datelike, TimeZone, Timelike};
use lampodesk_control::{AgentState, ConsentInfo, LogEntry, LogKind, SessionInfo, Settings, SettingsPatch, Status};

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
    input.chars().filter(|c| !c.is_whitespace() && !is_dash(*c)).collect()
}

/// Hyphens, and the dashes a document or a messenger may put in their place when an ID is
/// copied out of it.
fn is_dash(c: char) -> bool {
    matches!(c, '-' | '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2212}' | '\u{FE63}' | '\u{FF0D}')
}

/// The ID a pasted text is, when it is one whole numeric ID, grouped as it is shown.
pub fn pasted_numeric_id(pasted: &str) -> Option<String> {
    let digits = normalize_device_id(pasted);
    (digits.len() == DEVICE_ID_DIGITS && digits.bytes().all(|b| b.is_ascii_digit())).then(|| group_digits(&digits))
}

pub const DEVICE_ID_DIGITS: usize = 9;

/// Nine digits are shown grouped as `123-456-789`; anything else as it is.
pub fn format_device_id(id: &str) -> String {
    if id.len() == DEVICE_ID_DIGITS && id.bytes().all(|b| b.is_ascii_digit()) {
        group_digits(id)
    } else {
        id.to_string()
    }
}

fn group_digits(digits: &str) -> String {
    let mut grouped = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i == 3 || i == 6 {
            grouped.push('-');
        }
        grouped.push(digit);
    }
    grouped
}

/// Regroup the digits after editing the connection field.
pub fn group_id_input(input: &str) -> String {
    group_digits(&normalize_device_id(input))
}

/// Whether the controller's connection field contains a complete device ID.
pub fn plausible_device_id(input: &str) -> bool {
    let id = normalize_device_id(input);
    id.len() == DEVICE_ID_DIGITS && id.bytes().all(|b| b.is_ascii_digit())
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
        AgentState::Error if lampodesk_control::screen_recording_ready(status) => (
            lang.pick("다시 시작 중", "Restarting"),
            lang.pick("화면 기록이 허용되어 에이전트를 다시 시작합니다.", "Screen recording allowed. Restarting the agent.").to_string(),
        ),
        AgentState::Error if lampodesk_control::screen_recording_blocked(status) => (
            lang.pick("화면 기록 권한 필요", "Screen recording required"),
            screen_recording_help(status, lang).to_string(),
        ),
        AgentState::Error => (
            lang.pick("공유할 수 없음", "Cannot share"),
            status.detail.as_deref().map(|d| failure_text(d, lang)).unwrap_or_else(|| lang.pick("원인을 알 수 없습니다.", "Unknown reason.").to_string()),
        ),
    }
}

pub fn screen_recording_help(status: &Status, lang: Lang) -> &'static str {
    use lampodesk_control::{SCREEN_RECORDING_REQUIRED, SCREEN_RECORDING_RESTART};
    if status.detail.as_deref().is_some_and(|s| s.ends_with(SCREEN_RECORDING_REQUIRED)) {
        lang.pick(
            "시스템 설정 > 개인정보 보호 및 보안 > 화면 및 시스템 오디오 녹음에서 lampodesk를 허용해 주세요. 에이전트가 자동으로 다시 시작됩니다.",
            SCREEN_RECORDING_REQUIRED,
        )
    } else {
        lang.pick("시스템 설정에서 화면 기록 권한을 확인한 뒤 에이전트를 다시 시작해 주세요.", SCREEN_RECORDING_RESTART)
    }
}

/// What the viewer, the agent, the host or the signaling server said went wrong, in the
/// controller's language. They say it in English, as a line for a terminal; the ones a person
/// meets are told in Korean here, and any other is shown as it came.
pub fn failure_text(text: &str, lang: Lang) -> String {
    if lang == Lang::En {
        return text.to_string();
    }
    const KNOWN: &[(&str, &str)] = &[
        ("enter a private IPv4 address or leave it empty", "내부망 IPv4 주소를 입력하거나 칸을 비워 주세요."),
        ("reload the enrolled server before editing its LAN address", "등록된 서버가 변경됐습니다. 설정을 다시 열고 내부 IP를 입력해 주세요."),
        ("only serves apps that have its connection code", "이 서버는 연결 코드를 등록한 앱만 받습니다. 서버 관리자에게 연결 코드를 받아 등록해 주세요."),
        ("does not accept this app's key", "서버가 이 앱의 키를 받지 않습니다. 키가 폐기되었거나 다른 서버의 연결 코드입니다. 서버 관리자에게 새 연결 코드를 받아 주세요."),
        ("key belongs to another device", "이 연결 코드는 다른 기기에 등록되어 있습니다. 기기마다 연결 코드가 따로 필요합니다. 서버 관리자에게 새 코드를 받아 주세요."),
        ("device is not authorized by the signaling server", "서버가 이 기기를 허가하지 않았습니다. 서버 관리자에게 문의해 주세요."),
        ("does not support device authentication", "시그널링 서버가 기기 인증을 지원하지 않습니다. 서버를 업데이트해야 합니다."),
        ("refuses connections made from web pages", "서버가 웹 페이지에서 건 연결을 받지 않습니다."),
        ("person at the host declined", "상대 PC에서 접속을 거부했습니다."),
        ("nobody at the host answered", "상대 PC에서 시간 안에 응답하지 않아 거절되었습니다."),
        ("too many failed attempts", "접속 시도가 너무 많이 실패했습니다. 잠시 뒤에 다시 시도해 주세요."),
        ("incompatible remote protocol", "상대 PC와 앱 버전이 맞지 않습니다. 양쪽 앱을 모두 업데이트해 주세요."),
        ("host could not prove its own device identity", "상대 PC가 자기 기기를 증명하지 못했습니다."),
        ("host device code changed", "상대 PC의 기기 코드가 달라져 접속을 중단했습니다."),
        ("host is offline or unknown", "상대 PC가 꺼져 있거나 없는 ID입니다."),
        ("host is busy", "상대 PC가 다른 접속을 처리하는 중입니다. 잠시 뒤에 다시 시도해 주세요."),
        ("device id is owned by another host", "이 ID는 다른 PC가 쓰고 있습니다."),
        ("no room for another machine", "서버에 새 기기를 등록할 자리가 없습니다."),
        ("device registration is no longer valid", "서버의 기기 등록이 더는 유효하지 않습니다. 다시 접속해 주세요."),
        ("signaling server did not answer", "시그널링 서버가 응답하지 않습니다."),
        ("signaling server closed the connection", "시그널링 서버가 연결을 끊었습니다."),
        ("could not reach the host", "상대 PC에 닿지 못했습니다(연결 시간 초과)."),
        ("connection to the host was lost", "상대 PC와의 연결이 끊겼습니다."),
        ("host ended the connection before", "상대 PC가 접속을 마치기 전에 연결을 끝냈습니다."),
        ("host closed the connection before", "상대 PC가 접속을 마치기 전에 연결을 끝냈습니다."),
        ("video from the host could not be read", "상대 PC의 화면을 읽지 못했습니다."),
    ];
    KNOWN.iter().find(|(english, _)| text.contains(english)).map_or_else(|| text.to_string(), |(_, korean)| korean.to_string())
}

/// The settings screen's working copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsDraft {
    pub signal_url: String,
    pub signal_lan_ip: String,
    pub allow_input: bool,
    pub allow_clipboard: bool,
    pub allow_file_transfer: bool,
    pub require_consent: bool,
    pub fps: u32,
}

impl SettingsDraft {
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            signal_url: settings.signal_url.clone(),
            signal_lan_ip: settings.signal_lan_ip.clone().unwrap_or_default(),
            allow_input: settings.allow_input,
            allow_clipboard: settings.allow_clipboard,
            allow_file_transfer: settings.allow_file_transfer,
            require_consent: settings.require_consent,
            fps: settings.fps,
        }
    }

    /// Only what differs from `saved`, so that saving an untouched form changes nothing and
    /// disconnects nobody.
    pub fn changes_from(&self, saved: &Settings) -> Option<SettingsPatch> {
        let url = self.signal_url.trim();
        let patch = SettingsPatch {
            signal_url: (url != saved.signal_url).then(|| url.to_string()),
            signal_lan_ip: saved.signal_lan_ip.as_deref().and_then(|old| {
                let ip = self.signal_lan_ip.trim();
                (url == saved.signal_url && ip != old).then(|| (url.to_owned(), ip.to_owned()))
            }),
            allow_input: (self.allow_input != saved.allow_input).then_some(self.allow_input),
            allow_clipboard: (self.allow_clipboard != saved.allow_clipboard).then_some(self.allow_clipboard),
            allow_file_transfer: (self.allow_file_transfer != saved.allow_file_transfer)
                .then_some(self.allow_file_transfer),
            require_consent: (self.require_consent != saved.require_consent).then_some(self.require_consent),
            fps: (self.fps != saved.fps).then_some(self.fps),
        };
        (patch != SettingsPatch::default()).then_some(patch)
    }
}

/// What stands in the place of this machine's ID while it has none to show: the agent tells
/// the ID once the signaling server has taken it, since one it only drew may still be changed.
pub fn id_pending_note(sharing: bool, lang: Lang) -> &'static str {
    if sharing {
        lang.pick("서버에 연결하면 ID가 표시됩니다.", "The ID shows once the server is reached.")
    } else {
        lang.pick("원격 접속 받기를 켜면 ID가 정해집니다.", "Turn on accepting connections to get an ID.")
    }
}

/// What to say under the frame rates when the display shows fewer pictures a second than the
/// one chosen: the host then sends what the display shows.
pub fn fps_note(fps: u32, display_hz: Option<u32>, lang: Lang) -> Option<String> {
    let hz = display_hz.filter(|&hz| !lampodesk_control::display_shows(fps, Some(hz)))?;
    Some(match lang {
        Lang::Ko => format!("이 PC의 화면은 초당 {hz}번 바뀌어서, {fps}을 골라도 {hz}으로 보냅니다."),
        Lang::En => format!("This display is refreshed {hz} times a second, so {hz} are sent even with {fps} chosen."),
    })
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

/// Which lines of the connection log are shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFilter {
    All,
    /// Viewers that got in.
    Connected,
    /// Attempts that did not.
    Refused,
    /// Files that viewers sent.
    Files,
}

impl LogFilter {
    pub fn admits(self, entry: &LogEntry) -> bool {
        match self {
            LogFilter::All => true,
            LogFilter::Connected => entry.kind == LogKind::Session,
            LogFilter::Refused => !matches!(entry.kind, LogKind::Session | LogKind::FileReceived | LogKind::FileGiven),
            LogFilter::Files => matches!(entry.kind, LogKind::FileReceived | LogKind::FileGiven),
        }
    }
}

/// How a result is coloured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Good,
    Bad,
    Quiet,
}

/// One line of the connection log, worded for the screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRow {
    pub when: String,
    pub address: String,
    pub result: String,
    pub tone: Tone,
    pub duration: String,
    /// Why a session ended, in the host's words.
    pub note: Option<String>,
}

/// `Today 14:36`, `Yesterday 21:40`, then the date; the year only when it is not this one.
pub fn format_when<Tz: TimeZone>(at: &DateTime<Tz>, now: &DateTime<Tz>, lang: Lang) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let (day, today) = (at.date_naive(), now.date_naive());
    let time = format!("{:02}:{:02}", at.hour(), at.minute());
    match (today - day).num_days() {
        0 => format!("{} {time}", lang.pick("오늘", "Today")),
        1 => format!("{} {time}", lang.pick("어제", "Yesterday")),
        _ if day.year() == today.year() => match lang {
            Lang::Ko => format!("{}월 {}일 {time}", day.month(), day.day()),
            Lang::En => format!("{} {} {time}", day.day(), MONTHS[day.month0() as usize]),
        },
        _ => format!("{:04}-{:02}-{:02} {time}", day.year(), day.month(), day.day()),
    }
}

/// A length of time to the precision a person cares about.
pub fn format_duration(secs: u64, lang: Lang) -> String {
    let (hours, minutes) = (secs / 3600, secs % 3600 / 60);
    match lang {
        Lang::Ko if hours > 0 && minutes > 0 => format!("{hours}시간 {minutes}분"),
        Lang::Ko if hours > 0 => format!("{hours}시간"),
        Lang::Ko if minutes > 0 => format!("{minutes}분"),
        Lang::Ko => format!("{secs}초"),
        Lang::En if hours > 0 && minutes > 0 => format!("{hours} h {minutes} min"),
        Lang::En if hours > 0 => format!("{hours} h"),
        Lang::En if minutes > 0 => format!("{minutes} min"),
        Lang::En => format!("{secs} s"),
    }
}

/// Words one log entry. `now` also says which time zone the times are shown in.
pub fn log_row<Tz: TimeZone>(entry: &LogEntry, now: &DateTime<Tz>, lang: Lang) -> LogRow {
    // A time the calendar can hold but only just (the last hours it reaches) makes the library
    // panic when asked for its date. Nothing real is anywhere near; a time past the year 9999 is
    // shown as the number it is.
    const LATEST: i64 = 253_402_300_799;
    let when = match i64::try_from(entry.at_unix)
        .ok()
        .filter(|at| *at <= LATEST)
        .and_then(|at| now.timezone().timestamp_opt(at, 0).single())
    {
        Some(at) => format_when(&at, now, lang),
        None => entry.at_unix.to_string(),
    };
    let dash = || "-".to_string();
    let (result, tone, duration) = match entry.kind {
        LogKind::Session => {
            let duration = if entry.ongoing {
                let so_far = u64::try_from(now.timestamp()).unwrap_or(0).saturating_sub(entry.at_unix);
                match lang {
                    Lang::Ko => format!("진행 중 ({})", format_duration(so_far, lang)),
                    Lang::En => format!("Still on ({})", format_duration(so_far, lang)),
                }
            } else {
                match entry.ended_unix {
                    Some(ended) => format_duration(ended.saturating_sub(entry.at_unix), lang),
                    None => lang.pick("알 수 없음", "Unknown").to_string(),
                }
            };
            (lang.pick("접속", "Connected").to_string(), Tone::Good, duration)
        }
        LogKind::AuthFailed => {
            let result = match (entry.recent_failures, lang) {
                (Some(count), Lang::Ko) if count > 1 => format!("비밀번호 실패 (최근 {count}번째)"),
                (Some(count), Lang::En) if count > 1 => format!("Wrong password (no. {count} lately)"),
                _ => lang.pick("비밀번호 실패", "Wrong password").to_string(),
            };
            (result, Tone::Bad, dash())
        }
        LogKind::ConsentDeclined => (lang.pick("수락 거부", "Turned away").to_string(), Tone::Quiet, dash()),
        LogKind::ConsentUnanswered => (lang.pick("수락 응답 없음", "Not answered").to_string(), Tone::Quiet, dash()),
        LogKind::FileReceived | LogKind::FileGiven => {
            // The size and the kind, where a session has its length. The name is not recorded.
            let size = format_size(entry.bytes.unwrap_or(0));
            let size = match entry.file_kind.as_deref().filter(|kind| !kind.is_empty()) {
                Some(kind) => format!("{size} · {kind}"),
                None => size,
            };
            let (done, failed) = if entry.kind == LogKind::FileGiven {
                (lang.pick("파일 줌", "File given"), lang.pick("파일 주기 실패", "File not given"))
            } else {
                (lang.pick("파일 받음", "File received"), lang.pick("파일 받기 실패", "File not received"))
            };
            match entry.reason {
                None => (done.to_string(), Tone::Good, size),
                Some(_) => (failed.to_string(), Tone::Bad, size),
            }
        }
        LogKind::UpdateRequired => (lang.pick("버전 불일치 · 양쪽 앱 업데이트 필요", "Version mismatch · update both apps").into(), Tone::Quiet, dash()),
        LogKind::Other => (lang.pick("기타", "Other").to_string(), Tone::Quiet, dash()),
    };
    // Shown when the pointer rests on the row: why it ended or failed, or what tells this file
    // from any other.
    let note = match (&entry.reason, &entry.sha256) {
        (Some(reason), _) => Some(reason.clone()),
        (None, Some(sha256)) => Some(format!("SHA-256 {sha256}")),
        (None, None) => None,
    };
    let note = if let Some(device) = &entry.device {
        let code = lampodesk_trust::device_code(&device.key).unwrap_or_default();
        let details = format!("{} · {} · {code}", device.name, device.os);
        Some(match note { Some(reason) => format!("{details}\n{reason}"), None => details })
    } else { note };
    LogRow { when, address: entry.address.clone(), result, tone, duration, note }
}

/// A number of bytes as a person reads it: `812 B`, `3.4 KB`, `1.2 MB`, `2.5 GB`.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut size = bytes as f64 / 1024.0;
    let mut unit = 0;
    while size >= 1024.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    format!("{size:.1} {}", UNITS[unit])
}

/// How long a request to connect has to be on screen before its buttons take a click.
///
/// The window comes to the front by itself, under wherever the pointer happens to be, and when
/// one request is answered the next one appears in the same place with "Allow" where "Allow"
/// was. A click meant for something else, or the second half of a double click, would let a
/// viewer in that nobody looked at.
pub const CONSENT_ARMING: std::time::Duration = std::time::Duration::from_millis(1000);

/// Whether a request that has been showing for `shown` may be answered yet.
pub fn consent_armed(shown: std::time::Duration) -> bool {
    shown >= CONSENT_ARMING
}

/// The viewers that connected since the last look.
///
/// `known` is who was connected then. `None` means nothing has been heard from this agent yet,
/// and whoever is connected at that first look is not news: the controller has only just
/// started, or has just found its agent again, and its window shows them.
pub fn newly_connected(known: &mut Option<HashSet<String>>, status: Option<&Status>) -> Vec<SessionInfo> {
    let Some(status) = status else {
        *known = None;
        return Vec::new();
    };
    let new = match known.as_ref() {
        Some(before) => status.sessions.iter().filter(|s| !before.contains(&s.session)).cloned().collect(),
        None => Vec::new(),
    };
    *known = Some(status.sessions.iter().map(|s| s.session.clone()).collect());
    new
}

/// The title and the line of a notification that a viewer has connected.
pub fn session_notice(session: &SessionInfo, lang: Lang) -> (&'static str, String) {
    let title = lang.pick("원격 접속 시작", "Remote session started");
    let address = session.address.trim();
    let body = match (lang, address.is_empty()) {
        (Lang::Ko, false) => format!("{address}에서 이 PC에 접속했습니다. 트레이 아이콘의 메뉴에서 끊을 수 있습니다."),
        (Lang::Ko, true) => "다른 PC에서 이 PC에 접속했습니다. 트레이 아이콘의 메뉴에서 끊을 수 있습니다.".to_string(),
        (Lang::En, false) => format!("{address} is connected to this machine. The tray icon's menu can disconnect it."),
        (Lang::En, true) => "Another machine is connected to this one. The tray icon's menu can disconnect it.".to_string(),
    };
    (title, body)
}

/// Seconds left to answer a waiting viewer before the host refuses it.
pub fn seconds_left(request: &ConsentInfo, now_unix: u64) -> u64 {
    request.expires_unix.saturating_sub(now_unix)
}

/// What a viewer that is let in may do, as the settings stand.
pub fn granted(settings: &Settings, lang: Lang) -> Vec<&'static str> {
    let mut list = vec![lang.pick("이 PC의 화면 보기", "See this machine's screen")];
    if settings.allow_input {
        list.push(lang.pick("마우스와 키보드 조작", "Use the mouse and keyboard"));
    }
    if settings.allow_clipboard {
        list.push(lang.pick("복사한 텍스트 주고받기", "Exchange copied text"));
    }
    if settings.allow_file_transfer {
        list.push(lang.pick("이 PC로 파일 보내기", "Send files to this machine"));
    }
    list
}

/// How far back [`recent_failures`] looks: ten minutes.
pub const RECENT_FAILURE_WINDOW_SECS: u64 = 600;
/// Fewer failed attempts than this are a typing mistake, not something to warn about.
const FAILURES_WORTH_A_WARNING: usize = 3;

/// Failed attempts in the last ten minutes, when there are enough to warn about: how many, and
/// from how many addresses.
pub fn recent_failures(entries: &[LogEntry], now_unix: u64) -> Option<(usize, usize)> {
    let since = now_unix.saturating_sub(RECENT_FAILURE_WINDOW_SECS);
    let mut addresses: Vec<&str> = entries
        .iter()
        .filter(|e| e.kind == LogKind::AuthFailed && e.at_unix >= since)
        .map(|e| e.address.as_str())
        .collect();
    let count = addresses.len();
    addresses.sort_unstable();
    addresses.dedup();
    (count >= FAILURES_WORTH_A_WARNING).then_some((count, addresses.len()))
}

/// Whether what was typed can be a connection code, so that the button is not offered for a
/// stray word. Whether it is one is for the agent to say.
pub fn looks_like_connection_code(text: &str) -> bool {
    // Spaces and line ends are not part of a code; a mail program may have put some in.
    let text: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    text.len() > 40 && text.starts_with("LD1.")
}

/// The agent's version when it is not this controller's own: `None` with no agent, and when
/// the two are the same build, which is how an installation is meant to be.
pub fn other_version<'a>(agent: Option<&'a str>, own: &str) -> Option<&'a str> {
    agent.filter(|version| !version.is_empty() && *version != own)
}

#[cfg(test)]
mod tests {
    use chrono::FixedOffset;
    use lampodesk_control::Mode;

    #[test]
    fn the_agents_version_is_said_only_when_it_is_another() {
        assert_eq!(other_version(Some("1.0.1"), "1.0.1"), None);
        assert_eq!(other_version(Some("1.0.0"), "1.0.1"), Some("1.0.0"));
        assert_eq!(other_version(Some("1.0.1+20261211"), "1.0.1"), Some("1.0.1+20261211"));
        assert_eq!(other_version(None, "1.0.1"), None);
        assert_eq!(other_version(Some(""), "1.0.1"), None);
    }

    use super::*;

    #[test]
    fn what_went_wrong_is_told_in_the_controllers_language() {
        let refused = "the host refused the connection: the person at the host declined the connection";
        assert_eq!(failure_text(refused, Lang::Ko), "상대 PC에서 접속을 거부했습니다.");
        assert_eq!(failure_text(refused, Lang::En), refused);
        let key = "this server does not accept this app's key: it was revoked, or the connection code is for another server. Ask the administrator for a new code";
        assert!(failure_text(key, Lang::Ko).contains("새 연결 코드"));
        // What is not known is shown as it came rather than hidden.
        assert_eq!(failure_text("something new", Lang::Ko), "something new");
    }

    /// 2026-11-26 14:40 in Seoul.
    fn now() -> DateTime<FixedOffset> {
        FixedOffset::east_opt(9 * 3600).unwrap().with_ymd_and_hms(2026, 11, 26, 14, 40, 0).unwrap()
    }

    fn at(hours_ago: i64, minutes_ago: i64) -> u64 {
        (now().timestamp() - hours_ago * 3600 - minutes_ago * 60) as u64
    }

    fn entry(kind: LogKind, at_unix: u64) -> LogEntry {
        LogEntry {
            device: None,
            kind,
            at_unix,
            address: "203.0.113.24".into(),
            ongoing: false,
            ended_unix: None,
            reason: None,
            recent_failures: None,
            bytes: None,
            file_kind: None,
            sha256: None,
        }
    }

    #[test]
    fn a_file_is_worded_by_its_size_and_kind_and_never_a_name() {
        let whole = LogEntry {
            bytes: Some(3_565_158),
            file_kind: Some("pdf".into()),
            sha256: Some("ab".repeat(32)),
            ..entry(LogKind::FileReceived, at(0, 5))
        };
        let row = log_row(&whole, &now(), Lang::Ko);
        assert_eq!((row.result.as_str(), row.tone, row.duration.as_str()), ("파일 받음", Tone::Good, "3.4 MB · pdf"));
        assert_eq!(row.note, Some(format!("SHA-256 {}", "ab".repeat(32))));
        // One that did not arrive: what did, and why.
        let cut = LogEntry {
            bytes: Some(512),
            file_kind: Some(String::new()),
            reason: Some("cancelled".into()),
            ..entry(LogKind::FileReceived, at(0, 5))
        };
        let row = log_row(&cut, &now(), Lang::En);
        assert_eq!((row.result.as_str(), row.tone, row.duration.as_str()), ("File not received", Tone::Bad, "512 B"));
        assert_eq!(row.note.as_deref(), Some("cancelled"));
        // A file of this machine the viewer took, worded the same way the other way round.
        let given = log_row(&LogEntry { kind: LogKind::FileGiven, ..whole.clone() }, &now(), Lang::Ko);
        assert_eq!((given.result.as_str(), given.tone, given.duration.as_str()), ("파일 줌", Tone::Good, "3.4 MB · pdf"));
        let not_given = log_row(&LogEntry { kind: LogKind::FileGiven, ..cut.clone() }, &now(), Lang::Ko);
        assert_eq!((not_given.result.as_str(), not_given.tone), ("파일 주기 실패", Tone::Bad));
        assert!(LogFilter::Files.admits(&LogEntry { kind: LogKind::FileGiven, ..whole.clone() }));
        assert!(!LogFilter::Refused.admits(&LogEntry { kind: LogKind::FileGiven, ..whole.clone() }));
        // An agent that says less than it might.
        let bare = log_row(&entry(LogKind::FileReceived, at(0, 5)), &now(), Lang::En);
        assert_eq!((bare.duration.as_str(), bare.note), ("0 B", None));

        for (bytes, text) in [(0, "0 B"), (1023, "1023 B"), (1024, "1.0 KB"), (1_572_864, "1.5 MB"), (5 << 30, "5.0 GB"), (u64::MAX, "16777216.0 TB")] {
            assert_eq!(format_size(bytes), text);
        }
    }

    #[test]
    fn times_read_as_today_yesterday_or_a_date() {
        let zone = now().timezone();
        let when = |y, m, d, h, min| format_when(&zone.with_ymd_and_hms(y, m, d, h, min, 0).unwrap(), &now(), Lang::Ko);
        assert_eq!(when(2026, 11, 26, 14, 36), "오늘 14:36");
        assert_eq!(when(2026, 11, 26, 0, 5), "오늘 00:05");
        assert_eq!(when(2026, 11, 25, 23, 59), "어제 23:59", "yesterday goes by the calendar, not by 24 hours");
        assert_eq!(when(2026, 11, 24, 9, 12), "11월 24일 09:12");
        assert_eq!(when(2025, 12, 31, 9, 12), "2025-12-31 09:12");
        let english = format_when(&zone.with_ymd_and_hms(2026, 9, 3, 7, 5, 0).unwrap(), &now(), Lang::En);
        assert_eq!(english, "3 Sep 07:05");
    }

    #[test]
    fn durations_are_rounded_to_what_matters() {
        assert_eq!(format_duration(0, Lang::Ko), "0초");
        assert_eq!(format_duration(59, Lang::Ko), "59초");
        assert_eq!(format_duration(60, Lang::Ko), "1분");
        assert_eq!(format_duration(48 * 60 + 30, Lang::Ko), "48분");
        assert_eq!(format_duration(3600, Lang::Ko), "1시간");
        assert_eq!(format_duration(2 * 3600 + 5 * 60, Lang::Ko), "2시간 5분");
        assert_eq!(format_duration(2 * 3600 + 5 * 60, Lang::En), "2 h 5 min");
        assert_eq!(format_duration(45, Lang::En), "45 s");
    }

    #[test]
    fn log_rows_say_what_happened() {
        let mut session = entry(LogKind::Session, at(0, 14));
        session.ongoing = true;
        let row = log_row(&session, &now(), Lang::Ko);
        assert_eq!((row.when.as_str(), row.result.as_str(), row.tone), ("오늘 14:26", "접속", Tone::Good));
        assert_eq!(row.duration, "진행 중 (14분)");

        session.ongoing = false;
        session.ended_unix = Some(session.at_unix + 48 * 60);
        session.reason = Some("viewer disconnected".into());
        let row = log_row(&session, &now(), Lang::Ko);
        assert_eq!((row.duration.as_str(), row.note.as_deref()), ("48분", Some("viewer disconnected")));

        // The agent stopped before the session ended.
        session.ended_unix = None;
        assert_eq!(log_row(&session, &now(), Lang::Ko).duration, "알 수 없음");

        let mut failed = entry(LogKind::AuthFailed, at(0, 5));
        failed.recent_failures = Some(1);
        let row = log_row(&failed, &now(), Lang::Ko);
        assert_eq!((row.result.as_str(), row.tone, row.duration.as_str()), ("비밀번호 실패", Tone::Bad, "-"));
        failed.recent_failures = Some(4);
        assert_eq!(log_row(&failed, &now(), Lang::Ko).result, "비밀번호 실패 (최근 4번째)");

        let newer = entry(LogKind::Other, at(30, 0));
        let row = log_row(&newer, &now(), Lang::En);
        assert_eq!((row.when.as_str(), row.result.as_str(), row.tone), ("Yesterday 08:40", "Other", Tone::Quiet));
    }

    #[test]
    fn the_log_filter_separates_those_who_got_in_from_those_who_did_not() {
        let (session, failed, other) =
            (entry(LogKind::Session, 1), entry(LogKind::AuthFailed, 2), entry(LogKind::Other, 3));
        assert!([&session, &failed, &other].iter().all(|e| LogFilter::All.admits(e)));
        assert!(LogFilter::Connected.admits(&session) && !LogFilter::Connected.admits(&failed));
        assert!(!LogFilter::Refused.admits(&session) && LogFilter::Refused.admits(&failed));
        assert!(LogFilter::Refused.admits(&other));
        // A file is neither: it has a filter of its own.
        let file = entry(LogKind::FileReceived, 4);
        assert!(LogFilter::All.admits(&file) && LogFilter::Files.admits(&file));
        assert!(!LogFilter::Connected.admits(&file) && !LogFilter::Refused.admits(&file));
        assert!(!LogFilter::Files.admits(&session) && !LogFilter::Files.admits(&failed));
    }

    #[test]
    fn a_burst_of_failed_attempts_is_worth_a_warning() {
        let now_unix = now().timestamp() as u64;
        let failed_at = |minutes_ago, address: &str| LogEntry { address: address.into(), ..entry(LogKind::AuthFailed, at(0, minutes_ago)) };
        let two = [failed_at(1, "198.51.100.7"), failed_at(2, "198.51.100.7"), entry(LogKind::Session, at(0, 1))];
        assert_eq!(recent_failures(&two, now_unix), None, "a couple of slips are not an attack");

        let burst = [
            failed_at(1, "198.51.100.7"),
            failed_at(2, "198.51.100.7"),
            failed_at(3, "198.51.100.9"),
            failed_at(11, "198.51.100.9"),
        ];
        assert_eq!(recent_failures(&burst, now_unix), Some((3, 2)), "the one from eleven minutes ago is not counted");
        assert_eq!(recent_failures(&burst, now_unix + 3600), None, "and the warning goes away on its own");
    }

    fn status(state: AgentState) -> Status {
        Status {
            state,
            detail: None,
            device_id: "123456789".into(),
            signal_url: "wss://signal.example.com".into(),
            sharing: state != AgentState::Off,
            host_supported: true,
            sessions: Vec::new(),
            consent_requests: Vec::new(),
            agent_version: "0.1.0".into(),
            mode: Mode::User,
            elevated: false,
        }
    }

    fn connected(ids: &[&str]) -> Status {
        let mut status = status(AgentState::InSession);
        status.sessions =
            ids.iter().map(|id| SessionInfo { session: id.to_string(), address: format!("203.0.113.{id}"), started_unix: 1 }).collect();
        status
    }

    #[test]
    fn a_viewer_is_news_once_and_only_if_it_came_while_watching() {
        let mut known = None;
        // Whoever is there when the controller starts is on its window, not in a notification.
        assert!(newly_connected(&mut known, Some(&connected(&["1"]))).is_empty());
        assert!(newly_connected(&mut known, Some(&connected(&["1"]))).is_empty());

        let new = newly_connected(&mut known, Some(&connected(&["1", "2", "3"])));
        assert_eq!(new.iter().map(|s| s.session.as_str()).collect::<Vec<_>>(), ["2", "3"]);
        assert!(newly_connected(&mut known, Some(&connected(&["1", "2", "3"]))).is_empty(), "said once");

        // One leaving is not news; one coming back under a new session is.
        assert!(newly_connected(&mut known, Some(&connected(&["3"]))).is_empty());
        assert_eq!(newly_connected(&mut known, Some(&connected(&["3", "4"]))).len(), 1);

        // After losing the agent nothing is known again, so the first look is quiet again.
        assert!(newly_connected(&mut known, None).is_empty());
        assert!(newly_connected(&mut known, Some(&connected(&["5"]))).is_empty());
        assert_eq!(newly_connected(&mut known, Some(&connected(&["5", "6"]))).len(), 1);
    }

    #[test]
    fn the_notice_names_the_address_when_there_is_one() {
        let mut session = SessionInfo { session: "s".into(), address: " 203.0.113.24 ".into(), started_unix: 1 };
        let (title, body) = session_notice(&session, Lang::Ko);
        assert_eq!(title, "원격 접속 시작");
        assert!(body.starts_with("203.0.113.24에서 이 PC에 접속했습니다."), "{body}");
        assert!(session_notice(&session, Lang::En).1.starts_with("203.0.113.24 is connected"));
        session.address.clear();
        assert!(session_notice(&session, Lang::Ko).1.starts_with("다른 PC에서"));
        assert!(session_notice(&session, Lang::En).1.starts_with("Another machine"));
    }

    #[test]
    fn the_button_for_a_connection_code_waits_for_something_like_one() {
        assert!(!looks_like_connection_code(""));
        assert!(!looks_like_connection_code("LD1."));
        assert!(!looks_like_connection_code("wss://signal.example.com"));
        assert!(looks_like_connection_code(&format!("LD1.{}\n {}", "a".repeat(30), "b".repeat(30))), "wrapped by a mail program");
        assert!(!looks_like_connection_code(&format!("LD2.{}", "a".repeat(60))));
        assert!(looks_like_connection_code(&format!("  LD1.{}\n", "a".repeat(60))));
    }

    fn saved() -> Settings {
        Settings {
            signal_url: "wss://signal.example.com".into(),
            signal_lan_ip: None,
            allow_input: true,
            allow_clipboard: true,
            allow_file_transfer: false,
            require_consent: false,
            enrolled: false,
            fps: 60,
            display_hz: None,
        }
    }

    #[test]
    fn a_machine_without_an_id_yet_is_told_how_it_gets_one() {
        for lang in [Lang::Ko, Lang::En] {
            assert_ne!(id_pending_note(true, lang), id_pending_note(false, lang));
        }
        assert!(id_pending_note(false, Lang::Ko).contains("원격 접속 받기"));
    }

    #[test]
    fn the_frame_rate_is_saved_only_when_it_was_changed() {
        let mut draft = SettingsDraft::from_settings(&saved());
        assert_eq!(draft.changes_from(&saved()), None);
        draft.fps = 120;
        assert_eq!(draft.changes_from(&saved()), Some(SettingsPatch { fps: Some(120), ..Default::default() }));
        // What the display shows is read from the machine, not a setting: it changes nothing.
        let another_display = Settings { display_hz: Some(144), ..saved() };
        assert_eq!(SettingsDraft::from_settings(&another_display).changes_from(&saved()), None);
    }

    #[test]
    fn what_the_frame_rate_card_says_follows_the_display() {
        // The display shows less than was saved: said, with what is sent instead.
        let note = fps_note(120, Some(60), Lang::Ko).unwrap();
        assert!(note.contains("60"), "{note}");
        // It shows as much, or does not tell: nothing to say.
        assert_eq!(fps_note(120, Some(120), Lang::Ko), None);
        assert_eq!(fps_note(60, Some(59), Lang::En), None);
        assert_eq!(fps_note(120, None, Lang::En), None);
    }

    #[test]
    fn a_waiting_viewer_is_told_what_it_would_get_and_how_long_is_left() {
        let request = ConsentInfo { previously_connected: false, device: None, session: "s".into(), address: "203.0.113.24".into(), expires_unix: 1_030 };
        assert_eq!(seconds_left(&request, 1_000), 30);
        assert_eq!(seconds_left(&request, 1_029), 1);
        assert_eq!(seconds_left(&request, 1_100), 0, "never negative once the time has passed");

        assert_eq!(granted(&saved(), Lang::En).len(), 3, "the screen, input and the clipboard; not files");
        let view_only = Settings { allow_input: false, allow_clipboard: false, ..saved() };
        assert_eq!(granted(&view_only, Lang::Ko), vec!["이 PC의 화면 보기"]);
    }

    #[test]
    fn a_request_takes_no_click_in_its_first_second_and_times_beyond_the_calendar_do_not_panic() {
        use std::time::Duration;
        assert!(!consent_armed(Duration::ZERO));
        assert!(!consent_armed(Duration::from_millis(999)));
        assert!(consent_armed(CONSENT_ARMING));

        for at_unix in [u64::MAX, i64::MAX as u64, 253_402_300_800, 8_210_298_412_799] {
            let row = log_row(&entry(LogKind::Session, at_unix), &now(), Lang::Ko);
            assert_eq!(row.when, at_unix.to_string());
        }
        // The latest time that is still shown as a date is, without a panic; and an ordinary far
        // one reads as its year.
        let _ = log_row(&entry(LogKind::Session, 253_402_300_799), &now(), Lang::Ko);
        assert!(log_row(&entry(LogKind::Session, 4_102_444_800), &now(), Lang::Ko).when.contains("2100"));
    }

    #[test]
    fn asking_for_consent_is_sent_only_when_it_changed() {
        let mut draft = SettingsDraft::from_settings(&saved());
        draft.require_consent = true;
        assert_eq!(
            draft.changes_from(&saved()),
            Some(SettingsPatch { require_consent: Some(true), ..Default::default() })
        );
    }

    #[test]
    fn refused_consent_reads_as_such_in_the_log() {
        let declined = log_row(&entry(LogKind::ConsentDeclined, at(0, 3)), &now(), Lang::Ko);
        assert_eq!((declined.result.as_str(), declined.tone, declined.duration.as_str()), ("수락 거부", Tone::Quiet, "-"));
        let unanswered = log_row(&entry(LogKind::ConsentUnanswered, at(0, 3)), &now(), Lang::Ko);
        assert_eq!(unanswered.result, "수락 응답 없음");
        assert!(LogFilter::Refused.admits(&entry(LogKind::ConsentDeclined, 1)));
    }

    #[test]
    fn device_ids_are_normalised_and_grouped() {
        assert_eq!(normalize_device_id(" 123-456 789 "), "123456789");
        // Dashes that come with an ID copied out of a document or a chat.
        for copied in ["123–456–789", "123—456—789", "123－456－789", "123‐456‐789", "123−456−789", "123-456-789\r\n"] {
            assert_eq!(normalize_device_id(copied), "123456789", "{copied:?}");
            assert_eq!(group_id_input(copied), "123-456-789", "{copied:?}");
        }
        assert_eq!(pasted_numeric_id("123–123–123"), Some("123-123-123".into()));
        assert_eq!(pasted_numeric_id("12345"), None);
        assert_eq!(pasted_numeric_id("office-pc"), None);
        assert_eq!(format_device_id("123456789"), "123-456-789");
        assert_eq!(format_device_id("office-pc"), "office-pc");
        assert!(plausible_device_id("123-456-789"));
        assert!(!plausible_device_id("123-456-78"));
        assert!(!plausible_device_id("1234567890"));
        assert!(!plausible_device_id("office-pc"));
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
        assert_eq!(describe_state(&failed, Lang::Ko).1, "이 ID는 다른 PC가 쓰고 있습니다.");
        assert_eq!(describe_state(&failed, Lang::En).1, "device id is owned by another host");
    }

    #[test]
    fn lan_address_is_only_saved_for_the_displayed_server() {
        let saved = Settings { enrolled: true, signal_lan_ip: Some(String::new()), ..saved() };
        let mut draft = SettingsDraft::from_settings(&saved);
        assert!(draft.changes_from(&saved).is_none());
        draft.signal_lan_ip = " 10.0.0.4 ".into();
        assert_eq!(draft.changes_from(&saved).unwrap().signal_lan_ip,
            Some((saved.signal_url.clone(), "10.0.0.4".into())));
        draft.signal_url = "wss://other.example".into();
        assert!(draft.changes_from(&saved).unwrap().signal_lan_ip.is_none());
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
