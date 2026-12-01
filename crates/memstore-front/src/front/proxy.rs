//! What the front answers: `/healthz` and the OAuth routes itself; everything else, with a bearer, forwarded to
//! the engine's keyed port. Every request passes the guard first: per-IP and per-token rate limits, a cap on
//! refused credentials, a body limit, and one log line (never a body, a query string or a token).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use sha2::{Digest, Sha256};

use super::Limits;
use super::ratelimit::Limiter;
use crate::oauth::{self, OauthState};

/// Who sent the request, set by the listener on every request: the connection's peer, never read from a header,
/// except on the Tailscale listener, where it is the client tailscaled names (see
/// [`super::listen::forwarded_client`]).
#[derive(Clone, Copy, Debug)]
pub struct Peer(pub SocketAddr);

/// Set on a request that came through tailscaled (the loopback listener).
#[derive(Clone, Copy, Debug)]
pub struct ViaTailscale;

/// The Tailscale listener's state: the ts.net name requests must be for, and the requests under way per client.
pub struct Ingress {
    name: std::sync::RwLock<Option<String>>,
    in_flight: super::listen::PerIp,
}

impl Ingress {
    pub fn new(name: Option<String>, limits: &Limits) -> Self {
        Ingress {
            name: std::sync::RwLock::new(name),
            in_flight: super::listen::PerIp::new(limits.max_connections_per_ip.max(1)),
        }
    }

    pub fn name(&self) -> Option<String> {
        self.name.read().unwrap().clone()
    }

    pub fn set_name(&self, n: &str) {
        *self.name.write().unwrap() = Some(n.to_string());
    }

    /// Whether `host` (a Host header or HTTP/2 authority) is this machine's ts.net name, on 443 or with no port.
    fn is_for_us(&self, host: &str) -> bool {
        let Some(name) = self.name() else {
            return false;
        };
        let h = host.trim().trim_end_matches('.');
        let h = h.strip_suffix(":443").unwrap_or(h);
        h.trim_end_matches('.').eq_ignore_ascii_case(&name)
    }
}

/// How a forwarded request was let in, for the log line: set on the response by [`forward`].
#[derive(Clone, Debug)]
struct Auth(String);

/// A 401 for a request that sent no credential at all.
#[derive(Clone, Copy, Debug)]
struct NoCredential;

/// The `Host` every forwarded request carries. Never the caller's: the engine's local port answers a request whose Host
/// names this machine (127.0.0.1, localhost) as its admin, so a front that ever forwarded there (a port reshuffled
/// under a running front) must still be refused by it, before any credential is read. The caller's own Host goes in
/// `X-Forwarded-Host`.
pub const UPSTREAM_HOST: &str = "ampup-memory-front.invalid";

/// The prefix of the engine's own keys: a device key (a laptop's) is one, passed through as it is; the engine
/// checks it.
pub const ENGINE_KEY_PREFIX: &str = "msk_";

#[derive(Clone)]
pub struct App(Arc<Inner>);

struct Inner {
    keyed: u16,
    limits: Limits,
    oauth: OauthState,
    client: Client<HttpConnector, Body>,
    per_ip: Limiter<IpAddr>,
    per_token: Limiter<[u8; 16]>,
    refused: Limiter<IpAddr>,
    ingress: Option<Arc<Ingress>>,
}

impl App {
    pub fn new(
        keyed: u16,
        limits: Limits,
        oauth: OauthState,
        ingress: Option<Arc<Ingress>>,
    ) -> Self {
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(Duration::from_secs(5)));
        connector.set_nodelay(true);
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(30))
            .build(connector);
        App(Arc::new(Inner {
            keyed,
            per_ip: Limiter::per_minute(limits.per_ip_per_minute),
            per_token: Limiter::per_minute(limits.per_token_per_minute),
            refused: Limiter::per_minute(limits.failed_auth_per_minute),
            limits,
            oauth,
            client,
            ingress,
        }))
    }

    pub fn router(&self) -> axum::Router {
        let own = axum::Router::new()
            .route("/healthz", get(health))
            .fallback(forward)
            .with_state(self.clone());
        own.merge(oauth::router(self.0.oauth.clone()))
            .layer(middleware::from_fn_with_state(self.clone(), guard))
    }
}

fn reply(status: StatusCode, error: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "error": error }).to_string(),
    )
        .into_response()
}

