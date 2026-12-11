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
//! viewer → host   AuthFinish    { confirm_viewer, signed viewer identity }
//! host → viewer   [AuthPending { signed host identity }] AuthOk { signed host identity } | AuthFail
//! ```

use anyhow::{anyhow, bail, ensure, Context, Result};
use lampodesk_proto::DeviceProof;
use lampodesk_enroll::proof::{DeviceKey, verify_peer};
use lampodesk_trust::Device;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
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
            host_fingerprint: fingerprint_from_sdp(host_sdp).map_err(|e| anyhow!("host SDP: {e}"))?,
            viewer_fingerprint: fingerprint_from_sdp(viewer_sdp).map_err(|e| anyhow!("viewer SDP: {e}"))?,
        })
    }
}

/// The DTLS fingerprint an SDP names, normalised to lower case (`sha-256 ab:cd:...`).
///
/// The whole proof rests on this being the fingerprint the WebRTC stack goes on to verify, and
/// the stack reads the SDP with a parser of its own. An SDP that the two read differently lets
/// whoever relays it (the signaling server) put its own certificate in front of the stack and
/// the real one in front of this function, and sit in the middle of a session both ends have
/// "proven". One such difference existed: the stack trims what follows `a=`, so it took
/// `a= fingerprint:...` for a fingerprint and the earlier version of this function did not.
///
/// So this does not try to pick the same line as the stack. It takes every line that could be
/// read as a fingerprint by anybody, loosely, and refuses the SDP unless they all say the same.
/// Whichever of them the stack picks is then the one returned here.
pub fn fingerprint_from_sdp(sdp: &str) -> Result<String> {
    let mut found: Option<String> = None;
    // Split on both line ends: a lone carriage return must not hide a line from this reader.
    for line in sdp.split(['\n', '\r']) {
        let Some(attribute) = line.trim().strip_prefix("a=") else { continue };
        let (key, value) = match attribute.split_once(':') {
            Some((key, value)) => (key, value.trim()),
            None => (attribute, ""),
        };
        if !key.trim().eq_ignore_ascii_case("fingerprint") {
            continue;
        }
        let value = value.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase();
        if value.is_empty() {
            bail!("an empty DTLS fingerprint");
        }
        match &found {
            Some(first) if *first != value => bail!("more than one DTLS fingerprint"),
            Some(_) => {}
            None => found = Some(value),
        }
    }
    found.ok_or_else(|| anyhow!("no DTLS fingerprint"))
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

#[derive(Clone, Copy)]
pub enum Role { Viewer, Host }

/// Constructed only after checking the other party's password confirmation. Both parties use
/// the same fresh viewer confirmation; it depends on the SPAKE2 key and both DTLS fingerprints.
pub struct SessionBinding {
    transcript: Transcript,
    confirm: Vec<u8>,
}

impl SessionBinding {
    fn message(&self, role: Role, proof: &DeviceProof) -> Vec<u8> {
        let role: &[u8] = match role { Role::Viewer => b"viewer", Role::Host => b"host" };
        let mut out = Vec::new();
        for field in [role, self.transcript.host_fingerprint.as_bytes(), self.transcript.viewer_fingerprint.as_bytes(),
            &self.confirm, &proof.public_key, proof.name.as_bytes(), proof.os.as_bytes()] {
            out.extend_from_slice(&(field.len() as u32).to_be_bytes());
            out.extend_from_slice(field);
        }
        out
    }
    pub fn sign(&self, role: Role, key: &DeviceKey, name: String, os: String) -> Result<DeviceProof> {
        Device { key: key.public(), name: name.clone(), os: os.clone() }.validate()?;
        let mut proof = DeviceProof { public_key: key.raw_public().to_vec(), signature: vec![], name, os };
        proof.signature = key.sign_peer(&self.message(role, &proof));
        Ok(proof)
    }
    pub fn verify(&self, role: Role, proof: Option<&DeviceProof>) -> Result<Device> {
        let p = proof.context("missing v2 device proof; update both apps")?;
        ensure!(p.public_key.len() == 32 && p.signature.len() == 64 && p.name.len() <= 128 && p.os.len() <= 32, "invalid device proof fields");
        let device = Device { key: B64.encode(&p.public_key), name: p.name.clone(), os: p.os.clone() };
        device.validate()?;
        verify_peer(&p.public_key, &self.message(role, p), &p.signature)?;
        Ok(device)
    }
    pub fn confirmation(&self) -> &[u8] { &self.confirm }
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
    pub fn finish(self, host_spake: &[u8], host_confirm: &[u8], t: &Transcript) -> Result<SessionBinding> {
        let key = self.spake.finish(host_spake).map_err(|e| anyhow!("SPAKE2 failed: {e}"))?;
        if !verify(&key, ID_HOST, t, host_confirm) {
            bail!("wrong password, or the connection is being intercepted");
        }
        Ok(SessionBinding { transcript: t.clone(), confirm: confirmation(&key, ID_VIEWER, t) })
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

    pub fn binding(&self, viewer_confirm: &[u8]) -> Result<SessionBinding> {
        ensure!(self.verify_viewer(viewer_confirm), "wrong password");
        Ok(SessionBinding { transcript: self.transcript.clone(), confirm: viewer_confirm.to_vec() })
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
            Ok(confirm_viewer) => (true, host.verify_viewer(confirm_viewer.confirmation())),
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
    fn device_proofs_bind_role_password_session_fingerprints_and_labels() {
        fn bindings(t: Transcript) -> (SessionBinding, SessionBinding) {
            let (viewer, hello) = ViewerAuth::start("a test password");
            let (host, spake, confirm) = HostAuth::respond("a test password", &hello, t.clone()).unwrap();
            let a = viewer.finish(&spake, &confirm, &t).unwrap();
            let b = host.binding(a.confirmation()).unwrap();
            (a, b)
        }
        let (viewer, host) = bindings(transcript());
        let key = DeviceKey::from_seed(&[3; 32]).unwrap();
        let proof = viewer.sign(Role::Viewer, &key, "My PC".into(), "test".into()).unwrap();
        assert_eq!(host.verify(Role::Viewer, Some(&proof)).unwrap().key, key.public());
        assert!(host.verify(Role::Host, Some(&proof)).is_err());
        assert!(host.verify(Role::Viewer, None).is_err());
        assert!(bindings(transcript()).1.verify(Role::Viewer, Some(&proof)).is_err());
        let mut other = SessionBinding { transcript: transcript(), confirm: host.confirm.clone() };
        other.transcript.viewer_fingerprint.push('x');
        assert!(other.verify(Role::Viewer, Some(&proof)).is_err());
        for i in 0..5 {
            let mut bad = proof.clone();
            match i {
                0 => bad.public_key[0] ^= 1,
                1 => bad.signature[0] ^= 1,
                2 => bad.name.push('!'),
                3 => bad.os.push('!'),
                _ => bad.signature.truncate(63),
            }
            assert!(host.verify(Role::Viewer, Some(&bad)).is_err());
        }
        let reply = host.sign(Role::Host, &key, "Host".into(), "macos".into()).unwrap();
        assert_eq!(viewer.verify(Role::Host, Some(&reply)).unwrap().name, "Host");
    }

    #[test]
    fn fingerprint_extraction() {
        let sdp = "v=0\r\na=group:BUNDLE 0\r\na=fingerprint:sha-256 AB:CD:EF\r\nm=video 9\r\n";
        assert_eq!(fingerprint_from_sdp(sdp).unwrap(), "sha-256 ab:cd:ef");
        assert!(fingerprint_from_sdp("v=0\r\n").is_err());
        assert!(Transcript::from_sdp(sdp, "v=0").is_err());
    }

    #[test]
    fn the_same_fingerprint_in_several_places_is_one_fingerprint() {
        // A stack may name it for the session and again for each kind of media.
        let sdp = "v=0\r\na=fingerprint:sha-256 AB:CD\r\nm=application 9\r\na=fingerprint:sha-256 ab:cd\r\n\
                   m=video 9\r\na=fingerprint:sha-256  ab:cd \r\n";
        assert_eq!(fingerprint_from_sdp(sdp).unwrap(), "sha-256 ab:cd");
    }

    #[test]
    fn an_sdp_that_could_be_read_two_ways_is_refused() {
        let real = "a=fingerprint:sha-256 aa:aa";
        // Each of these is a fingerprint to some reader; the WebRTC stack takes the first form,
        // because it trims what follows `a=`.
        for planted in [
            "a= fingerprint:sha-256 ee:ee",
            "a=fingerprint :sha-256 ee:ee",
            "a=FINGERPRINT:sha-256 ee:ee",
            "  a=fingerprint:sha-256 ee:ee",
            "a=fingerprint:sha-1 aa:aa",
            "a=fingerprint:",
            "a=fingerprint",
        ] {
            for sdp in [
                format!("v=0\r\n{planted}\r\n{real}\r\nm=application 9\r\n"),
                format!("v=0\r\n{real}\r\nm=application 9\r\n{planted}\r\n"),
                // A carriage return alone ends a line for some readers and not for others.
                format!("v=0\r\na=x:y\r{planted}\r\n{real}\r\n"),
            ] {
                assert!(fingerprint_from_sdp(&sdp).is_err(), "{sdp:?}");
            }
        }
        // Planted alone, it is simply the fingerprint: the two ends then disagree and the
        // confirmations fail, which is the test above this one.
        assert_eq!(fingerprint_from_sdp("v=0\r\na= fingerprint:sha-256 ee:ee\r\n").unwrap(), "sha-256 ee:ee");
    }
}
