//! Several servers on one catalog, writing the directory at once. Two `memstore serve`s share a local
//! catalog (as replicas behind one load balancer share a bucket), and the operator's admin key drives both
//! over HTTP at the same time.
//!
//! The rule (README, "Several servers on one catalog"): a directory change is planned against the
//! directory as it is when it commits. If another server committed first, the change is re-read and
//! re-planned before it is tried again, so a change that no longer holds (a key name taken meanwhile) is
//! refused to its caller rather than committed. Nothing a caller was told succeeded is lost; no name, key or
//! team is ever made twice; a revoked key is refused by every server within the key cache's TTL; and a
//! folded snapshot of the log loads to the same directory as replaying the whole log.

use std::sync::Arc;
use std::time::{Duration, Instant};

use memstore::auth::{self, TokenAuth};
use memstore::people::directory::{self, Actor, Change};
use memstore::server::{Options, serve_with};
use memstore::{Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const ADMIN_KEY: &str = "msk_platform_admin_for_replicas";
/// The deployment's key that is not an admin key: it may not snapshot or check the directory.
const VIEWER_KEY: &str = "msk_platform_viewer_for_replicas";
/// How long a server may keep taking a key after it was revoked through another server (the servers'
/// key cache), plus slack for a loaded test machine.
const KEY_TTL: Duration = Duration::from_secs(5);
const SLACK: Duration = Duration::from_millis(1500);

static CLIENT: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(reqwest::Client::new);

struct Env {
    catalog: Arc<dyn iceberg::Catalog>,
    store: Store,
    _dir: tempfile::TempDir,
}

/// Servers write a snapshot of the directory every this many changes (`MEMSTORE_DIRECTORY_SNAPSHOT_EVERY`),
/// so every flow here also runs with snapshots written while others commit.
const SNAPSHOT_EVERY: &str = "7";

/// A local catalog with org `acme`.
async fn catalog() -> Env {
    static ENV: std::sync::Once = std::sync::Once::new();
    // SAFETY: set once, before any server of this process (one of these tests alone) starts, and never changed.
    ENV.call_once(|| unsafe {
        std::env::set_var("MEMSTORE_DIRECTORY_SNAPSHOT_EVERY", SNAPSHOT_EVERY)
    });
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let owner = Actor {
        user: "owner".into(),
        superuser: true,
        ..Default::default()
    };
    let create = Change::CreateOrg {
        org: "acme".into(),
        admin: Some("alice@acme.com".into()),
    };
    directory::apply(&store, &owner, &create).await.unwrap();
    Env {
        catalog,
        store,
        _dir: dir,
    }
}

/// A server on `catalog`, its own process state (store, caches) and port, taking the operator's key.
async fn serve(catalog: &Arc<dyn iceberg::Catalog>) -> String {
    let sha = |k: &str| auth::hex(&sha2::Sha256::digest(k.as_bytes()));
    let keys = json!([
        {"id": "platform", "user": "svc:platform", "admin": true, "sha256": sha(ADMIN_KEY)},
        {"id": "viewer", "user": "svc:viewer", "admin": false, "sha256": sha(VIEWER_KEY)}
    ]);
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            catalog: Some(catalog.clone()),
            token_auth: Some(TokenAuth::new(Some(&keys.to_string()), None).unwrap()),
            ..Default::default()
        },
    ));
    let server = format!("http://127.0.0.1:{port}");
    let up = Instant::now();
    while reqwest::get(&server).await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    server
}