/// Rate limits, the body limit and the log line, around every request.
async fn guard(State(app): State<App>, req: Request, next: Next) -> Response {
    let started = Instant::now();
    let peer = req
        .extensions()
        .get::<Peer>()
        .map(|p| p.0)
        .unwrap_or_else(|| SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)));
    let ip = peer.ip();
    let who = super::ratelimit::client_key(ip);
    let (method, path) = (req.method().clone(), req.uri().path().to_string());
    let limits = &app.0.limits;
    // hyper caps what it buffers, but a head that arrived in one read can pass that cap: counted here exactly.
    let head = req.uri().to_string().len()
        + req
            .headers()
            .iter()
            .map(|(k, v)| k.as_str().len() + v.len() + 4)
            .sum::<usize>();
    // Through tailscaled: for this machine's ts.net name only (a page in this Mac's browser can reach loopback but
    // can't send that Host), and a cap on requests under way per client (tailscaled's pooled connections carry many
    // clients, so the per-IP connection cap can't apply).
    let via = req
        .extensions()
        .get::<ViaTailscale>()
        .and(app.0.ingress.as_ref());
    let tag = via.map(|_| {
        if req.headers().get("tailscale-funnel-request").is_some() {
            " via=funnel"
        } else {
            " via=tailnet"
        }
    });
    let mut slot = None;
    let res = if let Some(ing) = via
        && !req
            .headers()
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .map(str::to_string)
            .or_else(|| req.uri().authority().map(|a| a.to_string()))
            .is_some_and(|h| ing.is_for_us(&h))
    {
        match ing.name() {
            Some(_) => reply(
                StatusCode::MISDIRECTED_REQUEST,
                "this listener answers for this machine's Tailscale name only",
            ),
            None => reply(
                StatusCode::SERVICE_UNAVAILABLE,
                "Tailscale hasn't said this machine's name yet",
            ),
        }
    } else if let Some(ing) = via
        && {
            slot = ing.in_flight.take(who);
            slot.is_none()
        }
    {
        too_many(
            "too many requests under way from this address",
            Some(Duration::from_secs(1)),
        )
    } else if head > super::MAX_HEADER_BYTES {
        reply(
            StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
            "request headers too large",
        )
    } else if let Some(wait) = app.0.refused.wait(&who) {
        too_many("too many refused credentials from this address", Some(wait))
    } else if let Err(wait) = app.0.per_ip.take(&who) {
        too_many("too many requests from this address", Some(wait))
    } else if req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
        .is_some_and(|n| n > limits.max_body_bytes)
    {
        reply(StatusCode::PAYLOAD_TOO_LARGE, "request body too large")
    } else {
        let max = usize::try_from(limits.max_body_bytes).unwrap_or(usize::MAX);
        let within = Duration::from_secs(limits.body_timeout_secs.max(1));
        let req =
            req.map(|b| Body::new(Deadline::new(http_body_util::Limited::new(b, max), within)));
        next.run(req).await
    };
    // A credential presented and refused counts; a request with none (an MCP client's first, discovering OAuth)
    // doesn't.
    if res.status() == StatusCode::UNAUTHORIZED && res.extensions().get::<NoCredential>().is_none()
    {
        let _ = app.0.refused.take(&who);
    }
    let auth = res
        .extensions()
        .get::<Auth>()
        .map(|a| format!(" {}", a.0))
        .unwrap_or_default();
    eprintln!(
        "{} {ip} {method} {path} {} {}ms{auth}{}",
        humantime::format_rfc3339_seconds(std::time::SystemTime::now()),
        res.status().as_u16(),
        started.elapsed().as_millis(),
        tag.unwrap_or("")
    );
    // Every response here goes out over TLS: the front's own, or tailscaled's for the Tailscale listener.
    let mut res = match slot {
        // Held until the response body is sent or dropped (an SSE stream holds it as long as it runs).
        Some(slot) => res.map(|body| Body::new(Hold { body, _slot: slot })),
        None => res,
    };
    res.headers_mut().insert(
        header::STRICT_TRANSPORT_SECURITY,
        HeaderValue::from_static(super::HSTS),
    );
    res
}

/// A response body that holds something (a per-client slot) until it is sent or dropped.
struct Hold<T> {
    body: Body,
    _slot: T,
}

impl<T: Unpin + Send + 'static> hyper::body::Body for Hold<T> {
    type Data = bytes::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        std::pin::Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
}

fn too_many(why: &str, wait: Option<Duration>) -> Response {
    let mut r = reply(StatusCode::TOO_MANY_REQUESTS, why);
    let secs = wait.map_or(60, |w| w.as_secs().max(1));
    r.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(secs));
    r
}

