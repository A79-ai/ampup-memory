//! The OAuth routes the front mounts: metadata, `/register`, `/authorize` (and its `/authorize/wait` poll), `/token`
//! and `/revoke`. No fallback: the front's own fallback forwards everything else to the engine.

use std::collections::HashMap;
use std::net::IpAddr;

use anyhow::Result;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64::Engine;
use serde_json::{Value, json};

use super::check;
use super::store::{
    self, Access, Code, Grant, Pending, Refresh, Status, Store, hash, now, random_hex,
};
use super::{OauthState, SCOPE, app_of, cimd, keys, lifetimes, page};
use crate::front::proxy::Peer;

/// How long a browser has to get its request approved, and an approved one to redeem its code.
const REQUEST_SECS: u64 = 600;
const CODE_SECS: u64 = 120;
/// Requests waiting for approval in one window (past it a new one is refused: no one pushes out another's), and those
/// of one address (whose own oldest makes room for its newest: a page reloaded, an app retrying).
const MAX_WAITING: usize = 10;
const MAX_WAITING_PER_PEER: usize = 2;
/// Authorization requests and DCR clients one window takes, and one address (an IPv4 address, an IPv6 /64) in it.
const MAX_REQUESTS: u32 = 100;
const MAX_REGISTRATIONS: u32 = 20;
const MAX_PEER_REQUESTS: u32 = 10;
const MAX_PEER_REGISTRATIONS: u32 = 5;

pub fn router(state: OauthState) -> Router {
    Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(resource_root).options(preflight),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(resource_mcp).options(preflight),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(server_metadata).options(preflight),
        )
        .route(
            "/register",
            axum::routing::post(register).options(preflight),
        )
        .route("/authorize", get(authorize))
        .route("/authorize/wait", get(wait))
        .route("/token", axum::routing::post(token).options(preflight))
        .route("/revoke", axum::routing::post(revoke).options(preflight))
        .with_state(state)
}

/// This server's own URL, from the request's Host (HTTP/1.1) or its authority (HTTP/2, which has no Host header), as
/// the front's `WWW-Authenticate` names it.
fn base(h: &HeaderMap, uri: &Uri) -> Option<String> {
    let host = match h.get(header::HOST) {
        Some(v) => v.to_str().ok()?.to_string(),
        None => uri.authority()?.to_string(),
    };
    if host.is_empty()
        || host.len() > 255
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-.:[]".contains(&b))
    {
        return None;
    }
    Some(format!("https://{}", host.to_ascii_lowercase()))
}

fn cors(mut r: Response) -> Response {
    r.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    r
}

async fn preflight() -> Response {
    let mut r = cors(StatusCode::NO_CONTENT.into_response());
    let h = r.headers_mut();
    h.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("authorization, content-type, mcp-protocol-version"),
    );
    h.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("600"),
    );
    r
}

fn json_reply(status: StatusCode, v: Value) -> Response {
    let mut r = (status, axum::Json(v)).into_response();
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r.headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    cors(r)
}

/// An OAuth error (RFC 6749 §5.2): 400, or 401 for `invalid_client`.
fn oauth_error(error: &str, description: &str) -> Response {
    let status = if error == "invalid_client" {
        StatusCode::UNAUTHORIZED
    } else if error == "temporarily_unavailable" {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::BAD_REQUEST
    };
    json_reply(
        status,
        json!({"error": error, "error_description": description}),
    )
}

fn no_host() -> Response {
    oauth_error("invalid_request", "no usable Host header")
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    let done = tokio::task::spawn_blocking(f).await;
    done.map_err(|e| anyhow::anyhow!(crate::stopped(&e)))
}

fn resource_metadata(base: &str, resource: String) -> Response {
    json_reply(
        StatusCode::OK,
        json!({
            "resource": resource,
            "authorization_servers": [base],
            "scopes_supported": [SCOPE],
            "bearer_methods_supported": ["header"],
            "resource_name": "AmpUp Memory (personal)",
        }),
    )
}

async fn resource_root(headers: HeaderMap, uri: Uri) -> Response {
    match base(&headers, &uri) {
        Some(b) => resource_metadata(&b, b.clone()),
        None => no_host(),
    }
}

async fn resource_mcp(headers: HeaderMap, uri: Uri) -> Response {
    match base(&headers, &uri) {
        Some(b) => resource_metadata(&b, format!("{b}/mcp")),
        None => no_host(),
    }
}

