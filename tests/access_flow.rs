//! Who can read what, end to end: a real `memstore serve` over HTTP, callers authenticating with API keys and
//! signed JWTs, episodes written through the store the way the app's writer would, membership pushed to
//! `/closure` the way Slack join/leave events would be.

use std::sync::Arc;
use std::time::{Duration, Instant};

use memstore::auth::{self, JwtConfig, TokenAuth, slack};
use memstore::search::passages;
use memstore::server::{Options, serve_with};
use memstore::{Episode, Fact, MAIN, Principal, Scope, Store, platform, query, search};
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

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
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
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();

    let port = free_port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            catalog: Some(catalog),
            token_auth: Some(auth),
            disabled_file,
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
            "slack",
            "#general: renewal is on track",
            &slack::episode_acl(ORG, "C01", false),
        )
        .await;
    let deal_room = env
        .ingest(
            "slack",
            "#deal-room: legal wants a discount",
            &slack::episode_acl(ORG, "C09", true),
        )
        .await;
    let acme_call = env
        .ingest(
            "call",
            "acme call: champion is leaving",
            &["group:o1.acct.acme".to_string()],
        )
        .await;

    let org_wide = jwt("ben@x.com", &[ORG], ORG, 3600);
    env.eventually(&org_wide, &general.episode_id, true).await; // the server has caught up with the writes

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
        "call",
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

/// An enterprise hierarchy: a VP's token carries 40 accounts, an IC's carries 2. Each reads exactly their
/// own, and a Snowflake-style role grants only to someone who holds that role, not a group with its name.
#[tokio::test]
async fn a_vp_reads_their_whole_book_and_an_ic_only_their_accounts() {
    let env = start().await;
    let mut ids = vec![];
    for a in 0..60 {
        let ep = env
            .ingest(
                "call",
                &format!("account {a} call"),
                &[format!("group:o1.acct.a{a}")],
            )
            .await;
        ids.push(ep.episode_id);
    }
    let role_ep = env
        .ingest("report", "pipeline report", &["role:SALES".to_string()])
        .await;
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    // Roles aren't something an IdP group can be: an admin grants the VP theirs.
    assert_eq!(
        env.push_closure(OPS_KEY, "vp@x.com", &["role:SALES"], &[])
            .await,
        200
    );
    env.eventually(&jwt("vp@x.com", &[], ORG, 60), &role_ep.episode_id, true)
        .await; // the server has caught up

    let book: Vec<String> = (0..40).map(|a| format!("o1.acct.a{a}")).collect();
    let vp_groups: Vec<&str> = book.iter().map(String::as_str).collect();
    let vp = jwt("vp@x.com", &vp_groups, ORG, 3600);
    let ic = jwt("ic@x.com", &["o1.acct.a3", "o1.acct.a45"], ORG, 3600);

    let seen = env.readable(&vp, &ids).await;
    assert!(
        seen.iter().enumerate().all(|(a, s)| *s == (a < 40)),
        "{seen:?}"
    );
    let seen = env.readable(&ic, &ids).await;
    assert!(
        seen.iter()
            .enumerate()
            .all(|(a, s)| *s == (a == 3 || a == 45)),
        "{seen:?}"
    );

    assert!(
        env.can_read(&vp, &role_ep.episode_id).await,
        "holds role:SALES"
    );
    let lookalike = jwt("mal@x.com", &["SALES"], ORG, 3600);
    assert!(
        !env.can_read(&lookalike, &role_ep.episode_id).await,
        "a group named SALES is not the role"
    );
    // The same facts, read directly: the engine agrees with what the server showed.
    let direct = env
        .store
        .read(
            &Scope::Org,
            &Principal::new("ic@x.com", &["o1.acct.a3", "o1.acct.a45"]),
            None,
        )
        .await
        .unwrap();
    assert_eq!(direct.len(), 2);
}

