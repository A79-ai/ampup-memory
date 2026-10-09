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

struct State {
    store: RwLock<Arc<Store>>,
    scope: Scope,
    /// ponytail: every caller gets these groups; map per-user groups when principals come from an IdP.
    groups: Vec<String>,
}

pub async fn serve(port: u16, scope: Scope, groups: Vec<String>) -> Result<()> {
    let store = Store::new(platform::catalog_from_env().await?);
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
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    eprintln!("serving {} on :{port}", state.scope.namespace());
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
    if req.uri().path() != "/search" {
        return Ok(reply(StatusCode::OK, json!({"ok": true})));
    }
    // Snowflake names the calling user; plain HTTP callers may pass it themselves.
    let user = req
        .headers()
        .get("sf-context-current-user")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("anonymous")
        .to_string();
    let body = req.into_body().collect().await?.to_bytes();
    Ok(match search_rows(&state, &user, &body).await {
        Ok(v) => reply(StatusCode::OK, v),
        Err(e) => reply(StatusCode::BAD_REQUEST, json!({"error": format!("{e:#}")})),
    })
}

async fn search_rows(state: &State, user: &str, body: &[u8]) -> Result<Value> {
    let req: Value = serde_json::from_slice(body)?;
    let rows = req["data"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("expected {{\"data\": [[row, query, k?], ...]}}"))?;
    let groups: Vec<&str> = state.groups.iter().map(String::as_str).collect();
    let who = Principal::new(user, &groups);
    let store = state.store.read().unwrap().clone();
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let query = r[1].as_str().unwrap_or_default();
        let k = r[2].as_u64().unwrap_or(10).min(50) as usize;
        let hits = search::search(&store, &state.scope, MAIN, &who, query, k, Some(i64::MAX)).await?;
        let hits: Vec<Value> = hits
            .iter()
            .map(|h| {
                json!({
                    "entity": h.fact.entity, "predicate": h.fact.predicate, "value": h.fact.value,
                    "valid_from": h.fact.valid_from, "fact_id": h.fact.fact_id,
                    "source_episodes": h.fact.source_episodes, "score": h.bm25,
                })
            })
            .collect();
        out.push(json!([r[0], hits]));
    }
    Ok(json!({ "data": out }))
}
