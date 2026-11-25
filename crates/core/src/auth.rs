//! End-to-end authentication between viewer and host.
//!
//! The signaling server introduces the two peers and relays their SDP, so it is in a position to
//! swap in its own DTLS fingerprints and sit in the middle. The access password must therefore be
//! verified in a way that (a) never reveals it to anyone who does not already know it and (b)
//! fails if the DTLS session the two ends see is not the same session.
//!
//! * SPAKE2 gives (a): each side learns a shared key only if both used the same password, and an
//!   active attacker gets exactly one guess per attempt with nothing to grind offline.
//! * Key confirmation over both DTLS fingerprints gives (b): each side MACs the fingerprint pair
//!   *it* observed. A man in the middle necessarily shows the two ends different fingerprints, so
//!   the MACs cannot match.
//!
//! Message flow on the control channel:
//!
//! ```text
//! viewer → host   AuthHello     { spake_a }
//! host → viewer   AuthChallenge { spake_b, confirm_host }
//! viewer → host   AuthFinish    { confirm_viewer }
//! host → viewer   AuthOk | AuthFail
//! ```

use anyhow::{anyhow, bail, Result};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use spake2::{Ed25519Group, Identity, Password, Spake2};

type HmacSha256 = Hmac<Sha256>;

const ID_VIEWER: &[u8] = b"lampodesk-viewer";
const ID_HOST: &[u8] = b"lampodesk-host";

/// The DTLS certificate fingerprints of both ends, as each end read them from the SDP it sent and
/// the SDP it received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transcript {
    pub host_fingerprint: String,
    pub viewer_fingerprint: String,
}

impl Transcript {
    /// `host_sdp` is the offer (the host always offers), `viewer_sdp` the answer.
    pub fn from_sdp(host_sdp: &str, viewer_sdp: &str) -> Result<Self> {
        Ok(Self {
            host_fingerprint: fingerprint_from_sdp(host_sdp)
                .ok_or_else(|| anyhow!("host SDP has no DTLS fingerprint"))?,
            viewer_fingerprint: fingerprint_from_sdp(viewer_sdp)
                .ok_or_else(|| anyhow!("viewer SDP has no DTLS fingerprint"))?,
        })
    }
}

/// Extracts the first `a=fingerprint:` value, normalised to lower case (`sha-256 ab:cd:...`).
pub fn fingerprint_from_sdp(sdp: &str) -> Option<String> {
    sdp.lines()
        .find_map(|line| line.trim().strip_prefix("a=fingerprint:"))
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
}

