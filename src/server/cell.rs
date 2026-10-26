//! Cells: orgs split across deployments sharing one catalog, so one org's warm-up, indexes and background
//! work never take memory or CPU from another's. Each cell's servers keep a writer lease of their own
//! (`_writer-<cell>`), warm and do background work only for the orgs mapped to their cell, and the default
//! cell's servers forward a request that selects another cell's org to that cell.
//!
//! - `MEMSTORE_CELL`: this server's cell (default `default`).
//! - `MEMSTORE_CELL_MAP`: JSON, org to cell (`{"ampup": "ampup"}`); an org not named is the default cell's.
//! - `MEMSTORE_CELL_URLS`: JSON, cell to the URL the default cell forwards to (`{"ampup": "http://memstore-ampup"}`).
//!
//! A user's own scope and the catalog-wide work (the ledger's compaction) are the default cell's. Only the
//! default cell forwards, so a request never goes round in a loop; where the other cell can't be reached
//! the default cell serves it itself, as it would without cells.

use std::collections::HashMap;
use std::sync::LazyLock;

use crate::Scope;

pub const DEFAULT: &str = "default";

struct Cells {
    me: String,
    map: HashMap<String, String>,
    urls: HashMap<String, String>,
}

static CELLS: LazyLock<Cells> = LazyLock::new(|| {
    let json = |var: &str| -> HashMap<String, String> {
        match std::env::var(var) {
            Ok(v) if !v.trim().is_empty() => serde_json::from_str(&v)
                .unwrap_or_else(|e| panic!("{var} is a JSON object of strings: {e}")),
            _ => HashMap::new(),
        }
    };
    let me = std::env::var("MEMSTORE_CELL")
        .ok()
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| DEFAULT.into());
    Cells {
        me,
        map: json("MEMSTORE_CELL_MAP"),
        urls: json("MEMSTORE_CELL_URLS"),
    }
});

/// Read the settings now, so a malformed one stops the start rather than the first request.
pub fn check() {
    let c = &*CELLS;
    if c.me != DEFAULT || !c.map.is_empty() {
        eprintln!("cell {}: orgs mapped to cells {:?}", c.me, c.map);
    }
}

pub fn me() -> &'static str {
    &CELLS.me
}

pub fn is_default() -> bool {
    me() == DEFAULT
}

pub fn of_org(org: &str) -> &'static str {
    CELLS.map.get(org).map_or(DEFAULT, String::as_str)
}

/// This server's cell does `scope`'s warm-up and background work.
pub fn mine(scope: &Scope) -> bool {
    scope.org_name().map_or(DEFAULT, of_org) == me()
}

/// Where the default cell forwards a request selecting `org`: None to serve it here.
pub fn forward_to(org: &str) -> Option<&'static str> {
    if !is_default() {
        return None;
    }
    let cell = of_org(org);
    (cell != DEFAULT)
        .then(|| CELLS.urls.get(cell).map(|u| u.trim_end_matches('/')))
        .flatten()
}

/// The writer lease's directory name: one lease per cell.
pub fn lease_dir() -> String {
    if is_default() {
        "_writer".into()
    } else {
        format!("_writer-{}", me())
    }
}

use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};

/// Whether `url`'s cell takes connections, known for a few seconds at a time: a cell with no ready
/// server (its Service refuses connections) is served here instead.
async fn reachable(url: &str) -> bool {
    static SEEN: LazyLock<std::sync::Mutex<HashMap<String, (Instant, bool)>>> =
        LazyLock::new(Default::default);
    if let Some((at, up)) = SEEN.lock().unwrap().get(url)
        && at.elapsed() < Duration::from_secs(5)
    {
        return *up;
    }
    let addr = reqwest::Url::parse(url)
        .ok()
        .and_then(|u| Some(format!("{}:{}", u.host_str()?, u.port_or_known_default()?)));
    let up = match addr {
        Some(a) => matches!(
            tokio::time::timeout(Duration::from_secs(1), tokio::net::TcpStream::connect(a)).await,
            Ok(Ok(_))
        ),
        None => false,
    };
    if !up {
        eprintln!("cell at {url} unreachable: serving its orgs here");
    }
    SEEN.lock()
        .unwrap()
        .insert(url.into(), (Instant::now(), up));
    up
}

