//! The filterable lists (`memstore::listing`, `POST /facts/list` and `/advice/list`), driven on a local store as
//! different callers, with whoever must not see something not seeing it:
//!
//! - facts narrow by source prefix, entity type, predicate, tags, status, valid time and text, page without
//!   repeating or skipping one, and a caller sees only the facts whose episodes they may read, each with only
//!   the sources of those;
//! - advice lists a person's own notes to them alone, and every team note to everyone in the team (each marked
//!   ratified or not, as it is served either way), and narrows by space, category, text, evidence and when it
//!   was written.
//!
//! - episodes lists the source records a caller may read (a connector's, a program's, what someone added in Studio),
//!   never an agent's sessions, a person's own notes or the engine's documents, newest first, narrowed by kind,
//!   source, who they are about and when they happened, paging without repeating or skipping one.
//!
//!   What a server holds of a record to list it by goes when the record is deleted, and isn't put back by a read begun
//!   before.
//!
//! - the reads of every fact that a reader's listings share while they are made one after another go when memory is
//!   erased: a listing made after it names nothing erased, though the reads are still held.
//!
//! - facts listed by date alone are the same, for each caller, from a server that holds every fact in memory as from
//!   one that reads them from the table, and a fact taken back or a record deleted is gone from both.
//!
//! `isolation` drives the same two paths over HTTP for every caller and selection.

use memstore::extract;
use memstore::{Episode, Fact, Principal, Scope};
use serde_json::{Value, json};

const US: i64 = 1_000_000;

/// `listing::facts` as `who`: the answer.
async fn facts(store: &memstore::Store, who: &Principal, req: Value) -> Value {
    let session = store.pin(&Scope::Org, memstore::MAIN).await.unwrap();
    memstore::listing::facts(store, &session, who, &req)
        .await
        .unwrap()
}

/// The ids of the facts a page lists, in order, as `entity predicate`.
fn names(answer: &Value) -> Vec<String> {
    answer["facts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            format!(
                "{} {}",
                f["entity"].as_str().unwrap(),
                f["predicate"].as_str().unwrap()
            )
        })
        .collect()
}

