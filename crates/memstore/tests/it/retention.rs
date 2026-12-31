//! Retention, end to end, on a real `memstore serve` over HTTP and a local catalog: org `acme` (team `a1`)
//! holds Slack messages and notes of different ages, each carrying a tag no other memory has. Then:
//!
//! - callers who must be refused are: a service key, a file key, another org's admin, a plain member,
//!   and an org that doesn't exist; a malformed policy changes nothing;
//! - acme's admin keeps Slack for 30 days, a legal channel for good: older Slack messages and their facts
//!   are gone from every read path for every reader at once, younger ones, the legal channel, other
//!   sources and team a1 (its own scope, its own policy) stay;
//! - a message that ages out while the server runs goes on its own, with no write to prompt it;
//! - loosening the policy brings back what no purge has removed; `memstore org retention` shows it;
//! - `memstore org purge acme` removes the aged-out messages from every file in the warehouse and index, with the
//!   record of a conflict one's fact was in, the records that one stated a fact again (`memstore::corroboration`)
//!   and the records of what a note's writer was served naming one or its note (`memstore::echo`), though a member
//!   pinned acme's memory before they aged out (a pin holds commits, not deleted memory); a message hidden by the
//!   policy no longer counts as a fact's support (`corroboration`) or as stating it again (its `stale` mark).
//!
//! And the nightly maintenance window's scheduled purge, held open: org admins alone turn it on (`purge`); in the
//! org that did, what aged out and what its source deleted leave every file once hidden for the grace, in the
//! rewrites that compact the tables, though a member pinned the org's memory before (a pin never keeps it), and the
//! org's audit says how much went; what is younger stays, and so does everything of an org that didn't turn it on.
//!
//! And a purge whose search index can't be deleted: it says so, its rows and bodies are gone and nothing is read from
//! what is left of the index, and the server deletes that at its next index round, asked by no one. And an index update
//! deletes index rows of files the table doesn't have.

use crate::local_serve::bound;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use http_body_util::Full;
use hyper::body::Bytes;
use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{AclTarget, Episode, Fact, Principal, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const CLIENT_ID: &str = "memstore-cli";
const ADMIN_KEY: &str = "msk_platform_admin_for_retention";
const ALICE_FILE_KEY: &str = "msk_plain_file_key_in_alices_name";
const DAY: i64 = 86_400_000_000;

/// A person's ID token from the stand-in identity provider.
fn id_token(issuer: &str, user: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("k1".into());
    jsonwebtoken::encode(
        &header,
        &json!({"iss": issuer, "aud": CLIENT_ID, "sub": format!("sub-{user}"), "email": user,
                "email_verified": true, "iat": now, "exp": now + 3600}),
        &jsonwebtoken::EncodingKey::from_rsa_pem(include_bytes!("../fixtures/idp_key.pem"))
            .unwrap(),
    )
    .unwrap()
}

/// The identity provider's public side: OpenID discovery and its signing key.
async fn start_idp() -> String {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let issuer = format!("http://127.0.0.1:{port}");
    let iss = issuer.clone();
    tokio::spawn(async move {
        loop {
            let (conn, _) = listener.accept().await.unwrap();
            let iss = iss.clone();
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(
                    move |req: hyper::Request<hyper::body::Incoming>| {
                        let iss = iss.clone();
                        async move {
                            let body = match req.uri().path() {
                                "/.well-known/openid-configuration" => json!({
                                    "issuer": iss, "authorization_endpoint": format!("{iss}/authorize"),
                                    "token_endpoint": format!("{iss}/token"), "jwks_uri": format!("{iss}/jwks"),
                                }),
                                "/jwks" => {
                                    json!({"keys": [{"kty": "RSA", "kid": "k1", "use": "sig", "alg": "RS256",
                                    "n": include_str!("../fixtures/idp_key.n").trim(), "e": "AQAB"}]})
                                }
                                _ => json!({"error": "unsupported"}),
                            };
                            Ok::<_, hyper::Error>(
                                hyper::Response::builder()
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(body.to_string())))
                                    .unwrap(),
                            )
                        }
                    },
                );
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(conn), svc)
                    .await;
            });
        }
    });
    issuer
}

static CLIENT: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(reqwest::Client::new);

/// A POST with `bearer`: the HTTP status and the raw answer.
async fn post(url: &str, bearer: &str, body: &Value) -> (u16, String) {
    let r = CLIENT
        .post(url)
        .bearer_auth(bearer)
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

/// `/admin` as `bearer`.
async fn admin_as(s: &str, bearer: &str, req: Value) -> (u16, String) {
    post(&format!("{s}/admin"), bearer, &req).await
}

/// `/admin` as the operator; must succeed.
async fn admin(s: &str, req: Value) -> Value {
    let (status, body) = admin_as(s, ADMIN_KEY, req.clone()).await;
    assert_eq!(status, 200, "{req}: {body}");
    serde_json::from_str(&body).unwrap()
}

/// The `memstore` binary with its own config dir.
fn memstore(home: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_ampup-memory"))
        .args(args)
        .env_remove("AMPUP_MEMORY_CALLER_IDENTITY")
        .env_remove("MEMSTORE_CALLER_IDENTITY")
        .env("AMPUP_MEMORY_CONFIG_DIR", home)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Everything `bearer` gets back from every read path of selection `sel`: search, facts and passage
/// queries, and the episodes `ids`, as one text. `None` when the selection is refused.
async fn reads(s: &str, sel: &str, bearer: &str, ids: &[&str]) -> Option<String> {
    let mut out = String::new();
    let mut paths = vec![
        ("/search", json!({"data": [[0, "owner note deal", 50, -1]]})),
        (
            "/query",
            json!({"data": [[0, {"find": "facts", "time": "all", "limit": 500}]]}),
        ),
        (
            "/query",
            json!({"data": [[0, {"find": "passages", "text": "note owner", "limit": 100}]]}),
        ),
    ];
    for id in ids {
        paths.push(("/episode", json!({"data": [[0, id]]})));
    }
    for (path, body) in paths {
        let (status, text) = post(&format!("{s}{path}{sel}"), bearer, &body).await;
        if status == 401 || status == 403 {
            return None;
        }
        assert_eq!(status, 200, "{path}{sel}: {text}");
        out.push_str(&text);
    }
    // The Explorer's deals, and what each source taught (the things it said the most about), kept per reader by
    // memory state (twice: the second from what was kept): a deal whose facts went is gone from them.
    for _ in 0..2 {
        let ls = json!({"op": "ls", "path": ["entities", "deal"]});
        let sources = json!({"op": "sources", "top": 20});
        for req in [ls, sources] {
            let (status, text) = post(&format!("{s}/browse{sel}"), bearer, &req).await;
            if status == 401 || status == 403 {
                return None;
            }
            assert!(status == 200 || status == 404, "/browse{sel}: {text}");
            out.push_str(&text);
        }
    }
    let call = |name: &str, args: Value| json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}});
    let mut tools = vec![call("search_memory", json!({"query": "owner note deal"}))];
    for id in ids {
        tools.push(call("get_episode", json!({"episode_id": id})));
    }
    for c in tools {
        let (status, text) = post(&format!("{s}/mcp{sel}"), bearer, &c).await;
        if status == 401 || status == 403 {
            return None;
        }
        out.push_str(&text);
    }
    Some(out)
}

