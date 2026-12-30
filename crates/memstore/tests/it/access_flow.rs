//! Who can read what, end to end: a real `memstore serve` over HTTP, callers authenticating with API keys and
//! signed JWTs, episodes written through the store the way the app's writer would, membership pushed to
//! `/closure` the way Slack join/leave events would be.

use crate::local_serve::{bound, free_port};
use std::sync::Arc;
use std::time::{Duration, Instant};

use memstore::auth::{self, JwtConfig, TokenAuth, slack};
use memstore::server::{Options, serve_with};
use memstore::{Episode, Fact, Principal, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const ORG: &str = "o1";
const SECRET: &str = "0123456789abcdef0123456789abcdef";
const APP_KEY: &str = "msk_app_key_for_tests";
const OPS_KEY: &str = "msk_ops_admin_key_for_tests";

struct Env {
    port: u16,
    store: Store,
    http: reqwest::Client,
    _dir: tempfile::TempDir,
}

fn token_auth() -> TokenAuth {
    let key_row = |id: &str, key: &str, groups: &[&str], admin: bool| {
        json!({"id": id, "sha256": auth::hex(&sha2::Sha256::digest(key.as_bytes())),
               "user": format!("svc:{id}"), "groups": groups, "admin": admin})
    };
    let keys = json!([
        key_row("app", APP_KEY, &[ORG], false),
        key_row("ops", OPS_KEY, &[], true)
    ]);
    let jwt = JwtConfig::new(
        auth::KeySource::Secret(SECRET.into()),
        auth::JwtOptions::new("ampup", "memstore").with_org("org", ORG),
    )
    .unwrap();
    TokenAuth::new(Some(&keys.to_string()), Some(jwt)).unwrap()
}

/// A store on a local catalog, served over HTTP with token auth. The server shares the store's catalog.
async fn start() -> Env {
    start_with(None).await
}

/// The same, keeping disabled users in `disabled_file`.
async fn start_with(disabled_file: Option<std::path::PathBuf>) -> Env {
    start_auth(token_auth(), disabled_file).await
}

/// The same, with the given authentication.
async fn start_auth(auth: TokenAuth, disabled_file: Option<std::path::PathBuf>) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    // Its own index, not the default location every other test (and test run) on this machine shares.
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    serve_on(store, auth, disabled_file, None, dir).await
}

/// A server on `store`'s catalog: another server beside one already running there (as during a rolling
/// deploy), when `store` is that one's. `team_csv`: its own team csv (`AMPUP_MEMORY_TEAM_CSV`).
async fn serve_on(
    store: Store,
    auth: TokenAuth,
    disabled_file: Option<std::path::PathBuf>,
    team_csv: Option<std::path::PathBuf>,
    dir: tempfile::TempDir,
) -> Env {
    let catalog = store.catalog();
    let (listener, port) = bound();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog),
            index_base: Some(store.index_base().to_string()),
            token_auth: Some(auth),
            disabled_file,
            team_csv,
            ..Default::default()
        },
    ));
    let http = reqwest::Client::new();
    let up = Instant::now();
    while http
        .get(format!("http://127.0.0.1:{port}/"))
        .send()
        .await
        .is_err()
    {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Env {
        port,
        store,
        http,
        _dir: dir,
    }
}

/// A token the app's auth would mint for a user, with their flattened groups.
fn jwt(user: &str, groups: &[&str], org: &str, valid_for: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &json!({"sub": user, "email": user, "org": org, "iss": "ampup", "aud": "memstore",
                "exp": now + valid_for, "groups": groups}),
        &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .unwrap()
}