/// `/healthz`: the front answers, and whether the engine's keyed port takes connections.
async fn health(State(app): State<App>) -> Response {
    let engine = tokio::time::timeout(
        Duration::from_secs(1),
        tokio::net::TcpStream::connect(("127.0.0.1", app.0.keyed)),
    )
    .await
    .is_ok_and(|c| c.is_ok());
    (
        if engine {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "ok": engine, "engine": engine }).to_string(),
    )
        .into_response()
}

/// The bearer of `Authorization: Bearer <token>`.
fn bearer(h: &HeaderMap) -> Option<&str> {
    let v = h.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = v.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

/// A short, one-way name for a token in the log: never the token.
fn token_id(token: &str) -> [u8; 16] {
    let d = Sha256::digest(token.as_bytes());
    let mut id = [0u8; 16];
    id.copy_from_slice(&d[..16]);
    id
}

fn unauthorized(host: Option<&str>, why: &str) -> Response {
    let mut r = reply(StatusCode::UNAUTHORIZED, why);
    let challenge = match host {
        Some(h) => {
            format!("Bearer resource_metadata=\"https://{h}/.well-known/oauth-protected-resource\"")
        }
        None => "Bearer".into(),
    };
    if let Ok(v) = HeaderValue::from_str(&challenge) {
        r.headers_mut().insert(header::WWW_AUTHENTICATE, v);
    }
    r
}

/// Everything the front doesn't answer itself: with a bearer that is (or swaps for) an engine key, to the engine's
/// keyed port.
async fn forward(State(app): State<App>, req: Request) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(str::to_string)
        .or_else(|| req.uri().authority().map(|a| a.to_string()))
        .filter(|h| HeaderValue::from_str(h).is_ok() && !h.contains('"'));
    // Nothing the engine answers is a tunnel or an echo.
    if matches!(req.method().as_str(), "CONNECT" | "TRACE") {
        return reply(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    }
    let Some(token) = bearer(req.headers()).map(str::to_string) else {
        let mut r = unauthorized(
            host.as_deref(),
            "unauthorized: send Authorization: Bearer <token>",
        );
        r.extensions_mut().insert(Auth("auth=none".into()));
        r.extensions_mut().insert(NoCredential);
        return r;
    };
    let id = token_id(&token);
    let short = hex::encode(&id[..4]);
    if let Err(wait) = app.0.per_token.take(&id) {
        let mut r = too_many("too many requests with this token", Some(wait));
        r.extensions_mut().insert(Auth(format!("key={short}")));
        return r;
    }
    let (key, kind) = if token.starts_with(ENGINE_KEY_PREFIX) {
        (Some(token), "device")
    } else {
        (
            oauth::token_to_engine_key(&app.0.oauth, &token).await,
            "oauth",
        )
    };
    let Some(key) = key else {
        let mut r = unauthorized(host.as_deref(), "unauthorized: unknown or expired token");
        r.extensions_mut()
            .insert(Auth(format!("auth={kind} key={short} refused")));
        return r;
    };
    let tag = Auth(format!("auth={kind} key={short}"));
    let peer = req.extensions().get::<Peer>().map(|p| p.0.ip());
    let upstream = match upstream_request(req, app.0.keyed, &key, peer, host.as_deref()) {
        Ok(u) => u,
        Err(r) => return *r,
    };
    let timeout = Duration::from_secs(app.0.limits.response_timeout_secs.max(1));
    let mut res = match tokio::time::timeout(timeout, app.0.client.request(upstream)).await {
        Err(_) => reply(
            StatusCode::GATEWAY_TIMEOUT,
            "the memory engine didn't answer in time",
        ),
        Ok(Err(e)) if too_large(&e) => {
            reply(StatusCode::PAYLOAD_TOO_LARGE, "request body too large")
        }
        Ok(Err(e)) if caused_by::<BodyTimeout>(&e) => reply(
            StatusCode::REQUEST_TIMEOUT,
            "the request body didn't arrive in time",
        ),
        Ok(Err(e)) => {
            eprintln!("front: the engine's keyed port: {e}");
            reply(StatusCode::BAD_GATEWAY, "the memory engine isn't answering")
        }
        Ok(Ok(r)) => {
            let (mut parts, body) = r.into_parts();
            strip_hop_by_hop(&mut parts.headers);
            // Streamed as it comes (SSE for /mcp): never buffered.
            Response::from_parts(parts, Body::new(body))
        }
    };
    res.extensions_mut().insert(tag);
    res
}

fn too_large(e: &(dyn std::error::Error + 'static)) -> bool {
    caused_by::<http_body_util::LengthLimitError>(e)
}

fn caused_by<E: std::error::Error + 'static>(e: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur = Some(e);
    while let Some(err) = cur {
        if err.is::<E>() {
            return true;
        }
        cur = err.source();
    }
    false
}

/// A request body that didn't arrive whole within the body timeout.
#[derive(Debug)]
struct BodyTimeout;

impl std::fmt::Display for BodyTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the request body didn't arrive in time")
    }
}

