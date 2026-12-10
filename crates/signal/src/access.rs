//! What is decided about a connection before it is one.
//!
//! The checks here run on the WebSocket request, while the server holds nothing for the caller
//! yet: no place in its tables, no queue, no session. Whoever is refused here has cost the
//! server one request.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Mutex;

use lampodesk_enroll::{key_from_header, refusal, DEVICE_HEADER, KEY_HEADER, REFUSAL_HEADER};
pub use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::{self, StatusCode};

use crate::keys::{Denied, Proven, Store};

pub struct Gate {
    /// None on a server that serves anybody.
    keys: Option<Mutex<Store>>,
}

impl Gate {
    pub fn requires_key(&self) -> bool { self.keys.is_some() }

    pub fn new(keys: Option<Store>) -> Self {
        Self { keys: keys.map(Mutex::new) }
    }

    pub(crate) fn store(&self) -> Option<std::sync::MutexGuard<'_, Store>> {
        // A check that panicked half way leaves keys that are still the keys.
        self.keys.as_ref().map(|keys| keys.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    /// Decides whether the request becomes a connection. On a server that keeps keys, returns
    /// the id of the key it was let in by.
    // The refusal is the response the WebSocket library sends, in the type it asks for.
    #[cfg(test)]
    #[allow(clippy::result_large_err)]
    pub fn admit(&self, request: &Request, addr: SocketAddr) -> Result<Option<String>, ErrorResponse> {
        self.check(request, addr, true)
    }

    #[allow(clippy::result_large_err)]
    pub fn precheck(&self, request: &Request, addr: SocketAddr) -> Result<Option<String>, ErrorResponse> {
        self.check(request, addr, false)
    }

    /// Lets in a device that has proved its signing key, by the key and the secret its request
    /// showed. A device key becomes that device's on its first use and lets no other in after;
    /// a shared key lets in the devices the administrator registered. Returns the key's id,
    /// and whether the key is the device's own.
    pub fn admit_device(&self, request: &Request, addr: SocketAddr, proven: Proven) -> Result<(String, bool), Denied> {
        let text = |name: &str| request.headers().get(name).and_then(|value| value.to_str().ok());
        let key = text(KEY_HEADER).and_then(key_from_header).ok_or(Denied::Invalid)?;
        let device = text(DEVICE_HEADER);
        off_the_runtime(|| match self.store() {
            Some(mut store) => {
                let id = store.check_access(Some(key), device, addr.ip(), true, Some(proven))?;
                let own = store.is_device_key(&id);
                Ok((id, own))
            }
            None => Err(Denied::Busy),
        })
    }

    #[allow(clippy::result_large_err)]
    fn check(&self, request: &Request, addr: SocketAddr, bind: bool) -> Result<Option<String>, ErrorResponse> {
        // The apps do not send this header, and a browser always does for a page's script. A
        // page somebody was lured to must not be able to use their network's access to this
        // server.
        if request.headers().contains_key("origin") {
            return Err(refuse(StatusCode::FORBIDDEN, refusal::ORIGIN));
        }
        if self.keys.is_none() {
            return Ok(None);
        }
        // Whoever shows nothing is answered without the keys being looked at: that is most of
        // what a stranger can send, and it waits on nothing.
        if !request.headers().contains_key(KEY_HEADER) {
            return Err(refuse(StatusCode::UNAUTHORIZED, refusal::KEY_REQUIRED));
        }
        let text = |name: &str| request.headers().get(name).and_then(|value| value.to_str().ok());
        // Something in the key's place that is not a key is a wrong key, not a missing one.
        let Some(key) = text(KEY_HEADER).and_then(key_from_header) else {
            return Err(refuse(StatusCode::UNAUTHORIZED, refusal::KEY_INVALID));
        };
        let device = text(DEVICE_HEADER);
        // Tying a key to its device writes the file. That is not done on a thread the other
        // connections are waiting for.
        let checked = off_the_runtime(|| match self.store() {
            Some(mut store) => store.check_access(Some(key), device, addr.ip(), bind, None),
            None => Err(Denied::Busy),
        });
        match checked {
            Ok(id) => Ok(Some(id)),
            Err(Denied::Required) => Err(refuse(StatusCode::UNAUTHORIZED, refusal::KEY_REQUIRED)),
            Err(Denied::Invalid) => Err(refuse(StatusCode::UNAUTHORIZED, refusal::KEY_INVALID)),
            // The second is not decided on the request alone: no signing key is proved yet.
            Err(Denied::OtherDevice | Denied::UnknownDevice) => Err(refuse(StatusCode::FORBIDDEN, refusal::OTHER_DEVICE)),
            Err(Denied::Busy) => Err(refuse(StatusCode::SERVICE_UNAVAILABLE, refusal::UNAVAILABLE)),
        }
    }

    /// Writes down when keys were last used and returns the keys that still let a connection
    /// in. None on a server that keeps no keys.
    pub fn sweep(&self) -> Option<HashSet<String>> {
        let mut store = self.store()?;
        store.flush();
        Some(store.live().into_iter().collect())
    }
}

/// Runs something that may wait on a file, without holding up the connections that share this
/// thread. Where the runtime has one thread only (the tests), it runs in place.
fn off_the_runtime<T>(work: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(work),
        _ => work(),
    }
}