async fn server_metadata(headers: HeaderMap, uri: Uri) -> Response {
    let Some(b) = base(&headers, &uri) else {
        return no_host();
    };
    json_reply(
        StatusCode::OK,
        json!({
            "issuer": b,
            "authorization_endpoint": format!("{b}/authorize"),
            "token_endpoint": format!("{b}/token"),
            "registration_endpoint": format!("{b}/register"),
            "revocation_endpoint": format!("{b}/revoke"),
            "scopes_supported": [SCOPE],
            "response_types_supported": ["code"],
            "response_modes_supported": ["query"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none", "client_secret_post", "client_secret_basic"],
            "revocation_endpoint_auth_methods_supported": ["none", "client_secret_post", "client_secret_basic"],
            "client_id_metadata_document_supported": true,
            "authorization_response_iss_parameter_supported": true,
        }),
    )
}

// ---------------------------------------------------------------------------------------------------------------
// Dynamic Client Registration (RFC 7591)

/// The connection's peer, as the front's listener sets it (None where nothing set it: a test).
fn peer_ip(peer: Option<Extension<Peer>>) -> Option<IpAddr> {
    peer.map(|Extension(p)| p.0.ip())
}

async fn register(
    State(st): State<OauthState>,
    peer: Option<Extension<Peer>>,
    body: Bytes,
) -> Response {
    let ip = peer_ip(peer);
    let Ok(Value::Object(m)) = serde_json::from_slice::<Value>(&body) else {
        return json_reply(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid_client_metadata", "error_description": "the body isn't a JSON object"}),
        );
    };
    let bad = |error: &str, why: &str| {
        json_reply(
            StatusCode::BAD_REQUEST,
            json!({"error": error, "error_description": why}),
        )
    };
    let uris: Vec<String> = m
        .get("redirect_uris")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if uris.is_empty() || uris.len() > 10 {
        return bad("invalid_redirect_uri", "redirect_uris: one to ten URIs");
    }
    if let Some(u) = uris.iter().find(|u| !check::redirect_uri_ok(u)) {
        return bad(
            "invalid_redirect_uri",
            &format!("{u}: a redirect URI is https, or http on localhost or a loopback address"),
        );
    }
    let method = m
        .get("token_endpoint_auth_method")
        .and_then(Value::as_str)
        .unwrap_or("client_secret_basic")
        .to_string();
    if !["none", "client_secret_post", "client_secret_basic"].contains(&method.as_str()) {
        return bad(
            "invalid_client_metadata",
            "token_endpoint_auth_method: none, client_secret_post or client_secret_basic",
        );
    }
    let list = |k: &str, default: &[&str]| -> Vec<String> {
        m.get(k)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_else(|| default.iter().map(|s| s.to_string()).collect())
    };
    let grants = list("grant_types", &["authorization_code"]);
    if grants
        .iter()
        .any(|g| g != "authorization_code" && g != "refresh_token")
    {
        return bad(
            "invalid_client_metadata",
            "grant_types: authorization_code and refresh_token only",
        );
    }
    let responses = list("response_types", &["code"]);
    if responses.iter().any(|r| r != "code") {
        return bad("invalid_client_metadata", "response_types: code only");
    }
    let name = m
        .get("client_name")
        .and_then(Value::as_str)
        .map(|n| check::display_text(n, 100))
        .filter(|n| !n.is_empty());
    let client_id = format!("mpc_{}", random_hex(16));
    let secret = (method != "none").then(|| format!("mps_{}", random_hex(32)));
    let t = now();
    let st2 = st.clone();
    let (dir, id, n, u, mth, sh) = (
        st.dir.clone(),
        client_id.clone(),
        name.clone(),
        uris.clone(),
        method.clone(),
        secret.as_deref().map(hash),
    );
    let done = blocking(move || {
        store::change(&dir, |s| {
            let Some(w) = s.open_window(t) else {
                return Err("closed");
            };
            if w.registrations >= MAX_REGISTRATIONS {
                return Err("full");
            }
            if !st2.peer_take(&w.id, ip, true, MAX_PEER_REGISTRATIONS) {
                return Err("peer");
            }
            if let Some(w) = s.window.as_mut() {
                w.registrations += 1;
            }
            s.clients.insert(
                id,
                store::Client {
                    name: n,
                    redirect_uris: u,
                    auth_method: mth,
                    secret_hash: sh,
                    created: t,
                },
            );
            Ok(())
        })
    })
    .await;
    match done {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err("full"))) => {
            return json_reply(
                StatusCode::TOO_MANY_REQUESTS,
                json!({"error": "access_denied", "error_description": "too many registrations in this pairing window"}),
            );
        }
        Ok(Ok(Err("peer"))) => {
            return json_reply(
                StatusCode::TOO_MANY_REQUESTS,
                json!({"error": "access_denied", "error_description": "too many registrations from this address in this pairing window"}),
            );
        }
        Ok(Ok(Err(_))) => {
            return json_reply(
                StatusCode::FORBIDDEN,
                json!({"error": "access_denied", "error_description": "no pairing window is open: on the Mac, run `ampup-memory connect`, then add the server again"}),
            );
        }
        Ok(Err(e)) | Err(e) => {
            eprintln!("oauth: register: {e:#}");
            return oauth_error("temporarily_unavailable", "couldn't save the registration");
        }
    }
    let mut out = json!({
        "client_id": client_id,
        "client_id_issued_at": t,
        "redirect_uris": uris,
        "token_endpoint_auth_method": method,
        "grant_types": grants,
        "response_types": responses,
    });
    if let Some(n) = name {
        out["client_name"] = json!(n);
    }
    if let Some(s) = secret {
        out["client_secret"] = json!(s);
        out["client_secret_expires_at"] = json!(0);
    }
    json_reply(StatusCode::CREATED, out)
}