#[tokio::test]
async fn facts_narrow_by_where_they_came_from_and_what_they_say() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(&dir.path().join("store")).await;
    store.ensure_scope(&Scope::Org).await.unwrap();
    let (alice, bob) = (Principal::new("alice", &[]), Principal::new("bob", &[]));
    // A conversation only alice may read, a Slack thread and a meeting both may.
    let chat = Episode::sourced(
        "mcp:remember_memory:alice:session:1",
        b"we won deal 1",
        &["user:alice"],
    );
    let slack = Episode::sourced(
        "slack:acme:thread:1",
        b"pat owns deal 1",
        &["user:alice", "user:bob"],
    );
    let call = Episode::sourced(
        "ampup:meeting:1",
        b"pat is the AE",
        &["user:alice", "user:bob"],
    );
    let fact = |entity: &str, predicate: &str, value: &str, ep: &Episode, day: i64| {
        let mut f = Fact::new(entity, predicate, value).from_episodes(&[ep]);
        f.valid_from = (1_700_000_000 + day * 86_400) * US;
        f
    };
    let mut won = fact("deal:1", "stage", "won", &chat, 4);
    let mut owner = fact("deal:1", "owner", "pat", &slack, 3);
    owner.tags = ["billing".into()].into();
    let role = fact("person:pat", "role", "ae", &call, 2);
    let mut lost = fact("deal:2", "stage", "lost", &slack, 1);
    lost.valid_to = Some((1_700_000_000 + 9 * 86_400) * US);
    won.entity_type = Some("deal".into());
    store
        .commit(
            &Scope::Org,
            "test",
            &[chat, slack, call],
            &[won, owner, role, lost],
        )
        .await
        .unwrap();

    // Alice reads all four, newest first.
    let all = facts(&store, &alice, json!({})).await;
    assert_eq!(
        names(&all),
        [
            "deal:1 stage",
            "deal:1 owner",
            "person:pat role",
            "deal:2 stage"
        ],
        "{all}"
    );
    assert_eq!(all["count"], 4);
    assert_eq!(
        names(&facts(&store, &alice, json!({"order": "oldest"})).await)[0],
        "deal:2 stage"
    );

    // Each filter, alone.
    let case = |req: Value, want: &'static [&'static str]| {
        let (store, alice) = (&store, &alice);
        async move {
            let got = facts(store, alice, req.clone()).await;
            let mut have = names(&got);
            have.sort();
            let mut want: Vec<_> = want.iter().map(|s| s.to_string()).collect();
            want.sort();
            assert_eq!(have, want, "{req}: {got}");
        }
    };
    case(
        json!({"predicate": "stage"}),
        &["deal:1 stage", "deal:2 stage"],
    )
    .await;
    case(
        json!({"predicate": ["owner", "role"]}),
        &["deal:1 owner", "person:pat role"],
    )
    .await;
    case(json!({"entity_type": "person"}), &["person:pat role"]).await;
    case(
        json!({"entity_type": ["deal"]}),
        &["deal:1 stage", "deal:1 owner", "deal:2 stage"],
    )
    .await;
    case(json!({"entity": "deal:2"}), &["deal:2 stage"]).await;
    case(json!({"source": "mcp:remember_memory:"}), &["deal:1 stage"]).await;
    case(
        json!({"source": ["slack:", "ampup:meeting:"]}),
        &["deal:1 owner", "person:pat role", "deal:2 stage"],
    )
    .await;
    case(json!({"tags": ["billing"]}), &["deal:1 owner"]).await;
    case(json!({"status": "ended"}), &["deal:2 stage"]).await;
    case(
        json!({"status": "open"}),
        &["deal:1 stage", "deal:1 owner", "person:pat role"],
    )
    .await;
    case(json!({"text": "PAT"}), &["deal:1 owner"]).await;
    let day = |d: i64| (1_700_000_000 + d * 86_400) * US;
    case(
        json!({"valid_from": {"gte": day(2), "lt": day(4)}}),
        &["deal:1 owner", "person:pat role"],
    )
    .await;
    // A time as a date or an RFC 3339 time (day 0 is 2023-11-14T22:13:20Z).
    case(
        json!({"valid_from": {"gt": "2023-11-17"}}),
        &["deal:1 stage", "deal:1 owner"],
    )
    .await;
    case(
        json!({"valid_from": {"lte": "2023-11-16T23:00:00Z"}}),
        &["person:pat role", "deal:2 stage"],
    )
    .await;
    // Filters together.
    case(
        json!({"source": "slack:", "predicate": "stage", "status": "ended"}),
        &["deal:2 stage"],
    )
    .await;
    case(
        json!({"source": "mcp:remember_memory:", "predicate": "owner"}),
        &[],
    )
    .await;

    // Pages of one: every fact once, in order, then no cursor.
    let (mut seen, mut cursor) = (vec![], Value::Null);
    loop {
        let req = if cursor.is_null() {
            json!({"limit": 1})
        } else {
            json!({"limit": 1, "cursor": cursor})
        };
        let page = facts(&store, &alice, req).await;
        seen.extend(names(&page));
        cursor = page["cursor"].clone();
        if cursor.is_null() {
            break;
        }
        assert!(seen.len() < 10, "paging never ends");
    }
    assert_eq!(seen, names(&all), "pages are the whole answer");

    // Each fact names what it cites, with the source.
    let one = facts(
        &store,
        &alice,
        json!({"entity": "deal:1", "predicate": "owner"}),
    )
    .await;
    assert_eq!(
        one["facts"][0]["sources"][0]["source"], "slack:acme:thread:1",
        "{one}"
    );
    assert_eq!(one["facts"][0]["tags"], json!(["billing"]));

    // Bob may not read the conversation: its fact is not listed to him, whatever he filters by, and the
    // sources he is shown are only those of episodes he may read.
    let theirs = facts(&store, &bob, json!({})).await;
    assert_eq!(theirs["count"], 3, "{theirs}");
    assert!(
        !names(&theirs).contains(&"deal:1 stage".to_string()),
        "{theirs}"
    );
    for req in [
        json!({"source": "mcp:remember_memory:"}),
        json!({"predicate": "stage", "status": "open"}),
    ] {
        let got = facts(&store, &bob, req.clone()).await;
        assert!(
            !names(&got).contains(&"deal:1 stage".to_string()),
            "{req}: {got}"
        );
    }
    assert!(
        !theirs.to_string().contains("mcp:remember_memory"),
        "{theirs}"
    );

    // A request that can't be read says why.
    let session = store.pin(&Scope::Org, memstore::MAIN).await.unwrap();
    for bad in [
        json!({"status": "weird"}),
        json!({"limit": 0}),
        json!({"valid_from": {"gte": "soon"}}),
        json!({"cursor": "x"}),
        json!({"predicate": 3}),
    ] {
        let err = memstore::listing::facts(&store, &session, &alice, &bad)
            .await
            .unwrap_err();
        assert!(err.is::<memstore::browse::BadRequest>(), "{bad}: {err:#}");
    }
}

