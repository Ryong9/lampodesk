//! What a signaling server and an app agree on about access keys.
//!
//! A server that keeps keys lets in only apps that show one. The administrator issues a key and
//! hands it over as a *connection code*: one line that carries the server's address with the
//! key, so that an app that has been given the code needs no other setting. The app shows the
//! key in the headers of its WebSocket request, together with a secret of its own that tells
//! this device from any other; the signaling messages themselves know nothing of keys.
//!
//! This crate is the part both sides have to get the same: the code's format, the names of the
//! headers, and the words a server refuses with. It depends on neither side.

use anyhow::{bail, Context, Result};

pub mod proof;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};

/// Every connection code starts with this. The digit is the format's version.
const PREFIX: &str = "LD1.";
/// No code is this long. Longer input is not looked at.
const MAX_CODE_CHARS: usize = 4096;
/// The most a relay's addresses, account name and password come to together.
const MAX_RELAY_CHARS: usize = 1024;
/// Bytes of randomness in a key and in a device's secret.
const SECRET_BYTES: usize = 32;

/// The header a key travels in, as `Bearer <key>`.
pub const KEY_HEADER: &str = "authorization";
const KEY_SCHEME: &str = "Bearer ";
/// The header the device's own secret travels in.
pub const DEVICE_HEADER: &str = "x-lampodesk-device";
/// The header a server's refusal carries its reason in. The reason is in the body too, but a
/// proxy between the two may hold a body back or wrap it; a header arrives with the status.
pub const REFUSAL_HEADER: &str = "x-lampodesk-refusal";

/// Why a server turned a connection away before it was made. These go in the body of the
/// refusal, for the app to tell its user something they can act on.
pub mod refusal {
    /// The server keeps keys and the request showed none.
    pub const KEY_REQUIRED: &str = "key-required";
    /// The key is not one the server knows, or it was revoked. One answer for both: which of
    /// the two it is helps nobody but somebody guessing.
    pub const KEY_INVALID: &str = "key-invalid";
    /// The key is good and belongs to another device.
    pub const OTHER_DEVICE: &str = "key-other-device";
    /// The request came from a web page.
    pub const ORIGIN: &str = "origin-not-allowed";
    /// The server could not decide just now (its key file is busy or cannot be written). Not a
    /// refusal of this app: asking again is right.
    pub const UNAVAILABLE: &str = "unavailable";
}

/// A relay (TURN) server an app is to use, with the account to use it by.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relay {
    #[serde(rename = "u")]
    pub urls: Vec<String>,
    #[serde(rename = "n")]
    pub username: String,
    #[serde(rename = "c")]
    pub credential: String,
}

// Printed for debugging, these say where and not what: a code in a log is a code given away.
impl std::fmt::Debug for Relay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Relay").field("urls", &self.urls).finish_non_exhaustive()
    }
}

impl std::fmt::Debug for ConnectionCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionCode").field("signal_url", &self.signal_url).field("relay", &self.relay).finish_non_exhaustive()
    }
}

/// Every relay line starts with this.
const RELAY_PREFIX: &str = "LR1.";

impl Relay {
    /// One line that says where a relay is and by which account it is used, for a relay
    /// server's administrator to hand to the signaling server's.
    pub fn encode(&self) -> String {
        let json = serde_json::to_vec(self).expect("a relay is plain data");
        format!("{RELAY_PREFIX}{}", URL_SAFE_NO_PAD.encode(json))
    }

    pub fn decode(text: &str) -> Result<Self> {
        let text: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        if text.len() > MAX_CODE_CHARS {
            bail!("this is too long to be a relay line");
        }
        let Some(body) = text.strip_prefix(RELAY_PREFIX) else {
            bail!("this is not a relay line: it does not start with {RELAY_PREFIX}");
        };
        let json = URL_SAFE_NO_PAD.decode(body).ok().context("this relay line is damaged")?;
        let relay: Self = serde_json::from_slice(&json).ok().context("this relay line is damaged")?;
        if !relay.usable() {
            bail!("this relay line names a relay server that cannot be used");
        }
        Ok(relay)
    }

    fn usable(&self) -> bool {
        // All of it together is short enough that a connection code carrying it, with the
        // server's address and the key beside it, stays within what a code may be.
        let chars = self.urls.iter().map(String::len).sum::<usize>() + self.username.len() + self.credential.len();
        chars <= MAX_RELAY_CHARS
            && !self.urls.is_empty()
            && self.urls.len() <= 8
            && self.urls.iter().all(|u| (u.starts_with("turn:") || u.starts_with("turns:")) && plain(u, 256))
            && plain(&self.username, 256)
            && plain(&self.credential, 256)
    }
}

/// What an administrator hands to the user of one app.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionCode {
    /// Where the signaling server is, as apps reach it (`wss://...`).
    #[serde(rename = "s")]
    pub signal_url: String,
    #[serde(rename = "k")]
    pub key: String,
    #[serde(rename = "r", default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<Relay>,
}

