//! Wire formats shared by the host, the viewer and the signaling server.
//!
//! Two independent protocols live here:
//!
//! * [`SignalMsg`] — JSON over WebSocket, spoken with the signaling server. The server is only a
//!   rendezvous point: it never sees media, input or the access password.
//! * [`Envelope`] — protobuf over WebRTC data channels, spoken peer to peer once the DTLS session
//!   is up. The structs are plain `prost` derives, so they are wire compatible with the schema in
//!   `proto/lampodesk.proto` and a browser viewer can be generated from that file later.

use serde::{Deserialize, Serialize};

pub mod h264;

pub const PROTOCOL_VERSION: u32 = 2;
pub const UPDATE_REQUIRED: &str = "incompatible remote protocol; update both the host and the viewer";

/// Data channel labels. The host creates all of them; the viewer matches on the label.
pub mod channel {
    /// Reliable, ordered: authentication, keys, buttons, clipboard, control.
    pub const CONTROL: &str = "ctl";
    /// Unordered, no retransmits: pointer motion. A late mouse position is worthless, so it must
    /// never hold back a newer one.
    pub const POINTER: &str = "ptr";
    /// Reliable, ordered: file transfer. Kept apart so a large transfer cannot delay input.
    pub const FILE: &str = "file";
}

// ───────────────────────────── signaling (JSON) ─────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum SignalMsg {
    /// host → server. `token` is a random secret created on first run; the server pins it to the
    /// device id so nobody else can register under the same id later.
    ///
    /// The id is one the host drew at random, and another machine may have drawn it first.
    /// With `reassign` the host says it takes another id from the server in that case, in
    /// place of being refused. A server from before this field ignores it and refuses.
    Register {
        device_id: String,
        token: String,
        #[serde(default, skip_serializing_if = "is_false")]
        reassign: bool,
    },
    /// server → host. `device_id` is there when the server gave the host another id than the
    /// one it asked for, which was another machine's: that id is the host's from now on, tied
    /// to the token it showed. Only a host that said `reassign` is sent one.
    Registered {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_id: Option<String>,
    },
    /// viewer → server.
    Connect { device_id: String },
    /// server → host: a viewer wants in. The host answers with an SDP offer.
    Incoming { session: String },
    /// server → viewer: the host is online and has been notified.
    Accepted { session: String },
    /// Relayed verbatim between the two peers of a session.
    Sdp { session: String, kind: SdpKind, sdp: String },
    /// Relayed verbatim between the two peers of a session.
    Ice {
        session: String,
        candidate: String,
        #[serde(default)]
        sdp_mid: Option<String>,
        #[serde(default)]
        sdp_mline_index: Option<u16>,
    },
    /// Either peer → the other: the session is over.
    Bye { session: String },
    /// server → client.
    Error { reason: String },
    Ping,
    Pong,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SdpKind {
    Offer,
    Answer,
}

impl SignalMsg {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("SignalMsg is always serializable")
    }

    pub fn from_json(s: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(s)
    }
}

// ─────────────────────────── data channels (protobuf) ───────────────────────────

#[derive(Clone, PartialEq, prost::Message)]
pub struct Envelope {
    #[prost(
        oneof = "Body",
        tags = "1, 2, 3, 4, 5, 6, 10, 11, 12, 13, 20, 21, 22, 23, 30, 31, 32, 33, 40, 41, 42, 43, 44, 45, 46"
    )]
    pub body: Option<Body>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum Body {
    // authentication, control channel
    #[prost(message, tag = "1")]
    AuthHello(AuthHello),
    #[prost(message, tag = "2")]
    AuthChallenge(AuthChallenge),
    #[prost(message, tag = "3")]
    AuthFinish(AuthFinish),
    #[prost(message, tag = "4")]
    AuthOk(AuthOk),
    #[prost(message, tag = "5")]
    AuthFail(AuthFail),
    #[prost(message, tag = "6")]
    AuthPending(AuthPending),

    // input, viewer → host
    #[prost(message, tag = "10")]
    MouseMove(MouseMove),
    #[prost(message, tag = "11")]
    MouseButton(MouseButton),
    #[prost(message, tag = "12")]
    MouseWheel(MouseWheel),
    #[prost(message, tag = "13")]
    Key(Key),

    // stream control
    #[prost(message, tag = "20")]
    RequestKeyframe(RequestKeyframe),
    #[prost(message, tag = "21")]
    Ping(Ping),
    #[prost(message, tag = "22")]
    Pong(Pong),
    #[prost(message, tag = "23")]
    DisplayRequest(DisplayRequest),

    // host → viewer state
    #[prost(message, tag = "30")]
    VideoConfig(VideoConfig),
    #[prost(message, tag = "31")]
    CursorShape(CursorShape),
    #[prost(message, tag = "32")]
    Clipboard(Clipboard),
    #[prost(message, tag = "33")]
    DisplayState(DisplayState),

    // file transfer, either direction
    #[prost(message, tag = "40")]
    FileOffer(FileOffer),
    #[prost(message, tag = "41")]
    FileAccept(FileAccept),
    #[prost(message, tag = "42")]
    FileChunk(FileChunk),
    #[prost(message, tag = "43")]
    FileEnd(FileEnd),
    #[prost(message, tag = "44")]
    FileResult(FileResult),
    #[prost(message, tag = "45")]
    FileCancel(FileCancel),

    // a file of the host, chosen at the host; the file itself then comes as above
    #[prost(message, tag = "46")]
    FilePick(FilePick),
}