#[tokio::test]
async fn advice_lists_a_persons_own_and_every_team_note() {
    if !crate::own_process("listing::advice_lists_a_persons_own_and_every_team_note") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let url = crate::personal_advice::model().await;
    unsafe {
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
    }
    let store = crate::local_store(&dir.path().join("store")).await;
    let ex = extract::Extractor::from_env().unwrap().unwrap();
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();
    let who = |u: &str| Principal::new(u, &["org.all"]);
    let (alice, bob, carol) = (who("alice"), who("bob"), who("carol"));
    // Three people ask runs: the team's note needs three, and alice has enough of her own for hers.
    for (p, n) in [(&alice, 12usize), (&bob, 6), (&carol, 6)] {
        let runs: Vec<_> = (0..n)
            .map(|i| {
                json!({"task": format!("Rank the top accounts by churn risk for week {i} by {}", p.user()),
                    "trace": format!("step {i}: queried the table"), "outcome": "done",
                    "reward": if i.is_multiple_of(3) { 1 } else { -1 }, "reason": "checked"})
            })
            .collect();
        memstore::runs::load(&store, &scope, Some(p), &[], &runs)
            .await
            .unwrap();
    }
    let mut tried = std::collections::BTreeSet::new();
    let done = memstore::advice_loop::round(&store, &scope, &ex, None, &mut tried)
        .await
        .unwrap();
    assert!(done.learned.is_some() && done.personal >= 1, "{done:?}");

    let list = |who: &Principal, req: Value| {
        let (store, scope) = (&store, &scope);
        let who = who.clone();
        async move {
            let session = store.pin(scope, memstore::MAIN).await.unwrap();
            memstore::listing::advice(store, &session, &who, &req)
                .await
                .unwrap()
        }
    };
    let spaces = |a: &Value| -> Vec<String> {
        a["advice"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                format!(
                    "{} {}",
                    e["space"].as_str().unwrap(),
                    e["key"].as_str().unwrap()
                )
            })
            .collect()
    };

    // Alice, a plain member: her own note, with no tally, and the team's, which is served to everyone though no
    // one's session has ratified it yet: listed with its tally, marked as not ratified.
    let a = list(&alice, json!({})).await;
    let mine = a["advice"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["space"] == "mine")
        .unwrap();
    assert!(mine["evidence"].is_null(), "{a}");
    assert_eq!(mine["ratified"], true);
    let mut got = spaces(&a);
    got.sort();
    assert_eq!(got, ["mine mine:work/do-it", "team work/do-it"], "{a}");
    let team = a["advice"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["space"] == "team")
        .unwrap();
    assert_eq!(team["ratified"], false, "{a}");
    assert_eq!(team["evidence"]["served"], 0, "{a}");
    assert!(team["note_chars"].as_u64().unwrap() > 0);

    // Bob: the team's note, and none of alice's; asking for his own space gives his own (none), never hers, though
    // her answers for both are kept (`crate::kept_answers`): a kept answer is its reader's alone.
    let a = list(&alice, json!({"space": "mine"})).await;
    assert_eq!(spaces(&a), ["mine mine:work/do-it"], "{a}");
    let b = list(&bob, json!({})).await;
    assert_eq!(spaces(&b), ["team work/do-it"], "{b}");
    let b = list(&bob, json!({"space": "mine"})).await;
    assert!(spaces(&b).is_empty(), "{b}");
    // Nor a reader of everything under her own name: an operator reading as everyone is a reader of their own.
    let as_operator = Principal::new("alice", &["org.all"]).reading_all();
    let o = list(&as_operator, json!({"space": "team"})).await;
    assert_eq!(spaces(&o), ["team work/do-it"], "{o}");

    // Filters, as alice, who sees both.
    let only = |req: Value, want: &[&str]| {
        let list = &list;
        let alice = &alice;
        let want: Vec<String> = want.iter().map(|s| s.to_string()).collect();
        async move {
            let a = list(alice, req.clone()).await;
            let mut have = spaces(&a);
            have.sort();
            assert_eq!(have, want, "{req}: {a}");
        }
    };
    only(json!({"space": "team"}), &["team work/do-it"]).await;
    only(json!({"space": "mine"}), &["mine mine:work/do-it"]).await;
    only(
        json!({"category": "work"}),
        &["mine mine:work/do-it", "team work/do-it"],
    )
    .await;
    only(json!({"category": "other"}), &[]).await;
    only(
        json!({"situation": ["do-it"]}),
        &["mine mine:work/do-it", "team work/do-it"],
    )
    .await;
    only(
        json!({"text": "CHECK FIRST"}),
        &["mine mine:work/do-it", "team work/do-it"],
    )
    .await;
    only(json!({"text": "nothing says this"}), &[]).await;
    only(json!({"ratified": true}), &["mine mine:work/do-it"]).await;
    only(json!({"ratified": false}), &["team work/do-it"]).await;
    only(json!({"min_helped": 1}), &[]).await;
    only(
        json!({"min_served": 0}),
        &["mine mine:work/do-it", "team work/do-it"],
    )
    .await;
    only(
        json!({"learned": {"gte": "2020-01-01"}}),
        &["mine mine:work/do-it", "team work/do-it"],
    )
    .await;
    only(json!({"learned": {"lt": "2020-01-01"}}), &[]).await;

    // The note's text only when asked for.
    let plain = list(&alice, json!({"space": "mine"})).await;
    assert!(plain["advice"][0].get("text").is_none(), "{plain}");
    let full = list(&alice, json!({"space": "mine", "include": "text"})).await;
    assert!(
        full["advice"][0]["text"]
            .as_str()
            .unwrap()
            .contains("check first"),
        "{full}"
    );

    // Pages of one: both entries once, then no cursor.
    let first = list(&alice, json!({"limit": 1})).await;
    assert_eq!(first["advice"].as_array().unwrap().len(), 1, "{first}");
    let cursor = first["cursor"].clone();
    assert!(cursor.is_string(), "{first}");
    let second = list(&alice, json!({"limit": 1, "cursor": cursor})).await;
    assert!(second["cursor"].is_null(), "{second}");
    let mut paged = spaces(&first);
    paged.extend(spaces(&second));
    paged.sort();
    assert_eq!(paged, ["mine mine:work/do-it", "team work/do-it"]);

    // Forgetting alice takes her own notes out of the list at once, though her list was kept just before it, and
    // leaves the team's: to her and to bob, whose kept list never held hers.
    let before = list(&alice, json!({})).await;
    assert_eq!(spaces(&before).len(), 2, "{before}");
    store.forget_in(&scope.namespace(), "alice").await.unwrap();
    let after = list(&alice, json!({})).await;
    assert_eq!(spaces(&after), ["team work/do-it"], "{after}");
    let after = list(&alice, json!({"space": "mine"})).await;
    assert!(spaces(&after).is_empty(), "{after}");
    let b = list(&bob, json!({})).await;
    assert_eq!(spaces(&b), ["team work/do-it"], "{b}");
}

