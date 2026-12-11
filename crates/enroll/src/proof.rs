//! One proof on one signaling WebSocket. No private key or reusable proof is sent.
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ring::signature::{self, Ed25519KeyPair, KeyPair};

pub const HEADER: &str = "x-lampodesk-device-challenge";
pub const REFUSED: &str = "device-proof-v1-refused";
pub const ACCEPTED: &str = "device-proof-v1-ok";
pub const LOCAL_TEST: &str = "local-test";

pub fn challenge() -> String {
    B64.encode(rand::random::<[u8; 32]>())
}

fn message(server: &str, challenge: &str) -> Result<Vec<u8>> {
    let nonce = decode::<32>(challenge)?;
    let mut data = b"lampodesk/signal/device-proof/v1\0".to_vec();
    data.extend_from_slice(server.as_bytes());
    data.push(0);
    data.extend_from_slice(&nonce);
    Ok(data)
}

fn decode<const N: usize>(s: &str) -> Result<[u8; N]> {
    ensure!(s.len() == (N * 8).div_ceil(6), "invalid device proof length");
    B64.decode(s)
        .ok()
        .and_then(|v| v.try_into().ok())
        .context("invalid device proof encoding")
}

pub fn valid_public_key(s: &str) -> bool {
    decode::<32>(s).is_ok()
}

pub struct DeviceKey(Ed25519KeyPair);

impl DeviceKey {
    pub fn from_seed(seed: &[u8]) -> Result<Self> {
        Ed25519KeyPair::from_seed_unchecked(seed)
            .map(Self)
            .map_err(|_| anyhow::anyhow!("invalid device key"))
    }
    pub fn public(&self) -> String {
        B64.encode(self.0.public_key().as_ref())
    }
    /// Peer signatures have a domain disjoint from the signaling server's challenge.
    pub fn sign_peer(&self, transcript: &[u8]) -> Vec<u8> {
        self.0.sign(&peer_message(transcript)).as_ref().to_vec()
    }
    pub fn raw_public(&self) -> &[u8] { self.0.public_key().as_ref() }
    pub fn prove(&self, server: &str, challenge: &str) -> Result<String> {
        let signature = self.0.sign(&message(server, challenge)?);
        Ok(format!("{}.{}", self.public(), B64.encode(signature.as_ref())))
    }
}

fn peer_message(transcript: &[u8]) -> Vec<u8> {
    let mut data = b"lampodesk/peer/device-proof/v2\0".to_vec();
    data.extend_from_slice(transcript);
    data
}

pub fn verify_peer(key: &[u8], transcript: &[u8], sig: &[u8]) -> Result<()> {
    ensure!(key.len() == 32 && sig.len() == 64, "invalid peer device proof length");
    signature::UnparsedPublicKey::new(&signature::ED25519, key).verify(&peer_message(transcript), sig)
        .map_err(|_| anyhow::anyhow!("invalid peer device signature"))
}

pub fn verify<'a>(server: &str, challenge: &str, proof: &'a str) -> Result<&'a str> {
    let (public, sig) = proof.split_once('.').context("invalid device proof")?;
    let key = signature::UnparsedPublicKey::new(&signature::ED25519, decode::<32>(public)?);
    key.verify(&message(server, challenge)?, &decode::<64>(sig)?)
        .map_err(|_| anyhow::anyhow!("device proof refused"))?;
    Ok(public)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn proof_is_bound_to_key_socket_and_server() {
        let key = DeviceKey::from_seed(&[1; 32]).unwrap();
        let nonce = challenge();
        let signed = key.prove("wss://one", &nonce).unwrap();
        assert_eq!(verify("wss://one", &nonce, &signed).unwrap(), key.public());
        assert!(verify("wss://one", &challenge(), &signed).is_err());
        assert!(verify("wss://two", &nonce, &signed).is_err());
        let other = DeviceKey::from_seed(&[2; 32]).unwrap().public();
        assert!(verify("wss://one", &nonce, &signed.replace(&key.public(), &other)).is_err());
    }
}
