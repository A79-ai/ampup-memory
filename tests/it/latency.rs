//! Retrieval latency per read path, one caller at a time: every way to read memory, over MCP or the HTTP API,
//! must stay fast, and a regression in one path must not hide behind the others (the load test's one number,
//! p99 of a mixed search under load, would). One `memstore serve` over a store of 1,500 documents and 15,000
//! facts, indexed before serving as a deployment's are, answers each read path many times in a row, and each
//! path's p50 and p95 must stay within its budget.
//!
//! The paths are every MCP tool that reads (`search_memory` is what the prompt hook calls on every prompt,
//! `src/hook.rs`) and every HTTP read: `/search`, each kind of `/query`, `/episode`, `/document`, `/browse`,
//! `/brief`, `/goals`, `/me` and `/doctor`. An MCP tool the server lists that is neither timed here nor a write fails the
//! test: a new read tool comes with a budget.
//!
//! Each path is timed for two readers: a wide one, who sees every document, and a narrow one, whose groups
//! reach about 1 in 10 of them, so the reads restrict to what they may see (the ACL prefilter).
//!
//! Each path is called a few times before it is timed: the first search loads the embedding model and opens
//! the indexes, which a deployment does once. Each path's budget is 2.5 to 4 times a CI runner's p95 and still clear
//! of a laptop's (each says both, in the dev profile), and no tighter than 10 ms p50 and 20 ms p95 for a path that
//! takes under a millisecond; every budget is then multiplied by [`slack`] (4 by default), since runners vary two
//! to three times from run to run: runner noise passes, and a read gone several times slower doesn't. Under
//! nextest's `ci` profile this test runs alone (`.config/nextest.toml`): the rest of the suite running beside it
//! would be timed too.
//!
//! It runs on a local catalog. With the harness stack up (`source harness/env.sh`, which sets
//! `MEMSTORE_PLATFORM=rest`), it runs on that REST catalog instead, in a team scope of its own that it drops
//! afterwards.

use std::collections::BTreeSet;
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
const WRITER: &str = "msk_writer_for_latency";
/// Commits on top of the corpus's one, each a small episode, before serving: each adds a manifest to the
/// episodes table and the ledger, as a day's ingestion does, and a read that re-reads every manifest after a
/// write grows with them.
const COMMITS: usize = 150;
const DOCS: usize = 1500;
const FACTS_PER_DOC: usize = 10;
/// Documents are readable by one of this many groups (every tenth by everyone): the narrow reader holds one.
const GROUPS: usize = 30;
/// Every this many documents is a versioned document (`kb/<n>`), readable through `/document`.
const DOCUMENT_EVERY: usize = 5;
/// Untimed calls of each path, then timed ones.
const WARM: usize = 3;
const SAMPLES: usize = 40;
/// Timings of a path over budget before it fails.
const TRIES: usize = 3;
/// MCP tools that write: not timed here.
const WRITE_TOOLS: [&str; 9] = [
    "remember_memory",
    "forget_memory",
    "close_memory",
    "feedback_memory",
    "log_answer",
    "record_run",
    "reward_run",
    // A session step is a row of the answer log (`crate::sessions`).
    "start_session",
    "end_session",
];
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

/// What the calls draw on: documents both readers may read (the public ones).
struct Ctx {
    /// Episode ids of public documents.
    episodes: Vec<String>,
    /// Document keys of public versioned documents.
    documents: Vec<String>,
}

