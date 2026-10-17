//! What a connector ingests for a whole org is read by the org, end to end: a real `memstore serve` over HTTP on
//! a local catalog, every caller selecting an org (`MEMSTORE_DIRECTORY=required`), two orgs (`acme`, `globex`).
//!
//! The rule (README, `/ingest`): a record shared with the whole org names `group:<org>.all`. Everyone the
//! directory admits to the org's memory holds it there: its members (people, a team's members too) and its own
//! reader and writer keys (a team's key in its team's memory). Nobody else does: another org's key or member,
//! and no reader of acme holds `group:globex.all`, a narrower group nobody was given, or a source's own group that
//! happens to share the org's name (`group:acme`). An ingest key still reads nothing.

use std::time::{Duration, Instant};

use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{Episode, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

use crate::ingest_keys::{CLIENT_ID, batch, id_token, post, start_idp};

const ADMIN_KEY: &str = "msk_platform_admin_for_org_wide_reads";

#[tokio::test(flavor = "multi_thread")]
async fn a_record_ingested_for_the_whole_org_is_read_by_the_org_and_no_one_else() {
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    Store::new(catalog.clone())
        .ensure_scope(&Scope::Org)
        .await
        .unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog.clone()),
            token_auth: Some(auth),
            directory_only: true,
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let up = Instant::now();
    while reqwest::get(&s).await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}, {"user": "carol@acme.com"}]}),
        json!({"op": "create_team", "org": "acme", "team": "a1"}),
        json!({"op": "add_to_team", "org": "acme", "team": "a1", "users": ["carol@acme.com"]}),
        json!({"op": "create_org", "org": "globex", "admin": "gary@globex.com"}),
    ] {
        let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    let key = async |org: &str, name: &str, team: Option<&str>, role: &str| {
        let k = format!("msk_{}{name}", uuid::Uuid::new_v4().simple());
        let change = json!({"op": "create_key", "org": org, "name": name, "team": team, "role": role, "key": k});
        let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {body}");
        k
    };
    let a_ingest = key("acme", "feed", None, "ingest").await;
    let a_reader = key("acme", "dash", None, "reader").await;
    let a_writer = key("acme", "agent", None, "writer").await;
    let a1_reader = key("acme", "a1dash", Some("a1"), "reader").await;
    let g_ingest = key("globex", "feed", None, "ingest").await;
    let g_reader = key("globex", "dash", None, "reader").await;
    let (bob, carol, gary) = (
        id_token(&issuer, "bob@acme.com"),
        id_token(&issuer, "carol@acme.com"),
        id_token(&issuer, "gary@globex.com"),
    );

    // acme's connector ingests a record for the whole org; one for a group nobody was given; one a source shared
    // with its own group that is named like the org; and one that names globex's org-wide group inside acme's
    // memory. The operator ingests one for all of acme into team a1's memory, and globex's connector one for all
    // of globex.
    let records = [
        ("acme-wide record xorgwide", "group:acme.all"),
        ("board-only record xboardonly", "group:acme-board"),
        ("source group record xsourcegroup", "group:acme"),
        ("globex-marked record xglobexmark", "group:globex.all"),
    ];
    for (text, acl) in records {
        let (status, v) = post(
            &format!("{s}/ingest"),
            &a_ingest,
            &[],
            &batch("doc:acme:kb", text, &[acl]),
        )
        .await;
        assert_eq!(status, 200, "{text}: {v}");
    }
    let (team_wide, globex_wide) = ("a1 record xteamwide", "globex-wide record xglobexwide");
    for (bearer, sel, text, acl) in [
        (
            ADMIN_KEY,
            vec![("x-memstore-org", "acme"), ("x-memstore-team", "a1")],
            team_wide,
            "group:acme.all",
        ),
        (g_ingest.as_str(), vec![], globex_wide, "group:globex.all"),
    ] {
        let (status, v) = post(
            &format!("{s}/ingest"),
            bearer,
            &sel,
            &batch("doc:acme:kb", text, &[acl]),
        )
        .await;
        assert_eq!(status, 200, "{text}: {v}");
    }
    let id = |text: &str| Episode::sourced("doc:acme:kb", text.as_bytes(), &[]).episode_id;
    let read = async |bearer: &str, query: &str, text: &str| -> (u16, Value) {
        post(
            &format!("{s}/episode{query}"),
            bearer,
            &[],
            &json!({"calls": [[id(text)]]}),
        )
        .await
    };
    let shows =
        |v: &Value, text: &str| v.to_string().contains(text.split(' ').next_back().unwrap());

    // The org reads its org-wide record: its reader key, its agent's writer key, a member and a team's member;
    // team a1's key reads the one in a1's memory; globex's key reads globex's. A fresh commit reaches readers
    // within moments, so wait for each first read.
    let org_wide = records[0].0;
    for (who, bearer, query, text) in [
        ("acme's reader key", a_reader.as_str(), "", org_wide),
        ("acme's writer key", a_writer.as_str(), "", org_wide),
        ("bob, an acme member", bob.as_str(), "?org=acme", org_wide),
        (
            "carol, an a1 member, in acme",
            carol.as_str(),
            "?org=acme",
            org_wide,
        ),
        ("a1's key", a1_reader.as_str(), "", team_wide),
        (
            "carol in a1",
            carol.as_str(),
            "?org=acme&team=a1",
            team_wide,
        ),
        ("globex's key", g_reader.as_str(), "", globex_wide),
    ] {
        let t = Instant::now();
        loop {
            let (status, v) = read(bearer, query, text).await;
            assert_eq!(status, 200, "{who}: {v}");
            if shows(&v, text) {
                break;
            }
            assert!(
                t.elapsed() < Duration::from_secs(30),
                "{who} never read {text}: {v}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    // Nobody in acme holds a group they weren't given, or another org's.
    for (text, _) in &records[1..] {
        for (who, bearer, query) in [
            ("acme's reader key", a_reader.as_str(), ""),
            ("bob, an acme member", bob.as_str(), "?org=acme"),
        ] {
            let (status, v) = read(bearer, query, text).await;
            assert!(status == 200 && !shows(&v, text), "{who} read {text}: {v}");
        }
    }

    // Nobody outside acme reads it, nor acme globex's: each key reads its own org, a key that selects another
    // org is refused, and globex's admin isn't admitted to acme. A team's key doesn't read its org's memory.
    let (status, v) = read(&g_reader, "", org_wide).await;
    assert!(status == 200 && !shows(&v, org_wide), "globex's key: {v}");
    let (status, v) = read(&a_reader, "", globex_wide).await;
    assert!(
        status == 200 && !shows(&v, globex_wide),
        "acme's key read globex's: {v}"
    );
    let (status, v) = read(&g_reader, "?org=acme", org_wide).await;
    assert!(
        status == 403 && !shows(&v, org_wide),
        "globex's key, acme selected: {v}"
    );
    let (status, v) = read(&a1_reader, "", org_wide).await;
    assert!(status == 200 && !shows(&v, org_wide), "a1's key: {v}");
    let (status, v) = read(&a1_reader, "?org=acme", org_wide).await;
    assert!(
        status == 403 && !shows(&v, org_wide),
        "a1's key, its org selected: {v}"
    );
    let (status, v) = read(&gary, "?org=acme", org_wide).await;
    assert!(status == 403 && !shows(&v, org_wide), "gary in acme: {v}");
    let (status, v) = read(&gary, "?org=globex", org_wide).await;
    assert!(status == 200 && !shows(&v, org_wide), "gary in globex: {v}");

    // An ingest key still reads nothing, its own org's records included.
    let (status, v) = read(&a_ingest, "", org_wide).await;
    assert!(
        status == 403 && !shows(&v, org_wide),
        "acme's ingest key: {v}"
    );
}
