//! The training log (`AMPUP_MEMORY_TRAIN_LOG`) keeps what the memory has forgotten for no longer than the memory does: an
//! extraction run against a stand-in model logs every call it makes, and then, per path by which an episode stops
//! being readable, its calls leave the log (an exported example never holds what the memory has lost):
//! - `forget` of an episode, before any sweep: the export already leaves it out, and the sweep removes its calls;
//! - an ACL narrowed until none of the episode's original readers can read it: the sweep removes its calls;
//! - the immediate purge the server runs on `forget_memory` (`train_log::purge_ref`);
//! - a team purged with its memory (`train_log::purge_scope`) takes the calls that read it and no other's;
//! - an org's delete (`train_log::purge_org`) takes that org's prefix and no other's.
//!
//! The export keeps to episodes shared with `*` unless asked, and splits what it writes by episode.

use std::collections::BTreeSet;

use memstore::extract::{self, train_log};
use memstore::{AclTarget, Episode, Scope};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A model API (OpenAI-compatible) that answers an extraction prompt with one fact quoted from the text, and
/// anything else with an empty answer: enough for the engine to commit, reconcile and log.
async fn model() -> String {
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
                if req["questions"].is_array() {
                    let body =
                        r#"{"answers":[{"name":"line0","type":"predicate","probability":0.98}]}"#;
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    conn.write_all(reply.as_bytes()).await.unwrap();
                    return;
                }
                let prompt = req["messages"][0]["content"].as_str().unwrap();
                let reply = if prompt.contains("Known facts:") {
                    "{}".to_string()
                } else if prompt.starts_with("You keep the map") {
                    let tasks: Vec<&str> = prompt
                        .lines()
                        .filter_map(|l| l.split_once(": ").map(|(h, _)| h))
                        .filter(|h| {
                            h.len() > 1
                                && h.starts_with('T')
                                && h[1..].bytes().all(|b| b.is_ascii_digit())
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
                } else if prompt.starts_with("You review one run") {
                    "{\"reward\": 1, \"reason\": \"it got there\"}".to_string()
                } else if prompt.contains("For each request in `requests`") {
                    // The person's next message corrected the first request.
                    "{\"1\": {\"why\": \"w\", \"grade\": \"corrected\"}}".to_string()
                } else {
                    // The text is between the last two fence lines.
                    let lines: Vec<&str> = prompt.lines().collect();
                    let fences: Vec<usize> = (0..lines.len())
                        .filter(|&i| lines[i].starts_with("----- ") && lines[i].ends_with(" -----"))
                        .collect();
                    let text =
                        lines[fences[fences.len() - 2] + 1..fences[fences.len() - 1]].join("\n");
                    let words: Vec<&str> = text
                        .split(|c: char| !c.is_alphabetic())
                        .filter(|w| w.len() >= 4)
                        .collect();
                    serde_json::json!({"rows": [{"kind": "decision", "feature": words[0],
                        "value": format!("{} {}", words[1], words[2]),
                        "quote": text.chars().take(40).collect::<String>()}]})
                    .to_string()
                };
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

/// The episodes the log's extract calls for `scope` read.
async fn logged(scope: &Scope) -> BTreeSet<String> {
    train_log::calls(scope)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|c| c.record["refs"]["episode_id"].as_str().map(String::from))
        .collect()
}

/// An export of `scope` to a file: the episodes of the examples it wrote, and its report.
async fn exported(
    store: &memstore::Store,
    scope: &Scope,
    restricted: bool,
    file: &std::path::Path,
) -> (BTreeSet<String>, memstore::train_data::Exported) {
    let mut out = std::fs::File::create(file).unwrap();
    let report = memstore::train_data::export(store, scope, restricted, &mut out)
        .await
        .unwrap();
    let ids = std::fs::read_to_string(file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter_map(|l| l["meta"]["refs"]["episode_id"].as_str().map(String::from))
        .collect();
    (ids, report)
}

#[tokio::test]
async fn forgotten_memory_leaves_the_training_log() {
    if !crate::own_process("train_log::forgotten_memory_leaves_the_training_log") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let url = model().await;
    unsafe {
        std::env::set_var("AMPUP_MEMORY_TRAIN_LOG", &log);
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
        std::env::set_var("AMPUP_MEMORY_EXTRACT_GOAL_BLIND", "1");
    }
    assert!(train_log::enabled());
    let store = crate::local_store(&dir.path().join("store")).await;
    let ex = extract::Extractor::from_env().unwrap().unwrap();
    let default = Scope::Org;
    let acme = Scope::parse("org:acme").unwrap();
    store.ensure_scope(&default).await.unwrap();
    store.ensure_scope(&acme).await.unwrap();
    let t1 = Scope::team("acme", "t1").unwrap();
    store.ensure_scope(&t1).await.unwrap();

    let body = |what: &str| {
        format!("The {what} export moved to Postgres after the migration review in March.")
    };
    let a = Episode::new("doc:a", body("billing").as_bytes(), &["*"]);
    let b = Episode::new("doc:b", body("invoice").as_bytes(), &["*"]);
    let c = Episode::new("doc:c", body("payroll").as_bytes(), &["user:alice"]);
    let (a_id, b_id, c_id) = (
        a.episode_id.clone(),
        b.episode_id.clone(),
        c.episode_id.clone(),
    );
    store
        .commit(&default, "alice", &[a, b, c], &[])
        .await
        .unwrap();
    let z = Episode::new("doc:z", body("acme").as_bytes(), &["*"]);
    let z_id = z.episode_id.clone();
    store.commit(&acme, "alice", &[z], &[]).await.unwrap();
    let y = Episode::new("doc:y", body("team").as_bytes(), &["*"]);
    let y_id = y.episode_id.clone();
    store.commit(&t1, "alice", &[y], &[]).await.unwrap();
    extract::run(&store, &default, &ex, 100).await.unwrap();
    extract::run(&store, &acme, &ex, 100).await.unwrap();
    extract::run(&store, &t1, &ex, 100).await.unwrap();

    // Every episode's extraction is logged, each under its own org's prefix and no other.
    let all: BTreeSet<String> = [&a_id, &b_id, &c_id].into_iter().cloned().collect();
    assert_eq!(logged(&default).await, all);
    assert_eq!(logged(&acme).await, BTreeSet::from([z_id.clone()]));
    for org in ["default", "acme"] {
        assert!(log.join("v1").join(org).is_dir(), "no prefix for {org}");
    }
    let one = &train_log::calls(&default).await.unwrap()[0];
    assert!(one.record["prompt"].as_str().unwrap().contains("Postgres"));
    assert!(one.record["reply"].as_str().unwrap().contains("rows"));
    assert_eq!(one.record["usable"], true);
    assert!(
        !one.verdicts.is_empty(),
        "the caller's own checks were logged"
    );

    // An export keeps to episodes shared with everyone, and says what it left out; `restricted` adds the rest.
    let file = dir.path().join("examples.jsonl");
    let (ids, report) = exported(&store, &default, false, &file).await;
    assert_eq!(ids, BTreeSet::from([a_id.clone(), b_id.clone()]));
    assert_eq!(report.left_out["read what not every reader may"], 1);
    assert_eq!(
        report.splits.values().sum::<usize>(),
        report.written.values().sum::<usize>()
    );
    let (ids, _) = exported(&store, &default, true, &file).await;
    assert_eq!(ids, all);
    let line: serde_json::Value = serde_json::from_str(
        std::fs::read_to_string(&file)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(line["messages"][0]["role"], "user");
    assert_eq!(line["messages"][1]["role"], "assistant");
    assert!(["train", "dev", "test"].contains(&line["meta"]["split"].as_str().unwrap()));

    // A team purged with its memory (`purge_team`) takes the calls that read it, and only those.
    assert_eq!(logged(&t1).await, BTreeSet::from([y_id.clone()]));
    assert!(train_log::purge_scope(&t1).await.unwrap() >= 1);
    assert_eq!(logged(&t1).await, BTreeSet::new());
    assert_eq!(logged(&acme).await, BTreeSet::from([z_id.clone()]));
    assert_eq!(logged(&default).await, all);

    // Deleting an org takes its prefix, and leaves the others'.
    train_log::purge_org("acme").await.unwrap();
    assert!(!log.join("v1").join("acme").exists());
    assert_eq!(logged(&default).await, all);

    // A forgotten episode is left out of the export at once, before any sweep ...
    assert!(
        store
            .forget(&default, "alice", &a_id, |_| true)
            .await
            .unwrap()
    );
    let (ids, report) = exported(&store, &default, true, &file).await;
    assert_eq!(ids, BTreeSet::from([b_id.clone(), c_id.clone()]));
    assert_eq!(report.left_out["what it read is gone"], 1);
    // ... and the sweep removes its calls from the log, and only its calls.
    let done = memstore::train_data::sweep(&store, None).await.unwrap();
    assert!(done.purged >= 1, "{done:?}");
    assert_eq!(
        logged(&default).await,
        BTreeSet::from([b_id.clone(), c_id.clone()])
    );

    // Two more calls that read `c`, each under readers of its own: the sweep judges each by its own readers, though
    // their markers are listed one after another and name the same episode.
    let scope_dir = std::fs::read_dir(log.join("v1/default/_by"))
        .unwrap()
        .map(|d| d.unwrap().path().join("episode").join(&c_id))
        .find(|d| d.is_dir())
        .expect("c's markers");
    let of_reader = |call: &str| log.join(format!("v1/default/extract/{}/{call}", &call[..2]));
    for (call, reader) in [("00carol", "user:carol"), ("00bob", "user:bob")] {
        std::fs::create_dir_all(of_reader(call)).unwrap();
        std::fs::write(of_reader(call).join("record.json"), "{}").unwrap();
        let body = serde_json::json!({"scope": default.to_string(), "acl": [reader]});
        std::fs::write(scope_dir.join(format!("extract.{call}")), body.to_string()).unwrap();
    }
    // An ACL narrowed to someone who wasn't a reader leaves no original reader of the episode: its calls go too.
    store
        .change_acl(
            &default,
            "alice",
            &AclTarget::Episode(c_id.clone()),
            &["user:bob".to_string()],
        )
        .await
        .unwrap();
    memstore::train_data::sweep(&store, None).await.unwrap();
    assert!(
        !of_reader("00carol").join("record.json").exists(),
        "a call whose reader can no longer read the episode is kept"
    );
    assert!(
        of_reader("00bob").join("record.json").exists(),
        "a call whose reader still reads the episode is gone"
    );
    std::fs::remove_dir_all(of_reader("00bob")).unwrap();
    assert_eq!(logged(&default).await, BTreeSet::from([b_id.clone()]));

    // What the server does when `forget_memory` forgets one: purge its calls on the spot.
    assert!(
        train_log::purge_ref(&default, "episode", &b_id)
            .await
            .unwrap()
            >= 1
    );
    assert!(logged(&default).await.is_empty());
    let done = memstore::train_data::sweep(&store, None).await.unwrap();
    assert_eq!(done.purged, 0, "{done:?}");
}

/// Advice's calls are logged too: sorting, the note, the router and the judge, each under what it read; a note's
/// `outcome` in an export is what the runs served its situation afterwards were rewarded; and a run the memory loses
/// takes with it every call that read it.
#[tokio::test]
async fn advice_calls_are_logged_and_a_notes_outcome_is_joined() {
    use memstore::advice::{Format, Serving};
    if !crate::own_process("train_log::advice_calls_are_logged_and_a_notes_outcome_is_joined") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let url = model().await;
    unsafe {
        std::env::set_var("AMPUP_MEMORY_TRAIN_LOG", dir.path().join("log"));
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
        // One recorder's runs: a team note needs no more people than that here.
        std::env::set_var("AMPUP_MEMORY_ADVICE_EVIDENCE", "0");
    }
    let store = crate::local_store(&dir.path().join("store")).await;
    let ex = extract::Extractor::from_env().unwrap().unwrap();
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();
    let run = |n: usize, reward: Option<i32>, advice: Option<&str>| {
        // The first run's trace is longer than a note's writer sees: learning reflects it first.
        let trace = match n {
            0 => format!("step {n}: queried the table\n").repeat(200),
            _ => format!("step {n}: queried the table"),
        };
        let mut r = serde_json::json!({"task": format!("Rank the top accounts by churn risk for week {n}"),
            "trace": trace, "outcome": "done"});
        if let Some(w) = reward {
            r["reward"] = w.into();
            r["reason"] = "checked against the report".into();
        }
        if let Some(a) = advice {
            r["advice"] = a.into();
        }
        r
    };
    let groups = ["local".to_string()];
    let first: Vec<_> = (0..9)
        .map(|n| run(n, Some(if n % 3 == 0 { 1 } else { -1 }), None))
        .collect();
    // Three people's runs: a team note is learned from no fewer.
    let mut ids = vec![];
    for (i, part) in first.chunks(3).enumerate() {
        let p = memstore::Principal::new(["alice", "bob", "carol"][i], &[]);
        ids.extend(
            memstore::runs::load(&store, &scope, Some(&p), &[], part)
                .await
                .unwrap(),
        );
    }
    memstore::runs::load(&store, &scope, None, &groups, &[run(20, None, None)])
        .await
        .unwrap();

    memstore::advice::learn(&store, &scope, &ex, &["*".to_string()], 3)
        .await
        .unwrap();
    memstore::advice_loop::judge(&store, &scope, &ex, 0, 10)
        .await
        .unwrap();
    let who = memstore::Principal::new("alice", &[]);
    let session = store.pin(&scope, memstore::MAIN).await.unwrap();
    let serving = Serving {
        format: Format::Notes,
        max_chars: None,
        procedures: false,
        skills: Default::default(),
    };
    let got = memstore::advice::get(
        &session,
        &store,
        &who,
        &ex,
        "rank accounts by churn",
        serving,
        None,
    )
    .await
    .unwrap()
    .expect("the router names the situation");
    assert_eq!(got.key, "work/do-it");

    // Each call is logged under its role, with what it read and what its work came to.
    let calls = train_log::calls(&scope).await.unwrap();
    let of = |role: &str| {
        calls
            .iter()
            .filter(|c| c.record["role"] == role)
            .collect::<Vec<_>>()
    };
    let note = of("advice_note");
    assert_eq!(note.len(), 1);
    assert_eq!(note[0].record["refs"]["situation"], "work/do-it");
    assert_eq!(
        note[0].record["refs"]["run_ids"].as_array().unwrap().len(),
        9
    );
    assert_eq!(note[0].verdicts[0]["well_formed"], true);
    assert_eq!(of("advice_sort").len(), 1);
    let reflect = of("advice_reflect");
    assert_eq!(reflect.len(), 1);
    assert_eq!(
        reflect[0].record["refs"]["run_ids"],
        serde_json::json!([ids[0]])
    );
    assert_eq!(of("advice_judge").len(), 1);
    assert_eq!(of("advice_route")[0].verdicts[0]["picked"], "work/do-it");

    // Runs served the note's situation afterwards, and rewarded: what came of the note.
    let after = [
        run(30, Some(1), Some("work/do-it")),
        run(31, Some(1), Some("work/do-it")),
        run(32, Some(-1), Some("work/do-it")),
        run(33, Some(1), Some("other/thing")),
    ];
    memstore::runs::load(&store, &scope, None, &groups, &after)
        .await
        .unwrap();
    let file = dir.path().join("examples.jsonl");
    let (_, report) = exported(&store, &scope, false, &file).await;
    assert!(
        !report.written.contains_key("advice_note"),
        "a note read runs' private traces"
    );
    exported(&store, &scope, true, &file).await;
    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let note = lines
        .iter()
        .find(|l| l["meta"]["role"] == "advice_note")
        .expect("the note is exported");
    assert_eq!(note["meta"]["outcome"]["runs_served_after"], 3);
    assert_eq!(note["meta"]["outcome"]["runs_right"], 2);
    assert!((note["meta"]["outcome"]["mean_reward"].as_f64().unwrap() - 1.0 / 3.0).abs() < 1e-9);

    // The router's question reads nothing the memory can forget, so its call is kept for a while only: a sweep
    // leaves it for the default 30 days, and removes it where none are kept.
    let done = memstore::train_data::sweep(&store, None).await.unwrap();
    assert_eq!(done.purged, 0, "{done:?}");
    unsafe { std::env::set_var("AMPUP_MEMORY_TEST", "train_log_untracked_days=0") };
    let done = memstore::train_data::sweep(&store, None).await.unwrap();
    assert!(done.purged >= 1, "{done:?}");
    let calls = train_log::calls(&scope).await.unwrap();
    assert!(calls.iter().all(|c| c.record["role"] != "advice_route"));
    assert!(calls.iter().any(|c| c.record["role"] == "advice_note"));
    assert!(
        calls.iter().any(|c| c.record["role"] == "advice_reflect"),
        "a reflection read its run: it is kept as long as the run is, no shorter and no longer"
    );

    // A run the memory loses takes every call that read it: the sort, its reflection and the note read it, the
    // judge didn't.
    let gone = &ids[0];
    assert!(train_log::purge_ref(&scope, "run", gone).await.unwrap() >= 3);
    let calls = train_log::calls(&scope).await.unwrap();
    assert!(calls.iter().all(|c| {
        !["advice_note", "advice_sort", "advice_reflect"]
            .contains(&c.record["role"].as_str().unwrap_or(""))
    }));
    assert!(calls.iter().any(|c| c.record["role"] == "advice_judge"));
}

/// A run forgotten as a call that read it is being logged leaves none of that call in the log: forgotten before the
/// call is filed, between its markers and its record, and with the record written while the log is being cleared. So
/// does a session that teaches by its graded requests, whose calls are filed under the session. Nor is a call kept
/// whose marker can't be looked up once its record is there.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_logged_as_its_run_is_forgotten_is_not_kept() {
    if !crate::own_process("train_log::a_call_logged_as_its_run_is_forgotten_is_not_kept") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (log, hold) = (dir.path().join("log"), dir.path().join("hold"));
    std::fs::create_dir(&hold).unwrap();
    let url = model().await;
    // SAFETY: this test runs in a process of its own (`own_process`), before any store.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_TRAIN_LOG", &log);
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
        std::env::set_var("AMPUP_MEMORY_DECIDE", "off");
        std::env::set_var("AMPUP_MEMORY_SESSION_JUDGE_WAIT_SECS", "0");
        let held = format!("train_log_hold={};reads_apart_ms=50", hold.display());
        std::env::set_var("AMPUP_MEMORY_TEST", held);
    }
    let store = crate::local_store(&dir.path().join("store")).await;
    let ex = extract::Extractor::from_env().unwrap().unwrap();
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();
    let holds = |point: &str| std::fs::write(hold.join(point), "").unwrap();
    let lets_go = |point: &str| std::fs::remove_file(hold.join(point)).unwrap();
    let until = async |what: &str, is: &(dyn Fn() -> bool + Sync)| {
        let up = std::time::Instant::now();
        while !is() {
            assert!(up.elapsed().as_secs() < 60, "{what}");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    let waits = |point: &str| hold.join(format!("{point}.at")).exists();
    let mode = <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode;

    // A session of alice's whose first request her next message corrected.
    let graded = async |tag: &str| -> String {
        use memstore::sessions;
        let alice = memstore::Principal::new("alice", &[]);
        let task = format!("Rank the accounts by churn {tag}");
        let args = serde_json::json!({"task": task});
        let acl = ["user:alice".to_string()];
        let l = sessions::start(&store, &scope, &alice, &acl, &args, None, false, None);
        let l = l.await.unwrap();
        let id = l.answer_id.clone();
        let opened = sessions::opened(&store, &scope, l.clone(), None).await;
        opened.unwrap();
        let said = format!("User: {task}\n\nClaude: queried the table\n\nUser: no, by revenue");
        let args = serde_json::json!({"outcome": "done", "transcript": said});
        let signed = |a: &str| format!("mcp:remember_memory:{a}:");
        let ended = sessions::end(&store, &scope, "alice", &signed("alice"), l, &args, None).await;
        ended.unwrap();
        sessions::flush().await.unwrap();
        let hour = std::time::Duration::from_secs(3600);
        let swept = sessions::sweep(&store, &scope, None, true, hour, signed).await;
        assert_eq!(swept.unwrap().graded, 1);
        sessions::flush().await.unwrap();
        id
    };

    for case in ["call", "record", "purge", "graded", "unsure"] {
        let mut ids = vec![];
        if case == "graded" {
            ids.push(graded("xgradedalice").await);
        }
        for who in ["alice", "bob", "carol"] {
            if case == "graded" && who == "alice" {
                continue;
            }
            let p = memstore::Principal::new(who, &[]);
            let run = serde_json::json!({"task": format!("Rank the accounts by churn x{case}{who}"),
                "trace": "queried the table", "outcome": "done", "reward": -1, "reason": "checked"});
            let run = [run];
            let loaded = memstore::runs::load(&store, &scope, Some(&p), &[], &run);
            ids.extend(loaded.await.unwrap());
        }
        let runs = memstore::qa_log::list(&store, &scope, None).await.unwrap();
        let run = runs.iter().find(|l| l.answer_id == ids[0]).expect("a run");
        let read = run.episodes.last().expect("its trace").clone();
        let says = |who: &str| crate::offboarding::files_with(&log, &format!("x{case}{who}"));

        let point = match case {
            "call" | "graded" => "call",
            _ => "record",
        };
        holds(point);
        let everyone = ["*".to_string()];
        let learns = memstore::advice::learn(&store, &scope, &ex, &everyone, 3);
        let forgets = async {
            until("no call was logged", &|| waits(point)).await;
            if case == "unsure" {
                // `<log>/v1/<org>/_by/<scope>/run/<id>`: the markers of the calls that read the run.
                let scopes = std::fs::read_dir(log.join("v1/default/_by")).unwrap();
                let runs = scopes.map(|s| s.unwrap().path().join("run").join(&ids[0]));
                let markers = runs.into_iter().find(|d| d.exists()).expect("a marker");
                std::fs::set_permissions(&markers, mode(0o000)).unwrap();
                lets_go(point);
                return Some(markers);
            }
            let forgot = store.forget(&scope, "alice", &read, |_| true).await;
            assert!(forgot.unwrap());
            let clears = train_log::purge_ref(&scope, "run", &ids[0]);
            if case != "purge" {
                clears.await.unwrap();
                assert!(says("alice").is_empty(), "{case}: held");
                lets_go(point);
                return None;
            }
            holds("purge");
            let written = async {
                until("nothing was cleared", &|| waits("purge")).await;
                lets_go(point);
                until("no record was written", &|| !says("alice").is_empty()).await;
                lets_go("purge");
            };
            tokio::join!(async { clears.await.unwrap() }, written);
            None
        };
        let (learned, closed) = tokio::join!(learns, forgets);
        learned.unwrap();
        if let Some(markers) = closed {
            std::fs::set_permissions(&markers, mode(0o755)).unwrap();
        }
        let kept = says("alice");
        assert!(kept.is_empty(), "{case}: {kept:?}");
        for f in std::fs::read_dir(&hold).unwrap() {
            std::fs::remove_file(f.unwrap().path()).unwrap();
        }
    }
    // The control: with nothing forgotten, what the calls read is there.
    let run = serde_json::json!({"task": "Rank the accounts by churn xstays", "trace": "queried the table",
        "outcome": "done", "reward": -1, "reason": "checked"});
    let p = memstore::Principal::new("bob", &[]);
    let run = [run];
    let loaded = memstore::runs::load(&store, &scope, Some(&p), &[], &run);
    loaded.await.unwrap();
    let session = graded("xsessionstays").await;
    let everyone = ["*".to_string()];
    let learned = memstore::advice::learn(&store, &scope, &ex, &everyone, 3).await;
    learned.unwrap();
    assert!(!crate::offboarding::files_with(&log, "xstays").is_empty());
    let calls = train_log::calls(&scope).await.unwrap();
    let sorted = calls.iter().any(|c| {
        let said = c.record["prompt"].as_str().unwrap_or_default();
        let runs = c.record["refs"]["run_ids"].as_array();
        c.record["role"] == "advice_sort"
            && said.contains("xsessionstays")
            && runs.is_some_and(|r| r.iter().any(|r| *r == session.as_str()))
    });
    assert!(
        sorted,
        "the sort that read the session isn't filed under it"
    );
}

/// A call that showed another episode's fact goes with that episode too, and the same words read in two scopes of one
/// org are two records, each its scope's own.
#[tokio::test]
async fn a_prompt_that_showed_another_episode_goes_with_it() {
    if !crate::own_process("train_log::a_prompt_that_showed_another_episode_goes_with_it") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let url = model().await;
    unsafe {
        std::env::set_var("AMPUP_MEMORY_TRAIN_LOG", dir.path().join("log"));
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
        std::env::set_var("AMPUP_MEMORY_EXTRACT_GOAL_BLIND", "1");
    }
    let store = crate::local_store(&dir.path().join("store")).await;
    let ex = extract::Extractor::from_env().unwrap().unwrap();
    let org = Scope::parse("org:acme").unwrap();
    let team = Scope::parse("team:acme/ops").unwrap();
    store.ensure_scope(&org).await.unwrap();
    store.ensure_scope(&team).await.unwrap();

    // The stand-in states a fact about the text's first long word, so two texts that open alike state one thing two
    // ways, and reading the second asks the model to reconcile it with the first.
    let first = Episode::new(
        "doc:first",
        b"Billing export moved to Postgres after the review.",
        &["*"],
    );
    let second = Episode::new(
        "doc:second",
        b"Billing ledger shifted to Snowflake after the audit.",
        &["*"],
    );
    let (first_id, second_id) = (first.episode_id.clone(), second.episode_id.clone());
    store
        .commit(&org, "alice", std::slice::from_ref(&first), &[])
        .await
        .unwrap();
    extract::run(&store, &org, &ex, 100).await.unwrap();
    store.commit(&org, "alice", &[second], &[]).await.unwrap();
    extract::run(&store, &org, &ex, 100).await.unwrap();

    let calls = train_log::calls(&org).await.unwrap();
    let count = |id: &str, role: &str| {
        calls
            .iter()
            .filter(|c| c.record["role"] == role && c.record["refs"]["episode_id"] == id)
            .count()
    };
    assert_eq!(count(&first_id, "extract"), 1);
    assert_eq!(count(&second_id, "extract"), 1);
    let reconcile: Vec<_> = calls
        .iter()
        .filter(|c| c.record["role"] == "reconcile")
        .collect();
    assert_eq!(
        reconcile.len(),
        1,
        "the second read asked the model to reconcile"
    );
    assert_eq!(
        reconcile[0].record["refs"]["episode_id"],
        second_id.as_str()
    );
    assert_eq!(
        reconcile[0].record["refs"]["also_read"][0],
        first_id.as_str()
    );

    // The same words in another scope of the org: a record of that scope's own.
    store.commit(&team, "alice", &[first], &[]).await.unwrap();
    extract::run(&store, &team, &ex, 100).await.unwrap();
    assert_eq!(logged(&team).await, BTreeSet::from([first_id.clone()]));
    assert_eq!(
        count(&first_id, "extract"),
        1,
        "the org's own record is untouched"
    );

    // Forgetting the first in the org takes its own read and the reconcile that showed its fact; the second's own
    // read stays; and the team's read of the same words is another scope's record, and stays.
    assert!(
        store
            .forget(&org, "alice", &first_id, |_| true)
            .await
            .unwrap()
    );
    // An export before any sweep already leaves out the reconcile that showed the forgotten episode's fact.
    let file = dir.path().join("examples.jsonl");
    let (ids, report) = exported(&store, &org, true, &file).await;
    assert_eq!(ids, BTreeSet::from([second_id.clone()]));
    assert!(!report.written.contains_key("reconcile"), "{report:?}");
    memstore::train_data::sweep(&store, None).await.unwrap();
    let calls = train_log::calls(&org).await.unwrap();
    assert_eq!(calls.len(), 1, "only the second's own read is left");
    assert_eq!(calls[0].record["role"], "extract");
    assert_eq!(calls[0].record["refs"]["episode_id"], second_id.as_str());
    assert_eq!(logged(&team).await, BTreeSet::from([first_id]));
}

/// An ACL narrowed since a call was logged closes the export to it: what is open to every reader is judged by the
/// memory as it is now, not by the ACL the call was made under.
#[tokio::test]
async fn an_acl_narrowed_since_closes_the_export() {
    if !crate::own_process("train_log::an_acl_narrowed_since_closes_the_export") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let url = model().await;
    unsafe {
        std::env::set_var("AMPUP_MEMORY_TRAIN_LOG", dir.path().join("log"));
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
        std::env::set_var("AMPUP_MEMORY_EXTRACT_GOAL_BLIND", "1");
    }
    let store = crate::local_store(&dir.path().join("store")).await;
    let ex = extract::Extractor::from_env().unwrap().unwrap();
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();
    let ep = Episode::new(
        "doc:shared",
        b"Payroll export moved to Postgres after the review.",
        &["*", "user:alice"],
    );
    let id = ep.episode_id.clone();
    store.commit(&scope, "alice", &[ep], &[]).await.unwrap();
    extract::run(&store, &scope, &ex, 100).await.unwrap();

    let file = dir.path().join("examples.jsonl");
    let (ids, _) = exported(&store, &scope, false, &file).await;
    assert_eq!(
        ids,
        BTreeSet::from([id.clone()]),
        "shared with everyone when it was read"
    );

    // Three dreams' calls that showed the episode, as they were once kept: an audience in the record, no ACL on the marker.
    let log = dir.path().join("log/v1/default");
    let by = std::fs::read_dir(log.join("_by")).unwrap().next().unwrap();
    let marks = by.unwrap().path().join("episode").join(&id);
    let dreamt = [("*", "aa01"), ("user:alice", "bb02"), ("user:bob", "cc03")];
    for (audience, call) in dreamt {
        let at = log.join("dream_sweep").join(&call[..2]).join(call);
        std::fs::create_dir_all(&at).unwrap();
        let record = serde_json::json!({"id": call, "role": "dream_sweep", "scope": scope.to_string(),
            "refs": {"audience": audience, "also_read": [&id]}});
        std::fs::write(at.join("record.json"), record.to_string()).unwrap();
        let marker = serde_json::json!({"scope": scope.to_string(), "acl": null});
        let name = format!("dream_sweep.{call}");
        std::fs::write(marks.join(name), marker.to_string()).unwrap();
    }
    let kept = || dreamt.map(|(_, c)| log.join("dream_sweep").join(&c[..2]).join(c).exists());
    memstore::train_data::sweep(&store, None).await.unwrap();
    assert_eq!(kept(), [true; 3], "every audience may read it");
    // The org's now, by its group and no longer by name: where the directory admits every reader, each holds it.
    extract::readers_through_directory();
    let episode = AclTarget::Episode(id.clone());
    let org = format!("group:{}.all", scope.org_name().unwrap());
    (store.change_acl(&scope, "alice", &episode, &[org]).await).unwrap();
    memstore::train_data::sweep(&store, None).await.unwrap();
    assert_eq!(kept(), [true; 3], "alice and bob read what the org shares");
    let alice = ["user:alice".to_string()];
    (store.change_acl(&scope, "alice", &episode, &alice).await).unwrap();
    memstore::train_data::sweep(&store, None).await.unwrap();
    assert_eq!(kept(), [false, true, false], "only alice may read it now");
    let (ids, report) = exported(&store, &scope, false, &file).await;
    assert!(ids.is_empty(), "alice's alone now: {report:?}");
    assert_eq!(report.left_out["read what not every reader may"], 1);
    let (ids, _) = exported(&store, &scope, true, &file).await;
    assert_eq!(
        ids,
        BTreeSet::from([id]),
        "still alice's, for a model only she will use"
    );
}

/// A server logs only the orgs whose settings say `train_log`, and only the operator says it: an org admin is refused,
/// and the org beside the one that was turned on has nothing logged.
#[tokio::test]
async fn only_an_org_the_operator_turned_on_is_logged() {
    use memstore::people::directory::{self, Actor, Change, Directory, Settings};
    if !crate::own_process("train_log::only_an_org_the_operator_turned_on_is_logged") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let url = model().await;
    unsafe {
        std::env::set_var("AMPUP_MEMORY_TRAIN_LOG", dir.path().join("log"));
        std::env::set_var("AMPUP_MEMORY_DECIDE", "openai");
        std::env::set_var("AMPUP_MEMORY_DECIDE_KEY", "local");
        std::env::set_var("AMPUP_MEMORY_DECIDE_URL", &url);
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
        std::env::set_var("AMPUP_MEMORY_EXTRACT_GOAL_BLIND", "1");
    }
    let store = crate::local_store(&dir.path().join("store")).await;
    let ex = extract::Extractor::from_env().unwrap().unwrap();
    let operator = Actor {
        user: "ops".into(),
        superuser: true,
        ..Actor::default()
    };
    for org in ["acme", "other"] {
        let create = Change::CreateOrg {
            org: org.into(),
            admin: Some("alice".into()),
            auth0_org: None,
        };
        directory::apply(&store, &operator, &create).await.unwrap();
    }
    let on = Change::SetSettings {
        org: "acme".into(),
        team: None,
        settings: Settings {
            train_log: Some(true),
            ..Settings::default()
        },
        from_proposal: false,
    };
    // The org's own admin is refused; the operator is not.
    let admin = Actor {
        user: "alice".into(),
        ..Actor::default()
    };
    let refused = directory::apply(&store, &admin, &on).await.unwrap_err();
    assert!(
        format!("{refused:#}").contains("training log"),
        "{refused:#}"
    );
    assert!(
        !Directory::load(&store)
            .await
            .unwrap()
            .trains(&Scope::parse("org:acme").unwrap())
    );
    directory::apply(&store, &operator, &on).await.unwrap();
    train_log::follow(Directory::load(&store).await.unwrap());

    for org in ["acme", "other"] {
        let scope = Scope::parse(&format!("org:{org}")).unwrap();
        store.ensure_scope(&scope).await.unwrap();
        let ep = Episode::new(
            "doc:a",
            b"Billing export moved to Postgres after the review.",
            &["*"],
        );
        store.commit(&scope, "alice", &[ep], &[]).await.unwrap();
        extract::run(&store, &scope, &ex, 100).await.unwrap();
    }
    assert_eq!(logged(&Scope::parse("org:acme").unwrap()).await.len(), 1);
    assert!(
        logged(&Scope::parse("org:other").unwrap()).await.is_empty(),
        "no setting, no log"
    );

    // An advice decision that finishes logging after a purge must not recreate
    // what the purge removed. Hold its verdict while the org is purged.
    use memstore::decide::{Decider, Question};
    use serde_json::json;
    let d = Decider::from_env().unwrap().unwrap();
    let route = async |scope: &Scope, question: &str| {
        let log = train_log::Ctx::routing(
            "advice_decide",
            scope,
            json!({}),
            "fits ",
            vec!["billing".into()],
        );
        let answers = log
            .run(d.decide(
                &json!(question),
                vec![("line0".into(), Question::Likely("fits billing".into()))],
            ))
            .await
            .unwrap();
        assert!(answers["line0"].likely() > 0.9);
        log
    };
    let acme = Scope::parse("org:acme").unwrap();
    let other = Scope::parse("org:other").unwrap();
    let pending = route(&acme, "before purge").await;
    train_log::purge_org("acme").await.unwrap();
    pending.verdict(json!({"picked":"old"})).await;
    route(&other, "not enabled")
        .await
        .verdict(json!({"picked":"other"}))
        .await;
    route(&acme, "after purge")
        .await
        .verdict(json!({"picked":"new"}))
        .await;
    // The positive control must have written both the call and its verdict.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let calls = train_log::calls(&acme).await.unwrap();
            if calls
                .iter()
                .any(|c| c.verdicts.iter().any(|v| v["picked"] == "new"))
            {
                assert_eq!(calls.len(), 1);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(train_log::calls(&other).await.unwrap().is_empty());
    assert_eq!(train_log::purge_scope(&acme).await.unwrap(), 1);
    assert!(train_log::calls(&acme).await.unwrap().is_empty());
}

/// A call whose markers can't be written isn't logged: a record that could never be found to be forgotten isn't
/// kept. Extraction goes on as if there were no log.
#[tokio::test]
async fn a_call_that_cannot_be_marked_is_not_logged() {
    if !crate::own_process("train_log::a_call_that_cannot_be_marked_is_not_logged") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let url = model().await;
    unsafe {
        std::env::set_var("AMPUP_MEMORY_TRAIN_LOG", &log);
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
        std::env::set_var("AMPUP_MEMORY_EXTRACT_GOAL_BLIND", "1");
    }
    assert!(train_log::enabled());
    // Where the markers go there is a file, so none can be made.
    std::fs::create_dir_all(log.join("v1").join("default")).unwrap();
    std::fs::write(log.join("v1").join("default").join("_by"), b"in the way").unwrap();
    let store = crate::local_store(&dir.path().join("store")).await;
    let ex = extract::Extractor::from_env().unwrap().unwrap();
    store.ensure_scope(&Scope::Org).await.unwrap();
    let ep = Episode::new(
        "doc:a",
        b"Billing export moved to Postgres after the review.",
        &["*"],
    );
    store
        .commit(&Scope::Org, "alice", &[ep], &[])
        .await
        .unwrap();
    extract::run(&store, &Scope::Org, &ex, 100).await.unwrap();
    assert!(train_log::calls(&Scope::Org).await.unwrap().is_empty());
}

/// A write that never finished leaves nothing of its call in the log: one that fails takes its file along, and one cut
/// off by a server that stopped goes at the next start, forget or sweep, or once it is old enough to be no one's.
#[tokio::test]
async fn what_an_unfinished_write_left_goes_with_a_forget() {
    if !crate::own_process("train_log::what_an_unfinished_write_left_goes_with_a_forget") {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let beside = log.join(".tmp");
    std::fs::create_dir_all(&beside).unwrap();
    unsafe {
        std::env::set_var("AMPUP_MEMORY_TRAIN_LOG", &log);
        std::env::set_var("AMPUP_MEMORY_TEST", "left_for_secs=4");
    }
    let left = |name: &str, secs: u64| {
        let f = std::fs::File::create_new(beside.join(name)).unwrap();
        std::io::Write::write_all(&mut &f, b"xleft").unwrap();
        let at = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
        f.set_modified(at).unwrap();
    };
    let there = || {
        let files = std::fs::read_dir(&beside).unwrap();
        let mut names: Vec<_> =
            (files.map(|f| f.unwrap().file_name().into_string().unwrap())).collect();
        names.sort();
        names
    };
    // At the start: an older server's, and one of a name no write here gives.
    left("record.json.aB3dE6g8", 60);
    left("notes", 60);
    assert!(train_log::enabled());
    assert_eq!(there(), ["notes"]);

    // With each path that takes calls out, even where it finds none of its own.
    let store = crate::local_store(&dir.path().join("store")).await;
    let scope = Scope::parse("org:acme").unwrap();
    store.ensure_scope(&scope).await.unwrap();
    let mine = "0b7a3b1e-6a55-4c0e-9d5e-0d6a4f1c2b3a";
    for by in ["forget", "purge", "delete", "sweep"] {
        left(mine, 60);
        match by {
            "forget" => drop(
                train_log::purge_ref(&scope, "episode", "none")
                    .await
                    .unwrap(),
            ),
            "purge" => drop(train_log::purge_scope(&scope).await.unwrap()),
            "delete" => train_log::purge_org("acme").await.unwrap(),
            _ => drop(memstore::train_data::sweep(&store, None).await.unwrap()),
        }
        assert_eq!(there(), ["notes"], "{by}");
    }

    // One that may be another process's still stays, and goes by itself.
    left(mine, 0);
    train_log::purge_ref(&scope, "episode", "none")
        .await
        .unwrap();
    assert_eq!(there(), [mine, "notes"]);
    tokio::time::sleep(std::time::Duration::from_secs(7)).await;
    assert_eq!(there(), ["notes"]);

    // A write that can't be put in place.
    let files = memstore::whole_files::Folder::open(log.to_str().unwrap()).unwrap();
    files
        .put("v1/a/one", b"xleft".to_vec(), false)
        .await
        .unwrap();
    let mode = |m| std::fs::set_permissions(log.join("v1/a"), std::fs::Permissions::from_mode(m));
    mode(0o555).unwrap();
    let put = files.put("v1/a/two", b"xleft".to_vec(), false).await;
    mode(0o755).unwrap();
    assert!(put.is_err());
    assert_eq!(there(), ["notes"]);
}