fn refuse(status: StatusCode, reason: &'static str) -> ErrorResponse {
    let mut response = http::Response::new(Some(reason.to_string()));
    *response.status_mut() = status;
    // In a header as well as in the body: a proxy on the way may hold the body back or wrap
    // it, and the app is to tell its user why.
    let headers = response.headers_mut();
    headers.insert(REFUSAL_HEADER, http::HeaderValue::from_static(reason));
    headers.insert(http::header::CONTENT_LENGTH, http::HeaderValue::from(reason.len()));
    headers.insert(http::header::CONTENT_TYPE, http::HeaderValue::from_static("text/plain"));
    response
}

#[cfg(test)]
mod tests {
    use lampodesk_enroll::{key_header_value, new_secret, ConnectionCode};

    use super::*;
    use crate::keys::Kind;

    fn request(headers: &[(&str, &str)]) -> Request {
        let mut builder = Request::builder().uri("/");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder.body(()).unwrap()
    }

    fn addr() -> SocketAddr {
        "203.0.113.7:50000".parse().unwrap()
    }

    fn reason(result: Result<Option<String>, ErrorResponse>) -> (u16, String) {
        let response = result.expect_err("refused");
        (response.status().as_u16(), response.body().clone().unwrap_or_default())
    }

    #[test]
    fn an_open_server_takes_anybody_but_a_web_page() {
        let gate = Gate::new(None);
        assert_eq!(gate.admit(&request(&[]), addr()).unwrap(), None);
        assert_eq!(reason(gate.admit(&request(&[("origin", "https://evil.example")]), addr())), (403, "origin-not-allowed".into()));
        assert!(gate.sweep().is_none());
    }

    #[test]
    fn a_server_with_keys_says_why_it_refuses() {
        let path = std::env::temp_dir().join(format!("lampodesk-gate-{}", std::process::id())).join("keys.json");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let (mut store, _) = Store::create(&path, "wss://signal.example.com", false).unwrap();
        let (record, code) = store.add("a", Kind::Device).unwrap();
        let key = key_header_value(&ConnectionCode::decode(&code).unwrap().key);
        let (mine, other) = (new_secret(), new_secret());
        let gate = Gate::new(Some(store));

        assert_eq!(reason(gate.admit(&request(&[]), addr())), (401, "key-required".into()));
        assert_eq!(reason(gate.admit(&request(&[("authorization", "Bearer nonsense")]), addr())), (401, "key-invalid".into()));
        assert_eq!(reason(gate.admit(&request(&[("authorization", "Basic abc")]), addr())), (401, "key-invalid".into()));
        let unknown = key_header_value(&new_secret());
        assert_eq!(
            reason(gate.admit(&request(&[("authorization", &unknown), ("x-lampodesk-device", &mine)]), addr())),
            (401, "key-invalid".into())
        );

        let with = |device: &str| request(&[("authorization", key.as_str()), ("x-lampodesk-device", device)]);
        assert_eq!(gate.admit(&with(&mine), addr()).unwrap(), Some(record.id.clone()));
        assert_eq!(reason(gate.admit(&with(&other), addr())), (403, "key-other-device".into()));
        // A page that somehow had the key and the secret is still a page.
        let from_a_page =
            request(&[("authorization", key.as_str()), ("x-lampodesk-device", mine.as_str()), ("origin", "https://x.example")]);
        assert_eq!(reason(gate.admit(&from_a_page, addr())).0, 403);

        assert_eq!(gate.sweep().unwrap(), HashSet::from([record.id]));
    }
}