// ---------------------------------------------------------------------------------------------------------------
// Authorization

/// A redirect back to the client, with `iss` (RFC 9207) on success and error alike.
fn back_to(redirect: &str, params: &[(&str, &str)]) -> Response {
    let to = check::with_query(redirect, params);
    let mut r = StatusCode::SEE_OTHER.into_response();
    if let Ok(v) = HeaderValue::from_str(&to) {
        r.headers_mut().insert(header::LOCATION, v);
    }
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    r
}

/// An error for the client, on a page with a link to it rather than a redirect: nothing the owner approved led
/// here, so the browser isn't sent to the client's URI by itself (else any registered redirect URI would make this
/// server an open redirector while a window is open). Only an approved request redirects ([`wait`]).
fn error_back(redirect: &str, error: &str, why: &str, state: Option<&str>, iss: &str) -> Response {
    let mut p = vec![("error", error), ("error_description", why)];
    if let Some(s) = state {
        p.push(("state", s));
    }
    p.push(("iss", iss));
    page::refused(why, &check::with_query(redirect, &p))
}

async fn authorize(
    State(st): State<OauthState>,
    peer: Option<Extension<Peer>>,
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(iss) = base(&headers, &uri) else {
        return page::message(
            StatusCode::BAD_REQUEST,
            "Bad request",
            "This request has no usable Host.",
        );
    };
    let ip = peer_ip(peer);
    let from = ip.map(|i| crate::front::ratelimit::client_key(i).to_string());
    let t = now();
    let dir = st.dir.clone();
    let window = match blocking(move || store::read(&dir).map(|s| s.open_window(t).cloned())).await
    {
        Ok(Ok(w)) => w,
        _ => {
            return page::message(
                StatusCode::SERVICE_UNAVAILABLE,
                "Try again",
                "The server couldn't read its pairing state.",
            );
        }
    };
    let Some(window) = window else {
        return page::message(
            StatusCode::FORBIDDEN,
            "No pairing window is open",
            "On your Mac, run `ampup-memory connect`, then connect the app again. Apps are connected only \
             while that runs, and only with the code it asks for.",
        );
    };
    let Some(client_id) = q.get("client_id").filter(|c| !c.is_empty()).cloned() else {
        return page::message(
            StatusCode::BAD_REQUEST,
            "Bad request",
            "client_id is missing.",
        );
    };
    // Who the client is, and where it may be sent back to.
    let (client_name, registered) = if client_id.starts_with("https://") {
        match cimd::client(&st.inner.cimd, &client_id).await {
            Ok(d) => (d.client_name, d.redirect_uris),
            Err(e) => {
                // Why, only in the log: told to whoever asks, it would say which names resolve and which hosts
                // answer from here.
                eprintln!(
                    "{} oauth: client metadata {} could not be used: {}",
                    humantime::format_rfc3339_seconds(std::time::SystemTime::now()),
                    check::display_text(&client_id, 200),
                    check::display_text(&format!("{e:#}"), 300)
                );
                return page::message(
                    StatusCode::BAD_REQUEST,
                    "This app can't connect",
                    "Its client metadata could not be fetched. The server's log (front.log) says why.",
                );
            }
        }
    } else {
        let dir = st.dir.clone();
        let id = client_id.clone();
        match blocking(move || store::read(&dir).map(|s| s.clients.get(&id).cloned())).await {
            Ok(Ok(Some(c))) => (
                c.name.unwrap_or_else(|| "An app".to_string()),
                c.redirect_uris,
            ),
            _ => {
                return page::message(
                    StatusCode::BAD_REQUEST,
                    "This app can't connect",
                    "Its client_id isn't registered here. Remove the server from the app and add it again.",
                );
            }
        }
    };
    let redirect = match q.get("redirect_uri") {
        Some(r) if registered.iter().any(|reg| check::redirect_matches(reg, r)) => r.clone(),
        Some(r) => {
            return page::message(
                StatusCode::BAD_REQUEST,
                "This app can't connect",
                &format!("Its redirect URI {r} isn't one it registered."),
            );
        }
        None if registered.len() == 1 => registered[0].clone(),
        None => {
            return page::message(
                StatusCode::BAD_REQUEST,
                "Bad request",
                "redirect_uri is missing.",
            );
        }
    };
    // From here on, errors go back to the client.
    let state = q.get("state").cloned();
    let fail = |e: &str, why: &str| error_back(&redirect, e, why, state.as_deref(), &iss);
    if q.get("response_type").map(String::as_str) != Some("code") {
        return fail("unsupported_response_type", "response_type must be code");
    }
    if q.get("code_challenge_method").map(String::as_str) != Some("S256") {
        return fail(
            "invalid_request",
            "PKCE with code_challenge_method S256 is required",
        );
    }
    let challenge = q.get("code_challenge").cloned().unwrap_or_default();
    if !check::challenge_ok(&challenge) {
        return fail("invalid_request", "code_challenge isn't an S256 challenge");
    }
    let resource = match q.get("resource") {
        Some(r) if check::resource_ok(&iss, r) => r.trim_end_matches('/').to_string(),
        Some(_) => return fail("invalid_target", "resource isn't this server"),
        None => format!("{iss}/mcp"),
    };
    let app = window.app.clone().unwrap_or_else(|| app_of(&client_name));
    let id = random_hex(16);
    let p = Pending {
        window: window.id.clone(),
        client_id,
        client_name,
        redirect_uri: redirect.clone(),
        state: state.clone(),
        code_challenge: challenge,
        scope: SCOPE.to_string(),
        resource,
        issuer: iss.clone(),
        app,
        code: String::new(),
        peer: from.clone(),
        created: t,
        expires: t + REQUEST_SECS,
        status: Status::Waiting,
        grant: None,
        access_secs: window.access_secs,
        refresh_secs: window.refresh_secs,
    };
    let dir = st.dir.clone();
    let st2 = st.clone();
    let (rid, wid) = (id.clone(), window.id.clone());
    let made = blocking(move || {
        store::change(&dir, |s| -> std::result::Result<Pending, &'static str> {
            match s.open_window(t) {
                Some(w) if w.id == wid && w.requests >= MAX_REQUESTS => return Err("full"),
                Some(w) if w.id == wid => {}
                _ => return Err("closed"),
            }
            if !st2.peer_take(&wid, ip, false, MAX_PEER_REQUESTS) {
                return Err("peer");
            }
            // This address's own older requests make room for its new one ...
            let mut mine: Vec<(u64, String)> = s
                .pending
                .iter()
                .filter(|(_, o)| o.status == Status::Waiting && o.window == wid && o.peer == from)
                .map(|(k, o)| (o.created, k.clone()))
                .collect();
            mine.sort();
            while mine.len() >= MAX_WAITING_PER_PEER {
                let (_, k) = mine.remove(0);
                if let Some(o) = s.pending.get_mut(&k) {
                    o.status = Status::Denied;
                }
            }
            // ... but no one pushes out another's: with too many waiting, the new one is refused.
            let waiting = s
                .pending
                .values()
                .filter(|o| o.status == Status::Waiting && o.window == wid)
                .count();
            if waiting >= MAX_WAITING {
                return Err("waiting");
            }
            if let Some(w) = s.window.as_mut() {
                w.requests += 1;
            }
            // Six digits no other request of this window had, whatever became of it.
            let mut p = p;
            loop {
                let c = store::random_code6();
                if !s.pending.values().any(|o| o.window == wid && o.code == c) {
                    p.code = c;
                    break;
                }
            }
            s.pending.insert(rid, p.clone());
            Ok(p)
        })
    })
    .await;
    match made {
        Ok(Ok(Ok(p))) => page::pending(&p, &format!("/authorize/wait?request={id}")),
        Ok(Ok(Err("peer"))) => page::message(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many requests",
            "Too many connection requests came from this address in this pairing window. On your Mac, close \
             `ampup-memory connect` and run it again.",
        ),
        Ok(Ok(Err("full" | "waiting"))) => page::message(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many requests",
            "Too many connection requests are waiting in this pairing window. On your Mac, close \
             `ampup-memory connect` and run it again.",
        ),
        Ok(Ok(Err(_))) => page::message(
            StatusCode::FORBIDDEN,
            "No pairing window is open",
            "The pairing window closed. On your Mac, run `ampup-memory connect`, then connect the app again.",
        ),
        _ => page::message(
            StatusCode::SERVICE_UNAVAILABLE,
            "Try again",
            "The server couldn't save this request.",
        ),
    }
}

