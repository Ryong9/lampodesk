//! Message definitions and their one-line JSON encoding.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Version of this control protocol. `hello` must name the same number.
pub const PROTOCOL: u32 = 1;
/// Longest line either end accepts.
pub const MAX_LINE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    /// Sharing is switched off. The agent only waits for commands.
    Off,
    /// Reaching, or retrying, the signaling server.
    Connecting,
    /// Registered and ready for a viewer.
    Waiting,
    /// At least one authenticated viewer is connected.
    InSession,
    /// Sharing is on but cannot work; `detail` says why.
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Runs as the logged-in user.
    User,
    /// Runs as a system service; changing settings needs administrator rights.
    Service,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloReply {
    pub protocol: u32,
    pub agent_version: String,
    pub mode: Mode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session: String,
    /// The viewer's address as the host sees it; may be a NAT's or a relay's.
    pub address: String,
    /// Seconds since the Unix epoch.
    pub started_unix: u64,
}

/// A viewer that proved the password and waits for the person at this machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsentInfo {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub previously_connected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<lampodesk_trust::Device>,
    pub session: String,
    /// The viewer's address as the host sees it; may be a NAT's or a relay's.
    pub address: String,
    /// When the host stops waiting and refuses, in seconds since the Unix epoch.
    pub expires_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub state: AgentState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// This machine's id, once the signaling server has taken it. Empty until then: an id the
    /// machine only drew may still be changed by the server, and is not shown.
    pub device_id: String,
    pub signal_url: String,
    /// Whether sharing is switched on, which is what survives a restart. `state` says how far
    /// that has got.
    pub sharing: bool,
    /// False where this build cannot share a screen at all.
    pub host_supported: bool,
    pub sessions: Vec<SessionInfo>,
    /// Viewers waiting for an `answer_consent`. The list is what is true now; the
    /// `consent_request` event only says that it changed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consent_requests: Vec<ConsentInfo>,
    pub agent_version: String,
    pub mode: Mode,
    /// The agent runs with administrator rights (on Windows: elevated, after a UAC prompt).
    /// Windows of apps that run as administrator then take a viewer's input too. Changing the
    /// settings, the password or the server then takes a client with those rights as well.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub elevated: bool,
}

/// The settings a controller may read. Secrets (the access password, the signaling token, TURN
/// credentials) are never part of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub signal_url: String,
    /// None for unsupported agents or profiles. Empty means DNS only unless overridden.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_lan_ip: Option<String>,
    pub allow_input: bool,
    pub allow_clipboard: bool,
    pub allow_file_transfer: bool,
    /// Ask the person at this machine before letting in a viewer that proved the password.
    #[serde(default)]
    pub require_consent: bool,
    /// A connection code has been entered: the server is the one the code named, and its
    /// address is not changed on its own.
    #[serde(default)]
    pub enrolled: bool,
    /// Pictures a second this machine sends at most. An agent from before this field sent 60.
    #[serde(default = "default_fps")]
    pub fps: u32,
    /// How many times a second the shared display is refreshed, where the system tells. More
    /// pictures than that cannot be sent, whatever `fps` says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_hz: Option<u32>,
}

/// The frame rates a controller offers and an agent takes.
pub const FPS_CHOICES: [u32; 3] = [30, 60, 120];

/// The frame rate of an agent that does not say.
pub const DEFAULT_FPS: u32 = 60;

fn default_fps() -> u32 {
    DEFAULT_FPS
}

/// Whether a display refreshed `display_hz` times a second can show `fps` pictures a second.
/// A display that does not tell is taken to. One that tells 59 for 59.94 shows 60.
pub fn display_shows(fps: u32, display_hz: Option<u32>) -> bool {
    display_hz.is_none_or(|hz| hz == 0 || fps <= hz + 1)
}

/// A change to some settings; absent fields stay as they are.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_url: Option<String>,
    /// (enrolled URL, private IPv4). An empty address clears the preference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_lan_ip: Option<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_input: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_clipboard: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_file_transfer: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_consent: Option<bool>,
    /// One of [`FPS_CHOICES`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
}