impl std::error::Error for BodyTimeout {}

/// A body that fails with [`BodyTimeout`] once `within` has passed since the request came in: a client that sends
/// headers and then a trickle (or nothing) holds its connection, and the engine's, no longer than that.
struct Deadline<B> {
    inner: B,
    end: std::pin::Pin<Box<tokio::time::Sleep>>,
}

impl<B> Deadline<B> {
    fn new(inner: B, within: Duration) -> Self {
        Deadline {
            inner,
            end: Box::pin(tokio::time::sleep(within)),
        }
    }
}

impl<B> hyper::body::Body for Deadline<B>
where
    B: hyper::body::Body<Data = bytes::Bytes> + Unpin,
    B::Error: Into<axum::BoxError>,
{
    type Data = bytes::Bytes;
    type Error = axum::BoxError;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        use std::future::Future;
        if let std::task::Poll::Ready(f) = std::pin::Pin::new(&mut self.inner).poll_frame(cx) {
            return std::task::Poll::Ready(f.map(|r| r.map_err(Into::into)));
        }
        if self.end.as_mut().poll(cx).is_ready() {
            return std::task::Poll::Ready(Some(Err(Box::new(BodyTimeout))));
        }
        std::task::Poll::Pending
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

/// Hop-by-hop headers (RFC 9110 7.6.1), and any the `Connection` header names.
fn strip_hop_by_hop(h: &mut HeaderMap) {
    let named: Vec<HeaderName> = h
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|n| HeaderName::from_bytes(n.trim().as_bytes()).ok())
        .collect();
    for n in named {
        h.remove(n);
    }
    for n in [
        "connection",
        "keep-alive",
        "proxy-connection",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        h.remove(n);
    }
}

/// What the engine is sent: the request's method, path and body; its headers less hop-by-hop ones, the engine's
/// own (`x-memstore-*`, which select orgs, teams and people), cookies, tailscaled's own (`tailscale-*`), and any
/// forwarding headers a client or tailscaled wrote;
/// the engine key as the bearer; `X-Forwarded-For` set to the connection's peer; `Host` [`UPSTREAM_HOST`].
fn upstream_request(
    req: Request,
    keyed: u16,
    key: &str,
    peer: Option<IpAddr>,
    host: Option<&str>,
) -> Result<hyper::Request<Body>, Box<Response>> {
    let (mut parts, body) = req.into_parts();
    let pq = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/")
        .to_string();
    let uri: hyper::Uri = format!("http://127.0.0.1:{keyed}{pq}")
        .parse()
        .map_err(|_| Box::new(reply(StatusCode::BAD_REQUEST, "unreadable request target")))?;
    let mut h = std::mem::take(&mut parts.headers);
    strip_hop_by_hop(&mut h);
    let drop: Vec<HeaderName> = h
        .keys()
        .filter(|n| {
            let n = n.as_str();
            n.starts_with("x-memstore-")
                || n.starts_with("x-forwarded-")
                || n.starts_with("tailscale-")
                || n == "forwarded"
                || n == "x-real-ip"
                || n == "cookie"
                || n == "authorization"
        })
        .cloned()
        .collect();
    for n in drop {
        h.remove(n);
    }
    let auth = HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| {
        Box::new(reply(
            StatusCode::UNAUTHORIZED,
            "unauthorized: unusable token",
        ))
    })?;
    h.insert(header::AUTHORIZATION, auth);
    if let Some(ip) = peer
        && let Ok(v) = HeaderValue::from_str(&ip.to_string())
    {
        h.insert(HeaderName::from_static("x-forwarded-for"), v);
    }
    h.insert(
        HeaderName::from_static("x-forwarded-proto"),
        HeaderValue::from_static("https"),
    );
    if let Some(host) = host.and_then(|v| HeaderValue::from_str(v).ok()) {
        h.insert(HeaderName::from_static("x-forwarded-host"), host);
    }
    h.insert(header::HOST, HeaderValue::from_static(UPSTREAM_HOST));
    let mut out = hyper::Request::builder()
        .method(parts.method)
        .uri(uri)
        .version(hyper::Version::HTTP_11)
        .body(body)
        .map_err(|_| Box::new(reply(StatusCode::BAD_REQUEST, "unreadable request")))?;
    *out.headers_mut() = h;
    Ok(out)
}
