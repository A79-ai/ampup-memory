//! One person's own learned advice (`advice::Space::mine`) is theirs alone, and goes when they do:
//! - learned from the runs they asked only, it is served to them at once (no evidence bar), under a `mine:` key;
//! - another person, asking as themselves or for their space, is served none of it and can list none of its documents,
//!   and the team's advice (never learned here) offers them nothing from it either;
//! - forgetting the person deletes it (`offboarding`'s path, `Store::forget_in`): their map and notes are gone
//!   for everyone, and the engine's own read of the map finds none;
//! - `serve --local`'s one caller, whom no `user:` entry can name, has its own advice kept to the groups its runs
//!   and sessions are: served to that caller, never to a caller of other groups nor to a person, and never written
//!   for anyone when there is nothing to keep it to.

use memstore::advice::{Format, Serving, Space};
use memstore::extract;
use memstore::people::directory::{self, Actor, Change, Settings};
use memstore::{Principal, Scope, Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A model API (OpenAI-compatible) that sorts every task into one situation, writes one note, and routes to it.
pub(crate) async fn model() -> String {
    stub(answer).await
}

/// A model API (OpenAI-compatible) answering each prompt with `answer`'s reply to it.
async fn stub(answer: fn(&str) -> String) -> String {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        loop {
            let (mut conn, _) = listener.accept().await.unwrap();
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
                let req: serde_json::Value =
                    serde_json::from_slice(&buf[start..start + len]).unwrap();
                let prompt = req["messages"][0]["content"].as_str().unwrap();
                let reply = answer(prompt);
                let body = serde_json::json!({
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
    url
}

/// [`model`]'s answers: every task sorted into one situation, one note citing every run shown, routed to.
fn answer(prompt: &str) -> String {
    if prompt.starts_with("You keep the map") {
        let tasks: Vec<&str> = prompt
            .lines()
            .filter_map(|l| l.split_once(": ").map(|(h, _)| h))
            .filter(|h| {
                h.len() > 1 && h.starts_with('T') && h[1..].bytes().all(|b| b.is_ascii_digit())
            })
            .collect();
        serde_json::json!({"map": {"work": {"description": "d", "situations": {"do-it": {"when": "any task"}}}},
            "assign": tasks.iter().map(|t| (t.to_string(), serde_json::json!(["work", "do-it"]))).collect::<serde_json::Map<_, _>>()})
        .to_string()
    } else if prompt.starts_with("You write advice") {
        format!(
            "# Advice\n\n## When\nany task\n\n## Steps\n1. [how-to] check first (runs: {})\n\n## Pitfalls\nskipping the check\n",
            // Every run shown cited: the lesson rests on all of their people.
            (1..=40)
                .map(|n| format!("R{n}"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    } else if prompt.contains("Is the advice for this very task") {
        // Whether routed advice fits the request: it does.
        "yes".to_string()
    } else if prompt.contains("Which one line is the kind of task") {
        "`work/do-it`".to_string()
    } else {
        "{}".to_string()
    }
}

#[tokio::test]
async fn a_persons_own_advice_is_theirs_alone_and_goes_when_they_do() {
    if !crate::own_process(
        "personal_advice::a_persons_own_advice_is_theirs_alone_and_goes_when_they_do",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let url = model().await;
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
    let (alice, bob) = (Principal::new("alice", &[]), Principal::new("bob", &[]));
    let run = |n: usize| {
        serde_json::json!({"task": format!("Rank the top accounts by churn risk for week {n}"),
            "trace": format!("step {n}: queried the table"), "outcome": "done",
            "reward": if n.is_multiple_of(3) { 1 } else { -1 }, "reason": "checked against the report"})
    };
    let runs: Vec<_> = (0..9).map(run).collect();
    memstore::runs::load(&store, &scope, Some(&alice), &[], &runs)
        .await
        .unwrap();
    // Bob asked runs too, none of them in alice's space.
    let theirs: Vec<_> = (20..23).map(run).collect();
    memstore::runs::load(&store, &scope, Some(&bob), &[], &theirs)
        .await
        .unwrap();

    let mine = Space::mine("alice");
    let done = memstore::advice::learn_in(&store, &scope, &ex, &[], 3, &mine)
        .await
        .unwrap();
    assert_eq!(done.runs, 9, "alice's runs only: {done:?}");

    let serving = Serving {
        format: Format::Notes,
        max_chars: None,
        procedures: false,
        skills: Default::default(),
    };
    let session = store.pin(&scope, memstore::MAIN).await.unwrap();
    let ask = |who: &Principal, space: Space| {
        let (session, store, ex) = (&session, &store, &ex);
        let who = who.clone();
        async move {
            memstore::advice::get_in(
                session,
                store,
                &who,
                ex,
                "rank accounts by churn",
                serving,
                None,
                &space,
            )
            .await
            .unwrap()
        }
    };

    // Alice is served her own note, at once, under a key marked as hers.
    let got = ask(&alice, mine.clone())
        .await
        .expect("alice is served her own advice");
    assert_eq!(got.key, "mine:work/do-it");
    assert!(got.note && got.text.contains("check first"));
    assert_eq!(got.skills[0].key, "mine:work/do-it");

    // Bob is served none of it: not for his own space, not asking for hers, and not from the team's.
    assert!(ask(&bob, Space::mine("bob")).await.is_none());
    assert!(ask(&bob, mine.clone()).await.is_none());
    let team = memstore::advice::get(
        &session,
        &store,
        &bob,
        &ex,
        "rank accounts by churn",
        serving,
        None,
    )
    .await
    .unwrap();
    assert!(
        team.is_none(),
        "the team's advice was never learned: {team:?}"
    );
    assert!(
        session
            .documents(&bob, memstore::advice::MINE, None)
            .is_empty()
    );
    assert!(
        session
            .documents(&bob, memstore::advice::PREFIX, None)
            .is_empty()
    );
    let hers = session.documents(&alice, memstore::advice::MINE, None);
    assert!(
        hers.iter().any(|k| k == &mine.note("work/do-it")),
        "alice lists her note: {hers:?}"
    );

    // The judge reads a session's served note from the person's own space.
    assert_eq!(
        Space::served("alice", "mine:work/do-it"),
        mine.note("work/do-it")
    );
    assert_eq!(Space::served("alice", "work/do-it"), "advice/work/do-it");
    // Ids are as an ACL entry names them: an email folds case, any other id is exact, so ids that differ only
    // in case are two people's spaces.
    assert_eq!(
        Space::mine("Amy@X.com").note("k"),
        Space::mine("amy@x.com").note("k")
    );
    assert_ne!(Space::mine("Bob").note("k"), Space::mine("bob").note("k"));

    // Forgetting alice deletes it; nobody, alice included, reads any of it afterwards.
    store.forget_in(&scope.namespace(), "alice").await.unwrap();
    let session = store.pin(&scope, memstore::MAIN).await.unwrap();
    assert!(
        session
            .documents(&alice, memstore::advice::MINE, None)
            .is_empty(),
        "alice's advice survived her being forgotten"
    );
    assert!(
        session
            .engine_document(&store, &mine.map())
            .await
            .unwrap()
            .is_none(),
        "the engine still reads alice's map"
    );
}

#[tokio::test]
async fn the_local_callers_own_advice_is_kept_to_its_groups() {
    if !crate::own_process("personal_advice::the_local_callers_own_advice_is_kept_to_its_groups") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let url = model().await;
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
    // As `serve --local` keeps them: the one caller's runs, readable by its groups.
    let local_groups = vec!["local".to_string()];
    let runs: Vec<_> = (0..9)
        .map(|n| {
            serde_json::json!({"task": format!("Rank the top accounts by churn risk for week {n}"),
                "trace": format!("step {n}: queried the table"), "outcome": "done",
                "reward": if n % 3 == 0 { 1 } else { -1 }, "reason": "checked against the report"})
        })
        .collect();
    memstore::runs::load(&store, &scope, None, &local_groups, &runs)
        .await
        .unwrap();
    let caller = "service caller";

    // Nothing to keep it to: refused, nothing written for anyone.
    let unkept =
        memstore::advice::learn_in(&store, &scope, &ex, &[], 3, &Space::mine(caller)).await;
    assert!(
        unkept.is_err(),
        "a space no ACL entry names was written: {unkept:?}"
    );
    let session = store.pin(&scope, memstore::MAIN).await.unwrap();
    assert!(
        session
            .engine_document(&store, &Space::mine(caller).map())
            .await
            .unwrap()
            .is_none(),
        "a map was written for a caller no ACL entry names"
    );

    let kept = Space::mine_kept_to(caller, &["group:local".to_string()]);
    let done = memstore::advice::learn_in(&store, &scope, &ex, &[], 3, &kept)
        .await
        .unwrap();
    assert_eq!(done.runs, 9, "the local caller's runs: {done:?}");

    let serving = Serving {
        format: Format::Notes,
        max_chars: None,
        procedures: false,
        skills: Default::default(),
    };
    let session = store.pin(&scope, memstore::MAIN).await.unwrap();
    let ask = |who: Principal| {
        let (session, store, ex) = (&session, &store, &ex);
        async move {
            memstore::advice::get_in(
                session,
                store,
                &who,
                ex,
                "rank accounts by churn",
                serving,
                None,
                // As the server finds a caller's own space: by its id alone.
                &Space::mine(who.user()),
            )
            .await
            .unwrap()
        }
    };

    // The local caller, reading as its groups, is served its own note.
    let got = ask(Principal::new(caller, &["local"]))
        .await
        .expect("the local caller is served its own advice");
    assert_eq!(got.key, "mine:work/do-it");
    // The same id reading as other groups (a keyed caller's) or none, and a person outside those groups, are served
    // none and list none of it: it is kept to exactly the groups the caller's runs are.
    for who in [
        Principal::new(caller, &["other"]),
        Principal::new(caller, &[]),
        Principal::new("alice", &["other"]),
    ] {
        assert!(
            ask(who.clone()).await.is_none(),
            "{who:?} was served the local caller's advice"
        );
        assert!(
            session
                .documents(&who, memstore::advice::MINE, None)
                .is_empty(),
            "{who:?} lists the local caller's advice"
        );
    }
}

/// The server's timer round learns the team's advice and each person's own in one pass, neither starving the other
/// (the team's learn marks every run it saw as tried).
#[tokio::test]
async fn a_round_learns_the_team_and_each_person_apart() {
    if !crate::own_process("personal_advice::a_round_learns_the_team_and_each_person_apart") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let url = model().await;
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
    let alice = Principal::new("alice", &[]);
    let runs: Vec<_> = (0..12usize)
        .map(|n| {
            serde_json::json!({"task": format!("Rank the top accounts by churn risk for week {n}"),
                "trace": format!("step {n}: queried the table"), "outcome": "done",
                "reward": if n.is_multiple_of(3) { 1 } else { -1 }, "reason": "checked"})
        })
        .collect();
    memstore::runs::load(&store, &scope, Some(&alice), &[], &runs)
        .await
        .unwrap();
    let mut tried = std::collections::BTreeSet::new();
    let done = memstore::advice_loop::round(&store, &scope, &ex, None, &mut tried)
        .await
        .unwrap();
    // All 12 runs are alice's: the team's map is learned, but no team note comes of one person's traces.
    let team = done.learned.as_ref().expect("the team's map is learned");
    assert_eq!(team.notes, 0, "{done:?}");
    assert_eq!(team.few_people, 1, "{done:?}");
    assert_eq!(done.personal, 1, "and alice's own: {done:?}");
    let session = store.pin(&scope, memstore::MAIN).await.unwrap();
    assert!(
        session
            .documents(&alice, memstore::advice::PREFIX, None)
            .iter()
            .all(|k| !k.contains("do-it")),
        "a team note was written from one person's runs"
    );
    assert!(
        !session
            .documents(&alice, memstore::advice::MINE, None)
            .is_empty()
    );
    assert!(
        session
            .documents(&Principal::new("bob", &[]), memstore::advice::MINE, None)
            .is_empty()
    );
}

/// A team note is written only from the runs of at least `advice_learn_people` (default 2, never below 2) people,
/// whatever the serving bar, so none holds one person's private traces; and a note whose people have since been
/// forgotten is taken out of the map.
#[tokio::test]
async fn a_team_note_needs_runs_from_enough_people() {
    use memstore::advice::{Format, Serving};
    if !crate::own_process("personal_advice::a_team_note_needs_runs_from_enough_people") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let url = model().await;
    unsafe {
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
    }
    let store = crate::local_store(&dir.path().join("store")).await;
    let ex = extract::Extractor::from_env().unwrap().unwrap();
    let scope = Scope::org("acme").unwrap();
    // Every note is served (an evidence bar of 0) and learning is set to a single person.
    let operator = Actor {
        user: "ops".into(),
        superuser: true,
        ..Actor::default()
    };
    for c in [
        Change::CreateOrg {
            org: "acme".into(),
            admin: Some("alice".into()),
            auth0_org: None,
        },
        Change::SetSettings {
            org: "acme".into(),
            team: None,
            settings: Settings {
                advice_evidence: Some(0),
                advice_learn_people: Some(1),
                ..Settings::default()
            },
            from_proposal: false,
        },
    ] {
        directory::apply(&store, &operator, &c).await.unwrap();
    }
    store.ensure_scope(&scope).await.unwrap();
    let people: Vec<Principal> = ["alice", "bob", "carol"]
        .iter()
        .map(|p| Principal::new(p, &[]))
        .collect();
    let record = |who: &Principal, from: usize| {
        let runs: Vec<_> = (from..from + 5)
            .map(|n| {
                serde_json::json!({"task": format!("Rank the top accounts by churn risk for week {n}"),
                    "trace": format!("step {n}: queried the table"), "outcome": "done",
                    "reward": if n % 5 == 0 { 1 } else { -1 }, "reason": "checked"})
            })
            .collect();
        let (store, scope, who) = (&store, &scope, who.clone());
        async move {
            memstore::runs::load(store, scope, Some(&who), &[], &runs)
                .await
                .unwrap();
        }
    };
    let everyone = ["*".to_string()];
    let serving = Serving {
        format: Format::Notes,
        max_chars: None,
        procedures: false,
        skills: Default::default(),
    };
    let dave = Principal::new("dave", &[]);
    let asks = |dave: &Principal| {
        let (store, ex, scope, dave) = (&store, &ex, &scope, dave.clone());
        async move {
            let session = store.pin(scope, memstore::MAIN).await.unwrap();
            memstore::advice::get(
                &session,
                store,
                &dave,
                ex,
                "rank accounts by churn",
                serving,
                None,
            )
            .await
            .unwrap()
        }
    };

    // One person's runs: no team note, whatever the org set: a team note never rests on fewer than two.
    record(&people[0], 0).await;
    let done = memstore::advice::learn(&store, &scope, &ex, &everyone, 3)
        .await
        .unwrap();
    assert_eq!((done.notes, done.few_people), (0, 1), "{done:?}");
    assert!(asks(&dave).await.is_none());

    // Three people's: the note is written, and readable by the team.
    record(&people[1], 100).await;
    record(&people[2], 200).await;
    let done = memstore::advice::learn(&store, &scope, &ex, &everyone, 3)
        .await
        .unwrap();
    assert_eq!((done.notes, done.few_people), (1, 0), "{done:?}");
    let got = asks(&dave).await.expect("the team's note is served");
    assert_eq!(got.key, "work/do-it");

    // Two of them forgotten: the note is taken out of the map, whatever it was written from.
    for gone in ["bob", "carol"] {
        store.forget_in(&scope.namespace(), gone).await.unwrap();
    }
    let done = memstore::advice::learn(&store, &scope, &ex, &everyone, 3)
        .await
        .unwrap();
    assert_eq!((done.notes, done.few_people), (0, 1), "{done:?}");
    assert!(
        asks(&dave).await.is_none(),
        "a note written from people since forgotten is still served"
    );

    // Written again from three people, then every one of them forgotten: no situation is left, and the note goes.
    record(&people[1], 300).await;
    record(&people[2], 400).await;
    record(&people[0], 500).await;
    let done = memstore::advice::learn(&store, &scope, &ex, &everyone, 3)
        .await
        .unwrap();
    assert_eq!(done.notes, 1, "{done:?}");
    assert!(asks(&dave).await.is_some());
    for gone in ["alice", "bob", "carol"] {
        store.forget_in(&scope.namespace(), gone).await.unwrap();
    }
    memstore::advice::learn(&store, &scope, &ex, &everyone, 3)
        .await
        .unwrap();
    assert!(
        asks(&dave).await.is_none(),
        "a note whose every run was forgotten is still served"
    );
}

/// [`stub`]'s answers for promotion: each person's own note holds the step everyone's does and one of their own (the
/// runs it was written from name whose they are); the team's note, promoted from them, cites the shared step to both
/// people's notes and the own step to one.
fn promoting(prompt: &str) -> String {
    if prompt.contains("people's own notes already hold") {
        PROMOTED.lock().unwrap().push(prompt.to_string());
        return "# Advice\n\n## When\nany task\n\n## Steps\n1. [how-to] check the churn table first (runs: R1, R2)\n\
                2. [how-to] the step only one person takes (runs: R1)\n\n## Pitfalls\n- [pitfall] skipping the check \
                (runs: R1, R2)\n"
            .to_string();
    }
    if prompt.starts_with("You write advice") {
        let who = ["alice", "bob"]
            .into_iter()
            .find(|p| prompt.contains(&format!("({p})")))
            .unwrap_or("someone");
        return format!(
            "# Advice\n\n## When\nany task\n\n## Steps\n1. [how-to] check the churn table first (runs: R1)\n\
             2. [how-to] the step only {who} takes (runs: R1)\n\n## Pitfalls\n- [pitfall] skipping the check (runs: R1)\n"
        );
    }
    answer(prompt)
}

/// The prompts the team's notes were promoted with.
static PROMOTED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(vec![]);

/// Where the team's notes are promoted from people's own (`AMPUP_MEMORY_ADVICE_TEAM=promote`), what reaches the team
/// is what enough people's own notes say: the promotion reads people's notes, never their runs' traces, and an item
/// cited to fewer than `advice_learn_people` people's notes is dropped however the model cites it, so one person's
/// own advice never reaches everyone.
#[tokio::test]
async fn a_promoted_team_note_holds_only_what_enough_peoples_notes_say() {
    if !crate::own_process(
        "personal_advice::a_promoted_team_note_holds_only_what_enough_peoples_notes_say",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let url = stub(promoting).await;
    unsafe {
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
        std::env::set_var("AMPUP_MEMORY_ADVICE_TEAM", "promote");
    }
    let store = crate::local_store(&dir.path().join("store")).await;
    let ex = extract::Extractor::from_env().unwrap().unwrap();
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();
    for (who, from) in [("alice", 0usize), ("bob", 100)] {
        let runs: Vec<_> = (from..from + 5)
            .map(|n| {
                serde_json::json!({"task": format!("Rank the top accounts by churn risk for week {n} ({who})"),
                    "trace": format!("step {n}: queried the table"), "outcome": "done",
                    "reward": if n % 5 == 0 { 1 } else { -1 }, "reason": "checked"})
            })
            .collect();
        let p = Principal::new(who, &[]);
        memstore::runs::load(&store, &scope, Some(&p), &[], &runs)
            .await
            .unwrap();
        let own = memstore::advice::learn_in(&store, &scope, &ex, &[], 3, &Space::mine(who))
            .await
            .unwrap();
        assert_eq!(own.notes, 1, "{who}'s own note: {own:?}");
    }

    let everyone = ["*".to_string()];
    let done = memstore::advice::learn(&store, &scope, &ex, &everyone, 3)
        .await
        .unwrap();
    assert_eq!(done.notes, 1, "{done:?}");
    let prompts = PROMOTED.lock().unwrap().clone();
    assert_eq!(prompts.len(), 1, "one team note, promoted once");
    assert!(
        prompts[0].contains("the step only alice takes")
            && prompts[0].contains("the step only bob takes"),
        "both people's own notes were read"
    );
    assert!(
        !prompts[0].contains("queried the table"),
        "the promotion read a run's trace, not a person's note"
    );

    let dave = Principal::new("dave", &[]);
    let session = store.pin(&scope, memstore::MAIN).await.unwrap();
    let (_, _, body) = session
        .document(&store, &dave, &Space::team().note("work/do-it"), None)
        .await
        .unwrap()
        .expect("the team's note is readable by the team");
    let note = String::from_utf8_lossy(&body);
    assert!(note.contains("check the churn table first"), "{note}");
    assert!(
        !note.contains("the step only one person takes"),
        "an item one person's note says reached the team: {note}"
    );
    unsafe { std::env::remove_var("AMPUP_MEMORY_ADVICE_TEAM") };
}

/// What [`quoting`] was asked.
static PROMPTS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(vec![]);

/// [`answer`], its note saying again what of the runs it was shown is planted there.
fn quoting(prompt: &str) -> String {
    PROMPTS.lock().unwrap().push(prompt.to_string());
    let note = answer(prompt);
    match prompt.starts_with("You write advice") && prompt.contains("xforgotten") {
        true => note.replace("check first", "check xforgotten first"),
        false => note,
    }
}

/// A note written from a run its person forgets while the learn is under way isn't kept: the next learn writes it from
/// what is left. Nor is a model asked for an account of that run's whole trace, longer than the note's writer is shown,
/// nor shown one forgotten before, on a server whose tables are from before that.
#[tokio::test(flavor = "multi_thread")]
async fn a_note_written_from_what_was_forgotten_meanwhile_is_not_kept() {
    if !crate::own_process(
        "personal_advice::a_note_written_from_what_was_forgotten_meanwhile_is_not_kept",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let url = stub(quoting).await;
    let (gated, mut calls) = crate::offboarding::gate(&url).await;
    // SAFETY: this test runs in a process of its own (`own_process`), before any store.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &gated);
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
        std::env::set_var("AMPUP_MEMORY_DECIDE", "off");
        std::env::set_var("AMPUP_MEMORY_ADVICE_EVIDENCE", "0");
    }
    let store = crate::local_store(&dir.path().join("store")).await;
    let ex = extract::Extractor::from_env().unwrap().unwrap();
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();
    for (i, who) in ["alice", "bob", "carol"].into_iter().enumerate() {
        let runs: Vec<_> = (0..4)
            .map(|n| {
                // Two are longer than the note's writer is shown: read whole on their own, from their start.
                let long =
                    |start: &str, end: &str| format!("{start} {} {end}", "read a row,".repeat(400));
                let tag = match (i, n) {
                    (0, 1) => long("xstartforgotten", "xforgotten"),
                    (1, 1) => long("xstartstays", "the table"),
                    _ => "the table".to_string(),
                };
                let of = if (i, n) == (2, 2) { "xbefore" } else { "week" };
                serde_json::json!({"task": format!("Rank accounts by churn for {of} {i}{n}"),
                    "trace": format!("queried {tag}"), "outcome": "done",
                    "reward": if n == 0 { 1 } else { -1 }, "reason": "checked"})
            })
            .collect();
        let who = Principal::new(who, &[]);
        memstore::runs::load(&store, &scope, Some(&who), &[], &runs)
            .await
            .unwrap();
    }
    let texts = async |of: &str| -> Vec<(String, String)> {
        let all = store.current_episodes(&scope).await.unwrap();
        let ids = all.values().filter(|e| match e.document.as_deref() {
            Some(d) => d == of,
            None => of.is_empty(),
        });
        let ids = ids.map(|e| e.episode_id.clone()).collect();
        let bodies = store.episode_bodies(&scope, ids).await.unwrap();
        let text = |b: Vec<u8>| String::from_utf8_lossy(&b).into_owned();
        bodies.into_iter().map(|(id, b)| (id, text(b))).collect()
    };
    let traces = texts("").await;
    let run = traces.iter().find(|(_, t)| t.contains("xforgotten"));
    let run = &run.expect("the run's trace").0;
    let everyone = ["*".to_string()];
    // Every read of the tables here takes the copy held, however old, unless what reads asks for them as they are.
    let learn = async |by: &Store| {
        let learns = memstore::advice::learn(by, &scope, &ex, &everyone, 3);
        let hour = std::time::Duration::from_secs(3600);
        Store::refreshing_after(hour, learns).await.unwrap()
    };
    let behind = Store::new(store.catalog());
    let logged = memstore::qa_log::list(&behind, &scope, None).await.unwrap();
    behind.visibility(&scope, memstore::MAIN).await.unwrap();
    let before = logged.iter().find(|l| l.question.contains("xbefore"));
    let before = before.expect("a run").episodes.last().expect("its trace");
    let forgot = store.forget(&scope, "carol", before, |_| true).await;
    assert!(forgot.unwrap());
    // The first model call comes once the runs are read.
    let lands = async {
        let go = calls.recv().await.expect("a model is asked");
        store
            .forget_with(&scope, "alice", run, &|_| true, &[])
            .await
            .unwrap()
            .expect("forgotten");
        go.send(()).unwrap();
        while let Some(go) = calls.recv().await {
            go.send(()).unwrap();
        }
    };
    let done = tokio::select! { d = learn(&behind) => d, _ = lands => unreachable!() };
    assert_eq!((done.notes, done.dropped), (0, 1), "written, and not kept");
    let asked = std::mem::take(&mut *PROMPTS.lock().unwrap());
    let asked = |said: &str| asked.iter().any(|p| p.contains(said));
    assert!(asked("xstartstays") && asked("for week 23"), "the control");
    assert!(!asked("xbefore"), "a run forgotten before the learn");
    assert!(!asked("xstartforgotten"), "the forgotten run's whole trace");
    assert!(texts("advice/work/do-it").await.is_empty());
    let go_on = async {
        while let Some(go) = calls.recv().await {
            go.send(()).unwrap();
        }
    };
    tokio::select! { _ = learn(&store) => {}, _ = go_on => {} }
    let note = texts("advice/work/do-it").await;
    assert!(
        note.len() == 1 && note[0].1.contains("check first") && !note[0].1.contains("xforgotten"),
        "{note:?}"
    );
}