/// `listing::episodes` as `who`: the answer.
async fn episodes(store: &memstore::Store, who: &Principal, req: Value) -> Value {
    let session = store.pin(&Scope::Org, memstore::MAIN).await.unwrap();
    memstore::listing::episodes(store, &session, who, &req)
        .await
        .unwrap()
}

/// The sources a page of episodes lists, in order.
fn sources(answer: &Value) -> Vec<String> {
    answer["episodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["source"].as_str().unwrap().to_string())
        .collect()
}

/// A pull request is one record with its review threads as its parts, and a ticket filter reads tickets' text: neither
/// says anything of a record the caller may not read.
#[tokio::test]
async fn a_pull_requests_parts_and_tickets_are_only_those_a_caller_may_read() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(&dir.path().join("store")).await;
    store.ensure_scope(&Scope::Org).await.unwrap();
    let (alice, bob) = (Principal::new("alice", &[]), Principal::new("bob", &[]));
    let both = ["user:alice", "user:bob"];
    let pr = Episode::sourced(
        "github:acme/api#12",
        b"# Retry webhooks (pr acme/api#12, merged 2026-01-02)\nBy dana \xc2\xb7 https://x",
        &both,
    );
    let open = Episode::sourced(
        "github:acme/api#12/thread/1",
        b"# Review thread on a.rs:1 in pr acme/api#12 (Retry webhooks)\n**lee** (2026-01-01): why?",
        &both,
    );
    let hidden = Episode::sourced(
        "github:acme/api#12/thread/2",
        b"# Review thread on b.rs:1 in pr acme/api#12 (Retry webhooks)\n**kim** (2026-01-01): no",
        &["user:alice"],
    );
    let ticket = Episode::sourced(
        "linear:acme/ENG-1",
        b"# ENG-1 Login fails (linear acme, Triage)\nPriority: Urgent \xc2\xb7 Created 2026-01-01 by Dana Lee",
        &["user:alice"],
    );
    let ids = [open.episode_id.clone(), hidden.episode_id.clone()];
    store
        .commit(&Scope::Org, "test", &[pr, open, hidden, ticket], &[])
        .await
        .unwrap();

    let hers = episodes(&store, &alice, json!({"kind": "github", "grouped": true})).await;
    assert_eq!(sources(&hers), ["github:acme/api#12"]);
    assert_eq!(hers["count"], 1);
    assert_eq!(hers["episodes"][0]["parts"], json!(ids));
    assert_eq!(hers["episodes"][0]["says"]["state"], "merged");
    let his = episodes(&store, &bob, json!({"grouped": true})).await;
    assert_eq!(his["episodes"][0]["parts"], json!([ids[0]]), "{his}");
    assert!(!his.to_string().contains(&ids[1]), "{his}");

    let named = json!({"ids": ids});
    let hers = episodes(&store, &alice, named.clone()).await;
    assert_eq!(hers["count"], 2);
    let his = episodes(&store, &bob, named).await;
    assert_eq!(sources(&his), ["github:acme/api#12/thread/1"]);

    let triage = json!({"ticket": {"state": "Triage", "priority": "Urgent"}});
    let hers = episodes(&store, &alice, triage.clone()).await;
    assert_eq!(sources(&hers), ["linear:acme/ENG-1"]);
    assert_eq!(episodes(&store, &bob, triage).await["count"], 0);

    // By a name in the text, whether the caller asks for its author or a ticket's.
    let named = json!({"about": ["dana", "Dana Lee"], "grouped": true});
    let hers = episodes(&store, &alice, named.clone()).await;
    assert_eq!(hers["count"], 2, "{hers}");
    let his = episodes(&store, &bob, named).await;
    assert_eq!(sources(&his), ["github:acme/api#12"]);
    let hidden = json!({"about": "kim"});
    assert_eq!(episodes(&store, &alice, hidden.clone()).await["count"], 1);
    assert_eq!(episodes(&store, &bob, hidden).await["count"], 0);
    // Whom only a thread names is found by the pull request it is a part of, by who may read that thread.
    let hidden = json!({"about": "kim", "grouped": true});
    let hers = episodes(&store, &alice, hidden.clone()).await;
    assert_eq!(sources(&hers), ["github:acme/api#12"]);
    assert_eq!(episodes(&store, &bob, hidden).await["count"], 0);

    // Whom to filter by: one only a record the caller may not read is about, or names, isn't listed to them.
    let call = |of: &str, who: &str, readers: &[&str]| {
        let mut e = Episode::sourced(of, b"We spoke.", readers);
        e.about = vec![who.to_string(), "account:acme".to_string()];
        e
    };
    let shared = call("fireflies:1", "person:mara@acme.com", &both);
    let private = call("fireflies:2", "person:secret@acme.com", &["user:alice"]);
    store
        .commit(&Scope::Org, "test", &[shared, private.clone()], &[])
        .await
        .unwrap();
    let ask = json!({"people": true, "grouped": true, "limit": 1});
    let listed = |v: &Value| -> Vec<(String, u64)> {
        let mut out: Vec<(String, u64)> = (v["people"].as_array().unwrap().iter())
            .map(|p| {
                (
                    p["id"].as_str().unwrap().into(),
                    p["count"].as_u64().unwrap(),
                )
            })
            .collect();
        out.sort();
        out
    };
    let named = |of: &[(&str, u64)]| -> Vec<(String, u64)> {
        of.iter().map(|(id, n)| (id.to_string(), *n)).collect()
    };
    let hers = episodes(&store, &alice, ask.clone()).await;
    let all = [
        ("Dana Lee", 1),
        ("account:acme", 2),
        ("dana", 1),
        ("kim", 1),
        ("lee", 1),
        ("person:mara@acme.com", 1),
        ("person:secret@acme.com", 1),
    ];
    assert_eq!(listed(&hers), named(&all), "{hers}");
    let his = episodes(&store, &bob, ask.clone()).await;
    let shared = [
        ("account:acme", 1),
        ("dana", 1),
        ("lee", 1),
        ("person:mara@acme.com", 1),
    ];
    assert_eq!(listed(&his), named(&shared), "{his}");
    // One narrowed from them since goes from their list too.
    let mut narrowed = private;
    narrowed.acl = vec!["user:bob".into()];
    store
        .commit(&Scope::Org, "test", &[narrowed], &[])
        .await
        .unwrap();
    let hers = episodes(&store, &alice, ask).await;
    assert_eq!(
        listed(&hers)
            .iter()
            .filter(|(id, _)| id.contains("secret"))
            .count(),
        0,
        "{hers}"
    );
    assert!(episodes(&store, &alice, json!({})).await["people"].is_null());
}