/// `req` answered by the cell at `url`, or given back when that cell can't be reached.
#[allow(clippy::result_large_err)] // given back once, to be served here
pub async fn forward(
    url: &str,
    req: Request<Incoming>,
    max_body: usize,
) -> Result<Response<Full<Bytes>>, Request<Incoming>> {
    if !reachable(url).await {
        return Err(req);
    }
    let (parts, body) = req.into_parts();
    // No more than the largest body any route takes: the cell checks its own route's limit.
    let too_large = parts
        .headers
        .get("content-length")
        .and_then(|v| v.to_str().ok()?.parse::<usize>().ok())
        .is_some_and(|n| n > max_body);
    let body = match too_large {
        true => Err(()),
        false => http_body_util::Limited::new(body, max_body)
            .collect()
            .await
            .map_err(|_| ()),
    };
    let Ok(body) = body else {
        return Ok(reply(StatusCode::PAYLOAD_TOO_LARGE, "request too large"));
    };
    Ok(send(
        url,
        &parts.method,
        &parts.uri,
        parts.headers,
        body.to_bytes(),
    )
    .await)
}

/// A request already read here (`body`) that turned out to be for `org` (and its `team`, where the scope is
/// a team's), of the cell at `url`, though it didn't name the org: answered by that cell, the org and team
/// named for it as they were resolved here. None when that cell can't be reached, to be served here.
pub async fn forward_read(
    url: &str,
    (org, team): (&str, Option<&str>),
    method: &hyper::Method,
    uri: &hyper::Uri,
    mut headers: hyper::HeaderMap,
    body: Bytes,
) -> Option<Response<Full<Bytes>>> {
    if !reachable(url).await {
        return None;
    }
    headers.insert("x-memstore-org", org.parse().ok()?);
    if let Some(team) = team {
        headers.insert("x-memstore-team", team.parse().ok()?);
    }
    Some(send(url, method, uri, headers, body).await)
}

const HOP: [&str; 5] = [
    "host",
    "connection",
    "keep-alive",
    "transfer-encoding",
    "content-length",
];

fn reply(code: StatusCode, msg: &str) -> Response<Full<Bytes>> {
    let mut r = Response::new(Full::new(Bytes::from(
        serde_json::json!({ "error": msg }).to_string(),
    )));
    *r.status_mut() = code;
    r
}

/// The request answered by the cell at `url`.
async fn send(
    url: &str,
    method: &hyper::Method,
    uri: &hyper::Uri,
    mut headers: hyper::HeaderMap,
    body: Bytes,
) -> Response<Full<Bytes>> {
    static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
    });
    let path = uri.path_and_query().map_or("/", |p| p.as_str());
    for h in HOP {
        headers.remove(h);
    }
    // Taken by then, a failure here may have reached the cell: never served a second time here.
    let gone = || {
        reply(
            StatusCode::BAD_GATEWAY,
            "this org's server didn't answer: try again",
        )
    };
    let res = match HTTP
        .request(method.clone(), format!("{url}{path}"))
        .headers(headers)
        .body(body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("forwarding to the cell at {url} failed: {e}");
            return gone();
        }
    };
    let (status, mut headers) = (res.status(), res.headers().clone());
    let Ok(body) = res.bytes().await else {
        return gone();
    };
    for h in HOP {
        headers.remove(h);
    }
    let mut r = Response::new(Full::new(body));
    *r.status_mut() = status;
    *r.headers_mut() = headers;
    r
}

/// Whether this server forwards to other cells at all (the default cell, with cells to forward to).
pub fn forwards() -> bool {
    is_default() && !CELLS.urls.is_empty()
}