/// What the waiting page's reload finds.
enum Waited {
    Unknown,
    Waiting(Box<Pending>),
    Code(Box<Pending>, String),
    Refused(Box<Pending>, &'static str),
    Finished,
}

async fn wait(State(st): State<OauthState>, Query(q): Query<HashMap<String, String>>) -> Response {
    let id = q.get("request").cloned().unwrap_or_default();
    let dir = st.dir.clone();
    let t = now();
    let rid = id.clone();
    let w = blocking(move || {
        store::change(&dir, |s| {
            let Some(p) = s.pending.get_mut(&rid) else {
                return Waited::Unknown;
            };
            if matches!(p.status, Status::Waiting | Status::Approved) && p.expires <= t {
                p.status = Status::Denied;
                return Waited::Refused(Box::new(p.clone()), "the request wasn't approved in time");
            }
            match p.status {
                Status::Waiting => Waited::Waiting(Box::new(p.clone())),
                Status::Denied => {
                    Waited::Refused(Box::new(p.clone()), "the request was refused on the server")
                }
                Status::Done => Waited::Finished,
                Status::Approved => {
                    p.status = Status::Done;
                    let p = p.clone();
                    let code = format!("mpac_{}", random_hex(32));
                    s.codes.insert(
                        hash(&code),
                        Code {
                            request: rid.clone(),
                            client_id: p.client_id.clone(),
                            redirect_uri: p.redirect_uri.clone(),
                            code_challenge: p.code_challenge.clone(),
                            scope: p.scope.clone(),
                            resource: p.resource.clone(),
                            expires: t + CODE_SECS,
                            used: false,
                            reused: false,
                        },
                    );
                    Waited::Code(Box::new(p), code)
                }
            }
        })
    })
    .await;
    match w {
        Ok(Ok(Waited::Waiting(p))) => page::pending(&p, &format!("/authorize/wait?request={id}")),
        Ok(Ok(Waited::Code(p, code))) => {
            let mut params = vec![("code", code.as_str())];
            if let Some(s) = p.state.as_deref() {
                params.push(("state", s));
            }
            params.push(("iss", p.issuer.as_str()));
            back_to(&p.redirect_uri, &params)
        }
        Ok(Ok(Waited::Refused(p, why))) => error_back(
            &p.redirect_uri,
            "access_denied",
            why,
            p.state.as_deref(),
            &p.issuer,
        ),
        Ok(Ok(Waited::Finished)) => page::message(
            StatusCode::OK,
            "Done",
            "This request is finished. You can close this page and return to the app.",
        ),
        Ok(Ok(Waited::Unknown)) => page::message(
            StatusCode::NOT_FOUND,
            "Unknown request",
            "This request isn't known here (or is over an hour old). Connect the app again.",
        ),
        _ => page::message(
            StatusCode::SERVICE_UNAVAILABLE,
            "Try again",
            "The server couldn't read this request.",
        ),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Tokens

/// A form body's fields; None when one is given twice (RFC 6749 §3.2).
fn form(body: &[u8]) -> Option<HashMap<String, String>> {
    let text = std::str::from_utf8(body).ok()?;
    let mut out = HashMap::new();
    for pair in text.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let (k, v) = (check::form_decode(k), check::form_decode(v));
        if v.is_empty() {
            continue;
        }
        if out.insert(k, v).is_some() {
            return None;
        }
    }
    Some(out)
}

/// The client a token or revocation request comes from, authenticated as it registered: (client_id, refusal).
fn client_auth(
    s: &Store,
    headers: &HeaderMap,
    f: &HashMap<String, String>,
) -> std::result::Result<String, Box<Response>> {
    let basic = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.strip_prefix("Basic ")
                .or_else(|| v.strip_prefix("basic "))
        })
        .and_then(|b| {
            base64::engine::general_purpose::STANDARD
                .decode(b.trim())
                .ok()
        })
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|s| {
            s.split_once(':')
                .map(|(i, p)| (check::form_decode(i), check::form_decode(p)))
        });
    let refused = |why: &str| Err(Box::new(oauth_error("invalid_client", why)));
    let (id, secret) = match (&basic, f.get("client_secret")) {
        (Some(_), Some(_)) => return refused("client credentials sent two ways"),
        (Some((i, p)), None) => (i.clone(), Some(p.clone())),
        (None, s) => match f.get("client_id") {
            Some(i) => (i.clone(), s.cloned()),
            None => return refused("client_id is missing"),
        },
    };
    if let (Some(i), Some((bi, _))) = (f.get("client_id"), &basic)
        && i != bi
    {
        return refused("two different client_ids");
    }
    if id.starts_with("https://") {
        // A metadata-document client is public: no secret.
        return match secret {
            None => Ok(id),
            Some(_) => refused("a client identified by a metadata document has no secret"),
        };
    }
    let Some(c) = s.clients.get(&id) else {
        return refused("unknown client");
    };
    match (&c.secret_hash, secret) {
        (None, None) => Ok(id),
        (Some(h), Some(p)) if *h == hash(&p) => Ok(id),
        (None, Some(_)) => refused("this client has no secret"),
        _ => refused("wrong or missing client secret"),
    }
}