fn confirmation(key: &[u8], label: &[u8], t: &Transcript) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(label);
    mac.update(&[0]);
    mac.update(t.host_fingerprint.as_bytes());
    mac.update(&[0]);
    mac.update(t.viewer_fingerprint.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

fn verify(key: &[u8], label: &[u8], t: &Transcript, tag: &[u8]) -> bool {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(label);
    mac.update(&[0]);
    mac.update(t.host_fingerprint.as_bytes());
    mac.update(&[0]);
    mac.update(t.viewer_fingerprint.as_bytes());
    // Constant-time comparison.
    mac.verify_slice(tag).is_ok()
}

/// Viewer side of the handshake.
pub struct ViewerAuth {
    spake: Spake2<Ed25519Group>,
}

impl ViewerAuth {
    /// Returns the state and the SPAKE2 message for `AuthHello`.
    pub fn start(password: &str) -> (Self, Vec<u8>) {
        let (spake, msg) = Spake2::<Ed25519Group>::start_a(
            &Password::new(password.trim().as_bytes()),
            &Identity::new(ID_VIEWER),
            &Identity::new(ID_HOST),
        );
        (Self { spake }, msg)
    }

    /// Checks the host's confirmation and returns the viewer's confirmation for `AuthFinish`.
    /// An error means a wrong password or a tampered connection — the two are indistinguishable
    /// by design.
    pub fn finish(self, host_spake: &[u8], host_confirm: &[u8], t: &Transcript) -> Result<Vec<u8>> {
        let key = self.spake.finish(host_spake).map_err(|e| anyhow!("SPAKE2 failed: {e}"))?;
        if !verify(&key, ID_HOST, t, host_confirm) {
            bail!("wrong password, or the connection is being intercepted");
        }
        Ok(confirmation(&key, ID_VIEWER, t))
    }
}

/// Host side of the handshake.
pub struct HostAuth {
    key: Vec<u8>,
    transcript: Transcript,
}

impl HostAuth {
    /// Consumes `AuthHello` and returns the state plus (`spake_b`, `confirm_host`) for
    /// `AuthChallenge`. This always succeeds for well-formed input: whether the password was
    /// right only shows in [`HostAuth::verify_viewer`].
    pub fn respond(password: &str, viewer_spake: &[u8], t: Transcript) -> Result<(Self, Vec<u8>, Vec<u8>)> {
        let (spake, msg) = Spake2::<Ed25519Group>::start_b(
            &Password::new(password.trim().as_bytes()),
            &Identity::new(ID_VIEWER),
            &Identity::new(ID_HOST),
        );
        let key = spake.finish(viewer_spake).map_err(|e| anyhow!("SPAKE2 failed: {e}"))?;
        let confirm = confirmation(&key, ID_HOST, &t);
        Ok((Self { key, transcript: t }, msg, confirm))
    }

    pub fn verify_viewer(&self, viewer_confirm: &[u8]) -> bool {
        verify(&self.key, ID_VIEWER, &self.transcript, viewer_confirm)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transcript() -> Transcript {
        Transcript { host_fingerprint: "sha-256 aa:bb".into(), viewer_fingerprint: "sha-256 cc:dd".into() }
    }

    fn run(viewer_pw: &str, host_pw: &str, viewer_t: Transcript, host_t: Transcript) -> (bool, bool) {
        let (viewer, hello) = ViewerAuth::start(viewer_pw);
        let (host, spake_b, confirm_host) = HostAuth::respond(host_pw, &hello, host_t).unwrap();
        match viewer.finish(&spake_b, &confirm_host, &viewer_t) {
            Ok(confirm_viewer) => (true, host.verify_viewer(&confirm_viewer)),
            Err(_) => (false, false),
        }
    }

    #[test]
    fn right_password_authenticates_both_ways() {
        assert_eq!(run("hunter2", "hunter2", transcript(), transcript()), (true, true));
        // Surrounding whitespace from copy/paste is not part of the password.
        assert_eq!(run(" hunter2\n", "hunter2", transcript(), transcript()), (true, true));
    }

    #[test]
    fn wrong_password_is_rejected() {
        assert_eq!(run("hunter3", "hunter2", transcript(), transcript()), (false, false));
        assert_eq!(run("Hunter2", "hunter2", transcript(), transcript()), (false, false));
    }

    #[test]
    fn mismatched_fingerprints_are_rejected_even_with_the_right_password() {
        // What a man in the middle causes: each end sees the attacker's fingerprint for the peer.
        let mut seen_by_viewer = transcript();
        seen_by_viewer.host_fingerprint = "sha-256 ee:ff".into();
        assert_eq!(run("hunter2", "hunter2", seen_by_viewer, transcript()), (false, false));
    }

    #[test]
    fn forged_viewer_confirmation_is_rejected() {
        let (_viewer, hello) = ViewerAuth::start("hunter2");
        let (host, _, _) = HostAuth::respond("hunter2", &hello, transcript()).unwrap();
        assert!(!host.verify_viewer(&[0u8; 32]));
        assert!(!host.verify_viewer(&[]));
    }

    #[test]
    fn fingerprint_extraction() {
        let sdp = "v=0\r\na=group:BUNDLE 0\r\na=fingerprint:sha-256 AB:CD:EF\r\nm=video 9\r\n";
        assert_eq!(fingerprint_from_sdp(sdp).as_deref(), Some("sha-256 ab:cd:ef"));
        assert_eq!(fingerprint_from_sdp("v=0\r\n"), None);
        assert!(Transcript::from_sdp(sdp, "v=0").is_err());
    }
}