impl ConnectionCode {
    /// The one line to hand over.
    pub fn encode(&self) -> String {
        let json = serde_json::to_vec(self).expect("a connection code is plain data");
        format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(json))
    }

    /// Reads a code as it was pasted. Spaces and line ends are not part of it, around it or
    /// inside it: a mail program that wrapped the line has not changed the code.
    pub fn decode(text: &str) -> Result<Self> {
        if text.len() > MAX_CODE_CHARS * 2 {
            bail!("this is too long to be a connection code");
        }
        let text: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        if text.len() > MAX_CODE_CHARS {
            bail!("this is too long to be a connection code");
        }
        let Some(body) = text.strip_prefix(PREFIX) else {
            bail!("this is not a connection code: it does not start with {PREFIX}");
        };
        let json = URL_SAFE_NO_PAD.decode(body).ok().context("this connection code is damaged")?;
        let code: Self = serde_json::from_slice(&json).ok().context("this connection code is damaged")?;
        code.validate()?;
        Ok(code)
    }

    fn validate(&self) -> Result<()> {
        if !valid_signal_url(&self.signal_url) {
            bail!("this connection code does not name a signaling server");
        }
        if !valid_secret(&self.key) {
            bail!("this connection code does not carry a key");
        }
        if self.relay.as_ref().is_some_and(|relay| !relay.usable()) {
            bail!("this connection code names a relay server that cannot be used");
        }
        Ok(())
    }
}

/// Whether `url` is where a signaling server can be: `ws://` or `wss://`, a host, a port if
/// one is given, and at most a path. No user name in it, and no query: an address is shown in
/// windows and written to logs, and those are places for an address only.
pub fn valid_signal_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("wss://").or_else(|| url.strip_prefix("ws://")) else { return false };
    if !plain(url, 512) || rest.contains(['@', '?', '#', '\\']) {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or("");
    let (host, port) = match authority.strip_prefix('[') {
        // An IPv6 address in brackets, with or without a port after them.
        Some(bracketed) => match bracketed.split_once(']') {
            Some((host, after)) => (host, after.strip_prefix(':')),
            None => return false,
        },
        None => match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        },
    };
    let host_ok = !host.is_empty() && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'));
    let port_ok = port.is_none_or(|port| port.parse::<u16>().is_ok_and(|port| port != 0));
    // After a bracketed host nothing but a port may follow.
    let tail_ok = !authority.starts_with('[') || authority.ends_with(']') || port.is_some();
    host_ok && port_ok && tail_ok
}

/// Whether what travels to `url` can be read on the way: a `ws://` address that is not this
/// machine's own.
pub fn unprotected_signal_url(url: &str) -> bool {
    let Some(rest) = url.trim().strip_prefix("ws://") else { return false };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    let host = match host_port.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or(""),
        None => host_port.rsplit_once(':').map_or(host_port, |(host, _)| host),
    };
    !(host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback()))
}

/// Text that fits in a header or a configuration line as it is: printable ASCII without
/// spaces, and not longer than `max`.
fn plain(text: &str, max: usize) -> bool {
    !text.is_empty() && text.len() <= max && text.bytes().all(|b| b.is_ascii_graphic())
}