/// A directory change through `/admin` as the operator: the status and the answer.
async fn admin(server: &str, change: &Value) -> (u16, Value) {
    let r = CLIENT
        .post(format!("{server}/admin"))
        .bearer_auth(ADMIN_KEY)
        .body(change.to_string())
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

async fn admin_ok(server: &str, change: &Value) -> Value {
    let (status, body) = admin(server, change).await;
    assert_eq!(status, 200, "{change}: {body}");
    body
}

/// `/admin show` of `org` as `server` sees it, without when keys were last used (a server's own record).
async fn view(server: &str, org: &str) -> Value {
    let mut v = admin_ok(server, &json!({"op": "show", "org": org})).await["view"].take();
    if let Some(keys) = v["keys"].as_object_mut() {
        for k in keys.values_mut() {
            k.as_object_mut().unwrap().remove("last_used_at");
        }
    }
    v
}

/// Wait until `server` shows `org` as `want` says.
async fn eventually_view(server: &str, org: &str, want: impl Fn(&Value) -> bool) -> Value {
    let t = Instant::now();
    loop {
        let v = view(server, org).await;
        if want(&v) {
            return v;
        }
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "{server} never showed what was expected: {v}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn new_key(tag: &str) -> String {
    format!("msk_{}{tag}", uuid::Uuid::new_v4().simple())
}

fn create_key(name: &str, key: &str) -> Value {
    json!({"op": "create_key", "org": "acme", "name": name, "team": null, "role": "reader", "key": key})
}

/// `/me` with a service key: 200 while the key is taken, 401 once refused.
async fn me(server: &str, key: &str) -> u16 {
    CLIENT
        .get(format!("{server}/me"))
        .bearer_auth(key)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_creates_from_two_servers_all_land() {
    // `catalog` sets the snapshot cadence in the environment, which no other test may see.
    if !crate::own_process("directory_replicas::concurrent_creates_from_two_servers_all_land") {
        return;
    }
    let env = catalog().await;
    let (a, b) = (serve(&env.catalog).await, serve(&env.catalog).await);

    // Both servers take a burst of creates at once: keys and teams, every one distinct.
    let mut calls = vec![];
    for (i, s) in [&a, &b].into_iter().enumerate() {
        for n in 0..12 {
            let key = create_key(&format!("k{i}_{n}"), &new_key("burst"));
            calls.push((s.clone(), key));
        }
        for n in 0..6 {
            let team = json!({"op": "create_team", "org": "acme", "team": format!("t{i}_{n}")});
            calls.push((s.clone(), team));
        }
    }
    let answers =
        futures::future::join_all(calls.iter().map(|(s, c)| async move { admin(s, c).await }))
            .await;
    for ((_, c), (status, body)) in calls.iter().zip(&answers) {
        assert_eq!(*status, 200, "{c}: {body}");
    }

    // Every one of them is in the directory, as both servers see it, and nothing was made twice.
    let all = |v: &Value| {
        let keys = v["keys"].as_object().map_or(0, |k| k.len());
        let teams = v["teams"].as_object().map_or(0, |t| t.len());
        keys == 24 && teams == 12
    };
    let va = eventually_view(&a, "acme", all).await;
    let vb = eventually_view(&b, "acme", all).await;
    assert_eq!(va, vb);
    let events = env.store.directory_events().await.unwrap();
    let creates = events.iter().filter(|e| e.op == "key.create").count();
    let teams = events.iter().filter(|e| e.op == "team.create").count();
    assert_eq!((creates, teams), (24, 12), "{events:?}");
    // Changes apply in the order they were committed: no two share a time.
    let mut ats: Vec<i64> = events.iter().map(|e| e.at).collect();
    ats.dedup();
    assert_eq!(ats.len(), events.len(), "two changes share a time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn the_same_name_created_on_two_servers_at_once_is_made_once() {
    // `catalog` sets the snapshot cadence in the environment, which no other test may see.
    if !crate::own_process(
        "directory_replicas::the_same_name_created_on_two_servers_at_once_is_made_once",
    ) {
        return;
    }
    let env = catalog().await;
    let (a, b) = (serve(&env.catalog).await, serve(&env.catalog).await);

    // For each name, two callers on each server race to create it, each with a key of their own.
    let names: Vec<String> = (0..10).map(|n| format!("race{n}")).collect();
    let mut calls = vec![];
    for name in &names {
        for s in [&a, &b, &a, &b] {
            let key = new_key("race");
            calls.push((s.clone(), name.clone(), key.clone(), create_key(name, &key)));
        }
    }
    // And teams: two callers race to create each.
    for n in 0..4 {
        for s in [&a, &b] {
            let team = json!({"op": "create_team", "org": "acme", "team": format!("same{n}")});
            calls.push((s.clone(), format!("team same{n}"), String::new(), team));
        }
    }
    // And one key, under two names on two servers: one key is one service account.
    let shared = new_key("shared");
    calls.push((
        a.clone(),
        "twin_a".into(),
        shared.clone(),
        create_key("twin_a", &shared),
    ));
    calls.push((
        b.clone(),
        "twin_b".into(),
        shared.clone(),
        create_key("twin_b", &shared),
    ));
    let answers = futures::future::join_all(
        calls
            .iter()
            .map(|(s, _, _, c)| async move { admin(s, c).await }),
    )
    .await;

    // Exactly one caller per name succeeds; every other one is refused, and told why.
    let mut winners = std::collections::BTreeMap::<String, Vec<String>>::new();
    for ((_, name, key, c), (status, body)) in calls.iter().zip(&answers) {
        let what = if name.starts_with("twin_") {
            "twin".to_string()
        } else {
            name.clone()
        };
        match status {
            200 => winners.entry(what).or_default().push(key.clone()),
            403 => {
                let error = body["error"].as_str().unwrap_or_default();
                let why = if what == "twin" {
                    "that key is already in use"
                } else if name.starts_with("team ") {
                    "already exists"
                } else {
                    "already has a key"
                };
                assert!(
                    error.contains(why),
                    "{c}: refused for another reason: {body}"
                );
            }
            _ => panic!("{c}: {status} {body}"),
        }
    }
    for name in names
        .iter()
        .cloned()
        .chain((0..4).map(|n| format!("team same{n}")))
        .chain(["twin".to_string()])
    {
        let won = winners.get(&name).map_or(0, |w| w.len());
        assert_eq!(won, 1, "{name}: {won} callers were told they made it");
    }

    // The log holds each name once, and the winner's key is the one both servers take.
    let events = env.store.directory_events().await.unwrap();
    for name in &names {
        let made = events
            .iter()
            .filter(|e| e.op == "key.create")
            .filter(|e| {
                e.detail
                    .as_deref()
                    .unwrap_or("")
                    .contains(&format!("\"name\":\"{name}\""))
            })
            .count();
        assert_eq!(made, 1, "{name} was created {made} times: {events:?}");
        let key = &winners[name][0];
        for s in [&a, &b] {
            assert_eq!(me(s, key).await, 200, "{name}'s key on {s}");
        }
    }
    let teams = events.iter().filter(|e| e.op == "team.create").count();
    assert_eq!(teams, 4, "{events:?}");
    for s in [&a, &b] {
        assert_eq!(
            me(s, &shared).await,
            200,
            "the shared key names one account"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_key_revoked_on_one_server_is_refused_on_both_within_the_ttl() {
    // `catalog` sets the snapshot cadence in the environment, which no other test may see.
    if !crate::own_process(
        "directory_replicas::a_key_revoked_on_one_server_is_refused_on_both_within_the_ttl",
    ) {
        return;
    }
    let env = catalog().await;
    let (a, b) = (serve(&env.catalog).await, serve(&env.catalog).await);
    let key = new_key("revoked");
    admin_ok(&a, &create_key("doomed", &key)).await;

    // Both servers take the key, and keep it in their caches.
    for s in [&a, &b] {
        let t = Instant::now();
        while me(s, &key).await != 200 {
            assert!(t.elapsed() < KEY_TTL + SLACK, "{s} never took the new key");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    // The key is in use on both servers while it is revoked through the second one.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let users: Vec<_> = [a.clone(), b.clone()]
        .into_iter()
        .map(|s| {
            let (key, stop) = (key.clone(), stop.clone());
            tokio::spawn(async move {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    me(&s, &key).await;
                }
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(300)).await;
    admin_ok(
        &b,
        &json!({"op": "revoke_key", "org": "acme", "name": "doomed"}),
    )
    .await;
    let revoked = Instant::now();

    // From the revoke's answer on, each server refuses it within the TTL, and from then on for good.
    for s in [&a, &b] {
        while me(s, &key).await != 401 {
            assert!(
                revoked.elapsed() < KEY_TTL + SLACK,
                "{s} still takes the key {:?} after it was revoked",
                revoked.elapsed()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for u in users {
        u.await.unwrap();
    }
    for _ in 0..5 {
        for s in [&a, &b] {
            assert_eq!(me(s, &key).await, 401, "{s} took the revoked key again");
        }
    }
    // Revoking it again through the other server is refused: there is nothing left to revoke.
    let (status, body) = admin(
        &a,
        &json!({"op": "revoke_key", "org": "acme", "name": "doomed"}),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("has no key doomed"),
        "{body}"
    );
}

/// `/admin {"op": "check_directory"}` on `server`.
async fn check(server: &str) -> Value {
    admin_ok(server, &json!({"op": "check_directory"})).await
}

/// Every org's view on `server`.
async fn views(server: &str) -> Value {
    let orgs = admin_ok(server, &json!({"op": "show"})).await["view"].clone();
    let mut out = serde_json::Map::new();
    for o in orgs.as_array().unwrap() {
        let o = o.as_str().unwrap();
        out.insert(o.into(), view(server, o).await);
    }
    Value::Object(out)
}

/// Wait until `server` shows every org as `want` (each server reads others' changes within a second).
async fn same_views(server: &str, want: &Value) {
    let t = Instant::now();
    loop {
        let got = views(server).await;
        if &got == want {
            return;
        }
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "{server} shows {got}, not {want}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_fresh_server_loads_a_snapshot_and_the_changes_after_it_as_the_whole_log() {
    // `catalog` sets the snapshot cadence in the environment, which no other test may see.
    if !crate::own_process(
        "directory_replicas::a_fresh_server_loads_a_snapshot_and_the_changes_after_it_as_the_whole_log",
    ) {
        return;
    }
    let env = catalog().await;
    let (a, b) = (serve(&env.catalog).await, serve(&env.catalog).await);

    // A directory with a bit of everything, made through both servers.
    let reader = new_key("reader");
    for (s, change) in [
        (
            &a,
            json!({"op": "create_team", "org": "acme", "team": "sales"}),
        ),
        (
            &b,
            json!({"op": "create_team", "org": "acme", "team": "eng"}),
        ),
        (
            &a,
            json!({"op": "invite", "org": "acme", "members": [
            {"user": "bob@acme.com", "teams": ["sales"]},
            {"user": "carol@acme.com", "role": "admin", "teams": ["eng"]}]}),
        ),
        (
            &b,
            json!({"op": "set_profile", "org": "acme", "profile": {"description": "widgets"}}),
        ),
        (
            &a,
            json!({"op": "add_domain", "org": "acme", "domain": "acme.com", "team": "sales"}),
        ),
        (&b, create_key("dash", &reader)),
        (&a, create_key("gone", &new_key("gone"))),
        (
            &b,
            json!({"op": "revoke_key", "org": "acme", "name": "gone"}),
        ),
        (
            &a,
            json!({"op": "create_org", "org": "globex", "admin": "gary@globex.com"}),
        ),
        (
            &b,
            json!({"op": "remove_member", "org": "acme", "user": "bob@acme.com"}),
        ),
    ] {
        admin_ok(s, &change).await;
    }
    // Snapshots were written along the way, every few changes.
    let auto = env.store.directory_snapshot().await.unwrap();
    assert!(auto.is_some(), "no snapshot was written on its own");

    // Only the operator snapshots or checks the directory: an org's key, and the deployment's key that
    // isn't an admin key, are refused.
    for op in ["snapshot", "check_directory"] {
        for bearer in [reader.as_str(), VIEWER_KEY] {
            let r = CLIENT
                .post(format!("{a}/admin"))
                .bearer_auth(bearer)
                .body(json!({"op": op}).to_string())
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 403, "{op} by {bearer}");
            if bearer == VIEWER_KEY {
                let body: Value = r.json().await.unwrap();
                let error = body["error"].as_str().unwrap_or_default();
                assert!(error.contains("may not snapshot or check"), "{body}");
            }
        }
    }
    let snapshots = env.store.directory_snapshot().await.unwrap();
    assert_eq!(
        snapshots.map(|s| s.taken_at),
        auto.map(|s| s.taken_at),
        "a refused caller wrote a snapshot"
    );

    // The operator snapshots it, and changes go on after the snapshot.
    let snap = admin_ok(&a, &json!({"op": "snapshot"})).await;
    let covered = snap["snapshot"]["events"].as_u64().unwrap();
    let logged = env.store.directory_events().await.unwrap().len() as u64;
    assert_eq!(covered, logged, "{snap}");
    for (s, change) in [
        (
            &b,
            json!({"op": "create_team", "org": "acme", "team": "ops"}),
        ),
        (
            &a,
            json!({"op": "add_to_team", "org": "acme", "team": "ops", "users": ["dan@acme.com"]}),
        ),
        (
            &b,
            json!({"op": "create_team", "org": "globex", "team": "b1"}),
        ),
    ] {
        admin_ok(s, &change).await;
    }
    let total = env.store.directory_events().await.unwrap().len() as u64;

    // A server started now reads the snapshot and folds only what came after it, and holds what the
    // servers that saw every change hold.
    let c = serve(&env.catalog).await;
    let fresh = check(&c).await;
    assert_eq!(fresh["agrees"], true, "{fresh}");
    assert_eq!(
        fresh["loaded"]["from_snapshot"].as_u64(),
        Some(covered),
        "{fresh}"
    );
    assert_eq!(fresh["loaded"]["events"].as_u64(), Some(total), "{fresh}");
    let want = views(&c).await;
    same_views(&a, &want).await;
    same_views(&b, &want).await;
    assert_eq!(
        me(&c, &reader).await,
        200,
        "the snapshot's key works on the fresh server"
    );

    // A snapshot that doesn't match the log (here, one claiming a change too few) is never loaded: a
    // server started after it replays the log, and the check says what is wrong.
    let real = env.store.directory_snapshot().await.unwrap().unwrap();
    let mut short = real.clone();
    short.events -= 1;
    short.at += 1;
    env.store.append_directory_snapshot(&short).await.unwrap();
    let d = serve(&env.catalog).await;
    let after_bad = check(&d).await;
    assert_eq!(after_bad["agrees"], false, "{after_bad}");
    assert_eq!(
        after_bad["loaded"]["from_snapshot"].as_u64(),
        Some(0),
        "{after_bad}"
    );
    assert_eq!(views(&d).await, want);

    // A snapshot whose state isn't what the log folds to is caught by the check.
    let mut forged = real.clone();
    forged.at = short.at + 1;
    forged.state = forged.state.replace("widgets", "gadgets");
    env.store.append_directory_snapshot(&forged).await.unwrap();
    let flagged = check(&a).await;
    assert_eq!(flagged["agrees"], false, "{flagged}");
    let problems = flagged["check"]["problems"].to_string();
    assert!(
        problems.contains("not what the log's changes fold to"),
        "{problems}"
    );

    // A new snapshot puts it right: it covers the whole log and agrees with it.
    admin_ok(&a, &json!({"op": "snapshot"})).await;
    let fixed = check(&b).await;
    assert_eq!(fixed["agrees"], true, "{fixed}");
    let e = serve(&env.catalog).await;
    assert_eq!(
        check(&e).await["loaded"]["from_snapshot"].as_u64(),
        Some(total)
    );
    assert_eq!(views(&e).await, want);
}