#[tokio::test]
async fn episodes_list_the_source_records_a_caller_may_read() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(&dir.path().join("store")).await;
    store.ensure_scope(&Scope::Org).await.unwrap();
    let (alice, bob) = (Principal::new("alice", &[]), Principal::new("bob", &[]));
    let both = ["user:alice", "user:bob"];
    let at = |mut e: Episode, day: i64| {
        e.occurred_at = (1_700_000_000 + day * 86_400) * US;
        e
    };
    // Source records: two Slack threads in one channel, a pull request, a meeting only alice may read, a document
    // a program filed with a service key and text someone pasted in Studio.
    let thread = at(
        Episode::sourced("slack:acme:C04:1.1", b"refund window is 14 days", &both)
            .with_about(&["policy:refunds"]),
        6,
    );
    let older = at(
        Episode::sourced("slack:acme:C04:0.9", b"deploys are paused", &both),
        1,
    );
    let pr = at(
        Episode::sourced("github:acme/api#12", b"Retry webhooks with backoff", &both)
            .with_about(&["repo:acme/api"]),
        5,
    );
    let call = at(
        Episode::sourced(
            "ampup:meeting:7",
            b"renewal pricing review",
            &["user:alice"],
        ),
        4,
    );
    let filed = at(
        Episode::sourced(
            "mcp:remember_memory:key:acme/feed:handbook:onboarding",
            b"Onboarding checklist",
            &both,
        ),
        3,
    );
    let pasted = at(
        Episode::sourced(
            "mcp:remember_memory:alice:memstore:learn:paste:pricing",
            b"Pricing notes",
            &both,
        ),
        2,
    );
    // Not source records: an agent's session and its note, a person's own note, the engine's advice.
    let session = at(
        Episode::sourced(
            "mcp:remember_memory:alice:memstore:session:1",
            b"a session",
            &both,
        ),
        9,
    );
    let note = at(
        Episode::sourced(
            "mcp:remember_memory:alice:claude-code:repo:topic",
            b"prefer tabs",
            &both,
        ),
        8,
    );
    let learned = at(
        Episode::sourced("advice:team:deploys", b"check CI", &both),
        7,
    );
    let mut cites = Fact::new("policy:refunds", "window", "14 days").from_episodes(&[&thread]);
    cites.valid_from = 1_700_000_000 * US;
    store
        .commit(
            &Scope::Org,
            "test",
            &[
                thread, older, pr, call, filed, pasted, session, note, learned,
            ],
            &[cites],
        )
        .await
        .unwrap();

    // Alice reads all six, newest first; the sessions, the note and the advice are no source records.
    let all = episodes(&store, &alice, json!({})).await;
    assert_eq!(
        sources(&all),
        [
            "slack:acme:C04:1.1",
            "github:acme/api#12",
            "ampup:meeting:7",
            "mcp:remember_memory:key:acme/feed:handbook:onboarding",
            "mcp:remember_memory:alice:memstore:learn:paste:pricing",
            "slack:acme:C04:0.9",
        ],
        "{all}"
    );
    assert_eq!(all["count"], 6);
    assert_eq!(all["cursor"], Value::Null);
    // Each says its kind, its title, what it is about and how many facts cite it.
    let first = &all["episodes"][0];
    assert_eq!(first["kind"], "slack");
    assert_eq!(first["title"], "refund window is 14 days");
    assert_eq!(first["about"], json!(["policy:refunds"]));
    assert_eq!(first["facts"], 1);
    assert_eq!(all["episodes"][1]["facts"], 0);
    // The kinds, most first, and the sources holding the most.
    assert_eq!(
        all["kinds"][0],
        json!({"kind": "slack", "count": 2, "latest": (1_700_000_000i64 + 6 * 86_400) * US})
    );
    assert_eq!(
        all["groups"][0],
        json!({"source": "slack:acme:C04", "count": 2})
    );
    assert!(
        all["groups"]
            .as_array()
            .unwrap()
            .contains(&json!({"source": "github:acme/api", "count": 1})),
        "{all}"
    );

    // Bob reads what he may: not alice's meeting, in the list or in any count.
    let his = episodes(&store, &bob, json!({})).await;
    assert_eq!(his["count"], 5);
    assert!(
        !sources(&his).contains(&"ampup:meeting:7".to_string()),
        "{his}"
    );
    assert!(
        his["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .all(|k| k["kind"] != "ampup"),
        "{his}"
    );

    // Each filter, alone; the kinds keep their counts under `kind`, so a page's tabs do.
    let slack = episodes(&store, &alice, json!({"kind": "slack"})).await;
    assert_eq!(
        sources(&slack),
        ["slack:acme:C04:1.1", "slack:acme:C04:0.9"]
    );
    assert_eq!(slack["count"], 2);
    assert_eq!(
        slack["kinds"].as_array().unwrap().len(),
        all["kinds"].as_array().unwrap().len()
    );
    let two = episodes(&store, &alice, json!({"kind": ["github", "ampup"]})).await;
    assert_eq!(sources(&two), ["github:acme/api#12", "ampup:meeting:7"]);
    let repo = episodes(&store, &alice, json!({"source": "github:acme/api"})).await;
    assert_eq!(sources(&repo), ["github:acme/api#12"]);
    let about = episodes(&store, &alice, json!({"about": "policy:refunds"})).await;
    assert_eq!(sources(&about), ["slack:acme:C04:1.1"]);
    let day = |d: i64| (1_700_000_000 + d * 86_400) * US;
    let window = episodes(
        &store,
        &alice,
        json!({"occurred": {"gte": day(3), "lt": day(5)}}),
    )
    .await;
    assert_eq!(
        sources(&window),
        [
            "ampup:meeting:7",
            "mcp:remember_memory:key:acme/feed:handbook:onboarding"
        ]
    );
    assert_eq!(
        sources(&episodes(&store, &alice, json!({"order": "oldest"})).await)[0],
        "slack:acme:C04:0.9"
    );

    // Pages of two, joined, are the whole list once each.
    let mut seen = vec![];
    let mut cursor = Value::Null;
    loop {
        let page = episodes(&store, &alice, json!({"limit": 2, "cursor": cursor})).await;
        assert_eq!(page["count"], 6);
        seen.extend(sources(&page));
        cursor = page["cursor"].clone();
        if cursor.is_null() {
            break;
        }
    }
    assert_eq!(seen, sources(&all));

    // A request it can't read says so.
    let session = store.pin(&Scope::Org, memstore::MAIN).await.unwrap();
    for bad in [
        json!({"order": "sideways"}),
        json!({"by": "size"}),
        json!({"kind": 3}),
    ] {
        assert!(
            memstore::listing::episodes(&store, &session, &alice, &bad)
                .await
                .is_err(),
            "{bad}"
        );
    }
}

