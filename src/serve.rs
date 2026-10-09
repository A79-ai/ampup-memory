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
const MAX_BODY: usize = 1 << 20;
const MAX_ROWS: usize = 100;
const SNIPPET_EPISODES: usize = 8;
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
    if req.uri().path() != "/search" {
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
    let t0 = std::time::Instant::now();
    Ok(match search_rows(&state, &user, &body).await {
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

async fn search_rows(state: &State, user: &str, body: &[u8]) -> Result<Value> {
    let req: Value = serde_json::from_slice(body)?;
    // Snowflake service functions send {"data": [[row, query, k?], ...]} and want rows back;
    // BigQuery remote functions send {"calls": [[query, k?], ...]} and want {"replies": [...]}.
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
        let query = r[arg].as_str().unwrap_or_default();
        let k = r[arg + 1].as_u64().unwrap_or(10).min(50) as usize;
        // optional fourth field: what was true at this time (µs since epoch); default now; negative = all history
        let valid_at = match r[arg + 2].as_i64() {
            Some(t) if t < 0 => None,
            Some(t) => Some(t),
            None => Some(i64::MAX),
        };
        // optional fifth field: also return the passage (this many chars) of each fact's source
        // episode that best matches the query, for up to SNIPPET_EPISODES distinct episodes
        let snippet_chars = r[arg + 3].as_u64().unwrap_or(0).min(4000) as usize;
        let found = search::search(&store, &state.scope, MAIN, &who, query, k, valid_at).await?;
        let mut snippets: HashMap<String, Option<String>> = HashMap::new();
        let mut hits = Vec::with_capacity(found.len());
        for h in &found {
            let mut v = json!({
                "entity": h.fact.entity, "predicate": h.fact.predicate, "value": h.fact.value,
                "valid_from": h.fact.valid_from, "valid_to": h.fact.valid_to, "fact_id": h.fact.fact_id,
                "source_episodes": h.fact.source_episodes, "score": h.score,
            });
            if snippet_chars > 0 {
                if let Some(src) = h.fact.source_episodes.first() {
                    if !snippets.contains_key(src) && snippets.len() < SNIPPET_EPISODES {
                        // the reader's own access applies: an episode they can't see gives no text
                        let body = store.episode_body(&state.scope, &who, src).await?;
                        let text = match body {
                            Some(b) => Some(
                                best_window(&String::from_utf8_lossy(&b), query, snippet_chars)
                                    .await?,
                            ),
                            None => None,
                        };
                        snippets.insert(src.clone(), text);
                    }
                    if let Some(Some(t)) = snippets.get(src) {
                        v["source_snippet"] = json!(t);
                    }
                }
            }
            hits.push(v);
        }
        out.push(if bigquery {
            json!(hits)
        } else {
            json!([r[0], hits])
        });
    }
    Ok(if bigquery {
        json!({ "replies": out })
    } else {
        json!({ "data": out })
    })
}

/// The `n`-char window of `body` (half-window steps, at most 64 windows) that best matches the query, by keyword hits
/// and embedding similarity fused by reciprocal rank.
pub async fn best_window(body: &str, query: &str, n: usize) -> Result<String> {
    let chars: Vec<char> = body.chars().collect();
    if chars.len() <= n {
        return Ok(body.to_string());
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
    // At most MAX_WINDOWS windows are embedded, whatever the body length and window size the
    // caller asked for: a tiny `n` over a long body must not cost an embedding per character.
    const MAX_WINDOWS: usize = 64;
    let span = chars.len() - n + 1;
    let windows: Vec<(usize, String)> = (0..span)
        .step_by((n / 2).max(span.div_ceil(MAX_WINDOWS)).max(1))
        .map(|s| (s, chars[s..s + n].iter().collect()))
        .collect();
    // Rank windows by keyword hits and by embedding similarity to the query, fused by
    // reciprocal rank as search does: a window can win on meaning with no word in common.
    let mut texts = vec![query.to_string()];
    texts.extend(windows.iter().map(|(_, w)| w.clone()));
    let v = search::embed(texts).await?;
    let sim: Vec<f32> = v[1..]
        .iter()
        .map(|w| w.iter().zip(&v[0]).map(|(a, b)| a * b).sum())
        .collect();
    let kw: Vec<usize> = windows.iter().map(|(_, w)| hits(w)).collect();
    let mut score = vec![0.0_f32; windows.len()];
    let mut by_kw: Vec<usize> = (0..windows.len()).filter(|&i| kw[i] > 0).collect();
    by_kw.sort_by_key(|&i| std::cmp::Reverse(kw[i]));
    let mut by_vec: Vec<usize> = (0..windows.len()).collect();
    by_vec.sort_by(|&a, &b| sim[b].total_cmp(&sim[a]));
    for ranked in [by_kw, by_vec] {
        for (r, i) in ranked.into_iter().enumerate() {
            score[i] += 1.0 / (search::RRF_K + r as f32);
        }
    }
    let best = (0..windows.len())
        .max_by(|&a, &b| score[a].total_cmp(&score[b]).then(b.cmp(&a)))
        .unwrap_or(0);
    Ok(windows
        .into_iter()
        .nth(best)
        .map(|(_, w)| w)
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::best_window;

    #[tokio::test(flavor = "multi_thread")]
    async fn best_window_matches_meaning_and_stays_bounded() {
        let filler =
            "We talked about the quarterly budget spreadsheet and the printer. ".repeat(40);
        let body =
            format!("{filler}Last week I adopted a puppy named Max from the shelter. {filler}");
        // No word in common with the passage: only the embedding can find it.
        let w = best_window(&body, "what animal lives with me now", 200)
            .await
            .unwrap();
        assert!(w.contains("puppy"), "{w}");
        // A 1-char window over a long body embeds at most 64 windows, not one per char.
        let t = std::time::Instant::now();
        let w = best_window(&"x".repeat(200_000), "anything", 1)
            .await
            .unwrap();
        assert_eq!(w.chars().count(), 1);
        assert!(t.elapsed().as_secs() < 30);
    }
}