fn token_response(access: &str, access_secs: u64, refresh: &str, scope: &str) -> Response {
    json_reply(
        StatusCode::OK,
        json!({
            "access_token": access,
            "token_type": "Bearer",
            "expires_in": access_secs,
            "refresh_token": refresh,
            "scope": scope,
        }),
    )
}

/// New access and refresh tokens for `grant` in `s`: (access, its lifetime, refresh).
fn issue(s: &mut Store, grant: &str, client_id: &str, t: u64) -> Option<(String, u64, String)> {
    let g = s.grants.get(grant)?;
    let access_exp = (t + g.access_secs).min(g.key_expires);
    let refresh_exp = (t + g.refresh_secs).min(g.key_expires);
    let access = format!("mpat_{}", random_hex(32));
    let refresh = format!("mprt_{}", random_hex(32));
    s.access.insert(
        hash(&access),
        Access {
            grant: grant.to_string(),
            expires: access_exp,
        },
    );
    s.refresh.insert(
        hash(&refresh),
        Refresh {
            grant: grant.to_string(),
            client_id: client_id.to_string(),
            expires: refresh_exp,
            used: false,
        },
    );
    Some((access, access_exp.saturating_sub(t), refresh))
}

async fn token(
    State(st): State<OauthState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let Some(base) = base(&headers, &uri) else {
        return no_host();
    };
    let Some(f) = form(&body) else {
        return oauth_error(
            "invalid_request",
            "a parameter is given twice, or the body isn't a form",
        );
    };
    match f.get("grant_type").map(String::as_str) {
        Some("authorization_code") => code_grant(st, headers, f, base).await,
        Some("refresh_token") => refresh_grant(st, headers, f, base).await,
        Some(_) => oauth_error(
            "unsupported_grant_type",
            "authorization_code and refresh_token only",
        ),
        None => oauth_error("invalid_request", "grant_type is missing"),
    }
}

