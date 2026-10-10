//! `memstore serve`: a long-lived read service. Keeps the store's caches and the Lance index
//! warm, and answers `/search` in the Snowflake service-function protocol
//! (`{"data": [[row, query, k?], ...]}` in, `{"data": [[row, hits], ...]}` out), which plain
//! HTTP clients can use too.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::Result;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};

use crate::{MAIN, Principal, Scope, Store, platform, search};

/// Rebuild the catalog this often: inside SPCS its session token rotates.
const REFRESH: Duration = Duration::from_secs(300);
const SNIPPET_EPISODES: usize = 8;
const MAX_BODY: usize = 1 << 20;
const MAX_ROWS: usize = 100;
/// Not a valid ACL user id (has a space), so no `user:` entry can ever match it.
const SERVICE_PRINCIPAL: &str = "service caller";

struct State {
    store: RwLock<Arc<Store>>,
    scope: Scope,
    /// Every identified caller gets these groups, so granting a role use of the service function
    /// grants it what these groups can see. ponytail: map per-user groups from an IdP.
    groups: Vec<String>,
}

pub async fn serve(port: u16, scope: Scope, groups: Vec<String>) -> Result<()> {
    let store = Store::new(platform::catalog_from_env().await?);
    store.ensure_scope(&scope).await?; // a fresh install has no tables yet
    let state = Arc::new(State {
        store: RwLock::new(Arc::new(store)),
        scope,
        groups,
    });
    let bg = state.clone();
    // Index updates run in the background, the first one right away: after an index layout
    // change that is a full rebuild (minutes at 100k facts), and until it lands search reads
    // the facts table directly, keyword only, rather than the port staying closed.
    tokio::spawn(async move {
        loop {
            if let Err(e) = refresh(&bg).await {
                eprintln!("refresh failed (serving the previous store): {e:#}");
            }
            tokio::time::sleep(REFRESH).await;
        }
    });
    // Loopback unless told otherwise: the caller identity header is only trustworthy behind
    // Snowflake's service-function ingress (a non-public SPCS endpoint sets MEMSTORE_SERVE_BIND).
    let bind = std::env::var("MEMSTORE_SERVE_BIND").unwrap_or_else(|_| "127.0.0.1".into());
    let listener = tokio::net::TcpListener::bind((bind.as_str(), port)).await?;
    eprintln!("serving {} on {bind}:{port}", state.scope.namespace());
    loop {
        let (conn, _) = listener.accept().await?;
        let state = state.clone();
        tokio::spawn(async move {
            let svc = hyper::service::service_fn(move |req| handle(state.clone(), req));
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(conn), svc)
                .await;
        });
    }
}

async fn refresh(state: &State) -> Result<()> {
    let store = Store::new(platform::catalog_from_env().await?);
    search::update(&store, &state.scope).await?;
    *state.store.write().unwrap() = Arc::new(store);
    Ok(())
}