impl SettingsPatch {
    /// Whether the change touches who gets in, or what they may do: everything but the frame
    /// rate. An agent running with administrator rights takes those from such a client only.
    pub fn decides_access(&self) -> bool {
        self.signal_url.is_some()
            || self.signal_lan_ip.is_some()
            || self.allow_input.is_some()
            || self.allow_clipboard.is_some()
            || self.allow_file_transfer.is_some()
            || self.require_consent.is_some()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasswordReply {
    /// The new password, only when the agent generated it. This is the one time it is shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated: Option<String>,
}

/// What a connection attempt came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogKind {
    UpdateRequired,
    /// A viewer proved the password and was connected.
    Session,
    /// A viewer started authenticating and did not prove the password.
    AuthFailed,
    /// A viewer proved the password and the person at this machine said no.
    ConsentDeclined,
    /// A viewer proved the password and nobody answered in time, or the viewer left first.
    ConsentUnanswered,
    /// A viewer that was connected sent a file to this machine, or tried to.
    FileReceived,
    /// A viewer that was connected took a file of this machine, chosen at its screen, or the
    /// sending failed. Recorded as a received file is.
    FileGiven,
    /// Something a newer agent records and this build does not know.
    #[serde(other)]
    Other,
}

/// One line of the connection log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<lampodesk_trust::Device>,
    pub kind: LogKind,
    /// When the attempt was made, in seconds since the Unix epoch.
    pub at_unix: u64,
    /// The viewer's address as the host sees it; may be a NAT's or a relay's.
    pub address: String,
    /// A session that is still connected.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ongoing: bool,
    /// When a session ended. Absent while it is connected, and for one whose end was never
    /// recorded because the agent stopped first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_unix: Option<u64>,
    /// Why a session ended, or why a file did not arrive whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// For a failed attempt: how many this address has failed recently, this one included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_failures: Option<u32>,
    /// For a file: the bytes that arrived, which is all of it unless `reason` says why not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// For a file: the extension of its name, without the name. Empty when it had none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_kind: Option<String>,
    /// For a file that arrived whole: the SHA-256 of its contents, in hex. The file's name is
    /// never recorded; with this, a file can later be told to be the one that came or not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// Reply to `recent_log`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogReply {
    /// Newest first.
    pub entries: Vec<LogEntry>,
    /// How many older entries the agent keeps and did not send.
    #[serde(default)]
    pub older: u32,
}

impl LogReply {
    /// Most entries one reply carries, so that it fits in a line with room to spare. It was
    /// 200 before an entry could be a file, which made the longest entry longer.
    pub const MAX_ENTRIES: usize = 140;
    /// Longest address or reason an entry carries.
    pub const MAX_TEXT_CHARS: usize = 80;
    /// Longest kind of a file an entry carries: an extension.
    pub const MAX_KIND_CHARS: usize = 10;
    /// The length of a SHA-256 in hex.
    pub const SHA256_CHARS: usize = 64;
}

/// A page fits comfortably within the local control channel's line limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicePage {
    pub own_code: String,
    pub entries: Vec<lampodesk_trust::Seen>,
    pub next: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum TrustChange {
    TrustAndAllow { session: String, key: String },
    Select { keys: Vec<String>, enable_consent: bool },
    Edit { key: String, name: Option<String> },
    SetConsent { required: bool },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "req", rename_all = "snake_case")]
