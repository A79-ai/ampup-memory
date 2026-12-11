//! `classic_ranking`, end to end: a real `memstore serve` over HTTP on a local catalog holds org `acme` with
//! teams `classic` and `plain`, each with the same facts. Two of them say the same thing about one account, one
//! from an older note and one from a newer note; a third comes from the older note too.
//!
//! - Unset, both teams rank the same way: the near-duplicates fold into one hit, which brings the third fact as a
//!   group, and the newer note doesn't move it ahead as of any date.
//! - Set on `classic`, that team ranks as before the current ranking: no groups, every fact its own hit, scored by reciprocal
//!   rank (k = 60) over the keyword and meaning lists, each scaled by recency as of the search's date. As of a
//!   month after the newer note it leads both lists; as of now both notes are past four months old, equally
//!   scaled, and the older fact leads on the tie.
//! - `plain`, in the same org, ranks as it did all along.
//! - Set off again, `classic` ranks as it did before it was set.
//!
//! `graph_ranking`, the same way: teams `graph` and `plain` hold one pull request, what links to it, other pull
//! requests of its repository, and a topic whose only link to it comes from a note the reader may not read.
//!
//! - Unset (on by default), searching the pull request's link finds its facts first (distance 0), then the facts of
//!   what links to it or from it (distance 1: the topic that discusses it, its author), then the rest, other pull
//!   requests among them. A link the reader may not read brings nothing in. Both teams rank the same way.
//! - Set off on `plain`, no hit there carries a distance, and the pull request still comes first, as without the
//!   graph. `graph` ranks as it did.
//! - Set on again, `plain` ranks as `graph` does.

use std::time::{Duration, Instant};

use memstore::auth::{self, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{Episode, Fact, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const ADMIN_KEY: &str = "msk_platform_admin_for_classic_ranking";
const QUERY: &str = "zephyr renewal blocked by procurement review";
const DAY: i64 = 86_400_000_000;
/// The older and the newer of the two facts that say the same thing. Their ids order the older first, so a
/// tie between them goes to it, and only recency puts the newer one ahead.
const OLDER: &str = "a-zephyr-renewal-older";
const NEWER: &str = "b-zephyr-renewal-newer";
/// From the older note too, about the same account.
const OWNER: &str = "c-zephyr-owner";

static CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap()
});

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

/// `/admin` as the operator; must succeed.
async fn admin(s: &str, req: Value) {
    let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &req).await;
    assert_eq!(status, 200, "{req}: {body}");
}

/// The same facts in `scope`, as of `now`: the account's renewal status from an older and a newer note, its
/// owner from the older note, and another account's facts, all older than four months but the newer note's.
async fn seed(store: &Store, scope: &Scope, now: i64) {
    store.ensure_scope(scope).await.unwrap();
    let older = Episode::new(
        "note:zephyr-q1",
        b"zephyr renewal blocked by procurement review, owner priya",
        &["*"],
    );
    let newer = Episode::new(
        "note:zephyr-q2",
        b"zephyr renewal still blocked by procurement review",
        &["*"],
    );
    let other = Episode::new("note:orbit", b"orbit owner dana, stage negotiation", &["*"]);
    let fact = |id: &str, entity: &str, predicate: &str, value: &str, ep: &Episode, age: i64| {
        let mut f = Fact::new(entity, predicate, value).from_episodes(&[ep]);
        f.fact_id = id.into();
        f.valid_from = now - age * DAY;
        f
    };
    let facts = [
        fact(
            OLDER,
            "account:zephyr",
            "renewal_status",
            "blocked by procurement review",
            &older,
            300,
        ),
        fact(
            NEWER,
            "account:zephyr",
            "renewal_status",
            "blocked by procurement review",
            &newer,
            150,
        ),
        fact(OWNER, "account:zephyr", "owner", "priya", &older, 300),
        fact(
            "d-orbit-owner",
            "account:orbit",
            "owner",
            "dana",
            &other,
            400,
        ),
        fact(
            "e-orbit-stage",
            "account:orbit",
            "stage",
            "negotiation",
            &other,
            400,
        ),
    ];
    store
        .commit(scope, "test", &[older, newer, other], &facts)
        .await
        .unwrap();
    memstore::search::update(store, scope).await.unwrap();
}

