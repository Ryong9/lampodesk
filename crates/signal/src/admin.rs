//! The administrator's page: issuing and revoking keys from a browser.
//!
//! It is served on this machine only. An administrator of a server somewhere else forwards the
//! port over SSH and opens the page in their own browser; no login faces the internet.
//!
//! "This machine only" is not yet "the administrator only": other accounts on the machine reach
//! a loopback port too, and so does any web page open in a browser here, by asking the browser
//! to fetch from it. So every request to the interface carries a token that only someone able
//! to read the token file (its owner) has, the page is told the token in the part of its
//! address that browsers do not send or log, and requests whose Host or Origin is not this
//! page's own are refused before anything else is looked at.

use std::collections::HashSet;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{self, HeaderValue};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Semaphore};

use crate::access::Gate;
use crate::keys::{self, Kind, Store};
use crate::{drop_revoked, State};

/// The header the page and the commands show the token in.
const TOKEN_HEADER: &str = "x-lampodesk-admin";
/// A request's body is a name and a flag.
const MAX_BODY_BYTES: usize = 4096;
/// A request that is not finished in this time is dropped.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Connections to the page at once. A browser uses a handful.
const MAX_CONNECTIONS: usize = 16;

const PAGE: &str = include_str!("admin.html");

/// Where the token of a server's page is kept, beside its key file.
pub fn token_path(keys: &Path) -> PathBuf {
    keys::beside(keys, ".admin-token")
}

/// Takes away the token of an earlier run: it opens nothing any more.
pub fn forget_token(keys: &Path) {
    let _ = std::fs::remove_file(token_path(keys));
}

/// Makes the token of this run and writes it where only the file's owner reads it.
pub fn new_token(keys: &Path) -> Result<String> {
    let token = lampodesk_enroll::new_secret();
    let path = token_path(keys);
    // Replaced, not rewritten: the file from the last run may be readable by someone it
    // should not be.
    let _ = std::fs::remove_file(&path);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::io::Write;
    options
        .open(&path)
        .and_then(|mut file| file.write_all(token.as_bytes()))
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(token)
}

/// The address to open in a browser, for whoever may read the token file.
pub fn url(keys: &Path, listen: SocketAddr) -> Result<String> {
    let path = token_path(keys);
    let token = std::fs::read_to_string(&path)
        .with_context(|| format!("reading {}; the page exists while the server runs with --keys", path.display()))?;
    Ok(format!("http://{listen}/#{}", token.trim()))
}

pub struct Admin {
    gate: Arc<Gate>,
    state: Arc<Mutex<State>>,
    token: String,
    /// The Host this page answers to: its own address, as numbers. Not the name `localhost`:
    /// that name may lead to another address of this machine, where somebody else can listen,
    /// and a page opened there by mistake would be handed the token.
    host: String,
}

impl Admin {
    pub fn new(gate: Arc<Gate>, state: Arc<Mutex<State>>, token: String, listen: SocketAddr) -> Result<Self> {
        if !listen.ip().is_loopback() {
            bail!("the administrator's page is served on this machine only; {listen} is not an address of this machine alone");
        }
        Ok(Self { gate, state, token, host: listen.to_string() })
    }

    fn own_host(&self, value: Option<&HeaderValue>) -> bool {
        value.and_then(|v| v.to_str().ok()).is_some_and(|host| host == self.host)
    }

    fn own_origin(&self, value: &HeaderValue) -> bool {
        value.to_str().ok().and_then(|origin| origin.strip_prefix("http://")).is_some_and(|host| host == self.host)
    }
}

pub async fn serve(listener: TcpListener, admin: Arc<Admin>) {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                log::warn!("the administrator's page could not accept a connection: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
        let admin = admin.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let service = service_fn(move |request| {
                let admin = admin.clone();
                async move { Ok::<_, Infallible>(answer(&admin, request).await) }
            });
            let connection = hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .header_read_timeout(REQUEST_TIMEOUT)
                .timer(hyper_util::rt::TokioTimer::new())
                .serve_connection(TokioIo::new(stream), service);
            let _ = tokio::time::timeout(REQUEST_TIMEOUT * 2, connection).await;
        });
    }
}

type Reply = Response<Full<Bytes>>;

fn reply(status: StatusCode, content_type: &'static str, body: impl Into<Bytes>) -> Reply {
    let mut response = Response::new(Full::new(body.into()));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    // Nothing here is to be kept by a browser or a proxy, shown inside another page, or told
    // to the next page visited.
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'"),
    );
    response
}

fn refuse(status: StatusCode, why: &str) -> Reply {
    json(status, &Failure { error: why.to_string() })
}

