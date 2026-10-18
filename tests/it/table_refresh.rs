//! A server's cached tables follow every way they change underneath it, end to end on a real `memstore serve`
//! over HTTP and a local catalog. A refresh after appends reads only the manifests added since the cached
//! snapshot; anything else (a purge's rewrite, expired snapshots) reads the table in full. Each step changes
//! the tables while the server holds them cached, then reads every episode back through `/episode`:
//!
//! - writes through the server, and a forget, are read on the very next read;
//! - another writer's commits, one manifest each, all show once the server refreshes;
//! - a purge rewrites the tables (a new table at the same location, with no history in common): what it kept
//!   still reads, what it removed doesn't;
//! - offboarding forgets the writer: a rewrite removing rows that nothing else hides (a retraction already
//!   hides what a purge removes), so a refresh that kept the cached snapshot's files would still read them;
//! - snapshot expiry drops the snapshot the server cached: the next refresh still sees every commit;
//! - after each of those, a write through the server is read on the next read again.
//!
//! With `MEMSTORE_CHECK_PLAN` (CI's test run) every refresh that read only the new manifests is also checked
//! against a full plan of the table.

use std::time::{Duration, Instant};

use memstore::auth::{self, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{AclTarget, Episode, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const READER: &str = "msk_reader_for_table_refresh";
const WRITER: &str = "msk_writer_for_table_refresh";

static CLIENT: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(reqwest::Client::new);

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// An episode readable by everyone, its body carrying `marker`.
fn episode(marker: &str) -> Episode {
    Episode::new(
        &format!("doc:{marker}"),
        format!("The billing service noted {marker}.").as_bytes(),
        &["*"],
    )
}

/// An MCP tool call as the writer: its text, which must not be an error.
async fn tool(s: &str, name: &str, arguments: Value) -> String {
    let reply: Value = CLIENT
        .post(format!("{s}/mcp"))
        .bearer_auth(WRITER)
        .body(
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                   "params": {"name": name, "arguments": arguments}})
            .to_string(),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        reply.get("error").is_none() && reply["result"]["isError"] != json!(true),
        "{name}: {reply}"
    );
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string()
}

/// `remember_memory` through the server: the episode id it answered with.
async fn remember(s: &str, marker: &str) -> String {
    let text = tool(
        s,
        "remember_memory",
        json!({"source": format!("note:{marker}"), "body": format!("The billing service noted {marker}.")}),
    )
    .await;
    text.split("as episode ")
        .nth(1)
        .and_then(|t| t.split(',').next())
        .unwrap_or_else(|| panic!("no episode id in {text}"))
        .to_string()
}

/// Whether the reader reads episode `id` through `/episode`, and finds `marker` in it.
async fn reads(s: &str, id: &str, marker: &str) -> bool {
    let r = CLIENT
        .post(format!("{s}/episode"))
        .bearer_auth(READER)
        .body(json!({"calls": [[id]]}).to_string())
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    let reply: Value = r.json().await.unwrap();
    assert_eq!(status, 200, "{id}: {reply}");
    assert!(reply["replies"][0].get("error").is_none(), "{id}: {reply}");
    reply.to_string().contains(marker)
}

/// How many episodes the reader sees, as `/browse` counts them from the episodes table's rows (an episode whose
/// body is gone but whose row a stale read kept still counts).
async fn visible(s: &str) -> u64 {
    let reply: Value = CLIENT
        .post(format!("{s}/browse"))
        .bearer_auth(READER)
        .body(json!({"op": "ls", "path": []}).to_string())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    reply["children"]
        .as_array()
        .and_then(|c| c.iter().find(|c| c["name"] == "sources"))
        .and_then(|c| c["count"].as_u64())
        .unwrap_or_else(|| panic!("no sources count in {reply}"))
}

/// What the reader must read, and what it must not.
#[derive(Default)]
struct Expect {
    present: Vec<(String, String)>,
    gone: Vec<(String, String)>,
}

impl Expect {
    fn add(&mut self, id: String, marker: &str) {
        self.present.push((id, marker.to_string()));
    }

    fn drop(&mut self, id: &str) {
        let at = self.present.iter().position(|(i, _)| i == id).unwrap();
        let e = self.present.remove(at);
        self.gone.push(e);
    }