/// What `/search` answers `key` for the query, valid at `at` (now when None).
async fn search(s: &str, key: &str, at: Option<i64>) -> Vec<Value> {
    let row = match at {
        Some(t) => json!([0, QUERY, 10, t]),
        None => json!([0, QUERY, 10]),
    };
    let (status, body) = post(&format!("{s}/search"), key, &json!({"data": [row]})).await;
    assert_eq!(status, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    v["data"][0][1].as_array().unwrap().clone()
}

/// A ranking as ids: each hit's fact, then the facts its group brought.
fn ranking(hits: &[Value]) -> Vec<(String, Vec<String>)> {
    hits.iter()
        .map(|h| {
            let group = h["facts"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|f| f["fact_id"].as_str().unwrap().to_string())
                .collect();
            (h["fact_id"].as_str().unwrap().to_string(), group)
        })
        .collect()
}

/// A team's rankings as of a month after the newer note, and as of now.
async fn rankings(s: &str, key: &str, then: i64) -> [Vec<(String, Vec<String>)>; 2] {
    [
        ranking(&search(s, key, Some(then)).await),
        ranking(&search(s, key, None).await),
    ]
}

/// Waits until `check` holds for `key`'s rankings (the server reads the directory up to a few seconds old).
async fn until(
    s: &str,
    key: &str,
    then: i64,
    what: &str,
    check: impl Fn(&[Vec<(String, Vec<String>)>; 2]) -> bool,
) -> [Vec<(String, Vec<String>)>; 2] {
    let t = Instant::now();
    loop {
        let got = rankings(s, key, then).await;
        if check(&got) {
            return got;
        }
        assert!(t.elapsed() < Duration::from_secs(30), "{what}: {got:?}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_team_that_asks_for_classic_ranking_gets_it_and_no_other_team_does() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog),
            index_base: Some(store.index_base().to_string()),
            token_auth: Some(TokenAuth::new(Some(&keys.to_string()), None).unwrap()),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while CLIENT.get(s).send().await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // One org, two teams, a reader key for each.
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "create_team", "org": "acme", "team": "classic"}),
        json!({"op": "create_team", "org": "acme", "team": "plain"}),
    ] {
        admin(s, change).await;
    }
    let key = |team: &str| {
        let k = format!("msk_{}{team}", uuid::Uuid::new_v4().simple());
        let change = json!({"op": "create_key", "org": "acme", "name": format!("ci_{team}"),
                            "team": team, "role": "reader", "key": k});
        (k, change)
    };
    let (classic, c1) = key("classic");
    let (plain, c2) = key("plain");
    for c in [c1, c2] {
        admin(s, c).await;
    }
    let now = memstore::now_micros();
    for team in ["classic", "plain"] {
        seed(&store, &Scope::team("acme", team).unwrap(), now).await;
    }
    // A month after the newer note: it is a month old, the older one past four months.
    let then = now - 120 * DAY;

    // Unset: the near-duplicates are one hit, which brings the owner from its note, first as of either date.
    let default = |r: &[Vec<(String, Vec<String>)>; 2]| {
        r.iter().all(|r| {
            r.first()
                == Some(&(
                    OLDER.to_string(),
                    vec![NEWER.to_string(), OWNER.to_string()],
                ))
        })
    };
    let before = until(s, &classic, then, "classic, unset", default).await;
    let plain_before = until(s, &plain, then, "plain", default).await;
    assert_eq!(
        before, plain_before,
        "two teams, the same facts, one ranking"
    );

    admin(
        s,
        json!({"op": "set_settings", "org": "acme", "team": "classic",
               "settings": {"classic_ranking": true}}),
    )
    .await;
    let ungrouped = |r: &Vec<(String, Vec<String>)>| r.iter().all(|(_, g)| g.is_empty());
    let got = until(s, &classic, then, "classic, set", |r| {
        r.iter().all(ungrouped) && r[0].len() == 5
    })
    .await;
    let order = |r: &Vec<(String, Vec<String>)>| -> Vec<String> {
        r.iter().take(2).map(|(id, _)| id.clone()).collect()
    };
    // A month after it, the newer note leads both lists; now both are past four months old, and the tie goes
    // to the older fact.
    assert_eq!(order(&got[0]), [NEWER, OLDER], "{got:?}");
    assert_eq!(order(&got[1]), [OLDER, NEWER], "{got:?}");
    // Reciprocal rank: first in both lists, then second in both.
    for (at, first, second) in [(Some(then), NEWER, OLDER), (None, OLDER, NEWER)] {
        let hits = search(s, &classic, at).await;
        let score = |id: &str| {
            hits.iter()
                .find(|h| h["fact_id"] == id)
                .and_then(|h| h["score"].as_f64())
                .unwrap()
        };
        assert!((score(first) - 2.0 / 60.0).abs() < 1e-6, "{hits:?}");
        assert!((score(second) - 2.0 / 61.0).abs() < 1e-6, "{hits:?}");
    }
    // The other team in the org ranks as it did.
    assert_eq!(
        rankings(s, &plain, then).await,
        plain_before,
        "plain moved when classic was set"
    );

    // Set off, classic ranks as it did before it was set.
    admin(
        s,
        json!({"op": "set_settings", "org": "acme", "team": "classic",
               "settings": {"classic_ranking": false}}),
    )
    .await;
    until(s, &classic, then, "classic, set off", |r| *r == before).await;
    assert_eq!(rankings(s, &plain, then).await, plain_before);
}