fn json(status: StatusCode, value: &impl Serialize) -> Reply {
    match serde_json::to_vec(value) {
        Ok(body) => reply(status, "application/json", body),
        Err(_) => reply(StatusCode::INTERNAL_SERVER_ERROR, "application/json", r#"{"error":"internal"}"#),
    }
}

#[derive(Serialize)]
struct Failure {
    error: String,
}

/// A key as the page shows it. Neither the key nor anything it could be worked out from.
#[derive(Serialize)]
struct KeyView {
    id: String,
    name: String,
    shared: bool,
    taken: bool,
    revoked: bool,
    created: u64,
    last_used: Option<u64>,
    last_addr: Option<String>,
}

#[derive(Serialize)]
struct Listing {
    public_url: String,
    /// Where the relay is that connection codes carry, if any. Not its account.
    relay: Option<String>,
    now: u64,
    keys: Vec<KeyView>,
}

#[derive(Deserialize)]
struct NewKey {
    name: String,
    #[serde(default)]
    shared: bool,
}

#[derive(Serialize)]
struct Issued {
    id: String,
    name: String,
    code: String,
}

fn listing(store: &mut Store) -> Listing {
    let keys = store
        .list()
        .into_iter()
        .map(|key| KeyView {
            taken: key.bound(),
            shared: key.kind == Kind::Shared,
            id: key.id,
            name: key.name,
            revoked: key.revoked,
            created: key.created,
            last_used: key.last_used,
            last_addr: key.last_addr,
        })
        .collect();
    let relay = store.relay_urls().map(|urls| urls.join(", "));
    Listing { public_url: store.public_url().to_string(), relay, now: keys::now(), keys }
}

/// Compares without stopping at the first difference.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn answer(admin: &Admin, request: Request<Incoming>) -> Reply {
    // Whose page is being asked for. A page from elsewhere that got a browser here to look up
    // a name of its own as this machine's address still says its own name.
    if !admin.own_host(request.headers().get(header::HOST)) {
        return refuse(StatusCode::FORBIDDEN, "not this page's address");
    }
    if request.headers().get(header::ORIGIN).is_some_and(|origin| !admin.own_origin(origin)) {
        return refuse(StatusCode::FORBIDDEN, "asked for by another page");
    }
    let path = request.uri().path().to_string();
    if request.method() == Method::GET && path == "/" {
        return reply(StatusCode::OK, "text/html; charset=utf-8", PAGE);
    }
    if !path.starts_with("/api/") {
        return refuse(StatusCode::NOT_FOUND, "no such page");
    }
    let shown = request.headers().get(TOKEN_HEADER).map(HeaderValue::as_bytes).unwrap_or_default();
    if !same(shown, admin.token.as_bytes()) {
        return refuse(StatusCode::UNAUTHORIZED, "open the page again from the address `lampodesk-signal admin-url` prints");
    }

    let method = request.method().clone();
    let body = match Limited::new(request.into_body(), MAX_BODY_BYTES).collect().await {
        Ok(body) => body.to_bytes(),
        Err(_) => return refuse(StatusCode::PAYLOAD_TOO_LARGE, "too much was sent"),
    };
    let parts: Vec<String> = path.trim_start_matches("/api/").split('/').map(str::to_string).collect();
    // Everything that touches the keys reads or writes their file. It is done on a thread that
    // nothing else waits for, with the keys held and nothing awaited meanwhile.
    let gate = admin.gate.clone();
    let worked = tokio::task::spawn_blocking(move || work(&gate, &method, &parts, &body)).await;
    let Ok((answer, live_after_revoke)) = worked else {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, "the request could not be carried out");
    };
    if let Some(live) = live_after_revoke {
        // Its connections end now, not at the next sweep.
        drop_revoked(&*admin.state.lock().await, &live);
    }
    answer
}

/// Carries out one request on the keys. Returns the answer, and after a revocation the keys
/// that still let a connection in.
fn work(gate: &Gate, method: &Method, parts: &[String], body: &[u8]) -> (Reply, Option<HashSet<String>>) {
    let Some(mut store) = gate.store() else {
        return (refuse(StatusCode::NOT_FOUND, "this server keeps no keys"), None);
    };
    let failed = |e: anyhow::Error| refuse(StatusCode::BAD_REQUEST, &format!("{e:#}"));
    let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
    match (method, parts.as_slice()) {
        (&Method::GET, ["keys"]) => (json(StatusCode::OK, &listing(&mut store)), None),
        (&Method::POST, ["keys"]) => {
            let Ok(new) = serde_json::from_slice::<NewKey>(body) else {
                return (refuse(StatusCode::BAD_REQUEST, "a key needs a name"), None);
            };
            let kind = if new.shared { Kind::Shared } else { Kind::Device };
            let answer = match store.add(&new.name, kind) {
                Ok((record, code)) => {
                    log::info!("the administrator's page issued key {} (\"{}\")", record.id, record.name);
                    json(StatusCode::OK, &Issued { id: record.id, name: record.name, code })
                }
                Err(e) => failed(e),
            };
            (answer, None)
        }
        (&Method::POST, ["keys", id, "revoke"]) => match store.revoke(id) {
            Ok(record) => {
                log::info!("the administrator's page revoked key {} (\"{}\")", record.id, record.name);
                let live = store.live().into_iter().collect();
                (json(StatusCode::OK, &Issued { id: record.id, name: record.name, code: String::new() }), Some(live))
            }
            Err(e) => (failed(e), None),
        },
        (&Method::POST, ["keys", id, "unbind"]) => match store.unbind(id) {
            Ok(record) => {
                log::info!("the administrator's page untied key {} (\"{}\") from its device", record.id, record.name);
                (json(StatusCode::OK, &Issued { id: record.id, name: record.name, code: String::new() }), None)
            }
            Err(e) => (failed(e), None),
        },
        (&Method::GET, ["keys", id, "code"]) => {
            let answer = match store.code(id) {
                Ok(code) => {
                    log::info!("the administrator's page showed the code of key {id} again");
                    json(StatusCode::OK, &Issued { id: id.to_string(), name: String::new(), code })
                }
                Err(e) => failed(e),
            };
            (answer, None)
        }
        (&Method::POST, ["prune"]) => {
            let answer = match store.prune() {
                Ok(removed) => {
                    log::info!("the administrator's page removed the records of {removed} revoked keys");
                    json(StatusCode::OK, &listing(&mut store))
                }
                Err(e) => failed(e),
            };
            (answer, None)
        }
        _ => (refuse(StatusCode::NOT_FOUND, "no such request"), None),
    }
}