/// A call: GET or POST, the URL path, and the body (POST only).
enum Call {
    Get(&'static str),
    Post(&'static str, Value),
}

/// A read path and its budget: p50 and p95 of one call, one caller at a time.
struct Path {
    name: &'static str,
    p50: Duration,
    p95: Duration,
    /// The MCP tool it calls, if it is one.
    tool: Option<&'static str>,
    /// Text every answer holds, when the store has something to find: an empty answer is fast.
    finds: Option<&'static str>,
    /// Each call comes right after a write (untimed, through the server): the read pays for what the write
    /// made stale.
    after_write: bool,
    /// Call `j`.
    call: fn(&Ctx, usize) -> Call,
}

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// A read right after a write, on a REST catalog (Polaris over S3 in CI): the refresh it pays for is a catalog
/// round trip and a manifest read, and its cost follows the runner's load. CI runners measured p50 33 to 48 ms
/// on runs that passed and 70 to 99 ms (p95 up to 156 ms) on runs of the same commits that didn't; a laptop
/// under load, 39 to 124 ms, with no difference between main before and after #197 or with the session sweep
/// off (Oct 2026). The regression this path guards against, a refresh that re-reads every manifest, measured
/// 107 ms on the first try and more on each, so it still fails all three tries here.
const REST_AFTER_WRITE: (Duration, Duration) = (ms(100), ms(170));

/// Every budget on a REST catalog, times this: each read there can cost a catalog round trip, and the CI runner's
/// Polaris step varies run to run. Its failures moved from path to path (`mcp get_entity` 18-19 ms, `/browse
/// episode` 16 ms, `/query entities` 15 ms, each against 15) while the local step passed. What this test exists
/// to catch, a read gone back to the catalog or re-reading every manifest, costs several times its budget.
const REST_SLACK: f64 = 1.5;

/// Every budget, times this: `MEMSTORE_LATENCY_SLACK`, default 4. CI runners vary two to three times from run to
/// run on the same commit (`mcp get_entity`'s p50 measured 6.6 ms on one run of main and 13 to 24 ms on others of
/// the same code, and `mcp search_memory after a write` 29 ms against 113 ms, Oct 2026), so the budgets below are
/// kept loose enough that a busy runner never fails a change that didn't slow anything. What still fails is a
/// read gone several times slower: one that goes back to the catalog on every call, or that re-reads every
/// manifest and grows with each write. `MEMSTORE_LATENCY_SLACK=1` times against the tight budgets each path
/// documents, to look into a path by hand.
fn slack() -> f64 {
    std::env::var("MEMSTORE_LATENCY_SLACK")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|&f| f > 0.0)
        .unwrap_or(4.0)
}

/// Three words for call `j`.
fn words(j: usize) -> String {
    (0..3)
        .map(|k| WORDS[(j * 7 + k * 5) % WORDS.len()])
        .collect::<Vec<_>>()
        .join(" ")
}

fn entity(j: usize) -> String {
    format!("service:{}", WORDS[j % WORDS.len()])
}

fn tool(j: usize, name: &str, arguments: Value) -> Call {
    Call::Post(
        "/mcp",
        json!({"jsonrpc": "2.0", "id": j, "method": "tools/call",
               "params": {"name": name, "arguments": arguments}}),
    )
}

fn query(q: Value) -> Call {
    Call::Post("/query", json!({"calls": [[q]]}))
}

/// Every fact and passage here says which doc it is from.
const DOC: Option<&str> = Some("of doc ");

const PATHS: &[Path] = &[
    // MCP tools.
    Path {
        name: "mcp search_memory",
        // CI runner: p50 23 ms, p95 44 ms (narrow). Locally (Apple M-series): p50 26 ms, p95 53 ms (narrow).
        p50: ms(60),
        p95: ms(120),
        tool: Some("search_memory"),
        finds: DOC,
        after_write: false,
        call: |_, j| tool(j, "search_memory", json!({"query": words(j), "k": 8})),
    },
    Path {
        name: "mcp query_memory",
        // CI runner: p50 4 ms, p95 5 ms. Locally (Apple M-series): p50 9 ms, p95 10 ms.
        p50: ms(15),
        p95: ms(25),
        tool: Some("query_memory"),
        finds: DOC,
        after_write: false,
        call: |_, j| {
            tool(
                j,
                "query_memory",
                json!({"query": {"find": "facts", "id": entity(j)}}),
            )
        },
    },
    Path {
        name: "mcp get_entity",
        // CI runner: p50 7 ms, p95 7 ms (wide). Locally: p50 14 ms, p95 19 ms (wide).
        p50: ms(15),
        p95: ms(30),
        tool: Some("get_entity"),
        finds: DOC,
        after_write: false,
        call: |_, j| tool(j, "get_entity", json!({"id": entity(j)})),
    },
    Path {
        name: "mcp get_episode",
        // Under 1 ms on the CI runner too. Locally: p50 0.8 ms, p95 1.4 ms.
        p50: ms(10),
        p95: ms(20),
        tool: Some("get_episode"),
        finds: DOC,
        after_write: false,
        call: |c, j| {
            tool(
                j,
                "get_episode",
                json!({"episode_id": c.episodes[j % c.episodes.len()]}),
            )
        },
    },
    Path {
        name: "mcp get_episode document",
        // Under 1 ms on the CI runner too. Locally: p50 0.7 ms, p95 0.9 ms.
        p50: ms(10),
        p95: ms(20),
        tool: Some("get_episode"),
        finds: DOC,
        after_write: false,
        call: |c, j| {
            tool(
                j,
                "get_episode",
                json!({"document": c.documents[j % c.documents.len()]}),
            )
        },
    },
    Path {
        name: "mcp get_brief",
        // Reads only the facts it shows. Locally: p50 6 ms, p95 6 ms (wide); 13 / 16 ms at 3x the corpus (it read every fact before: 98 / 176 ms).
        p50: ms(15),
        p95: ms(25),
        tool: Some("get_brief"),
        finds: None,
        after_write: false,
        call: |_, j| tool(j, "get_brief", json!({"subject": entity(j)})),
    },
    Path {
        name: "mcp goals",
        // Under 1 ms on the CI runner too. Locally: p50 0.2 ms, p95 0.3 ms.
        p50: ms(10),
        p95: ms(20),
        tool: Some("goals"),
        finds: None,
        after_write: false,
        call: |_, j| tool(j, "goals", json!({})),
    },
    Path {
        name: "mcp skills",
        // Under 1 ms on the CI runner too. Locally: p50 0.2 ms, p95 0.2 ms.
        p50: ms(10),
        p95: ms(20),
        tool: Some("skills"),
        finds: None,
        after_write: false,
        call: |_, j| tool(j, "skills", json!({})),
    },
    Path {
        name: "mcp search_memory after a write",
        // The read after a write refreshes the episodes table and the ledger. Locally: p50 24 ms, p95 43 ms
        // (narrow). When a refresh re-read every manifest (one per commit): 107 ms p50 on the first try and
        // more on each, since every write adds one (242 ms by the narrow reader's third).
        p50: ms(60),
        p95: ms(100),
        tool: None,
        finds: DOC,
        after_write: true,
        call: |_, j| tool(j, "search_memory", json!({"query": words(j), "k": 8})),
    },
    // The HTTP API.
    Path {
        name: "/search",
        // CI runner: p50 24 ms, p95 45 ms (narrow, Polaris). Locally: p50 26 ms, p95 50 ms (narrow).
        p50: ms(60),
        p95: ms(120),
        tool: None,
        finds: DOC,
        after_write: false,
        call: |_, j| Call::Post("/search", json!({"calls": [[words(j), 6, -1, 300]]})),
    },
    Path {
        name: "/query passages",
        // CI runner: p50 8 ms, p95 9 ms (narrow, Polaris). Locally: p50 9 ms, p95 14 ms.
        p50: ms(25),
        p95: ms(40),
        tool: None,
        finds: DOC,
        after_write: false,
        call: |_, j| query(json!({"find": "passages", "text": words(j), "limit": 4})),
    },
    Path {
        name: "/query facts by id",
        // CI runner: p50 4 ms, p95 5 ms. Locally: p50 5 ms, p95 7 ms.
        p50: ms(15),
        p95: ms(25),
        tool: None,
        finds: DOC,
        after_write: false,
        call: |_, j| query(json!({"find": "facts", "id": entity(j)})),
    },
    Path {
        name: "/query facts by text",
        // CI runner: p50 21 ms, p95 46 ms (narrow). Locally: p50 21 ms, p95 50 ms (narrow).
        p50: ms(60),
        p95: ms(120),
        tool: None,
        finds: DOC,
        after_write: false,
        call: |_, j| query(json!({"find": "facts", "text": words(j), "limit": 8})),
    },
    Path {
        name: "/query entities",
        // CI runner: p50 5 ms, p95 6 ms. Locally: p50 7 ms, p95 8 ms.
        p50: ms(15),
        p95: ms(25),
        tool: None,
        finds: Some("service:"),
        after_write: false,
        call: |_, j| query(json!({"find": "entities", "id": entity(j)})),
    },
    Path {
        name: "/query count",
        // Under 1 ms on the CI runner too. Locally: p50 0.2 ms, p95 0.3 ms.
        p50: ms(10),
        p95: ms(20),
        tool: None,
        finds: Some("total"),
        after_write: false,
        call: |_, j| query(json!({"find": "count", "id": entity(j)})),
    },
    Path {
        name: "/query changes",
        // CI runner: p50 4 ms, p95 5 ms. Locally: p50 6 ms, p95 7 ms.
        p50: ms(15),
        p95: ms(25),
        tool: None,
        finds: None,
        after_write: false,
        call: |_, j| query(json!({"find": "changes", "id": entity(j), "time": "all"})),
    },
    Path {
        name: "/query schema",
        // Under 1 ms on the CI runner too. Locally: p50 0.2 ms, p95 0.3 ms.
        p50: ms(10),
        p95: ms(20),
        tool: None,
        finds: None,
        after_write: false,
        call: |_, _| query(json!({"find": "schema"})),
    },
    Path {
        name: "/episode",
        // Under 1 ms on the CI runner too. Locally: p50 0.4 ms, p95 0.9 ms.
        p50: ms(10),
        p95: ms(20),
        tool: None,
        finds: DOC,
        after_write: false,
        call: |c, j| {
            Call::Post(
                "/episode",
                json!({"calls": [[c.episodes[j % c.episodes.len()]]]}),
            )
        },
    },
    Path {
        name: "/document",
        // Under 1 ms on the CI runner too. Locally: p50 0.5 ms, p95 1.0 ms.
        p50: ms(10),
        p95: ms(20),
        tool: None,
        finds: DOC,
        after_write: false,
        call: |c, j| {
            Call::Post(
                "/document",
                json!({"calls": [[c.documents[j % c.documents.len()]]]}),
            )
        },
    },
    Path {
        name: "/document list",
        // Under 1 ms on the CI runner too. Locally: p50 0.4 ms, p95 0.5 ms.
        p50: ms(10),
        p95: ms(20),
        tool: None,
        finds: Some("kb/"),
        after_write: false,
        call: |_, _| Call::Post("/document", json!({"calls": [["kb/"]]})),
    },
    Path {
        name: "/browse ls",
        // CI runner: p50 23 ms, p95 25 ms (wide). Locally: p50 35 ms, p95 38 ms (wide).
        p50: ms(50),
        p95: ms(80),
        tool: None,
        finds: None,
        after_write: false,
        call: |_, _| Call::Post("/browse", json!({"op": "ls", "path": []})),
    },
    Path {
        name: "/browse entity",
        // By the entity index. Locally: p50 7 ms, p95 8 ms (wide); 20 / 22 ms at 3x the corpus, where each entity has 3x the facts (121 / 134 ms before).
        p50: ms(15),
        p95: ms(25),
        tool: None,
        finds: DOC,
        after_write: false,
        call: |_, j| {
            Call::Post(
                "/browse",
                json!({"op": "ls", "path": ["entities", "service", WORDS[j % WORDS.len()]]}),
            )
        },
    },
    Path {
        name: "/browse episode",
        // Locally: p50 5 ms, p95 5 ms (wide); 11 / 13 ms at 3x the corpus (106 / 119 ms before). Still a scan of the sources column and of every episode row.
        p50: ms(15),
        p95: ms(25),
        tool: None,
        finds: DOC,
        after_write: false,
        call: |c, j| {
            Call::Post(
                "/browse",
                json!({"op": "episode", "id": c.episodes[j % c.episodes.len()]}),
            )
        },
    },
    Path {
        name: "/brief",
        // Reads only the facts it shows. Locally: p50 5 ms, p95 6 ms (wide); 11 / 12 ms at 3x the corpus (95 / 117 ms before).
        p50: ms(15),
        p95: ms(25),
        tool: None,
        finds: None,
        after_write: false,
        call: |_, j| Call::Post("/brief", json!({"subject": entity(j)})),
    },
    Path {
        name: "/goals",
        // Under 1 ms on the CI runner too. Locally: p50 0.2 ms, p95 0.2 ms.
        p50: ms(10),
        p95: ms(20),
        tool: None,
        finds: None,
        after_write: false,
        call: |_, _| Call::Get("/goals"),
    },
    Path {
        name: "/me",
        // Under 1 ms on the CI runner too. Locally: p50 0.1 ms, p95 0.2 ms.
        p50: ms(10),
        p95: ms(20),
        tool: None,
        finds: None,
        after_write: false,
        call: |_, _| Call::Get("/me"),
    },
    Path {
        name: "/doctor",
        // Lists the caller's advice notes and reads the sessions' evidence. Locally: p50 0.2 ms, p95 0.3 ms.
        p50: ms(10),
        p95: ms(20),
        tool: None,
        finds: None,
        after_write: false,
        call: |_, _| Call::Get("/doctor"),
    },
];

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// One call, timed: it must answer 200 with no error in its reply, and find what it should.
async fn call(
    http: &reqwest::Client,
    s: &str,
    key: &str,
    ctx: &Ctx,
    path: &Path,
    j: usize,
) -> Duration {
    if path.after_write {
        static WRITES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let Call::Post(p, body) = tool(
            j,
            "remember_memory",
            json!({"source": format!("note:latency-{n}"), "body": format!("The checkout service noted write {n}.")}),
        ) else {
            unreachable!()
        };
        let r = http
            .post(format!("{s}{p}"))
            .bearer_auth(WRITER)
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        let reply: Value = r.json().await.unwrap_or(Value::Null);
        assert!(
            reply.get("error").is_none() && reply["result"]["isError"] != json!(true),
            "write before {} call {j}: {reply}",
            path.name
        );
    }
    let req = match (path.call)(ctx, j) {
        Call::Get(p) => http.get(format!("{s}{p}")),
        Call::Post(p, body) => http.post(format!("{s}{p}")).body(body.to_string()),
    };
    let started = Instant::now();
    let r = req.bearer_auth(key).send().await.unwrap();
    let status = r.status().as_u16();
    let reply: Value = r.json().await.unwrap_or(Value::Null);
    let took = started.elapsed();
    assert_eq!(status, 200, "{} call {j}: {reply}", path.name);
    assert!(
        reply.get("error").is_none()
            && reply["result"]["isError"] != json!(true)
            && reply["replies"][0].get("error").is_none(),
        "{} call {j}: {reply}",
        path.name
    );
    if let Some(finds) = path.finds {
        assert!(
            reply.to_string().contains(finds),
            "{} call {j} found nothing: {reply}",
            path.name
        );
    }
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

    // Each document is readable by one group, every tenth by everyone; every fifth is a versioned document.
    let (mut episodes, mut facts) = (vec![], vec![]);
    let mut ctx = Ctx {
        episodes: vec![],
        documents: vec![],
    };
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
        let public = d % 10 == 0;
        let acl: &[&str] = if public { &["*"] } else { &[&group] };
        let body = lines.join("\n");
        let ep = if d % DOCUMENT_EVERY == 0 {
            let key = format!("kb/{d}");
            if public {
                ctx.documents.push(key.clone());
            }
            Episode::sourced(&format!("doc:kb-{d}"), body.as_bytes(), acl).version_of(&key)
        } else {
            Episode::new(&format!("doc:kb-{d}"), body.as_bytes(), acl)
        };
        if public {
            ctx.episodes.push(ep.episode_id.clone());
        }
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
    for c in 0..COMMITS {
        let ep = Episode::new(
            &format!("doc:ingest-{c}"),
            format!("The payment service reports ingest {c}.").as_bytes(),
            &["*"],
        );
        store.commit(&scope, "latency", &[ep], &[]).await.unwrap();
    }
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
        key("writer", WRITER, vec![]),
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
            // `remember_memory` writes into the served scope, for the reads timed right after a write.
            writes_here: true,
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

    // Every MCP tool the server lists is timed here or writes.
    let listed: Value = http
        .post(format!("{s}/mcp"))
        .bearer_auth(WIDE)
        .body(json!({"jsonrpc": "2.0", "id": 0, "method": "tools/list"}).to_string())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let timed: BTreeSet<&str> = PATHS.iter().filter_map(|p| p.tool).collect();
    let untimed: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .expect("tools/list lists tools")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .filter(|n| !timed.contains(n) && !WRITE_TOOLS.contains(n))
        .collect();
    assert!(
        untimed.is_empty(),
        "MCP tools that read with no latency budget here: {untimed:?}"
    );

    let mut over = vec![];
    eprintln!(
        "{:<26} {:<7} {:>8} {:>8} {:>8}   budget p50/p95",
        "path", "reader", "p50", "p95", "max"
    );
    for (reader, key) in [("wide", WIDE), ("narrow", NARROW)] {
        for path in PATHS {
            let (b50, b95) = match (rest, path.after_write) {
                (true, true) => (
                    path.p50.mul_f64(REST_SLACK).max(REST_AFTER_WRITE.0),
                    path.p95.mul_f64(REST_SLACK).max(REST_AFTER_WRITE.1),
                ),
                (true, false) => (path.p50.mul_f64(REST_SLACK), path.p95.mul_f64(REST_SLACK)),
                (false, _) => (path.p50, path.p95),
            };
            let (b50, b95) = (b50.mul_f64(slack()), b95.mul_f64(slack()));
            // A path over budget is timed again after a pause, up to TRIES times in all: a moment's contention
            // (under plain `cargo test` the rest of the suite runs beside this test) passes, a slowdown doesn't.
            for t in 1..=TRIES {
                if t > 1 {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                for j in 0..WARM {
                    call(&http, &s, key, &ctx, path, SAMPLES + j).await;
                }
                let mut took = vec![];
                for j in 0..SAMPLES {
                    took.push(call(&http, &s, key, &ctx, path, j).await);
                }
                took.sort();
                let at = |q: f64| took[((took.len() as f64 * q) as usize).min(took.len() - 1)];
                let (p50, p95) = (at(0.5), at(0.95));
                eprintln!(
                    "{:<26} {reader:<7} {:>8.1?} {:>8.1?} {:>8.1?}   {:?}/{:?}{}",
                    path.name,
                    p50,
                    p95,
                    took[took.len() - 1],
                    b50,
                    b95,
                    if t > 1 {
                        format!(" (try {t})")
                    } else {
                        "".into()
                    }
                );
                if p50 <= b50 && p95 <= b95 {
                    break;
                }
                if t == TRIES {
                    over.push(format!(
                        "{} ({reader} reader, {TRIES} tries): p50 {p50:?} (budget {b50:?}), p95 {p95:?} (budget {b95:?})",
                        path.name
                    ));
                }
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