#[tokio::test]
async fn what_a_record_is_listed_by_goes_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(&dir.path().join("store")).await;
    // Its own org: other tests in this process hold titles too.
    let org = Scope::org("listed_titles").unwrap();
    store.ensure_scope(&org).await.unwrap();
    let alice = Principal::new("alice", &[]);
    let note = |n: u8, says: &str| {
        Episode::sourced(
            &format!("slack:acme:thread:{n}"),
            says.as_bytes(),
            &["user:alice"],
        )
    };
    let (deleted, kept) = (note(1, "the plum launch"), note(2, "the fig launch"));
    let ids = [deleted.episode_id.clone(), kept.episode_id.clone()];
    store
        .commit(&org, "test", &[deleted, kept], &[])
        .await
        .unwrap();
    let list = async |session: &memstore::Session| {
        memstore::listing::episodes(&store, session, &alice, &json!({}))
            .await
            .unwrap()
            .to_string()
    };
    let held = || {
        ids.each_ref()
            .map(|id| memstore::held_titles::holds(&org, id))
    };
    let before = store.pin(&org, memstore::MAIN).await.unwrap();
    let listed = list(&before).await;
    assert!(
        listed.contains("plum") && listed.contains("fig"),
        "{listed}"
    );
    assert_eq!(held(), [true, true]);

    store
        .retract_episodes(&org, "test", &memstore::AclTarget::Episode(ids[0].clone()))
        .await
        .unwrap();
    let after = store.pin(&org, memstore::MAIN).await.unwrap();
    assert_eq!(held(), [false, true], "gone before anyone lists again");
    // A read begun before the delete ends after it.
    list(&before).await;
    assert_eq!(held(), [false, true], "put back by an earlier read");
    let listed = list(&after).await;
    assert!(
        !listed.contains("plum") && listed.contains("fig"),
        "{listed}"
    );
}

