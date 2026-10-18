//! Search latency under parallel load: 12 clients search one `memstore serve` at once, the way the ORCA-bench
//! gateway does: each search is a fact search (`/search`) with a passage search (`/query` passages) beside it,
//! each call on a new connection, with a short pause between searches. The server's catalog is rebuilt every
//! 3 s and its tables pass the hard staleness limit after 2 s. Each client searches at least 15 times and for
//! at least 7 s, however fast the machine, so the run crosses both several times: the cache must carry over a
//! rebuild, and readers that do block on one table must share one catalog load. Meanwhile a writer commits a
//! small episode and fact to the scope every 300 ms, as ingestion does while agents search.
//!
//! p99 of a search (both calls) must stay under 1 s, and no call may fail.
//!
//! The indexes are built before serving, as a deployment's are. It runs on a local catalog. With the harness stack up (`source harness/env.sh`, which sets
//! `MEMSTORE_PLATFORM=rest`), it runs on that REST catalog instead, in a team scope of its own that it drops
//! afterwards.

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use iceberg::{Catalog, NamespaceIdent};
use memstore::auth::{self, TokenAuth};
use memstore::search::{self, passages};
use memstore::server::{Options, serve_with};
use memstore::{Episode, Fact, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const KEY: &str = "msk_reader_for_load";
const CLIENTS: usize = 12;
/// Each client's searches, at least.
const SEARCHES: usize = 15;
/// How long each client keeps searching, at least: more than two of the catalog's 3 s rebuilds.
const RUN: Duration = Duration::from_secs(7);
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

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Three words for search `j` of client `i`.
fn query(i: usize, j: usize) -> String {
    (0..3)
        .map(|k| WORDS[(i * 7 + j * 11 + k * 5) % WORDS.len()])
        .collect::<Vec<_>>()
        .join(" ")
}

/// One client for every call, built once: building one loads the system's root certificates, which on macOS
/// is a keychain read of tens of milliseconds, serialised through `trustd`, and would be timed as the search.
/// No connection pool, so each call still opens a new connection, as the gateway's urllib does.
static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap()
});

/// One call on a new connection: the status and the reply.
async fn call(url: &str, body: &Value) -> (u16, Value) {
    let r = CLIENT
        .post(url)
        .bearer_auth(KEY)
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// A fact search with a passage search beside it, as one search: how long both took.
async fn search(s: &str, q: &str) -> Duration {
    let (search_url, query_url) = (format!("{s}/search"), format!("{s}/query"));
    let fact_search = json!({"calls": [[q, 6, -1, 300]]});
    let passage_search = json!({"calls": [[{"find": "passages", "text": q, "limit": 4}]]});
    let started = Instant::now();
    let (facts, passages) = tokio::join!(
        call(&search_url, &fact_search),
        call(&query_url, &passage_search),
    );
    assert_eq!(facts.0, 200, "/search {q}: {}", facts.1);
    assert_eq!(passages.0, 200, "/query passages {q}: {}", passages.1);
    started.elapsed()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn twelve_parallel_clients_search_with_p99_under_a_second() {
    // Its catalog refresh and staleness settings are set in the environment (below), which no other test may see.
    if !crate::own_process("load::twelve_parallel_clients_search_with_p99_under_a_second") {
        return;
    }
    // Before the server's first store is made, which reads them.
    // SAFETY: this process is this test's alone, and nothing else reads the environment yet.
    unsafe {
        std::env::set_var("MEMSTORE_CATALOG_REFRESH_SECS", "3");
        std::env::set_var("MEMSTORE_HARD_STALENESS_MS", "2000");
    }
    let dir = tempfile::tempdir().unwrap();
    let rest = std::env::var("MEMSTORE_PLATFORM").as_deref() == Ok("rest");
    let (catalog, scope) = if rest {
        let team = format!("load{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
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

    // 300 documents of 10 facts each.
    let (mut episodes, mut facts) = (vec![], vec![]);
    for d in 0..300 {
        let lines: Vec<String> = (0..10)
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
        let ep = Episode::new(&format!("doc:kb-{d}"), lines.join("\n").as_bytes(), &["*"]);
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
    store
        .commit(&scope, "load", &episodes, &facts)
        .await
        .unwrap();
    // Indexed before serving, as `memstore index` does for a deployment (and ORCA-bench did).
    Box::pin(search::update(&store, &scope)).await.unwrap();
    Box::pin(passages::update(&store, &scope)).await.unwrap();

    let keys = json!([{"id": "reader", "sha256": auth::hex(&sha2::Sha256::digest(KEY.as_bytes())),
                       "user": "reader@load.test", "admin": false}]);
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
    // Up, and the fact index built: a search finds something.
    let up = Instant::now();
    loop {
        if let Ok(r) = reqwest::Client::new()
            .post(format!("{s}/search"))
            .bearer_auth(KEY)
            .body(json!({"calls": [["checkout payment", 6, -1, 300]]}).to_string())
            .send()
            .await
            && r.status() == 200
            && r.json::<Value>().await.unwrap_or_default()["replies"][0]
                .as_array()
                .is_some_and(|hits| !hits.is_empty())
        {
            break;
        }
        assert!(
            up.elapsed() < Duration::from_secs(120),
            "search never answered"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Ingestion goes on while agents search: a small episode and its fact land in the scope every 300 ms, so
    // the run reads through new commits (rebuilt visibility, a growing unindexed tail) as a deployment does.
    let writer = {
        let (store, scope) = (store.clone(), scope.clone());
        tokio::spawn(async move {
            // Stopped when the searches end; 1000 writes is minutes more than any run.
            for n in 0..1000 {
                let ep = Episode::new(
                    &format!("doc:live-{n}"),
                    format!("The checkout service reports live write {n}.").as_bytes(),
                    &["*"],
                );
                let f = Fact::new("service:checkout", "behaviour", &format!("live write {n}"))
                    .from_episodes(&[&ep]);
                store.commit(&scope, "live", &[ep], &[f]).await.unwrap();
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
    };
    let run = Instant::now();
    let clients = (0..CLIENTS).map(|i| {
        let s = s.clone();
        tokio::spawn(async move {
            let mut took = vec![];
            for j in 0.. {
                if j >= SEARCHES && run.elapsed() >= RUN {
                    break;
                }
                took.push(search(&s, &query(i, j)).await);
                tokio::time::sleep(Duration::from_millis(((i * 131 + j * 197) % 600) as u64)).await;
            }
            took
        })
    });
    let mut took: Vec<Duration> = futures::future::join_all(clients)
        .await
        .into_iter()
        .flat_map(|t| t.unwrap())
        .collect();
    writer.abort();
    took.sort();
    let at = |q: f64| took[((took.len() as f64 * q) as usize).min(took.len() - 1)];
    eprintln!(
        "{} searches by {CLIENTS} clients in {:.1} s on a {} catalog: p50 {:?}, p90 {:?}, p99 {:?}, max {:?}",
        took.len(),
        run.elapsed().as_secs_f64(),
        if rest { "REST" } else { "local" },
        at(0.5),
        at(0.9),
        at(0.99),
        took[took.len() - 1]
    );
    assert!(at(0.99) < Duration::from_secs(1), "p99 {:?}", at(0.99));

    if rest {
        drop_scope(&*catalog, &scope).await;
    }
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