const PR_LINK: &str = "https://github.com/octo/widgets/pull/42";
const PR: &str = "pr:octo/widgets#42";
const AUTHOR: &str = "person:dana@example.com";
const DISCUSSES: &str = "topic:upload_reviews";
/// Linked to the pull request only by a note `carol` alone may read.
const HIDDEN: &str = "topic:quiet_plan";

/// A pull request and its surroundings in `scope`: its title and author, a topic that discusses it, its author's
/// title, two other pull requests of its repository, and a topic linked to it by a note only carol may read.
async fn seed_graph(store: &Store, scope: &Scope) {
    store.ensure_scope(scope).await.unwrap();
    let pr = Episode::new(
        "github:octo/widgets#42",
        b"pull 42: add attachment upload, by dana",
        &["*"],
    );
    let review = Episode::new(
        "note:upload-review",
        b"reviewers want the upload split in chunks",
        &["*"],
    );
    let people = Episode::new("note:people", b"dana is a staff engineer", &["*"]);
    let others = Episode::new(
        "github:octo/widgets",
        b"pulls 41 and 43 of octo/widgets",
        &["*"],
    );
    let quiet = Episode::new(
        "note:quiet",
        b"the quiet plan is about pull 42",
        &["user:carol@acme.com"],
    );
    let open = Episode::new("note:quiet-open", b"the quiet plan ships in spring", &["*"]);
    let fact = |entity: &str, predicate: &str, value: &str, to: Option<&str>, ep: &Episode| {
        let mut f = Fact::new(entity, predicate, value).from_episodes(&[ep]);
        f.value_ref = to.map(Into::into);
        f
    };
    let facts = [
        fact(PR, "title", "add attachment upload", None, &pr),
        fact(PR, "author", AUTHOR, Some(AUTHOR), &pr),
        fact(DISCUSSES, "discusses", PR, Some(PR), &review),
        fact(
            DISCUSSES,
            "summary",
            "reviewers want it split in chunks",
            None,
            &review,
        ),
        fact(AUTHOR, "title", "staff engineer", None, &people),
        fact(
            "pr:octo/widgets#41",
            "title",
            "attachment preview",
            None,
            &others,
        ),
        fact(
            "pr:octo/widgets#43",
            "title",
            "upload progress bar",
            None,
            &others,
        ),
        fact(HIDDEN, "mentions", PR, Some(PR), &quiet),
        fact(HIDDEN, "ships", "spring", None, &open),
    ];
    store
        .commit(
            scope,
            "test",
            &[pr, review, people, others, quiet, open],
            &facts,
        )
        .await
        .unwrap();
    memstore::search::update(store, scope).await.unwrap();
}

/// Each hit of `/search` for the pull request's link as `key` sees it: its entity, and its distance from the pull
/// request when the hit carries one.
async fn by_graph(s: &str, key: &str) -> Vec<(String, Option<u64>)> {
    let (status, body) = post(
        &format!("{s}/search"),
        key,
        &json!({"data": [[0, PR_LINK, 20]]}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    v["data"][0][1]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h["entity"].as_str().unwrap().to_string(),
                h["graph"]["distance"].as_u64(),
            )
        })
        .collect()
}

