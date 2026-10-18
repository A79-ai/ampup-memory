//! Workspaces end to end, as a benchmark uses them: two arms' memories on one catalog and one real
//! `memstore serve` over HTTP that identifies no one (`--workspaces`).
//!
//! - `orca_blind` (goal-blind) is loaded from a corpus directory; `orca_goal` shares a corpus on main and
//!   gets the arm's own memory on a branch, `oncall`. Both are indexed and snapshotted; snapshotting an
//!   unchanged workspace again gives the same id.
//! - Trials read both side by side, each pinned to its snapshot (`x-memstore-at`, or `?at=` on an MCP URL),
//!   through `/search`, `/query`, `/episode` and MCP: each sees its own memory and nothing of the other's,
//!   nor of `acme`, an ordinary org in the same catalog. A pinned `orca_goal` read is on the snapshot's
//!   branch; a read can also select a branch now (`x-memstore-branch`).
//! - More is loaded into `orca_blind` after its snapshot: an unpinned read sees it, a pinned one doesn't, and
//!   the pinned search's hits are the ones it gave before.
//! - Refused: selecting `acme` (an org, not a workspace), a snapshot the workspace doesn't have, a snapshot on
//!   a scope with none, a write pinned to a snapshot, a workspace past its time to live; a commit past a
//!   workspace's fact cap.
//! - `workspace gc` deletes the expired workspace only. Deleting both arms leaves nothing of them: no
//!   namespace, no ledger row, none of their text in any file under the warehouse or the index location,
//!   and the server no longer serves them. `acme` is untouched and still takes commits.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use memstore::harness::corpus::{GenEpisode, GenFact};
use memstore::people::directory::{self, Change};
use memstore::server::{Options, serve_with};
use memstore::workspace::{self, Limits, Spec};
use memstore::{Episode, Fact, MAIN, Scope, Store, platform};
use serde_json::{Value, json};

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Files under `root` holding `tag`.
fn files_with(root: &Path, tag: &str) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(bytes) = std::fs::read(&p)
                && bytes.windows(tag.len()).any(|w| w == tag.as_bytes())
            {
                out.push(p);
            }
        }
    }
    out
}

/// A corpus directory as `memstore load` reads it: one episode and one fact per tag, in scope `org`.
fn corpus(dir: &Path, tags: &[&str]) -> Vec<String> {
    std::fs::create_dir_all(dir).unwrap();
    let (mut eps, mut facts, mut ids) = (String::new(), String::new(), vec![]);
    for tag in tags {
        let body = format!("incident note: {tag} checkout latency rose after the deploy");
        let ep = Episode::new("doc:pagerduty", body.as_bytes(), &["*"]);
        let g = GenEpisode {
            episode_id: ep.episode_id.clone(),
            source: "doc:pagerduty".into(),
            occurred_at: 1_790_000_000_000_000,
            scope: "org".into(),
            acl: vec!["*".into()],
            index_text: true,
            about: vec![],
            document: None,
            body,
        };
        let f = Fact::new(
            &format!("service:{tag}"),
            "symptom",
            &format!("{tag} checkout latency"),
        )
        .from_episodes(&[&ep]);
        let gf = GenFact {
            fact_id: f.fact_id.clone(),
            scope: "org".into(),
            entity: f.entity,
            predicate: f.predicate,
            value: f.value,
            valid_from: 1_790_000_000_000_000,
            valid_to: None,
            source_episodes: vec![ep.episode_id.clone()],
            supersedes: None,
            quote: None,
            unit: None,
            cite: None,
            time_basis: None,
        };
        eps.push_str(&format!("{}\n", serde_json::to_string(&g).unwrap()));
        facts.push_str(&format!("{}\n", serde_json::to_string(&gf).unwrap()));
        ids.push(ep.episode_id);
    }
    std::fs::write(dir.join("episodes.jsonl"), eps).unwrap();
    std::fs::write(dir.join("facts.jsonl"), facts).unwrap();
    ids
}