async fn handle(
    state: Arc<State>,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, hyper::Error> {
    let reply = |code, body: Value| {
        Response::builder()
            .status(code)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body.to_string())))
            .unwrap()
    };
    let path = req.uri().path().to_string();
    // DNS-rebinding guard (MCP spec): browsers send Origin, MCP clients and Snowflake/BigQuery
    // don't. Refuse any Origin that isn't explicitly allowed.
    if let Some(origin) = req
        .headers()
        .get(hyper::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    {
        let allowed = std::env::var("MEMSTORE_ALLOWED_ORIGINS").unwrap_or_default();
        if !allowed
            .split(',')
            .any(|a| !a.is_empty() && a.trim() == origin)
        {
            return Ok(reply(
                StatusCode::FORBIDDEN,
                json!({"error": "origin not allowed"}),
            ));
        }
    }
    if path == "/mcp" && req.method() != hyper::Method::POST {
        // Stateless server: no server-initiated stream to open.
        return Ok(reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error": "POST JSON-RPC to /mcp"}),
        ));
    }
    if path != "/search" && path != "/episode" && path != "/mcp" {
        return Ok(reply(StatusCode::OK, json!({"ok": true})));
    }
    // Logged only: service functions don't send it and nothing signs it (see `search_rows`).
    let user = req
        .headers()
        .get("sf-context-current-user")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-")
        .to_string();
    let req_user = user.clone();
    let caller_token = req
        .headers()
        .get("sf-context-current-user-token")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    if req
        .headers()
        .get(hyper::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<usize>().ok())
        .is_some_and(|n| n > MAX_BODY)
    {
        return Ok(reply(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({"error": "request too large"}),
        ));
    }
    let body = http_body_util::Limited::new(req.into_body(), MAX_BODY)
        .collect()
        .await;
    let Ok(body) = body.map(|b| b.to_bytes()) else {
        return Ok(reply(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({"error": "request too large"}),
        ));
    };
    if path == "/mcp" {
        // executeAsCaller test: log who Snowflake says the caller is (token validated by Snowflake) beside the
        // plain header. Not used for access yet.
        let header_user = req_user.clone();
        match caller_token {
            Some(t) => match platform::snowflake_caller(&t).await {
                Ok((u, r)) => {
                    eprintln!("mcp caller: verified user={u} role={r} (header user={header_user})")
                }
                Err(e) => eprintln!(
                    "mcp caller: token present, lookup failed: {e:#} (header user={header_user})"
                ),
            },
            None => eprintln!("mcp caller: no caller token (header user={header_user})"),
        }
        return Ok(match mcp(&state, &body).await {
            Some(v) => reply(StatusCode::OK, v),
            None => reply(StatusCode::ACCEPTED, json!({})), // a notification: nothing to answer
        });
    }
    let t0 = std::time::Instant::now();
    Ok(match search_rows(&state, &user, &body, &path).await {
        Ok(v) => {
            let mut r = reply(StatusCode::OK, v);
            // server-side search time, for benchmarks that call through a tunnel
            r.headers_mut().insert(
                "x-search-ms",
                t0.elapsed().as_millis().to_string().parse().unwrap(),
            );
            r
        }
        Err(e) => {
            // Details stay in the service log; callers get a generic message.
            eprintln!("search failed for {user}: {e:#}");
            reply(
                StatusCode::BAD_REQUEST,
                json!({"error": "bad request or search failed"}),
            )
        }
    })
}

/// Row-at-a-time functions over HTTP. `/search` takes (query, k?) and returns facts; `/episode`
/// takes (episode_id, around?, max_chars?) and returns an excerpt of the episode's text centred on
/// `around` (a fact's quote), or null when the episode doesn't exist or isn't visible.
async fn search_rows(state: &State, user: &str, body: &[u8], path: &str) -> Result<Value> {
    let req: Value = serde_json::from_slice(body)?;
    // Snowflake service functions send {"data": [[row, args...], ...]} and want rows back;
    // BigQuery remote functions send {"calls": [[args...], ...]} and want {"replies": [...]}.
    let (bigquery, rows) = match (req["data"].as_array(), req["calls"].as_array()) {
        (Some(rows), _) => (false, rows),
        (None, Some(calls)) => (true, calls),
        _ => anyhow::bail!(
            "expected {{\"data\": [[row, query, k?]]}} or {{\"calls\": [[query, k?]]}}"
        ),
    };
    let arg = usize::from(!bigquery); // query's position in each row
    anyhow::ensure!(rows.len() <= MAX_ROWS, "too many rows ({})", rows.len());
    let groups: Vec<&str> = state.groups.iter().map(String::as_str).collect();
    // The caller header is not signed (any service in the account can reach this endpoint and set
    // it), so it never widens access: every caller is the same principal with the configured
    // groups, and `user:` ACL entries match nobody. The name is only logged.
    let _ = user;
    let who = Principal::new(SERVICE_PRINCIPAL, &groups);
    let store = state.store.read().unwrap().clone();
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let result = if path == "/episode" {
            let eid = r[arg].as_str().unwrap_or_default();
            let max = r[arg + 2].as_u64().unwrap_or(4000).clamp(200, 20_000) as usize;
            store
                .episode_body(&state.scope, &who, eid)
                .await?
                .map(|b| {
                    json!(excerpt(
                        &String::from_utf8_lossy(&b),
                        r[arg + 1].as_str(),
                        max
                    ))
                })
                .unwrap_or(Value::Null)
        } else {
            let query = r[arg].as_str().unwrap_or_default();
            let k = r[arg + 1].as_u64().unwrap_or(10).min(50) as usize;
            // optional: what was true at this time (µs since epoch); default now; negative = all history
            let valid_at = match r[arg + 2].as_i64() {
                Some(t) if t < 0 => None,
                Some(t) => Some(t),
                None => Some(i64::MAX),
            };
            // optional: also return each fact's best-matching source passage, this many chars
            let snippet_chars = r[arg + 3].as_u64().unwrap_or(0).min(4000) as usize;
            json!(
                facts(
                    &state.scope,
                    &store,
                    &who,
                    query,
                    k,
                    valid_at,
                    snippet_chars
                )
                .await?
            )
        };
        out.push(if bigquery {
            result
        } else {
            json!([r[0], result])
        });
    }
    Ok(if bigquery {
        json!({ "replies": out })
    } else {
        json!({ "data": out })
    })
}