/// Waits until `check` holds for what `key` finds (the server reads the directory up to a few seconds old).
async fn until_graph(
    s: &str,
    key: &str,
    what: &str,
    check: impl Fn(&[(String, Option<u64>)]) -> bool,
) -> Vec<(String, Option<u64>)> {
    let t = Instant::now();
    loop {
        let got = by_graph(s, key).await;
        if check(&got) {
            return got;
        }
        assert!(t.elapsed() < Duration::from_secs(30), "{what}: {got:?}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn search_finds_what_links_to_what_it_names_next_unless_a_team_turns_the_graph_off() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog),
            index_base: Some(store.index_base().to_string()),
            token_auth: Some(TokenAuth::new(Some(&keys.to_string()), None).unwrap()),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while CLIENT.get(s).send().await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "create_team", "org": "acme", "team": "graph"}),
        json!({"op": "create_team", "org": "acme", "team": "plain"}),
    ] {
        admin(s, change).await;
    }
    let key = |team: &str| {
        let k = format!("msk_{}{team}", uuid::Uuid::new_v4().simple());
        let change = json!({"op": "create_key", "org": "acme", "name": format!("ci_{team}"),
                            "team": team, "role": "reader", "key": k});
        (k, change)
    };
    let (graph, c1) = key("graph");
    let (plain, c2) = key("plain");
    for c in [c1, c2] {
        admin(s, c).await;
    }
    for team in ["graph", "plain"] {
        seed_graph(&store, &Scope::team("acme", team).unwrap()).await;
    }

    // Unset, by the graph: the pull request's facts, then what links to it or from it, then the rest.
    let by_the_graph = |r: &[(String, Option<u64>)]| r.iter().any(|(_, d)| d.is_some());
    let got = until_graph(s, &graph, "graph, unset", by_the_graph).await;
    // Distances never go back down.
    let distance = |d: &Option<u64>| d.unwrap_or(2);
    assert_eq!(got.first(), Some(&(PR.to_string(), Some(0))), "{got:?}");
    assert!(
        got.windows(2)
            .all(|w| distance(&w[0].1) <= distance(&w[1].1)),
        "{got:?}"
    );
    let linked: std::collections::BTreeSet<&str> = got
        .iter()
        .filter(|(_, d)| *d == Some(1))
        .map(|(e, _)| e.as_str())
        .collect();
    assert_eq!(linked, [AUTHOR, DISCUSSES].into(), "{got:?}");
    // The other pull requests of the repository come after, not linked to it.
    for other in ["pr:octo/widgets#41", "pr:octo/widgets#43"] {
        assert!(
            got.iter().any(|(e, d)| e == other && d.is_none()),
            "{other}: {got:?}"
        );
    }
    // A link only carol may read brings nothing in: the topic is found, if at all, as any other fact is.
    assert!(
        got.iter().all(|(e, d)| e != HIDDEN || d.is_none()),
        "{got:?}"
    );
    let plain_before = until_graph(s, &plain, "plain, unset", by_the_graph).await;
    assert_eq!(got, plain_before, "two teams, the same facts, one ranking");

    // Set off on `plain`: the pull request first, as without the graph, and no hit says how far it is from it.
    admin(
        s,
        json!({"op": "set_settings", "org": "acme", "team": "plain",
               "settings": {"graph_ranking": false}}),
    )
    .await;
    until_graph(s, &plain, "plain, set off", |r| {
        r.first().map(|(e, _)| e.as_str()) == Some(PR) && r.iter().all(|(_, d)| d.is_none())
    })
    .await;
    // The other team in the org ranks as it did.
    assert_eq!(
        by_graph(s, &graph).await,
        got,
        "graph moved when plain was set off"
    );

    // Set on again, `plain` ranks as `graph` does.
    admin(
        s,
        json!({"op": "set_settings", "org": "acme", "team": "plain",
               "settings": {"graph_ranking": true}}),
    )
    .await;
    until_graph(s, &plain, "plain, set on", |r| r == got.as_slice()).await;
}