/// What `bearer` reads in acme of the fact whose value is `tag`, once `check` holds for it (within the servers'
/// staleness window): how many independent sources support it, as the facts listing (`/browse`'s `facts`) says, and
/// its freshness note, as a facts query (`/query`) says. A search no longer shows a fact by itself: it answers with
/// the episode the fact cites.
async fn support(
    s: &str,
    bearer: &str,
    tag: &str,
    what: &str,
    check: impl Fn(&Value, &Value) -> bool,
) {
    // The fact whose value is `tag`, wherever an answer holds it (a query's facts give their id in `evidence`).
    fn find(v: &Value, tag: &str) -> Option<Value> {
        match v {
            Value::Object(o)
                if (o.contains_key("fact_id") || o.contains_key("evidence"))
                    && o.get("value") == Some(&json!(tag)) =>
            {
                Some(v.clone())
            }
            Value::Object(o) => o.values().find_map(|v| find(v, tag)),
            Value::Array(a) => a.iter().find_map(|v| find(v, tag)),
            _ => None,
        }
    }
    let listed = json!({"op": "facts", "limit": 500});
    let queried = json!({"data": [[0, {"find": "facts", "time": "now", "limit": 500}]]});
    let t = Instant::now();
    loop {
        let (status, list) = post(&format!("{s}/browse?org=acme"), bearer, &listed).await;
        assert_eq!(status, 200, "{list}");
        let (status, query) = post(&format!("{s}/query?org=acme"), bearer, &queried).await;
        assert_eq!(status, 200, "{query}");
        let fact = |text: &str| find(&serde_json::from_str(text).unwrap(), tag).unwrap_or_default();
        let (n, fresh) = (
            fact(&list)["corroboration"].clone(),
            fact(&query)["freshness"]["note"].clone(),
        );
        if check(&n, &fresh) {
            return;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "{what}: corroboration {n}, freshness {fresh}: {list} {query}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Waits until `check` holds for what `bearer` reads (within the servers' staleness window).
async fn until(
    s: &str,
    sel: &str,
    bearer: &str,
    ids: &[&str],
    what: &str,
    check: impl Fn(&Option<String>) -> bool,
) {
    let t = Instant::now();
    loop {
        let got = reads(s, sel, bearer, ids).await;
        if check(&got) {
            return;
        }
        assert!(t.elapsed() < Duration::from_secs(20), "{what}: {got:?}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Every file under `root` whose bytes hold `tag` (a data file's rows uncompressed: [`crate::stored_bytes`]).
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
            } else if let Some(bytes) = crate::stored_bytes(&p)
                && bytes.windows(tag.len()).any(|w| w == tag.as_bytes())
            {
                out.push(p);
            }
        }
    }
    out
}

/// A memory written straight to the catalog (as ingest would): an episode from `source` that happened
/// `ago` microseconds back, holding `tag`, and a fact whose entity and value carry it, stated then. Returns its id.
async fn seed(store: &Store, scope: &Scope, source: &str, tag: &str, ago: i64) -> String {
    seed_fact(store, scope, source, tag, ago).await.0
}

/// [`seed`], and the id of the fact it commits.
async fn seed_fact(
    store: &Store,
    scope: &Scope,
    source: &str,
    tag: &str,
    ago: i64,
) -> (String, String) {
    store.ensure_scope(scope).await.unwrap();
    let mut ep = Episode::sourced(source, format!("{tag} owner note").as_bytes(), &["*"]);
    ep.occurred_at = chrono::Utc::now().timestamp_micros() - ago;
    let id = ep.episode_id.clone();
    let mut f = Fact::new(&format!("deal:{tag}"), "owner", tag).from_episodes(&[&ep]);
    // Stated when the episode happened.
    f.valid_from = ep.occurred_at;
    let fact = f.fact_id.to_string();
    store.commit(scope, "connector", &[ep], &[f]).await.unwrap();
    (id, fact)
}

#[tokio::test(flavor = "multi_thread")]
async fn old_messages_age_out_for_everyone_and_a_purge_removes_them() {
    // Its index location is set in the environment (below), which no other test may see.
    if !crate::own_process("retention::old_messages_age_out_for_everyone_and_a_purge_removes_them")
    {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let warehouse = dir.path().join("warehouse");
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&warehouse).unwrap();
    // The index lives under this test's directory, so its files are checked too. Set before any store.
    unsafe { std::env::set_var("AMPUP_MEMORY_INDEX_URI", &index_dir) };
    // Reads mark a value not stated again within its predicate's `freshness_days` (acme's schema, below) stale.
    unsafe { std::env::set_var("AMPUP_MEMORY_FRESHNESS", "1") };
    unsafe { std::env::set_var("AMPUP_MEMORY_FRESHNESS_MARKS", "stale") };
    let roots = [warehouse.as_path(), index_dir.as_path()];
    let in_files =
        |tag: &str| -> Vec<PathBuf> { roots.iter().flat_map(|r| files_with(r, tag)).collect() };

    let issuer = start_idp().await;
    let catalog = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true},
                      {"id": "alicefile", "sha256": auth::hex(&sha2::Sha256::digest(ALICE_FILE_KEY.as_bytes())),
                       "user": "alice@acme.com"}]);
    let token_auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let (listener, port) = bound();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog.clone()),
            token_auth: Some(token_auth),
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
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "create_team", "org": "acme", "team": "a1"}),
        json!({"op": "invite", "org": "acme", "members": [
            {"user": "bob@acme.com"}, {"user": "carol@acme.com", "teams": ["a1"]}]}),
        json!({"op": "create_org", "org": "globex", "admin": "gary@globex.com"}),
        json!({"op": "set_schema", "org": "acme", "schema": {"name": "deals", "types": {"deal": {"predicates": {
            "owner": {"type": "string", "freshness_days": 120}}}}}}),
    ] {
        admin(s, change).await;
    }
    let a_key = format!("msk_{}acmereader", uuid::Uuid::new_v4().simple());
    admin(
        s,
        json!({"op": "create_key", "org": "acme", "name": "dash", "role": "reader", "key": a_key}),
    )
    .await;
    let [alice, bob, carol, gary] = [
        "alice@acme.com",
        "bob@acme.com",
        "carol@acme.com",
        "gary@globex.com",
    ]
    .map(|u| id_token(&issuer, u));

    let acme = Scope::org("acme").unwrap();
    let a1 = Scope::team("acme", "a1").unwrap();
    // Ages out when the policy is set; younger; about to age out; kept for good; another source.
    let (old, old_fact) = seed_fact(&store, &acme, "slack:C1:1.0", "xqoldslack", 100 * DAY).await;
    let (young, young_fact) = seed_fact(&store, &acme, "slack:C1:2.0", "xqyoungslack", DAY).await;
    // Reconcile's record that the old message's fact and the young one's are in conflict
    // (`memstore::conflicts`): ids only, so the purge that takes the old fact must take the record too.
    let record = Episode::sourced(
        "reconcile:test",
        json!({"conflict": [old_fact, young_fact]})
            .to_string()
            .as_bytes(),
        &[memstore::conflicts::ACL],
    )
    .without_text_index()
    .version_of(&format!(
        "{}{old_fact}/{young_fact}",
        memstore::conflicts::PREFIX
    ));
    store
        .commit(&acme, "extract:test", &[record], &[])
        .await
        .unwrap();
    // A team lens's fact (`Store::commit_lens_extracted`) citing the old message: it ages out and is purged with it.
    let mut lensed = Fact::new("deal:xqlensold", "owner", "xqlensold");
    lensed.source_episodes = [old.clone().into()].into();
    lensed.valid_from = chrono::Utc::now().timestamp_micros() - 100 * DAY;
    lensed.tags = lensed
        .tags
        .iter()
        .cloned()
        .chain(["lens-a1".into()])
        .collect();
    let read = memstore::Extraction {
        episode_id: old.clone(),
        extractor: "lens:a1_slack@v1".into(),
        facts: 1,
        tokens: None,
        usd: None,
    };
    store
        .commit_lens_extracted(&acme, "a1_slack@v1", "test", &[lensed], &[read], None)
        .await
        .unwrap();
    let a1_lens = memstore::Principal::new("carol@acme.com", &["a1"]).with_lens("lens-a1");
    let lensed_read = async || -> usize {
        store
            .read(&acme, &a1_lens, None)
            .await
            .unwrap()
            .iter()
            .filter(|f| f.is_lens())
            .count()
    };
    assert_eq!(
        lensed_read().await,
        1,
        "a1's lens reader didn't read its fact"
    );
    let (legal, legal_fact) = seed_fact(
        &store,
        &acme,
        "slack:C-legal:1.0",
        "xqlegalslack",
        400 * DAY,
    )
    .await;
    let note = seed(&store, &acme, "note:1", "xqoldnote", 100 * DAY).await;
    // Reconcile's records that an episode stated a fact again (`memstore::corroboration`), as of when it happened:
    // the old message states the young message's fact and the legal channel's again, the young message the old
    // one's. Ids only, so the purge that takes the old message or its fact must take each record naming either.
    let restated = |fact: &str, by: &str, ago: i64| {
        let mut e = Episode::sourced(
            "reconcile:test",
            json!({"restated": [fact, by]}).to_string().as_bytes(),
            &[memstore::corroboration::ACL],
        )
        .without_text_index()
        .version_of(&memstore::corroboration::key(&fact.into(), by));
        e.occurred_at = chrono::Utc::now().timestamp_micros() - ago;
        e
    };
    // And the records of what Bob's agent was served just before writing a note (`memstore::echo`): one naming the
    // old message, one whose note is the old note (which ages out later), one naming the young message alone.
    let served = |note: &str, eps: &[&str]| {
        Episode::sourced(
            &format!(
                "mcp:remember_memory:bob@acme.com:{}",
                memstore::SERVED_SOURCE_TAIL
            ),
            json!({"note": note, "served": eps}).to_string().as_bytes(),
            &[memstore::echo::ACL],
        )
        .without_text_index()
        .version_of(&format!("{}{note}", memstore::SERVED_PREFIX))
    };
    let [bob_note, bob_other] =
        [b"xqbobnote1".as_slice(), b"xqbobnote2"].map(|n| auth::hex(&sha2::Sha256::digest(n)));
    let restatements = [
        memstore::corroboration::key(&(&young_fact).into(), &old),
        memstore::corroboration::key(&(&old_fact).into(), &young),
        memstore::corroboration::key(&(&legal_fact).into(), &old),
    ];
    let served_keys = [
        format!("{}{bob_note}", memstore::SERVED_PREFIX),
        format!("{}{note}", memstore::SERVED_PREFIX),
        format!("{}{bob_other}", memstore::SERVED_PREFIX),
    ];
    store
        .commit(
            &acme,
            "extract:test",
            &[
                restated(&young_fact, &old, 100 * DAY),
                restated(&old_fact, &young, DAY),
                restated(&legal_fact, &old, 100 * DAY),
            ],
            &[],
        )
        .await
        .unwrap();
    store
        .commit(
            &acme,
            "bob@acme.com",
            &[
                served(&bob_note, &[&old]),
                served(&note, &[&young]),
                served(&bob_other, &[&young]),
            ],
            &[],
        )
        .await
        .unwrap();
    let team_old = seed(&store, &a1, "slack:T1:1.0", "xqteamslack", 100 * DAY).await;
    let ids = [old.as_str(), young.as_str(), legal.as_str(), note.as_str()];
    let all = ["xqoldslack", "xqyoungslack", "xqlegalslack", "xqoldnote"];
    until(s, "?org=acme", &bob, &ids, "bob reads acme", |r| {
        r.as_ref()
            .is_some_and(|r| all.iter().all(|t| r.contains(t)))
    })
    .await;
    // The old message supports the young message's fact and the legal channel's (two sources each), and states the
    // legal channel's again within its 120 days: not stale.
    support(s, &bob, "xqyoungslack", "two sources", |n, _| n == 2).await;
    support(s, &bob, "xqlegalslack", "stated again", |n, f| {
        n == 2 && f.is_null()
    })
    .await;

    // An owner review built on the old message, before any policy: Alice makes Bob the owner of `deal:xqgov`,
    // and Carol proposes a change to it whose evidence is the old message. The proposal's row quotes the proposed
    // value; the purge below, which removes the message, takes the proposal with it.
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "set_entity_owner", "org": "acme", "entity": "deal:xqgov", "owner": "bob@acme.com"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    store
        .create_branch(&acme, "govreview", "agent")
        .await
        .unwrap();
    let mut gov_fact = Fact::new("deal:xqgov", "owner", "xqgovvalue");
    gov_fact.source_episodes = [old.as_str().into()].into();
    store
        .commit_on(&acme, "govreview", "agent", &[], &[gov_fact])
        .await
        .unwrap();
    let (status, body) = admin_as(
        s,
        &carol,
        json!({"op": "propose_branch", "org": "acme", "branch": "govreview"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(!in_files("xqgovvalue").is_empty(), "the proposal is stored");

    // Bob pins acme's memory as it is now, as a long-running agent does (`POST /pin`): every message in it.
    let (status, body) = post(
        &format!("{s}/pin?org=acme"),
        &bob,
        &json!({"ttl_secs": 3600}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let pin: Value = serde_json::from_str(&body).unwrap();
    let pinned = format!("?org=acme&at={}", pin["pin"].as_str().unwrap());
    until(
        s,
        &pinned,
        &bob,
        &ids,
        "bob reads acme through his pin",
        |r| {
            r.as_ref()
                .is_some_and(|r| all.iter().all(|t| r.contains(t)))
        },
    )
    .await;

    // Refused, and nothing changes: a service key, a file key in alice's name, globex's admin, a member,
    // an org that doesn't exist.
    let policy = json!(["slack:=30d", "slack:C-legal:=forever"]);
    for (who, org) in [
        (a_key.as_str(), "acme"),
        (ALICE_FILE_KEY, "acme"),
        (gary.as_str(), "acme"),
        (bob.as_str(), "acme"),
        (alice.as_str(), "nosuchorg"),
    ] {
        let (status, body) = admin_as(
            s,
            who,
            json!({"op": "retention", "org": org, "rules": policy}),
        )
        .await;
        assert_eq!(status, 403, "{org}: {body}");
    }
    // A malformed policy, or one that would keep less than a day, is rejected whole.
    for bad in [
        json!(["slack:=12h"]),
        json!(["slack:=0d"]),
        json!(["slack"]),
        json!(["slack:=30d", "slack:=60d"]),
    ] {
        let (status, body) = admin_as(
            s,
            &alice,
            json!({"op": "retention", "org": "acme", "rules": bad}),
        )
        .await;
        assert_eq!(status, 400, "{bad}: {body}");
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let got = reads(s, "?org=acme", &bob, &ids).await.unwrap();
    assert!(all.iter().all(|t| got.contains(t)), "{got}");

    // Acme's admin keeps Slack for 30 days and the legal channel for good.
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "retention", "org": "acme", "rules": policy}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    for who in [&bob, &alice] {
        until(s, "?org=acme", who, &ids, "acme under 30 days", |r| {
            r.as_ref().is_some_and(|r| {
                !r.contains("xqoldslack")
                    && ["xqyoungslack", "xqlegalslack", "xqoldnote"]
                        .iter()
                        .all(|t| r.contains(t))
            })
        })
        .await;
    }
    let t0 = Instant::now();
    while lensed_read().await != 0 {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "a1's lens still reads a fact whose only source aged out"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // The old message no longer counts: one source each, and the legal channel's value, 400 days old, is stale.
    support(s, &bob, "xqyoungslack", "one source", |n, _| n == 1).await;
    support(s, &bob, "xqlegalslack", "not stated again", |n, f| {
        n == 1
            && f.as_str()
                .is_some_and(|f| f.contains("not confirmed since"))
    })
    .await;
    // A pin holds commits, not who may read what: what aged out is gone through Bob's pin too.
    until(
        s,
        &pinned,
        &bob,
        &ids,
        "acme under 30 days, through a pin",
        |r| {
            r.as_ref().is_some_and(|r| {
                !r.contains("xqoldslack")
                    && ["xqyoungslack", "xqlegalslack", "xqoldnote"]
                        .iter()
                        .all(|t| r.contains(t))
            })
        },
    )
    .await;
    // Team a1 is its own scope with its own (empty) policy.
    until(
        s,
        "?org=acme&team=a1",
        &carol,
        &[&team_old],
        "a1 keeps its own",
        |r| r.as_ref().is_some_and(|r| r.contains("xqteamslack")),
    )
    .await;

    // A message already past 30 days when it arrives is never read, and nobody held it: reads go on as before (in
    // debug builds the visibility oracle checks the state made from the last one against a fresh build).
    let late = seed(&store, &acme, "slack:C1:4.0", "xqlateslack", 100 * DAY).await;
    until(
        s,
        "?org=acme",
        &bob,
        &[&late, &young],
        "an aged message arriving late",
        |r| {
            r.as_ref()
                .is_some_and(|r| !r.contains("xqlateslack") && r.contains("xqyoungslack"))
        },
    )
    .await;

    // A message that turns 30 days old while the server runs goes on its own: nothing is written meanwhile.
    let cusp = seed(
        &store,
        &acme,
        "slack:C1:3.0",
        "xqcuspslack",
        30 * DAY - 6_000_000,
    )
    .await;
    until(
        s,
        "?org=acme",
        &bob,
        &[&cusp],
        "the cusp message, still young",
        |r| r.as_ref().is_some_and(|r| r.contains("xqcuspslack")),
    )
    .await;
    until(
        s,
        "?org=acme",
        &bob,
        &[&cusp],
        "the cusp message ages out",
        |r| r.as_ref().is_some_and(|r| !r.contains("xqcuspslack")),
    )
    .await;

    // The operator reads the policy through the CLI; loosening it brings the old message back.
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let (ok, out, err) = memstore(
        &home,
        &["auth", "login", "--server", s, "--api-key", ADMIN_KEY],
    );
    assert!(ok, "{out}{err}");
    let (ok, out, err) = memstore(&home, &["org", "retention", "acme"]);
    assert!(ok, "{out}{err}");
    assert!(
        out.contains("slack:=30d") && out.contains("slack:C-legal:=forever"),
        "{out}"
    );
    // A new policy replaces the old one whole: the legal channel keeps its own rule only if restated.
    let (ok, out, err) = memstore(
        &home,
        &[
            "org",
            "retention",
            "acme",
            "slack:=1y",
            "slack:C-legal:=forever",
        ],
    );
    assert!(ok, "{out}{err}");
    until(s, "?org=acme", &bob, &ids, "acme under a year", |r| {
        r.as_ref()
            .is_some_and(|r| all.iter().all(|t| r.contains(t)))
    })
    .await;
    let (ok, out, err) = memstore(&home, &["org", "retention", "acme", "slack:=12h"]);
    assert!(
        !ok && err.contains("12h"),
        "a typo is refused before it is sent: {out}{err}"
    );
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "retention", "org": "acme", "rules": policy}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    until(
        s,
        "?org=acme",
        &bob,
        &ids,
        "acme under 30 days again",
        |r| {
            r.as_ref()
                .is_some_and(|r| !r.contains("xqoldslack") && r.contains("xqyoungslack"))
        },
    )
    .await;

    // Scripts advice learned (`memstore::scripts`) quote the episodes they rest on: one resting on the old
    // message goes with it, one resting on the young one alone stays.
    let script = |id: &str, eps: &[&String]| memstore::scripts::ScriptRow {
        script_id: id.to_string(),
        owner: String::new(),
        generation: 0,
        episodes: eps.iter().map(|e| e.to_string()).collect(),
        body: format!("{{\"code\": \"def {id}(): pass\"}}"),
    };
    store
        .write_scripts(
            &acme,
            "",
            &[
                script("xqscriptold", &[&old, &young]),
                script("xqscriptyoung", &[&young]),
            ],
        )
        .await
        .unwrap();
    assert!(!in_files("xqscriptold").is_empty() && !in_files("xqscriptyoung").is_empty());
    // A traced call's numbers (`memstore::otel_calls`) go with the trace they are rendered in, as its words do.
    let call = |id: &str, episode: &String| memstore::otel_calls::CallRow {
        call_id: id.into(),
        episode: episode.into(),
        service: "shop-bot".into(),
        conversation: "c1".into(),
        kind: "model".into(),
        name: "mock".into(),
        input_tokens: 10,
        output_tokens: 5,
        cost: 0.001,
        started_at: memstore::now_micros(),
        duration_ms: 20,
        error: false,
        ..Default::default()
    };
    store
        .write_otel_calls(
            &acme,
            &[call("xqcallold", &old), call("xqcallyoung", &young)],
        )
        .await
        .unwrap();
    assert!(!in_files("xqcallold").is_empty() && !in_files("xqcallyoung").is_empty());
    // A span (`memstore::otel_spans`) goes with the episode it is read through, its whole body with it.
    let span = |id: &str, episode: &String| {
        memstore::otel_spans::SpanRow {
        trace_id: "ab".repeat(16).into(),
        span_id: id.into(),
        episode: episode.into(),
        service: "shop-bot".into(),
        name: "chat mock".into(),
        kind: 3,
        started_at: memstore::now_micros(),
        duration_ns: 20_000_000,
        span: format!(r#"{{"spanId":"{id}","name":"chat mock","attributes":[{{"key":"gen_ai.prompt","value":{{"stringValue":"{id} body"}}}}]}}"#).into(),
        resource: r#"{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"shop-bot"}}]}}"#.into(),
        scope: "{}".into(),
        ..Default::default()
    }
    };
    store
        .write_otel_spans(
            &acme,
            &[span("xqspanold", &old), span("xqspanyoung", &young)],
        )
        .await
        .unwrap();
    assert!(!in_files("xqspanold").is_empty() && !in_files("xqspanyoung").is_empty());
    // The trace tables' small files are merged by day as well as at night (`trace_tail`): the old span and call,
    // merged into one file with the young ones, still go with the purge, and the young ones stay.
    store
        .write_otel_spans(&acme, &[span("xqspanyoung2", &young)])
        .await
        .unwrap();
    store
        .write_otel_calls(&acme, &[call("xqcallyoung2", &young)])
        .await
        .unwrap();
    for table in ["otel_spans", "otel_calls"] {
        let merged = store
            .compact_tail(&acme, table, u64::MAX, 2)
            .await
            .unwrap()
            .expect("the small files are merged");
        assert_eq!(merged.removed, 0, "{table}");
    }
    // Feedback on a trace (`memstore::otel_feedback`) goes with the episode its trace is read through.
    let said = |note: &str, episode: &String| memstore::otel_feedback::FeedbackRow {
        feedback_id: note.to_string(),
        kind: "trace".into(),
        trace_id: "ab".repeat(16),
        episodes: vec![episode.to_string()],
        author: "bob@acme.com".into(),
        value: "bad".into(),
        note: Some(format!("{note} was wrong")),
        ..Default::default()
    };
    store
        .write_otel_feedback(&acme, &[said("xqfbold", &old), said("xqfbyoung", &young)])
        .await
        .unwrap();
    assert!(!in_files("xqfbold").is_empty() && !in_files("xqfbyoung").is_empty());
    // So does an item of a test set or a review queue over traces (`memstore::otel_lists`); the list stays.
    let listed = |tag: &str, kind: &str, episode: Option<&String>| memstore::otel_lists::ListRow {
        row_id: tag.to_string(),
        kind: kind.into(),
        list_id: "kept".into(),
        name: if episode.is_none() {
            tag.to_string()
        } else {
            String::new()
        },
        trace_id: if episode.is_some() {
            "ab".repeat(16)
        } else {
            String::new()
        },
        episodes: episode.into_iter().cloned().collect(),
        author: "bob@acme.com".into(),
        state: if episode.is_some() { "added" } else { "open" }.into(),
        expected: episode.map(|_| format!("{tag} is the answer")),
        ..Default::default()
    };
    store
        .write_otel_lists(
            &acme,
            &[
                listed("xqlistkept", "set", None),
                listed("xqlistold", "set_item", Some(&old)),
                listed("xqlistyoung", "set_item", Some(&young)),
            ],
        )
        .await
        .unwrap();
    for t in ["xqlistkept", "xqlistold", "xqlistyoung"] {
        assert!(!in_files(t).is_empty(), "{t} never stored");
    }
    // A score a rule gave a trace as it was stored (`memstore::otel_scores`) goes with the episode the trace is read
    // through, as the trace does.
    let scored = |rule: &str, episode: &String| memstore::otel_scores::ScoreRow {
        kind: "span".into(),
        trace_id: "ab".repeat(16),
        span_id: "cd".repeat(8),
        episodes: vec![episode.to_string()],
        rule: rule.to_string(),
        source: "auto".into(),
        value: 1.0,
        ..Default::default()
    };
    store
        .write_otel_scores(
            &acme,
            &[scored("xqscoreold", &old), scored("xqscoreyoung", &young)],
        )
        .await
        .unwrap();
    assert!(!in_files("xqscoreold").is_empty() && !in_files("xqscoreyoung").is_empty());
    // Until a purge the aged-out messages are still stored; the purge removes them from every file, the record of
    // the conflict the old one's fact was in with them, and nothing else.
    assert!(!in_files("xqoldslack").is_empty() && !in_files("xqlensold").is_empty());
    assert!(!in_files(&old_fact).is_empty(), "the record is stored");
    for k in restatements.iter().chain(&served_keys) {
        assert!(!in_files(k).is_empty(), "{k} is stored");
    }
    crate::put_long_ago(dir.path());
    let (ok, out, err) = memstore(&home, &["org", "purge", "acme"]);
    assert!(ok, "{out}{err}");
    let done: Value = serde_json::from_str(&out).unwrap();
    // The old message, the cusp one and the one that arrived aged; their facts and the lens's.
    assert_eq!(done["purged"]["episodes"], 3, "{out}");
    assert_eq!(done["purged"]["facts"], 5, "{out}");
    // The proposal built on the old message went with it: its quoted value is in no file, and the inbox
    // doesn't list it.
    for t in [
        "xqoldslack",
        "xqlensold",
        "xqcuspslack",
        "xqlateslack",
        "xqgovvalue",
        "xqscriptold",
        "xqcallold",
        "xqspanold",
        "xqfbold",
        "xqlistold",
        "xqscoreold",
        &old_fact,
    ] {
        assert_eq!(in_files(t), Vec::<PathBuf>::new(), "{t}");
    }
    // Every record naming the old message or its fact went with them; the record of what Bob's agent was served
    // that names the young message alone, and the one whose note is still stored, stay.
    for k in restatements.iter().chain(&served_keys[..1]) {
        assert_eq!(in_files(k), Vec::<PathBuf>::new(), "{k}");
    }
    for k in &served_keys[1..] {
        assert!(!in_files(k).is_empty(), "{k} went with the purge");
    }
    support(s, &bob, "xqyoungslack", "one source, purged", |n, _| n == 1).await;
    assert!(
        !in_files(&young_fact).is_empty(),
        "the young fact went with the purge"
    );
    let (status, body) = admin_as(s, &bob, json!({"op": "list_proposals", "org": "acme"})).await;
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains("xqgov"), "{body}");
    for t in [
        "xqyoungslack",
        "xqlegalslack",
        "xqoldnote",
        "xqteamslack",
        "xqscriptyoung",
        "xqcallyoung",
        "xqcallyoung2",
        "xqspanyoung",
        "xqspanyoung2",
        "xqfbyoung",
        "xqlistyoung",
        "xqscoreyoung",
        "xqlistkept",
    ] {
        assert!(!in_files(t).is_empty(), "{t} went with the purge");
    }
    // Bob's pin, live all along, kept none of it: through it he reads what is left, and nothing purged.
    until(
        s,
        &pinned,
        &bob,
        &ids,
        "acme after the purge, through a pin",
        |r| {
            r.as_ref().is_some_and(|r| {
                !r.contains("xqoldslack")
                    && ["xqyoungslack", "xqlegalslack", "xqoldnote"]
                        .iter()
                        .all(|t| r.contains(t))
            })
        },
    )
    .await;
    // Acme's audit holds each policy change and the purge, counts and rules only, never what went.
    let (status, body) = admin_as(s, &alice, json!({"op": "audit", "org": "acme"})).await;
    assert_eq!(status, 200, "{body}");
    for want in [
        "retention: slack:=30d slack:C-legal:=forever",
        "retention: slack:=1y slack:C-legal:=forever",
        r#"purge retracted memory: {\"episodes\":3"#,
    ] {
        assert!(body.contains(want), "{want} not in acme's audit: {body}");
    }
    assert!(!body.contains("xqoldslack"), "{body}");

    // A purge stopped right after its last rewrite (the episodes table's) committed, before the files it replaced
    // were deleted (as if the process were killed there): the old note's episode row is out of the table but still
    // in its old data files. The next purge, which finds nothing left to remove, still deletes them. Notes age out
    // now too, and so do session transcripts, under a rule for them alone: a part of Carol's, sent 101 days ago and
    // sent again with more the day after, goes for her in both versions, not only the newest, and leaves every file,
    // while what she remembered 100 days ago stays. Session records have a rule of their own the same way: her
    // session's, ended 101 days ago, ages out under `memstore:session:`.
    let script = |said: &str, ago: i64| {
        let mut ep = Episode::sourced(
            "mcp:remember_memory:carol@acme.com:memstore:transcript:claude-code:launch:s-xqaged",
            format!("Result of Bash (call 1):\n  {said}").as_bytes(),
            &["user:carol@acme.com"],
        )
        .version_of("transcripts/claude-code/s-xqaged/00000000")
        .without_text_index();
        ep.occurred_at = chrono::Utc::now().timestamp_micros() - ago;
        ep
    };
    let (first, more) = (
        script("xqscriptfirst", 101 * DAY),
        script("xqscriptfirst xqscriptmore", 100 * DAY),
    );
    // Another session of hers, sent today, stays.
    let young_source =
        "mcp:remember_memory:carol@acme.com:memstore:transcript:claude-code:launch:s-xqyoung";
    let young = |said: &str, from: u32| {
        let mut ep = Episode::sourced(
            young_source,
            format!("User:\n  {said}").as_bytes(),
            &["user:carol@acme.com"],
        )
        .version_of(&format!("transcripts/claude-code/s-xqyoung/{from:08}"))
        .without_text_index();
        ep.occurred_at = chrono::Utc::now().timestamp_micros();
        ep
    };
    let script_ids = [first.episode_id.clone(), more.episode_id.clone()];
    let script_ids = [script_ids[0].as_str(), script_ids[1].as_str()];
    let mut remembered = Episode::sourced(
        "mcp:remember_memory:carol@acme.com:claude-code:launch:s-xqaged",
        b"xqrememberedold: launch reviews go to the release channel",
        &["user:carol@acme.com"],
    );
    remembered.occurred_at = chrono::Utc::now().timestamp_micros() - 100 * DAY;
    let remembered_id = remembered.episode_id.clone();
    let mut record = Episode::sourced(
        "mcp:remember_memory:carol@acme.com:memstore:session:s-xqagedsession",
        b"Session s-xqagedsession\n\nTask: xqsessionold ship the launch\n",
        &["user:carol@acme.com"],
    );
    record.occurred_at = chrono::Utc::now().timestamp_micros() - 101 * DAY;
    let record_id = record.episode_id.clone();
    store
        .commit(
            &acme,
            "carol@acme.com",
            &[first, more, young("xqscriptyoung", 0), remembered, record],
            &[],
        )
        .await
        .unwrap();
    until(
        s,
        "?org=acme",
        &carol,
        &script_ids,
        "carol reads her transcript",
        |r| r.as_ref().is_some_and(|r| r.contains("xqscriptmore")),
    )
    .await;
    until(
        s,
        "?org=acme",
        &carol,
        &[record_id.as_str()],
        "carol reads her session's record",
        |r| r.as_ref().is_some_and(|r| r.contains("xqsessionold")),
    )
    .await;
    // Its turns are found in the index of her sessions.
    let sync_turns = async || {
        store.fresh_visibility(&acme, "main").await.unwrap();
        memstore::turns::sync_now(&store, &acme).await.unwrap();
    };
    let turns = async || {
        let req = json!({"query": "xqscriptmore xqscriptyoung xqscriptlater xqscriptbeside"});
        let (status, body) = post(&format!("{s}/turns/search?org=acme"), &carol, &req).await;
        assert_eq!(status, 200, "{body}");
        body
    };
    sync_turns().await;
    assert!(!files_with(&index_dir, "xqscriptmore").is_empty());
    let body = turns().await;
    assert!(body.contains("xqscriptmore"), "{body}");
    // Messages appended to a session (`/turns`). One she forgets is in no version anyone reads, nor is a fact that
    // cites its block, by the time the forget answers; sent again it is not kept, long after it was one of the last;
    // and the next sync takes it out of the index's files. What was sent beside it stays.
    let ask = async |path: &str, req: Value| -> Value {
        let (status, body) = post(&format!("{s}{path}?org=acme"), &carol, &req).await;
        assert_eq!(status, 200, "{path}: {body}");
        serde_json::from_str(&body).unwrap()
    };
    let append = async |app: &str, session: &str, messages: &[(&str, &str)]| -> Value {
        let messages: Vec<Value> = messages
            .iter()
            .map(|(id, said)| json!({"id": id, "role": "user", "content": said}))
            .collect();
        ask(
            "/turns",
            json!({"app": app, "session_id": session, "messages": messages}),
        )
        .await
    };
    let of = |app: &str, session: &str| json!({"app": app, "session_id": session});
    let carols = memstore::Principal::new("carol@acme.com", &["acme"]);
    let block = async |app: &str, session: &str| -> Vec<String> {
        let vis = store.fresh_visibility(&acme, "main").await.unwrap();
        vis.document_versions(&format!("transcripts/{app}/{session}/t0000000001"))
            .into_iter()
            .flat_map(|(_, v)| v.into_iter().map(String::from))
            .collect()
    };
    append(
        "helpdesk",
        "s-xqapp",
        &[("m1", "xqappkept reset"), ("m2", "xqappgone secret")],
    )
    .await;
    append("helpdesk", "s-xqapp", &[("m3", "xqapplater thanks")]).await;
    let versions = block("helpdesk", "s-xqapp").await;
    assert_eq!(versions.len(), 2);
    let mut cites = Fact::new("deal:xqappfact", "owner", "xqappfact");
    cites.source_episodes = [versions[0].clone().into()].into();
    store
        .commit(&acme, "carol@acme.com", &[], &[cites])
        .await
        .unwrap();
    let cited = async || {
        store.fresh_visibility(&acme, "main").await.unwrap();
        let facts = store.read(&acme, &carols, None).await.unwrap();
        facts.iter().any(|f| f.entity.contains("xqappfact"))
    };
    assert!(cited().await, "she reads the fact her message gave");
    sync_turns().await;
    assert!(!files_with(&index_dir, "xqappgone").is_empty());
    let mut one = of("helpdesk", "s-xqapp");
    one["seq"] = json!(2);
    let v = ask("/turns/forget", one).await;
    assert_eq!(v["forgotten"], true, "{v}");
    let by_id: Vec<&str> = versions.iter().map(String::as_str).collect();
    let old = reads(s, "?org=acme", &carol, &by_id).await;
    assert!(
        !old.as_ref().is_some_and(|r| r.contains("xqapp")),
        "an old version is read: {old:?}"
    );
    assert!(!cited().await, "a fact outlived the message it came from");
    let v = ask("/turns/read", of("helpdesk", "s-xqapp"))
        .await
        .to_string();
    assert!(
        v.contains("xqappkept") && v.contains("xqapplater") && !v.contains("xqappgone"),
        "{v}"
    );
    let v = ask("/turns/search", json!({"query": "xqappgone secret"}))
        .await
        .to_string();
    assert!(!v.contains("xqappgone"), "{v}");
    // While its block reads short (a folder's file being written over), nothing is kept: the server can't know then what
    // was forgotten.
    let newest = block("helpdesk", "s-xqapp").await.remove(0);
    let file = files_with(dir.path(), "xqappkept")
        .into_iter()
        .find(|f| f.ends_with(&newest))
        .expect("the newest version's body");
    let whole = std::fs::read(&file).unwrap();
    for left in [0, whole.len() / 2, whole.len() - 1] {
        std::fs::write(&file, &whole[..left]).unwrap();
        let mut again = of("helpdesk", "s-xqapp");
        again["messages"] = json!([{"id": "m2", "role": "user", "content": "xqappgone secret"}]);
        let (status, body) = post(&format!("{s}/turns?org=acme"), &carol, &again).await;
        assert_eq!(status, 503, "{left} bytes of its block left: {body}");
    }
    std::fs::write(&file, &whole).unwrap();
    for how in ["missing", "unreadable"] {
        std::fs::remove_file(&file).unwrap();
        if how == "unreadable" {
            std::fs::create_dir(&file).unwrap();
        }
        let mut again = of("helpdesk", "s-xqapp");
        again["messages"] = json!([{"id": "m2", "role": "user", "content": "xqappgone secret"}]);
        let (status, body) = post(&format!("{s}/turns?org=acme"), &carol, &again).await;
        assert_eq!(status, 503, "its block {how}: {body}");
        if how == "unreadable" {
            std::fs::remove_dir(&file).unwrap();
        }
        std::fs::write(&file, &whole).unwrap();
    }
    for start in [0, 200] {
        let more: Vec<(String, String)> = (start..start + 200)
            .map(|i| (format!("n{i}"), format!("filler {i}")))
            .collect();
        let more: Vec<(&str, &str)> = more.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        append("helpdesk", "s-xqapp", &more).await;
        let v = append("helpdesk", "s-xqapp", &[("m2", "xqappgone secret")]).await;
        assert_eq!(
            (&v["stored"], &v["messages"][0]["forgotten"]),
            (&json!(0), &json!(true)),
            "{v}"
        );
    }
    sync_turns().await;
    assert_eq!(files_with(&index_dir, "xqappgone"), Vec::<PathBuf>::new());
    // Forgetting a block by its episode's id (`/forget`) forgets every message in it, in every version.
    append("helpdesk", "s-xqblock", &[("m1", "xqblockgone one")]).await;
    append("helpdesk", "s-xqblock", &[("m2", "xqblockgone two")]).await;
    let versions = block("helpdesk", "s-xqblock").await;
    ask("/forget", json!({"episode_id": versions[0]})).await;
    let v = append(
        "helpdesk",
        "s-xqblock",
        &[("m1", "xqblockgone one"), ("m3", "xqblocknew")],
    )
    .await;
    assert_eq!(
        (&v["stored"], &v["last_seq"]),
        (&json!(1), &json!(3)),
        "{v}"
    );
    let by_id: Vec<&str> = versions.iter().map(String::as_str).collect();
    let old = reads(s, "?org=acme", &carol, &by_id).await;
    assert!(
        !old.as_ref().is_some_and(|r| r.contains("xqblockgone")),
        "{old:?}"
    );
    let v = ask("/turns/read", of("helpdesk", "s-xqblock"))
        .await
        .to_string();
    assert!(
        v.contains("xqblocknew") && !v.contains("xqblockgone"),
        "{v}"
    );
    // A session forgotten whole, with parts of a transcript and messages appended: neither kind is read, and neither
    // route takes more of it.
    let part = |from: u64| {
        json!({"harness": "claude-code", "repo": "launch", "session_id": "s-xqmixed", "from": from,
               "text": "User:\n  xqmixedpart plan"})
    };
    let v = ask("/transcripts", part(0)).await;
    assert_eq!(v["kept"], true, "{v}");
    append("claude-code", "s-xqmixed", &[("m1", "xqmixedturn plan")]).await;
    let v = ask("/turns/read", of("claude-code", "s-xqmixed"))
        .await
        .to_string();
    assert!(
        v.contains("xqmixedpart") && v.contains("xqmixedturn"),
        "{v}"
    );
    let v = ask("/turns/forget", of("claude-code", "s-xqmixed")).await;
    assert_eq!(v["forgotten"], true, "{v}");
    for from in [0, 7] {
        let v = ask("/transcripts", part(from)).await;
        assert_eq!(
            (&v["kept"], &v["forgotten"]),
            (&json!(false), &json!(true)),
            "{v}"
        );
    }
    let v = append("claude-code", "s-xqmixed", &[("m2", "xqmixedturn again")]).await;
    assert_eq!(
        (&v["stored"], &v["forgotten"]),
        (&json!(0), &json!(true)),
        "{v}"
    );
    let v = ask("/turns/read", of("claude-code", "s-xqmixed"))
        .await
        .to_string();
    assert!(
        !v.contains("xqmixed ") && !v.contains("xqmixedpart") && !v.contains("xqmixedturn"),
        "{v}"
    );
    // A part whose server hadn't heard of the forget when it took it, and died once it had committed it: read by no
    // one from the first, whatever reads, and its text goes with the purge below.
    let late = Episode::sourced(
        "mcp:remember_memory:carol@acme.com:memstore:transcript:claude-code:launch:s-xqmixed",
        b"User:\n  xqmixedlate plan",
        &["user:carol@acme.com"],
    )
    .version_of("transcripts/claude-code/s-xqmixed/00000009")
    .without_text_index();
    let late_id = late.episode_id.clone();
    store
        .commit(&acme, "carol@acme.com", &[late], &[])
        .await
        .unwrap();
    let vis = store.fresh_visibility(&acme, "main").await.unwrap();
    assert!(
        !vis.can_see_episode(&late_id, &carols),
        "a late part is read"
    );
    // The server has heard of it once it reads what was committed after it.
    let after = seed(&store, &acme, "slack:C1:late", "xqafterlate", DAY).await;
    until(
        s,
        "?org=acme",
        &carol,
        &[after.as_str()],
        "a message committed after the late part",
        |r| r.as_ref().is_some_and(|r| r.contains("xqafterlate")),
    )
    .await;
    sync_turns().await;
    for (path, req) in [
        ("/turns/read", of("claude-code", "s-xqmixed")),
        ("/turns/search", json!({"query": "xqmixedlate plan"})),
        ("/turns/sessions", json!({})),
        ("/episode", json!({"data": [[0, late_id]]})),
    ] {
        let v = ask(path, req).await.to_string();
        assert!(!v.contains("xqmixedlate"), "{path}: {v}");
        assert!(path != "/turns/sessions" || !v.contains("s-xqmixed"), "{v}");
    }
    assert_eq!(files_with(&index_dir, "xqmixedlate"), Vec::<PathBuf>::new());
    assert!(!in_files("xqmixedlate").is_empty());
    // A block last written 100 days ago, for the policy below.
    append("helpdesk", "s-xqappaged", &[("m1", "xqappaged told")]).await;
    let recent = block("helpdesk", "s-xqappaged").await.remove(0);
    let body = store
        .episode_bodies(&acme, vec![recent.clone()])
        .await
        .unwrap();
    let mut aged = Episode::sourced(
        "mcp:remember_memory:carol@acme.com:memstore:transcript:helpdesk::s-xqappold",
        &body[&recent],
        &["user:carol@acme.com"],
    )
    .version_of("transcripts/helpdesk/s-xqappold/t0000000001")
    .without_text_index();
    aged.occurred_at = chrono::Utc::now().timestamp_micros() - 100 * DAY;
    store
        .commit(&acme, "carol@acme.com", &[aged], &[])
        .await
        .unwrap();
    let t = Instant::now();
    loop {
        let v = ask("/turns/read", of("helpdesk", "s-xqappold")).await;
        if v.to_string().contains("xqappaged told") {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(20), "{v}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "retention", "org": "acme",
            "rules": ["slack:=30d", "slack:C-legal:=forever", "note:=30d", "memstore:transcript:=30d",
                      "memstore:session:=30d"]}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    until(
        s,
        "?org=acme",
        &carol,
        &script_ids,
        "every version of her transcript's part ages out",
        |r| r.as_ref().is_some_and(|r| !r.contains("xqscriptfirst")),
    )
    .await;
    // No turn of it matches, whether or not the index of them has heard of it; then they leave its files.
    let body = turns().await;
    assert!(
        body.contains("xqscriptyoung") && !body.contains("xqscriptmore"),
        "an aged-out turn matches: {body}"
    );
    sync_turns().await;
    assert!(!files_with(&index_dir, "xqscriptyoung").is_empty());
    for t in ["xqscriptfirst", "xqscriptmore"] {
        assert_eq!(
            files_with(&index_dir, t),
            Vec::<PathBuf>::new(),
            "{t} still indexed"
        );
    }
    // Nor is the aged-out block read, or its message kept when it is sent again; one from today stays.
    let v = ask("/turns/read", of("helpdesk", "s-xqappold"))
        .await
        .to_string();
    assert!(!v.contains("xqappaged"), "an aged-out message is read: {v}");
    let v = append("helpdesk", "s-xqappold", &[("m1", "xqappaged told")]).await;
    assert_eq!(
        (&v["stored"], &v["messages"][0]["forgotten"]),
        (&json!(0), &json!(true)),
        "{v}"
    );
    let v = ask("/turns/read", of("helpdesk", "s-xqappaged"))
        .await
        .to_string();
    assert!(v.contains("xqappaged told"), "{v}");
    // A delete by the young session's source takes its turns at once, then out of the index's files, while another
    // session's stay. The same part written again stays out, and a later one under that source is found.
    let part = json!({"harness": "claude-code", "repo": "launch", "session_id": "s-xqbeside", "from": 0,
                      "text": "User:\n  xqscriptbeside"});
    let (status, body) = post(&format!("{s}/transcripts?org=acme"), &carol, &part).await;
    assert_eq!(status, 200, "{body}");
    sync_turns().await;
    assert!(!files_with(&index_dir, "xqscriptbeside").is_empty());
    let gone = json!({"source": young_source});
    let (status, body) = post(&format!("{s}/retract?org=acme"), &alice, &gone).await;
    assert!(
        status == 200 && body.contains(r#""retracted":1"#),
        "{status} {body}"
    );
    let body = turns().await;
    assert!(
        body.contains("xqscriptbeside") && !body.contains("xqscriptyoung"),
        "a turn under a deleted source matches: {body}"
    );
    sync_turns().await;
    assert_eq!(
        files_with(&index_dir, "xqscriptyoung"),
        Vec::<PathBuf>::new(),
        "a turn under a deleted source still indexed"
    );
    let again = [young("xqscriptyoung", 0), young("xqscriptlater", 1)];
    store
        .commit(&acme, "carol@acme.com", &again, &[])
        .await
        .unwrap();
    for _ in ["read from its text", "read from the index"] {
        // Until the server's memory holds the later part.
        let up = Instant::now();
        let body = loop {
            let body = turns().await;
            if body.contains("xqscriptlater") || up.elapsed() > Duration::from_secs(30) {
                break body;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert!(
            body.contains("xqscriptlater") && !body.contains("xqscriptyoung"),
            "a session whose source was deleted, then written to: {body}"
        );
        sync_turns().await;
        assert_eq!(
            files_with(&index_dir, "xqscriptyoung"),
            Vec::<PathBuf>::new()
        );
        assert!(!files_with(&index_dir, "xqscriptlater").is_empty());
    }
    let listing = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "get_episode",
                         "arguments": {"document": "transcripts/claude-code/s-xqaged/00000000"}}});
    let (_, body) = post(&format!("{s}/mcp?org=acme"), &carol, &listing).await;
    assert!(!body.contains("xqscriptfirst"), "{body}");
    let kept = reads(s, "?org=acme", &carol, &[remembered_id.as_str()]).await;
    assert!(
        kept.as_ref().is_some_and(|r| r.contains("xqrememberedold")),
        "a transcripts rule aged out what she remembered: {kept:?}"
    );
    until(
        s,
        "?org=acme",
        &carol,
        &[record_id.as_str()],
        "her session's record ages out under the session rule",
        |r| r.as_ref().is_none_or(|r| !r.contains("xqsessionold")),
    )
    .await;
    unsafe { std::env::set_var("AMPUP_MEMORY_TEST", "stop_after_rewrite=episodes") };
    crate::put_long_ago(dir.path());
    let (ok, out, err) = memstore(&home, &["org", "purge", "acme"]);
    unsafe { std::env::remove_var("AMPUP_MEMORY_TEST") };
    assert!(!ok, "the purge should have stopped: {out}{err}");
    let episode_files = |id: &str| -> Vec<PathBuf> {
        in_files(id)
            .into_iter()
            .filter(|f| f.to_string_lossy().contains("/episodes/"))
            .collect()
    };
    assert_eq!(in_files("xqoldnote"), Vec::<PathBuf>::new(), "{out}{err}");
    assert!(
        !episode_files(&note).is_empty(),
        "no replaced episodes file left to recover: {out}{err}"
    );
    let (ok, out, err) = memstore(&home, &["org", "purge", "acme"]);
    assert!(ok, "{out}{err}");
    assert_eq!(episode_files(&note), Vec::<PathBuf>::new());
    // The record whose note aged out went with it; the one naming the young message alone stays.
    assert_eq!(in_files(&served_keys[1]), Vec::<PathBuf>::new());
    assert!(!in_files(&served_keys[2]).is_empty(), "went with the purge");
    for t in [
        "xqscriptfirst",
        "xqscriptmore",
        "xqmixedpart",
        "xqmixedturn",
        "xqmixedlate",
    ] {
        assert_eq!(in_files(t), Vec::<PathBuf>::new(), "{t} still stored");
    }
    for t in [
        "xqyoungslack",
        "xqlegalslack",
        "xqteamslack",
        "xqrememberedold",
    ] {
        assert!(!in_files(t).is_empty(), "{t} went with the purge");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_nightly_window_purges_what_aged_out_or_was_deleted_where_the_org_asked() {
    // Its maintenance window and index location are set in the environment (below), which no other test may see.
    if !crate::own_process(
        "retention::the_nightly_window_purges_what_aged_out_or_was_deleted_where_the_org_asked",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let warehouse = dir.path().join("warehouse");
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&warehouse).unwrap();
    unsafe { std::env::set_var("AMPUP_MEMORY_INDEX_URI", &index_dir) };
    // The window held open, a pass every second; what is purged must have been hidden for 8 seconds first.
    const GRACE: Duration = Duration::from_secs(8);
    unsafe { std::env::set_var("AMPUP_MEMORY_MAINTAIN_WINDOW", "always") };
    unsafe { std::env::set_var("AMPUP_MEMORY_MAINTAIN_SECS", "1") };
    unsafe { std::env::set_var("AMPUP_MEMORY_TEST", "maintain_pace_secs=0") };
    unsafe { std::env::set_var("AMPUP_MEMORY_PURGE_GRACE", "8s") };
    // No table is compacted: what a delete rewrites, and what one cut short left, goes all the same.
    unsafe { std::env::set_var("AMPUP_MEMORY_COMPACT", "off") };
    let roots = [warehouse.as_path(), index_dir.as_path()];
    let in_files =
        |tag: &str| -> Vec<PathBuf> { roots.iter().flat_map(|r| files_with(r, tag)).collect() };

    let issuer = start_idp().await;
    let catalog = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let token_auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let (listener, port) = bound();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog.clone()),
            token_auth: Some(token_auth),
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
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}]}),
        json!({"op": "create_org", "org": "globex", "admin": "gary@globex.com"}),
    ] {
        admin(s, change).await;
    }
    let [alice, bob, gary] =
        ["alice@acme.com", "bob@acme.com", "gary@globex.com"].map(|u| id_token(&issuer, u));

    // In each org: a message older than its policy, a young one, and one its source then deletes.
    let (acme, globex) = (Scope::org("acme").unwrap(), Scope::org("globex").unwrap());
    // The server reads acme first, so the messages below are commits its cache hasn't seen when Bob pins acme right
    // after them: a pin still holds every commit made before it was asked for, whoever made it.
    assert!(reads(s, "?org=acme", &bob, &[]).await.is_some());
    let acme_old = seed(&store, &acme, "slack:C1:1.0", "xqpurgeoldslack", 100 * DAY).await;
    let acme_young = seed(&store, &acme, "slack:C1:2.0", "xqpurgeyoungslack", DAY).await;
    let acme_deleted = seed(&store, &acme, "slack:C1:3.0", "xqpurgedeleted", DAY).await;
    seed(&store, &globex, "slack:G1:1.0", "xqkeptoldslack", 100 * DAY).await;
    let globex_deleted = seed(&store, &globex, "slack:G1:3.0", "xqkeptdeleted", DAY).await;
    // Bob pins acme's memory as it is now, every message in it, and keeps the pin live throughout: it never keeps
    // what the purge deletes.
    let (status, body) = post(
        &format!("{s}/pin?org=acme"),
        &bob,
        &json!({"ttl_secs": 3600}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let pinned = format!(
        "?org=acme&at={}",
        serde_json::from_str::<Value>(&body).unwrap()["pin"]
            .as_str()
            .unwrap()
    );
    // Each is hidden from the commit that hides it on: at or after these.
    let deleting = Instant::now();
    for (scope, source) in [(&acme, "slack:C1:3.0"), (&globex, "slack:G1:3.0")] {
        store
            .retract_episodes(scope, "connector", &AclTarget::Source(source.into()))
            .await
            .unwrap();
    }
    // Only an org's admins (or the operator) turn the purge on: a member and another org's admin are refused.
    let purge_on =
        |org: &str| json!({"op": "set_settings", "org": org, "settings": {"purge": true}});
    for (who, org) in [(bob.as_str(), "acme"), (gary.as_str(), "acme")] {
        let (status, body) = admin_as(s, who, purge_on(org)).await;
        assert_eq!(status, 403, "{org}: {body}");
    }
    // Both keep Slack 30 days; acme asks for the purge, globex doesn't.
    let aging = Instant::now();
    for (who, org) in [(&alice, "acme"), (&gary, "globex")] {
        let (status, body) = admin_as(
            s,
            who,
            json!({"op": "retention", "org": org, "rules": ["slack:=30d"]}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
    }
    let (status, body) = admin_as(s, &alice, purge_on("acme")).await;
    assert_eq!(status, 200, "{body}");

    // Hidden from every read at once, still in storage for the grace (the window runs every second meanwhile).
    until(s, "?org=acme", &bob, &[], "acme hides what went", |r| {
        r.as_ref().is_some_and(|r| {
            r.contains("xqpurgeyoungslack")
                && !r.contains("xqpurgeoldslack")
                && !r.contains("xqpurgedeleted")
        })
    })
    .await;
    for (t, since) in [("xqpurgedeleted", deleting), ("xqpurgeoldslack", aging)] {
        let within_grace = since.elapsed() < GRACE;
        assert!(
            !in_files(t).is_empty() || !within_grace,
            "{t} was purged within the grace"
        );
    }

    // Past the grace, a night's rewrites leave acme's aged-out and deleted messages out of every file: the
    // episodes, their bodies, their facts and the index. The young one stays, and so does all of globex.
    crate::put_long_ago(dir.path());
    let t = Instant::now();
    while ["xqpurgeoldslack", "xqpurgedeleted"]
        .iter()
        .any(|t| !in_files(t).is_empty())
    {
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "the window never purged: {:?}",
            [in_files("xqpurgeoldslack"), in_files("xqpurgedeleted")]
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(aging.elapsed() >= GRACE, "purged within the grace");
    for t in ["xqpurgeyoungslack", "xqkeptoldslack", "xqkeptdeleted"] {
        assert!(!in_files(t).is_empty(), "{t} went with the purge");
    }
    until(
        s,
        "?org=acme",
        &bob,
        &[&acme_young],
        "acme reads its young message",
        |r| r.as_ref().is_some_and(|r| r.contains("xqpurgeyoungslack")),
    )
    .await;
    // Through Bob's pin, live all along: the young message, and nothing purged.
    until(
        s,
        &pinned,
        &bob,
        &[&acme_young, &acme_old, &acme_deleted],
        "acme through a pin taken before the purge",
        |r| {
            r.as_ref().is_some_and(|r| {
                r.contains("xqpurgeyoungslack")
                    && !r.contains("xqpurgeoldslack")
                    && !r.contains("xqpurgedeleted")
            })
        },
    )
    .await;

    // Acme's audit says how much went, never what (each was hidden at its own time, so one night or two); globex's
    // has no purge.
    let t = Instant::now();
    loop {
        let (status, body) = admin_as(s, &alice, json!({"op": "audit", "org": "acme"})).await;
        assert_eq!(status, 200, "{body}");
        let row = r#"scheduled purge (deleted at the source or past retention for over 8s): {\"episodes\":"#;
        let purged: usize = body
            .split(row)
            .skip(1)
            .map(|rest| {
                rest.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse::<usize>()
                    .unwrap()
            })
            .sum();
        if purged == 2 {
            assert!(!body.contains("xqpurge"), "{body}");
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "{purged} episodes purged in acme's audit: {body}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // Once it says so, their rows are in no file of the episodes table (a purge deletes the bodies first, so their
    // words leave every file a moment before their rows do); the young one's stay.
    let episode_files = |id: &str| -> Vec<PathBuf> {
        files_with(&warehouse, id)
            .into_iter()
            .filter(|f| f.to_string_lossy().contains("/episodes/"))
            .collect()
    };
    for id in [&acme_old, &acme_deleted] {
        assert_eq!(episode_files(id), Vec::<PathBuf>::new(), "episode {id}");
    }
    assert!(!episode_files(&acme_young).is_empty());
    let (status, body) = admin_as(s, &gary, json!({"op": "audit", "org": "globex"})).await;
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains("scheduled purge"), "{body}");

    // A purge of globex killed right after its episodes' rewrite committed leaves the files it replaced, the deleted
    // message's row in them: the next night deletes them.
    let fixed = |v: &str| unsafe { std::env::set_var("AMPUP_MEMORY_TEST", v) };
    fixed("maintain_pace_secs=0;stop_after_rewrite=episodes");
    let stopped = store.purge_retracted_in(&globex.namespace()).await;
    fixed("maintain_pace_secs=0");
    let e = format!("{:#}", stopped.unwrap_err());
    assert!(e.contains("stopped after committing the rewrite"), "{e}");
    let t = Instant::now();
    while !episode_files(&globex_deleted).is_empty() {
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "files a purge replaced outlived it: {:?}",
            episode_files(&globex_deleted)
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// The retired counts of how often a lesson was said again (`memstore::advice_recur`) name the sessions they counted,
/// and a store may still hold them, a version per round. Retired, no version is left to the engine and a purge takes
/// each from every file. Where they aren't retired yet, forgetting anyone takes them, whoever's sessions they name,
/// and nothing of anyone else's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_retired_recurrence_counts_go_with_a_purge_and_with_any_forget() {
    // Its index location is set in the environment (below), which no other test may see.
    if !crate::own_process(
        "retention::the_retired_recurrence_counts_go_with_a_purge_and_with_any_forget",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (warehouse, index_dir) = (dir.path().join("warehouse"), dir.path().join("index"));
    std::fs::create_dir_all(&warehouse).unwrap();
    unsafe { std::env::set_var("AMPUP_MEMORY_INDEX_URI", &index_dir) };
    let in_files = |tag: &str| -> Vec<PathBuf> { files_with(&warehouse, tag) };
    let catalog = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let store = Store::new(catalog);
    let (acme, globex) = (Scope::org("acme").unwrap(), Scope::org("globex").unwrap());
    let mut ids = vec![];
    for (scope, org) in [(&acme, "acme"), (&globex, "globex")] {
        store.ensure_scope(scope).await.unwrap();
        seed(&store, scope, "slack:C1:1.0", &format!("xqkept{org}"), DAY).await;
        for round in ["one", "two"] {
            let body = json!({"checked": {format!("xqsession{org}{round}"): 1}, "notes": {}});
            let counts = Episode::sourced(
                memstore::RECURRENCE_SOURCE,
                body.to_string().as_bytes(),
                &["user:advice-recurrence@memstore.invalid"],
            )
            .version_of(memstore::advice_recur::DOC)
            .without_text_index();
            ids.push(counts.episode_id.clone());
            store
                .commit(scope, memstore::RECURRENCE_SOURCE, &[counts], &[])
                .await
                .unwrap();
        }
    }
    let of = |org: &str| ["one", "two"].map(|round| format!("xqsession{org}{round}"));
    for t in of("acme").iter().chain(&of("globex")).chain(&ids) {
        assert!(!in_files(t).is_empty(), "{t} never stored");
    }

    // Acme's are retired once, every version, and a purge deletes them for good.
    let retire = memstore::advice_recur::retire;
    assert_eq!(retire(&store, &acme).await.unwrap(), 2);
    assert_eq!(retire(&store, &acme).await.unwrap(), 0);
    let purged = store.purge_retracted_in(&acme.namespace()).await.unwrap();
    assert_eq!(purged.episodes, 2);
    // Globex's go with a person forgotten there who wrote nothing.
    store
        .forget_in(&globex.namespace(), "carol@globex.com")
        .await
        .unwrap();
    for t in of("acme").iter().chain(&of("globex")) {
        assert_eq!(in_files(t), Vec::<PathBuf>::new(), "{t}");
    }
    for id in &ids {
        let rows: Vec<PathBuf> = in_files(id)
            .into_iter()
            .filter(|f| f.to_string_lossy().contains("/episodes/"))
            .collect();
        assert_eq!(rows, Vec::<PathBuf>::new(), "episode {id}");
    }
    for t in ["xqkeptacme", "xqkeptglobex"] {
        assert!(!in_files(t).is_empty(), "{t} went with the counts");
    }
}

/// The nightly window's scheduled purge takes every version of a person's profile (`memstore::profile`) that names
/// a note it purges. Carol's profile in acme (which folds profiles and asked for the purge) is folded from six notes
/// of hers, one of them 100 days old. Then her oldest ages out (acme keeps notes 30 days) and her source deletes
/// another: what she is handed and reads at once holds neither, the profile is folded again without them and its
/// versions that held them are hidden. Past the grace, the window's first try at the purge stops right after it
/// deleted the bodies, before the rows (as a server killed there would): only a version's body said what it names.
/// The next night's purge still deletes both notes and every version naming them from every file of the warehouse
/// and the index; her other notes and the profile now standing stay. So too a record the retired notes dream
/// (`memstore::notes_dream`) wrote of her oldest note: it names the note, so it goes with it.
#[tokio::test(flavor = "multi_thread")]
async fn the_nightly_window_purges_the_profile_versions_naming_what_it_purges() {
    if !crate::own_process(
        "retention::the_nightly_window_purges_the_profile_versions_naming_what_it_purges",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let warehouse = dir.path().join("warehouse");
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&warehouse).unwrap();
    let model = crate::isolation::profile_model(String::new(), Default::default()).await;
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_INDEX_URI", &index_dir);
        // The window held open, a pass every second; what is purged must have been hidden for 8 seconds first.
        std::env::set_var("AMPUP_MEMORY_MAINTAIN_WINDOW", "always");
        std::env::set_var("AMPUP_MEMORY_MAINTAIN_SECS", "1");
        std::env::set_var("AMPUP_MEMORY_TEST", "maintain_pace_secs=0");
        std::env::set_var("AMPUP_MEMORY_PURGE_GRACE", "8s");
        // Profiles are swept every second; folds ask the stand-in model.
        std::env::set_var("AMPUP_MEMORY_SESSION_SWEEP_SECS", "1");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &model);
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_KEEP", "off");
        // The notes that bear on a session's task are picked by their words, never by a decisions model the
        // machine's keys would reach.
        std::env::set_var("AMPUP_MEMORY_DECIDE", "off");
    }
    let roots = [warehouse.as_path(), index_dir.as_path()];
    let in_files =
        |tag: &str| -> Vec<PathBuf> { roots.iter().flat_map(|r| files_with(r, tag)).collect() };
    let issuer = start_idp().await;
    let catalog = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let token_auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let (listener, port) = bound();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog.clone()),
            token_auth: Some(token_auth),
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
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "invite", "org": "acme", "members": [{"user": "carol@acme.com"}]}),
        json!({"op": "set_settings", "org": "acme", "settings": {"purge": true}}),
    ] {
        admin(s, change).await;
    }
    let [alice, carol] = ["alice@acme.com", "carol@acme.com"].map(|u| id_token(&issuer, u));
    let acme = Scope::org("acme").unwrap();
    store.ensure_scope(&acme).await.unwrap();
    // Her oldest note, from 100 days ago (written as her `remember_memory` would be, but dated then).
    let mut aged = Episode::sourced(
        "mcp:remember_memory:carol@acme.com:notes",
        b"xprofagednote preference: indent with tabs",
        &["user:carol@acme.com"],
    );
    aged.occurred_at = chrono::Utc::now().timestamp_micros() - 100 * DAY;
    let aged_id = aged.episode_id.clone();
    store
        .commit(&acme, "carol@acme.com", &[aged], &[])
        .await
        .unwrap();
    let tool = |name: &str, args: Value| {
        let (bearer, name) = (carol.clone(), name.to_string());
        async move {
            let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                              "params": {"name": name, "arguments": args}});
            let (_, raw) = post(&format!("{s}/mcp?org=acme"), &bearer, &call).await;
            let v: Value = serde_json::from_str(&raw).unwrap();
            v["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        }
    };
    let mut deleted = String::new();
    for t in [
        "xprofdeletednote",
        "xprofkeepzero",
        "xprofkeepone",
        "xprofkeeptwo",
        "xprofkeepthree",
    ] {
        let said = tool(
            "remember_memory",
            json!({"source": "notes", "body": format!("{t} preference: indent with spaces")}),
        )
        .await;
        assert!(said.contains("visible to user:carol@acme.com"), "{said}");
        if t == "xprofdeletednote" {
            deleted = said
                .split("episode ")
                .nth(1)
                .unwrap()
                .split(',')
                .next()
                .unwrap()
                .to_string();
        }
    }
    // Her profile, folded from all six: turned on once they are written, since her 100-day-old note makes it due at
    // the server's next sweep, and one in the middle of her writes would fold only some (the rest, fewer than five,
    // wait a day).
    admin(
        s,
        json!({"op": "set_settings", "org": "acme", "settings": {"profile": true}}),
    )
    .await;
    let doc = memstore::profile::document("carol@acme.com");
    let carol_reads = memstore::Principal::new("carol@acme.com", &[]);
    let profile = || async {
        store
            .pin(&acme, memstore::MAIN)
            .await
            .unwrap()
            .document(&store, &carol_reads, &doc, None)
            .await
            .unwrap()
            .map(|(id, _, body)| (id, String::from_utf8(body).unwrap()))
    };
    let t = Instant::now();
    let (first, _) = loop {
        if let Some((id, body)) = profile().await
            && body.contains("xprofagednote")
            && body.contains("xprofdeletednote")
            && body.contains("xprofkeepthree")
        {
            break (id, body);
        }
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "her profile was never folded: {:?}",
            profile().await
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    // A record her notes dream wrote while it ran (the dream is retired: a store may still hold its records), naming
    // her oldest note: the purge that takes the note takes it too.
    let (_, dreamed) = crate::isolation::legacy_notes_dream_record(
        &store,
        &acme,
        "carol@acme.com",
        &aged_id,
        "xprofdreamsaid we indent with spaces now",
    )
    .await;

    // Her oldest note ages out, and her source deletes another.
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "retention", "org": "acme", "rules": ["mcp:remember_memory:=30d"]}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    store
        .retract_episodes(&acme, "connector", &AclTarget::Episode(deleted.clone()))
        .await
        .unwrap();
    // What she is handed holds neither once the server reads past them (its snapshot is up to a second old): by a
    // start with what she asked, and by the first ask of a session whose start had nothing asked. The profile is
    // folded again without them.
    let task = "how should I indent this file, with spaces?";
    let t = Instant::now();
    loop {
        let handed = tool("start_session", json!({"harness": "test", "context": task})).await;
        let started = tool("start_session", json!({"harness": "test"})).await;
        let sid = serde_json::from_str::<Value>(&started).unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        let asked = tool("get_advice", json!({"session_id": sid, "question": task})).await;
        assert!(asked.contains("xprofkeepzero"), "{asked}");
        let handed = format!("{handed}\n{asked}");
        assert!(handed.contains("xprofkeepzero"), "{handed}");
        if !handed.contains("xprofagednote") && !handed.contains("xprofdeletednote") {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(10), "{handed}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let t = Instant::now();
    loop {
        let now = profile().await;
        // An empty read is a version's body caught mid-write (hiding the older versions writes theirs again, in place
        // on a local disk): not one yet.
        if let Some((id, body)) = &now
            && !body.is_empty()
            && !body.contains("xprofagednote")
            && !body.contains("xprofdeletednote")
        {
            assert!(id != &first && body.contains("xprofkeepzero"), "{body}");
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "her profile was never folded again: {now:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // Past the grace, the window's purge deletes both notes' and those versions' bodies and the indexes, and its
    // first try stops there, before the rows go.
    // SAFETY: this test runs in a process of its own (`own_process`); the server reads it only there.
    unsafe {
        std::env::set_var(
            "AMPUP_MEMORY_TEST",
            "maintain_pace_secs=0;stop_before_rewrite=episodes",
        )
    };
    for t in ["xprofagednote", "xprofdeletednote"] {
        assert!(!in_files(t).is_empty(), "{t} is stored until the purge");
    }
    crate::put_long_ago(dir.path());
    let t = Instant::now();
    while ["xprofagednote", "xprofdeletednote"]
        .iter()
        .any(|t| !in_files(t).is_empty())
    {
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "the window never purged them: {:?}",
            [in_files("xprofagednote"), in_files("xprofdeletednote")]
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let episode_files = |id: &str| -> Vec<PathBuf> {
        files_with(&warehouse, id)
            .into_iter()
            .filter(|f| f.to_string_lossy().contains("/episodes/"))
            .collect()
    };
    assert!(
        !episode_files(&first).is_empty(),
        "the stopped purge left the rows of the version naming them"
    );
    // SAFETY: as above.
    unsafe { std::env::set_var("AMPUP_MEMORY_TEST", "maintain_pace_secs=0") };

    // The next night's purge finishes: once acme's audit says it went, both notes and every version naming them are
    // in no file.
    let t = Instant::now();
    loop {
        let (status, body) = admin_as(s, &alice, json!({"op": "audit", "org": "acme"})).await;
        assert_eq!(status, 200, "{body}");
        let row = r#"scheduled purge (deleted at the source or past retention for over 8s): {\"episodes\":"#;
        let purged: usize = body
            .split(row)
            .skip(1)
            .map(|rest| {
                rest.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse::<usize>()
                    .unwrap()
            })
            .sum();
        if purged >= 2 {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "{purged} episodes purged in acme's audit: {body}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    for t in ["xprofagednote", "xprofdeletednote"] {
        assert_eq!(in_files(t), Vec::<PathBuf>::new(), "{t}");
    }
    assert_eq!(
        episode_files(&first),
        Vec::<PathBuf>::new(),
        "the version naming them"
    );
    assert_eq!(
        episode_files(&dreamed),
        Vec::<PathBuf>::new(),
        "the notes dream's record naming the aged note"
    );
    // Every version of hers still stored, and every record of her notes dream, has its body and cites neither note.
    store.invalidate(&acme.namespace(), memstore::EPISODES);
    let source = memstore::profile::source("carol@acme.com");
    let dream_source = memstore::notes_dream::source("carol@acme.com");
    let versions: Vec<String> = store
        .rows(&acme.namespace(), memstore::EPISODES)
        .await
        .unwrap()
        .rows
        .iter()
        .flat_map(|b| {
            memstore::strings(b, "episode_id")
                .into_iter()
                .zip(memstore::strings(b, "source"))
        })
        .filter(|(_, s)| *s == source || *s == dream_source)
        .map(|(id, _)| id)
        .collect();
    let bodies = store.episode_bodies(&acme, versions.clone()).await.unwrap();
    for v in &versions {
        let body = String::from_utf8_lossy(
            bodies
                .get(v)
                .unwrap_or_else(|| panic!("version {v} is stored without its body")),
        );
        assert!(
            !body.contains(&aged_id) && !body.contains(&deleted),
            "version {v} names a purged note: {body}"
        );
    }
    for t in ["xprofkeepzero", "xprofkeepthree"] {
        assert!(!in_files(t).is_empty(), "{t} went with the purge");
    }
    let (_, body) = profile().await.expect("the profile now standing");
    assert!(
        body.contains("xprofkeepzero") && !body.contains("xprofagednote"),
        "{body}"
    );
}

/// The log's listing is carried from one read to the next as the log grows (only the entries an append changed are
/// picked again): an entry citing an episode deleted since is gone from the next read all the same, by the listing and
/// by a read of that one entry, and stays gone as the log grows after.
#[tokio::test(flavor = "multi_thread")]
async fn a_logged_answer_citing_a_deleted_episode_leaves_the_carried_listing() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store = Store::new(catalog);
    let acme = Scope::org("xqpicks").unwrap();
    store.ensure_scope(&acme).await.unwrap();
    let carol = memstore::Principal::new("carol@acme.com", &[]);
    let cited = Episode::new(
        "note:xqpicks",
        b"xqpicks the launch slipped a week",
        &["user:carol@acme.com"],
    );
    let fact = Fact::new("project:xqpicks", "launch", "slipped").from_episodes(&[&cited]);
    let fact_id = fact.fact_id.to_string();
    store
        .commit(&acme, "test", std::slice::from_ref(&cited), &[fact])
        .await
        .unwrap();
    let log = |q: &str, cites: Vec<String>| {
        let (store, acme, carol) = (store.clone(), acme.clone(), carol.clone());
        let q = q.to_string();
        async move {
            memstore::qa_log::log(
                &store,
                &acme,
                &carol,
                &json!({"question": q, "cited": cites}),
            )
            .await
            .unwrap()
        }
    };
    let ids = |l: &[std::sync::Arc<memstore::qa_log::Logged>]| -> Vec<String> {
        l.iter().map(|l| l.answer_id.clone()).collect()
    };
    let deleted = log("xqpicks when is the launch?", vec![fact_id]).await;
    let kept = log("xqpicks who owns the launch?", vec![]).await;
    let listed = memstore::qa_log::list(&store, &acme, None).await.unwrap();
    assert!(ids(&listed).contains(&deleted) && ids(&listed).contains(&kept));
    // A read after an append, carried from the one before.
    let later = log("xqpicks what changed this week?", vec![]).await;
    let listed = memstore::qa_log::list(&store, &acme, None).await.unwrap();
    assert!(
        [&deleted, &kept, &later]
            .iter()
            .all(|i| ids(&listed).contains(i)),
        "{:?}",
        ids(&listed)
    );
    let one = memstore::qa_log::list_ids(&store, &acme, &[deleted.as_str()])
        .await
        .unwrap();
    assert_eq!(ids(&one), vec![deleted.clone()]);
    // Index a second version of the answer before the deletion. The new rating
    // must be picked, and a lookup must not return a row twice for duplicate IDs.
    memstore::qa_log::log(
        &store,
        &acme,
        &carol,
        &json!({"answer_id": deleted, "rating": "helpful"}),
    )
    .await
    .unwrap();
    let rated = memstore::qa_log::list_ids(&store, &acme, &[&deleted, &deleted, "missing"])
        .await
        .unwrap();
    assert_eq!(ids(&rated), vec![deleted.clone()]);
    assert_eq!(rated[0].rating.as_deref(), Some("helpful"));
    // Its episode deleted: neither read lists it, nor does one after the log grows again.
    store
        .retract_episodes(
            &acme,
            "connector",
            &AclTarget::Episode(cited.episode_id.clone()),
        )
        .await
        .unwrap();
    let listed = memstore::qa_log::list(&store, &acme, None).await.unwrap();
    assert!(
        !ids(&listed).contains(&deleted) && ids(&listed).contains(&kept),
        "{:?}",
        ids(&listed)
    );
    let one = memstore::qa_log::list_ids(&store, &acme, &[deleted.as_str()])
        .await
        .unwrap();
    assert!(one.is_empty(), "{:?}", ids(&one));
    let last = log("xqpicks anything else?", vec![]).await;
    // Check the indexed read first, without relying on a full listing to evict anything.
    let selected = memstore::qa_log::list_ids(&store, &acme, &[&kept, &deleted, &last])
        .await
        .unwrap();
    assert_eq!(ids(&selected), vec![last.clone(), kept.clone()]);
    let listed = memstore::qa_log::list(&store, &acme, None).await.unwrap();
    assert!(
        !ids(&listed).contains(&deleted) && ids(&listed).contains(&last),
        "{:?}",
        ids(&listed)
    );
}

/// A newer version superseding an episode is no loss to main's memory (its readers read the newer version), so the
/// log's listing is carried into that state rather than made again; but an answer citing only the old version is no
/// longer read. The listing carried must leave it out just as one made from the start does (a store of its own on the
/// same catalog, whose batches are its own, makes its listing from the start; it is listed after the store under test,
/// which then makes its next listing from the start too), and list what was added since.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_citing_a_superseded_version_leaves_the_carried_listing() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    let acme = Scope::org("xqsuper").unwrap();
    store.ensure_scope(&acme).await.unwrap();
    let carol = memstore::Principal::new("carol@acme.com", &[]);
    let acl = ["user:carol@acme.com"];
    let old = Episode::new("doc:xqsuper", b"xqsuper the launch is in May", &acl);
    let fact = Fact::new("project:xqsuper", "launch", "May").from_episodes(&[&old]);
    let fact_id = fact.fact_id.to_string();
    store
        .commit(&acme, "test", std::slice::from_ref(&old), &[fact])
        .await
        .unwrap();
    let log = |q: &str, cites: Vec<String>| {
        let (store, acme, carol) = (store.clone(), acme.clone(), carol.clone());
        let q = q.to_string();
        async move {
            memstore::qa_log::log(
                &store,
                &acme,
                &carol,
                &json!({"question": q, "cited": cites}),
            )
            .await
            .unwrap()
        }
    };
    let ids = |l: Vec<std::sync::Arc<memstore::qa_log::Logged>>| -> Vec<String> {
        let mut v: Vec<String> = l.iter().map(|l| l.answer_id.clone()).collect();
        v.sort();
        v
    };
    let listed = |s: Store| {
        let acme = acme.clone();
        async move { ids(memstore::qa_log::list(&s, &acme, None).await.unwrap()) }
    };
    let fresh = || listed(Store::new(catalog.clone()));
    let cited = log("xqsuper when is the launch?", vec![fact_id]).await;
    let kept = log("xqsuper who owns the launch?", vec![]).await;
    // A state that only added memory (an unrelated note, past the state's refresh): carried, and the same as fresh.
    listed(store.clone()).await;
    store
        .commit(
            &acme,
            "test",
            &[Episode::new("note:xqsuper", b"xqsuper unrelated", &acl)],
            &[],
        )
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    let added = log("xqsuper anything new?", vec![]).await;
    let now = listed(store.clone()).await;
    assert!(
        [&cited, &kept, &added].iter().all(|i| now.contains(i)),
        "{now:?}"
    );
    assert_eq!(now, fresh().await);
    // A newer version supersedes the one the answer cites: no loss, yet the answer is no longer listed.
    listed(store.clone()).await;
    let newer = Episode::new("doc:xqsuper", b"xqsuper the launch is in June", &acl);
    store
        .commit(&acme, "test", std::slice::from_ref(&newer), &[])
        .await
        .unwrap();
    store
        .supersede(&acme, "test", &[AclTarget::Episode(old.episode_id.clone())])
        .await
        .unwrap();
    let now = listed(store.clone()).await;
    assert!(
        !now.contains(&cited) && now.contains(&kept) && now.contains(&added),
        "the answer citing the superseded version is still listed: {now:?}"
    );
    assert_eq!(now, fresh().await);
}

/// A purge beside an index update another server has under way: the update writes nothing more, and the purge waits
/// for it to stop. Its index then can't be deleted (a directory that can't be written): the caller is told, the audit
/// says the purge is unfinished, the org's team is purged all the same, and searches answer from the tables. Once it
/// can be, the server's index round deletes it, in an org nobody has used on it, and an update builds it again. A purge
/// whose caller hangs up while it waits goes on. An org's delete that left its index never answers that it is done.
#[tokio::test(flavor = "multi_thread")]
async fn an_index_a_purge_could_not_delete_is_deleted_by_the_next_index_round() {
    if !crate::own_process(
        "retention::an_index_a_purge_could_not_delete_is_deleted_by_the_next_index_round",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (warehouse, index_dir) = (dir.path().join("warehouse"), dir.path().join("index"));
    std::fs::create_dir_all(&warehouse).unwrap();
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_INDEX_URI", &index_dir);
        std::env::set_var("AMPUP_MEMORY_CATALOG_REFRESH_SECS", "2");
    }
    let catalog = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let (listener, port) = bound();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog.clone()),
            token_auth: Some(TokenAuth::new(Some(&keys.to_string()), None).unwrap()),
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
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "create_team", "org": "acme", "team": "a1"}),
    ] {
        admin(s, change).await;
    }
    let (acme, a1) = (
        Scope::org("acme").unwrap(),
        Scope::team("acme", "a1").unwrap(),
    );
    let update =
        async |scope: &Scope| crate::offboarding::index(&store, std::slice::from_ref(scope)).await;
    for (scope, gone, stays) in [
        (&acme, "xqorggone", "xqorgstays"),
        (&a1, "xqteamgone", "xqteamstays"),
    ] {
        seed(&store, scope, "slack:C1:1.0", gone, DAY).await;
        seed(&store, scope, "slack:C1:2.0", stays, DAY).await;
        update(scope).await;
        assert!(
            !files_with(&index_dir, gone).is_empty(),
            "{gone} is indexed"
        );
        store
            .retract_episodes(
                scope,
                "connector",
                &AclTarget::Source("slack:C1:1.0".into()),
            )
            .await
            .unwrap();
    }

    let turn = memstore::writer::Turn::acquire(
        &store,
        &format!("index:{acme}"),
        chrono::Utc::now() + chrono::Duration::seconds(60),
    )
    .await
    .unwrap();
    let purge = {
        let s = s.to_string();
        tokio::spawn(async move {
            admin_as(
                &s,
                ADMIN_KEY,
                json!({"op": "purge_retracted", "org": "acme"}),
            )
            .await
        })
    };
    let ns = acme.namespace();
    let t = Instant::now();
    while !memstore::search::dropping::pending(&store, &ns)
        .await
        .unwrap()
    {
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "the purge never began"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    seed(&store, &acme, "slack:C1:3.0", "xqorglate", DAY).await;
    // The update that has the turn.
    let held = turn.store(&store);
    let stopped = async {
        memstore::search::update(&held, &acme).await?;
        memstore::search::passages::update(&held, &acme).await
    };
    stopped
        .await
        .expect_err("an update wrote to an index being deleted");
    assert_eq!(files_with(&index_dir, "xqorglate"), Vec::<PathBuf>::new());
    // The directories `name` of every part of its indexes.
    let each = |name: &str| -> Vec<PathBuf> {
        std::fs::read_dir(index_dir.join(&ns))
            .unwrap()
            .map(|layout| layout.unwrap().path())
            .filter(|layout| layout.is_dir())
            .flat_map(|layout| std::fs::read_dir(layout).unwrap())
            .map(|part| part.unwrap().path().join(name))
            .filter(|dir| dir.is_dir())
            .collect()
    };
    let set_mode = |name: &str, mode: u32| {
        use std::os::unix::fs::PermissionsExt;
        for dir in each(name) {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    };
    set_mode("data", 0o555);
    set_mode("_versions", 0o555);
    turn.finish().await;
    let (status, body) = purge.await.unwrap();
    assert_eq!(
        status, 503,
        "a purge that left its index says it is done, or not what is left: {body}"
    );
    assert!(
        !files_with(&index_dir, "xqorggone").is_empty(),
        "the index was to be left"
    );
    assert_eq!(files_with(&warehouse, "xqorggone"), Vec::<PathBuf>::new());
    for root in [&warehouse, &index_dir] {
        assert_eq!(
            files_with(root, "xqteamgone"),
            Vec::<PathBuf>::new(),
            "the team wasn't purged"
        );
    }
    let audit = admin(s, json!({"op": "audit", "org": "acme"}))
        .await
        .to_string();
    assert!(
        audit.contains("purge retracted memory: unfinished"),
        "{audit}"
    );
    // Half deleted: its versions are there and name data files that aren't.
    for data in each("data") {
        std::fs::rename(&data, data.with_file_name("moved")).unwrap();
    }
    // What is left of it is read by no search: the facts and the messages are, from their tables.
    let who = memstore::Principal::new("bob@acme.com", &["all"]);
    let found = async |q: &str| {
        memstore::search::search(&store, &acme, memstore::MAIN, &who, q, 10, None)
            .await
            .unwrap()
            .iter()
            .map(|h| h.fact.value.to_string())
            .collect::<Vec<_>>()
    };
    let hits = found("xqorgstays xqorggone owner").await;
    assert!(
        hits.iter().any(|v| v.contains("xqorgstays"))
            && !hits.iter().any(|v| v.contains("xqorggone")),
        "{hits:?}"
    );
    let pin = store.pin(&acme, memstore::MAIN).await.unwrap();
    let passages = memstore::search::passages::search(
        &store,
        &acme,
        pin.vis(),
        None,
        &who,
        Some("xqorgstays xqorggone"),
        &[],
        &Default::default(),
        10,
        memstore::search::Rank::plain(),
    )
    .await
    .unwrap();
    assert!(
        passages
            .iter()
            .any(|p| p.passage.text.contains("xqorgstays"))
            && !passages
                .iter()
                .any(|p| p.passage.text.contains("xqorggone")),
        "{} passages",
        passages.len()
    );

    set_mode("moved", 0o755);
    set_mode("_versions", 0o755);
    let t = Instant::now();
    while !files_with(&index_dir, "xqorggone").is_empty()
        || memstore::search::dropping::pending(&store, &ns)
            .await
            .unwrap()
    {
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "no index round finished the delete: {:?}",
            files_with(&index_dir, "xqorggone")
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    update(&acme).await;
    assert!(!files_with(&index_dir, "xqorgstays").is_empty());
    let hits = found("xqorgstays xqorggone owner").await;
    assert!(hits.iter().any(|v| v.contains("xqorgstays")), "{hits:?}");
    for root in [&warehouse, &index_dir] {
        assert_eq!(files_with(root, "xqorggone"), Vec::<PathBuf>::new());
    }

    // The caller hangs up while the purge waits for an update: it goes on without them.
    store
        .retract_episodes(
            &acme,
            "connector",
            &AclTarget::Source("slack:C1:3.0".into()),
        )
        .await
        .unwrap();
    assert!(!files_with(&index_dir, "xqorglate").is_empty());
    let turn = memstore::writer::Turn::acquire(
        &store,
        &format!("index:{acme}"),
        chrono::Utc::now() + chrono::Duration::seconds(60),
    )
    .await
    .unwrap();
    let gone = tokio::time::timeout(
        Duration::from_secs(3),
        admin_as(
            s,
            ADMIN_KEY,
            json!({"op": "purge_retracted", "org": "acme"}),
        ),
    )
    .await;
    assert!(gone.is_err(), "the purge was to be waiting: {gone:?}");
    turn.finish().await;
    let t = Instant::now();
    while [&warehouse, &index_dir]
        .iter()
        .any(|root| !files_with(root, "xqorglate").is_empty())
    {
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "a purge stopped where its caller hung up"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    // An org's delete that left its index says so each time it is asked for, until the index is gone.
    while memstore::search::dropping::pending(&store, &ns)
        .await
        .unwrap()
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    update(&acme).await;
    set_mode("data", 0o555);
    let delete = json!({"op": "delete_org", "org": "acme", "confirm": "acme"});
    for _ in 0..2 {
        let (status, body) = admin_as(s, ADMIN_KEY, delete.clone()).await;
        assert_eq!(
            status, 503,
            "an org's delete that left its index says it is done: {body}"
        );
        assert!(!files_with(&index_dir, "xqorgstays").is_empty());
    }
    set_mode("data", 0o755);
    let (status, body) = admin_as(s, ADMIN_KEY, delete).await;
    assert_eq!(status, 200, "{body}");
    for root in [&warehouse, &index_dir] {
        assert_eq!(files_with(root, "xqorgstays"), Vec::<PathBuf>::new());
    }
}

/// Rows of a purged note put back in the indexes under its old data files: the next update deletes them from disk, with
/// nothing else to do, and leaves the other notes' rows.
#[tokio::test(flavor = "multi_thread")]
async fn an_index_update_deletes_rows_of_files_the_table_does_not_have() {
    if !crate::own_process(
        "retention::an_index_update_deletes_rows_of_files_the_table_does_not_have",
    ) {
        return;
    }
    // SAFETY: this test runs alone in its process (`own_process`).
    unsafe {
        std::env::set_var("AMPUP_MEMORY_PASSAGE_DEDUPE", "on");
        std::env::set_var("AMPUP_MEMORY_TEST", "index_keep_versions_secs=0");
    }
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    let scope = Scope::Team("t".into());
    let index = dir.path().join("index");
    let update = async || {
        memstore::search::update(&store, &scope).await.unwrap();
        memstore::search::passages::update(&store, &scope)
            .await
            .unwrap();
    };
    let part = |name: &str| {
        let ns = index.join(scope.namespace());
        let dirs = std::fs::read_dir(ns).unwrap().flatten();
        let uri = dirs.map(|d| d.path().join(name)).find(|p| p.exists());
        uri.unwrap_or_else(|| panic!("no {name}"))
            .display()
            .to_string()
    };
    seed(&store, &scope, "wiki:kept", "zqkept", 0).await;
    seed(&store, &scope, "wiki:gone", "zqgone", 0).await;
    update().await;

    // The note's rows, to put back once it is purged.
    let mut late = vec![];
    for (name, tagged) in [
        ("open.lance", "`value` = 'zqgone'"),
        ("passages.lance", "`text` LIKE 'zqgone%'"),
        ("texts.lance", "`text` LIKE 'zqgone%'"),
        ("occurrences.lance", "`source` = 'wiki:gone'"),
    ] {
        let ds = lance::Dataset::open(&part(name)).await.unwrap();
        let mut scan = ds.scan();
        scan.filter(tagged).unwrap();
        let rows = scan.try_into_batch().await.unwrap();
        assert_eq!(rows.num_rows(), 1, "{name}");
        late.push((name, rows));
    }

    let source = AclTarget::Source("wiki:gone".into());
    store
        .retract_episodes(&scope, "connector", &source)
        .await
        .unwrap();
    let ns = scope.namespace();
    assert_eq!(store.purge_retracted_in(&ns).await.unwrap().episodes, 1);
    update().await;
    assert_eq!(files_with(&index, "zqgone"), Vec::<PathBuf>::new());

    for (name, rows) in late {
        let schema = rows.schema();
        let rows = arrow_array::RecordBatchIterator::new([Ok(rows)], schema);
        let mut ds = lance::Dataset::open(&part(name)).await.unwrap();
        ds.append(rows, None).await.unwrap();
    }
    assert!(files_with(&index, "zqgone").len() >= 3);
    update().await;
    assert_eq!(files_with(&index, "zqgone"), Vec::<PathBuf>::new());

    let who = Principal::new("alice", &["all"]);
    let hits = memstore::search::search(&store, &scope, memstore::MAIN, &who, "zqkept", 5, None)
        .await
        .unwrap();
    assert!(hits.iter().any(|h| h.fact.value == "zqkept"));
}