/// viewer → host: first SPAKE2 message.
#[derive(Clone, PartialEq, prost::Message)]
pub struct AuthHello {
    #[prost(uint32, tag = "1")]
    pub protocol: u32,
    #[prost(bytes = "vec", tag = "2")]
    pub spake: Vec<u8>,
}

/// host → viewer: second SPAKE2 message plus the host's key confirmation.
#[derive(Clone, PartialEq, prost::Message)]
pub struct AuthChallenge {
    #[prost(bytes = "vec", tag = "1")]
    pub spake: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub confirm: Vec<u8>,
}

/// Signed, session-bound peer identity. A missing or malformed proof always fails v2 authentication.
#[derive(Clone, PartialEq, prost::Message)]
pub struct DeviceProof {
    #[prost(bytes = "vec", tag = "1")]
    pub public_key: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub signature: Vec<u8>,
    #[prost(string, tag = "3")]
    pub name: String,
    #[prost(string, tag = "4")]
    pub os: String,
}

/// viewer → host: the viewer's key confirmation.
#[derive(Clone, PartialEq, prost::Message)]
pub struct AuthFinish {
    #[prost(message, optional, tag = "2")]
    pub device: Option<DeviceProof>,
    #[prost(bytes = "vec", tag = "1")]
    pub confirm: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct AuthOk {
    #[prost(message, optional, tag = "3")]
    pub device: Option<DeviceProof>,
    #[prost(string, tag = "1")]
    pub host_name: String,
    #[prost(string, tag = "2")]
    pub os: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct AuthFail {
    #[prost(string, tag = "1")]
    pub reason: String,
}

/// host → viewer: the password was right, and the person at the host is now being asked whether
/// to let the viewer in. `AuthOk` or `AuthFail` follows. A viewer that does not know this message
/// ignores it and simply keeps waiting.
#[derive(Clone, PartialEq, prost::Message)]
pub struct AuthPending {
    #[prost(message, optional, tag = "2")]
    pub device: Option<DeviceProof>,
    /// How long the host waits for an answer before it refuses, in seconds.
    #[prost(uint32, tag = "1")]
    pub timeout_secs: u32,
}

/// Pointer position, normalised to the captured display: (0,0) top-left, (1,1) bottom-right.
#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct MouseMove {
    #[prost(float, tag = "1")]
    pub x: f32,
    #[prost(float, tag = "2")]
    pub y: f32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, prost::Enumeration)]
#[repr(i32)]
pub enum Button {
    Left = 0,
    Right = 1,
    Middle = 2,
    Back = 3,
    Forward = 4,
}

/// Carries the position too, so a click lands where the user clicked even if the preceding
/// `MouseMove` on the lossy pointer channel was dropped.
#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct MouseButton {
    #[prost(enumeration = "Button", tag = "1")]
    pub button: i32,
    #[prost(bool, tag = "2")]
    pub down: bool,
    #[prost(float, tag = "3")]
    pub x: f32,
    #[prost(float, tag = "4")]
    pub y: f32,
}

/// Wheel motion in "lines" (one notch of a classic wheel is 1.0). Positive y scrolls up.
#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct MouseWheel {
    #[prost(float, tag = "1")]
    pub dx: f32,
    #[prost(float, tag = "2")]
    pub dy: f32,
}

