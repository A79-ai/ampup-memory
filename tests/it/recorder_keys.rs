//! Recorder keys and `x-memstore-as` (README, "Recorder keys"), end to end. On a server signing an org's people in
//! through a stand-in identity provider, a code-review bot's recorder key records runs, rewards them, asks advice
//! and keeps sessions as the member it names, exactly as that member signed in would: the trace is theirs alone,
//! their day's cap is the one they record under themselves, and their ACLs decide the advice. It does nothing as
//! itself, acts for no one the directory doesn't hold in its org (or team), rewards no run its member didn't
//! record, and the header from anyone else, or on any other route, is refused. Each call is audited as the key's,
//! naming the member. On `memstore serve --local` the header is taken as is: each named person's runs are their
//! own, advice learns from every one of them, and the evidence gate counts the people named. `POST /advice
//! {"notes": false}` serves the compiled procedures alone, as if no note had been learned.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::qa_log::Logged;
use memstore::server::{Options, serve_with};
use memstore::{Episode, Scope, Store};
use serde_json::{Value, json};
use sha2::Digest;

use crate::claude_code_plugin::free_port;
use crate::fake_model::{Model, fake_model};
use crate::ingest_keys::post;
use crate::isolation::{ADMIN_KEY, CLIENT_ID, id_token, start_idp};
use crate::session_lifecycle::{NOTE, SITUATION, helped};

const AS: &str = "x-memstore-as";
/// The skill the org compiles from an email (a compile source), in the `notes: false` flow.
const SKILL: &str = "skill:finalize-meeting-time";
/// In a question, routes it to [`SKILL`] when no situation's line is offered.
const MEET: &str = "ZMEETQ";

/// The fake model as the advice writer (every task sorted under [`SITUATION`]), the judge, the compiler and the
/// router: a question goes to the situation whenever its line is offered, else to the skill.
fn model() -> Arc<Mutex<Model>> {
    let assign: serde_json::Map<String, Value> = (1..=8)
        .map(|i| (format!("T{i}"), json!(["refunds", "refund-a-charge"])))
        .collect();
    Arc::new(Mutex::new(Model {
        replies: vec![
            (
                "You keep the map of the situations",
                json!({"map": {"refunds": {"description": "Money back to customers", "situations":
                          {"refund-a-charge": {"when": "a customer wants a charge refunded"}}}},
                       "assign": assign}),
            ),
            ("You judge how advice", helped()),
            (
                "An organization's agents work in the situations below",
                json!({"links": {}}),
            ),
        ],
        raw: vec![
            ("You write advice for an organization's agents", NOTE.into()),
            (
                "You maintain the skill library",
                json!({"skills": [{"slug": "finalize-meeting-time", "title": "Finalize meeting time",
                    "when": "a prospect pushes back on a proposed meeting time",
                    "steps": ["Offer two new times in the prospect's zone.", "Send the invite once one is accepted."],
                    "if": [], "sources": ["SRC1"]}]})
                .to_string(),
            ),
            ("Compile this skill into an AIP", "{}".into()),
            (
                "- `refunds/refund-a-charge`",
                "`refunds/refund-a-charge`".into(),
            ),
            (MEET, format!("`{SKILL}`")),
        ],
        ..Default::default()
    }))
}