    /// Every episode reads as expected: on this read (`wait` zero), or once the server's cache refreshes on its
    /// own, within `wait`.
    async fn check(&self, s: &str, step: &str, wait: Duration) {
        let started = Instant::now();
        loop {
            let mut wrong = vec![];
            for (id, m) in &self.present {
                if !reads(s, id, m).await {
                    wrong.push(format!("{m} missing"));
                }
            }
            for (id, m) in &self.gone {
                if reads(s, id, m).await {
                    wrong.push(format!("{m} still read"));
                }
            }
            let seen = visible(s).await;
            if seen != self.present.len() as u64 {
                wrong.push(format!("{seen} episodes seen, not {}", self.present.len()));
            }
            if wrong.is_empty() {
                return;
            }
            assert!(started.elapsed() < wait, "{step}: read wrong: {wrong:?}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

const NOW: Duration = Duration::ZERO;
/// Past the server's staleness window, for changes made by another writer, which it learns of on a refresh.
const REFRESH: Duration = Duration::from_secs(30);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cached_tables_follow_appends_rewrites_and_expiry_underneath_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let scope = Scope::Org;
    // Another writer, as another process on the same catalog would be: its own store and its own cache. (A
    // local catalog is one process's, so the two share it here, as two processes share a REST catalog.)
    let catalog = platform::local_dir(dir.path()).await.unwrap();
    let index = dir.path().join("index").display().to_string();
    let other = Store::new(catalog.clone()).with_index_base(index.clone());
    other.ensure_scope(&scope).await.unwrap();
    let mut expect = Expect::default();
    // Every episode written through the server, by the writer.
    let mut written = vec![];
    for n in 0..3 {
        let m = format!("seed-{n}");
        let ep = episode(&m);
        expect.add(ep.episode_id.clone(), &m);
        other.commit(&scope, "other", &[ep], &[]).await.unwrap();
    }

    let key = |id: &str, key: &str| {
        json!({"id": id, "sha256": auth::hex(&sha2::Sha256::digest(key.as_bytes())),
               "user": format!("{id}@refresh.test"), "groups": [], "admin": false})
    };
    let keys = json!([key("reader", READER), key("writer", WRITER)]);
    let port = free_port();
    tokio::spawn(serve_with(
        port,
        scope.clone(),
        vec![],
        Options {
            catalog: Some(catalog),
            token_auth: Some(TokenAuth::new(Some(&keys.to_string()), None).unwrap()),
            index_base: Some(index),
            writes_here: true,
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let up = Instant::now();
    while CLIENT.get(format!("{s}/healthz")).send().await.is_err() {
        assert!(up.elapsed() < Duration::from_secs(60), "never served");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    expect.check(&s, "first read", NOW).await;

    // Writes through the server, then a forget: each read on the next read.
    for n in 0..3 {
        let m = format!("written-{n}");
        let id = remember(&s, &m).await;
        written.push(id.clone());
        expect.add(id, &m);
        expect.check(&s, &format!("after writing {m}"), NOW).await;
    }
    let forgotten = expect.present.last().unwrap().0.clone();
    tool(&s, "forget_memory", json!({"episode_id": forgotten})).await;
    expect.drop(&forgotten);
    expect.check(&s, "after a forget", NOW).await;

    // Another writer's commits, a manifest each, between two refreshes of the server.
    for n in 0..20 {
        let m = format!("other-{n}");
        let ep = episode(&m);
        expect.add(ep.episode_id.clone(), &m);
        other.commit(&scope, "other", &[ep], &[]).await.unwrap();
    }
    expect
        .check(&s, "after another writer's commits", REFRESH)
        .await;

    // A purge: the retraction first (an append the server reads), then the rewrite under the cached tables.
    let purged = expect.present[1].0.clone();
    other
        .retract_episodes(&scope, "other", &AclTarget::Episode(purged.clone()))
        .await
        .unwrap();
    expect.drop(&purged);
    expect.check(&s, "after a retraction", REFRESH).await;
    let done = other.purge_retracted_in(&scope.namespace()).await.unwrap();
    assert_eq!(done.episodes, 1, "the purge removed the retracted episode");
    let m = "after-purge";
    let id = remember(&s, m).await;
    written.push(id.clone());
    expect.add(id, m);
    expect
        .check(&s, "after a purge rewrote the tables", NOW)
        .await;
    let m = "after-purge-2";
    let id = remember(&s, m).await;
    written.push(id.clone());
    expect.add(id, m);
    expect.check(&s, "a write after the purge", NOW).await;

    // Offboarding forgets the writer: every episode they wrote goes from the tables, nothing hides it besides.
    let done = other
        .forget_in(&scope.namespace(), "writer@refresh.test")
        .await
        .unwrap();
    assert_eq!(done.episodes, written.len(), "the writer's episodes went");
    for id in &written {
        if expect.present.iter().any(|(i, _)| i == id) {
            expect.drop(id);
        }
    }
    expect
        .check(&s, "after offboarding rewrote the tables", REFRESH)
        .await;
    let m = "after-offboarding";
    expect.add(remember(&s, m).await, m);
    expect.check(&s, "a write after offboarding", NOW).await;

    // Snapshot expiry: commits the server hasn't read, then every snapshot but the newest expired, the one
    // the server cached among them.
    for n in 0..3 {
        let m = format!("expiring-{n}");
        let ep = episode(&m);
        expect.add(ep.episode_id.clone(), &m);
        other.commit(&scope, "other", &[ep], &[]).await.unwrap();
    }
    other.maintain(&scope, 1).await.unwrap();
    expect.check(&s, "after snapshot expiry", REFRESH).await;
    let m = "after-expiry";
    expect.add(remember(&s, m).await, m);
    expect.check(&s, "a write after snapshot expiry", NOW).await;
}