/// What redeeming a code found.
enum Redeemed {
    Refused(Response),
    /// A code presented again: the grant made from it is ended; its engine key is to be revoked.
    Reused(Option<String>),
    Ok(String, Box<Pending>),
}

async fn code_grant(
    st: OauthState,
    headers: HeaderMap,
    f: HashMap<String, String>,
    base: String,
) -> Response {
    let t = now();
    let code_hash = hash(f.get("code").map(String::as_str).unwrap_or(""));
    let dir = st.dir.clone();
    let r = blocking(move || {
        store::change(&dir, |s| {
            let client = match client_auth(s, &headers, &f) {
                Ok(c) => c,
                Err(r) => return Redeemed::Refused(*r),
            };
            let bad = |why: &str| Redeemed::Refused(oauth_error("invalid_grant", why));
            let code = f.get("code").cloned().unwrap_or_default();
            let Some(c) = s.codes.get(&hash(&code)).cloned() else {
                return bad("unknown or expired code");
            };
            if c.used {
                // Seen before: whoever has it now may not be the client. End what it made, and where its first
                // redemption is still making the connection, see that it isn't made.
                if let Some(cc) = s.codes.get_mut(&hash(&code)) {
                    cc.reused = true;
                }
                let grant = s.pending.get(&c.request).and_then(|p| p.grant.clone());
                let key = grant.as_deref().and_then(|g| {
                    let k = s.grants.get(g).map(|g| g.engine_key.clone());
                    s.end_family(g, "its authorization code was used twice");
                    k
                });
                return Redeemed::Reused(key);
            }
            if c.expires <= t {
                return bad("the code expired");
            }
            if c.client_id != client {
                return bad("the code was issued to another client");
            }
            if f.get("redirect_uri").is_some_and(|r| *r != c.redirect_uri) {
                return bad("redirect_uri isn't the authorization request's");
            }
            if !check::pkce_ok(
                f.get("code_verifier").map(String::as_str).unwrap_or(""),
                &c.code_challenge,
            ) {
                return bad("code_verifier doesn't match the code_challenge");
            }
            if let Some(res) = f.get("resource")
                && !check::resource_ok(&base, res)
            {
                return Redeemed::Refused(oauth_error(
                    "invalid_target",
                    "resource isn't this server",
                ));
            }
            if let Some(cc) = s.codes.get_mut(&hash(&code)) {
                cc.used = true;
            }
            match s.pending.get(&c.request) {
                Some(p) => Redeemed::Ok(c.request.clone(), Box::new(p.clone())),
                None => bad("the authorization request is gone"),
            }
        })
    })
    .await;
    let (request, p) = match r {
        Ok(Ok(Redeemed::Ok(request, p))) => (request, p),
        Ok(Ok(Redeemed::Refused(r))) => return r,
        Ok(Ok(Redeemed::Reused(key))) => {
            if let Some(k) = key {
                revoke_engine_key(&st, k).await;
            }
            return oauth_error("invalid_grant", "the code was already used");
        }
        Ok(Err(e)) | Err(e) => {
            eprintln!("oauth: token: {e:#}");
            return oauth_error("temporarily_unavailable", "couldn't read the token store");
        }
    };
    // The app's own engine Reader key, minted outside the store's lock.
    let life = lifetimes(&p.app, p.access_secs, p.refresh_secs);
    let device = format!("{}_{}", p.app, random_hex(3));
    let key_name = format!("oauth_{device}");
    let secret = keys::new_secret();
    let key_expires = t + life.key;
    let (port, kn, sk) = (st.engine_port, key_name.clone(), secret.clone());
    match blocking(move || keys::create_app(port, &kn, &sk, key_expires)).await {
        Ok(Ok(held)) => {
            if !held {
                eprintln!(
                    "oauth: {device}'s engine key reads only: this engine holds no writes for approval, so it refuses them"
                );
            }
        }
        Ok(Err(e)) | Err(e) => {
            eprintln!("oauth: token: {e:#}");
            return oauth_error(
                "temporarily_unavailable",
                "the memory engine didn't make a key",
            );
        }
    }
    let Some(sealer) = st.sealer() else {
        revoke_engine_key(&st, key_name).await;
        return oauth_error("temporarily_unavailable", "couldn't seal the key");
    };
    let Ok(sealed) = sealer.seal(&key_name, &secret) else {
        revoke_engine_key(&st, key_name).await;
        return oauth_error("temporarily_unavailable", "couldn't seal the key");
    };
    let dir = st.dir.clone();
    let (dev, kn) = (device.clone(), key_name.clone());
    let issued = blocking(move || {
        store::change(&dir, |s| {
            // The code was presented again while the key was made: no connection comes of it.
            if s.codes.get(&code_hash).is_none_or(|c| c.reused) {
                return None;
            }
            s.grants.insert(
                dev.clone(),
                Grant {
                    app: p.app.clone(),
                    client_id: p.client_id.clone(),
                    client_name: p.client_name.clone(),
                    engine_key: kn,
                    sealed,
                    key_expires,
                    created: t,
                    access_secs: life.access,
                    refresh_secs: life.refresh,
                    scope: p.scope.clone(),
                    resource: p.resource.clone(),
                    last_refresh: None,
                    revoked: None,
                },
            );
            if let Some(pp) = s.pending.get_mut(&request) {
                pp.grant = Some(dev.clone());
            }
            issue(s, &dev, &p.client_id, t).map(|i| (i, p.scope.clone()))
        })
    })
    .await;
    match issued {
        Ok(Ok(Some(((a, secs, r), scope)))) => {
            eprintln!("oauth: connected {device} (engine key {key_name})");
            token_response(&a, secs, &r, &scope)
        }
        Ok(Ok(None)) => {
            revoke_engine_key(&st, key_name).await;
            oauth_error("invalid_grant", "the code was already used")
        }
        _ => {
            revoke_engine_key(&st, key_name).await;
            oauth_error("temporarily_unavailable", "couldn't save the tokens")
        }
    }
}