/// The best-matching facts as JSON, as the principal may see them.
/// Top-`k` facts for `query` valid at `valid_at` (None = any time), each with its source
/// episode's best-matching `snippet_chars` passage for up to SNIPPET_EPISODES distinct episodes.
async fn facts(
    scope: &Scope,
    store: &Store,
    who: &Principal,
    query: &str,
    k: usize,
    valid_at: Option<i64>,
    snippet_chars: usize,
) -> Result<Vec<Value>> {
    let found = search::search(store, scope, MAIN, who, query, k, valid_at).await?;
    let mut snippets: HashMap<String, Option<String>> = HashMap::new();
    let mut hits = Vec::with_capacity(found.len());
    for h in &found {
        let mut v = json!({
            "entity": h.fact.entity, "predicate": h.fact.predicate, "value": h.fact.value,
            "valid_from": h.fact.valid_from, "valid_to": h.fact.valid_to, "fact_id": h.fact.fact_id,
            "source_episodes": h.fact.source_episodes, "quote": h.fact.quote, "score": h.score,
        });
        if snippet_chars > 0
            && let Some(src) = h.fact.source_episodes.first()
        {
            if !snippets.contains_key(src) && snippets.len() < SNIPPET_EPISODES {
                // the reader's own access applies: an episode they can't see gives no text
                let body = store.episode_body(scope, who, src).await?;
                let text =
                    body.map(|b| best_window(&String::from_utf8_lossy(&b), query, snippet_chars));
                snippets.insert(src.clone(), text);
            }
            if let Some(Some(t)) = snippets.get(src) {
                v["source_snippet"] = json!(t);
            }
        }
        hits.push(v);
    }
    Ok(hits)
}

/// The `n`-char window of `body` holding the most of the query's informative terms (half-window steps).
pub fn best_window(body: &str, query: &str, n: usize) -> String {
    let chars: Vec<char> = body.chars().collect();
    if chars.len() <= n {
        return body.to_string();
    }
    let terms: Vec<String> = search::terms(query)
        .into_iter()
        .filter(|t| search::informative(t))
        .collect();
    let hits = |w: &str| {
        let w = w.to_lowercase();
        terms
            .iter()
            .map(|t| w.matches(t.as_str()).count())
            .sum::<usize>()
    };
    let (mut best, mut at) = (0, 0);
    for start in (0..chars.len() - n + 1).step_by((n / 2).max(1)) {
        let h = hits(&chars[start..start + n].iter().collect::<String>());
        if h > best {
            (best, at) = (h, start);
        }
    }
    chars[at..at + n].iter().collect()
}