/// A memory committed straight to `scope` on `branch`: an episode and a fact carrying `tag`.
async fn seed(store: &Store, scope: &Scope, branch: &str, tag: &str) -> String {
    let ep = Episode::new(
        "doc:pagerduty",
        format!("incident note: {tag} checkout latency").as_bytes(),
        &["*"],
    );
    let f = Fact::new(
        &format!("service:{tag}"),
        "symptom",
        &format!("{tag} checkout latency"),
    )
    .from_episodes(&[&ep]);
    store
        .commit_on(scope, branch, "test", std::slice::from_ref(&ep), &[f])
        .await
        .unwrap();
    ep.episode_id
}

static CLIENT: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(reqwest::Client::new);

/// A POST with these headers: the status and the answer.
async fn post(url: &str, headers: &[(&str, &str)], body: Value) -> (u16, String) {
    let mut r = CLIENT.post(url).body(body.to_string());
    for (k, v) in headers {
        r = r.header(*k, *v);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

/// `/search` for "checkout latency" (all of history, 50 hits) as a trial with these headers: the hits'
/// fact ids and values, or the refusal.
async fn search(s: &str, headers: &[(&str, &str)]) -> Result<Vec<(String, String)>, (u16, String)> {
    let (status, body) = post(
        &format!("{s}/search"),
        headers,
        json!({"data": [[0, "checkout latency", 50, -1]]}),
    )
    .await;
    if status != 200 {
        return Err((status, body));
    }
    let v: Value = serde_json::from_str(&body).unwrap();
    Ok(v["data"][0][1]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h["fact_id"].as_str().unwrap().to_string(),
                h["value"].as_str().unwrap().to_string(),
            )
        })
        .collect())
}

fn values(hits: &[(String, String)]) -> String {
    hits.iter()
        .map(|(_, v)| v.as_str())
        .collect::<Vec<_>>()
        .join(" | ")
}

