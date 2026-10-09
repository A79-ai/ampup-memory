//! `memstore serve`: a long-lived read service. Keeps the store's caches and the Lance index
//! warm, and answers `/search` in the Snowflake service-function protocol
//! (`{"data": [[row, query, k?], ...]}` in, `{"data": [[row, hits], ...]}` out), which plain
//! HTTP clients can use too.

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
    search::update(&store, &scope).await?;
    let state = Arc::new(State {
        store: RwLock::new(Arc::new(store)),
        scope,
        groups,
    });
    let bg = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(REFRESH).await;
            if let Err(e) = refresh(&bg).await {
                eprintln!("refresh failed (serving the previous store): {e:#}");
            }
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
    if let Some(origin) = req.headers().get(hyper::header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let allowed = std::env::var("MEMSTORE_ALLOWED_ORIGINS").unwrap_or_default();
        if !allowed.split(',').any(|a| !a.is_empty() && a.trim() == origin) {
            return Ok(reply(StatusCode::FORBIDDEN, json!({"error": "origin not allowed"})));
        }
    }
    if path == "/mcp" && req.method() != hyper::Method::POST {
        // Stateless server: no server-initiated stream to open.
        return Ok(reply(StatusCode::METHOD_NOT_ALLOWED, json!({"error": "POST JSON-RPC to /mcp"})));
    }
    if path != "/search" && path != "/mcp" {
        return Ok(reply(StatusCode::OK, json!({"ok": true})));
    }
    // Logged only: service functions don't send it and nothing signs it (see `search_rows`).
    let user = req
        .headers()
        .get("sf-context-current-user")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-")
        .to_string();
    if req
        .headers()
        .get(hyper::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<usize>().ok())
        .is_some_and(|n| n > MAX_BODY)
    {
        return Ok(reply(StatusCode::PAYLOAD_TOO_LARGE, json!({"error": "request too large"})));
    }
    let body = http_body_util::Limited::new(req.into_body(), MAX_BODY).collect().await;
    let Ok(body) = body.map(|b| b.to_bytes()) else {
        return Ok(reply(StatusCode::PAYLOAD_TOO_LARGE, json!({"error": "request too large"})));
    };
    if path == "/mcp" {
        return Ok(match mcp(&state, &body).await {
            Some(v) => reply(StatusCode::OK, v),
            None => reply(StatusCode::ACCEPTED, json!({})), // a notification: nothing to answer
        });
    }
    let t0 = std::time::Instant::now();
    Ok(match search_rows(&state, &user, &body).await {
        Ok(v) => {
            let mut r = reply(StatusCode::OK, v);
            // server-side search time, for benchmarks that call through a tunnel
            r.headers_mut().insert("x-search-ms", t0.elapsed().as_millis().to_string().parse().unwrap());
            r
        }
        Err(e) => {
            // Details stay in the service log; callers get a generic message.
            eprintln!("search failed for {user}: {e:#}");
            reply(StatusCode::BAD_REQUEST, json!({"error": "bad request or search failed"}))
        }
    })
}

async fn search_rows(state: &State, user: &str, body: &[u8]) -> Result<Value> {
    let req: Value = serde_json::from_slice(body)?;
    // Snowflake service functions send {"data": [[row, query, k?], ...]} and want rows back;
    // BigQuery remote functions send {"calls": [[query, k?], ...]} and want {"replies": [...]}.
    let (bigquery, rows) = match (req["data"].as_array(), req["calls"].as_array()) {
        (Some(rows), _) => (false, rows),
        (None, Some(calls)) => (true, calls),
        _ => anyhow::bail!("expected {{\"data\": [[row, query, k?]]}} or {{\"calls\": [[query, k?]]}}"),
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
        let query = r[arg].as_str().unwrap_or_default();
        let k = r[arg + 1].as_u64().unwrap_or(10).min(50) as usize;
        let hits = facts(&state.scope, &store, &who, query, k).await?;
        out.push(if bigquery { json!(hits) } else { json!([r[0], hits]) });
    }
    Ok(if bigquery { json!({ "replies": out }) } else { json!({ "data": out }) })
}

/// The best-matching facts as JSON, as the principal may see them.
async fn facts(scope: &Scope, store: &Store, who: &Principal, query: &str, k: usize) -> Result<Vec<Value>> {
    let hits = search::search(store, scope, MAIN, who, query, k, Some(i64::MAX)).await?;
    Ok(hits
        .iter()
        .map(|h| {
            json!({
                "entity": h.fact.entity, "predicate": h.fact.predicate, "value": h.fact.value,
                "valid_from": h.fact.valid_from, "fact_id": h.fact.fact_id,
                "source_episodes": h.fact.source_episodes, "score": h.bm25,
            })
        })
        .collect())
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
    let text = |t: String, is_error: bool| {
        json!({"content": [{"type": "text", "text": t}], "isError": is_error})
    };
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
                    facts(&state.scope, &store, &who, query, k)
                        .await
                        .map(|f| serde_json::to_string_pretty(&f).unwrap_or_default())
                }
                "get_episode" => {
                    let eid = args["episode_id"].as_str().unwrap_or_default();
                    store.episode_body(&state.scope, &who, eid).await.map(|b| match b {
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