enum Refreshed {
    Refused(Response),
    /// A used refresh token presented again: the family is ended; its engine key is to be revoked.
    Reused(Option<String>),
    Ok {
        access: String,
        secs: u64,
        refresh: String,
        scope: String,
        renew: Option<String>,
    },
}

async fn refresh_grant(
    st: OauthState,
    headers: HeaderMap,
    f: HashMap<String, String>,
    base: String,
) -> Response {
    let t = now();
    let dir = st.dir.clone();
    let r = blocking(move || {
        store::change(&dir, |s| {
            let client = match client_auth(s, &headers, &f) {
                Ok(c) => c,
                Err(r) => return Refreshed::Refused(*r),
            };
            let bad = |why: &str| Refreshed::Refused(oauth_error("invalid_grant", why));
            let token = f.get("refresh_token").cloned().unwrap_or_default();
            let h = hash(&token);
            let Some(r) = s.refresh.get(&h).cloned() else {
                return bad("unknown, expired or revoked refresh token");
            };
            if r.client_id != client {
                return bad("the refresh token was issued to another client");
            }
            if r.used {
                let key = s.grants.get(&r.grant).map(|g| g.engine_key.clone());
                s.end_family(&r.grant, "a used refresh token was presented again");
                eprintln!(
                    "oauth: refresh token reuse for {}: its tokens and engine key are revoked",
                    r.grant
                );
                return Refreshed::Reused(key);
            }
            if r.expires <= t {
                return bad("the refresh token expired");
            }
            let Some(g) = s.grants.get(&r.grant).cloned() else {
                return bad("this connection was removed");
            };
            if g.revoked.is_some() || g.key_expires <= t {
                return bad("this connection was revoked");
            }
            if let Some(res) = f.get("resource")
                && !check::resource_ok(&base, res)
            {
                return Refreshed::Refused(oauth_error(
                    "invalid_target",
                    "resource isn't this server",
                ));
            }
            if let Some(x) = s.refresh.get_mut(&h) {
                x.used = true;
            }
            if let Some(g) = s.grants.get_mut(&r.grant) {
                g.last_refresh = Some(t);
            }
            let Some((access, secs, refresh)) = issue(s, &r.grant, &client, t) else {
                return bad("this connection was removed");
            };
            // The key is renewed while there is still time, so the family never outlives it.
            let renew = (g.key_expires < t + g.refresh_secs + 86400).then(|| r.grant.clone());
            Refreshed::Ok {
                access,
                secs,
                refresh,
                scope: g.scope,
                renew,
            }
        })
    })
    .await;
    match r {
        Ok(Ok(Refreshed::Ok {
            access,
            secs,
            refresh,
            scope,
            renew,
        })) => {
            if let Some(grant) = renew {
                let st = st.clone();
                tokio::spawn(async move {
                    if let Err(e) = renew_key(&st, &grant).await {
                        eprintln!("oauth: couldn't renew the engine key of {grant}: {e:#}");
                    }
                });
            }
            token_response(&access, secs, &refresh, &scope)
        }
        Ok(Ok(Refreshed::Refused(r))) => r,
        Ok(Ok(Refreshed::Reused(key))) => {
            if let Some(k) = key {
                revoke_engine_key(&st, k).await;
            }
            oauth_error(
                "invalid_grant",
                "this refresh token was already used: the connection is revoked; connect the app again",
            )
        }
        Ok(Err(e)) | Err(e) => {
            eprintln!("oauth: token: {e:#}");
            oauth_error("temporarily_unavailable", "couldn't read the token store")
        }
    }
}