/// Source permissions are re-checked against the newest ACL: the engine, with no server, shows the same revocation.
#[tokio::test]
async fn revoking_a_reader_at_the_source_removes_their_facts() {
    let env = start().await;
    let (alice, bob) = (Principal::new("alice", &[]), Principal::new("bob", &[]));
    let shared = env
        .ingest(
            "slack",
            "renewal moved to june",
            &["user:alice".into(), "user:bob".into()],
        )
        .await;
    assert_eq!(
        env.store
            .read(&Scope::Org, &alice, None)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        env.store.read(&Scope::Org, &bob, None).await.unwrap().len(),
        1
    );

    let revoked = Episode::new("slack", b"renewal moved to june", &["user:alice"]);
    assert_eq!(revoked.episode_id, shared.episode_id);
    env.store
        .commit(&Scope::Org, "writer", &[revoked], &[])
        .await
        .unwrap();
    assert_eq!(
        env.store
            .read(&Scope::Org, &alice, None)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        env.store
            .read(&Scope::Org, &bob, None)
            .await
            .unwrap()
            .is_empty(),
        "revoked reader still sees the fact"
    );
}

/// An IC searches a corpus mostly made of other people's accounts: the index is asked for the few episodes
/// they may read, so every hit is theirs, they gain an account when their closure does, and lose a call the
/// moment its source revokes them. Someone who may read nothing gets nothing.
#[tokio::test]
async fn an_ics_text_search_is_confined_to_what_they_may_read() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}/wh", dir.path().display()))
        .await
        .unwrap();
    let store = Store::new(catalog).with_index_base(format!("{}/index", dir.path().display()));
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();

    // 150 renewal calls across 30 accounts: 5 per account.
    let calls: Vec<Episode> = (0..150)
        .map(|n| {
            Episode::new(
                "call",
                format!(
                    "renewal pricing call {n}: the champion on account {} wants a discount",
                    n % 30
                )
                .as_bytes(),
                &[format!("group:o1.acct.a{}", n % 30).as_str()],
            )
        })
        .collect();
    store.commit(&scope, "writer", &calls, &[]).await.unwrap();
    search::update(&store, &scope).await.unwrap();
    passages::update(&store, &scope).await.unwrap();

    let hits = |who: &Principal, limit: usize| {
        let (store, scope) = (&store, &scope);
        let who = who.clone();
        async move {
            let session = store.pin(scope, MAIN).await.unwrap();
            let r = query::run_json(
                store,
                &session,
                &who,
                &json!({"find": "passages", "text": "renewal pricing discount", "limit": limit}),
            )
            .await
            .unwrap();
            r["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["snippet"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };
    let on = |a: usize, got: &[String]| got.iter().all(|s| s.contains(&format!("account {a} ")));

    let ic = Principal::new("ic@x.com", &["o1", "o1.acct.a3"]);
    let got = hits(&ic, 20).await;
    assert_eq!(got.len(), 5, "{got:?}");
    assert!(on(3, &got), "{got:?}");

    // A second account joins their closure: ten episodes, both accounts, nothing else.
    let ic = Principal::new("ic@x.com", &["o1", "o1.acct.a3", "o1.acct.a7"]);
    let got = hits(&ic, 20).await;
    assert_eq!(got.len(), 10, "{got:?}");
    assert!(
        got.iter()
            .all(|s| s.contains("account 3 ") || s.contains("account 7 ")),
        "{got:?}"
    );

    // Account 3's call 33 is re-ingested from its source readable by the execs only.
    let revoked = Episode::new(
        "call",
        b"renewal pricing call 33: the champion on account 3 wants a discount",
        &["group:o1.acct.a3-execs"],
    );
    assert_eq!(revoked.episode_id, calls[33].episode_id);
    store
        .commit(&scope, "writer", &[revoked], &[])
        .await
        .unwrap();
    search::update(&store, &scope).await.unwrap();
    passages::update(&store, &scope).await.unwrap();
    let got = hits(&ic, 20).await;
    assert_eq!(got.len(), 9, "{got:?}");
    assert!(!got.iter().any(|s| s.contains("call 33:")), "{got:?}");
    let exec = Principal::new("eve@x.com", &["o1.acct.a3-execs"]);
    assert_eq!(hits(&exec, 20).await.len(), 1);

    // Nothing readable, nothing returned.
    assert!(hits(&Principal::new("nobody", &[]), 20).await.is_empty());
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

    // Only an admin key may send the feed; everything else is refused and changes nothing.
    for token in [None, Some(APP_KEY), Some(ben.as_str())] {
        assert_eq!(feed(token, change.clone()).await.0, 401, "{token:?}");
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
    let ben_facts = env
        .store
        .read(&Scope::Org, &Principal::new("ben@x.com", &[ORG]), None)
        .await
        .unwrap();
    assert_eq!(
        ben_facts.len(),
        1,
        "only the other channel's fact is left for a non-member"
    );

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

    // Only an admin key may send it; everything else is refused and changes nothing.
    for token in [None, Some(APP_KEY), Some(ben.as_str()), Some(amy.as_str())] {
        assert_eq!(retract(token, one.clone()).await.0, 401, "{token:?}");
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

/// Deletes can overtake their records: Slack's delete event lands before the connector has ingested the
/// message. A message arriving after a delete that named its source, or its id, never becomes readable. A
/// delete by prefix covers only what exists when it runs: a standing delete of a whole family of sources
/// would drop everything later written under it, with no way back.
#[tokio::test]
async fn a_delete_that_overtakes_its_message_still_removes_it() {
    let env = start().await;
    let ben = jwt("ben@x.com", &[ORG], ORG, 3600);
    let by_id = Episode::sourced("slack:C05:1.8", b"#c05: deleted by id", &[]).episode_id;
    for delete in [
        json!({"source": "slack:C05:1.7"}),
        json!({"episode_id": by_id}),
        json!({"source_prefix": "slack:C08:"}),
    ] {
        let (status, body) = env.post("/retract", Some(OPS_KEY), delete.clone()).await;
        assert_eq!(
            (status, body["retracted"].as_u64()),
            (200, Some(0)),
            "{body}"
        );
    }
    let (status, body) = env
        .post(
            "/ingest",
            Some(OPS_KEY),
            json!({"episodes": [
                wire("slack:C05:1.7", "#c05: deleted by source", &["group:o1"]),
                wire("slack:C05:1.8", "#c05: deleted by id", &["group:o1"]),
                wire("slack:C08:2.0", "#c08: written after the prefix delete", &["group:o1"]),
                wire("slack:C09:3.0", "#c09: a channel nobody deleted", &["group:o1"]),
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
    assert_eq!(ids[1], by_id);
    env.eventually(&ben, ids[3], true).await;
    assert_eq!(
        env.readable(&ben, &ids).await,
        vec![false, false, true, true]
    );
    // Replaying a delete retracts nothing new, and the late messages stay gone.
    let (_, body) = env
        .post(
            "/retract",
            Some(OPS_KEY),
            json!({"source": "slack:C05:1.7"}),
        )
        .await;
    assert_eq!(body["retracted"].as_u64(), Some(0), "{body}");
    assert_eq!(
        env.readable(&ben, &ids).await,
        vec![false, false, true, true]
    );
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

/// A writer whose clock runs an hour ahead recorded the episode as public. The source then narrows it
/// through the change feed: the narrowing still wins, though the public row looks newer than "now".
#[tokio::test]
async fn a_change_feed_narrowing_wins_over_a_writer_with_a_fast_clock() {
    let env = start().await;
    let hour = 3_600_000_000_i64;
    let now = chrono::Utc::now().timestamp_micros();
    let mut e = Episode::new("slack:C05:1.0", b"#c05: acme is leaving", &["group:o1"]);
    e.recorded_at = Some(now + hour);
    env.store
        .commit(&Scope::Org, "fast-writer", std::slice::from_ref(&e), &[])
        .await
        .unwrap();
    let ben = jwt("ben@x.com", &[ORG], ORG, 3600);
    env.eventually(&ben, &e.episode_id, true).await;

    let (_, body) = env
        .post(
            "/acl",
            Some(OPS_KEY),
            json!({"source_prefix": "slack:C05:", "acl": slack::episode_acl(ORG, "C05", true)}),
        )
        .await;
    assert_eq!(body["changed"].as_u64(), Some(1), "{body}");
    env.eventually(&ben, &e.episode_id, false).await;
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

/// A person has more than one id in a token (their IdP's `sub` and their email), and a service key has an id
/// of its own. Disabling any of them locks the caller out, whichever one the token happens to be keyed by.
#[tokio::test]
async fn disabling_any_of_a_callers_ids_locks_them_out() {
    let env = start().await;
    let general = env
        .ingest(
            "slack:C01:1.0",
            "#general: renewal is on track",
            &slack::episode_acl(ORG, "C01", false),
        )
        .await;
    let token = |sub: &str, email: Option<&str>| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let mut claims = json!({"sub": sub, "org": ORG, "iss": "ampup", "aud": "memstore",
                                "exp": now + 3600, "groups": [ORG]});
        if let Some(e) = email {
            claims["email"] = json!(e);
        }
        jsonwebtoken::encode(
            &jsonwebtoken::Header::default(),
            &claims,
            &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()),
        )
        .unwrap()
    };
    let with_email = token("00u1abc", Some("amy@x.com"));
    let without_email = token("00u1abc", None);
    env.eventually(&with_email, &general.episode_id, true).await;
    let read = async |t: &str| {
        env.post(
            "/episode",
            Some(t),
            json!({"data": [[0, general.episode_id]]}),
        )
        .await
        .0
    };
    let disable = async |user: &str, on: bool| {
        env.post(
            "/closure",
            Some(OPS_KEY),
            json!({"user": user, "disabled": on}),
        )
        .await
        .0
    };

    // Disabled by the IdP's id: the token that carries her email too is refused, and so is one without it.
    assert_eq!(disable("00u1abc", true).await, 200);
    assert_eq!(
        (read(&with_email).await, read(&without_email).await),
        (401, 401)
    );
    assert_eq!(disable("00u1abc", false).await, 200);
    assert_eq!(
        (read(&with_email).await, read(&without_email).await),
        (200, 200)
    );

    // Disabled by email: the token that carries it is refused.
    assert_eq!(disable("AMY@x.com", true).await, 200);
    assert_eq!(read(&with_email).await, 401);
    assert_eq!(disable("amy@x.com", false).await, 200);

    // A service key can be disabled by the id it was issued under, not just by the user it stands for.
    assert_eq!(disable("key:app", true).await, 200);
    assert_eq!(read(APP_KEY).await, 401);
    assert_eq!(disable("key:app", false).await, 200);
    assert_eq!(read(APP_KEY).await, 200);
}

/// Okta says `Amy@X.com`, the writer stored `amy@x.com`, an admin pushes `AMY@x.com`, a Google group is
/// `Sales@x.com` in one place and `sales@x.com` in another: all one person, one group. Names that aren't
/// emails (a Snowflake user) stay exact.
#[tokio::test]
async fn email_casing_from_an_idp_never_locks_a_user_out() {
    let env = start().await;
    let mine = env
        .ingest(
            "note",
            "amy's private note",
            &["user:amy@x.com".to_string()],
        )
        .await;
    let theirs = env
        .ingest(
            "note",
            "ben's private note",
            &["user:ben@x.com".to_string()],
        )
        .await;
    let team = env
        .ingest("doc", "sales team plan", &["group:sales@x.com".to_string()])
        .await;
    let snow = env
        .ingest("note", "snowflake user note", &["user:ALICE".to_string()])
        .await;
    let amy = jwt("Amy@X.com", &[ORG, "Sales@X.com"], ORG, 3600);
    env.eventually(&amy, &mine.episode_id, true).await;
    assert_eq!(
        env.readable(
            &amy,
            &[&mine.episode_id, &theirs.episode_id, &team.episode_id]
        )
        .await,
        [true, false, true]
    );
    // Written in capitals, read in lower case.
    let shouty = env
        .ingest("note", "shouted note", &["user:AMY@X.COM".to_string()])
        .await;
    env.eventually(
        &jwt("amy@x.com", &[ORG], ORG, 3600),
        &shouty.episode_id,
        true,
    )
    .await;
    // A closure push in another case reaches her.
    let join = slack::closure_entry(ORG, "C09");
    let private = env
        .ingest(
            "slack:C09:1.0",
            "#deal-room: legal wants a discount",
            &slack::episode_acl(ORG, "C09", true),
        )
        .await;
    env.eventually(
        &jwt("ben@x.com", &[ORG, &join], ORG, 3600),
        &private.episode_id,
        true,
    )
    .await;
    assert!(!env.can_read(&amy, &private.episode_id).await);
    assert_eq!(
        env.push_closure(OPS_KEY, "AMY@x.com", &[&join], &[]).await,
        200
    );
    assert!(env.can_read(&amy, &private.episode_id).await);
    // Names that aren't emails stay exact.
    let alice = jwt("ALICE", &[ORG], ORG, 3600);
    let lower = jwt("alice", &[ORG], ORG, 3600);
    assert!(env.can_read(&alice, &snow.episode_id).await);
    assert!(!env.can_read(&lower, &snow.episode_id).await);
}

fn okta_like_auth(claims: impl FnOnce(&mut auth::JwtOptions)) -> TokenAuth {
    let mut opts = auth::JwtOptions::new("https://acme.okta.com", "api://memstore");
    claims(&mut opts);
    let jwt = JwtConfig::new(auth::KeySource::Secret(SECRET.into()), opts).unwrap();
    let keys = json!([{"id": "ops", "sha256": auth::hex(&sha2::Sha256::digest(OPS_KEY.as_bytes())),
                       "user": "svc:ops", "groups": [], "admin": true}]);
    TokenAuth::new(Some(&keys.to_string()), Some(jwt)).unwrap()
}

fn okta_token(claims: Value) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let mut c = json!({"iss": "https://acme.okta.com", "aud": "api://memstore", "exp": now + 3600});
    c.as_object_mut()
        .unwrap()
        .extend(claims.as_object().unwrap().clone());
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &c,
        &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .unwrap()
}

/// A token from an issuer that names things its own way: no org claim (the issuer and audience bind it to this
/// deployment), groups under a namespaced claim, as a string or a list, the user in `preferred_username`, and
/// an email that must be verified. A token with no groups claim at all gets no groups, never more.
#[tokio::test]
async fn tokens_from_okta_style_issuers_work_with_their_own_claim_names() {
    let auth = okta_like_auth(|o| {
        o.groups_claim = "https://acme.example/groups".into();
        o.user_claims = vec!["preferred_username".into(), "sub".into()];
    });
    let env = start_auth(auth, None).await;
    let eng = env
        .ingest("doc", "engineering roadmap", &["group:00g1eng".to_string()])
        .await;
    let sales = env
        .ingest("doc", "sales plan", &["group:00g2sales".to_string()])
        .await;
    let list = okta_token(json!({"sub": "00u1", "preferred_username": "amy@x.com",
        "https://acme.example/groups": ["00g1eng"]}));
    let spaced = okta_token(json!({"sub": "00u2", "preferred_username": "ben@x.com",
        "https://acme.example/groups": "00g1eng 00g2sales"}));
    let none = okta_token(json!({"sub": "00u3", "preferred_username": "cy@x.com"}));
    let wrong_name =
        okta_token(json!({"sub": "00u4", "preferred_username": "di@x.com", "groups": ["00g1eng"]}));
    env.eventually(&list, &eng.episode_id, true).await;
    let both = [eng.episode_id.as_str(), sales.episode_id.as_str()];
    assert_eq!(env.readable(&list, &both).await, [true, false]);
    assert_eq!(env.readable(&spaced, &both).await, [true, true]);
    assert_eq!(
        env.readable(&none, &both).await,
        [false, false],
        "no groups claim, no groups"
    );
    assert_eq!(
        env.readable(&wrong_name, &both).await,
        [false, false],
        "only the configured claim counts"
    );

    // An email the IdP says is unverified is refused; a token for another audience or issuer is too.
    let unverified = okta_token(json!({"sub": "00u5", "preferred_username": "eve@x.com",
        "email_verified": false, "https://acme.example/groups": ["00g1eng"]}));
    assert_eq!(
        env.post(
            "/episode",
            Some(&unverified),
            json!({"data": [[0, eng.episode_id]]})
        )
        .await
        .0,
        401
    );
    let other_aud =
        okta_token(json!({"aud": "api://other", "sub": "00u6", "preferred_username": "x@x.com"}));
    assert_eq!(
        env.post(
            "/episode",
            Some(&other_aud),
            json!({"data": [[0, eng.episode_id]]})
        )
        .await
        .0,
        401
    );
    // Disabling by the IdP's `sub` locks out a token keyed by the username.
    assert_eq!(env.push_closure(OPS_KEY, "00u1", &[], &[]).await, 200);
    assert_eq!(
        env.post(
            "/closure",
            Some(OPS_KEY),
            json!({"user": "00u1", "disabled": true})
        )
        .await
        .0,
        200
    );
    assert_eq!(
        env.post(
            "/episode",
            Some(&list),
            json!({"data": [[0, eng.episode_id]]})
        )
        .await
        .0,
        401
    );
}

/// An issuer's signing key: its private half signs tokens, its public half is published in the JWKS.
struct SigningKey {
    kid: String,
    private: jsonwebtoken::EncodingKey,
    jwk: Value,
}

fn signing_key(kid: &str) -> SigningKey {
    use base64::Engine;
    use rsa::pkcs8::{EncodePrivateKey, LineEnding};
    use rsa::traits::PublicKeyParts;
    let key = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
    let b64 = |b: Vec<u8>| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
    SigningKey {
        kid: kid.into(),
        private: jsonwebtoken::EncodingKey::from_rsa_pem(
            key.to_pkcs8_pem(LineEnding::LF).unwrap().as_bytes(),
        )
        .unwrap(),
        jwk: json!({"kty": "RSA", "use": "sig", "alg": "RS256", "kid": kid,
                    "n": b64(key.n().to_bytes_be()), "e": b64(key.e().to_bytes_be())}),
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
        .ingest("doc", "org-wide plan", &[format!("group:{ORG}")])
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
            "note",
            "kent's private note",
            &["user:kent@x.com".to_string()],
        )
        .await;
    let role = env
        .ingest("report", "pipeline report", &["role:SALES".to_string()])
        .await;
    let eng = env
        .ingest("doc", "engineering plan", &["group:eng".to_string()])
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
async fn a_connector_writes_episodes_that_readers_see_by_their_acl() {
    let env = start().await;
    let (status, body) = env
        .post(
            "/ingest",
            Some(OPS_KEY),
            json!({"episodes": [
                wire("hubspot:deal:42", "Acme renewal: contract sent", &["group:o1.acct.acme"]),
                wire("granola:note:1", "Amy's notes: Acme wants 3 years", &["user:amy@x.com"]),
            ]}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["committed"], 2);
    let ids: Vec<String> = body["episode_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();

    // Readers see exactly what the source's ACL lets them.
    let amy = jwt("amy@x.com", &[ORG, "o1.acct.acme"], ORG, 3600);
    let ben = jwt("ben@x.com", &[ORG], ORG, 3600);
    env.eventually(&amy, &ids[0], true).await;
    let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    assert_eq!(env.readable(&amy, &id_refs).await, vec![true, true]);
    assert_eq!(env.readable(&ben, &id_refs).await, vec![false, false]);

    // A retried batch commits the same episodes: same ids, nothing new for readers.
    let (status, again) = env
        .post(
            "/ingest",
            Some(OPS_KEY),
            json!({"episodes": [wire("hubspot:deal:42", "Acme renewal: contract sent", &["group:o1.acct.acme"])]}),
        )
        .await;
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["episode_ids"][0], ids[0].as_str());
}

#[tokio::test]
async fn only_an_admin_key_can_write_and_a_refused_write_leaves_nothing() {
    let env = start().await;
    let ep = json!({"episodes": [wire("evil:1", "planted fact", &["group:o1"])]});
    let planted = Episode::sourced("evil:1", b"planted fact", &[]).episode_id;
    let member = jwt("amy@x.com", &[ORG], ORG, 3600);
    for (why, token) in [
        ("no token", None),
        ("unknown key", Some("msk_not_a_real_key")),
        ("a non-admin service key", Some(APP_KEY)),
        ("a user's token", Some(member.as_str())),
    ] {
        let (status, _) = env.post("/ingest", token, ep.clone()).await;
        assert_eq!(status, 401, "{why}");
    }
    // A write that did land would be readable by the org within a few seconds.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!env.can_read(&member, &planted).await);
}

#[tokio::test]
async fn ingest_refuses_batches_that_would_widen_or_smuggle_access() {
    let env = start().await;
    let refused = [
        (
            "readable by everyone",
            json!({"episodes": [wire("s:1", "b", &["*"])]}),
        ),
        (
            "readable by nobody",
            json!({"episodes": [wire("s:1", "b", &[])]}),
        ),
        (
            "a second entry smuggled in by a comma",
            json!({"episodes": [wire("s:1", "b", &["group:o1,*"])]}),
        ),
        (
            "an entry the engine doesn't know",
            json!({"episodes": [wire("s:1", "b", &["team:o1"])]}),
        ),
        (
            "no body",
            json!({"episodes": [wire("s:1", "", &["group:o1"])]}),
        ),
        (
            "no time",
            json!({"episodes": [{"source": "s:1", "body": "b", "acl": ["group:o1"]}]}),
        ),
        ("empty", json!({"episodes": []})),
        (
            "too many",
            json!({"episodes": vec![wire("s:1", "b", &["group:o1"]); 501]}),
        ),
        ("not a list", json!({"episodes": "nope"})),
    ];
    for (why, body) in refused {
        let (status, reply) = env.post("/ingest", Some(OPS_KEY), body).await;
        assert_eq!(status, 400, "{why}: {reply}");
    }
    // One bad episode refuses the whole batch: the good one beside it isn't committed either.
    let good = Episode::sourced("s:good", b"good", &[]).episode_id;
    let (status, _) = env
        .post(
            "/ingest",
            Some(OPS_KEY),
            json!({"episodes": [wire("s:good", "good", &["group:o1"]), wire("s:bad", "bad", &["*"])]}),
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
        .ingest("slack", "ok, ship it", &["user:amy@x.com".to_string()])
        .await;
    // ...then a connector ingests a public record with the very same text, readable by the whole org.
    let (status, body) = env
        .post(
            "/ingest",
            Some(OPS_KEY),
            json!({"episodes": [
                wire("github:A79-ai/ampup-memory#15", "ok, ship it", &["group:o1"]),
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

#[tokio::test]
async fn the_first_ingest_into_a_fresh_deployment_creates_its_tables() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    // Nothing has created the scope: the deployment is brand new.
    let port = free_port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            catalog: Some(catalog.clone()),
            token_auth: Some(token_auth()),
            ..Default::default()
        },
    ));
    let env = Env {
        port,
        store: Store::new(catalog),
        http: reqwest::Client::new(),
        _dir: dir,
    };
    let up = Instant::now();
    while env
        .http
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
    let (status, body) = env
        .post(
            "/ingest",
            Some(OPS_KEY),
            json!({"episodes": [wire("hubspot:deal:1", "first record", &["group:o1"])]}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let id = body["episode_ids"][0].as_str().unwrap().to_string();
    env.eventually(&jwt("amy@x.com", &[ORG], ORG, 3600), &id, true)
        .await;
}