/// The prompt the note was written from, once it was, within 30 s.
async fn note_prompt(model: &Mutex<Model>) -> String {
    let start = Instant::now();
    loop {
        if let Some(p) = model
            .lock()
            .unwrap()
            .prompts
            .iter()
            .find(|p| p.contains("You write advice for an organization's agents"))
        {
            return p.clone();
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "no note was written"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A GET with `bearer`: the status.
async fn get(url: &str, bearer: &str) -> u16 {
    reqwest::Client::new()
        .get(url)
        .bearer_auth(bearer)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// What `POST /advice` answers `who` for `question`, once `done` holds of it, within 30 s.
async fn advice_until(
    url: &str,
    bearer: &str,
    headers: &[(&str, &str)],
    question: &str,
    done: impl Fn(&Value) -> bool,
) -> Value {
    let start = Instant::now();
    loop {
        let (status, v) = post(url, bearer, headers, &json!({"question": question})).await;
        assert_eq!(status, 200, "{v}");
        if done(&v) {
            return v;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "never got there: {v}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// The scope's answer log, newest first (read by a fresh `Store`: one keeps what it read).
async fn logged(store: &Store, scope: &Scope) -> Vec<Logged> {
    memstore::qa_log::list(store, scope, None).await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recorder_key_records_rewards_and_asks_advice_as_the_member_it_names_and_nothing_else() {
    if !crate::own_process(
        "recorder_keys::a_recorder_key_records_rewards_and_asks_advice_as_the_member_it_names_and_nothing_else",
    ) {
        return;
    }
    let model = model();
    let model_port = fake_model(model.clone()).await;
    // Set before the server starts, in a process of its own: every model is the fake, a note is served as soon
    // as it is learned, and a person records at most four runs a day.
    unsafe {
        std::env::set_var("MEMSTORE_EXTRACT", "openai");
        std::env::set_var(
            "MEMSTORE_EXTRACT_URL",
            format!("http://127.0.0.1:{model_port}/v1"),
        );
        std::env::set_var("MEMSTORE_EXTRACT_MODEL", "fake-model");
        std::env::set_var("MEMSTORE_ADVICE_EVIDENCE", "0");
        std::env::set_var("MEMSTORE_ADVICE_TRIAL", "0");
        std::env::set_var("MEMSTORE_RUNS_PER_DAY", "4");
        for v in [
            "MEMSTORE_EXTRACT_KEY",
            "MEMSTORE_ADVICE",
            "MEMSTORE_COMPILE",
            "MEMSTORE_JUDGE",
            "MEMSTORE_ADVICE_HOLDOUT",
            "MEMSTORE_LOG_PER_DAY",
            "OPENAI_API_KEY",
            "OPENROUTER_API_KEY",
            "ANTHROPIC_API_KEY",
        ] {
            std::env::remove_var(v);
        }
    }
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = memstore::platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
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
    let url = |p: &str| format!("{s}{p}");
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "create_team", "org": "acme", "team": "eng"}),
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"},
               {"user": "carol@acme.com"}, {"user": "dave@acme.com"}]}),
        json!({"op": "add_to_team", "org": "acme", "team": "eng", "users": ["carol@acme.com"]}),
        json!({"op": "create_org", "org": "globex", "admin": "gary@globex.com"}),
    ] {
        let (status, v) = post(&url("/admin"), ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {v}");
    }
    let [alice, bob, carol] =
        ["alice", "bob", "carol"].map(|p| id_token(&issuer, &format!("{p}@acme.com")));

    // The org's admin makes a recorder key as any other; a member may not, and a recorder key writes no sources.
    let create = async |by: &str, name: &str, team: Option<&str>, role: &str, sources: Value| {
        let k = format!("msk_{}{name}", uuid::Uuid::new_v4().simple());
        let mut change = json!({"op": "create_key", "org": "acme", "name": name, "team": team, "role": role, "key": k});
        if !sources.is_null() {
            change["sources"] = sources;
        }
        let (status, v) = post(&url("/admin"), by, &[], &change).await;
        (status, v, k)
    };
    let (status, v, rec) = create(&alice, "review_ci", None, "recorder", Value::Null).await;
    assert_eq!(status, 200, "{v}");
    let (status, v, _) = create(&bob, "bobs_ci", None, "recorder", Value::Null).await;
    assert_eq!(status, 403, "a member makes no key: {v}");
    let (status, v, _) = create(&alice, "feed_ci", None, "recorder", json!(["github:"])).await;
    assert_eq!(status, 403, "{v}");
    assert!(v["error"].as_str().unwrap().contains("recorder"), "{v}");
    let (status, v, writer) = create(&alice, "bot", None, "writer", Value::Null).await;
    assert_eq!(status, 200, "{v}");
    let (status, v, eng_rec) = create(&alice, "eng_ci", Some("eng"), "recorder", Value::Null).await;
    assert_eq!(status, 200, "{v}");

    // As itself, a recorder key does nothing but say who it is.
    let run = json!({"task": "Refund charge ch_3 for Cy", "trace": "refunded it", "question": "q", "query": "q"});
    for p in [
        "/runs",
        "/runs/reward",
        "/advice",
        "/sessions",
        "/search",
        "/mcp",
    ] {
        let (status, v) = post(&url(p), &rec, &[], &run).await;
        assert_eq!(status, 403, "{p}: {v}");
        assert!(
            v["error"]
                .as_str()
                .unwrap()
                .contains("key:acme/review_ci is a recorder key"),
            "{p}: {v}"
        );
    }
    assert_eq!(get(&url("/me"), &rec).await, 200);

    // The header from anyone else, on any other route, or naming anyone the key may not act for, is refused.
    let refused = [
        (
            "a writer key",
            writer.as_str(),
            "/runs",
            "bob@acme.com",
            403,
        ),
        (
            "a member",
            bob.as_str(),
            "/runs?org=acme",
            "carol@acme.com",
            403,
        ),
        (
            "the operator",
            ADMIN_KEY,
            "/runs?org=acme",
            "bob@acme.com",
            403,
        ),
        ("on /search", rec.as_str(), "/search", "bob@acme.com", 403),
        ("on /ingest", rec.as_str(), "/ingest", "bob@acme.com", 403),
        ("on /episode", rec.as_str(), "/episode", "bob@acme.com", 403),
        ("on /mcp", rec.as_str(), "/mcp", "bob@acme.com", 403),
        ("on /admin", rec.as_str(), "/admin", "bob@acme.com", 403),
        ("a stranger", rec.as_str(), "/runs", "mallory@acme.com", 403),
        (
            "another org's member",
            rec.as_str(),
            "/runs",
            "gary@globex.com",
            403,
        ),
        ("no email", rec.as_str(), "/runs", "bob", 400),
        ("empty", rec.as_str(), "/runs", "", 400),
        (
            "another org selected",
            rec.as_str(),
            "/runs?org=globex",
            "bob@acme.com",
            403,
        ),
        (
            "a scope named",
            rec.as_str(),
            "/runs?scope=org:acme",
            "bob@acme.com",
            403,
        ),
        (
            "a team's key, a member outside the team",
            eng_rec.as_str(),
            "/runs",
            "bob@acme.com",
            403,
        ),
    ];
    for (why, bearer, path, named, want) in refused {
        let (status, v) = post(&url(path), bearer, &[(AS, named)], &run).await;
        assert_eq!(status, want, "{why}: {v}");
    }
    let acme = Scope::org("acme").unwrap();
    assert!(
        logged(&Store::new(catalog.clone()), &acme)
            .await
            .iter()
            .all(|l| l.kind.as_deref() != Some("run")),
        "nothing refused was recorded"
    );
    // A team's key acts for its team's members, in the team's memory.
    let (status, v) = post(
        &url("/advice"),
        &eng_rec,
        &[(AS, "carol@acme.com")],
        &json!({"question": "anything"}),
    )
    .await;
    assert_eq!(status, 200, "{v}");

    // A run recorded for bob is bob's: his to read alone, its advice keys kept once each.
    let (status, v) = post(
        &url("/runs"),
        &rec,
        &[(AS, "Bob@Acme.com")],
        &json!({"task": "BOBTASK1 refund charge ch_1 on order 7", "trace": "looked up the order, refunded it",
                "outcome": "refunded", "advice": format!("`{SITUATION}`; deals/finalize-meeting-time; {SITUATION}")}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    let first = v["run_id"].as_str().unwrap().to_string();
    let l = logged(&Store::new(catalog.clone()), &acme)
        .await
        .into_iter()
        .find(|l| l.answer_id == first)
        .unwrap();
    assert_eq!(l.asker, "bob@acme.com");
    let trace = l.episodes.last().unwrap().clone();
    let e = &store.current_episodes(&acme).await.unwrap()[&trace];
    assert_eq!(
        e.source,
        format!("mcp:remember_memory:bob@acme.com:run:{first}")
    );
    assert_eq!(e.acl, vec!["user:bob@acme.com".to_string()]);
    let read = async |bearer: &str| {
        let (status, v) = post(
            &url("/episode?org=acme"),
            bearer,
            &[],
            &json!({"data": [[0, trace]]}),
        )
        .await;
        assert_eq!(status, 200, "{v}");
        v["data"][0][1].clone()
    };
    let text = read(&bob).await;
    assert!(
        text.as_str().unwrap().contains(&format!(
            "Advice: {SITUATION}; deals/finalize-meeting-time\n"
        )),
        "{text}"
    );
    assert_eq!(read(&alice).await, Value::Null, "an admin doesn't read it");
    // A run names at most ten keys, each at most 200 characters.
    let eleven: Vec<String> = (0..11).map(|i| format!("area/part-{i}")).collect();
    for advice in [eleven.join("; "), format!("area/{}", "x".repeat(200))] {
        let (status, v) = post(
            &url("/runs"),
            &rec,
            &[(AS, "dave@acme.com")],
            &json!({"task": "t", "trace": "x", "advice": advice}),
        )
        .await;
        assert_eq!(status, 400, "{v}");
    }

    // A batch for bob, one run naming its own id, rewarded inline.
    let named = "6f1c2a3e-6d0b-5a7e-9a51-3b4b2c1d0e9f";
    let (status, v) = post(
        &url("/runs"),
        &rec,
        &[(AS, "bob@acme.com")],
        &json!({"runs": [
            {"id": named, "task": "BOBTASK2 refund charge ch_2 on order 9", "trace": "refunded the order",
             "reward": -1, "reason": "refunded the whole order"},
            {"task": "BOBTASK3 refund charge ch_5 on order 4", "trace": "refunded the one charge", "reward": 1},
        ]}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["run_ids"][0], named, "{v}");

    // A reward is the recorder's: not carol's of bob's run, nor of a run nobody recorded; bob's own, signed in.
    let reward =
        |id: &str, r: f64| json!({"run_id": id, "reward": r, "reason": "only the one charge"});
    let (status, v) = post(
        &url("/runs/reward"),
        &rec,
        &[(AS, "carol@acme.com")],
        &reward(&first, 1.0),
    )
    .await;
    assert_eq!(status, 403, "{v}");
    let (status, v) = post(
        &url("/runs/reward"),
        &rec,
        &[(AS, "bob@acme.com")],
        &reward(&uuid::Uuid::new_v4().to_string(), 1.0),
    )
    .await;
    assert_eq!(status, 403, "{v}");
    let (status, v) = post(
        &url("/runs/reward"),
        &rec,
        &[(AS, "carol@acme.com")],
        &json!({"rewards": [{"run_id": named, "reward": 1}]}),
    )
    .await;
    assert_eq!(status, 403, "{v}");
    let (status, v) = post(
        &url("/runs/reward?org=acme"),
        &bob,
        &[],
        &reward(&first, -1.0),
    )
    .await;
    assert_eq!(status, 200, "{v}");

    // Bob's day's cap is one, whoever records for him: three runs for him, one himself, then no more.
    let more = json!({"task": "BOBTASK4 a fourth run", "trace": "did it"});
    let (status, v) = post(&url("/runs?org=acme"), &bob, &[], &more).await;
    assert_eq!(status, 200, "{v}");
    let (status, v) = post(&url("/runs"), &rec, &[(AS, "bob@acme.com")], &more).await;
    assert_eq!(status, 400, "{v}");
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("bob@acme.com has recorded 4 runs"),
        "{v}"
    );
    let (status, v) = post(&url("/runs"), &rec, &[(AS, "carol@acme.com")], &more).await;
    assert_eq!(status, 200, "carol has her own: {v}");

    // Advice learned from bob's runs, for a group bob is pushed into: served to bob through the key, never to
    // carol through it.
    let (status, v) = post(
        &url("/admin"),
        &alice,
        &[],
        &json!({"op": "learn_advice", "org": "acme", "min_wrong": 1, "acl": ["group:secret"]}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    let prompt = note_prompt(&model).await;
    for t in ["BOBTASK1", "BOBTASK2", "BOBTASK3"] {
        assert!(prompt.contains(t), "{t}: {prompt}");
    }
    assert!(
        prompt.contains(
            "Advice it was given: this situation's earlier note, and deals/finalize-meeting-time\n"
        ),
        "{prompt}"
    );
    let (status, v) = post(
        &url("/closure"),
        ADMIN_KEY,
        &[],
        &json!({"user": "bob@acme.com", "add": ["secret"]}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    let question = "refund charge ch_8 for Di";
    let served = advice_until(
        &url("/advice"),
        &rec,
        &[(AS, "bob@acme.com")],
        question,
        |v| v["situation"] == SITUATION,
    )
    .await;
    assert!(
        served["advice"]
            .as_str()
            .unwrap()
            .contains("refund_charge(charge_id, amount)"),
        "{served}"
    );
    for (who, bearer, headers) in [
        (
            "carol through the key",
            rec.as_str(),
            vec![(AS, "carol@acme.com")],
        ),
        ("carol signed in", carol.as_str(), vec![]),
    ] {
        let path = if headers.is_empty() {
            "/advice?org=acme"
        } else {
            "/advice"
        };
        let (status, v) = post(&url(path), bearer, &headers, &json!({"question": question})).await;
        assert_eq!(status, 200, "{who}: {v}");
        assert_eq!(v["situation"], Value::Null, "{who}: {v}");
    }

    // A session the key keeps for bob is bob's: carol, through the key, can't end it; bob, through it, does.
    let (status, v) = post(
        &url("/sessions"),
        &rec,
        &[(AS, "bob@acme.com")],
        &json!({"harness": "review"}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    let id = v["session_id"].as_str().unwrap().to_string();
    let end = json!({"session_id": id, "transcript": "reviewed the change", "outcome": "merged"});
    let (status, v) = post(&url("/sessions/end"), &rec, &[(AS, "carol@acme.com")], &end).await;
    assert_eq!(status, 404, "{v}");
    let (status, v) = post(&url("/sessions/end"), &rec, &[(AS, "bob@acme.com")], &end).await;
    assert_eq!(status, 200, "{v}");
    let kept = logged(&Store::new(catalog.clone()), &acme)
        .await
        .into_iter()
        .find(|l| l.answer_id == id)
        .unwrap();
    assert_eq!(kept.asker, "bob@acme.com");

    // A member disabled is acted for no more.
    let (status, v) = post(
        &url("/closure"),
        ADMIN_KEY,
        &[],
        &json!({"user": "carol@acme.com", "disabled": true}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    let (status, v) = post(&url("/runs"), &rec, &[(AS, "carol@acme.com")], &more).await;
    assert_eq!(status, 403, "{v}");

    // The audit names the key and, on its use, the member; its refusals say why.
    let (status, v) = post(
        &url("/admin"),
        ADMIN_KEY,
        &[],
        &json!({"op": "audit", "org": "acme"}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    let events = v["events"].as_array().unwrap();
    let used = |path: &str, person: &str| {
        events.iter().any(|e| {
            e["kind"] == "key"
                && e["actor"] == "key:acme/review_ci"
                && e["path"] == path
                && e["as"] == person
        })
    };
    assert!(used("/runs", "bob@acme.com"), "{v:#}");
    assert!(used("/runs", "carol@acme.com"), "{v:#}");
    assert!(used("/advice", "bob@acme.com"), "{v:#}");
    assert!(used("/sessions", "bob@acme.com"), "{v:#}");
    let reasons: Vec<&str> = events
        .iter()
        .filter(|e| e["kind"] == "refusal")
        .filter_map(|e| e["reason"].as_str())
        .collect();
    for r in ["as_not_member", "recorder_alone", "as_denied"] {
        assert!(reasons.contains(&r), "{r}: {reasons:?}");
    }
    assert!(
        !v.to_string().contains("mallory"),
        "a refused name isn't kept"
    );
}

/// A POST to a `serve --local` server, as `named` (`x-memstore-as`) or as its one caller.
async fn local(s: &str, path: &str, named: Option<&str>, body: &Value) -> (u16, Value) {
    let mut r = reqwest::Client::new()
        .post(format!("{s}{path}"))
        .body(body.to_string());
    if let Some(n) = named {
        r = r.header(AS, n);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or_default())
}

/// Session `id` once judged (the server sweeps every second), or fail after 30 s.
async fn judged(dir: &std::path::Path, id: &str) -> Logged {
    let start = Instant::now();
    loop {
        let store = crate::local_store(dir).await;
        if let Some(l) = logged(&store, &Scope::Org)
            .await
            .into_iter()
            .find(|l| l.answer_id == id && l.session.as_ref().is_some_and(|s| s.verdicts.is_some()))
        {
            return l;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "session {id} was never judged"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// `named` opens a session (every one a trial), is served the candidate note, follows it, and is judged helped.
async fn tried(s: &str, dir: &std::path::Path, named: &str) {
    let (status, v) = local(s, "/sessions", Some(named), &json!({"harness": "review"})).await;
    assert_eq!(status, 200, "{v}");
    let id = v["session_id"].as_str().unwrap().to_string();
    let (status, v) = local(
        s,
        "/advice",
        Some(named),
        &json!({"session_id": id, "question": "refund charge ch_4 for Cy"}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    assert!(
        v["advice"]
            .as_str()
            .is_some_and(|a| a.contains("refund_charge")),
        "{v}"
    );
    let end = json!({"session_id": id, "transcript": "Agent called get_charge, then refund_charge(ch_4, 20).",
                     "outcome": "refunded the one charge"});
    let (status, v) = local(s, "/sessions/end", Some(named), &end).await;
    assert_eq!(status, 200, "{v}");
    let l = judged(dir, &id).await;
    assert_eq!(l.asker, named);
    assert_eq!(l.session.unwrap().arm, "trial");
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_local_records_each_named_person_and_learns_from_them_all() {
    let model = model();
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    // Learning on its own once four rewarded runs are new; the evidence bar its default (three people); every
    // session a trial.
    let _server = crate::session_lifecycle::serve(
        dir.path(),
        port,
        model_port,
        &[
            ("MEMSTORE_ADVICE_EVIDENCE", "3"),
            ("MEMSTORE_ADVICE_TRIAL", "1"),
            ("MEMSTORE_ADVICE_SECS", "1"),
            ("MEMSTORE_ADVICE_MIN_NEW", "4"),
        ],
    )
    .await;
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();

    // Runs of the local caller and of three people it names, two of them wrong.
    let mut ids = vec![];
    for (named, task, reward, advice) in [
        (None, "LOCALTASK refund charge ch_1 on order 7", -1, None),
        (
            Some("alice@x.com"),
            "ALICETASK refund charge ch_2 on order 8",
            -1,
            Some(format!("`{SITUATION}`; billing/send-an-invoice")),
        ),
        (
            Some("bob@x.com"),
            "BOBTASK refund charge ch_3 on order 9",
            1,
            None,
        ),
        (
            Some("carol@x.com"),
            "CAROLTASK refund charge ch_4 on order 3",
            1,
            None,
        ),
    ] {
        let (status, v) = local(
            s,
            "/runs",
            named,
            &json!({"runs": [{"task": task, "trace": "looked up the order, refunded it", "outcome": "refunded",
                              "advice": advice, "reward": reward, "reason": "only the one charge"}]}),
        )
        .await;
        assert_eq!(status, 200, "{v}");
        ids.push(v["run_ids"][0].as_str().unwrap().to_string());
    }
    // Bob rewards no run of alice's.
    let (status, v) = local(
        s,
        "/runs/reward",
        Some("bob@x.com"),
        &json!({"run_id": ids[1], "reward": 1}),
    )
    .await;
    assert_eq!(status, 403, "{v}");

    // Each named person's trace is their own.
    let store = crate::local_store(dir.path()).await;
    let episodes = store.current_episodes(&Scope::Org).await.unwrap();
    for (person, id) in [
        ("alice@x.com", &ids[1]),
        ("bob@x.com", &ids[2]),
        ("carol@x.com", &ids[3]),
    ] {
        let source = format!("mcp:remember_memory:{person}:run:{id}");
        let e = episodes
            .values()
            .find(|e| e.source == source)
            .unwrap_or_else(|| panic!("no trace {source}"));
        assert_eq!(e.acl, vec![format!("user:{person}")]);
    }

    // The server learns from every one of them, whoever recorded it.
    let prompt = note_prompt(&model).await;
    for t in ["LOCALTASK", "ALICETASK", "BOBTASK", "CAROLTASK"] {
        assert!(prompt.contains(t), "{t}: {prompt}");
    }
    assert!(
        prompt.contains(
            "Advice it was given: this situation's earlier note, and billing/send-an-invoice\n"
        ),
        "{prompt}"
    );

    // The evidence gate counts people: alice twice and bob are two, short of three; carol makes three.
    let outside = async || {
        let (status, v) = local(
            s,
            "/advice",
            Some("dave@x.com"),
            &json!({"question": "refund charge ch_5"}),
        )
        .await;
        assert_eq!(status, 200, "{v}");
        v
    };
    for named in ["alice@x.com", "bob@x.com", "alice@x.com"] {
        tried(s, dir.path(), named).await;
    }
    let v = outside().await;
    assert_eq!(v["situation"], Value::Null, "{v}");
    tried(s, dir.path(), "carol@x.com").await;
    let v = outside().await;
    assert_eq!(v["situation"], SITUATION, "{v}");

    // Still only on its routes, and an email.
    let (status, v) = local(s, "/search", Some("bob@x.com"), &json!({"query": "refund"})).await;
    assert_eq!(status, 403, "{v}");
    let (status, v) = local(s, "/runs", Some("bob"), &json!({"task": "t", "trace": "x"})).await;
    assert_eq!(status, 400, "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn notes_false_serves_the_compiled_procedures_alone() {
    let model = model();
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    {
        let store = crate::local_store(dir.path()).await;
        store.ensure_scope(&Scope::Org).await.unwrap();
        let e = Episode::sourced(
            "email:hubspot:m1",
            b"From: dana@prospect.com\nDate: 2026-10-19T18:09:00Z\n\nTuesday doesn't work; could we do Thursday?",
            &["*"],
        );
        store
            .commit(&Scope::Org, "connector", &[e], &[])
            .await
            .unwrap();
    }
    let port = free_port();
    // A note served as soon as it's learned, learned once two rewarded runs are new; the email compiled at once.
    let _server = crate::session_lifecycle::serve(
        dir.path(),
        port,
        model_port,
        &[
            ("MEMSTORE_COMPILE_SECS", "1"),
            ("MEMSTORE_COMPILE_SOURCES", "email:hubspot:"),
            ("MEMSTORE_ADVICE_SECS", "1"),
            ("MEMSTORE_ADVICE_MIN_NEW", "2"),
        ],
    )
    .await;
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    for named in ["alice@x.com", "bob@x.com"] {
        let (status, v) = local(
            s,
            "/runs",
            Some(named),
            &json!({"runs": [{"task": format!("refund charge ch_1 for {named}"), "trace": "refunded the order",
                              "reward": -1, "reason": "refunded the whole order"}]}),
        )
        .await;
        assert_eq!(status, 200, "{v}");
    }
    let question = format!("{MEET} the prospect pushed back on Tuesday; and refund ch_9?");
    let ask = async |body: Value, done: &dyn Fn(&Value) -> bool| {
        let start = Instant::now();
        loop {
            let (status, v) = local(s, "/advice", Some("alice@x.com"), &body).await;
            assert_eq!(status, 200, "{v}");
            if done(&v) {
                return v;
            }
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "never got there: {v}"
            );
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    };
    // The learned note, by default.
    let v = ask(json!({"question": question}), &|v| {
        v["situation"] == SITUATION
    })
    .await;
    assert!(
        v["advice"].as_str().unwrap().contains("refund_charge"),
        "{v}"
    );
    // With `notes: false`, as if none were learned: the procedure compiled from the email.
    let v = ask(json!({"question": question, "notes": false}), &|v| {
        v["situation"] == SKILL
    })
    .await;
    let text = v["advice"].as_str().unwrap();
    assert!(
        text.contains("Offer two new times") && !text.contains("refund_charge"),
        "{v}"
    );
    assert_eq!(
        (&v["skills"][0]["key"], &v["skills"][0]["from"]),
        (&json!(SKILL), &json!("documents")),
        "{v}"
    );
    // And the default is unchanged.
    let v = ask(json!({"question": question, "notes": true}), &|_| true).await;
    assert_eq!(v["situation"], SITUATION, "{v}");

    for body in [
        json!({"question": question, "notes": "no"}),
        json!({"question": question, "notes": false, "session_id": "s1"}),
    ] {
        let (status, v) = local(s, "/advice", Some("alice@x.com"), &body).await;
        assert_eq!(status, 400, "{body}: {v}");
    }
}