/// MCP over streamable HTTP, stateless: one JSON-RPC message in, one JSON response out (`None`
/// for notifications). Same principal and limits as `/search`.
async fn mcp(state: &State, body: &[u8]) -> Option<Value> {
    let req: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let id = req.get("id").cloned()?; // no id: a notification
    let ok = |result: Value| Some(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    let err = |code: i64, message: &str| {
        Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
    };
    let text = |t: String, is_error: bool| json!({"content": [{"type": "text", "text": t}], "isError": is_error});
    match req["method"].as_str().unwrap_or_default() {
        "initialize" => ok(json!({
            "protocolVersion": req["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "memstore", "version": env!("CARGO_PKG_VERSION")},
            "instructions": "Team memory: facts (decisions, issues, owners, how things work, how to \
                enable them) extracted from the team's conversations, PRs and calls, each citing \
                its source episodes. Search first; read an episode when you need the source text.",
        })),
        "ping" => ok(json!({})),
        "tools/list" => ok(json!({"tools": [
            {
                "name": "search_memory",
                "description": "Full-text search over the team memory's facts. Returns the best \
                    matches with entity, predicate, value, valid_from (microseconds since epoch) \
                    and the ids of the episodes each fact cites.",
                "inputSchema": {"type": "object", "properties": {
                    "query": {"type": "string", "description": "Words to search for"},
                    "k": {"type": "integer", "description": "How many facts (default 10, at most 50)"},
                }, "required": ["query"]},
            },
            {
                "name": "get_episode",
                "description": "The source text of an episode (a Slack thread, PR, call, doc) by \
                    the id a fact cites in source_episodes.",
                "inputSchema": {"type": "object", "properties": {
                    "episode_id": {"type": "string"},
                }, "required": ["episode_id"]},
            },
        ]})),
        "tools/call" => {
            let args = &req["params"]["arguments"];
            let groups: Vec<&str> = state.groups.iter().map(String::as_str).collect();
            let who = Principal::new(SERVICE_PRINCIPAL, &groups);
            let store = state.store.read().unwrap().clone();
            let result = match req["params"]["name"].as_str().unwrap_or_default() {
                "search_memory" => {
                    let k = args["k"].as_u64().unwrap_or(10).min(50) as usize;
                    let query = args["query"].as_str().unwrap_or_default();
                    facts(&state.scope, &store, &who, query, k, Some(i64::MAX), 0)
                        .await
                        .map(|f| serde_json::to_string_pretty(&f).unwrap_or_default())
                }
                "get_episode" => {
                    let eid = args["episode_id"].as_str().unwrap_or_default();
                    store
                        .episode_body(&state.scope, &who, eid)
                        .await
                        .map(|b| match b {
                            Some(b) => String::from_utf8_lossy(&b).into_owned(),
                            None => "no such episode (or not visible)".into(),
                        })
                }
                _ => return err(-32602, "unknown tool"),
            };
            match result {
                Ok(t) => ok(text(t, false)),
                Err(e) => {
                    eprintln!("mcp tool failed: {e:#}");
                    ok(text("tool failed".into(), true))
                }
            }
        }
        _ => err(-32601, "method not found"),
    }
}

/// At most `max` bytes of `body`: all of it when it fits, else a window centred on the first
/// occurrence of `around` (ASCII case-insensitive), else the start. Cuts are marked with "…".
fn excerpt(body: &str, around: Option<&str>, max: usize) -> String {
    if body.len() <= max {
        return body.to_string();
    }
    let hay = body.to_ascii_lowercase();
    let centre = around
        .map(|q| q.trim().to_ascii_lowercase())
        .filter(|q| !q.is_empty())
        .and_then(|q| hay.find(&q).map(|i| i + q.len() / 2))
        .unwrap_or(max / 2);
    let mut start = centre.saturating_sub(max / 2).min(body.len() - max);
    let mut end = start + max;
    while !body.is_char_boundary(start) {
        start += 1;
    }
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    let (pre, post) = (
        if start > 0 { "…" } else { "" },
        if end < body.len() { "…" } else { "" },
    );
    format!("{pre}{}{post}", &body[start..end])
}

#[cfg(test)]
mod tests {
    use super::excerpt;

    #[test]
    fn excerpt_centres_on_the_quote_and_keeps_short_bodies_whole() {
        assert_eq!(excerpt("short", Some("x"), 100), "short");
        let body = format!(
            "{}The Notetaker is owned by Priya.{}",
            "a".repeat(5000),
            "b".repeat(5000)
        );
        let e = excerpt(&body, Some("notetaker is OWNED by priya"), 200);
        assert!(e.contains("The Notetaker is owned by Priya."), "{e}");
        assert!(e.starts_with('…') && e.ends_with('…'));
        // No quote, or one not in the text: the start of the body.
        assert!(excerpt(&body, Some("not there"), 200).starts_with("aaa"));
        // Multi-byte text never splits a character.
        let wide = "é".repeat(3000);
        assert!(
            excerpt(&wide, Some("é"), 101)
                .trim_matches('…')
                .chars()
                .all(|c| c == 'é')
        );
    }
}