pub enum Request {
    /// Must come first on every connection.
    Hello { protocol: u32 },
    Status,
    /// Start receiving events on this connection.
    Subscribe,
    SetSharing { on: bool },
    DisconnectSession { session: String },
    /// Answer to a `consent_request` event.
    AnswerConsent { session: String, allow: bool },
    GetSettings,
    GetDevices { offset: usize },
    ChangeTrust { change: TrustChange },
    SetSettings { settings: SettingsPatch },
    /// Replaces the access password: with the given one, or with a generated one when absent.
    SetPassword {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<String>,
    },
    RecentLog,
    /// Takes a connection code handed over by a signaling server's administrator. Answers with
    /// the settings as they are afterwards.
    Enroll { code: String },
    /// Upgrade a dedicated service pipe to a single outgoing viewer signaling session.
    OpenViewer,
    /// Ends the agent: it ends every session, answers, and exits. Whether this machine shares
    /// its screen is kept for the next start. An agent from before this request answers
    /// `unknown_request`. This is also how an agent started with other rights (`run --replace`)
    /// takes over from the one that runs.
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    TrustChanged,
    UpdateRequired,
    State {
        state: AgentState,
        device_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    SessionStarted(SessionInfo),
    SessionEnded {
        session: String,
        reason: String,
    },
    /// A viewer has proven the password and waits for the person at this machine.
    ConsentRequest {
        session: String,
        address: String,
        timeout_secs: u32,
    },
    AuthFailed {
        address: String,
        recent_failures: u32,
    },
}

/// Why a request was not carried out. `code` is for programs, `message` for people.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlError {
    pub code: String,
    pub message: String,
}

impl ControlError {
    /// The line is not a request this protocol can read at all.
    pub const BAD_REQUEST: &'static str = "bad_request";
    /// A request this agent version does not know.
    pub const UNKNOWN_REQUEST: &'static str = "unknown_request";
    /// The two ends speak different protocol versions.
    pub const UNSUPPORTED_PROTOCOL: &'static str = "unsupported_protocol";
    /// Known, but this agent does not do it yet.
    pub const NOT_IMPLEMENTED: &'static str = "not_implemented";
    /// This build cannot do it on this platform.
    pub const UNSUPPORTED: &'static str = "unsupported";
    /// The values given were refused.
    pub const INVALID: &'static str = "invalid";
    /// The agent runs with administrator rights and the client does not: what was asked would
    /// let a program without those rights decide what the agent does with them.
    pub const NEEDS_ELEVATION: &'static str = "needs_elevation";
    pub const INTERNAL: &'static str = "internal";
    /// The connection to the agent went away before the reply.
    pub const DISCONNECTED: &'static str = "disconnected";

    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self { code: code.to_string(), message: message.into() }
    }
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for ControlError {}

pub fn encode_request(id: u64, request: &Request) -> String {
    let mut value = serde_json::to_value(request).expect("requests serialise");
    value.as_object_mut().expect("requests are objects").insert("id".into(), id.into());
    value.to_string()
}

/// Reads one request line. The outer error means there is no usable `id` to answer under; the
/// inner one that the request itself was not understood.
pub fn decode_request(line: &str) -> Result<(u64, Result<Request, ControlError>), ControlError> {
    let value: Value = serde_json::from_str(line)
        .map_err(|e| ControlError::new(ControlError::BAD_REQUEST, format!("not JSON: {e}")))?;
    let id = value
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| ControlError::new(ControlError::BAD_REQUEST, "missing numeric id"))?;
    let name = value.get("req").and_then(Value::as_str).unwrap_or_default().to_string();
    let request = serde_json::from_value::<Request>(value).map_err(|e| {
        // serde reports an unknown variant and a known one with bad fields the same way; tell
        // them apart so that a newer controller can see what an older agent lacks.
        if e.to_string().contains("unknown variant") {
            ControlError::new(ControlError::UNKNOWN_REQUEST, format!("unknown request '{name}'"))
        } else {
            ControlError::new(ControlError::BAD_REQUEST, format!("malformed '{name}' request: {e}"))
        }
    });
    Ok((id, request))
}

pub fn encode_response(id: u64, result: &Result<Value, ControlError>) -> String {
    match result {
        Ok(value) => json!({ "id": id, "ok": value }).to_string(),
        Err(error) => json!({ "id": id, "err": error }).to_string(),
    }
}

pub fn encode_event(event: &Event) -> String {
    serde_json::to_string(event).expect("events serialise")
}

/// What an agent can send.
#[derive(Debug, Clone, PartialEq)]
pub enum ServerLine {
    Response { id: u64, result: Result<Value, ControlError> },
    Event(Event),
    /// Something a newer agent sends that this controller does not know. Ignored.
    Unknown,
}

