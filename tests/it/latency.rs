//! Retrieval latency per read path, one caller at a time: memory retrieval must stay fast, and a regression in
//! one path must not hide behind the others (the load test's one number, p99 of a mixed search under load,
//! would). One `memstore serve` over a store of 1,500 documents and 15,000 facts, indexed before serving as a
//! deployment's are, answers each read path many times in a row, and each path's p50 and p95 must stay within
//! its budget:
//!
//! - `search_memory` over `/mcp`: what the prompt hook calls on every prompt (`src/hook.rs`), and the agent's
//!   own searches.
//! - `/search`: a fact search, as the gateway calls it.
//! - `/query` passages: a passage search over the documents' text.
//! - `/query` facts by id: one entity's facts.
//!
//! Each path is timed for two readers: a wide one, who sees every document, and a narrow one, whose groups
//! reach about 1 in 30 of them, so the searches restrict to what they may read (the ACL prefilter).
//!
//! Each path is called a few times before it is timed: the first search loads the embedding model and opens
//! the indexes, which a deployment does once. The budgets are several times what a CI runner measures (each
//! comment says what was measured), so runner noise passes and a real slowdown doesn't. Under nextest's `ci` profile this
//! test runs alone (`.config/nextest.toml`): the rest of the suite running beside it would be timed too.
//!
//! It runs on a local catalog. With the harness stack up (`source harness/env.sh`, which sets
//! `MEMSTORE_PLATFORM=rest`), it runs on that REST catalog instead, in a team scope of its own that it drops
//! afterwards.

use std::time::{Duration, Instant};