/// What a start reads before anyone lists it is shown to no one who may not read it, and goes with its record.
#[tokio::test]
async fn titles_read_ahead_go_with_their_record_and_show_no_one_else() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(&dir.path().join("store")).await;
    let org = Scope::org("titles_ahead").unwrap();
    store.ensure_scope(&org).await.unwrap();
    let ticket = |n: u8, says: &str| {
        Episode::sourced(
            &format!("linear:acme:ACM-{n}"),
            says.as_bytes(),
            &["user:alice"],
        )
    };
    let (deleted, kept) = (ticket(1, "the plum bug"), ticket(2, "the fig bug"));
    let ids = [deleted.episode_id.clone(), kept.episode_id.clone()];
    store
        .commit(&org, "test", &[deleted, kept], &[])
        .await
        .unwrap();
    let held = || {
        ids.each_ref()
            .map(|id| memstore::held_titles::holds(&org, id))
    };
    let list = async |who: &str| {
        let session = store.pin(&org, memstore::MAIN).await.unwrap();
        let who = Principal::new(who, &[]);
        memstore::listing::episodes(&store, &session, &who, &json!({}))
            .await
            .unwrap()
            .to_string()
    };
    assert_eq!(held(), [false, false]);
    let read = memstore::arrivals::warm_titles(&store, &org).await.unwrap();
    assert_eq!((read, held()), (2, [true, true]));
    let (alice, bob) = (list("alice").await, list("bob").await);
    assert!(alice.contains("plum") && alice.contains("fig"), "{alice}");
    assert!(!bob.contains("plum") && !bob.contains("fig"), "{bob}");

    store
        .retract_episodes(&org, "test", &memstore::AclTarget::Episode(ids[0].clone()))
        .await
        .unwrap();
    store.pin(&org, memstore::MAIN).await.unwrap();
    assert_eq!(held(), [false, true], "gone before anyone lists again");
    let read = memstore::arrivals::warm_titles(&store, &org).await.unwrap();
    assert_eq!((read, held()), (1, [false, true]), "read again");
}

#[tokio::test]
async fn reads_held_between_listings_name_nothing_erased() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(&dir.path().join("store")).await;
    let org = Scope::org("held_reads").unwrap();
    store.ensure_scope(&org).await.unwrap();
    let alice = Principal::new("alice", &[]);
    let said = |n: u8, name: &str| {
        let e = Episode::sourced(
            &format!("slack:acme:thread:{n}"),
            format!("the {name} deal is open").as_bytes(),
            &["user:alice"],
        );
        let mut f = Fact::new(&format!("deal:{name}"), "status", "open");
        f.source_episodes = [e.episode_id.as_str().into()].into();
        (e, f)
    };
    let ((plum, plum_fact), (fig, fig_fact)) = (said(1, "plum"), said(2, "fig"));
    let erased = plum.episode_id.clone();
    store
        .commit(&org, "test", &[plum, fig], &[plum_fact, fig_fact])
        .await
        .unwrap();
    let session = store.pin(&org, memstore::MAIN).await.unwrap();
    // As the loop that makes a reader's listings again holds them, from one listing to the next.
    let _held = memstore::browse::hold_reads(&store, &session, &alice)
        .await
        .unwrap();
    let list = async |q: Value| {
        let reader = memstore::browse::Reader {
            who: &alice,
            every_session: false,
            teams: &[],
        };
        memstore::browse::run(&store, &session, reader, &q)
            .await
            .unwrap()
            .to_string()
    };
    let before = list(json!({"op": "ls", "path": ["entities", "deal"]})).await;
    assert!(
        before.contains("plum") && before.contains("fig"),
        "{before}"
    );

    store.erase_episodes(&org, [erased].into()).await.unwrap();
    // The state the reads were made at still stands: only the tables say what was erased.
    let after = list(json!({"op": "ls", "path": ["entities", "deal"], "facts": true})).await;
    assert!(!after.contains("plum") && after.contains("fig"), "{after}");
}