pub fn decode_server_line(line: &str) -> ServerLine {
    let Ok(value) = serde_json::from_str::<Value>(line) else { return ServerLine::Unknown };
    if value.get("event").is_some() {
        return serde_json::from_value(value).map(ServerLine::Event).unwrap_or(ServerLine::Unknown);
    }
    let Some(id) = value.get("id").and_then(Value::as_u64) else { return ServerLine::Unknown };
    if let Some(ok) = value.get("ok") {
        return ServerLine::Response { id, result: Ok(ok.clone()) };
    }
    match value.get("err").cloned().map(serde_json::from_value::<ControlError>) {
        Some(Ok(error)) => ServerLine::Response { id, result: Err(error) },
        _ => ServerLine::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_frame_rate_leaves_who_gets_in_alone() {
        assert!(!SettingsPatch { fps: Some(120), ..Default::default() }.decides_access());
        assert!(!SettingsPatch::default().decides_access());
        for patch in [
            SettingsPatch { signal_url: Some("wss://example.test".into()), ..Default::default() },
            SettingsPatch { signal_lan_ip: Some(("wss://example.test".into(), "10.0.0.4".into())), ..Default::default() },
            SettingsPatch { allow_input: Some(true), ..Default::default() },
            SettingsPatch { allow_clipboard: Some(true), ..Default::default() },
            SettingsPatch { allow_file_transfer: Some(true), ..Default::default() },
            SettingsPatch { require_consent: Some(false), fps: Some(60), ..Default::default() },
        ] {
            assert!(patch.decides_access(), "{patch:?}");
        }
    }

    #[test]
    fn requests_match_the_documented_lines() {
        assert_eq!(
            serde_json::from_str::<Value>(&encode_request(1, &Request::Hello { protocol: 1 })).unwrap(),
            json!({ "id": 1, "req": "hello", "protocol": 1 })
        );
        assert_eq!(
            serde_json::from_str::<Value>(&encode_request(2, &Request::SetSharing { on: true })).unwrap(),
            json!({ "id": 2, "req": "set_sharing", "on": true })
        );
        // A generated password is asked for by leaving the field out, not by sending null.
        assert_eq!(
            serde_json::from_str::<Value>(&encode_request(3, &Request::SetPassword { password: None })).unwrap(),
            json!({ "id": 3, "req": "set_password" })
        );
    }

    #[test]
    fn every_request_survives_a_round_trip() {
        let requests = [
            Request::Hello { protocol: PROTOCOL },
            Request::Status,
            Request::Subscribe,
            Request::SetSharing { on: false },
            Request::DisconnectSession { session: "abc".into() },
            Request::AnswerConsent { session: "abc".into(), allow: true },
            Request::GetSettings,
            Request::SetSettings { settings: SettingsPatch { allow_input: Some(false), ..Default::default() } },
            Request::SetPassword { password: Some("correct horse".into()) },
            Request::RecentLog,
            Request::Enroll { code: "LD1.abc".into() },
            Request::OpenViewer,
            Request::Shutdown,
        ];
        for (i, request) in requests.iter().enumerate() {
            let (id, decoded) = decode_request(&encode_request(i as u64, request)).unwrap();
            assert_eq!((id, decoded.unwrap()), (i as u64, request.clone()));
        }
    }

    #[test]
    fn unknown_fields_are_ignored_and_unknown_requests_are_named() {
        let (id, request) = decode_request(r#"{"id":7,"req":"status","added_in_v9":true}"#).unwrap();
        assert_eq!((id, request.unwrap()), (7, Request::Status));

        let (id, request) = decode_request(r#"{"id":8,"req":"teleport"}"#).unwrap();
        let error = request.unwrap_err();
        assert_eq!((id, error.code.as_str()), (8, ControlError::UNKNOWN_REQUEST));
        assert!(error.message.contains("teleport"));

        let (_, request) = decode_request(r#"{"id":9,"req":"set_sharing"}"#).unwrap();
        assert_eq!(request.unwrap_err().code, ControlError::BAD_REQUEST);
    }

    #[test]
    fn lines_without_a_usable_id_cannot_be_answered() {
        assert_eq!(decode_request("not json").unwrap_err().code, ControlError::BAD_REQUEST);
        assert_eq!(decode_request(r#"{"req":"status"}"#).unwrap_err().code, ControlError::BAD_REQUEST);
        assert_eq!(decode_request(r#"{"id":"one","req":"status"}"#).unwrap_err().code, ControlError::BAD_REQUEST);
    }

    #[test]
    fn responses_and_events_round_trip() {
        let ok = Ok(json!({ "protocol": 1 }));
        assert_eq!(decode_server_line(&encode_response(4, &ok)), ServerLine::Response { id: 4, result: ok });
        let err = Err(ControlError::new(ControlError::INVALID, "too short"));
        assert_eq!(decode_server_line(&encode_response(5, &err)), ServerLine::Response { id: 5, result: err });

        let event = Event::State { state: AgentState::Waiting, device_id: "123456789".into(), detail: None };
        assert_eq!(
            serde_json::from_str::<Value>(&encode_event(&event)).unwrap(),
            json!({ "event": "state", "state": "waiting", "device_id": "123456789" })
        );
        assert_eq!(decode_server_line(&encode_event(&event)), ServerLine::Event(event));

        let started = Event::SessionStarted(SessionInfo { session: "s".into(), address: "203.0.113.24".into(), started_unix: 5 });
        assert_eq!(decode_server_line(&encode_event(&started)), ServerLine::Event(started));
    }

    #[test]
    fn a_newer_agents_lines_do_not_break_an_older_controller() {
        assert_eq!(decode_server_line(r#"{"event":"hologram","x":1}"#), ServerLine::Unknown);
        assert_eq!(decode_server_line("garbage"), ServerLine::Unknown);
        assert_eq!(decode_server_line(r#"{"id":1}"#), ServerLine::Unknown);
    }

    #[test]
    fn log_entries_are_compact_and_tolerate_a_newer_agent() {
        let failed = LogEntry {
            device: None,
            kind: LogKind::AuthFailed,
            at_unix: 1_795_000_000,
            address: "198.51.100.7".into(),
            ongoing: false,
            ended_unix: None,
            reason: None,
            recent_failures: Some(3),
            bytes: None,
            file_kind: None,
            sha256: None,
        };
        assert_eq!(
            serde_json::to_value(&failed).unwrap(),
            json!({ "kind": "auth_failed", "at_unix": 1_795_000_000u64, "address": "198.51.100.7", "recent_failures": 3 })
        );

        // A file: what it was, never what it was called.
        let file = LogEntry {
            kind: LogKind::FileReceived,
            recent_failures: None,
            bytes: Some(3_565_158),
            file_kind: Some("pdf".into()),
            sha256: Some("ab".repeat(32)),
            ..failed.clone()
        };
        let sent = serde_json::to_value(&file).unwrap();
        assert_eq!(
            sent,
            json!({
                "kind": "file_received", "at_unix": 1_795_000_000u64, "address": "198.51.100.7",
                "bytes": 3_565_158, "file_kind": "pdf", "sha256": "ab".repeat(32),
            })
        );
        assert_eq!(serde_json::from_value::<LogEntry>(sent).unwrap(), file);
        let given = LogEntry { kind: LogKind::FileGiven, ..file.clone() };
        assert_eq!(serde_json::to_value(&given).unwrap()["kind"], "file_given");

        let reply: LogReply = serde_json::from_value(json!({
            "entries": [
                { "kind": "session", "at_unix": 10, "address": "203.0.113.24", "ongoing": true },
                { "kind": "teleported", "at_unix": 5, "address": "203.0.113.24", "by": "user" },
            ],
        }))
        .unwrap();
        assert!(reply.entries[0].ongoing);
        assert_eq!(reply.entries[1].kind, LogKind::Other);
        assert_eq!(reply.older, 0);
    }

    #[test]
    fn a_full_log_reply_fits_in_one_line() {
        let longest = "x".repeat(LogReply::MAX_TEXT_CHARS);
        let entry = LogEntry {
            device: None,
            kind: LogKind::AuthFailed,
            at_unix: u64::MAX,
            address: longest.clone(),
            ongoing: true,
            ended_unix: Some(u64::MAX),
            reason: Some(longest.clone()),
            recent_failures: Some(u32::MAX),
            bytes: Some(u64::MAX),
            file_kind: Some("x".repeat(LogReply::MAX_KIND_CHARS)),
            sha256: Some("x".repeat(LogReply::SHA256_CHARS)),
        };
        let reply = LogReply { entries: vec![entry; LogReply::MAX_ENTRIES], older: u32::MAX };
        let line = encode_response(u64::MAX, &Ok(serde_json::to_value(reply).unwrap()));
        assert!(line.len() < MAX_LINE_BYTES, "{} bytes", line.len());
    }

    #[test]
    fn an_older_agents_status_and_settings_still_read() {
        // From before consent: no `consent_requests`, no `require_consent`.
        let status: Status = serde_json::from_value(json!({
            "state": "waiting", "device_id": "123456789", "signal_url": "wss://signal.example.com",
            "sharing": true, "host_supported": true, "sessions": [], "agent_version": "0.1.0", "mode": "user",
        }))
        .unwrap();
        assert!(status.consent_requests.is_empty());
        assert!(!status.elevated, "an agent from before elevation never runs elevated");
        let settings: Settings = serde_json::from_value(json!({
            "signal_url": "wss://signal.example.com", "allow_input": true, "allow_clipboard": true,
            "allow_file_transfer": false,
        }))
        .unwrap();
        assert!(!settings.require_consent);
        assert!(!settings.enrolled, "an agent from before connection codes has none");
        // And a status with nobody waiting, from an agent that is not elevated, looks to an
        // older controller as it always did.
        let text = serde_json::to_string(&status).unwrap();
        assert!(!text.contains("consent") && !text.contains("elevated"), "{text}");
        assert_eq!(
            serde_json::from_str::<Value>(&encode_request(1, &Request::Shutdown)).unwrap(),
            json!({ "id": 1, "req": "shutdown" })
        );
    }

    #[test]
    fn settings_never_carry_secrets() {
        let text = serde_json::to_string(&Settings {
            signal_url: "wss://signal.example.com".into(),
            signal_lan_ip: None,
            allow_input: true,
            allow_clipboard: true,
            allow_file_transfer: false,
            require_consent: true,
            enrolled: true,
            fps: 120,
            display_hz: Some(120),
        })
        .unwrap();
        for secret in ["password", "token", "credential", "key", "secret"] {
            assert!(!text.contains(secret), "{text}");
        }
    }

    #[test]
    fn settings_from_an_agent_without_a_frame_rate_read_as_the_usual_one() {
        let old = r#"{"signal_url":"wss://s.example","allow_input":true,"allow_clipboard":true,"allow_file_transfer":true}"#;
        let settings: Settings = serde_json::from_str(old).unwrap();
        assert_eq!((settings.fps, settings.display_hz), (DEFAULT_FPS, None));
        // A patch that leaves the frame rate alone does not mention it, so an agent from before
        // it is not sent a field it does not know.
        let patch = SettingsPatch { allow_input: Some(false), ..Default::default() };
        assert_eq!(serde_json::to_string(&patch).unwrap(), r#"{"allow_input":false}"#);
        let patch = SettingsPatch { fps: Some(120), ..Default::default() };
        assert_eq!(serde_json::to_string(&patch).unwrap(), r#"{"fps":120}"#);
    }

    #[test]
    fn a_display_shows_what_it_is_refreshed_for() {
        assert!(display_shows(120, Some(120)) && display_shows(60, Some(120)) && display_shows(120, Some(144)));
        assert!(!display_shows(120, Some(60)));
        // 59.94 told as 59, and a display that does not tell.
        assert!(display_shows(60, Some(59)) && display_shows(120, Some(119)));
        assert!(display_shows(120, None) && display_shows(120, Some(0)));
    }
}