use iceberg::{Catalog, NamespaceIdent};
use memstore::auth::{self, TokenAuth};
use memstore::search::{self, passages};
use memstore::server::{Options, serve_with};
use memstore::{Episode, Fact, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const WIDE: &str = "msk_wide_reader_for_latency";
const NARROW: &str = "msk_narrow_reader_for_latency";
const DOCS: usize = 1500;
const FACTS_PER_DOC: usize = 10;
/// Documents are readable by one of this many groups (a few by everyone): the narrow reader holds one.
const GROUPS: usize = 30;
/// Untimed calls of each path, then timed ones.
const WARM: usize = 5;
const SAMPLES: usize = 60;
const WORDS: [&str; 24] = [
    "checkout",
    "payment",
    "kafka",
    "latency",
    "cart",
    "currency",
    "email",
    "shipping",
    "quote",
    "frontend",
    "catalog",
    "flag",
    "config",
    "memory",
    "error",
    "trace",
    "span",
    "collector",
    "valkey",
    "grpc",
    "image",
    "recommendation",
    "ad",
    "limit",
];

/// A read path and its budget: p50 and p95 of one call, one caller at a time.
struct Path {
    name: &'static str,
    p50: Duration,
    p95: Duration,
    /// The URL path and the body of call `j`.
    call: fn(usize) -> (&'static str, Value),
}

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// Three words for call `j`.
fn words(j: usize) -> String {
    (0..3)
        .map(|k| WORDS[(j * 7 + k * 5) % WORDS.len()])
        .collect::<Vec<_>>()
        .join(" ")
}

const PATHS: [Path; 4] = [
    Path {
        name: "search_memory (/mcp)",
        // Locally (dev profile, Apple M-series): p50 26 ms, p95 53 ms (narrow).
        p50: ms(100),
        p95: ms(200),
        call: |j| {
            (
                "/mcp",
                json!({"jsonrpc": "2.0", "id": j, "method": "tools/call",
                       "params": {"name": "search_memory", "arguments": {"query": words(j), "k": 8}}}),
            )
        },
    },
    Path {
        name: "/search",
        // Locally (dev profile, Apple M-series): p50 26 ms, p95 50 ms (narrow).
        p50: ms(100),
        p95: ms(200),
        call: |j| ("/search", json!({"calls": [[words(j), 6, -1, 300]]})),
    },
    Path {
        name: "/query passages",
        // Locally (dev profile, Apple M-series): p50 9 ms, p95 14 ms.
        p50: ms(100),
        p95: ms(200),
        call: |j| {
            (
                "/query",
                json!({"calls": [[{"find": "passages", "text": words(j), "limit": 4}]]}),
            )
        },
    },
    Path {
        name: "/query facts by id",
        // Locally (dev profile, Apple M-series): p50 5 ms, p95 7 ms.
        p50: ms(50),
        p95: ms(100),
        call: |j| {
            (
                "/query",
                json!({"calls": [[{"find": "facts", "id": format!("service:{}", WORDS[j % WORDS.len()])}]]}),
            )
        },
    },
];

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// One call, timed: it must answer 200 with no error in its reply.
async fn call(http: &reqwest::Client, s: &str, key: &str, path: &Path, j: usize) -> Duration {
    let (url_path, body) = (path.call)(j);
    let started = Instant::now();
    let r = http
        .post(format!("{s}{url_path}"))
        .bearer_auth(key)
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    let reply: Value = r.json().await.unwrap_or(Value::Null);
    let took = started.elapsed();
    assert_eq!(status, 200, "{} call {j}: {reply}", path.name);
    assert!(
        reply.get("error").is_none() && reply["result"]["isError"] != json!(true),
        "{} call {j}: {reply}",
        path.name
    );
    // Something found: every fact and passage here says which doc it is from, and an empty answer is fast.
    assert!(
        reply.to_string().contains("of doc "),
        "{} call {j} found nothing: {reply}",
        path.name
    );
    took
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_read_path_answers_within_its_budget() {
    let dir = tempfile::tempdir().unwrap();
    let rest = std::env::var("MEMSTORE_PLATFORM").as_deref() == Ok("rest");
    let (catalog, scope) = if rest {
        let team = format!("lat{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        (
            platform::catalog_from_env().await.unwrap(),
            Scope::Team(team),
        )
    } else {
        (
            platform::local(&format!("file://{}", dir.path().display()))
                .await
                .unwrap(),
            Scope::Org,
        )
    };
    let index = format!("{}/index", dir.path().display());
    let store = Store::new(catalog.clone()).with_index_base(index.clone());
    store.ensure_scope(&scope).await.unwrap();

    // Each document is readable by one group, every tenth by everyone.
    let (mut episodes, mut facts) = (vec![], vec![]);
    for d in 0..DOCS {
        let lines: Vec<String> = (0..FACTS_PER_DOC)
            .map(|f| {
                let w = |k: usize| WORDS[(d * 3 + f * 7 + k) % WORDS.len()];
                format!(
                    "The {} service reports {} {} at step {f} of doc {d}.",
                    w(0),
                    w(1),
                    w(2)
                )
            })
            .collect();
        let group = format!("group:g{}", d % GROUPS);
        let acl: &[&str] = if d % 10 == 0 { &["*"] } else { &[&group] };
        let ep = Episode::new(&format!("doc:kb-{d}"), lines.join("\n").as_bytes(), acl);
        for (f, line) in lines.iter().enumerate() {
            facts.push(
                Fact::new(
                    &format!("service:{}", WORDS[(d + f) % WORDS.len()]),
                    "behaviour",
                    line,
                )
                .from_episodes(&[&ep]),
            );
        }
        episodes.push(ep);
    }
    let started = Instant::now();
    store
        .commit(&scope, "latency", &episodes, &facts)
        .await
        .unwrap();
    Box::pin(search::update(&store, &scope)).await.unwrap();
    Box::pin(passages::update(&store, &scope)).await.unwrap();
    eprintln!(
        "{} facts from {DOCS} documents committed and indexed in {:.1} s",
        facts.len(),
        started.elapsed().as_secs_f64()
    );

    let key = |id: &str, key: &str, groups: Vec<String>| {
        json!({"id": id, "sha256": auth::hex(&sha2::Sha256::digest(key.as_bytes())),
               "user": format!("{id}@latency.test"), "groups": groups, "admin": false})
    };
    let keys = json!([
        key("wide", WIDE, (0..GROUPS).map(|g| format!("g{g}")).collect()),
        key("narrow", NARROW, vec!["g7".into()]),
    ]);
    let port = free_port();
    tokio::spawn(serve_with(
        port,
        scope.clone(),
        vec![],
        Options {
            catalog: Some(catalog.clone()),
            token_auth: Some(TokenAuth::new(Some(&keys.to_string()), None).unwrap()),
            index_base: Some(index),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    // A pooled client, as the hook's and the gateway's long-lived sessions are: the connection is not timed.
    let http = reqwest::Client::new();
    let up = Instant::now();
    while http.get(format!("{s}/healthz")).send().await.is_err() {
        assert!(up.elapsed() < Duration::from_secs(60), "never served");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let mut over = vec![];
    eprintln!(
        "{:<22} {:<7} {:>8} {:>8} {:>8}   budget p50/p95",
        "path", "reader", "p50", "p95", "max"
    );
    for (reader, key) in [("wide", WIDE), ("narrow", NARROW)] {
        for path in &PATHS {
            for j in 0..WARM {
                call(&http, &s, key, path, SAMPLES + j).await;
            }
            let mut took = vec![];
            for j in 0..SAMPLES {
                took.push(call(&http, &s, key, path, j).await);
            }
            took.sort();
            let at = |q: f64| took[((took.len() as f64 * q) as usize).min(took.len() - 1)];
            let (p50, p95) = (at(0.5), at(0.95));
            eprintln!(
                "{:<22} {reader:<7} {:>8.1?} {:>8.1?} {:>8.1?}   {:?}/{:?}",
                path.name,
                p50,
                p95,
                took[took.len() - 1],
                path.p50,
                path.p95
            );
            if p50 > path.p50 || p95 > path.p95 {
                over.push(format!(
                    "{} ({reader} reader): p50 {p50:?} (budget {:?}), p95 {p95:?} (budget {:?})",
                    path.name, path.p50, path.p95
                ));
            }
        }
    }

    if rest {
        drop_scope(&*catalog, &scope).await;
    }
    assert!(over.is_empty(), "over budget:\n{}", over.join("\n"));
}

/// Drop every table in the scope's namespace, then the namespace.
async fn drop_scope(catalog: &dyn Catalog, scope: &Scope) {
    let ns = NamespaceIdent::new(scope.namespace());
    if let Ok(tables) = catalog.list_tables(&ns).await {
        for t in tables {
            if let Err(e) = catalog.drop_table(&t).await {
                eprintln!("cleanup: drop {t}: {e}");
            }
        }
    }
    if let Err(e) = catalog.drop_namespace(&ns).await {
        eprintln!("cleanup: drop namespace {}: {e}", scope.namespace());
    }
}