#[tokio::test(flavor = "multi_thread")]
async fn two_workspaces_are_loaded_snapshotted_served_side_by_side_and_deleted() {
    // Its index location is set in the environment (below), which no other test may see.
    if !crate::own_process(
        "workspaces::two_workspaces_are_loaded_snapshotted_served_side_by_side_and_deleted",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let warehouse = dir.path().join("warehouse");
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&warehouse).unwrap();
    // The index lives under this test's directory, so its files are checked too. Set before any store.
    unsafe {
        std::env::set_var("MEMSTORE_INDEX_URI", &index_dir);
        std::env::remove_var("MEMSTORE_CALLER_IDENTITY");
        std::env::remove_var("MEMSTORE_SERVE_WORKSPACES");
    }
    let roots = [warehouse.as_path(), index_dir.as_path()];
    let in_files =
        |tag: &str| -> Vec<PathBuf> { roots.iter().flat_map(|r| files_with(r, tag)).collect() };
    let catalog = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let owner = memstore::people::cli::owner();

    // An ordinary org in the same catalog: never reachable by selecting it on this server.
    directory::apply(
        &store,
        &owner,
        &Change::CreateOrg {
            org: "acme".into(),
            admin: None,
            auth0_org: None,
        },
    )
    .await
    .unwrap();
    let acme = Scope::org("acme").unwrap();
    seed(&store, &acme, MAIN, "zeppelin").await;

    // The goal-blind arm, loaded from a corpus directory into its own workspace.
    workspace::create(&store, &owner, "orca_blind", Spec::default(), None)
        .await
        .unwrap();
    let blind = Scope::org("orca_blind").unwrap();
    let blind_eps = corpus(&dir.path().join("blind"), &["tangerine", "marmalade"]);
    let loaded = memstore::harness::corpus::load_into(
        &store,
        &dir.path().join("blind"),
        100,
        None,
        Some("orca_blind"),
        MAIN,
        false,
    )
    .await
    .unwrap();
    assert!(loaded.contains("loaded 2 episodes and 2 facts"), "{loaded}");
    // A corpus scope with no counterpart in a workspace is refused, not loaded somewhere else.
    std::fs::create_dir_all(dir.path().join("user")).unwrap();
    std::fs::write(
        dir.path().join("user/episodes.jsonl"),
        std::fs::read_to_string(dir.path().join("blind/episodes.jsonl"))
            .unwrap()
            .replace("\"scope\":\"org\"", "\"scope\":\"user:bob\""),
    )
    .unwrap();
    let wrong = memstore::harness::corpus::load_into(
        &store,
        &dir.path().join("user"),
        100,
        None,
        Some("orca_blind"),
        MAIN,
        false,
    )
    .await;
    assert!(
        format!("{:#}", wrong.unwrap_err()).contains("can't go into workspace orca_blind"),
        "a user scope must not load into a workspace"
    );

    // The goal arm: the shared corpus on main, the arm's own memory on its branch.
    workspace::create(&store, &owner, "orca_goal", Spec::default(), None)
        .await
        .unwrap();
    let goal = Scope::org("orca_goal").unwrap();
    corpus(&dir.path().join("goal"), &["walrus"]);
    memstore::harness::corpus::load_into(
        &store,
        &dir.path().join("goal"),
        100,
        None,
        Some("orca_goal"),
        MAIN,
        false,
    )
    .await
    .unwrap();
    workspace::branch(&store, "test", "orca_goal", "oncall")
        .await
        .unwrap();
    let quokka_ep = seed(&store, &goal, "oncall", "quokka").await;
    assert!(
        workspace::branch(&store, "test", "orca_goal", "bad@name")
            .await
            .is_err(),
        "a branch name holding '@' must be refused"
    );

    for scope in [&blind, &goal] {
        memstore::search::update(&store, scope).await.unwrap();
        memstore::search::passages::update(&store, scope)
            .await
            .unwrap();
    }
    let snap_blind = workspace::snapshot(&store, "test", "orca_blind", MAIN, Some("goal-blind"))
        .await
        .unwrap();
    let snap_goal = workspace::snapshot(&store, "test", "orca_goal", "oncall", Some("oncall"))
        .await
        .unwrap();
    let again = workspace::snapshot(&store, "test", "orca_blind", MAIN, None)
        .await
        .unwrap();
    assert_eq!(
        again.id, snap_blind.id,
        "an unchanged workspace snapshots to the same id"
    );
    assert!(
        workspace::snapshot(&store, "test", "orca_blind", "nope", None)
            .await
            .is_err(),
        "a snapshot of a branch the workspace doesn't have must be refused"
    );
    let shown = workspace::show(&store, "orca_goal").await.unwrap();
    assert_eq!(shown["snapshots"][0]["id"], json!(snap_goal.id), "{shown}");
    assert!(
        shown["scopes"]["org:orca_goal"]["branches"]["oncall"].is_array(),
        "{shown}"
    );
    assert_eq!(
        shown["scopes"]["org:orca_goal"]["facts"],
        json!(2),
        "{shown}"
    );

    // A capped workspace refuses a write past its cap; an expired one isn't served and gc deletes it.
    workspace::create(
        &store,
        &owner,
        "capped",
        Spec {
            limits: Limits {
                max_facts: Some(2),
                ..Default::default()
            },
            ..Default::default()
        },
        None,
    )
    .await
    .unwrap();
    let capped = Scope::org("capped").unwrap();
    seed(&store, &capped, MAIN, "one").await;
    seed(&store, &capped, MAIN, "two").await;
    let ep = Episode::new("doc:pagerduty", b"three", &["*"]);
    let over = store
        .commit(
            &capped,
            "test",
            std::slice::from_ref(&ep),
            &[Fact::new("service:three", "symptom", "three").from_episodes(&[&ep])],
        )
        .await;
    assert!(
        format!("{:#}", over.unwrap_err()).contains("capped at 2 facts"),
        "a commit past the fact cap must be refused"
    );
    workspace::create(
        &store,
        &owner,
        "stale",
        Spec {
            expires_at: Some(chrono::Utc::now().timestamp_micros() - 1),
            ..Default::default()
        },
        None,
    )
    .await
    .unwrap();

    // One server, no sign-in, serving workspaces side by side.
    let port = free_port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec!["acme".into()],
        Options {
            catalog: Some(catalog.clone()),
            workspaces: true,
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while reqwest::get(s).await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let blind_at = [
        ("x-memstore-org", "orca_blind"),
        ("x-memstore-at", snap_blind.id.as_str()),
    ];
    let goal_at = [
        ("x-memstore-org", "orca_goal"),
        ("x-memstore-at", snap_goal.id.as_str()),
    ];
    let blind_hits = search(s, &blind_at).await.unwrap();
    let seen = values(&blind_hits);
    for want in ["tangerine", "marmalade"] {
        assert!(seen.contains(want), "orca_blind pinned: {seen}");
    }
    for foreign in ["walrus", "quokka", "zeppelin"] {
        assert!(
            !seen.contains(foreign),
            "orca_blind pinned leaked {foreign}: {seen}"
        );
    }
    let seen = values(&search(s, &goal_at).await.unwrap());
    for want in ["walrus", "quokka"] {
        assert!(
            seen.contains(want),
            "orca_goal pinned (branch oncall): {seen}"
        );
    }
    for foreign in ["tangerine", "marmalade", "zeppelin"] {
        assert!(
            !seen.contains(foreign),
            "orca_goal pinned leaked {foreign}: {seen}"
        );
    }
    // The same workspace now: main without the branch, and the branch selected by name.
    let seen = values(&search(s, &[("x-memstore-org", "orca_goal")]).await.unwrap());
    assert!(
        seen.contains("walrus") && !seen.contains("quokka"),
        "orca_goal main: {seen}"
    );
    let seen = values(
        &search(
            s,
            &[
                ("x-memstore-org", "orca_goal"),
                ("x-memstore-branch", "oncall"),
            ],
        )
        .await
        .unwrap(),
    );
    assert!(seen.contains("quokka"), "orca_goal oncall: {seen}");

    // Typed query, episode read and MCP, pinned the same way.
    let (status, body) = post(
        &format!("{s}/query"),
        &goal_at,
        json!({"data": [[0, {"find": "facts", "time": "all", "limit": 100}]]}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("quokka") && !body.contains("tangerine"),
        "{body}"
    );
    let (status, body) = post(
        &format!("{s}/episode"),
        &goal_at,
        json!({"data": [[0, quokka_ep]]}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("quokka checkout latency"), "{body}");
    let (_, body) = post(
        &format!("{s}/episode"),
        &blind_at,
        json!({"data": [[0, quokka_ep]]}),
    )
    .await;
    assert!(
        !body.contains("quokka"),
        "another workspace's episode: {body}"
    );
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "search_memory", "arguments": {"query": "checkout latency", "k": 50}}});
    let (status, body) = post(
        &format!("{s}/mcp?org=orca_blind&at={}", snap_blind.id),
        &[("accept", "application/json, text/event-stream")],
        call.clone(),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("tangerine") && !body.contains("walrus") && !body.contains("zeppelin"),
        "{body}"
    );

    // More memory after the snapshot: an unpinned read sees it, the pinned one doesn't, and gives the
    // hits it gave before.
    let late = blind_eps.len();
    seed(&store, &blind, MAIN, "xylophone").await;
    memstore::search::update(&store, &blind).await.unwrap();
    // The server reads at most a second behind other writers.
    let waited = Instant::now();
    loop {
        let now = values(
            &search(s, &[("x-memstore-org", "orca_blind")])
                .await
                .unwrap(),
        );
        if now.contains("xylophone") {
            break;
        }
        assert!(
            waited.elapsed() < Duration::from_secs(15),
            "unpinned after a later load: {now}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let pinned = search(s, &blind_at).await.unwrap();
    assert!(
        !values(&pinned).contains("xylophone"),
        "pinned after a later load: {}",
        values(&pinned)
    );
    let ids = |h: &[(String, String)]| {
        let mut v: Vec<String> = h.iter().map(|(id, _)| id.clone()).collect();
        v.sort();
        v
    };
    assert_eq!(
        ids(&pinned),
        ids(&blind_hits),
        "pinned hits changed ({late} episodes loaded)"
    );

    // Refusals.
    let err = search(s, &[("x-memstore-org", "acme")]).await.unwrap_err();
    assert_eq!(err.0, 403, "an org that isn't a workspace: {err:?}");
    let err = search(
        s,
        &[
            ("x-memstore-org", "orca_blind"),
            ("x-memstore-at", "snap_0000000000000000"),
        ],
    )
    .await
    .unwrap_err();
    assert_eq!(err.0, 400, "an unknown snapshot: {err:?}");
    let err = search(
        s,
        &[
            ("x-memstore-org", "orca_blind"),
            ("x-memstore-at", snap_goal.id.as_str()),
        ],
    )
    .await
    .unwrap_err();
    assert_eq!(err.0, 400, "another workspace's snapshot: {err:?}");
    let err = search(s, &[("x-memstore-at", snap_blind.id.as_str())])
        .await
        .unwrap_err();
    assert_eq!(
        err.0, 400,
        "a snapshot on the served scope, which has none: {err:?}"
    );
    let err = search(s, &[("x-memstore-org", "stale")]).await.unwrap_err();
    assert_eq!(err.0, 403, "a workspace past its time to live: {err:?}");
    let (status, body) = post(
        &format!("{s}/remember"),
        &blind_at,
        json!({"source": "notes", "body": "a pinned write"}),
    )
    .await;
    assert_eq!(status, 400, "a write pinned to a snapshot: {body}");

    // gc deletes the expired workspace and nothing else.
    let gone = workspace::gc(&store, &owner).await.unwrap();
    assert_eq!(gone.len(), 1, "{gone:?}");
    assert!(gone[0].contains("stale"), "{gone:?}");
    let listed: Vec<String> = workspace::list(&store)
        .await
        .unwrap()
        .iter()
        .map(|w| w["workspace"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(listed, ["capped", "orca_blind", "orca_goal"]);

    // Deleting an org that isn't a workspace this way is refused; deleting needs the name repeated.
    assert!(
        workspace::delete(&store, &owner, "acme", Some("acme"))
            .await
            .is_err()
    );
    assert!(
        workspace::delete(&store, &owner, "orca_blind", None)
            .await
            .is_err()
    );

    // Delete both arms: nothing of them is left.
    for ws in ["orca_blind", "orca_goal"] {
        workspace::delete(&store, &owner, ws, Some(ws))
            .await
            .unwrap();
        assert!(
            store.org_namespaces(ws).await.unwrap().is_empty(),
            "{ws}: namespaces left"
        );
        assert!(
            store
                .ledger_rows(&Scope::org(ws).unwrap())
                .await
                .unwrap()
                .is_empty(),
            "{ws}: ledger rows left"
        );
        assert!(
            !index_dir.join(Scope::org(ws).unwrap().namespace()).exists(),
            "{ws}: index left"
        );
    }
    for tag in ["tangerine", "marmalade", "walrus", "quokka", "xylophone"] {
        assert_eq!(in_files(tag), Vec::<PathBuf>::new(), "{tag} left in files");
    }
    // Refused once the server's directory catches up (at most a second behind).
    let waited = Instant::now();
    loop {
        let err = search(s, &blind_at).await.unwrap_err();
        if err.0 == 403 {
            break;
        }
        assert!(
            waited.elapsed() < Duration::from_secs(15),
            "a deleted workspace: {err:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // acme kept its memory through the ledger rewrite, and still takes commits.
    let who = memstore::Principal::new("bob", &["acme"]);
    let before: Vec<String> = store
        .read(&acme, &who, None)
        .await
        .unwrap()
        .into_iter()
        .map(|f| f.value)
        .collect();
    assert!(before.iter().any(|v| v.contains("zeppelin")), "{before:?}");
    seed(&store, &acme, MAIN, "yak").await;
    let after: Vec<String> = store
        .read(&acme, &who, None)
        .await
        .unwrap()
        .into_iter()
        .map(|f| f.value)
        .collect();
    assert!(after.iter().any(|v| v.contains("yak")), "{after:?}");
    assert!(after.iter().any(|v| v.contains("zeppelin")), "{after:?}");
}