/// A physical key, identified by its USB HID usage on the keyboard page (0x07). Sending the
/// physical key rather than a character lets the remote keyboard layout and IME do their job,
/// which is what makes Hangul/IME input and shortcuts behave.
#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct Key {
    #[prost(uint32, tag = "1")]
    pub usb: u32,
    #[prost(bool, tag = "2")]
    pub down: bool,
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct RequestKeyframe {}

/// Ordered control channel, after authentication. Zero queries capabilities and layout.
/// Positive numbers select an entry in the latest list, starting with 1 (primary).
/// The number is the entry's place in the list, whatever order the viewer shows them in.
#[derive(Clone, PartialEq, prost::Message)]
pub struct DisplayRequest {
    #[prost(uint32, tag = "1")]
    pub number: u32,
    /// Asks for every display in one picture, laid out as they stand on the host's desktop.
    /// The number is then zero. Only sent to a host that said it offers this: one that does
    /// not know the field reads the request as a query and changes nothing.
    #[prost(bool, tag = "2")]
    pub all: bool,
}

pub const MAX_DISPLAYS: usize = 32;

#[derive(Clone, PartialEq, prost::Message)]
pub struct DisplaySize {
    #[prost(uint32, tag = "1")]
    pub width: u32,
    #[prost(uint32, tag = "2")]
    pub height: u32,
    /// Where the display's top left corner sits on the host's desktop, in the desktop's own
    /// units, the primary display's corner being the origin. Left of it and above it are
    /// negative. Only to show the displays in the order they stand in; a host that says
    /// nothing leaves every display at the origin.
    #[prost(sint32, tag = "3")]
    pub x: i32,
    #[prost(sint32, tag = "4")]
    pub y: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct DisplayState {
    #[prost(message, repeated, tag = "1")]
    pub displays: Vec<DisplaySize>,
    #[prost(uint32, tag = "2")]
    pub active: u32,
    /// Echo the request. A different active number means the selection failed.
    #[prost(uint32, tag = "3")]
    pub requested: u32,
    /// Capture timestamp carried in the first new picture's existing SEI. Zero for a list only.
    #[prost(uint64, tag = "4")]
    pub first_capture_us: u64,
    /// The picture shows every display at once. `active` then still names one display: the
    /// one that was shown before, and that the host goes back to if it has to.
    #[prost(bool, tag = "5")]
    pub all: bool,
    /// The host can show every display in one picture, and has more than one to show.
    #[prost(bool, tag = "6")]
    pub all_offered: bool,
    /// Echo of a request for every display. `all` being false then means it failed.
    #[prost(bool, tag = "7")]
    pub all_requested: bool,
}

/// Round-trip probe. `t_us` is the sender's clock and is echoed back unchanged.
#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct Ping {
    #[prost(uint64, tag = "1")]
    pub t_us: u64,
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct Pong {
    #[prost(uint64, tag = "1")]
    pub t_us: u64,
    /// The responder's clock when it answered; lets the viewer estimate the clock offset and so
    /// turn the host's capture timestamps into an end-to-end latency figure.
    #[prost(uint64, tag = "2")]
    pub peer_us: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct VideoConfig {
    #[prost(uint32, tag = "1")]
    pub width: u32,
    #[prost(uint32, tag = "2")]
    pub height: u32,
    #[prost(uint32, tag = "3")]
    pub fps: u32,
    #[prost(string, tag = "4")]
    pub encoder: String,
}

/// The host's pointer image. The viewer draws it with its own OS cursor, so pointer motion is
/// never delayed by the video path.
#[derive(Clone, PartialEq, prost::Message)]
pub struct CursorShape {
    #[prost(uint32, tag = "1")]
    pub width: u32,
    #[prost(uint32, tag = "2")]
    pub height: u32,
    #[prost(uint32, tag = "3")]
    pub hot_x: u32,
    #[prost(uint32, tag = "4")]
    pub hot_y: u32,
    /// Straight-alpha RGBA, `width * height * 4` bytes. Empty means "hidden".
    #[prost(bytes = "vec", tag = "5")]
    pub rgba: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Clipboard {
    #[prost(string, tag = "1")]
    pub text: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct FileOffer {
    #[prost(uint64, tag = "1")]
    pub id: u64,
    /// File name only; the receiver decides the directory and sanitises the name.
    #[prost(string, tag = "2")]
    pub name: String,
    #[prost(uint64, tag = "3")]
    pub size: u64,
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct FileAccept {
    #[prost(uint64, tag = "1")]
    pub id: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct FileChunk {
    #[prost(uint64, tag = "1")]
    pub id: u64,
    #[prost(bytes = "vec", tag = "2")]
    pub data: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct FileEnd {
    #[prost(uint64, tag = "1")]
    pub id: u64,
    #[prost(bytes = "vec", tag = "2")]
    pub sha256: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct FileResult {
    #[prost(uint64, tag = "1")]
    pub id: u64,
    #[prost(bool, tag = "2")]
    pub ok: bool,
    /// Where the file was stored on success, or why it failed.
    #[prost(string, tag = "3")]
    pub detail: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct FileCancel {
    #[prost(uint64, tag = "1")]
    pub id: u64,
    #[prost(string, tag = "2")]
    pub reason: String,
}

/// A file of the host, chosen there, for the viewer.
///
/// viewer → host, file channel: show a dialog on the host's screen to choose one file. The
/// person at the viewer chooses it through the remote screen.
///
/// host → viewer: the same message, as soon as the dialog is up. Then, once a file is chosen,
/// a [`FileOffer`] of the same id, and the transfer goes on as any other with the viewer
/// receiving; or a [`FileResult`] that is not ok, when nothing was chosen or the dialog could
/// not be shown. The viewer stops it, the dialog included, with a [`FileResult`] that is not ok.
///
/// A host that does not know this message ignores it: the viewer, not told that the dialog is
/// up, gives up after a while.
#[derive(Clone, Copy, PartialEq, prost::Message)]
pub struct FilePick {
    /// Chosen by the viewer: the transfer's id.
    #[prost(uint64, tag = "1")]
    pub id: u64,
}

impl Envelope {
    pub fn new(body: Body) -> Self {
        Self { body: Some(body) }
    }

    pub fn encode_bytes(&self) -> bytes::BytesMut {
        use prost::Message;
        let mut buf = bytes::BytesMut::with_capacity(self.encoded_len());
        self.encode(&mut buf).expect("BytesMut grows on demand");
        buf
    }

    pub fn decode_bytes(data: &[u8]) -> Result<Self, prost::DecodeError> {
        <Self as prost::Message>::decode(data)
    }
}

impl From<Body> for Envelope {
    fn from(body: Body) -> Self {
        Envelope::new(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_reads_the_same_to_apps_and_servers_from_before_ids_were_given() {
        // What an app that asks for nothing writes is what it always wrote.
        let plain = SignalMsg::Register { device_id: "123456789".into(), token: "t".into(), reassign: false };
        assert_eq!(plain.to_json(), r#"{"t":"register","device_id":"123456789","token":"t"}"#);
        assert_eq!(SignalMsg::from_json(r#"{"t":"register","device_id":"123456789","token":"t"}"#).unwrap(), plain);
        let asking = SignalMsg::Register { device_id: "123456789".into(), token: "t".into(), reassign: true };
        assert_eq!(asking.to_json(), r#"{"t":"register","device_id":"123456789","token":"t","reassign":true}"#);
        assert_eq!(SignalMsg::from_json(&asking.to_json()).unwrap(), asking);

        // And the answer without an id is the answer there always was.
        assert_eq!(SignalMsg::Registered { device_id: None }.to_json(), r#"{"t":"registered"}"#);
        assert_eq!(SignalMsg::from_json(r#"{"t":"registered"}"#).unwrap(), SignalMsg::Registered { device_id: None });
        let given = SignalMsg::Registered { device_id: Some("987654321".into()) };
        assert_eq!(given.to_json(), r#"{"t":"registered","device_id":"987654321"}"#);
        assert_eq!(SignalMsg::from_json(&given.to_json()).unwrap(), given);
    }

    #[test]
    fn signal_json_shape_is_stable() {
        let m = SignalMsg::Sdp { session: "s1".into(), kind: SdpKind::Offer, sdp: "v=0".into() };
        assert_eq!(m.to_json(), r#"{"t":"sdp","session":"s1","kind":"offer","sdp":"v=0"}"#);
        assert_eq!(SignalMsg::from_json(&m.to_json()).unwrap(), m);
        // Optional ICE fields may be omitted by other implementations.
        let ice = SignalMsg::from_json(r#"{"t":"ice","session":"s","candidate":"c"}"#).unwrap();
        assert_eq!(
            ice,
            SignalMsg::Ice { session: "s".into(), candidate: "c".into(), sdp_mid: None, sdp_mline_index: None }
        );
    }

    #[test]
    fn envelope_roundtrip() {
        let e = Envelope::new(Body::MouseButton(MouseButton {
            button: Button::Right as i32,
            down: true,
            x: 0.25,
            y: 0.75,
        }));
        let bytes = e.encode_bytes();
        assert_eq!(Envelope::decode_bytes(&bytes).unwrap(), e);
    }

    #[test]
    fn auth_pending_has_its_own_tag_and_old_peers_skip_it() {
        let pending = Envelope::new(Body::AuthPending(AuthPending { timeout_secs: 30, device: None }));
        let bytes = pending.encode_bytes();
        // Field 6, length-delimited: { field 1, varint 30 }.
        assert_eq!(&bytes[..], &[0x32, 0x02, 0x08, 30]);
        assert_eq!(Envelope::decode_bytes(&bytes).unwrap(), pending);

        // What a build from before this message makes of it.
        #[derive(Clone, PartialEq, prost::Message)]
        struct OldEnvelope {
            #[prost(oneof = "OldBody", tags = "4, 5")]
            body: Option<OldBody>,
        }
        #[derive(Clone, PartialEq, prost::Oneof)]
        enum OldBody {
            #[prost(message, tag = "4")]
            AuthOk(AuthOk),
            #[prost(message, tag = "5")]
            AuthFail(AuthFail),
        }
        let seen = <OldEnvelope as prost::Message>::decode(&bytes[..]).unwrap();
        assert_eq!(seen.body, None);
    }

    #[test]
    fn a_peer_from_before_file_picking_skips_it() {
        let pick = Envelope::new(Body::FilePick(FilePick { id: 7 }));
        let bytes = pick.encode_bytes();
        // Field 46, length-delimited: (46 << 3) | 2 = 370 as a varint; then { field 1, varint 7 }.
        assert_eq!(&bytes[..], &[0xf2, 0x02, 0x02, 0x08, 7]);
        assert_eq!(Envelope::decode_bytes(&bytes).unwrap(), pick);

        // A build from before it knows the file messages up to 45.
        #[derive(Clone, PartialEq, prost::Message)]
        struct OldEnvelope {
            #[prost(oneof = "OldBody", tags = "44, 45")]
            body: Option<OldBody>,
        }
        #[derive(Clone, PartialEq, prost::Oneof)]
        enum OldBody {
            #[prost(message, tag = "44")]
            FileResult(FileResult),
            #[prost(message, tag = "45")]
            FileCancel(FileCancel),
        }
        assert_eq!(<OldEnvelope as prost::Message>::decode(&bytes[..]).unwrap().body, None);
    }

    #[test]
    fn display_control_is_optional_for_older_peers() {
        #[derive(Clone, PartialEq, prost::Message)]
        struct OldEnvelope {
            #[prost(message, optional, tag = "30")]
            config: Option<VideoConfig>,
        }
        for body in [
            Body::DisplayRequest(DisplayRequest { number: 2, all: false }),
            Body::DisplayRequest(DisplayRequest { number: 0, all: true }),
            Body::DisplayState(DisplayState {
                displays: vec![
                    DisplaySize { width: 1920, height: 1080, x: -1920, y: 0 },
                    DisplaySize { width: 1920, height: 1080, x: 0, y: -1080 },
                ],
                active: 2, requested: 2, first_capture_us: 123,
                all: false, all_offered: true, all_requested: false,
            }),
            Body::DisplayState(DisplayState {
                displays: vec![DisplaySize { width: 1920, height: 1080, x: 0, y: 0 }; 2],
                active: 1, requested: 0, first_capture_us: 456,
                all: true, all_offered: true, all_requested: true,
            }),
        ] {
            let envelope = Envelope::new(body);
            let bytes = envelope.encode_bytes();
            assert_eq!(Envelope::decode_bytes(&bytes).unwrap(), envelope);
            assert!(<OldEnvelope as prost::Message>::decode(&bytes[..]).unwrap().config.is_none());
        }
    }

    #[test]
    fn unknown_body_decodes_to_none() {
        // A newer peer may send a tag this build does not know; it must not be an error.
        let unknown = [0xfa, 0x3e, 0x00]; // field 1007, length-delimited, empty
        assert_eq!(Envelope::decode_bytes(&unknown).unwrap().body, None);
    }
}