/// A new key, or a new device secret: 32 random bytes in the URL-safe alphabet.
pub fn new_secret() -> String {
    let bytes: [u8; SECRET_BYTES] = rand::random();
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Whether `text` has the shape of a key or device secret. Anything else is refused before it
/// is compared with anything: a header is whatever the other side chose to send.
pub fn valid_secret(text: &str) -> bool {
    (32..=128).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The value of the key header for `key`.
pub fn key_header_value(key: &str) -> String {
    format!("{KEY_SCHEME}{key}")
}

/// The key out of the key header's value, if it is one.
pub fn key_from_header(value: &str) -> Option<&str> {
    value.strip_prefix(KEY_SCHEME).map(str::trim).filter(|key| valid_secret(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code() -> ConnectionCode {
        ConnectionCode { signal_url: "wss://signal.example.com".into(), key: new_secret(), relay: None }
    }

    #[test]
    fn a_code_comes_back_as_it_went_in() {
        let plain = code();
        let text = plain.encode();
        assert!(text.starts_with("LD1."));
        assert!(text.bytes().all(|b| b.is_ascii_graphic()), "one line, nothing a chat program would mangle");
        assert_eq!(ConnectionCode::decode(&text).unwrap(), plain);
        // As people paste it: with a line end, with spaces around it, wrapped by a mail program.
        assert_eq!(ConnectionCode::decode(&format!("  {text}\r\n")).unwrap(), plain);
        let (head, tail) = text.split_at(text.len() / 2);
        assert_eq!(ConnectionCode::decode(&format!("{head}\n  {tail}")).unwrap(), plain);
        // Printed for debugging, it says where and not what.
        let printed = format!("{with_relay_code:?}", with_relay_code = plain);
        assert!(printed.contains("signal.example.com") && !printed.contains(&plain.key), "{printed}");

        let with_relay = ConnectionCode {
            relay: Some(Relay {
                urls: vec!["turn:relay.example.com:3478?transport=udp".into()],
                username: "lampodesk".into(),
                credential: new_secret(),
            }),
            ..plain
        };
        assert_eq!(ConnectionCode::decode(&with_relay.encode()).unwrap(), with_relay);
    }

    #[test]
    fn what_is_not_a_code_is_refused_with_a_reason() {
        for bad in ["", "hello", "LD1.", "LD1.!!!", "LD2.abcd", &format!("LD1.{}", URL_SAFE_NO_PAD.encode("{}"))] {
            assert!(ConnectionCode::decode(bad).is_err(), "{bad:?}");
        }
        let long = format!("LD1.{}", "A".repeat(MAX_CODE_CHARS));
        assert!(ConnectionCode::decode(&long).is_err());

        let wrong = |change: fn(&mut ConnectionCode)| {
            let mut c = code();
            change(&mut c);
            ConnectionCode::decode(&c.encode())
        };
        assert!(wrong(|c| c.signal_url = "https://signal.example.com".into()).is_err(), "not a WebSocket address");
        assert!(wrong(|c| c.signal_url = "wss://".into()).is_err());
        assert!(wrong(|c| c.signal_url = "wss://a b".into()).is_err());
        assert!(wrong(|c| c.key = "short".into()).is_err());
        assert!(wrong(|c| c.key = format!("{}\r\nx-injected: 1", new_secret())).is_err(), "a key is never a second header");
        assert!(wrong(|c| {
            c.relay = Some(Relay { urls: vec!["http://relay".into()], username: "u".into(), credential: "c".into() })
        })
        .is_err());
    }

    #[test]
    fn a_relay_line_comes_back_as_it_went_in() {
        let relay = Relay { urls: vec!["turn:203.0.113.9:3478?transport=udp".into()], username: "lampodesk".into(), credential: new_secret() };
        let line = relay.encode();
        assert!(line.starts_with("LR1."));
        assert_eq!(Relay::decode(&format!(" {line}\n")).unwrap(), relay);
        assert!(!format!("{relay:?}").contains(&relay.credential));
        // A connection code is not a relay line, and the other way round.
        assert!(Relay::decode(&code().encode()).is_err());
        assert!(ConnectionCode::decode(&line).is_err());
        let unusable = Relay { urls: vec!["http://relay".into()], ..relay };
        assert!(Relay::decode(&unusable.encode()).is_err());
    }

    #[test]
    fn secrets_are_long_random_and_fit_in_a_header() {
        let (a, b) = (new_secret(), new_secret());
        assert_ne!(a, b);
        assert_eq!(a.len(), 43);
        assert!(valid_secret(&a));
        assert!(!valid_secret("too-short"));
        assert!(!valid_secret(&"x".repeat(129)));
        assert!(!valid_secret(&format!("{a} ")));

        assert_eq!(key_from_header(&key_header_value(&a)), Some(a.as_str()));
        assert_eq!(key_from_header(&a), None, "without the scheme it is not this header");
        assert_eq!(key_from_header("Bearer short"), None);
        assert_eq!(key_from_header("Basic dXNlcjpwYXNz"), None);
    }

    #[test]
    fn signaling_addresses_are_websocket_addresses() {
        assert!(valid_signal_url("wss://signal.example.com"));
        assert!(valid_signal_url("ws://127.0.0.1:8443"));
        assert!(valid_signal_url("wss://signal.example.com/path"));
        assert!(valid_signal_url("wss://signal.example.com:8443"));
        assert!(valid_signal_url("ws://[::1]:8443"));
        assert!(!valid_signal_url("http://signal.example.com"));
        assert!(!valid_signal_url("wss:///nohost"));
        assert!(!valid_signal_url("signal.example.com"));
        // What the dialer would refuse, or what does not belong in an address that is shown.
        assert!(!valid_signal_url("wss://signal.example.com:99999"));
        assert!(!valid_signal_url("wss://signal.example.com:port"));
        assert!(!valid_signal_url("wss://user:secret@signal.example.com"));
        assert!(!valid_signal_url("wss://signal.example.com/?key=abc"));
        assert!(!valid_signal_url("wss://[::1"));

        assert!(unprotected_signal_url("ws://signal.example.com"));
        assert!(unprotected_signal_url("ws://192.168.0.10:8443"));
        assert!(!unprotected_signal_url("wss://signal.example.com"));
        assert!(!unprotected_signal_url("ws://127.0.0.1:8443"));
        assert!(!unprotected_signal_url("ws://localhost:8443/path"));
        assert!(!unprotected_signal_url("ws://[::1]:8443"));
    }
}