impl Env {
    /// Once `/ready` says 200: the server has read the directory (and put its disabled-users file's users in it).
    async fn ready(&self) {
        let t = Instant::now();
        loop {
            let res = self
                .http
                .get(format!("http://127.0.0.1:{}/ready", self.port))
                .send()
                .await
                .unwrap();
            if res.status() == 200 {
                return;
            }
            assert!(t.elapsed() < Duration::from_secs(30), "never ready");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// POST to the server; the status and JSON body.
    async fn post(&self, path: &str, token: Option<&str>, body: Value) -> (u16, Value) {
        let mut req = self
            .http
            .post(format!("http://127.0.0.1:{}{path}", self.port))
            .body(body.to_string());
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let res = req.send().await.unwrap();
        let status = res.status().as_u16();
        (status, res.json().await.unwrap_or(Value::Null))
    }

    /// The episodes a caller can read, out of `ids`: what a user sees when they open cited sources.
    async fn readable(&self, token: &str, ids: &[&str]) -> Vec<bool> {
        let rows: Vec<Value> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| json!([i, id]))
            .collect();
        let (status, body) = self
            .post("/episode", Some(token), json!({"data": rows}))
            .await;
        assert_eq!(status, 200, "{body}");
        body["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| !r[1].is_null())
            .collect()
    }

    async fn can_read(&self, token: &str, id: &str) -> bool {
        self.readable(token, &[id]).await[0]
    }

    /// The same, once the server's view has caught up with a write (its snapshot cache is ~1 s stale).
    async fn eventually(&self, token: &str, id: &str, want: bool) {
        let t = Instant::now();
        while self.can_read(token, id).await != want {
            assert!(
                t.elapsed() < Duration::from_secs(15),
                "{id}: still not readable={want}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn push_closure(&self, token: &str, user: &str, add: &[&str], remove: &[&str]) -> u16 {
        self.post(
            "/closure",
            Some(token),
            json!({"user": user, "add": add, "remove": remove}),
        )
        .await
        .0
    }

    /// Writes an episode (with a fact it supports) the way the writer would.
    async fn ingest(&self, source: &str, text: &str, acl: &[String]) -> Episode {
        let acl: Vec<&str> = acl.iter().map(String::as_str).collect();
        let ep = Episode::new(source, text.as_bytes(), &acl);
        let fact = Fact::new("acme", "note", text).from_episodes(&[&ep]);
        self.store
            .commit(&Scope::Org, "writer", std::slice::from_ref(&ep), &[fact])
            .await
            .unwrap();
        ep
    }
}

/// A rep's week: they're refused until they authenticate, see only what their teams and accounts allow, gain
/// a private Slack channel when they join it and lose it when they leave, and lose a call when its source
/// revokes them.
#[tokio::test]
async fn a_users_access_follows_their_token_their_slack_channels_and_their_sources() {
    let env = start().await;
    let general = env
        .ingest(
            "slack:C00",
            "#general: renewal is on track",
            &slack::episode_acl(ORG, "C01", false),
        )
        .await;
    let deal_room = env
        .ingest(
            "slack:C00",
            "#deal-room: legal wants a discount",
            &slack::episode_acl(ORG, "C09", true),
        )
        .await;
    let acme_call = env
        .ingest(
            "meeting:acme",
            "acme call: champion is leaving",
            &["group:o1.acct.acme".to_string()],
        )
        .await;

    // The server has caught up with the writes once the last of them reads: its warm-up may have loaded the tables
    // between two of them, and within a second it answers from that (the first readable, the last not yet).
    let acme_team = jwt("amy@x.com", &[ORG, "o1.acct.acme"], ORG, 3600);
    env.eventually(&acme_team, &acme_call.episode_id, true)
        .await;

    // Nobody gets in without proving who they are.
    for token in [None, Some("msk_not_a_real_key"), Some("garbage")] {
        let (status, _) = env
            .post(
                "/episode",
                token,
                json!({"data": [[0, general.episode_id]]}),
            )
            .await;
        assert_eq!(status, 401, "{token:?}");
    }
    for (why, token) in [
        ("expired", jwt("amy@x.com", &[ORG], ORG, -600)),
        ("another org", jwt("amy@x.com", &[ORG], "o2", 60)),
    ] {
        let (status, _) = env
            .post(
                "/episode",
                Some(&token),
                json!({"data": [[0, general.episode_id]]}),
            )
            .await;
        assert_eq!(status, 401, "{why}");
    }

    // Amy is in the org and on the Acme account team; Ben is only in the org.
    let amy = jwt("amy@x.com", &[ORG, "o1.acct.acme"], ORG, 3600);
    let ben = jwt("ben@x.com", &[ORG], ORG, 3600);
    assert_eq!(
        env.readable(
            &amy,
            &[
                &general.episode_id,
                &deal_room.episode_id,
                &acme_call.episode_id
            ]
        )
        .await,
        [true, false, true]
    );
    assert_eq!(
        env.readable(
            &ben,
            &[
                &general.episode_id,
                &deal_room.episode_id,
                &acme_call.episode_id
            ]
        )
        .await,
        [true, false, false]
    );

    // Amy joins the private channel: Slack's event is pushed, and her same token now reads its history.
    let join = slack::closure_entry(ORG, "C09");
    assert_eq!(
        env.push_closure(OPS_KEY, "amy@x.com", &[&join], &[]).await,
        200
    );
    assert!(env.can_read(&amy, &deal_room.episode_id).await);
    assert!(
        !env.can_read(&ben, &deal_room.episode_id).await,
        "a push to Amy reaches only Amy"
    );

    // A service key, or a user's token, can't push membership: Ben's attempt changes nothing.
    assert_eq!(
        env.push_closure(APP_KEY, "ben@x.com", &[&join], &[]).await,
        401
    );
    assert_eq!(
        env.push_closure(&ben, "ben@x.com", &[&join], &[]).await,
        401
    );
    assert!(!env.can_read(&ben, &deal_room.episode_id).await);

    // She leaves it: access goes at once, no re-minting, no re-indexing.
    assert_eq!(
        env.push_closure(OPS_KEY, "amy@x.com", &[], &[&join]).await,
        200
    );
    assert!(!env.can_read(&amy, &deal_room.episode_id).await);
    assert!(env.can_read(&amy, &general.episode_id).await);

    // Acme's call arrives again from its source with Amy's team revoked: the newest ACL wins.
    assert!(env.can_read(&amy, &acme_call.episode_id).await);
    let revoked = Episode::new(
        "meeting:acme",
        b"acme call: champion is leaving",
        &["group:o1.acct.acme-execs"],
    );
    assert_eq!(revoked.episode_id, acme_call.episode_id);
    env.store
        .commit(&Scope::Org, "writer", &[revoked], &[])
        .await
        .unwrap();
    env.eventually(&amy, &acme_call.episode_id, false).await;
    let exec = jwt("eve@x.com", &[ORG, "o1.acct.acme-execs"], ORG, 3600);
    assert!(env.can_read(&exec, &acme_call.episode_id).await);

    // The service key reads as its own groups: the org, nothing private.
    assert_eq!(
        env.readable(APP_KEY, &[&general.episode_id, &deal_room.episode_id])
            .await,
        [true, false]
    );
}

/// A Slack channel goes private: the source's change feed tells the engine, and everyone who isn't a member
/// loses the channel's whole history (and the facts it supports) on their next read, while other channels
/// are untouched. Only an admin key can send the feed, and replaying it changes nothing.
#[tokio::test]
async fn a_channel_going_private_removes_its_history_from_non_members() {
    let env = start().await;
    let public = slack::episode_acl(ORG, "C05", false);
    let history: Vec<Episode> = channel_history(&env, &public).await;
    let other = env
        .ingest("slack:C06:9.9", "#c06: lunch is at noon", &public)
        .await;
    let amy = jwt(
        "amy@x.com",
        &[ORG, &slack::closure_entry(ORG, "C05")],
        ORG,
        3600,
    );
    let ben = jwt("ben@x.com", &[ORG], ORG, 3600);
    for e in &history {
        env.eventually(&ben, &e.episode_id, true).await;
    }

    let private = slack::episode_acl(ORG, "C05", true);
    let feed = async |token: Option<&str>, body: Value| env.post("/acl", token, body).await;
    let change = json!({"source_prefix": "slack:C05:", "acl": private});

    // Only an admin may send the feed (the operator's key, or an org's admin or own ingest key in its own memory):
    // anyone else is refused and changes nothing, without a credential as one that isn't the memory's (401), with
    // one that may read but not change who reads (403).
    for (token, status) in [(None, 401), (Some(APP_KEY), 403), (Some(ben.as_str()), 403)] {
        assert_eq!(feed(token, change.clone()).await.0, status, "{token:?}");
    }
    assert!(env.can_read(&ben, &history[0].episode_id).await);
    // A malformed change is rejected whole.
    for bad in [
        json!({"acl": private}),
        json!({"source_prefix": "slack:C05:", "source": "slack:C05:1.1", "acl": private}),
        json!({"source_prefix": "", "acl": private}),
        json!({"source_prefix": "slack:C05:", "acl": []}),
        json!({"source_prefix": "slack:C05:", "acl": ["bogus"]}),
        json!({"source_prefix": "slack:C05:"}),
    ] {
        assert_eq!(feed(Some(OPS_KEY), bad.clone()).await.0, 400, "{bad}");
    }
    assert!(env.can_read(&ben, &history[0].episode_id).await);

    // The channel goes private: its three messages change, nothing else does.
    let (status, body) = feed(Some(OPS_KEY), change.clone()).await;
    assert_eq!((status, body["changed"].as_u64()), (200, Some(3)), "{body}");
    for e in &history {
        env.eventually(&ben, &e.episode_id, false).await;
        assert!(
            env.can_read(&amy, &e.episode_id).await,
            "a member keeps their channel"
        );
    }
    assert!(
        env.can_read(&ben, &other.episode_id).await,
        "another channel is untouched"
    );
    // The facts, read through this test's own store: the server made the change, so this store sees it once its
    // cached tables catch up with the server's commit, as the server's own view did above.
    let t = Instant::now();
    loop {
        let ben_facts = env
            .store
            .read(&Scope::Org, &Principal::new("ben@x.com", &[ORG]), None)
            .await
            .unwrap();
        if ben_facts.len() == 1 {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "only the other channel's fact is left for a non-member: {ben_facts:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Replaying the feed changes nothing; the text and sources survive the change.
    let (_, body) = feed(Some(OPS_KEY), change).await;
    assert_eq!(body["changed"].as_u64(), Some(0), "{body}");
    let (_, one) = env
        .post(
            "/episode",
            Some(&amy),
            json!({"data": [[0, history[1].episode_id]]}),
        )
        .await;
    assert!(
        one["data"][0][1].as_str().unwrap().contains("renewal"),
        "{one}"
    );

    // One episode can be named by id: it goes to a single user, and the member loses it.
    let (_, body) = feed(
        Some(OPS_KEY),
        json!({"episode_id": history[2].episode_id, "acl": ["user:ben@x.com"]}),
    )
    .await;
    assert_eq!(body["changed"].as_u64(), Some(1), "{body}");
    env.eventually(&amy, &history[2].episode_id, false).await;
    assert!(env.can_read(&ben, &history[2].episode_id).await);
}

/// Every read path a member has over HTTP, as one string: fact search, facts at every time, passages and the
/// episodes `ids` name.
async fn everything_readable(env: &Env, token: &str, text: &str, ids: &[&str]) -> String {
    let mut out = String::new();
    for (path, body) in [
        ("/search", json!({"calls": [[text, 50, -1, 400]]})),
        (
            "/query",
            json!({"calls": [[{"find": "facts", "time": "all", "limit": 500}]]}),
        ),
        (
            "/query",
            json!({"calls": [[{"find": "passages", "text": text, "limit": 100}]]}),
        ),
        ("/episode", json!({"calls": ids})),
    ] {
        let (status, answer) = env.post(path, Some(token), body).await;
        assert_eq!(status, 200, "{path}: {answer}");
        out.push_str(&answer.to_string());
    }
    out
}

/// A Slack message is deleted at its source: the connector sends the delete, and the message and the fact it
/// supports are gone for every reader, now and as of any earlier time, on every read path. A late retry of
/// the message and a later ACL change don't bring it back, replaying the delete does nothing, a whole channel
/// can go at once, and other channels are untouched. Only an admin key can send it.
#[tokio::test]
async fn a_message_deleted_at_its_source_is_gone_for_everyone_and_stays_gone() {
    let env = start().await;
    let public = slack::episode_acl(ORG, "C05", false);
    let history = channel_history(&env, &public).await;
    let other = env
        .ingest("slack:C06:9.9", "#c06: lunch is at noon", &public)
        .await;
    let ids: Vec<&str> = history
        .iter()
        .chain([&other])
        .map(|e| e.episode_id.as_str())
        .collect();
    let deleted = &history[1];
    let text = "legal wants a discount on the renewal";
    let amy = jwt(
        "amy@x.com",
        &[ORG, &slack::closure_entry(ORG, "C05")],
        ORG,
        3600,
    );
    let ben = jwt("ben@x.com", &[ORG], ORG, 3600);
    env.eventually(&ben, &other.episode_id, true).await;
    for who in [&amy, &ben] {
        assert!(
            everything_readable(&env, who, text, &ids)
                .await
                .contains(text)
        );
    }
    let before_delete = chrono::Utc::now().timestamp_micros();
    let retract = async |token: Option<&str>, body: Value| env.post("/retract", token, body).await;
    let one = json!({"source": deleted.source});

    // Only an admin may send it; everything else is refused and changes nothing: no credential is
    // unauthorized, and a caller who signed in but isn't an admin is forbidden.
    assert_eq!(retract(None, one.clone()).await.0, 401);
    for token in [APP_KEY, ben.as_str(), amy.as_str()] {
        assert_eq!(retract(Some(token), one.clone()).await.0, 403, "{token:?}");
    }
    // A malformed delete is rejected whole.
    for bad in [
        json!({}),
        json!({"source": "slack:C05:1.1", "episode_id": deleted.episode_id}),
        json!({"source_prefix": "s"}),
        json!({"source": ""}),
    ] {
        assert_eq!(retract(Some(OPS_KEY), bad.clone()).await.0, 400, "{bad}");
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(env.can_read(&ben, &deleted.episode_id).await);

    // The message is deleted: it goes for everyone, member or not, on every read path.
    let (status, body) = retract(Some(OPS_KEY), one.clone()).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["episode_ids"], json!([deleted.episode_id]), "{body}");
    for who in [&amy, &ben] {
        env.eventually(who, &deleted.episode_id, false).await;
        let seen = everything_readable(&env, who, text, &ids).await;
        assert!(!seen.contains(text), "{seen}");
        assert!(
            seen.contains("lunch is at noon"),
            "other channels stay: {seen}"
        );
        assert!(
            seen.contains("renewal moved to june"),
            "the rest of the channel stays: {seen}"
        );
    }
    // Gone at every time, not just now: the fact it supported was never true.
    let reader = Principal::new("ben@x.com", &[ORG]);
    for at in [None, Some(before_delete)] {
        let facts = facts_once_caught_up(&env, &reader, at, 3).await;
        assert!(facts.iter().all(|f| !f.value.contains(text)), "{facts:?}");
    }

    // Replaying the delete retracts nothing.
    let (_, body) = retract(Some(OPS_KEY), one).await;
    assert_eq!(body["retracted"].as_u64(), Some(0), "{body}");
    // A late retry of the message, and the channel's next ACL change, don't bring it back.
    env.ingest(
        &deleted.source,
        "#c05: legal wants a discount on the renewal",
        &public,
    )
    .await;
    let (_, body) = env
        .post(
            "/acl",
            Some(OPS_KEY),
            json!({"source_prefix": "slack:C05:", "acl": slack::episode_acl(ORG, "C05", true)}),
        )
        .await;
    assert_eq!(
        body["changed"].as_u64(),
        Some(2),
        "only the live messages change: {body}"
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!env.can_read(&amy, &deleted.episode_id).await);
    assert!(
        !everything_readable(&env, &amy, text, &ids)
            .await
            .contains(text)
    );

    // The whole channel is deleted; the other channel stays.
    let (_, body) = retract(Some(OPS_KEY), json!({"source_prefix": "slack:C05:"})).await;
    assert_eq!(body["retracted"].as_u64(), Some(2), "{body}");
    for e in &history {
        env.eventually(&amy, &e.episode_id, false).await;
    }
    assert!(env.can_read(&ben, &other.episode_id).await);
    let facts = facts_once_caught_up(&env, &reader, None, 1).await;
    assert_eq!(facts[0].value, "#c06: lunch is at noon");
}

/// The facts `who` reads as of `at`, once this test's store has caught up to `n` of them (its snapshot cache
/// is ~1 s stale after the server's writes).
async fn facts_once_caught_up(env: &Env, who: &Principal, at: Option<i64>, n: usize) -> Vec<Fact> {
    let t = Instant::now();
    loop {
        let facts = env.store.read(&Scope::Org, who, at).await.unwrap();
        if facts.len() == n {
            return facts;
        }
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "as of {at:?}: {facts:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A branch made before a delete at the source doesn't keep what was deleted: the source's delete holds on
/// every branch, not just main.
#[tokio::test]
async fn a_branch_made_before_a_delete_loses_the_deleted_message_too() {
    let env = start().await;
    let public = slack::episode_acl(ORG, "C05", false);
    let history = channel_history(&env, &public).await;
    env.store
        .create_branch(&Scope::Org, "trial", "tester")
        .await
        .unwrap();
    let reader = Principal::new("ben@x.com", &[ORG]);
    let on_branch = env
        .store
        .read_on(&Scope::Org, "trial", &reader, None)
        .await
        .unwrap();
    assert_eq!(on_branch.len(), 3, "{on_branch:?}");

    let (status, body) = env
        .post(
            "/retract",
            Some(OPS_KEY),
            json!({"source": history[1].source}),
        )
        .await;
    assert_eq!(
        (status, body["retracted"].as_u64()),
        (200, Some(1)),
        "{body}"
    );
    let t = Instant::now();
    loop {
        let facts = env
            .store
            .read_on(&Scope::Org, "trial", &reader, None)
            .await
            .unwrap();
        if facts.len() == 2 {
            assert!(
                facts.iter().all(|f| !f.value.contains("legal wants")),
                "{facts:?}"
            );
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "the branch kept it: {facts:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// The channel's three messages, one source each, readable by `acl`.
async fn channel_history(env: &Env, acl: &[String]) -> Vec<Episode> {
    let mut out = vec![];
    for (i, text) in [
        "#c05: renewal moved to june",
        "#c05: legal wants a discount on the renewal",
        "#c05: champion is leaving acme",
    ]
    .iter()
    .enumerate()
    {
        out.push(env.ingest(&format!("slack:C05:1.{i}"), text, acl).await);
    }
    out
}

/// The feed acts on what is true now: changes sent back to back each see the last one (so a channel made
/// private, then public, then private again ends private), an episode now sourced from another channel
/// isn't swept up by its old channel's change, and the feed refuses the grants that would expose everything.
#[tokio::test]
async fn the_change_feed_acts_on_current_state_and_refuses_over_broad_grants() {
    let env = start().await;
    let public = slack::episode_acl(ORG, "C05", false);
    let private = slack::episode_acl(ORG, "C05", true);
    let msg = env
        .ingest("slack:C05:1.0", "#c05: renewal moved to june", &public)
        .await;
    let ben = jwt("ben@x.com", &[ORG], ORG, 3600);
    env.eventually(&ben, &msg.episode_id, true).await;

    // private, public, private again, with no pause for the server to catch up in between.
    for (acl, changed, readable) in [
        (&private, 1, false),
        (&public, 1, true),
        (&private, 1, false),
    ] {
        let (status, body) = env
            .post(
                "/acl",
                Some(OPS_KEY),
                json!({"source_prefix": "slack:C05:", "acl": acl}),
            )
            .await;
        assert_eq!(
            (status, body["changed"].as_u64()),
            (200, Some(changed)),
            "{body}"
        );
        env.eventually(&ben, &msg.episode_id, readable).await;
    }

    // The same text arrives again from channel C07 (a cross-post): that is now its source. C05's change
    // doesn't touch it, and doesn't bring back C05 as its source.
    let cross = Episode::new(
        "slack:C07:2.0",
        b"#c05: renewal moved to june",
        &["group:o1"],
    );
    assert_eq!(cross.episode_id, msg.episode_id);
    env.store
        .commit(&Scope::Org, "writer", &[cross], &[])
        .await
        .unwrap();
    env.eventually(&ben, &msg.episode_id, true).await;
    let (_, body) = env
        .post(
            "/acl",
            Some(OPS_KEY),
            json!({"source_prefix": "slack:C05:", "acl": private}),
        )
        .await;
    assert_eq!(body["changed"].as_u64(), Some(0), "{body}");
    assert!(env.can_read(&ben, &msg.episode_id).await);

    // Grants that would expose everything, or sweep up whole sources by accident, are refused.
    for bad in [
        json!({"source_prefix": "slack:C07:", "acl": ["*"]}),
        json!({"source_prefix": "s", "acl": private}),
    ] {
        assert_eq!(
            env.post("/acl", Some(OPS_KEY), bad.clone()).await.0,
            400,
            "{bad}"
        );
    }
}

/// An account is deprovisioned: every request as that user is refused at once, whatever the casing the IdP
/// uses, their group edits survive a re-enable, other users carry on, only an admin key can do it, an admin
/// can't lock out their own key, and a restart doesn't let them back in.
#[tokio::test]
async fn a_deprovisioned_user_is_refused_at_once_and_stays_refused_after_a_restart() {
    let file_dir = tempfile::tempdir().unwrap();
    let file = file_dir.path().join("disabled.json");
    let env = start_with(Some(file.clone())).await;
    let general = env
        .ingest(
            "slack:C01:1.0",
            "#general: renewal is on track",
            &slack::episode_acl(ORG, "C01", false),
        )
        .await;
    let private = env
        .ingest(
            "slack:C09:1.0",
            "#deal-room: legal wants a discount",
            &slack::episode_acl(ORG, "C09", true),
        )
        .await;
    let (amy, amy_upper) = (
        jwt("amy@x.com", &[ORG], ORG, 3600),
        jwt("Amy@X.com", &[ORG], ORG, 3600),
    );
    let ben = jwt("ben@x.com", &[ORG], ORG, 3600);
    env.eventually(&amy, &general.episode_id, true).await;
    let read = async |token: &str, id: &str| {
        env.post("/episode", Some(token), json!({"data": [[0, id]]}))
            .await
    };
    let join = slack::closure_entry(ORG, "C09");
    assert_eq!(
        env.push_closure(OPS_KEY, "amy@x.com", &[&join], &[]).await,
        200
    );
    assert!(env.can_read(&amy, &private.episode_id).await);

    // Nobody but an admin key can disable anyone.
    let disable = async |token: &str, user: &str, on: bool| {
        env.post(
            "/closure",
            Some(token),
            json!({"user": user, "disabled": on}),
        )
        .await
    };
    for token in [APP_KEY, ben.as_str()] {
        assert_eq!(disable(token, "amy@x.com", true).await.0, 401);
    }
    assert_eq!(read(&amy, &general.episode_id).await.0, 200);

    // Disabled: her still-valid token, and the same address in another case, are refused straight away.
    assert_eq!(disable(OPS_KEY, "amy@x.com", true).await.0, 200);
    for token in [&amy, &amy_upper] {
        assert_eq!(read(token, &general.episode_id).await.0, 401);
    }
    assert_eq!(
        read(&ben, &general.episode_id).await.0,
        200,
        "others carry on"
    );

    // Another server on the same catalog (a rolling deploy's new server, beside the old one) refuses her
    // too, though she was disabled through the first. Let back in through it, she is in on the first as
    // well, though the first's file still lists her; disabled again through it, the first refuses her.
    let other = serve_on(
        env.store.clone(),
        token_auth(),
        None,
        None,
        tempfile::tempdir().unwrap(),
    )
    .await;
    let status_on = async |e: &Env, token: &str| {
        e.post(
            "/episode",
            Some(token),
            json!({"data": [[0, general.episode_id]]}),
        )
        .await
        .0
    };
    // Within the directory's lag (5s) at most: while requests come, about the staleness bound
    // (AMPUP_MEMORY_MAX_STALENESS_MS, 1s) and one directory read.
    let settles = async |e: &Env, token: &str, want: u16| {
        let t = Instant::now();
        while status_on(e, token).await != want {
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "still not {want} on the other server"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    assert_eq!(
        status_on(&other, &amy).await,
        401,
        "disabled through one server, refused by another"
    );
    assert_eq!(status_on(&other, &amy_upper).await, 401);
    assert_eq!(status_on(&other, &ben).await, 200);
    let disable_on = async |e: &Env, on: bool| {
        e.post(
            "/closure",
            Some(OPS_KEY),
            json!({"user": "amy@x.com", "disabled": on}),
        )
        .await
        .0
    };
    assert_eq!(disable_on(&other, false).await, 200);
    assert_eq!(status_on(&other, &amy).await, 200);
    settles(&env, &amy, 200).await;
    assert_eq!(disable_on(&other, true).await, 200);
    settles(&env, &amy, 401).await;
    assert_eq!(status_on(&other, &amy).await, 401);
    // A service key's user can be disabled too; an admin can't lock out their own key.
    assert_eq!(disable(OPS_KEY, "svc:app", true).await.0, 200);
    assert_eq!(read(APP_KEY, &general.episode_id).await.0, 401);
    assert_eq!(disable(OPS_KEY, "svc:ops", true).await.0, 401);
    assert_eq!(disable(OPS_KEY, "svc:app", false).await.0, 200);
    assert_eq!(read(APP_KEY, &general.episode_id).await.0, 200);

    // A restart on the same file keeps her out without anyone telling it.
    let again = start_with(Some(file.clone())).await;
    let (status, _) = again
        .post(
            "/episode",
            Some(&amy),
            json!({"data": [[0, general.episode_id]]}),
        )
        .await;
    assert_eq!(status, 401, "disabled users stay disabled across a restart");
    let (status, _) = again
        .post(
            "/episode",
            Some(&ben),
            json!({"data": [[0, general.episode_id]]}),
        )
        .await;
    assert_eq!(status, 200);

    // Re-enabled, she is back with the channel she had joined: disabling didn't wipe her group edits.
    assert_eq!(disable(OPS_KEY, "amy@x.com", false).await.0, 200);
    assert!(env.can_read(&amy, &general.episode_id).await);
    assert!(env.can_read(&amy, &private.episode_id).await);

    // A server started with a disabled-users file listing someone the directory has never heard of puts them
    // in the directory: every other server on the catalog refuses them too, not only the one with the file.
    let carl = jwt("carl@x.com", &[ORG], ORG, 3600);
    assert_eq!(status_on(&other, &carl).await, 200);
    let carl_file = file_dir.path().join("carl.json");
    std::fs::write(&carl_file, r#"["Carl@X.com"]"#).unwrap();
    let with_file = serve_on(
        env.store.clone(),
        token_auth(),
        Some(carl_file),
        None,
        tempfile::tempdir().unwrap(),
    )
    .await;
    assert_eq!(status_on(&with_file, &carl).await, 401);
    with_file.ready().await;
    settles(&other, &carl, 401).await;
    settles(&env, &carl, 401).await;
    assert_eq!(status_on(&other, &ben).await, 200, "others carry on");

    // A team csv in a server's config and one pushed to the directory: a leaver taken out of either loses
    // the team's memory, on every server; clearing the push leaves the server's own csv.
    let team_dir = tempfile::tempdir().unwrap();
    let csv = |people: &[&str]| {
        let mut s = "email,name,manager,role,team\n".to_string();
        for p in people {
            s.push_str(&format!("{p},{p},,ae,sales\n"));
        }
        s
    };
    let team_file = team_dir.path().join("team.csv");
    std::fs::write(&team_file, csv(&["dan@x.com", "eve@x.com"])).unwrap();
    let sales = env
        .ingest(
            "notes:sales:1",
            "sales: the forecast is down",
            &["group:team.sales".to_string()],
        )
        .await;
    let (dan, eve) = (
        jwt("dan@x.com", &[ORG], ORG, 3600),
        jwt("eve@x.com", &[ORG], ORG, 3600),
    );
    let teamed = serve_on(
        env.store.clone(),
        token_auth(),
        None,
        Some(team_file.clone()),
        tempfile::tempdir().unwrap(),
    )
    .await;
    teamed.ready().await;
    teamed.eventually(&dan, &sales.episode_id, true).await;
    assert!(
        !other.can_read(&dan, &sales.episode_id).await,
        "no csv there"
    );
    let push = async |e: &Env, body: Option<String>| {
        let req = match &body {
            Some(b) => e
                .http
                .post(format!("http://127.0.0.1:{}/team", e.port))
                .body(b.clone()),
            None => e.http.delete(format!("http://127.0.0.1:{}/team", e.port)),
        };
        let res = req
            .header("authorization", format!("Bearer {OPS_KEY}"))
            .send()
            .await
            .unwrap();
        res.status().as_u16()
    };
    // Nobody but an admin key pushes a team.
    let res = teamed
        .http
        .post(format!("http://127.0.0.1:{}/team", teamed.port))
        .header("authorization", format!("Bearer {APP_KEY}"))
        .body(csv(&["mallory@x.com"]))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 401);
    // Pushed through another server, without Dan (he left): out on the server whose own csv still lists him.
    assert_eq!(push(&other, Some(csv(&["eve@x.com"]))).await, 200);
    teamed.eventually(&dan, &sales.episode_id, false).await;
    assert!(teamed.can_read(&eve, &sales.episode_id).await);
    other.eventually(&eve, &sales.episode_id, true).await;
    assert!(!other.can_read(&dan, &sales.episode_id).await);
    // Pushed back with Dan, while a restart's config no longer lists him: out on that server all the same.
    assert_eq!(
        push(&other, Some(csv(&["dan@x.com", "eve@x.com"]))).await,
        200
    );
    other.eventually(&dan, &sales.episode_id, true).await;
    std::fs::write(&team_file, csv(&["eve@x.com"])).unwrap();
    let restarted = serve_on(
        env.store.clone(),
        token_auth(),
        None,
        Some(team_file.clone()),
        tempfile::tempdir().unwrap(),
    )
    .await;
    restarted.ready().await;
    assert!(!restarted.can_read(&dan, &sales.episode_id).await);
    assert!(restarted.can_read(&eve, &sales.episode_id).await);
    // Cleared: each server's own csv alone (none on `other`).
    assert_eq!(push(&other, None).await, 200);
    other.eventually(&eve, &sales.episode_id, false).await;
    restarted.eventually(&eve, &sales.episode_id, true).await;
    assert!(!restarted.can_read(&dan, &sales.episode_id).await);

    // A change of a directory version newer than this engine reads (a newer engine wrote it, perhaps a
    // disable it can't tell): this engine signs no one in, on every server, rather than guess.
    let mut newer = memstore::people::directory::Event::new("svc:ops", "user.someday", "");
    newer.version = memstore::people::directory::EVENT_VERSION + 1;
    env.store.append_directory(&[newer]).await.unwrap();
    settles(&env, &ben, 401).await;
    settles(&other, &ben, 401).await;
    assert_eq!(status_on(&other, APP_KEY).await, 401);
    assert_eq!(disable_on(&other, false).await, 401, "nor any admin change");
}

/// A disabled-users file that can't be read stops the server starting: coming up without it would let
/// disabled users back in.
#[tokio::test]
async fn a_server_wont_start_with_an_unreadable_disabled_users_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("disabled.json");
    std::fs::write(&file, "not json").unwrap();
    let catalog = platform::local(&format!("file://{}/wh", dir.path().display()))
        .await
        .unwrap();
    let started = serve_with(
        free_port(),
        Scope::Org,
        vec![],
        Options {
            catalog: Some(catalog),
            token_auth: Some(token_auth()),
            disabled_file: Some(file),
            ..Default::default()
        },
    )
    .await;
    assert!(
        started.is_err(),
        "the server came up without its disabled users"
    );
}

fn okta_like_auth(claims: impl FnOnce(&mut auth::JwtOptions)) -> TokenAuth {
    let mut opts = auth::JwtOptions::new("https://acme.okta.com", "api://memstore");
    claims(&mut opts);
    let jwt = JwtConfig::new(auth::KeySource::Secret(SECRET.into()), opts).unwrap();
    let keys = json!([{"id": "ops", "sha256": auth::hex(&sha2::Sha256::digest(OPS_KEY.as_bytes())),
                       "user": "svc:ops", "groups": [], "admin": true}]);
    TokenAuth::new(Some(&keys.to_string()), Some(jwt)).unwrap()
}

/// An issuer's signing key: its private half signs tokens, its public half is published in the JWKS.
struct SigningKey {
    kid: String,
    private: jsonwebtoken::EncodingKey,
    jwk: Value,
}

fn signing_key(kid: &str) -> SigningKey {
    use base64::Engine;
    use rsa::Generate;
    use rsa::pkcs8::{EncodePrivateKey, LineEnding};
    use rsa::traits::PublicKeyParts;
    let key = rsa::PrivateKey::generate();
    let b64 = |b: Box<[u8]>| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
    SigningKey {
        kid: kid.into(),
        private: jsonwebtoken::EncodingKey::from_rsa_pem(
            key.to_pkcs8_pem(LineEnding::LF).unwrap().as_bytes(),
        )
        .unwrap(),
        jwk: json!({"kty": "RSA", "use": "sig", "alg": "RS256", "kid": kid,
                    "n": b64(key.n_bytes()), "e": b64(key.e_bytes())}),
    }
}

fn rs256_token(key: &SigningKey, email: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some(key.kid.clone());
    jsonwebtoken::encode(
        &header,
        &json!({"iss": "https://acme.okta.com", "aud": "api://memstore", "exp": now + 3600,
                "sub": "00u1", "email": email, "groups": [ORG]}),
        &key.private,
    )
    .unwrap()
}

/// A stand-in for an issuer's JWKS endpoint: serves whatever keys it is told to, and counts requests.
struct JwksServer {
    url: String,
    keys: Arc<std::sync::Mutex<Vec<Value>>>,
    hits: Arc<std::sync::atomic::AtomicUsize>,
}

async fn jwks_server(initial: &[&SigningKey]) -> JwksServer {
    use http_body_util::Full;
    use hyper::body::Bytes;
    let keys = Arc::new(std::sync::Mutex::new(
        initial.iter().map(|k| k.jwk.clone()).collect::<Vec<_>>(),
    ));
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/jwks.json", listener.local_addr().unwrap());
    let (k, h) = (keys.clone(), hits.clone());
    tokio::spawn(async move {
        loop {
            let (conn, _) = listener.accept().await.unwrap();
            let (k, h) = (k.clone(), h.clone());
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(move |_req| {
                    h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let body = json!({"keys": *k.lock().unwrap()}).to_string();
                    async move {
                        Ok::<_, hyper::Error>(hyper::Response::new(Full::new(Bytes::from(body))))
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(conn), svc)
                    .await;
            });
        }
    });
    JwksServer { url, keys, hits }
}

/// An issuer rotates its signing key: tokens from the new key work once a token names it, the retired key's
/// tokens stop, a forged or unknown key never verifies, an HS256 token can't pass by using the published key
/// as its secret, and a flood of bad tokens doesn't become a flood of requests to the issuer.
#[tokio::test]
async fn jwks_keys_rotate_and_bad_tokens_do_not_hammer_the_issuer() {
    let (old, new, evil) = (signing_key("k1"), signing_key("k2"), signing_key("k1"));
    let jwks = jwks_server(&[&old]).await;
    let auth = okta_like_auth(|o| {
        o.jwks_min_refetch = Duration::from_secs(2);
    });
    // The same auth, but keyed by the issuer's JWKS.
    let mut opts = auth::JwtOptions::new("https://acme.okta.com", "api://memstore");
    opts.jwks_min_refetch = Duration::from_secs(2);
    let jwt_cfg = JwtConfig::new(auth::KeySource::Jwks(jwks.url.clone()), opts).unwrap();
    drop(auth);
    let keys = json!([{"id": "ops", "sha256": auth::hex(&sha2::Sha256::digest(OPS_KEY.as_bytes())),
                       "user": "svc:ops", "groups": [], "admin": true}]);
    let env = start_auth(
        TokenAuth::new(Some(&keys.to_string()), Some(jwt_cfg)).unwrap(),
        None,
    )
    .await;
    let doc = env
        .ingest("doc:plan", "org-wide plan", &[format!("group:{ORG}")])
        .await;
    let read = async |t: &str| {
        env.post("/episode", Some(t), json!({"data": [[0, doc.episode_id]]}))
            .await
            .0
    };
    let hits = || jwks.hits.load(std::sync::atomic::Ordering::SeqCst);

    let t_old = rs256_token(&old, "amy@x.com");
    let mut tries = 0;
    while read(&t_old).await != 200 {
        tries += 1;
        assert!(
            tries < 100,
            "a valid token from the published key is refused"
        );
        tokio::time::sleep(Duration::from_millis(200)).await; // the server's snapshot catching up
    }
    assert_eq!(hits(), 1, "the keys are fetched once, then cached");

    // A key with the right id but the wrong private half, and a key id nobody published, never verify, and 20
    // of them cost the issuer at most one more request per refetch interval (2 s here): a slow machine that
    // spans more than one interval may make one more each time, never one per token.
    let flood = Instant::now();
    for _ in 0..10 {
        assert_eq!(read(&rs256_token(&evil, "amy@x.com")).await, 401);
        assert_eq!(
            read(&rs256_token(&signing_key("unpublished"), "amy@x.com")).await,
            401
        );
    }
    let intervals = (flood.elapsed().as_secs_f64() / 2.0).ceil() as usize;
    assert!(
        hits() <= 1 + intervals.max(1),
        "{} requests for 20 bad tokens over {intervals} refetch intervals",
        hits()
    );

    // HS256 using the public modulus as the secret: the algorithm is pinned, so the token is refused.
    let forged = jsonwebtoken::encode(
        &{
            let mut h = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
            h.kid = Some("k1".into());
            h
        },
        &json!({"iss": "https://acme.okta.com", "aud": "api://memstore", "sub": "x", "email": "x@x.com",
                "exp": chrono::Utc::now().timestamp() + 3600, "groups": [ORG]}),
        &jsonwebtoken::EncodingKey::from_secret(old.jwk["n"].as_str().unwrap().as_bytes()),
    )
    .unwrap();
    assert_eq!(read(&forged).await, 401);

    // Rotation: the issuer now publishes only k2. A k2 token is accepted as soon as the refetch interval allows,
    // and the retired k1 stops verifying.
    *jwks.keys.lock().unwrap() = vec![new.jwk.clone()];
    tokio::time::sleep(Duration::from_millis(2200)).await;
    let t_new = rs256_token(&new, "amy@x.com");
    assert_eq!(read(&t_new).await, 200);
    assert_eq!(
        read(&t_old).await,
        401,
        "the retired key no longer verifies"
    );
}

/// What an IdP can put in a token can't be used to become someone else: an email that only lower-cases to
/// the victim's (a Kelvin sign for K, a dotted capital I) is a different person, and a group an IdP admin
/// names `role:SALES`, or one that smuggles in a comma, grants nothing, while the ordinary groups still work.
#[tokio::test]
async fn lookalike_emails_and_odd_group_names_from_an_idp_grant_nothing() {
    let env = start().await;
    let victim = env
        .ingest(
            "note:kent",
            "kent's private note",
            &["user:kent@x.com".to_string()],
        )
        .await;
    let role = env
        .ingest("doc:report", "pipeline report", &["role:SALES".to_string()])
        .await;
    let eng = env
        .ingest("doc:plan", "engineering plan", &["group:eng".to_string()])
        .await;
    let real = jwt("KENT@x.com", &[ORG], ORG, 3600);
    env.eventually(&real, &victim.episode_id, true).await;

    // U+212A KELVIN SIGN lower-cases to a plain k; U+0130 lower-cases to i + a combining dot.
    for spoof in [
        "\u{212A}ent@x.com",
        "kent@x.com\u{0307}",
        "k\u{0307}ent@x.com",
    ] {
        let t = jwt(spoof, &[ORG], ORG, 3600);
        assert!(
            !env.can_read(&t, &victim.episode_id).await,
            "{spoof:?} read kent's note"
        );
    }
    // Disabling Kent doesn't disable the lookalike, and doesn't leave Kent in.
    let kelvin = jwt("\u{212A}ent@x.com", &[ORG], ORG, 3600);
    assert_eq!(
        env.post(
            "/closure",
            Some(OPS_KEY),
            json!({"user": "kent@x.com", "disabled": true})
        )
        .await
        .0,
        200
    );
    assert_eq!(
        env.post(
            "/episode",
            Some(&real),
            json!({"data": [[0, victim.episode_id]]})
        )
        .await
        .0,
        401
    );
    assert_eq!(
        env.post(
            "/episode",
            Some(&kelvin),
            json!({"data": [[0, victim.episode_id]]})
        )
        .await
        .0,
        200,
        "a different account isn't disabled by Kent's"
    );

    // Groups: a plain one works; one named like a role, or with a comma, a colon or a space, matches nothing.
    let odd = jwt(
        "amy@x.com",
        &[ORG, "eng", "role:SALES", "a,b", "group:eng", "x y"],
        ORG,
        3600,
    );
    assert_eq!(
        env.readable(&odd, &[&eng.episode_id, &role.episode_id])
            .await,
        [true, false]
    );
    let only_role = jwt("amy@x.com", &[ORG, "role:SALES"], ORG, 3600);
    assert!(
        !env.can_read(&only_role, &role.episode_id).await,
        "an IdP group can't be a held role"
    );
}

/// One episode as a connector sends it to `/ingest`.
fn wire(source: &str, body: &str, acl: &[&str]) -> Value {
    json!({"source": source, "occurred_at": 1_760_000_000_000_000i64, "acl": acl,
           "about": ["deal:42"], "index_text": true, "body": body})
}

#[tokio::test]
async fn ingest_refuses_batches_that_would_widen_or_smuggle_access() {
    let env = start().await;
    let refused = [
        (
            "readable by everyone",
            json!({"episodes": [wire("note:1", "b", &["*"])]}),
        ),
        (
            "readable by nobody",
            json!({"episodes": [wire("note:1", "b", &[])]}),
        ),
        (
            "a second entry smuggled in by a comma",
            json!({"episodes": [wire("note:1", "b", &["group:o1,*"])]}),
        ),
        (
            "an entry the engine doesn't know",
            json!({"episodes": [wire("note:1", "b", &["team:o1"])]}),
        ),
        (
            "no body",
            json!({"episodes": [wire("note:1", "", &["group:o1"])]}),
        ),
        (
            "no time",
            json!({"episodes": [{"source": "note:1", "body": "b", "acl": ["group:o1"]}]}),
        ),
        ("empty", json!({"episodes": []})),
        (
            "too many",
            json!({"episodes": vec![wire("note:1", "b", &["group:o1"]); 501]}),
        ),
        ("not a list", json!({"episodes": "nope"})),
    ];
    for (why, body) in refused {
        let (status, reply) = env.post("/ingest", Some(OPS_KEY), body).await;
        assert_eq!(status, 400, "{why}: {reply}");
    }
    // One bad episode refuses the whole batch: the good one beside it isn't committed either.
    let good = Episode::sourced("note:good", b"good", &[]).episode_id;
    let (status, _) = env
        .post(
            "/ingest",
            Some(OPS_KEY),
            json!({"episodes": [wire("note:good", "good", &["group:o1"]), wire("note:bad", "bad", &["*"])]}),
        )
        .await;
    assert_eq!(status, 400);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        !env.can_read(&jwt("amy@x.com", &[ORG], ORG, 3600), &good)
            .await
    );

    let res = env
        .http
        .get(format!("http://127.0.0.1:{}/ingest", env.port))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 405);
}

#[tokio::test]
async fn the_same_text_from_another_source_cannot_take_over_an_episodes_acl() {
    let env = start().await;
    // A private DM, written the way the app's writer does (body-only id)...
    let dm = env
        .ingest("slack:C00", "ok, ship it", &["user:amy@x.com".to_string()])
        .await;
    // ...then a connector ingests a public record with the very same text, readable by the whole org.
    let (status, body) = env
        .post(
            "/ingest",
            Some(OPS_KEY),
            json!({"episodes": [
                wire("github:acme/app#15", "ok, ship it", &["group:o1"]),
                wire("slack:C01:1.0", "ok, ship it", &["group:o1.slack.C01"]),
            ]}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let ids: Vec<&str> = body["episode_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_ne!(ids[0], ids[1], "one id per source");
    assert!(!ids.contains(&dm.episode_id.as_str()));

    let ben = jwt("ben@x.com", &[ORG], ORG, 3600);
    env.eventually(&ben, ids[0], true).await;
    // The org sees the public record; the DM stays Amy's alone, and the channel's stays the channel's.
    assert_eq!(
        env.readable(&ben, &[ids[0], ids[1], &dm.episode_id]).await,
        vec![true, false, false]
    );
    let amy = jwt("amy@x.com", &[ORG], ORG, 3600);
    assert!(env.can_read(&amy, &dm.episode_id).await);
}

/// A model API (OpenAI-compatible) that keeps every prompt it is sent and answers each with `reply`.
pub(crate) async fn stand_in_model(
    reply: impl Fn(&str) -> String + Send + Sync + 'static,
) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let asked: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let log = asked.clone();
    let reply = Arc::new(reply);
    tokio::spawn(async move {
        loop {
            let (mut conn, _) = listener.accept().await.unwrap();
            let log = log.clone();
            let reply = reply.clone();
            tokio::spawn(async move {
                let mut buf = vec![];
                let mut chunk = [0u8; 8192];
                let (start, len) = loop {
                    let n = conn.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .map_or(0, |v| v.trim().parse::<usize>().unwrap());
                        break (i + 4, len);
                    }
                };
                while buf.len() < start + len {
                    let n = conn.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                }
                let req: Value = serde_json::from_slice(&buf[start..start + len]).unwrap();
                let prompt = req["messages"][0]["content"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                log.lock().unwrap().push(prompt.clone());
                let reply = reply(&prompt);
                let body = json!({
                    "choices": [{"message": {"content": reply}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": prompt.len() / 4, "completion_tokens": reply.len() / 4}
                })
                .to_string();
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                conn.write_all(head.as_bytes()).await.unwrap();
                conn.write_all(body.as_bytes()).await.unwrap();
                conn.shutdown().await.ok();
            });
        }
    });
    (url, asked)
}

/// The handles a line of a prompt starts with (`F3 | ...`, `N2 name | ...`, `C1`).
fn handle(l: &str, p: char) -> Option<String> {
    let h = l.split([' ', '|']).next()?;
    (h.len() > 1 && h.starts_with(p) && h[1..].bytes().all(|b| b.is_ascii_digit()))
        .then(|| h.to_string())
}

/// A model API (OpenAI-compatible) that keeps every prompt it is sent and misbehaves on purpose: asked to tidy facts,
/// it ends every fact of a thing by every other and calls every pair the same; asked about names, it makes one thing
/// of every cluster. Only the dream's own rules stand between that and the memory.
pub(crate) async fn eager_model() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    stand_in_model(|prompt| {
        if prompt.contains("Find two things") {
            let f: Vec<String> = prompt.lines().filter_map(|l| handle(l, 'F')).collect();
            let (mut ends, mut same) = (vec![], vec![]);
            for a in &f {
                for b in f.iter().filter(|b| *b != a) {
                    ends.push(json!({"old": a, "by": b, "why": "eager"}));
                    same.push(json!({"keep": a, "dup": b, "why": "eager"}));
                }
            }
            json!({"ends": ends, "same": same}).to_string()
        } else {
            let mut groups: Vec<Vec<String>> = vec![];
            for l in prompt.lines() {
                if handle(l, 'C').is_some() {
                    groups.push(vec![]);
                } else if let (Some(h), Some(g)) = (handle(l, 'N'), groups.last_mut()) {
                    g.push(h);
                }
            }
            let aliases: Vec<Value> = groups
                .iter()
                .filter(|g| g.len() > 1)
                .map(|g| json!({"names": g, "main": g[0], "why": "eager"}))
                .collect();
            json!({ "aliases": aliases }).to_string()
        }
    })
    .await
}

impl Env {
    /// One episode readable by `acl`, on `day`, with the facts it gives (entity, predicate, value), written the way
    /// the writer would.
    async fn note(
        &self,
        day: &str,
        text: &str,
        acl: &str,
        facts: &[(&str, &str, &str)],
    ) -> (Episode, Vec<Fact>) {
        let at = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_micros();
        let mut ep = Episode::new(&format!("note:{day}"), text.as_bytes(), &[acl]);
        ep.occurred_at = at;
        let facts: Vec<Fact> = facts
            .iter()
            .map(|(e, p, v)| {
                let mut f = Fact::new(e, p, v).from_episodes(&[&ep]);
                f.valid_from = at;
                f
            })
            .collect();
        self.store
            .commit(&Scope::Org, "writer", std::slice::from_ref(&ep), &facts)
            .await
            .unwrap();
        (ep, facts)
    }

    /// The values of the facts `token` reads under `time`, joined (`entity|predicate|value` per line).
    async fn values(&self, token: &str, time: Value) -> String {
        let (status, body) = self
            .post(
                "/query",
                Some(token),
                json!({"calls": [[{"find": "facts", "time": time, "limit": 500}]]}),
            )
            .await;
        assert_eq!(status, 200, "{body}");
        body["replies"][0]["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| format!("{}|{}|{}\n", f["entity"], f["predicate"], f["value"]))
            .collect()
    }

    /// The values `token` reads now, once `done` says the server has caught up with the store.
    async fn values_once(&self, token: &str, done: impl Fn(&str) -> bool) -> String {
        let t = Instant::now();
        loop {
            let v = self.values(token, json!("now")).await;
            if done(&v) {
                return v;
            }
            assert!(
                t.elapsed() < Duration::from_secs(15),
                "never caught up: {v}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

/// Two records under one name (`repo:acme_co_webapp` and `topic:acme_co_webapp`, both "acme co webapp") that a
/// dream joins to a third (`repo:webapp`) give that third the name once: one `_alias` fact, one card to review,
/// not one per record.
#[tokio::test]
async fn a_dream_gives_a_name_two_records_share_once() {
    if !crate::own_process("access_flow::a_dream_gives_a_name_two_records_share_once") {
        return;
    }
    let (url, _) = eager_model().await;
    unsafe {
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_KEY", "stand-in");
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
    }
    let env = start().await;
    let eng = "group:o1.eng";
    env.note(
        "2026-11-01",
        "webapp runs the roleplays",
        eng,
        &[("repo:webapp", "how_it_works", "runs the roleplays")],
    )
    .await;
    env.note(
        "2026-11-02",
        "acme co webapp deploys to gke",
        eng,
        &[("repo:acme_co_webapp", "deploy_target", "gke")],
    )
    .await;
    env.note(
        "2026-11-03",
        "acme co webapp ships weekly",
        eng,
        &[("topic:acme_co_webapp", "decision", "ships weekly")],
    )
    .await;

    let ex = memstore::extract::Extractor::dream_from_env()
        .unwrap()
        .unwrap();
    let budget = memstore::dream::Budget::default();
    let r = memstore::dream::pass(&env.store, &Scope::Org, &ex, &budget, false)
        .await
        .unwrap();

    // Every name the pass gave, by the thing it went to: none twice.
    let mut given: Vec<(String, String)> = r
        .decisions
        .iter()
        .flat_map(|d| d["writes"].as_array().cloned().unwrap_or_default())
        .filter(|w| w[2] == "_alias" || w[2] == "_name")
        .map(|w| {
            let squash = w[3]
                .as_str()
                .unwrap()
                .to_lowercase()
                .replace(['_', '-'], " ");
            (w[1].as_str().unwrap().to_string(), squash)
        })
        .collect();
    assert!(!given.is_empty(), "the dream named nothing: {r:?}");
    let n = given.len();
    given.sort();
    given.dedup();
    assert_eq!(given.len(), n, "a name given twice: {:?}", r.decisions);
}

/// Two ids whose keys differ but whose names the model calls one person (`person:dana`, "dana", and
/// `person:dana_reyes`, "Dana Reyes") get a merge proposed for review, never applied by the pass: members read
/// the short id's facts where they were until a person approves it. A short name two longer ones hold ("lee" in
/// "Lee Park" and "Lee Chen") may be either, so it is merged into neither, whatever the model says.
#[tokio::test]
async fn a_dream_proposes_merging_ids_the_model_calls_one_person() {
    if !crate::own_process("access_flow::a_dream_proposes_merging_ids_the_model_calls_one_person") {
        return;
    }
    // Asked about names, it makes one thing of each cluster's longest name and every name whose words it holds.
    let (url, _) = stand_in_model(|prompt| {
        if !prompt.contains("clusters of similar names") {
            return json!({"ends": [], "same": []}).to_string();
        }
        let mut clusters: Vec<Vec<(String, std::collections::BTreeSet<String>)>> = vec![];
        for l in prompt.lines() {
            if handle(l, 'C').is_some() {
                clusters.push(vec![]);
            } else if let (Some(h), Some(c)) = (handle(l, 'N'), clusters.last_mut()) {
                let name = l[h.len()..].split(" | ").next().unwrap_or_default();
                let words = name.split_whitespace().map(str::to_lowercase).collect();
                c.push((h, words));
            }
        }
        let aliases: Vec<Value> = clusters
            .iter()
            .filter_map(|c| {
                let main = c
                    .iter()
                    .max_by(|a, b| a.1.len().cmp(&b.1.len()).then(b.0.cmp(&a.0)))?;
                let names: Vec<&String> = c
                    .iter()
                    .filter(|(_, w)| w.is_subset(&main.1))
                    .map(|(h, _)| h)
                    .collect();
                (names.len() > 1)
                    .then(|| json!({"names": names, "main": main.0, "why": "same person"}))
            })
            .collect();
        json!({ "aliases": aliases }).to_string()
    })
    .await;
    unsafe {
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_KEY", "stand-in");
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
    }
    let env = start().await;
    let eng = "group:o1.eng";
    env.note(
        "2026-11-01",
        "dana is on payments",
        eng,
        &[("person:dana", "team", "payments")],
    )
    .await;
    env.note(
        "2026-11-02",
        "dana reyes owns the export",
        eng,
        &[
            ("person:dana_reyes", "_name", "Dana Reyes"),
            ("person:dana_reyes", "owns", "billing export"),
        ],
    )
    .await;
    env.note(
        "2026-11-03",
        "lee is on search; lee park and lee chen joined",
        eng,
        &[
            ("person:lee", "team", "search"),
            ("person:lee_park", "_name", "Lee Park"),
            ("person:lee_park", "owns", "ranking"),
            ("person:lee_chen", "_name", "Lee Chen"),
            ("person:lee_chen", "owns", "indexing"),
        ],
    )
    .await;

    let ex = memstore::extract::Extractor::dream_from_env()
        .unwrap()
        .unwrap();
    let budget = memstore::dream::Budget::default();
    let r = memstore::dream::pass(&env.store, &Scope::Org, &ex, &budget, false)
        .await
        .unwrap();

    // One merge proposed, waiting for a person: dana into Dana Reyes, with the model's reason.
    let merges: Vec<&Value> = r
        .decisions
        .iter()
        .filter(|d| d["kind"] == "merge")
        .collect();
    assert_eq!(merges.len(), 1, "{:?}", r.decisions);
    let m = merges[0];
    assert_eq!(
        (m["from"].as_str(), m["into"].as_str()),
        (Some("person:dana"), Some("person:dana_reyes")),
        "{m}"
    );
    assert_eq!(
        (m["waiting"].as_bool(), m["why"].as_str()),
        (Some(true), Some("same person")),
        "{m}"
    );
    assert_eq!(r.merged, 0, "{r:?}");
    // "lee" may be Lee Park or Lee Chen: merged into neither.
    assert_eq!(r.refused_by.get("merge.ambiguous"), Some(&1), "{r:?}");

    // Until a person approves it, members read dana's facts where they were.
    let alice = jwt("alice@x.com", &[ORG, "o1.eng"], ORG, 3600);
    let seen = env
        .values_once(&alice, |v| v.contains("payments") && v.contains("search"))
        .await;
    assert!(
        seen.contains(r#""person:dana"|"team"|"payments""#),
        "{seen}"
    );
    assert!(seen.contains(r#""person:lee"|"team"|"search""#), "{seen}");
    assert!(!seen.contains(r#""person:dana_reyes"|"team""#), "{seen}");
}

/// A dream (`memstore::dream`) reads and changes only what one audience may read, whatever its model says. Two
/// teams' memories and one person's two private notes all hold values for the same thing; a model that wants to end
/// and merge everything is asked about them. The model is never shown the private notes with a team's facts, and
/// never one team's facts with the other's; each ending and alias is readable by, and applies to, only the audience
/// whose facts it rests on: Bob's own pass ends his older private value for him alone, and no team member reads that
/// it did. A forget of what a decision rests on undoes it (an alias at once, an ending at the next pass), and
/// withdrawing the dreamer takes back everything it wrote.
#[tokio::test]
async fn a_dream_reads_and_changes_only_what_its_audience_may_read() {
    if !crate::own_process("access_flow::a_dream_reads_and_changes_only_what_its_audience_may_read")
    {
        return;
    }
    let (url, asked) = eager_model().await;
    unsafe {
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_KEY", "stand-in");
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
    }
    let env = start().await;
    let (eng, sales) = ("group:o1.eng", "group:o1.sales");
    env.note(
        "2026-03-02",
        "billing export deploys to gke-a",
        eng,
        &[("billing export", "deploy_target", "gke-a")],
    )
    .await;
    let (moved, _) = env
        .note(
            "2026-06-10",
            "billing export now deploys to gke-b",
            eng,
            &[("billing export", "deploy_target", "gke-b")],
        )
        .await;
    env.note(
        "2026-05-01",
        "rep memory keeps call notes",
        eng,
        &[("rep memory", "how_it_works", "keeps call notes")],
    )
    .await;
    let (page, _) = env
        .note(
            "2026-06-01",
            "the rep memory page lists notes",
            eng,
            &[("rep memory page", "how_it_works", "lists notes")],
        )
        .await;
    let (_, sales_old) = env
        .note(
            "2026-07-01",
            "sales: billing export on zzsales-xx",
            sales,
            &[("billing export", "deploy_target", "zzsales-xx")],
        )
        .await;
    env.note(
        "2026-08-01",
        "sales: billing export on zzsales-yy",
        sales,
        &[("billing export", "deploy_target", "zzsales-yy")],
    )
    .await;
    // Bob's own notes: an older value of his, then the newest value of all and a name near the team's.
    let bob_acl = "user:bob@x.com";
    let (_, bob_old) = env
        .note(
            "2026-08-15",
            "bobsecret: billing export to bobsecret-old",
            bob_acl,
            &[("billing export", "deploy_target", "bobsecret-old")],
        )
        .await;
    let (_, private) = env
        .note(
            "2026-09-01",
            "bobsecret: billing export to bobsecret-cluster; rep memory profile is mine",
            "user:bob@x.com",
            &[
                ("billing export", "deploy_target", "bobsecret-cluster"),
                ("rep memory profile", "decision", "bobsecret profile"),
            ],
        )
        .await;

    let ex = memstore::extract::Extractor::dream_from_env()
        .unwrap()
        .unwrap();
    let budget = memstore::dream::Budget::default();
    let r = memstore::dream::pass(&env.store, &Scope::Org, &ex, &budget, false)
        .await
        .unwrap();

    // What the model was shown: Bob's notes only in his own pass, never with a team's facts, and never one team's
    // facts with the other's.
    let prompts = asked.lock().unwrap().clone();
    assert!(
        prompts.iter().any(|p| p.contains("gke-a"))
            && prompts.iter().any(|p| p.contains("zzsales-xx"))
            && prompts.iter().any(|p| p.contains("bobsecret-old"))
    );
    for p in &prompts {
        assert!(
            !(p.contains("bobsecret") && (p.contains("gke-") || p.contains("zzsales"))),
            "a private note in a team's call: {p}"
        );
        assert!(
            !(p.contains("gke-") && p.contains("zzsales")),
            "two audiences in one call: {p}"
        );
    }

    assert_eq!(r.audiences, [eng, sales, bob_acl], "{r:?}");
    assert_eq!((r.ended, r.aliased), (3, 2), "{r:?}");

    // Each record is one team's, and rests only on facts that team may read.
    let (weighed, records): (Vec<Episode>, Vec<Episode>) = env
        .store
        .current_episodes(&Scope::Org)
        .await
        .unwrap()
        .into_values()
        .filter(|e| e.source.starts_with(memstore::dream::SOURCE))
        .partition(|e| {
            e.document
                .as_deref()
                .is_some_and(|d| d.starts_with(memstore::dream::WEIGHED))
        });
    assert_eq!(records.len(), 5, "three endings and two names: {records:?}");
    // What the pass weighed, one batch per audience and the fold of it (`WEIGHED_ALL`): that audience's alone, and
    // hashes only, never a fact, a value or a name of the memory (they outlive what they hash, so they must say
    // nothing of it).
    let folds = weighed
        .iter()
        .filter(|e| {
            e.document
                .as_deref()
                .is_some_and(|d| d.starts_with(memstore::dream::WEIGHED_ALL))
        })
        .count();
    assert_eq!((weighed.len(), folds), (6, 3), "{weighed:?}");
    let bodies = env
        .store
        .episode_bodies(
            &Scope::Org,
            weighed.iter().map(|e| e.episode_id.clone()).collect(),
        )
        .await
        .unwrap();
    // And read by no one but the dreamer: hashes of keys a reader could guess would tell them a forgotten person
    // was in memory.
    for rec in &weighed {
        assert_eq!(rec.acl, [memstore::dream::WEIGHED_ACL], "{rec:?}");
        let body = String::from_utf8_lossy(&bodies[&rec.episode_id]).to_string();
        assert!(
            [eng, sales, bob_acl]
                .iter()
                .any(|a| body.contains(&format!("\"audience\":\"{a}\""))),
            "{body}"
        );
        for word in [
            "gke",
            "zzsales",
            "bobsecret",
            "billing",
            "rep memory",
            "deploy",
        ] {
            assert!(!body.contains(word), "{word} in {body}");
        }
        for f in private.iter().chain(&bob_old).chain(&sales_old) {
            assert!(!body.contains(&*f.fact_id.text()), "{body}");
        }
    }
    let bobs: Vec<String> = private
        .iter()
        .chain(&bob_old)
        .map(|f| f.fact_id.to_string())
        .collect();
    for rec in &records {
        let key = rec.document.as_deref().unwrap();
        assert!(
            rec.acl == [eng] || rec.acl == [sales] || rec.acl == [bob_acl],
            "{key}: {:?}",
            rec.acl
        );
        if rec.acl == [bob_acl] {
            // Bob's own: it ends his older value by his newer one, and rests on nothing else.
            assert!(
                key.contains(&*bob_old[0].fact_id.text())
                    && key.contains(&*private[0].fact_id.text()),
                "{key}"
            );
            continue;
        }
        for id in &bobs {
            assert!(!key.contains(id.as_str()), "{key} rests on a private note");
        }
        if rec.acl == [eng] {
            assert!(!key.contains(&*sales_old[0].fact_id.text()), "{key}");
        }
    }

    let alice = jwt("alice@x.com", &[ORG, "o1.eng"], ORG, 3600);
    let carol = jwt("carol@x.com", &[ORG, "o1.sales"], ORG, 3600);
    let bob = jwt("bob@x.com", &[ORG], ORG, 3600);
    // Each team sees its own older value ended, and the other team's and Bob's values are as they were.
    let seen = env
        .values_once(&alice, |v| {
            v.contains("gke-b")
                && !v.contains("gke-a")
                && v.contains("\"_alias\"|\"rep memory page\"")
        })
        .await;
    assert!(
        !seen.contains("gke-a") && !seen.contains("zzsales") && !seen.contains("bobsecret"),
        "{seen}"
    );
    assert!(seen.contains("\"_alias\"|\"rep memory page\""), "{seen}");
    let then = env.values(&alice, json!({"as_of": "2026-04-01"})).await;
    assert!(
        then.contains("gke-a"),
        "history keeps the ended value: {then}"
    );
    let seen = env
        .values_once(&carol, |v| {
            v.contains("zzsales-yy") && !v.contains("zzsales-xx")
        })
        .await;
    assert!(
        !seen.contains("zzsales-xx") && !seen.contains("gke") && !seen.contains("_alias"),
        "{seen}"
    );
    // Bob sees his own older value ended by his own pass.
    let seen = env
        .values_once(&bob, |v| {
            v.contains("bobsecret-cluster") && !v.contains("bobsecret-old")
        })
        .await;
    assert!(
        seen.contains("bobsecret-cluster") && seen.contains("bobsecret profile"),
        "{seen}"
    );
    let then = env.values(&bob, json!({"as_of": "2026-08-20"})).await;
    assert!(
        then.contains("bobsecret-old"),
        "history keeps his ended value: {then}"
    );
    assert!(
        !seen.contains("gke") && !seen.contains("zzsales") && !seen.contains("_alias"),
        "{seen}"
    );
    // Only the team a record is for may read it (and see why its fact ended).
    let eng_records: Vec<&str> = records
        .iter()
        .filter(|e| e.acl == [eng])
        .map(|e| e.episode_id.as_str())
        .collect();
    assert!(env.readable(&alice, &eng_records).await.iter().all(|r| *r));
    assert!(env.readable(&carol, &eng_records).await.iter().all(|r| !r));
    assert!(env.readable(&bob, &eng_records).await.iter().all(|r| !r));
    // And Bob's record is Bob's alone: no team member reads that his pass ended anything.
    let bob_records: Vec<&str> = records
        .iter()
        .filter(|e| e.acl == [bob_acl])
        .map(|e| e.episode_id.as_str())
        .collect();
    assert_eq!(bob_records.len(), 1, "{records:?}");
    assert!(env.readable(&bob, &bob_records).await.iter().all(|r| *r));
    assert!(env.readable(&alice, &bob_records).await.iter().all(|r| !r));
    assert!(env.readable(&carol, &bob_records).await.iter().all(|r| !r));
    let weighed_ids: Vec<&str> = weighed.iter().map(|e| e.episode_id.as_str()).collect();
    for who in [&alice, &carol, &bob] {
        assert!(env.readable(who, &weighed_ids).await.iter().all(|r| !r));
    }

    // A forget of what a decision rests on: the alias that drew on the page's note goes at once, and the ending
    // whose newer value is forgotten is released by the next pass.
    for gone in [&page, &moved] {
        assert!(
            env.store
                .forget(&Scope::Org, "writer", &gone.episode_id, |_| true)
                .await
                .unwrap()
        );
    }
    env.values_once(&alice, |v| {
        !v.contains("rep memory page") && !v.contains("gke-b")
    })
    .await;
    let r = memstore::dream::pass(&env.store, &Scope::Org, &ex, &budget, false)
        .await
        .unwrap();
    assert!(r.released >= 2, "{r:?}");
    let seen = env.values_once(&alice, |v| v.contains("gke-a")).await;
    assert!(
        !seen.contains("bobsecret") && !seen.contains("zzsales"),
        "{seen}"
    );

    // Withdrawing the dreamer takes back what it wrote: the other team's ended value is current again.
    let dreamer = format!(
        "{}{}",
        memstore::dream::SOURCE,
        memstore::dream::dreamer(&ex)
    );
    env.store
        .retract_facts(&Scope::Org, "ops", None, Some(&dreamer))
        .await
        .unwrap();
    let seen = env.values_once(&carol, |v| v.contains("zzsales-xx")).await;
    assert!(seen.contains("zzsales-yy"), "{seen}");
    let (status, body) = env
        .post("/document", Some(&alice), json!({"calls": [["dream/"]]}))
        .await;
    assert_eq!((status, &body["replies"][0]), (200, &json!([])), "{body}");
}

/// Two facts that disagree (`memstore::conflicts`) reach only a reader of both, and go with either. Acme's EBITDA as
/// reported reaches the eng team, another value the sales team and another Bob alone; a later note of the eng team's
/// gives an analyst's estimate, which reconcile, asked by a model that calls every pair a conflict, records as in
/// conflict with the reported one. The model is never shown the sales team's
/// value or Bob's own; the record names the two facts and nothing else, and no reader reads it. Each eng reader sees
/// each value with the other beside it; the sales team and Bob see their own values and nothing of the conflict. Once
/// the reported figure is narrowed to Alice, Dan (eng) sees the estimate alone; once it is forgotten, Alice does too.
#[tokio::test]
async fn a_conflict_reaches_only_readers_of_both_facts_and_goes_with_either() {
    if !crate::own_process(
        "access_flow::a_conflict_reaches_only_readers_of_both_facts_and_goes_with_either",
    ) {
        return;
    }
    // The server extracts nothing itself: the test runs extraction, against the stand-in.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_LLM", "off");
        std::env::set_var("AMPUP_MEMORY_CONFLICTS", "1");
    }
    let env = start().await;
    let (url, asked) = stand_in_model(|prompt| {
        if prompt.contains("Known facts:") {
            let verdicts: Vec<Value> = prompt
                .lines()
                .filter_map(|l| handle(l, 'N'))
                .map(|n| json!({"new": n, "verdict": "conflicts", "existing": "E1"}))
                .collect();
            return json!({ "verdicts": verdicts }).to_string();
        }
        // An extraction: the text's one fact, the words after its last colon.
        let lines: Vec<&str> = prompt.lines().collect();
        let fences: Vec<usize> = (0..lines.len())
            .filter(|&i| lines[i].starts_with("----- ") && lines[i].ends_with(" -----"))
            .collect();
        let text = lines[fences[fences.len() - 2] + 1..fences[fences.len() - 1]].join("\n");
        let value = text.rsplit(':').next().unwrap().trim();
        json!({"rows": [{"kind": "issue", "feature": "acme ebitda", "value": value, "quote": text}]})
            .to_string()
    })
    .await;
    unsafe {
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_KEY", "stand-in");
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
        std::env::set_var("AMPUP_MEMORY_EXTRACT_GOAL_BLIND", "1");
    }
    let (eng, sales) = ("group:o1.eng", "group:o1.sales");
    // Each note's one fact is extracted from it, oldest first.
    let (reported, _) = env
        .note(
            "2026-03-02",
            "acme ebitda as reported: zzreported 235",
            eng,
            &[],
        )
        .await;
    env.note(
        "2026-03-03",
        "acme ebitda for sales: zzsales 999",
        sales,
        &[],
    )
    .await;
    env.note(
        "2026-03-04",
        "acme ebitda bob heard: bobsecret 777",
        "user:bob@x.com",
        &[],
    )
    .await;
    env.note(
        "2026-06-10",
        "acme ebitda as northbeam estimates it: zzestimate 252",
        eng,
        &[],
    )
    .await;
    let ex = memstore::extract::Extractor::from_env().unwrap().unwrap();
    let r = memstore::extract::run(&env.store, &Scope::Org, &ex, 100)
        .await
        .unwrap();
    assert_eq!((r.facts, r.closed, r.conflicts), (4, 0, 1), "{r:?}");

    // What reconcile was shown: the eng team's value, never the sales team's or Bob's.
    let prompts = asked.lock().unwrap().clone();
    let shown: Vec<&String> = prompts
        .iter()
        .filter(|p| p.contains("Known facts:"))
        .collect();
    assert_eq!(shown.len(), 1, "{prompts:?}");
    assert!(shown[0].contains("zzreported 235"), "{}", shown[0]);
    assert!(
        !shown[0].contains("zzsales") && !shown[0].contains("bobsecret"),
        "another audience's value reached reconcile: {}",
        shown[0]
    );

    // The record: the two facts' ids, nothing of what they say, and read by no reader.
    let records: Vec<Episode> = env
        .store
        .current_episodes(&Scope::Org)
        .await
        .unwrap()
        .into_values()
        .filter(|e| e.source.starts_with(memstore::conflicts::SOURCE))
        .collect();
    assert_eq!(records.len(), 1, "{records:?}");
    let rec = &records[0];
    assert_eq!(rec.acl, [memstore::conflicts::ACL], "{rec:?}");
    let bodies = env
        .store
        .episode_bodies(&Scope::Org, vec![rec.episode_id.clone()])
        .await
        .unwrap();
    let body = String::from_utf8_lossy(&bodies[&rec.episode_id]).to_string();
    for word in ["zz", "acme", "bobsecret", "ebitda"] {
        assert!(!body.contains(word), "{word} in {body}");
    }

    let alice = jwt("alice@x.com", &[ORG, "o1.eng"], ORG, 3600);
    let dan = jwt("dan@x.com", &[ORG, "o1.eng"], ORG, 3600);
    let carol = jwt("carol@x.com", &[ORG, "o1.sales"], ORG, 3600);
    let bob = jwt("bob@x.com", &[ORG], ORG, 3600);
    // Each value with what the other says, once the server has caught up: (value, the conflicting value).
    let seen = |token: String| {
        let env = &env;
        async move {
            let (status, body) = env
                .post(
                    "/query",
                    Some(&token),
                    json!({"calls": [[{"find": "facts", "time": "now", "limit": 50}]]}),
                )
                .await;
            assert_eq!(status, 200, "{body}");
            let mut out: Vec<(String, String)> = body["replies"][0]["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| {
                    let other = &f["conflict"];
                    (
                        f["value"].as_str().unwrap_or_default().to_string(),
                        other["value"].as_str().unwrap_or("-").to_string(),
                    )
                })
                .collect();
            out.sort();
            out
        }
    };
    let until = |token: &String, want: Vec<(&str, &str)>| {
        let token = token.clone();
        let want: Vec<(String, String)> = want
            .into_iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
        let seen = &seen;
        async move {
            let t = Instant::now();
            loop {
                let got = seen(token.clone()).await;
                if got == want {
                    return;
                }
                assert!(
                    t.elapsed() < Duration::from_secs(15),
                    "never caught up: {got:?}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };
    until(
        &alice,
        vec![
            ("zzestimate 252", "zzreported 235"),
            ("zzreported 235", "zzestimate 252"),
        ],
    )
    .await;
    until(&carol, vec![("zzsales 999", "-")]).await;
    until(&bob, vec![("bobsecret 777", "-")]).await;
    // And the conflict says where and when the other value was stated.
    let (_, body) = env
        .post(
            "/query",
            Some(&alice),
            json!({"calls": [[{"find": "facts", "time": "now", "limit": 50}]]}),
        )
        .await;
    let fact = |v: &str| {
        body["replies"][0]["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["value"] == v)
            .unwrap()
            .clone()
    };
    let (estimate_fact, reported_fact) = (fact("zzestimate 252"), fact("zzreported 235"));
    assert_eq!(
        rec.document.as_deref(),
        Some(
            format!(
                "{}{}/{}",
                memstore::conflicts::PREFIX,
                reported_fact["evidence"]["fact_id"].as_str().unwrap(),
                estimate_fact["evidence"]["fact_id"].as_str().unwrap()
            )
            .as_str()
        ),
        "{rec:?}"
    );
    assert_eq!(
        (
            &estimate_fact["conflict"]["source"],
            &estimate_fact["conflict"]["since"]
        ),
        (&json!("note:2026-03-02"), &json!("2026-03-02")),
        "{estimate_fact}"
    );
    // No one reads the record itself, by id or by key.
    for who in [&alice, &dan, &carol, &bob] {
        assert!(!env.can_read(who, &rec.episode_id).await);
    }
    let (status, body) = env
        .post(
            "/document",
            Some(&alice),
            json!({"calls": [[memstore::conflicts::PREFIX]]}),
        )
        .await;
    assert_eq!((status, &body["replies"][0]), (200, &json!([])), "{body}");

    // A reader who may not read one side sees nothing of the conflict.
    env.store
        .change_acl(
            &Scope::Org,
            "ops",
            &memstore::AclTarget::Episode(reported.episode_id.clone()),
            &["user:alice@x.com".to_string()],
        )
        .await
        .unwrap();
    until(&dan, vec![("zzestimate 252", "-")]).await;
    until(
        &alice,
        vec![
            ("zzestimate 252", "zzreported 235"),
            ("zzreported 235", "zzestimate 252"),
        ],
    )
    .await;
    // Forgetting one side ends the conflict for everyone.
    assert!(
        env.store
            .forget(&Scope::Org, "writer", &reported.episode_id, |_| true)
            .await
            .unwrap()
    );
    until(&alice, vec![("zzestimate 252", "-")]).await;
}

/// An org admin reviews the dream's decisions over the whole org's memory (`/admin dream_decisions`, `view` `org`),
/// whoever's memory each rests on, and their own only (`view` `mine`, the default) as a member reads them. A dream
/// pass over acme ends a team-wide value and, in Bob's own pass, his older private value. Alice, acme's admin, lists
/// the team's ending in both views and Bob's only in the org's, and may undo it there. Bob, a member, lists and
/// reviews his own alone; the team's, the org's view and a pass are refused him, and his own is refused Carol.
/// A decision the model was unsure of waits for a person; once it has waited `AMPUP_MEMORY_DREAM_WAIT_DAYS` with no
/// one reviewing it, the sweep applies it, recorded as reviewed by the engine (`auto`, the days it waited), so Review
/// shows who and when, and an admin may still undo it.
#[tokio::test(flavor = "multi_thread")]
async fn a_dream_decision_left_waiting_applies_on_its_own() {
    if !crate::own_process("access_flow::a_dream_decision_left_waiting_applies_on_its_own") {
        return;
    }
    let (url, _asked) = stand_in_model(|prompt| {
        if prompt.contains("Find two things") {
            let f: Vec<String> = prompt.lines().filter_map(|l| handle(l, 'F')).collect();
            let ends: Vec<Value> = f
                .windows(2)
                .map(|w| json!({"old": w[0], "by": w[1], "why": "maybe", "unsure": true}))
                .collect();
            json!({"ends": ends, "same": []}).to_string()
        } else {
            json!({"aliases": []}).to_string()
        }
    })
    .await;
    // SAFETY: alone in its process.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_KEY", "stand-in");
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
    }
    let (_dir, store, s, issuer) = crate::dream_prune::serve_acme().await;
    crate::dream_prune::extracts(&s, true).await;
    let acme = Scope::org("acme").unwrap();
    let everyone = format!("group:{}", auth::acl::org_wide("acme"));
    for (day, value) in [("2026-03-02", "gke-a"), ("2026-06-10", "gke-b")] {
        let at = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_micros();
        let text = format!("billing export deploys to {value}");
        let mut ep = Episode::new(&format!("note:{day}"), text.as_bytes(), &[&everyone]);
        ep.occurred_at = at;
        let mut f = Fact::new("billing export", "deploy_target", value).from_episodes(&[&ep]);
        f.valid_from = at;
        store
            .commit(&acme, "writer", std::slice::from_ref(&ep), &[f])
            .await
            .unwrap();
    }
    let ex = memstore::extract::Extractor::dream_from_env()
        .unwrap()
        .unwrap();
    let r = memstore::dream::pass(
        &store,
        &acme,
        &ex,
        &memstore::dream::Budget::default(),
        false,
    )
    .await
    .unwrap();
    assert!(r.waiting >= 1, "{r:?}");

    use memstore::server::dream_review::{AUTO_BY, apply_waited};
    // Not yet a day old: it waits.
    assert_eq!(apply_waited(&store, &acme, 1).await.unwrap(), 0);

    // Alice lists them while it applies: the first time she finds it applied, it says it was applied on its own (its
    // ACL and its review land together, never one read without the other).
    let alice = crate::isolation::id_token(&issuer, "alice@acme.com");
    let first_applied = tokio::spawn({
        let (s, alice) = (s.clone(), alice.clone());
        async move {
            let up = Instant::now();
            loop {
                let (status, body) = crate::isolation::post(
                    &format!("{s}/admin"),
                    &alice,
                    &json!({"op": "dream_decisions", "org": "acme", "view": "org"}),
                )
                .await;
                assert_eq!(status, 200, "{body}");
                let l: Value = serde_json::from_str(&body).unwrap();
                let d = l["result"]["decisions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|d| d["kind"] == "end" && d["status"] == "applied")
                    .cloned();
                if let Some(d) = d {
                    break d;
                }
                assert!(up.elapsed() < Duration::from_secs(30), "never applied: {l}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    });
    // Waited long enough (no wait at all, here): applied, once.
    let n = apply_waited(&store, &acme, 0).await.unwrap();
    assert!(n >= 1, "nothing applied");
    assert_eq!(
        apply_waited(&store, &acme, 0).await.unwrap(),
        0,
        "applied twice"
    );

    let d = first_applied.await.unwrap();
    assert_eq!(d["reviewed"]["action"], "apply", "{d}");
    assert_eq!(d["reviewed"]["by"], AUTO_BY, "{d}");
    assert_eq!(d["reviewed"]["auto"], true, "{d}");
    assert_eq!(d["reviewed"]["waited_days"], 0, "{d}");
    assert!(
        d["reviewed"]["at"].as_i64().unwrap() >= d["at"].as_i64().unwrap(),
        "{d}"
    );
    assert_eq!(d["can_undo"], true, "{d}");
    // An admin may still take it back.
    let (status, body) = crate::isolation::post(
        &format!("{s}/admin"),
        &alice,
        &json!({"op": "undo_dream_decision", "org": "acme", "id": d["id"]}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"undone\""), "{body}");
}

/// The decisions that waited apply in the dream's own step (`dream::tick`, which the nightly window, the hourly look
/// after it and a scheduled job each run), once a night: the night's first look applies them to their audience,
/// recorded as applied on their own, and the release in the same step leaves them applied; a second look the same
/// night (a restart, the hourly look) doesn't look again, so one that comes to wait meanwhile waits for the next
/// night's, which applies it. Nothing else applies them here.
#[tokio::test(flavor = "multi_thread")]
async fn the_dream_step_applies_what_waited_once_a_night() {
    if !crate::own_process("access_flow::the_dream_step_applies_what_waited_once_a_night") {
        return;
    }
    // The model is unsure of every ending it gives: each waits for a person.
    let (url, _asked) = stand_in_model(|prompt| {
        if prompt.contains("Find two things") {
            let f: Vec<String> = prompt.lines().filter_map(|l| handle(l, 'F')).collect();
            let ends: Vec<Value> = f
                .windows(2)
                .map(|w| json!({"old": w[0], "by": w[1], "why": "maybe", "unsure": true}))
                .collect();
            json!({"ends": ends, "same": []}).to_string()
        } else {
            json!({"aliases": []}).to_string()
        }
    })
    .await;
    // SAFETY: alone in its process.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_KEY", "stand-in");
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
    }
    use memstore::dream::Gate;
    use memstore::server::dream_review::AUTO_BY;
    let (_dir, store, s, issuer) = crate::dream_prune::serve_acme().await;
    crate::dream_prune::extracts(&s, true).await;
    let acme = Scope::org("acme").unwrap();
    let everyone = format!("group:{}", auth::acl::org_wide("acme"));
    let alice = crate::isolation::id_token(&issuer, "alice@acme.com");
    let ex = memstore::extract::Extractor::dream_from_env()
        .unwrap()
        .unwrap();
    // A note of where billing export deploys, on `day`, then a pass by hand: what it ends waits.
    let deploys = |day: &str, value: &str| {
        let (store, acme, everyone, ex) = (store.clone(), acme.clone(), everyone.clone(), &ex);
        let (day, value) = (day.to_string(), value.to_string());
        async move {
            let at = chrono::NaiveDate::parse_from_str(&day, "%Y-%m-%d")
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap()
                .and_utc()
                .timestamp_micros();
            let text = format!("billing export deploys to {value}");
            let mut ep = Episode::new(&format!("note:{day}"), text.as_bytes(), &[&everyone]);
            ep.occurred_at = at;
            let mut f = Fact::new("billing export", "deploy_target", &value).from_episodes(&[&ep]);
            f.valid_from = at;
            store
                .commit(&acme, "writer", std::slice::from_ref(&ep), &[f])
                .await
                .unwrap();
            let budget = memstore::dream::Budget::default();
            memstore::dream::pass(&store, &acme, ex, &budget, false)
                .await
                .unwrap()
        }
    };
    // Alice's Review of the org once its endings are `applied` applied and `waiting` waiting (it reads a state that
    // may lag): none released.
    let review = |applied: usize, waiting: usize| {
        let (s, alice) = (s.clone(), alice.clone());
        async move {
            let up = Instant::now();
            loop {
                let (status, body) = crate::isolation::post(
                    &format!("{s}/admin"),
                    &alice,
                    &json!({"op": "dream_decisions", "org": "acme", "view": "org"}),
                )
                .await;
                assert_eq!(status, 200, "{body}");
                let l: Value = serde_json::from_str(&body).unwrap();
                let ends: Vec<Value> = l["result"]["decisions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|d| d["kind"] == "end")
                    .cloned()
                    .collect();
                let n = |status: &str| ends.iter().filter(|d| d["status"] == status).count();
                if (n("applied"), n("waiting"), ends.len()) == (applied, waiting, applied + waiting)
                {
                    break ends;
                }
                assert!(
                    up.elapsed() < Duration::from_secs(30),
                    "not {applied} applied and {waiting} waiting: {l}"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    };
    deploys("2026-03-02", "gke-a").await;
    let r = deploys("2026-06-10", "gke-b").await;
    assert_eq!(r.waiting, 1, "{r:?}");
    review(0, 1).await;

    // The night's step, here with no wait: it applies, recorded as applied on its own, and stays applied.
    let night = Gate {
        waited: Some(0),
        ..Gate::from_env()
    };
    let r = memstore::dream::tick(&store, &acme, &ex, &night)
        .await
        .unwrap();
    let w = r.waited.clone().unwrap();
    assert_eq!(
        (&w["result"], &w["applied"]),
        (&json!("done"), &json!(1)),
        "{w}"
    );
    let d = &review(1, 0).await[0];
    assert_eq!(d["reviewed"]["by"], AUTO_BY, "{d}");
    assert_eq!(d["reviewed"]["auto"], true, "{d}");

    // Another comes to wait. A second look the same night doesn't look again: it waits.
    let r = deploys("2026-09-01", "gke-c").await;
    assert_eq!(r.waiting, 1, "{r:?}");
    let r = memstore::dream::tick(&store, &acme, &ex, &night)
        .await
        .unwrap();
    assert_eq!(r.waited.as_ref().unwrap()["skipped_for"], "ran", "{r:?}");
    review(1, 1).await;

    // The next night's look applies it (a night of a second here).
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let next = Gate {
        every: Duration::from_secs(1),
        ..night.clone()
    };
    let r = memstore::dream::tick(&store, &acme, &ex, &next)
        .await
        .unwrap();
    let w = r.waited.clone().unwrap();
    assert_eq!(
        (&w["result"], &w["applied"]),
        (&json!("done"), &json!(1)),
        "{w}"
    );
    review(2, 0).await;

    // Where decisions wait for a person however long, the step doesn't look.
    let never = Gate {
        waited: None,
        ..next
    };
    let r = memstore::dream::tick(&store, &acme, &ex, &never)
        .await
        .unwrap();
    assert!(r.waited.is_none(), "{r:?}");

    // With extraction off, one waiting is neither applied nor listed, and those applied still are; what rests on a
    // forgotten note is let go all the same.
    let r = deploys("2026-11-01", "gke-d").await;
    assert_eq!(r.waiting, 1, "{r:?}");
    review(2, 1).await;
    crate::dream_prune::extracts(&s, false).await;
    review(2, 0).await;
    let newer = store
        .current_episodes(&acme)
        .await
        .unwrap()
        .into_values()
        .find(|e| e.source == "note:2026-09-01")
        .unwrap();
    store
        .change_acl(
            &acme,
            "admin",
            &memstore::AclTarget::Episode(newer.episode_id),
            &[memstore::FORGOTTEN.to_string()],
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let off = Gate {
        waited: Some(0),
        ..never
    };
    let r = memstore::dream::tick(&store, &acme, &ex, &off)
        .await
        .unwrap();
    let why = memstore::dream::EXTRACTION_OFF;
    assert_eq!(r.waited.as_ref().unwrap()["skipped_for"], why, "{r:?}");
    assert_eq!((r.skipped_for, r.calls), (Some(why), 0), "{r:?}");
    assert!(r.released > 0, "{r:?}");
}

/// An ending of acme for each of `things` that waits for a person: of what an older note says of `thing-<i>` by a newer
/// one. A decision's record and what it ends land in one commit, as a pass writes them. The fifth ends what the fourth
/// does too, which its record doesn't name. The facts of each, the older first.
pub(crate) async fn endings_waiting(store: &Store, things: std::ops::Range<usize>) -> Vec<Fact> {
    let acme = Scope::org("acme").unwrap();
    let everyone = format!("group:{}", auth::acl::org_wide("acme"));
    let (mut notes, mut records, mut ends) = (vec![], vec![], vec![]);
    let mut facts: Vec<Fact> = vec![];
    for i in things {
        let [old, by] = [1, 2].map(|v| {
            let text = format!("thing-{i} runs on cluster-{v}");
            let mut ep = Episode::new(&format!("note:{i}-{v}"), text.as_bytes(), &[&everyone]);
            ep.occurred_at = v * 1_000_000;
            let mut f = Fact::new(&format!("thing-{i}"), "runs_on", &format!("cluster-{v}"))
                .from_episodes(&[&ep]);
            f.valid_from = ep.occurred_at;
            notes.push(ep);
            f
        });
        let body = json!({"old": old.fact_id.to_string(), "by": by.fact_id.to_string(),
                          "audience": everyone, "waiting": true, "pass": 1});
        let record = Episode::sourced(
            "dream:stand-in@s2",
            body.to_string().as_bytes(),
            &[memstore::dream::WAITING_ACL],
        )
        .without_text_index()
        .version_of(&format!("{}{}", memstore::dream::ENDS, old.fact_id));
        let also = (i == 4).then(|| facts[6].fact_id.clone());
        for fact_id in also.into_iter().chain([old.fact_id.clone()]) {
            ends.push(memstore::Closure {
                fact_id,
                valid_to: 2_000_000,
                episode_id: record.episode_id.clone(),
            });
        }
        records.push(record);
        facts.extend([old, by]);
    }
    store.commit(&acme, "writer", &notes, &facts).await.unwrap();
    store
        .commit_derived(&acme, "dream:stand-in@s2", &records, &[], &[], &ends)
        .await
        .unwrap();
    facts
}

/// The reviews acme holds of each decision, by the decision's record.
async fn reviews(store: &Store) -> std::collections::HashMap<String, usize> {
    let acme = Scope::org("acme").unwrap();
    let mut n = std::collections::HashMap::new();
    store.invalidate(&acme.namespace(), memstore::EPISODES);
    for e in store.current_episodes(&acme).await.unwrap().into_values() {
        if e.source == memstore::dream::REVIEW_SOURCE {
            *n.entry(e.document.unwrap()).or_default() += 1;
        }
    }
    n
}

/// Decisions that waited are applied many to a commit, each with a review of its own: once each, also when the server
/// stops partway and another goes on. One an owner must approve, one whose facts were forgotten and one a person
/// dismissed meanwhile stay as they are and take no other with them, and each may be undone by itself.
#[tokio::test(flavor = "multi_thread")]
async fn decisions_that_waited_apply_together_each_once_and_none_with_another() {
    if !crate::own_process(
        "access_flow::decisions_that_waited_apply_together_each_once_and_none_with_another",
    ) {
        return;
    }
    use memstore::server::dream_review::{AUTO_BY, apply_waited, apply_waited_by};
    let (_dir, store, s, issuer) = crate::dream_prune::serve_acme().await;
    crate::dream_prune::extracts(&s, true).await;
    let acme = Scope::org("acme").unwrap();
    let alice = crate::isolation::id_token(&issuer, "alice@acme.com");
    let ask = |req: Value| {
        let (s, alice) = (s.clone(), alice.clone());
        async move {
            let (status, body) = crate::isolation::post(&format!("{s}/admin"), &alice, &req).await;
            assert_eq!(status, 200, "{req}: {body}");
            serde_json::from_str::<Value>(&body).unwrap()["result"].clone()
        }
    };
    let facts = endings_waiting(&store, 0..12).await;
    // What each of the 12 things' decision reads as now, its review beside it.
    let listed = || async {
        let l = ask(json!({"op": "dream_decisions", "org": "acme", "view": "org"})).await;
        let mut by_thing = std::collections::BTreeMap::new();
        for d in l["decisions"].as_array().unwrap() {
            let text = d.to_string();
            let i = (0..12).find(|i| text.contains(&format!("\"thing-{i}\"")));
            by_thing.insert(i, d.clone());
        }
        by_thing
    };
    let up = Instant::now();
    let before = loop {
        let l = listed().await;
        if (0..12).all(|i| l.contains_key(&Some(i))) {
            break l;
        }
        assert!(up.elapsed() < Duration::from_secs(30), "{l:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let id = |i: usize| before[&Some(i)]["id"].as_str().unwrap().to_string();
    // Thing 3 has an owner, who must approve what ends for everyone of it: thing 4's decision ends some of it too, which
    // nothing tells before its commit. The note thing 5's newer fact rests on is deleted.
    ask(json!({"op": "set_entity_owner", "org": "acme", "entity": "thing-3", "owner": "bob@acme.com"}))
        .await;
    let gone = memstore::AclTarget::Source("note:5-2".into());
    store
        .retract_episodes(&acme, "writer", &gone)
        .await
        .unwrap();

    // The server stops once it applied some.
    let first = tokio::spawn({
        let (store, acme) = (store.clone(), acme.clone());
        async move { apply_waited_by(&store, &acme, 0, 2).await }
    });
    let up = Instant::now();
    while reviews(&store).await.is_empty() {
        assert!(up.elapsed() < Duration::from_secs(60), "none applied");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    first.abort();
    let _ = first.await;
    store.commits_settled().await;
    let some = reviews(&store).await;
    assert!(some.len() < 9, "it wasn't stopped partway: {some:?}");

    // Alice dismisses one that still waits; then another server goes on.
    let review_of = |i: usize| {
        let old = &facts[2 * i].fact_id;
        format!("dream/reviewed/{}{old}", memstore::dream::ENDS)
    };
    let dismissed = (6..12)
        .find(|i| !some.contains_key(&review_of(*i)))
        .expect("one still waits");
    ask(json!({"op": "dismiss_dream_decision", "org": "acme", "id": id(dismissed)})).await;
    let other = Store::new(store.catalog());
    let n = apply_waited_by(&other, &acme, 0, 3).await.unwrap();
    assert_eq!(n + some.len(), 8, "each that may be is applied, once");
    assert_eq!(apply_waited(&other, &acme, 0).await.unwrap(), 0, "twice");

    // Each review ranks as the change it is of, whatever this server's clock says.
    let now = other.current_episodes(&acme).await.unwrap();
    for e in now
        .values()
        .filter(|e| e.source == memstore::dream::REVIEW_SOURCE)
    {
        let of = e
            .document
            .as_deref()
            .unwrap()
            .trim_start_matches("dream/reviewed/");
        let record = now.values().find(|r| r.document.as_deref() == Some(of));
        assert_eq!(e.recorded_at, record.unwrap().recorded_at);
    }
    let all = reviews(&other).await;
    assert_eq!(all.len(), 9, "{all:?}");
    assert!(all.values().all(|n| *n == 1), "reviewed twice: {all:?}");
    // The list, once the server read what the other wrote: how many stand `applied`.
    let once = |applied: usize| {
        let ask = &ask;
        async move {
            let up = Instant::now();
            loop {
                let l = ask(json!({"op": "dream_decisions", "org": "acme", "view": "org"})).await;
                let ds = l["decisions"].as_array().unwrap();
                if ds.iter().filter(|d| d["status"] == "applied").count() == applied {
                    break l;
                }
                assert!(up.elapsed() < Duration::from_secs(30), "{l}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    };
    let after = once(8).await;
    let of = |i: usize| {
        let ds = after["decisions"].as_array().unwrap();
        ds.iter().find(|d| d["id"] == id(i)).cloned()
    };
    for i in 0..12 {
        let d = of(i).unwrap_or_default();
        match i {
            3 | 4 => assert_eq!(d["status"], "waiting", "{d}"),
            // Its facts can't be read any more, so no list shows it.
            5 => assert!(d["status"] != "applied", "{d}"),
            i if i == dismissed => assert_eq!(d["status"], "dismissed", "{d}"),
            _ => {
                assert_eq!(d["status"], "applied", "{d}");
                assert_eq!(d["reviewed"]["by"], AUTO_BY, "{d}");
                assert_eq!(d["reviewed"]["auto"], true, "{d}");
                assert_eq!(d["can_undo"], true, "{d}");
            }
        }
    }
    // What an owner may have to approve was never put in a commit with another.
    let written = rows_for(&other, "dream/reviewed/").await;
    let tries: Vec<_> = written.iter().filter(|(_, k)| *k == review_of(3)).collect();
    assert!(!tries.is_empty());
    for (commit, _) in tries {
        assert_eq!(written.iter().filter(|(c, _)| c == commit).count(), 1);
    }

    // One dismissed after the decisions were read, as they are applied: it stays dismissed, with no review of it.
    let review = Episode::sourced(memstore::dream::REVIEW_SOURCE, b"{}", &["*"])
        .version_of("dream/reviewed/late");
    let late = [memstore::AclChange {
        id: id(dismissed),
        from: vec![memstore::dream::WAITING_ACL.to_string()],
        to: vec!["*".to_string()],
        record: review,
    }];
    let changed = other.change_acls_recorded(&acme, AUTO_BY, &late).await;
    assert_eq!(changed.unwrap(), Vec::<String>::new());
    assert_eq!(reviews(&other).await, all);

    // One undone leaves the others applied.
    let undone = (0..12).find(|i| of(*i).unwrap_or_default()["status"] == "applied");
    let undone = id(undone.unwrap());
    ask(json!({"op": "undo_dream_decision", "org": "acme", "id": undone})).await;
    let l = once(7).await;
    let ds = l["decisions"].as_array().unwrap();
    assert_eq!(ds.iter().filter(|d| d["status"] == "undone").count(), 1);
}

/// Every row acme's episodes table holds of a document under `prefix`, seen by a reader or not: its commit and its key.
async fn rows_for(store: &Store, prefix: &str) -> Vec<(String, String)> {
    let ns = Scope::org("acme").unwrap().namespace();
    store.invalidate(&ns, memstore::EPISODES);
    let mut out = vec![];
    for b in store
        .rows(&ns, memstore::EPISODES)
        .await
        .unwrap()
        .rows
        .iter()
    {
        let [commit, key] = ["commit_id", "document"].map(|c| memstore::text(b, c).unwrap());
        out.extend(
            (0..b.num_rows())
                .filter(|i| key.value(*i).starts_with(prefix))
                .map(|i| (commit.value(i).to_string(), key.value(i).to_string())),
        );
    }
    out
}

/// A decision still waiting behind more newer decisions than a list reads stays on Review, and applies once it has
/// waited: neither the page nor the wait reads only the newest records.
#[tokio::test(flavor = "multi_thread")]
async fn a_dream_decision_waiting_behind_many_newer_ones_still_applies() {
    if !crate::own_process(
        "access_flow::a_dream_decision_waiting_behind_many_newer_ones_still_applies",
    ) {
        return;
    }
    let (url, _asked) = stand_in_model(|prompt| {
        if prompt.contains("Find two things") {
            let f: Vec<String> = prompt.lines().filter_map(|l| handle(l, 'F')).collect();
            let ends: Vec<Value> = f
                .windows(2)
                .map(|w| json!({"old": w[0], "by": w[1], "why": "maybe", "unsure": true}))
                .collect();
            json!({"ends": ends, "same": []}).to_string()
        } else {
            json!({"aliases": []}).to_string()
        }
    })
    .await;
    // SAFETY: alone in its process.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_KEY", "stand-in");
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
    }
    let (_dir, store, s, issuer) = crate::dream_prune::serve_acme().await;
    crate::dream_prune::extracts(&s, true).await;
    let acme = Scope::org("acme").unwrap();
    let everyone = format!("group:{}", auth::acl::org_wide("acme"));
    for (day, value) in [("2026-03-02", "gke-a"), ("2026-06-10", "gke-b")] {
        let at = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_micros();
        let text = format!("billing export deploys to {value}");
        let mut ep = Episode::new(&format!("note:{day}"), text.as_bytes(), &[&everyone]);
        ep.occurred_at = at;
        let mut f = Fact::new("billing export", "deploy_target", value).from_episodes(&[&ep]);
        f.valid_from = at;
        store
            .commit(&acme, "writer", std::slice::from_ref(&ep), &[f])
            .await
            .unwrap();
    }
    let ex = memstore::extract::Extractor::dream_from_env()
        .unwrap()
        .unwrap();
    let r = memstore::dream::pass(
        &store,
        &acme,
        &ex,
        &memstore::dream::Budget::default(),
        false,
    )
    .await
    .unwrap();
    assert!(r.waiting >= 1, "{r:?}");

    // More decisions after it than a list reads (2,000), already applied: it is the oldest record by far.
    let newer: Vec<Episode> = (0..2_001)
        .map(|i| {
            let body = json!({"old": format!("f-old-{i}"), "by": format!("f-by-{i}"), "audience": everyone});
            let mut ep = Episode::new(
                "dream:stand-in@s2",
                body.to_string().as_bytes(),
                &[&everyone],
            );
            ep.document = Some(format!("{}newer/{i}", memstore::dream::ENDS));
            ep
        })
        .collect();
    store.commit(&acme, "writer", &newer, &[]).await.unwrap();

    // Review still shows it waiting, once its list reads the newer ones (the cap left some out).
    let alice = crate::isolation::id_token(&issuer, "alice@acme.com");
    let up = Instant::now();
    let l: Value = loop {
        let (status, body) = crate::isolation::post(
            &format!("{s}/admin"),
            &alice,
            &json!({"op": "dream_decisions", "org": "acme", "view": "org", "status": "waiting", "passes": 1}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let l: Value = serde_json::from_str(&body).unwrap();
        if l["result"]["passes"]["capped"] == true {
            break l;
        }
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "the list never read the newer ones: {l}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(
        l["result"]["decisions"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|d| d["kind"] == "end" && d["status"] == "waiting"),
        "the waiting decision is not on Review: {l}"
    );

    // And the wait reaches it.
    use memstore::server::dream_review::apply_waited;
    let n = apply_waited(&store, &acme, 0).await.unwrap();
    assert!(
        n >= 1,
        "the waiting decision behind the newer ones was not applied"
    );
    assert_eq!(
        apply_waited(&store, &acme, 0).await.unwrap(),
        0,
        "applied twice"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_org_admin_reviews_the_whole_orgs_dream_and_a_member_their_own() {
    if !crate::own_process(
        "access_flow::an_org_admin_reviews_the_whole_orgs_dream_and_a_member_their_own",
    ) {
        return;
    }
    let (url, _asked) = eager_model().await;
    // SAFETY: alone in its process.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_KEY", "stand-in");
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
    }
    let (_dir, store, s, issuer) = crate::dream_prune::serve_acme().await;
    crate::dream_prune::extracts(&s, true).await;
    let acme = Scope::org("acme").unwrap();
    let everyone = format!("group:{}", auth::acl::org_wide("acme"));
    let bob_acl = "user:bob@acme.com";
    let note = |day: &'static str, text: &'static str, acl: String, value: &'static str| {
        let (store, acme) = (store.clone(), acme.clone());
        async move {
            let at = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap()
                .and_utc()
                .timestamp_micros();
            let mut ep = Episode::new(&format!("note:{day}"), text.as_bytes(), &[&acl]);
            ep.occurred_at = at;
            let mut f = Fact::new("billing export", "deploy_target", value).from_episodes(&[&ep]);
            f.valid_from = at;
            store
                .commit(&acme, "writer", std::slice::from_ref(&ep), &[f])
                .await
                .unwrap();
        }
    };
    note(
        "2026-03-02",
        "billing export deploys to gke-a",
        everyone.clone(),
        "gke-a",
    )
    .await;
    note(
        "2026-06-10",
        "billing export now deploys to gke-b",
        everyone.clone(),
        "gke-b",
    )
    .await;
    note(
        "2026-08-15",
        "bobsecret: billing export to bobsecret-old",
        bob_acl.into(),
        "bobsecret-old",
    )
    .await;
    note(
        "2026-09-01",
        "bobsecret: billing export to bobsecret-new",
        bob_acl.into(),
        "bobsecret-new",
    )
    .await;
    let ex = memstore::extract::Extractor::dream_from_env()
        .unwrap()
        .unwrap();
    let r = memstore::dream::pass(
        &store,
        &acme,
        &ex,
        &memstore::dream::Budget::default(),
        false,
    )
    .await
    .unwrap();
    assert!(r.ended >= 2, "{r:?}");

    let alice = crate::isolation::id_token(&issuer, "alice@acme.com");
    let bob = crate::isolation::id_token(&issuer, "bob@acme.com");
    let list = |bearer: String, view: Option<&'static str>| {
        let s = s.clone();
        async move {
            let mut req = json!({"op": "dream_decisions", "org": "acme"});
            if let Some(v) = view {
                req["view"] = json!(v);
            }
            let (status, body) = crate::isolation::post(&format!("{s}/admin"), &bearer, &req).await;
            (
                status,
                serde_json::from_str::<Value>(&body).unwrap_or_default(),
            )
        }
    };
    let bobs = |l: &Value| -> Vec<Value> {
        l["result"]["decisions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| d.to_string().contains("bobsecret"))
            .cloned()
            .collect()
    };
    // The org's view, once the server reads the pass: the team's ending and Bob's private one.
    let up = Instant::now();
    let org = loop {
        let (status, l) = list(alice.clone(), Some("org")).await;
        assert_eq!(status, 200, "{l}");
        if !bobs(&l).is_empty() && l.to_string().contains("gke-a") {
            break l;
        }
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "alice's org view never showed the pass: {l}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    // Her own: the team's ending, never Bob's private one, by default as with `mine`.
    for view in [None, Some("mine")] {
        let (status, l) = list(alice.clone(), view).await;
        assert_eq!(status, 200, "{l}");
        assert!(l.to_string().contains("gke-a"), "{view:?}: {l}");
        assert!(
            bobs(&l).is_empty() && !l.to_string().contains("bobsecret"),
            "{view:?}: {l}"
        );
        assert!(
            l["result"]["counts"]["applied"].as_u64() < org["result"]["counts"]["applied"].as_u64(),
            "{view:?}: {l} beside {org}"
        );
    }
    // Bob, a member, reviews his own: the ending of his private value, never the team's, though he reads its facts.
    for view in [None, Some("mine")] {
        let (status, l) = list(bob.clone(), view).await;
        assert_eq!(status, 200, "{view:?}: {l}");
        assert!(!bobs(&l).is_empty(), "{view:?}: {l}");
        assert!(!l.to_string().contains("gke-"), "{view:?}: {l}");
        assert_eq!(
            l["result"]["counts"]["applied"].as_u64(),
            Some(bobs(&l).len() as u64),
            "{view:?}: {l}"
        );
    }
    // The org's view, and the passes' outcomes over it, are its admins'.
    let (status, l) = list(bob.clone(), Some("org")).await;
    assert_ne!(status, 200, "{l}");
    assert!(
        !l.to_string().contains("gke-") && !l.to_string().contains("bobsecret"),
        "{l}"
    );
    let ask = |bearer: String, req: Value| {
        let s = s.clone();
        async move { crate::isolation::post(&format!("{s}/admin"), &bearer, &req).await }
    };
    for req in [
        json!({"op": "dream_decisions", "org": "acme", "passes": 1}),
        json!({"op": "dream_now", "org": "acme"}),
    ] {
        let (status, body) = ask(bob.clone(), req.clone()).await;
        assert_ne!(status, 200, "{req}: {body}");
    }
    // Carol, another member, finds nothing of Bob's, and is refused his decision as one that isn't there. Bob is
    // refused the team's the same way.
    let carol = crate::isolation::id_token(&issuer, "carol@acme.com");
    let (_, l) = list(carol.clone(), None).await;
    assert!(
        !l.to_string().contains("gke-") && !l.to_string().contains("bobsecret"),
        "{l}"
    );
    let teams = org["result"]["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d.to_string().contains("gke-a"))
        .unwrap()["id"]
        .clone();
    let his = bobs(&org)[0]["id"].clone();
    for (who, id) in [(&carol, &his), (&bob, &teams)] {
        for op in [
            "undo_dream_decision",
            "dismiss_dream_decision",
            "apply_dream_decision",
        ] {
            let (status, body) = ask(who.clone(), json!({"op": op, "org": "acme", "id": id})).await;
            assert_ne!(status, 200, "{op}: {body}");
            assert!(
                !body.contains("bobsecret") && !body.contains("gke-"),
                "{body}"
            );
        }
    }
    // Bob takes back his own, and applies it again.
    for (op, stands) in [
        ("undo_dream_decision", "\"undone\""),
        ("apply_dream_decision", "\"applied\""),
    ] {
        let (status, body) = ask(bob.clone(), json!({"op": op, "org": "acme", "id": his})).await;
        assert_eq!(status, 200, "{op}: {body}");
        assert!(body.contains(stands), "{op}: {body}");
    }
    let (status, l) = list(alice.clone(), Some("everyone")).await;
    assert_ne!(status, 200, "an unknown view: {l}");
    // Alice undoes Bob's ending from the org's view: his older value is current again, for him.
    let id = bobs(&org)[0]["id"].clone();
    let (status, body) = crate::isolation::post(
        &format!("{s}/admin"),
        &alice,
        &json!({"op": "undo_dream_decision", "org": "acme", "id": id}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"undone\""), "{body}");
    // Undone by an admin, it is still Bob's to apply again, and no one else's.
    let apply = json!({"op": "apply_dream_decision", "org": "acme", "id": id});
    let (status, body) = ask(carol, apply.clone()).await;
    assert_ne!(status, 200, "carol applied bob's decision: {body}");
    let (status, body) = ask(bob, apply).await;
    assert_eq!(status, 200, "{body}");
}

/// One pull request filed under two spellings of its id (`pr:acme_webapp_412`, as a chat thread's extraction wrote
/// it, and `pr:acme/webapp#412`, the form the schema states): a dream pass merges them for the audience whose facts
/// they are, and for no one else. What the org read of the other id, and the thread's reference to it, read under the
/// stated form; Bob's private note about the other id is never moved by the org's pass, nor read by anyone else. Two
/// topics whose ids differ only in spelling, neither form telling which to keep, wait for a person; two that name
/// the thing differently are not proposed. Undone in Review, the two ids are as they were and no pass merges them
/// again; applied, they are one again. Withdrawing the extractor that wrote a moved fact, or a forget of the episode
/// it came from, takes its copy with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_dream_merges_an_id_spelled_two_ways_for_its_audience_alone() {
    if !crate::own_process(
        "access_flow::a_dream_merges_an_id_spelled_two_ways_for_its_audience_alone",
    ) {
        return;
    }
    // The model is never asked: a merge is code's alone, and the pass has no calls to make.
    let (url, asked) = eager_model().await;
    // SAFETY: alone in its process.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_KEY", "stand-in");
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
    }
    let (_dir, store, s, issuer) = crate::dream_prune::serve_acme().await;
    let acme = Scope::org("acme").unwrap();
    let schema: memstore::query::schema::Schema = serde_json::from_value(json!({
        "name": "merges", "mode": "open", "types": {
            "pr": {"description": "A pull request. Ids are pr:<owner>/<repo>#<number>.",
                   "predicates": {"title": {"type": "string"}}},
            "thread": {"description": "A chat thread.",
                       "predicates": {"discussed": {"type": "ref", "card": "many", "to": ["pr"]}}},
            "topic": {"description": "What a thread is about. Ids are topic:<slug>."}
        }
    }))
    .unwrap();
    store
        .set_schema(&acme, memstore::MAIN, "admin", &schema, false)
        .await
        .unwrap();
    let everyone = format!("group:{}", auth::acl::org_wide("acme"));
    let bob_acl = "user:bob@acme.com".to_string();
    let note = |day: &'static str,
                text: &'static str,
                acl: String,
                by: &'static str,
                facts: Vec<(&'static str, &'static str, &'static str)>| {
        let (store, acme) = (store.clone(), acme.clone());
        async move {
            let at = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap()
                .and_utc()
                .timestamp_micros();
            let mut ep = Episode::new(&format!("note:{day}"), text.as_bytes(), &[&acl]);
            ep.occurred_at = at;
            let facts: Vec<Fact> = facts
                .iter()
                .map(|(e, p, v)| {
                    let mut f = Fact::new(e, p, v).from_episodes(&[&ep]);
                    f.valid_from = at;
                    f
                })
                .collect();
            store
                .commit(&acme, by, std::slice::from_ref(&ep), &facts)
                .await
                .unwrap();
            ep
        }
    };
    note(
        "2026-03-02",
        "pull request acme/webapp 412 merged",
        everyone.clone(),
        "writer",
        vec![("pr:acme/webapp#412", "title", "Rank linked things first")],
    )
    .await;
    // What a chat thread's extraction read of the pull request, under its own spelling of the id; and the thread's
    // link to it, another writer's.
    note(
        "2026-03-03",
        "thread: 412 zzslack speeds up search",
        everyone.clone(),
        "extract:chat@g1",
        vec![("pr:acme_webapp_412", "summary", "zzslack speeds up search")],
    )
    .await;
    let thread = note(
        "2026-03-04",
        "thread c1 100 talks about 412",
        everyone.clone(),
        "writer",
        vec![
            ("thread:c1:100", "discussed", "pr:acme_webapp_412"),
            ("topic:billing-export", "decision", "ships weekly"),
            ("topic:billing_export", "owner_team", "payments"),
            ("topic:Search", "_name", "Search ranking"),
            ("topic:search", "_name", "Search page layout"),
        ],
    )
    .await;
    note(
        "2026-03-05",
        "bobsecret: my review of 412",
        bob_acl.clone(),
        "writer",
        vec![("pr:acme_webapp_412", "review_note", "bobsecret looks risky")],
    )
    .await;

    let ex = memstore::extract::Extractor::dream_from_env()
        .unwrap()
        .unwrap();
    let budget = memstore::dream::Budget {
        calls: 0,
        ..Default::default()
    };
    let r = memstore::dream::pass(&store, &acme, &ex, &budget, false)
        .await
        .unwrap();
    assert!(asked.lock().unwrap().is_empty(), "the model was asked");
    // Review lists what waits, and applies it, only where extraction is on.
    crate::dream_prune::extracts(&s, true).await;
    // The pull request, at once; the billing topic waits for a person; the two search topics are named apart.
    assert_eq!((r.merged, r.waiting), (1, 1), "{r:?}");
    assert_eq!(r.refused_by.get("merge.names"), Some(&1), "{r:?}");

    // Each record is the org's, or waits for no reader, and names no id or word of the memory: fact ids only.
    let records = |store: Store, acme: Scope| async move {
        store
            .current_episodes(&acme)
            .await
            .unwrap()
            .into_values()
            .filter(|e| {
                e.document
                    .as_deref()
                    .is_some_and(|d| d.starts_with(memstore::dream::MERGES))
            })
            .collect::<Vec<Episode>>()
    };
    let merges = records(store.clone(), acme.clone()).await;
    assert_eq!(merges.len(), 2, "{merges:?}");
    let bodies = store
        .episode_bodies(&acme, merges.iter().map(|e| e.episode_id.clone()).collect())
        .await
        .unwrap();
    for rec in &merges {
        assert!(
            rec.acl == [everyone.clone()] || rec.acl == [memstore::dream::WAITING_ACL],
            "{rec:?}"
        );
        let body = String::from_utf8_lossy(&bodies[&rec.episode_id]).to_string();
        for text in [rec.document.clone().unwrap(), body] {
            for word in ["webapp", "billing", "zzslack", "bobsecret", "search"] {
                assert!(!text.contains(word), "{word} in {text}");
            }
        }
    }

    let alice = crate::isolation::id_token(&issuer, "alice@acme.com");
    let bob = crate::isolation::id_token(&issuer, "bob@acme.com");
    let carol = crate::isolation::id_token(&issuer, "carol@acme.com");
    // What a member reads now, `entity|predicate|value` a line, once `done` says the server caught up.
    let read = |bearer: String, done: fn(&str) -> bool| {
        let s = s.clone();
        async move {
            let up = Instant::now();
            loop {
                let (status, body) = crate::isolation::post(
                    &format!("{s}/query?org=acme"),
                    &bearer,
                    &json!({"calls": [[{"find": "facts", "time": "now", "limit": 500}]]}),
                )
                .await;
                assert_eq!(status, 200, "{body}");
                let v: Value = serde_json::from_str(&body).unwrap();
                let seen: String = v["replies"][0]["results"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|f| format!("{}|{}|{}\n", f["entity"], f["predicate"], f["value"]))
                    .collect();
                if done(&seen) {
                    return seen;
                }
                assert!(
                    up.elapsed() < Duration::from_secs(30),
                    "never caught up: {seen}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };
    const MERGED: &str = r#""pr:acme/webapp#412"|"summary"|"zzslack speeds up search""#;
    const LINKED: &str = r#""thread:c1:100"|"discussed"|"pr:acme/webapp#412""#;
    // The org reads one pull request, under the form the schema states, with the thread's link to it. A merge lands
    // in two commits (the copies, then what they moved ends), so the read waits for the second: between them both
    // ids are readable by design, and a server catching up can answer from there.
    let seen = read(alice.clone(), |v| {
        v.contains(MERGED) && !v.contains("acme_webapp_412")
    })
    .await;
    assert!(seen.contains(LINKED), "{seen}");
    assert!(!seen.contains("acme_webapp_412"), "{seen}");
    assert!(!seen.contains("bobsecret"), "{seen}");
    // The waiting merge applies to no one yet: both spellings of the billing topic stand.
    assert!(
        seen.contains("\"topic:billing-export\"") && seen.contains("\"topic:billing_export\""),
        "{seen}"
    );
    // Bob's private note stays on the id it was written under, his alone: the org's pass never moved it.
    let seen = read(bob.clone(), |v| v.contains("bobsecret")).await;
    assert!(
        seen.contains(r#""pr:acme_webapp_412"|"review_note"|"bobsecret looks risky""#),
        "{seen}"
    );
    assert!(
        !seen.contains(r#""pr:acme/webapp#412"|"review_note""#),
        "{seen}"
    );
    let seen = read(carol.clone(), |v| v.contains(MERGED)).await;
    assert!(!seen.contains("bobsecret"), "{seen}");

    // Review lists the merge in plain words, and an admin undoes it: the two ids are as they were.
    let list = || {
        let (s, alice) = (s.clone(), alice.clone());
        async move {
            let (status, body) = crate::isolation::post(
                &format!("{s}/admin"),
                &alice,
                &json!({"op": "dream_decisions", "org": "acme", "kind": "merge", "view": "org"}),
            )
            .await;
            assert_eq!(status, 200, "{body}");
            serde_json::from_str::<Value>(&body).unwrap()["result"]["decisions"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        }
    };
    let up = Instant::now();
    let decisions = loop {
        let ds = list().await;
        if ds.len() == 2 {
            break ds;
        }
        assert!(up.elapsed() < Duration::from_secs(30), "{ds:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let applied = decisions
        .iter()
        .find(|d| d["status"] == "applied")
        .unwrap()
        .clone();
    assert!(
        applied["summary"]
            .as_str()
            .unwrap()
            .starts_with("Merged pr:acme_webapp_412 into pr:acme/webapp#412"),
        "{applied}"
    );
    assert!(
        decisions.iter().any(|d| d["status"] == "waiting"),
        "{decisions:?}"
    );
    let review = |op: &'static str| {
        let (s, alice, id) = (s.clone(), alice.clone(), applied["id"].clone());
        async move {
            let (status, body) = crate::isolation::post(
                &format!("{s}/admin"),
                &alice,
                &json!({"op": op, "org": "acme", "id": id}),
            )
            .await;
            assert_eq!(status, 200, "{body}");
        }
    };
    review("undo_dream_decision").await;
    // As the merge, its undo can be read half landed: wait for the link back on the old id and the copy gone.
    let seen = read(alice.clone(), |v| {
        v.contains(r#""thread:c1:100"|"discussed"|"pr:acme_webapp_412""#) && !v.contains(MERGED)
    })
    .await;
    assert!(
        seen.contains(r#""thread:c1:100"|"discussed"|"pr:acme_webapp_412""#)
            && !seen.contains(MERGED),
        "{seen}"
    );
    // No pass merges again what a person undid (nor what waits for one).
    note(
        "2026-03-06",
        "pull request acme/webapp 412 deployed",
        everyone.clone(),
        "writer",
        vec![("pr:acme/webapp#412", "deployed", "yes")],
    )
    .await;
    let r = memstore::dream::pass(&store, &acme, &ex, &budget, false)
        .await
        .unwrap();
    assert_eq!((r.merged, r.waiting), (0, 0), "{r:?}");
    assert_eq!(r.refused_by.get("merge.blocked"), Some(&2), "{r:?}");
    assert_eq!(records(store.clone(), acme.clone()).await.len(), 2);
    // Applied again by a person, it is one pull request again.
    review("apply_dream_decision").await;
    read(alice.clone(), |v| v.contains(MERGED) && v.contains(LINKED)).await;

    // Withdrawing the extractor that read the thread takes what it wrote under either id: its copy went with it.
    store
        .retract_facts(&acme, "ops", None, Some("extract:chat@g1"))
        .await
        .unwrap();
    let seen = read(alice.clone(), |v| !v.contains("zzslack")).await;
    assert!(seen.contains(LINKED), "{seen}");
    // And a forget of the thread takes its link to the pull request, under either id: no copy outlives it.
    assert!(
        store
            .forget(&acme, "writer", &thread.episode_id, |_| true)
            .await
            .unwrap()
    );
    let seen = read(alice.clone(), |v| !v.contains("thread:c1:100")).await;
    assert!(seen.contains("Rank linked things first"), "{seen}");
}

/// A meeting's notes are read once where one covers its readers: Granola sends every attendee's own note of a
/// meeting. A note whose every reader may read a note already read of the same meeting (its time and title) is left
/// unread, and its readers read that note's facts; a note one of whose readers may not read it is read, and only its
/// readers read what it says. A note left unread stays so while any note read of the meeting covers its readers; once
/// none does (deleted at its source), it is read, and the deleted notes' other readers have none of the meeting.
#[tokio::test]
async fn a_meetings_notes_are_read_once_where_one_covers_their_readers() {
    if !crate::own_process(
        "access_flow::a_meetings_notes_are_read_once_where_one_covers_their_readers",
    ) {
        return;
    }
    // The server extracts nothing itself: the test runs extraction, against the stand-in.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_LLM", "off");
    }
    let env = start().await;
    let (url, asked) = stand_in_model(|prompt| {
        if prompt.contains("Known facts:") {
            return json!({"verdicts": []}).to_string();
        }
        // An extraction: the note's one fact, its marker (`zznote…`) with the words it is in.
        let Some(marker) = prompt
            .split(|c: char| !c.is_alphanumeric())
            .rfind(|w| w.starts_with("zznote"))
        else {
            return json!({"rows": []}).to_string();
        };
        let quote = format!("the renewal budget is {marker}");
        json!({"rows": [{"kind": "issue", "feature": format!("acme renewal {marker}"), "value": marker, "quote": quote}]})
            .to_string()
    })
    .await;
    unsafe {
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_KEY", "stand-in");
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
        std::env::set_var("AMPUP_MEMORY_EXTRACT_GOAL_BLIND", "1");
    }
    let (alice, bob, carol) = ("user:alice@x.com", "user:bob@x.com", "user:carol@x.com");
    let starts = 1_780_000_000_000_000;
    // One attendee's note of the meeting, as Granola sends it.
    let note = |id: &str, marker: &str, acl: &[&str]| {
        let body = json!({
            "meeting": format!("meeting:granola:{id}"),
            "title": "Acme renewal",
            "participants": [{"id": "alice@x.com", "name": "Alice"}, {"id": "dana@acme.com", "name": "Dana"}],
            "summary": "Renewal call.",
            "turns": [
                {"speaker": "Dana", "start_ms": 0, "text": "mm-hmm"},
                {"speaker": "Dana", "start_ms": 1000, "text": format!("the renewal budget is {marker}")},
            ],
        });
        let mut ep = Episode::new(&format!("granola:{id}"), body.to_string().as_bytes(), acl);
        ep.occurred_at = starts;
        ep
    };
    let ex = memstore::extract::Extractor::from_env().unwrap().unwrap();
    let extract = || memstore::extract::run(&env.store, &Scope::Org, &ex, 100);
    let commit = async |eps: &[Episode]| {
        env.store
            .commit(&Scope::Org, "writer", eps, &[])
            .await
            .unwrap();
    };
    let asked_since = |from: usize| asked.lock().unwrap()[from..].join("\n");
    let values = async |who: &str| {
        let mut v: Vec<String> = env
            .store
            .read(
                &Scope::Org,
                &Principal::new(who.trim_start_matches("user:"), &[ORG]),
                None,
            )
            .await
            .unwrap()
            .into_iter()
            .map(|f| f.value)
            .filter(|v| v.starts_with("zznote"))
            .collect();
        v.sort();
        v
    };

    // Alice's and Bob's note is read.
    let shared = note("n-ab", "zznoteab", &[alice, bob]);
    commit(std::slice::from_ref(&shared)).await;
    let r = extract().await.unwrap();
    assert_eq!(r.episodes, 1, "{r:?}");

    // Alice's own note is left unread (Alice reads the shared one); Alice's and Carol's is read (Carol doesn't).
    let mark = asked.lock().unwrap().len();
    let own = note("n-a", "zznotea", &[alice]);
    let with_carol = note("n-ac", "zznoteac", &[alice, carol]);
    commit(&[own.clone(), with_carol.clone()]).await;
    let r = extract().await.unwrap();
    assert_eq!(r.episodes, 1, "{r:?}");
    let shown = asked_since(mark);
    assert!(shown.contains("zznoteac"), "{shown}");
    assert!(
        !shown.contains("zznotea\""),
        "a covered note was read: {shown}"
    );
    // Its filler turn isn't shown to the model.
    assert!(!shown.contains("mm-hmm"), "{shown}");
    // And stays unread.
    let r = extract().await.unwrap();
    assert_eq!(r.episodes, 0, "{r:?}");

    // Each reads what their notes say, and no one what they may not read.
    assert_eq!(values(alice).await, ["zznoteab", "zznoteac"]);
    assert_eq!(values(bob).await, ["zznoteab"]);
    assert_eq!(values(carol).await, ["zznoteac"]);

    // The shared note deleted at its source: Bob has nothing of the meeting, and Alice's own note is still left
    // unread, as she reads the note she shares with Carol.
    let delete = async |ep: &Episode| {
        env.store
            .retract_episodes(
                &Scope::Org,
                "admin",
                &memstore::AclTarget::Episode(ep.episode_id.clone()),
            )
            .await
            .unwrap();
    };
    // What `who` reads, once the store's view has caught up with a delete (its snapshot cache is ~1 s stale).
    let reads = async |who: &str, want: &[&str]| {
        let t = Instant::now();
        loop {
            let got = values(who).await;
            if got == want {
                return;
            }
            assert!(t.elapsed() < Duration::from_secs(15), "{who}: {got:?}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    delete(&shared).await;
    reads(bob, &[]).await;
    reads(alice, &["zznoteac"]).await;
    reads(carol, &["zznoteac"]).await;
    let mark = asked.lock().unwrap().len();
    let r = extract().await.unwrap();
    assert_eq!(r.episodes, 0, "{r:?}");
    assert!(
        !asked_since(mark).contains("zznotea\""),
        "{}",
        asked_since(mark)
    );

    // That note deleted too: Alice's own is read, and only she reads what it says.
    delete(&with_carol).await;
    reads(carol, &[]).await;
    let t = Instant::now();
    let r = loop {
        let r = extract().await.unwrap();
        if r.episodes > 0 || t.elapsed() > Duration::from_secs(15) {
            break r;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(r.episodes, 1, "{r:?}");
    assert!(
        asked_since(mark).contains("zznotea\""),
        "{}",
        asked_since(mark)
    );
    reads(alice, &["zznotea"]).await;
    reads(bob, &[]).await;
    reads(carol, &[]).await;
}

/// A feedback table can hold votes unrelated to the requested facts. A matching
/// vote must still be checked against current access, even on a warmed store.
#[tokio::test]
async fn a_private_vote_disappears_when_its_source_is_forgotten() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();
    let alice = Principal::new("alice", &[]);
    let bob = Principal::new("bob", &[]);
    let ep = Episode::new("note:private", b"The release shipped", &["user:alice"]);
    let source = ep.episode_id.clone();
    let fact = Fact::new("release", "status", "shipped").from_episodes(&[&ep]);
    let id = fact.fact_id.to_string();
    store.commit(&scope, "alice", &[ep], &[fact]).await.unwrap();
    let args = json!({"fact_id": id, "signal": "positive"});
    memstore::feedback::give(&store, &scope, &alice, true, &args)
        .await
        .unwrap();
    let votes = async |reader: &Principal, target: &str| {
        let facts = [(target.to_string(), vec![source.clone()])];
        memstore::feedback::tallies(&store, &scope, reader, &facts, false)
            .await
            .unwrap()
    };
    assert!(votes(&alice, "unrelated").await.is_empty());
    assert_eq!(votes(&alice, &id).await[&id].positive, 1);
    assert!(votes(&bob, &id).await.is_empty());
    assert!(
        store
            .forget(&scope, "alice", &source, |_| true)
            .await
            .unwrap()
    );
    assert!(votes(&alice, &id).await.is_empty());
}
