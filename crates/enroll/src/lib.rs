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
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};

/// Every connection code starts with this. The digit is the format's version.
const PREFIX: &str = "LD1.";
/// No code is this long. Longer input is not looked at.
const MAX_CODE_CHARS: usize = 4096;
/// Bytes of randomness in a key and in a device's secret.
const SECRET_BYTES: usize = 32;

/// The header a key travels in, as `Bearer <key>`.
pub const KEY_HEADER: &str = "authorization";
const KEY_SCHEME: &str = "Bearer ";
/// The header the device's own secret travels in.
pub const DEVICE_HEADER: &str = "x-lampodesk-device";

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
}

/// A relay (TURN) server an app is to use, with the account to use it by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relay {
    #[serde(rename = "u")]
    pub urls: Vec<String>,
    #[serde(rename = "n")]
    pub username: String,
    #[serde(rename = "c")]
    pub credential: String,
}

/// What an administrator hands to the user of one app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

    /// Reads a code as it was pasted: spaces and line ends around it are not part of it.
    pub fn decode(text: &str) -> Result<Self> {
        let text = text.trim();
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
        if let Some(relay) = &self.relay {
            let urls_ok = !relay.urls.is_empty()
                && relay.urls.len() <= 8
                && relay.urls.iter().all(|u| (u.starts_with("turn:") || u.starts_with("turns:")) && plain(u, 256));
            if !urls_ok || !plain(&relay.username, 256) || !plain(&relay.credential, 256) {
                bail!("this connection code names a relay server that cannot be used");
            }
        }
        Ok(())
    }
}

/// Whether `url` is where a signaling server can be: `ws://` or `wss://` and a host.
pub fn valid_signal_url(url: &str) -> bool {
    let rest = url.strip_prefix("wss://").or_else(|| url.strip_prefix("ws://"));
    rest.is_some_and(|rest| !rest.is_empty() && !rest.starts_with('/')) && plain(url, 512)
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
        // As people paste it: with a line end, with spaces around it.
        assert_eq!(ConnectionCode::decode(&format!("  {text}\r\n")).unwrap(), plain);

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
        assert!(!valid_signal_url("http://signal.example.com"));
        assert!(!valid_signal_url("wss:///nohost"));
        assert!(!valid_signal_url("signal.example.com"));
    }
}