/// Gives `grant` a new engine key (same role, a fresh expiry) and revokes the old one.
async fn renew_key(st: &OauthState, grant: &str) -> Result<()> {
    let s = store::read(&st.dir)?;
    let Some(g) = s.grants.get(grant).cloned() else {
        return Ok(());
    };
    let life = lifetimes(&g.app, Some(g.access_secs), Some(g.refresh_secs));
    let t = now();
    let name = format!("oauth_{grant}_{}", random_hex(2));
    let secret = keys::new_secret();
    let expires = t + life.key;
    let (port, n, sk) = (st.engine_port, name.clone(), secret.clone());
    blocking(move || keys::create_app(port, &n, &sk, expires)).await??;
    let sealed = st
        .sealer()
        .ok_or_else(|| anyhow::anyhow!("no sealing key"))?
        .seal(&name, &secret)?;
    let (dir, gname, n) = (st.dir.clone(), grant.to_string(), name.clone());
    let old = blocking(move || {
        store::change(&dir, |s| {
            let refresh_secs = match s.grants.get_mut(&gname) {
                Some(g) if g.revoked.is_none() => g.refresh_secs,
                _ => return None,
            };
            let g = s.grants.get_mut(&gname)?;
            let old = std::mem::replace(&mut g.engine_key, n);
            g.sealed = sealed;
            g.key_expires = expires;
            // The live refresh token was cut to the old key's end: it runs its full lifetime now.
            let until = (t + refresh_secs).min(expires);
            for r in s.refresh.values_mut() {
                if r.grant == gname && !r.used {
                    r.expires = r.expires.max(until);
                }
            }
            Some(old)
        })
    })
    .await??;
    match old {
        Some(old) => revoke_engine_key(st, old).await,
        None => revoke_engine_key(st, name).await,
    }
    Ok(())
}

/// Revokes an engine key; a failure is logged (the token mapping is already gone, so no one can use it through
/// the front) and `devices list` shows the key as left over.
async fn revoke_engine_key(st: &OauthState, name: String) {
    let port = st.engine_port;
    let n = name.clone();
    match blocking(move || keys::revoke(port, &n)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) | Err(e) => eprintln!("oauth: couldn't revoke the engine key {name}: {e:#}"),
    }
}

/// RFC 7009: a refresh token ends its whole connection (and engine key); an access token ends itself. Always 200
/// for a client that authenticates, whatever the token was.
async fn revoke(State(st): State<OauthState>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(f) = form(&body) else {
        return oauth_error(
            "invalid_request",
            "a parameter is given twice, or the body isn't a form",
        );
    };
    let dir = st.dir.clone();
    let r = blocking(move || {
        store::change(
            &dir,
            |s| -> std::result::Result<Option<String>, Box<Response>> {
                let client = client_auth(s, &headers, &f)?;
                let h = hash(f.get("token").map(String::as_str).unwrap_or(""));
                if let Some(r) = s.refresh.get(&h).cloned()
                    && r.client_id == client
                {
                    let key = s.grants.get(&r.grant).map(|g| g.engine_key.clone());
                    s.end_family(&r.grant, "the app disconnected (revoked its refresh token)");
                    return Ok(key);
                }
                if let Some(a) = s.access.get(&h).cloned()
                    && s.grants
                        .get(&a.grant)
                        .is_some_and(|g| g.client_id == client)
                {
                    s.access.remove(&h);
                }
                Ok(None)
            },
        )
    })
    .await;
    match r {
        Ok(Ok(Ok(key))) => {
            if let Some(k) = key {
                revoke_engine_key(&st, k).await;
            }
            cors(StatusCode::OK.into_response())
        }
        Ok(Ok(Err(r))) => *r,
        Ok(Err(e)) | Err(e) => {
            eprintln!("oauth: revoke: {e:#}");
            oauth_error("temporarily_unavailable", "couldn't read the token store")
        }
    }
}