/// Every fact by date alone, as `who`, from `warm` (which holds the facts decoded) and from `cold` (which doesn't): the
/// same answer from both, and how many it has.
async fn dated_alike(warm: &memstore::Store, cold: &memstore::Store, who: &Principal) -> Value {
    let ns = Scope::Org.namespace();
    let day = |d: i64| (1_700_000_000 + d * 86_400) * US;
    let mut all = Value::Null;
    for req in [
        json!({"valid_from": {"gte": day(0)}}),
        json!({"valid_from": {"gt": day(1), "lte": day(3)}}),
        json!({"valid_from": {"gte": day(2)}, "status": "open", "order": "oldest", "limit": 1, "by_day": true}),
        json!({"valid_from": {"lt": day(2)}, "notes": false, "text": "LOST"}),
    ] {
        facts(warm, who, json!({})).await;
        assert_eq!(
            (warm.fact_rows_held(&ns), cold.fact_rows_held(&ns)),
            (true, false),
            "{req}"
        );
        let (w, c) = (
            facts(warm, who, req.clone()).await,
            facts(cold, who, req.clone()).await,
        );
        assert_eq!(w, c, "{req}");
        if all.is_null() {
            all = w;
        }
    }
    all
}

#[tokio::test]
async fn facts_by_date_are_the_same_from_memory_and_only_the_callers() {
    let dir = tempfile::tempdir().unwrap();
    // The same writes to both: one process at a time may own a local store.
    let warm = crate::local_store(&dir.path().join("warm")).await;
    let cold = crate::local_store(&dir.path().join("cold")).await;
    let (alice, bob) = (Principal::new("alice", &[]), Principal::new("bob", &[]));
    let chat = Episode::sourced(
        "mcp:remember_memory:alice:session:1",
        b"won",
        &["user:alice"],
    );
    let slack = Episode::sourced("slack:acme:thread:1", b"pat", &["user:alice", "user:bob"]);
    let call = Episode::sourced("ampup:meeting:1", b"lost", &["user:alice", "user:bob"]);
    let fact = |entity: &str, value: &str, eps: &[&Episode], day: i64| {
        let mut f = Fact::new(entity, "stage", value).from_episodes(eps);
        f.valid_from = (1_700_000_000 + day * 86_400) * US;
        f
    };
    let secret = fact("deal:1", "won", &[&chat], 4);
    // Drawn from a record bob may read and one he may not: not his.
    let mixed = fact("deal:3", "won", &[&chat, &slack], 3);
    let open = fact("deal:4", "open", &[&slack], 2);
    let mut lost = fact("deal:2", "lost", &[&call], 1);
    lost.valid_to = Some((1_700_000_000 + 9 * 86_400) * US);
    let open_id = open.fact_id.clone();
    let call_id = call.episode_id.clone();
    let (eps, stated) = ([chat, slack, call], [secret, mixed, open, lost]);
    for s in [&warm, &cold] {
        s.ensure_scope(&Scope::Org).await.unwrap();
        s.commit(&Scope::Org, "test", &eps, &stated).await.unwrap();
    }

    let of = |v: &Value| {
        names(v)
            .iter()
            .map(|n| n.replace(" stage", ""))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        of(&dated_alike(&warm, &cold, &alice).await),
        ["deal:1", "deal:3", "deal:4", "deal:2"]
    );
    assert_eq!(
        of(&dated_alike(&warm, &cold, &bob).await),
        ["deal:4", "deal:2"]
    );

    // Taken back, and its record deleted: gone from memory's answer too.
    for s in [&warm, &cold] {
        s.retract_facts(&Scope::Org, "test", Some(&open_id), None)
            .await
            .unwrap();
    }
    assert_eq!(of(&dated_alike(&warm, &cold, &bob).await), ["deal:2"]);
    for s in [&warm, &cold] {
        s.retract_episodes(
            &Scope::Org,
            "test",
            &memstore::AclTarget::Episode(call_id.clone()),
        )
        .await
        .unwrap();
    }
    assert_eq!(
        of(&dated_alike(&warm, &cold, &bob).await),
        Vec::<String>::new()
    );
    assert_eq!(
        of(&dated_alike(&warm, &cold, &alice).await),
        ["deal:1", "deal:3"]
    );
}
