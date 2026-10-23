//! Goal-oriented extraction end to end: recorded calls about a deal are read by a goal into cited facts,
//! summarised per audience (a rep on both calls, a teammate on one, an outsider on none), read back in a brief,
//! backfilled when the goal's next version adds a predicate (asking only that), costed per episode type, rolled
//! back by withdrawing the extractor, and cited by logged answers only where the caller may read the facts.
//!
//! A real `memstore serve --local` reads and summarises; the model is a fake OpenAI-compatible server that
//! answers extraction and summary prompts from what they contain, and reports what each reply cost.

use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use memstore::{Episode, MAIN, Scope};
use serde_json::{Value, json};

pub(crate) const CALL_A: &str =
    "Dana: our pain is that call scoring is manual and nobody trusts it.";
pub(crate) const CALL_B: &str = "Mark: we also looked at Gong, and the budget is 50k for the year.";
pub(crate) const REP: &str = "rep@acme.com";

pub(crate) fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Every prompt the fake model was sent.
#[derive(Default)]
pub(crate) struct Model {
    pub(crate) prompts: Vec<String>,
}

/// The fake model's answer to one prompt: facts for an extraction (only the predicates it was offered), a
/// scorecard for a summary that says which calls' facts it was shown.
fn answer(prompt: &str) -> Value {
    if prompt.contains("You derive the state of") {
        let saw_b = prompt.contains("Gong");
        let ids: Vec<String> = prompt
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .filter(|w| w.len() == 36 && w.matches('-').count() == 4)
            .map(String::from)
            .collect();
        let note = if saw_b {
            "both calls"
        } else if prompt.contains("ten seats") {
            "calls A and C"
        } else {
            "call A only"
        };
        return json!({"items": [], "elements": [
            {"element": "pain", "status": "confirmed", "note": note, "cites": ids},
            {"element": "competition", "status": if saw_b { "identified" } else { "none" }, "note": note, "cites": []},
        ]});
    }
    if !prompt.contains("Predicates by subject") {
        return json!({"rows": []});
    }
    let offered = |p: &str| prompt.contains(&format!("  - {p}:"));
    let mut facts = vec![];
    if prompt.contains("call scoring is manual") && offered("pain") {
        facts.push(
            json!({"subject": "deal:D1", "predicate": "pain", "value": "manual call scoring",
                          "quote": "call scoring is manual and nobody trusts it", "at": 0}),
        );
    }
    if prompt.contains("looked at Gong") {
        if offered("competitor") {
            facts.push(
                json!({"subject": "deal:D1", "predicate": "competitor", "value": "Gong",
                              "quote": "we also looked at Gong", "at": 0}),
            );
        }
        if offered("budget_note") {
            facts.push(json!({"subject": "deal:D1", "predicate": "budget_note", "value": "50k for the year",
                              "quote": "the budget is 50k for the year", "at": 0}));
        }
    }
    // An email: a predicate only the email catalog declares, one the goal's slice adds, and one nothing
    // declares.
    if prompt.contains("attached the pricing deck") && offered("attachment_sent") {
        let quote = "I attached the pricing deck for review";
        facts.push(json!({"subject": "deal:D1", "predicate": "attachment_sent",
                          "value": "pricing deck", "quote": quote, "at": 1}));
        if offered("demo_format") {
            facts.push(
                json!({"subject": "deal:D1", "predicate": "demo_format", "value": "a live demo",
                              "quote": quote, "at": 1}),
            );
        }
        facts.push(
            json!({"subject": "deal:D1", "predicate": "mood", "value": "keen", "quote": quote, "at": 1}),
        );
    }
    // An email that agrees a meeting: the meeting is an item with its time, and one fact nothing declares.
    if prompt.contains("Thursday at 3pm CT works") && offered("starts_at") {
        let quote = "Thursday at 3pm CT works for us, confirmed";
        facts.push(
            json!({"subject": "M1", "predicate": "step", "value": "confirms Thursday 3pm CT",
                          "quote": quote, "at": 1}),
        );
        facts.push(json!({"subject": "M1", "predicate": "starts_at",
                          "value": "2026-10-22T15:00:00-05:00", "quote": quote, "at": 1}));
        facts.push(
            json!({"subject": "M1", "predicate": "for_deal", "value": "deal:D1",
                          "quote": quote, "at": 1}),
        );
        facts.push(
            json!({"subject": "deal:D1", "predicate": "mood", "value": "keen",
                          "quote": quote, "at": 1}),
        );
    }
    // Meetings at a clock time the text gives with no zone: the model writes it as stated, with no offset; and
    // one with a zone it drops the time of.
    for (quote, value) in [
        (
            "schedule a meeting with this group for 9:30 am this Wednesday",
            "2026-10-21T09:30:00",
        ),
        (
            "Could we do 9:30 am Thursday instead",
            "2026-10-22T09:30:00",
        ),
        (
            "available tomorrow, Tuesday, October 20 at 3pmEST",
            "2026-10-20",
        ),
        ("we meet at 9:00 am in the year 2999", "2999-01-01T09:00:00"),
        (
            "Wednesday, Oct 28 at 9:30 am works for most",
            "2026-10-28T09:30:00",
        ),
        (
            "we meet at 11:30 pm at the end of time",
            "+262143-12-31T23:30:00",
        ),
    ] {
        if prompt.contains(quote) && offered("starts_at") {
            facts.push(
                json!({"subject": "M1", "predicate": "step", "value": "proposes a meeting",
                              "quote": quote, "at": 1}),
            );
            facts.push(
                json!({"subject": "M1", "predicate": "starts_at", "value": value,
                              "quote": quote, "at": 1}),
            );
        }
    }
    // A promise whose owner is the bare address the email shows. A forward repeats it word for word, and
    // adds a fact nothing declares.
    if prompt.contains("calendar invite accordingly") && offered("owner") {
        let quote = "Thursday works, talk then.";
        facts.push(
            json!({"subject": "C1", "predicate": "action", "value": "send the calendar invite",
                          "quote": quote, "at": 2}),
        );
        facts.push(
            json!({"subject": "C1", "predicate": "owner", "value": "dana@prospect.com",
                          "quote": quote, "at": 2}),
        );
        if prompt.contains("Forwarded message") {
            facts.push(
                json!({"subject": "deal:D1", "predicate": "mood", "value": "glum",
                              "quote": quote, "at": 2}),
            );
        }
        // A forward that adds a due date to the promise it repeats.
        if prompt.contains("by Friday please") {
            facts.push(
                json!({"subject": "C1", "predicate": "due", "value": "2026-10-23",
                              "quote": quote, "at": 2}),
            );
        }
    }
    // A Slack thread names the customer by name, and once by a CRM id the text alone gives.
    if prompt.contains("export button fails") && offered("blocker") {
        for (subject, value) in [
            ("deal:Globex Capital", "export button fails"),
            ("deal:9876543210", "latency on the workspace"),
        ] {
            facts.push(
                json!({"subject": subject, "predicate": "blocker", "value": value,
                              "quote": "the export button fails for them", "at": 0}),
            );
        }
    }
    if prompt.contains("ten seats") && offered("requirement") {
        facts.push(
            json!({"subject": "deal:D1", "predicate": "requirement", "value": "ten seats",
                          "quote": "we need ten seats by March", "at": 0}),
        );
    }
    json!({"facts": facts})
}

/// An OpenAI-compatible `/v1/chat/completions` on a free port; every reply costs 1000 tokens in and 50 out.
pub(crate) async fn fake_model(model: Arc<Mutex<Model>>) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (conn, _) = listener.accept().await.unwrap();
            let model = model.clone();
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
                    let model = model.clone();
                    async move {
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        let prompt = v["messages"][0]["content"].as_str().unwrap().to_string();
                        let reply = answer(&prompt);
                        model.lock().unwrap().prompts.push(prompt);
                        let content = format!("```json\n{reply}\n```");
                        let out = json!({"choices": [{"message": {"role": "assistant", "content": content}}],
                                         "usage": {"prompt_tokens": 1000, "completion_tokens": 50}});
                        Ok::<_, hyper::Error>(
                            Response::builder()
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from(out.to_string())))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(conn), svc)
                    .await;
            });
        }
    });
    port
}

/// The goal: deals, its facts extracted, scored on pain and competition, summarised as soon as a call comes in.
fn goal(version_adds_budget: bool) -> memstore::goal::Goal {
    let mut g = json!({
        "id": "deals", "statement": "Know where every deal stands.", "status": "active", "extract": true,
        "sources": {"prefixes": ["ampup:meeting:"]},
        "aggregates": {"subject": "deal", "every": 1,
                       "elements": {"pain": ["pain"], "competition": ["competitor"]}},
    });
    if version_adds_budget {
        g["schema"] = json!({"types": {"deal": {"predicates": {
            "budget_note": {"type": "string", "description": "the budget as stated"}}}}});
    }
    memstore::goal::Goal::parse(&g.to_string()).unwrap()
}

/// Two calls about deal D1: A is the team's (the local caller's group) and the rep's; B is the rep's alone.
async fn fill(dir: &std::path::Path) {
    let store = crate::local_store(dir).await;
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();
    memstore::goal::set(&store, &scope, MAIN, "admin", goal(false))
        .await
        .unwrap();
    let call = |id: &str, said: &str, acl: &[&str]| {
        let body = json!({"meeting": format!("meeting:{id}"),
                          "participants": [{"id": format!("rep:{REP}"), "name": "Rep"}],
                          "turns": [{"speaker": said.split(':').next().unwrap(), "start_time": 1.0,
                                     "text": said.split_once(": ").unwrap().1}]});
        let mut e = Episode::sourced(
            &format!("ampup:meeting:{id}"),
            body.to_string().as_bytes(),
            acl,
        );
        e.about = vec![format!("meeting:{id}"), "deal:D1".into()];
        e
    };
    let a = call("A", CALL_A, &["group:local", &format!("user:{REP}")]);
    let b = call("B", CALL_B, &[&format!("user:{REP}")]);
    store
        .commit(&scope, "connector", &[a, b], &[])
        .await
        .unwrap();
}

pub(crate) struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub(crate) fn memstore(dir: &std::path::Path, model_port: u16) -> Command {
    let models = format!("{}/.cache/memstore/models", std::env::var("HOME").unwrap());
    let mut c = Command::new(env!("CARGO_BIN_EXE_memstore"));
    c.env("HOME", dir.with_extension("home"))
        .env(
            "MEMSTORE_MODEL_DIR",
            std::env::var("MEMSTORE_MODEL_DIR").unwrap_or(models),
        )
        .env("MEMSTORE_EXTRACT", "openai")
        .env(
            "MEMSTORE_EXTRACT_URL",
            format!("http://127.0.0.1:{model_port}/v1"),
        )
        .env("MEMSTORE_EXTRACT_MODEL", "fake-model")
        .env("MEMSTORE_EXTRACT_SECS", "1")
        .env("MEMSTORE_EXTRACT_PRICE", "3,15")
        // Extraction is under test, not compiling.
        .env("MEMSTORE_COMPILE", "off")
        .env_remove("MEMSTORE_AGGREGATE_MODEL")
        .env_remove("MEMSTORE_EXTRACT_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("MEMSTORE_CALLER_IDENTITY")
        .env_remove("MEMSTORE_SERVE_BIND");
    c
}

pub(crate) async fn serve(dir: &std::path::Path, port: u16, model_port: u16) -> Server {
    serve_logging(dir, port, model_port, Stdio::inherit()).await
}

/// [`serve`], its log written to `log`.
async fn serve_logging(dir: &std::path::Path, port: u16, model_port: u16, log: Stdio) -> Server {
    let child = memstore(dir, model_port)
        .args(["serve", "--local"])
        .arg(dir)
        .args(["org", &port.to_string()])
        .env("MEMSTORE_METRICS_PORT", free_port().to_string())
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .unwrap();
    let server = Server(child);
    let up = Instant::now();
    while reqwest::get(format!("http://127.0.0.1:{port}/"))
        .await
        .is_err()
    {
        assert!(
            up.elapsed() < Duration::from_secs(60),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    server
}

/// A `memstore` command on the stopped server's directory, its stdout as JSON (or text).
pub(crate) fn cli(dir: &std::path::Path, model_port: u16, args: &[&str]) -> (bool, String) {
    let out = memstore(dir, model_port)
        .args(args)
        .arg("--local")
        .arg(dir)
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    (out.status.success(), text)
}

pub(crate) fn json_of(text: &str) -> Value {
    let start = text
        .find('{')
        .unwrap_or_else(|| panic!("no JSON in {text}"));
    let end = text.rfind('}').unwrap();
    serde_json::from_str(&text[start..=end]).unwrap_or_else(|e| panic!("{e}: {text}"))
}

async fn mcp(port: u16, tool: &str, args: Value) -> (bool, String) {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": tool, "arguments": args}});
    let v: Value = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .body(call.to_string())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let r = &v["result"];
    (
        r["isError"].as_bool() != Some(true) && v.get("error").is_none(),
        r["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
    )
}

/// Serve until the local caller's brief on D1 is summarised, then stop.
pub(crate) async fn read_and_summarise(dir: &std::path::Path, model_port: u16) {
    let port = free_port();
    let _server = serve(dir, port, model_port).await;
    let start = Instant::now();
    loop {
        let (ok, text) = mcp(port, "get_brief", json!({"subject": "deal:D1"})).await;
        if ok && text.contains("\"summarised\": true") {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "D1 was never summarised: {text}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

pub(crate) fn brief(dir: &std::path::Path, model_port: u16, reader: &str) -> Value {
    let (ok, text) = cli(dir, model_port, &["brief", "org", reader, "deal:D1"]);
    assert!(ok, "{text}");
    json_of(&text)
}

pub(crate) fn note_of(b: &Value, element: &str) -> String {
    b["scorecard"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["element"] == element)
        .map(|e| e["note"].as_str().unwrap_or_default().to_string())
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn calls_become_cited_facts_and_each_reader_gets_the_widest_summary_they_may_read() {
    let model = Arc::new(Mutex::new(Model::default()));
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    fill(dir.path()).await;
    read_and_summarise(dir.path(), model_port).await;

    // The rep was on both calls: the summary over both, and both calls' facts, each citing its turn.
    let rep = brief(dir.path(), model_port, REP);
    assert_eq!(rep["summarised"], true, "{rep}");
    assert_eq!(note_of(&rep, "pain"), "both calls", "{rep}");
    let says: Vec<&str> = rep["facts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["says"].as_str().unwrap())
        .collect();
    assert!(says.contains(&"pain = manual call scoring"), "{rep}");
    assert!(says.contains(&"competitor = Gong"), "{rep}");
    assert!(
        rep["facts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["at"].is_string() && f["quote"].is_string()),
        "every fact cites where it was said: {rep}"
    );

    // A teammate on call A only: a summary of call A, never one drawing on B; only A's fact.
    let mate = brief(dir.path(), model_port, "amy@acme.com:local");
    assert_eq!(mate["summarised"], true, "{mate}");
    assert_eq!(note_of(&mate, "pain"), "call A only", "{mate}");
    assert!(!mate.to_string().contains("Gong"), "{mate}");

    // Refused: someone on neither call reads nothing about D1.
    let outsider = brief(dir.path(), model_port, "eve@other.com");
    assert_eq!(outsider["summarised"], false, "{outsider}");
    assert_eq!(outsider["facts"], json!([]), "{outsider}");
    assert_eq!(outsider["scorecard"], json!([]), "{outsider}");
    // Not even that a summary exists.
    assert_eq!(outsider["covers"], json!([]), "{outsider}");

    // The summary for the teammate was made from call A's facts alone: the model never saw B for it.
    let prompts = model.lock().unwrap().prompts.clone();
    let summaries: Vec<&String> = prompts
        .iter()
        .filter(|p| p.contains("You derive the state of"))
        .collect();
    assert_eq!(summaries.len(), 2, "one summary per audience");
    assert!(summaries.iter().any(|p| !p.contains("Gong")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_goal_version_backfills_only_what_it_adds_and_can_be_withdrawn_and_rerun() {
    let model = Arc::new(Mutex::new(Model::default()));
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    fill(dir.path()).await;
    read_and_summarise(dir.path(), model_port).await;

    // Version 2 adds deal.budget_note.
    {
        let store = crate::local_store(dir.path()).await;
        memstore::goal::set(&store, &Scope::Org, MAIN, "admin", goal(true))
            .await
            .unwrap();
    }
    let backfill = |args: &[&str]| {
        let mut a = vec!["goal", "backfill", "org", "deals"];
        a.extend_from_slice(args);
        let (ok, text) = cli(dir.path(), model_port, &a);
        assert!(ok, "{text}");
        json_of(&text)
    };
    let dry = backfill(&["--dry-run"]);
    assert_eq!(
        (dry["read_whole"].clone(), dry["read_since"].clone()),
        (json!(0), json!(2)),
        "{dry}"
    );
    assert_eq!(dry["estimated"], true);
    let before = model.lock().unwrap().prompts.len();
    assert_eq!(
        before,
        model.lock().unwrap().prompts.len(),
        "a dry run asks the model nothing"
    );

    let run = backfill(&[]);
    assert_eq!(run["read_since"], 2, "{run}");
    assert_eq!(run["facts"], 1, "only B states a budget: {run}");
    assert_eq!(
        (run["input_tokens"].clone(), run["output_tokens"].clone()),
        (json!(2000), json!(100))
    );
    // Each call was asked only what version 2 adds.
    let asked: Vec<String> = model.lock().unwrap().prompts[before..].to_vec();
    assert_eq!(asked.len(), 2);
    for p in &asked {
        assert!(p.contains("  - budget_note:"), "{p}");
        assert!(
            !p.contains("  - pain:") && !p.contains("  - competitor:"),
            "asked again: {p}"
        );
    }
    // A second run reads nothing.
    let again = backfill(&[]);
    assert_eq!(
        (again["read_since"].clone(), again["read_whole"].clone()),
        (json!(0), json!(0)),
        "{again}"
    );

    // What the goal's reads cost, by episode type: two first reads and two backfill reads of sales calls.
    let (ok, text) = cli(dir.path(), model_port, &["goal", "stats", "org", "deals"]);
    assert!(ok, "{text}");
    let stats = json_of(&text);
    let calls = &stats["cost_by_episode_type"]["sales_call"];
    assert_eq!(calls["reads"], 4, "{stats}");
    assert_eq!(calls["input_tokens"], 4000, "{stats}");
    assert_eq!(calls["output_tokens"], 200, "{stats}");
    assert_eq!(calls["usd_per_read"], json!(0.0038), "{stats}");
    assert_eq!(
        (
            stats["episodes"].clone(),
            stats["read"].clone(),
            stats["pending"].clone()
        ),
        (json!(2), json!(2), json!(0))
    );
    assert_eq!(stats["facts"]["v2"], 1, "{stats}");
    // And what summarising cost: one model call per audience's run (the rep's and the team's).
    let agg = &stats["aggregation_cost"];
    assert_eq!(agg["reads"], 2, "{stats}");
    assert_eq!(
        (agg["input_tokens"].clone(), agg["output_tokens"].clone()),
        (json!(2000), json!(100)),
        "{stats}"
    );

    // Withdrawing version 2's extractor takes its facts and its reads back: the backfill is owed again.
    let refused = cli(
        dir.path(),
        model_port,
        &["retract-facts", "org", "--extractor", "goal:deals"],
    );
    assert!(!refused.0, "only an extractor is withdrawn: {}", refused.1);
    let none = cli(
        dir.path(),
        model_port,
        &[
            "retract-facts",
            "org",
            "--extractor",
            "extract:fake-model@g1/goal:deals@v",
        ],
    );
    assert!(
        none.1.contains(" 0 facts"),
        "a prefix takes whole actors only: {}",
        none.1
    );
    let (ok, text) = cli(
        dir.path(),
        model_port,
        &[
            "retract-facts",
            "org",
            "--extractor",
            "extract:fake-model@g1/goal:deals@v2",
        ],
    );
    assert!(ok && text.contains(" 1 facts"), "{text}");
    let rep = brief(dir.path(), model_port, REP);
    assert!(!rep.to_string().contains("budget_note"), "{rep}");
    assert_eq!(
        backfill(&["--dry-run"])["read_since"],
        2,
        "the withdrawn reads are owed again"
    );
    let rerun = backfill(&[]);
    assert_eq!(rerun["facts"], 1, "{rerun}");
    assert!(
        brief(dir.path(), model_port, REP)
            .to_string()
            .contains("budget_note = 50k for the year")
    );

    // One fact retracted by id: no reader sees it.
    let pain = rep["facts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["says"] == "pain = manual call scoring")
        .unwrap()["fact_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (ok, text) = cli(
        dir.path(),
        model_port,
        &["retract-facts", "org", "--fact", &pain],
    );
    assert!(ok && text.contains(" 1 facts"), "{text}");
    assert!(
        !brief(dir.path(), model_port, REP)
            .to_string()
            .contains(&pain)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn answers_are_logged_only_with_facts_the_caller_may_read() {
    let model = Arc::new(Mutex::new(Model::default()));
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    fill(dir.path()).await;
    read_and_summarise(dir.path(), model_port).await;
    let rep = brief(dir.path(), model_port, REP);
    let fact = |says: &str| -> String {
        rep["facts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["says"] == says)
            .unwrap()["fact_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let (on_a, on_b) = (
        fact("pain = manual call scoring"),
        fact("competitor = Gong"),
    );

    let port = free_port();
    {
        let _server = serve(dir.path(), port, model_port).await;
        let (ok, text) = mcp(port, "log_answer", json!({"question": "What hurts at D1?", "cited": [on_a],
                                                         "goal": "deals", "answer": "Manual call scoring."})).await;
        assert!(ok, "{text}");
        let id = json_of(&text)["answer_id"].as_str().unwrap().to_string();
        // Refused: citing a fact from call B, which the local caller can't read, alone or beside A's; and an
        // id that isn't a fact, with the same words.
        for cited in [json!([on_b]), json!([on_a, on_b]), json!(["not-a-fact"])] {
            let (ok, text) =
                mcp(port, "log_answer", json!({"question": "q", "cited": cited})).await;
            assert!(!ok && text.contains("not facts you can read"), "{text}");
        }
        let (ok, text) = mcp(
            port,
            "log_answer",
            json!({"question": "q", "cited": [], "goal": "nope"}),
        )
        .await;
        assert!(!ok, "{text}");
        let (ok, text) = mcp(
            port,
            "log_answer",
            json!({"answer_id": id, "rating": "helpful"}),
        )
        .await;
        assert!(ok, "{text}");
        let (ok, _) = mcp(
            port,
            "log_answer",
            json!({"answer_id": "someone-elses", "rating": "helpful"}),
        )
        .await;
        assert!(!ok);
    }
    let log = |dir: &std::path::Path| -> Vec<Value> {
        let (ok, text) = cli(dir, model_port, &["qa-log", "org", "--goal", "deals"]);
        assert!(ok, "{text}");
        text.lines()
            .filter(|l| l.starts_with('{'))
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };
    let logged = log(dir.path());
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert_eq!(logged[0]["rating"], "helpful");
    assert_eq!(logged[0]["cited"], json!([on_a]));

    // The fact it cited is retracted: the answer goes with it.
    let (ok, text) = cli(
        dir.path(),
        model_port,
        &["retract-facts", "org", "--fact", &on_a],
    );
    assert!(ok, "{text}");
    assert!(log(dir.path()).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_brief_pinned_to_a_branch_reads_that_branchs_summary() {
    let model = Arc::new(Mutex::new(Model::default()));
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    fill(dir.path()).await;
    read_and_summarise(dir.path(), model_port).await;
    // A branch from main as summarised so far; then a third call lands on main and is summarised.
    {
        let store = crate::local_store(dir.path()).await;
        store
            .create_branch(&Scope::Org, "before", "admin")
            .await
            .unwrap();
        let body = json!({"meeting": "meeting:C", "participants": [],
                          "turns": [{"speaker": "Dana", "start_time": 1.0,
                                     "text": "we also looked at Gong for the team"}]});
        let mut c = Episode::sourced(
            "ampup:meeting:C",
            body.to_string().as_bytes(),
            &["group:local"],
        );
        c.about = vec!["meeting:C".into(), "deal:D1".into()];
        store
            .commit(&Scope::Org, "connector", &[c], &[])
            .await
            .unwrap();
    }
    let port = free_port();
    let _server = serve(dir.path(), port, model_port).await;
    let brief_on = |branch: Option<&'static str>| async move {
        let url = match branch {
            Some(b) => format!("http://127.0.0.1:{port}/brief?branch={b}"),
            None => format!("http://127.0.0.1:{port}/brief"),
        };
        let v: Value = reqwest::Client::new()
            .post(url)
            .body(json!({"subject": "deal:D1"}).to_string())
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        v
    };
    // Main's summary for the local caller comes to draw on call C (it saw Gong); the branch's never does.
    let start = Instant::now();
    loop {
        let main = brief_on(None).await;
        if note_of(&main, "pain") == "both calls" {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "main was never summarised again: {main}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    let before = brief_on(Some("before")).await;
    assert_eq!(before["summarised"], true, "{before}");
    assert_eq!(note_of(&before, "pain"), "call A only", "{before}");
    assert!(!before.to_string().contains("Gong"), "{before}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reader_on_calls_reached_two_ways_gets_a_summary_over_both_after_asking() {
    let model = Arc::new(Mutex::new(Model::default()));
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    fill(dir.path()).await;
    // Call C is Amy's own; she reads A through her group. No ACL entry alone reads both.
    {
        let store = crate::local_store(dir.path()).await;
        let body = json!({"meeting": "meeting:C", "participants": [],
                          "turns": [{"speaker": "Amy", "start_time": 1.0,
                                     "text": "we need ten seats by March"}]});
        let mut c = Episode::sourced(
            "ampup:meeting:C",
            body.to_string().as_bytes(),
            &["user:amy@acme.com"],
        );
        c.about = vec!["meeting:C".into(), "deal:D1".into()];
        store
            .commit(&Scope::Org, "connector", &[c], &[])
            .await
            .unwrap();
    }
    read_and_summarise(dir.path(), model_port).await;

    // First read: the widest summary she may read covers one of her two calls, and says so.
    let amy = "amy@acme.com:local";
    let first = brief(dir.path(), model_port, amy);
    assert_eq!(
        first["covers"],
        json!([{"goal": "deals", "episodes": 1, "of": 2}]),
        "{first}"
    );
    assert!(first["partial"].is_string(), "{first}");
    // The next aggregation builds the one she asked for: over A and C, never B.
    let (ok, text) = cli(dir.path(), model_port, &["aggregate", "org"]);
    assert!(ok, "{text}");
    let after = brief(dir.path(), model_port, amy);
    assert_eq!(
        after["covers"],
        json!([{"goal": "deals", "episodes": 2, "of": 2}]),
        "{after}"
    );
    assert!(after.get("partial").is_none(), "{after}");
    assert_eq!(note_of(&after, "pain"), "calls A and C", "{after}");
    assert!(!after.to_string().contains("Gong"), "{after}");
    // Nothing more to build; the outsider still reads nothing; the rep still gets theirs.
    let (ok, text) = cli(dir.path(), model_port, &["aggregate", "org"]);
    assert!(ok && text.contains("0 subjects"), "{text}");
    assert_eq!(
        brief(dir.path(), model_port, "eve@other.com")["summarised"],
        false
    );
    assert_eq!(
        note_of(&brief(dir.path(), model_port, REP), "pain"),
        "both calls"
    );

    // Forgetting Amy takes the summary made for her: she is back to the one over call A.
    {
        let store = crate::local_store(dir.path()).await;
        store
            .forget_in(&Scope::Org.namespace(), "amy@acme.com")
            .await
            .unwrap();
    }
    let forgotten = brief(dir.path(), model_port, amy);
    assert_eq!(note_of(&forgotten, "pain"), "call A only", "{forgotten}");
}

/// A goal tried on episodes before it is set: read with what it would offer, nothing committed, and only
/// episodes the caller may read.
#[tokio::test(flavor = "multi_thread")]
async fn a_goal_is_tried_on_episodes_the_caller_reads_and_nothing_is_kept() {
    let model = Arc::new(Mutex::new(Model::default()));
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    fill(dir.path()).await;
    let b_id = {
        let store = crate::local_store(dir.path()).await;
        let eps = store
            .newest_where(&Scope::Org, 10, &|e| e.source == "ampup:meeting:B")
            .await
            .unwrap();
        eps[0].episode_id.clone()
    };
    let port = free_port();
    let server = serve(dir.path(), port, model_port).await;
    let tried = json!({
        "id": "tried", "statement": "Know what each deal's calls say about budget.", "status": "proposed",
        "extract": true, "sources": {"prefixes": ["ampup:meeting:"]},
        "schema": {"types": {"deal": {"predicates": {
            "budget_note": {"type": "string", "description": "the budget as stated"}}}}},
    });
    let post = |body: Value| {
        let url = format!("http://127.0.0.1:{port}/goals/try");
        async move {
            let r = reqwest::Client::new()
                .post(url)
                .body(body.to_string())
                .send()
                .await
                .unwrap();
            (r.status().as_u16(), r.json::<Value>().await.unwrap())
        }
    };

    // The newest the goal reads that the local caller may: call A (B is the rep's alone).
    let (status, v) = post(json!({"goal": tried, "sample": 5})).await;
    assert_eq!(status, 200, "{v}");
    let eps = v["episodes"].as_array().unwrap();
    assert_eq!(eps.len(), 1, "{v}");
    assert_eq!(eps[0]["source"], "ampup:meeting:A", "{v}");
    assert!(
        eps[0]["facts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["predicate"] == "pain"),
        "{v}"
    );
    assert_eq!(eps[0]["tokens"]["in"], 1000, "{v}");
    assert!(
        eps[0]["text"].as_str().unwrap().contains("call scoring"),
        "{v}"
    );

    // An episode the caller may not read is not one it can try a goal on; nor are six at once.
    let (status, v) = post(json!({"goal": tried, "episode_ids": [b_id]})).await;
    assert_eq!(status, 404, "{v}");
    let six: Vec<String> = (0..6).map(|i| i.to_string()).collect();
    let (status, _) = post(json!({"goal": tried, "episode_ids": six})).await;
    assert_eq!(status, 400);
    // A goal memstore wouldn't set is refused before any model call.
    let (status, v) = post(json!({"goal": {"id": "9bad", "statement": "x"}})).await;
    assert_eq!(status, 400, "{v}");

    // Nothing was kept: no read of the goal recorded, and the goal itself is not set.
    drop(server);
    let store = crate::local_store(dir.path()).await;
    let read = store
        .extracted_on(&Scope::Org, MAIN, &memstore::extract::goals::key("tried"))
        .await
        .unwrap();
    assert!(read.is_empty(), "{read:?}");
    let session = store.pin(&Scope::Org, MAIN).await.unwrap();
    let goals = memstore::goal::list(
        &session,
        &store,
        &memstore::Principal::new("admin", &[]),
        true,
    )
    .await
    .unwrap();
    assert!(goals.iter().all(|g| g.goal.id != "tried"));
}

/// The values of `entity`'s `predicate` the local caller reads, on main.
pub(crate) async fn values(dir: &std::path::Path, entity: &str, predicate: &str) -> Vec<String> {
    let store = crate::local_store(dir).await;
    let session = store.pin(&Scope::Org, MAIN).await.unwrap();
    let who = memstore::Principal::new("amy@acme.com", &["local"]);
    session
        .lookup(&store, &who, entity, predicate, None)
        .await
        .unwrap()
        .into_iter()
        .map(|f| f.value)
        .collect()
}

/// `GET <path>` on the local server, as JSON.
async fn get(port: u16, path: &str) -> Value {
    reqwest::get(format!("http://127.0.0.1:{port}{path}"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// In a scope the sales schema types strictly, a goal over emails writes what the email catalog offers
/// (`deal.attachment_sent`, which the sales schema doesn't declare): the commit checks facts against what the
/// read offered, not the bare schema, so the run goes on. A fact no type declares is dropped on its own and
/// counted, and the facts beside it are kept. What the goal's slice adds is kept too, but a slice can only add:
/// one that would retype what the stored schema declares is refused, and the stored schema has the last word.
#[tokio::test(flavor = "multi_thread")]
async fn a_goal_keeps_what_its_episode_type_offers_in_a_strictly_typed_scope() {
    let model = Arc::new(Mutex::new(Model::default()));
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    {
        let store = crate::local_store(dir.path()).await;
        let scope = Scope::Org;
        store.ensure_scope(&scope).await.unwrap();
        let sales = memstore::query::schema::Schema::load("sales").unwrap();
        assert!(sales.predicate("deal", "attachment_sent").is_none());
        store
            .set_schema(&scope, MAIN, "admin", &sales, false)
            .await
            .unwrap();
        // A slice that would retype a predicate the schema declares is refused.
        let retype = json!({"id": "deals", "statement": "Know where every deal stands.", "status": "active",
                            "extract": true, "sources": {"prefixes": ["email:hubspot:"]},
                            "schema": {"types": {"deal": {"predicates": {
                                "next_step": {"type": "number", "description": "retyped"}}}}}});
        let refused = memstore::goal::set(
            &store,
            &scope,
            MAIN,
            "admin",
            memstore::goal::Goal::parse(&retype.to_string()).unwrap(),
        )
        .await;
        assert!(refused.is_err(), "a slice retyped deal.next_step");
        let g = json!({"id": "deals", "statement": "Know where every deal stands.", "status": "active",
                       "extract": true, "sources": {"prefixes": ["email:hubspot:"]},
                       "schema": {"types": {"deal": {"predicates": {
                           "demo_format": {"type": "string", "description": "how the demo is run"}}}}}});
        memstore::goal::set(
            &store,
            &scope,
            MAIN,
            "admin",
            memstore::goal::Goal::parse(&g.to_string()).unwrap(),
        )
        .await
        .unwrap();
        let body = json!({"message_id": "m1", "from": "dana@prospect.com", "subject": "",
                          "body": "Thanks for the call.\n\nI attached the pricing deck for review."});
        let mut e = Episode::sourced(
            "email:hubspot:m1",
            body.to_string().as_bytes(),
            &["group:local"],
        );
        e.about = vec!["deal:D1".into()];
        store.commit(&scope, "connector", &[e], &[]).await.unwrap();
    }
    let port = free_port();
    let server = serve(dir.path(), port, model_port).await;
    let start = Instant::now();
    loop {
        let v = values(dir.path(), "deal:D1", "attachment_sent").await;
        if !v.is_empty() {
            assert_eq!(v, vec!["pricing deck".to_string()]);
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the email's fact was never committed"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    assert_eq!(
        values(dir.path(), "deal:D1", "demo_format").await,
        vec!["a live demo".to_string()]
    );
    assert!(values(dir.path(), "deal:D1", "mood").await.is_empty());
    // The fact nothing declares was counted, where the doctor shows it.
    let doctor = get(port, "/doctor").await;
    assert!(
        doctor["extraction_refusals"]["facts"]
            .as_u64()
            .is_some_and(|n| n >= 1),
        "{doctor}"
    );
    drop(server);
}

/// The values of `entity`'s `predicate` that `who` reads, on main.
async fn values_as(
    dir: &std::path::Path,
    who: &memstore::Principal,
    entity: &str,
    predicate: &str,
) -> Vec<String> {
    let store = crate::local_store(dir).await;
    let session = store.pin(&Scope::Org, MAIN).await.unwrap();
    session
        .lookup(&store, who, entity, predicate, None)
        .await
        .unwrap()
        .into_iter()
        .map(|f| f.value)
        .collect()
}

/// An email as the AmpUp sink sends it: headers above a blank line, then its own text, about deal D1 and our rep.
fn sink_email(id: &str, head: &str, text: &str, acl: &[&str]) -> Episode {
    let mut e = Episode::sourced(
        &format!("email:hubspot:{id}"),
        format!("{head}\n\n{text}").as_bytes(),
        acl,
    );
    e.about = vec!["deal:D1".into(), format!("rep:{REP}")];
    e
}

const AGREED: &str =
    "Thursday at 3pm CT works for us, confirmed.\n\nThursday works, talk then.";

/// A scope the sales schema types strictly, with the `deals` goal over HubSpot emails, a `deal.meeting_proposed`
/// fact an earlier email catalog wrote, and one email (readable by the local team) that agrees a meeting and
/// promises the invite. Its episode id.
async fn sales_emails(dir: &std::path::Path) -> String {
    let store = crate::local_store(dir).await;
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();
    let sales = memstore::query::schema::Schema::load("sales").unwrap();
    store
        .set_schema(&scope, MAIN, "admin", &sales, false)
        .await
        .unwrap();
    let g = json!({"id": "deals", "statement": "Know where every deal stands.", "status": "active",
                   "extract": true, "sources": {"prefixes": ["email:hubspot:"]}});
    memstore::goal::set(
        &store,
        &scope,
        MAIN,
        "admin",
        memstore::goal::Goal::parse(&g.to_string()).unwrap(),
    )
    .await
    .unwrap();
    // What the email catalog used to offer, written as its read wrote it, from an email the goal doesn't read.
    let old = memstore::query::schema::Schema::parse(
        &json!({"name": "email", "types": {"deal": {"predicates": {
            "meeting_proposed": {"type": "date", "card": "many"}}}}})
        .to_string(),
    )
    .unwrap();
    let mut e0 = Episode::sourced(
        "email:gmail:old",
        b"From: dana@prospect.com\n\nCould we meet on the 27th?",
        &["group:local"],
    );
    e0.about = vec!["deal:D1".into()];
    store
        .commit(&scope, "connector", &[e0.clone()], &[])
        .await
        .unwrap();
    let f = memstore::Fact::new("deal:D1", "meeting_proposed", "2026-10-27").from_episodes(&[&e0]);
    store
        .commit_extracted(
            &scope,
            "extract:old",
            &[f],
            &[memstore::Extraction {
                episode_id: e0.episode_id.clone(),
                extractor: "old".into(),
                facts: 1,
                tokens: None,
            }],
            &[],
            Some(&old),
        )
        .await
        .unwrap();
    let e1 = sink_email(
        "e1",
        "From: dana@prospect.com\nTo: rep@acme.com\nDate: 2026-10-20T10:00:00+00:00\nSubject: Re: demo",
        AGREED,
        &["group:local", &format!("user:{REP}")],
    );
    store
        .commit(&scope, "connector", std::slice::from_ref(&e1), &[])
        .await
        .unwrap();
    e1.episode_id
}

/// Wait up to 30 seconds for `who` to read a value of `entity`'s `predicate`; its values.
async fn eventually(
    dir: &std::path::Path,
    who: &memstore::Principal,
    entity: &str,
    predicate: &str,
) -> Vec<String> {
    let start = Instant::now();
    loop {
        let v = values_as(dir, who, entity, predicate).await;
        if !v.is_empty() {
            return v;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{entity} {predicate} was never committed"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// An email that agrees a meeting, in a scope the sales schema types strictly. The meeting is an item with its
/// time (`meeting_plan`, whose status aggregation derives), not a date per proposal on the deal; a
/// `deal.meeting_proposed` fact an earlier catalog wrote still reads. The promise's owner, which the sales schema
/// types as a ref to a rep or contact, is offered as one, and the bare address the model writes becomes
/// `contact:<address>`. A refused fact is logged with its subject and value, and `/doctor` shows it to a caller
/// who may read its episode.
#[tokio::test(flavor = "multi_thread")]
async fn an_email_records_the_meeting_it_agrees_and_who_owns_its_promise() {
    let model = Arc::new(Mutex::new(Model::default()));
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let e1 = sales_emails(dir.path()).await;
    let amy = memstore::Principal::new("amy@acme.com", &["local"]);
    let log_path = dir.path().with_extension("log");
    let log = std::fs::File::create(&log_path).unwrap();
    let port = free_port();
    let server = serve_logging(dir.path(), port, model_port, log.into()).await;
    // Items are numbered in the order the model opened them: the meeting, then the promise.
    let item = |t: &str| format!("{t}:{}#{}", &e1[..8], if t == "commitment" { 2 } else { 1 });
    assert_eq!(
        eventually(dir.path(), &amy, &item("commitment"), "owner").await,
        vec!["contact:dana@prospect.com".to_string()]
    );
    assert_eq!(
        eventually(dir.path(), &amy, &item("meeting_plan"), "starts_at").await,
        vec!["2026-10-22T20:00:00Z".to_string()]
    );
    assert_eq!(
        values_as(dir.path(), &amy, &item("meeting_plan"), "step").await,
        vec!["confirms Thursday 3pm CT".to_string()]
    );
    assert_eq!(
        values_as(dir.path(), &amy, &item("meeting_plan"), "for_deal").await,
        vec!["deal:D1".to_string()]
    );
    assert_eq!(
        values_as(dir.path(), &amy, "deal:D1", "meeting_proposed").await,
        vec!["2026-10-27".to_string()]
    );
    let prompts = model.lock().unwrap().prompts.join("\n");
    assert!(
        prompts.contains("  - owner: ref to rep/contact"),
        "{prompts}"
    );
    assert!(!prompts.contains("meeting_proposed"), "{prompts}");
    let doctor = get(port, "/doctor").await;
    let last = &doctor["extraction_refusals"]["last_refused"];
    assert_eq!(last["episode_id"], e1.as_str(), "{doctor}");
    assert_eq!(last["why"], "schema (mood): deal:D1 = \"keen\"", "{doctor}");
    drop(server);
    let log = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        log.contains(&format!(
            "extract {e1} with goal deals: dropped a fact: schema (mood): deal:D1 = \"keen\""
        )),
        "{log}"
    );
}

/// A meeting time the email gives with no zone is the writer's: in the zone its `Timezone:` header names, else in
/// the offset of its `Date:` header (here an RFC 2822 one), and the model is told which and when the email was
/// sent there. A timestamp the model writes as a bare date for a quote that states a time of day is refused
/// (`time_dropped`) rather than stored as midnight, and logged.
#[tokio::test(flavor = "multi_thread")]
async fn a_meeting_keeps_the_time_of_day_its_email_states_in_the_writers_zone() {
    let model = Arc::new(Mutex::new(Model::default()));
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    sales_emails(dir.path()).await;
    // Sent 2026-10-19T18:09Z: 11:09 in Los Angeles.
    let sent = 1_792_433_340_000_000;
    let email = |id: &str, head: &str, text: &str| {
        let mut e = sink_email(id, head, text, &["group:local"]);
        e.occurred_at = sent;
        e
    };
    let la = email(
        "tz1",
        "From: rep@acme.com\nTo: dana@prospect.com\nDate: 2026-10-19T18:09:00Z\nTimezone: America/Los_Angeles\nSubject: next steps",
        "Hi all,\n\nCan you schedule a meeting with this group for 9:30 am this Wednesday?",
    );
    let offset = email(
        "tz2",
        "From: rep@acme.com\nTo: dana@prospect.com\nDate: Mon, 19 Oct 2026 11:09:00 -0700\nSubject: next steps",
        "Hi all,\n\nCould we do 9:30 am Thursday instead?",
    );
    let dropped = email(
        "tz3",
        "From: rep@acme.com\nTo: dana@prospect.com\nDate: 2026-10-19T18:09:00Z\nSubject: Penny",
        "Hi all,\n\nPenny is available tomorrow, Tuesday, October 20 at 3pmEST.",
    );
    // Times no meeting is at: refused, and the reader goes on.
    let far = email(
        "tz4",
        "From: rep@acme.com\nDate: 2026-10-19T18:09:00Z\nTimezone: America/Los_Angeles\nSubject: later",
        "Hi all,\n\nOK, we meet at 9:00 am in the year 2999.",
    );
    let end = email(
        "tz5",
        "From: rep@acme.com\nDate: 2026-10-19T18:09:00Z\nTimezone: America/Los_Angeles\nSubject: later",
        "Hi all,\n\nOK, we meet at 11:30 pm at the end of time.",
    );
    // Someone outside, with no `Timezone:`, and a `Date:` in UTC as the CRM stamps every email: the writer's
    // zone is unknown, so the time is refused rather than read as UTC.
    let unzoned = email(
        "tz6",
        "From: sam@prospect.com\nTo: rep@acme.com\nDate: 2026-10-19T18:09:00Z\nSubject: test group",
        "Hi all,\n\nWednesday, Oct 28 at 9:30 am works for most of the group.",
    );
    {
        let store = crate::local_store(dir.path()).await;
        store
            .commit(
                &Scope::Org,
                "connector",
                &[
                    la.clone(),
                    offset.clone(),
                    dropped.clone(),
                    far.clone(),
                    end.clone(),
                    unzoned.clone(),
                ],
                &[],
            )
            .await
            .unwrap();
    }
    let amy = memstore::Principal::new("amy@acme.com", &["local"]);
    let log_path = dir.path().with_extension("log");
    let log = std::fs::File::create(&log_path).unwrap();
    let port = free_port();
    let server = serve_logging(dir.path(), port, model_port, log.into()).await;
    let meeting = |e: &Episode| format!("meeting_plan:{}#1", &e.episode_id[..8]);
    assert_eq!(
        eventually(dir.path(), &amy, &meeting(&la), "starts_at").await,
        vec!["2026-10-21T16:30:00Z".to_string()]
    );
    assert_eq!(
        eventually(dir.path(), &amy, &meeting(&offset), "starts_at").await,
        vec!["2026-10-22T16:30:00Z".to_string()]
    );
    // The meeting opened, with no time rather than midnight.
    assert_eq!(
        eventually(dir.path(), &amy, &meeting(&dropped), "step").await,
        vec!["proposes a meeting".to_string()]
    );
    for e in [&dropped, &far, &end, &unzoned] {
        eventually(dir.path(), &amy, &meeting(e), "step").await;
        assert!(
            values_as(dir.path(), &amy, &meeting(e), "starts_at")
                .await
                .is_empty()
        );
    }
    let prompts = model.lock().unwrap().prompts.join("\n");
    assert!(
        prompts.contains("It happened on 2026-10-19 at 11:09 America/Los_Angeles (UTC-07:00)."),
        "{prompts}"
    );
    assert!(
        prompts.contains("It happened on 2026-10-19 at 11:09 UTC-07:00 (UTC-07:00)."),
        "{prompts}"
    );
    assert!(
        prompts.contains("it is read in America/Los_Angeles"),
        "{prompts}"
    );
    drop(server);
    let log = std::fs::read_to_string(&log_path).unwrap();
    let want = format!(
        "extract {} with goal deals: dropped a fact: time_dropped (starts_at): M1 = \"2026-10-20\"",
        dropped.episode_id
    );
    assert!(log.contains(&want), "{log}");
    assert!(
        log.contains(&format!(
            "extract {} with goal deals: dropped a fact: time_out_of_range (starts_at)",
            far.episode_id
        )),
        "{log}"
    );
    assert!(
        log.contains(&format!(
            "extract {} with goal deals: dropped a fact: time_unzoned (starts_at)",
            unzoned.episode_id
        )),
        "{log}"
    );
    assert!(!log.contains("panicked"), "{log}");
}

/// A Slack thread is about the people in it: its connector has no CRM ids to give. The customer it talks about
/// is named by what it is (`deal:globex_capital`, whatever case and spacing the model wrote), so every thread
/// about Globex Capital writes to one deal; an id the text alone gives (`deal:9876543210`) is still refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_slack_thread_names_the_customer_it_talks_about() {
    let model = Arc::new(Mutex::new(Model::default()));
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let thread = {
        let store = crate::local_store(dir.path()).await;
        let scope = Scope::Org;
        store.ensure_scope(&scope).await.unwrap();
        let sales = memstore::query::schema::Schema::load("sales").unwrap();
        store
            .set_schema(&scope, MAIN, "admin", &sales, false)
            .await
            .unwrap();
        let g = json!({"id": "deals", "statement": "Know where every deal stands.", "status": "active",
                       "extract": true, "sources": {"prefixes": ["slack:"]}});
        memstore::goal::set(
            &store,
            &scope,
            MAIN,
            "admin",
            memstore::goal::Goal::parse(&g.to_string()).unwrap(),
        )
        .await
        .unwrap();
        let mut e = Episode::sourced(
            "slack:acme:thread:C1:1792513542.670099",
            b"[2026-10-20 16:25] Sam: the export button fails for them on the trial workspace\n\
              [2026-10-20 16:40] Lee: on it",
            &["group:local"],
        );
        e.about = vec![format!("rep:{REP}"), "rep:lee@acme.com".into()];
        // The same words in a thread someone outside is on: they can't steer facts onto a named deal.
        let mut o = Episode::sourced(
            "slack:acme:thread:C2:1792513542.670100",
            b"[2026-10-20 16:25] Sam: the export button fails for them on the trial workspace",
            &["group:local"],
        );
        o.about = vec![format!("rep:{REP}"), "contact:sam@prospect.com".into()];
        store
            .commit(&scope, "connector", &[e.clone(), o.clone()], &[])
            .await
            .unwrap();
        (e, o)
    };
    let (thread, outside) = thread;
    let amy = memstore::Principal::new("amy@acme.com", &["local"]);
    let log_path = dir.path().with_extension("log");
    let log = std::fs::File::create(&log_path).unwrap();
    let server = serve_logging(dir.path(), free_port(), model_port, log.into()).await;
    assert_eq!(
        eventually(dir.path(), &amy, "deal:globex_capital", "blocker").await,
        vec!["export button fails".to_string()]
    );
    assert!(
        values_as(dir.path(), &amy, "deal:9876543210", "blocker")
            .await
            .is_empty()
    );
    let prompts = model.lock().unwrap().prompts.join("\n");
    assert!(
        prompts.contains("and a customer's or prospect's"),
        "{prompts}"
    );
    let refused = format!(
        "extract {} with goal deals: dropped a fact: unknown_subject (blocker): deal:Pure",
        outside.episode_id
    );
    let start = Instant::now();
    while !std::fs::read_to_string(&log_path)
        .unwrap()
        .contains(&refused)
    {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the outsider's thread was never read: {}",
            std::fs::read_to_string(&log_path).unwrap()
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    assert_eq!(
        values_as(dir.path(), &amy, "deal:globex_capital", "blocker")
            .await
            .len(),
        1
    );
    drop(server);
    let log = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        log.contains(&format!(
            "extract {} with goal deals: dropped a fact: unknown_subject (blocker): deal:9876543210",
            thread.episode_id
        )),
        "{log}"
    );
}

/// The facts of `entity`'s `predicate` that `who` reads: each one's source episodes.
async fn sources_as(
    dir: &std::path::Path,
    who: &memstore::Principal,
    entity: &str,
    predicate: &str,
) -> Vec<Vec<String>> {
    let store = crate::local_store(dir).await;
    let session = store.pin(&Scope::Org, MAIN).await.unwrap();
    session
        .lookup(&store, who, entity, predicate, None)
        .await
        .unwrap()
        .into_iter()
        .map(|f| f.source_episodes)
        .collect()
}

/// A forward repeats the email it forwards, so the model finds the same promise in it, with the same quote. A
/// forward the first email's readers may read, whose promise says nothing new, adds its evidence to the
/// commitment the first email opened rather than opening a second one, each email keeping its own fact on it.
/// A forward that adds to the promise (a due date) opens its own commitment and leaves the first as it was. A
/// forward to someone who can't read the first email opens its own too, so its reader never sees an item named
/// after an email they can't read. Its refused fact is not shown by `/doctor` to the local team, who can't read
/// it.
#[tokio::test(flavor = "multi_thread")]
async fn a_forward_adds_its_evidence_to_the_commitment_it_repeats() {
    let model = Arc::new(Mutex::new(Model::default()));
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let e1 = sales_emails(dir.path()).await;
    let amy = memstore::Principal::new("amy@acme.com", &["local"]);
    let boss = memstore::Principal::new("boss@acme.com", &[]);
    // The first email opens the meeting, then the promise; the forward opens only the promise.
    let first = format!("commitment:{}#2", &e1[..8]);
    {
        let port = free_port();
        let _server = serve(dir.path(), port, model_port).await;
        eventually(dir.path(), &amy, &first, "action").await;
    }
    // The forwards arrive after the first email was read. Only its recipient may read the first; the local team
    // may read the other two, and one of those adds a due date.
    let forward = |id: &str, to: &str, text: &str, acl: &[&str]| {
        sink_email(
            id,
            &format!(
                "From: rep@acme.com\nTo: {to}\nDate: 2026-10-21T09:00:00+00:00\nSubject: Fwd: demo"
            ),
            &format!(
                "{text}\n\nFrom: dana@prospect.com\n\nThursday works, talk then."
            ),
            acl,
        )
    };
    let e2 = forward(
        "e2",
        "boss@acme.com",
        "---------- Forwarded message ---------",
        &["user:boss@acme.com"],
    );
    let e3 = forward("e3", "team@acme.com", "Passing this on.", &["group:local"]);
    let e4 = forward(
        "e4",
        "team@acme.com",
        "by Friday please, passing this on.",
        &["group:local"],
    );
    {
        let store = crate::local_store(dir.path()).await;
        store
            .commit(
                &Scope::Org,
                "connector",
                &[e2.clone(), e3.clone(), e4.clone()],
                &[],
            )
            .await
            .unwrap();
    }
    let port = free_port();
    let server = serve(dir.path(), port, model_port).await;
    let own = |e: &Episode| format!("commitment:{}#1", &e.episode_id[..8]);
    // The recipient reads the promise on a commitment of the forward's own, and nothing of the first email's.
    assert_eq!(
        eventually(dir.path(), &boss, &own(&e2), "owner").await,
        vec!["contact:dana@prospect.com".to_string()]
    );
    assert!(
        values_as(dir.path(), &boss, &first, "action")
            .await
            .is_empty()
    );
    // The forward that adds a due date has its own commitment; the first has none.
    assert_eq!(
        eventually(dir.path(), &amy, &own(&e4), "due").await,
        vec!["2026-10-23".to_string()]
    );
    assert!(values_as(dir.path(), &amy, &first, "due").await.is_empty());
    // The forward that repeats it adds its own fact to the first email's commitment.
    let start = Instant::now();
    while !sources_as(dir.path(), &amy, &first, "action")
        .await
        .contains(&vec![e3.episode_id.clone()])
    {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the repeat was never written on {first}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    assert!(
        values_as(dir.path(), &amy, &own(&e3), "action")
            .await
            .is_empty()
    );
    // One promise, with a fact from each email that says it.
    let mut said = sources_as(dir.path(), &amy, &first, "action").await;
    said.sort();
    let mut both = vec![vec![e1.clone()], vec![e3.episode_id.clone()]];
    both.sort();
    assert_eq!(said, both);
    let mut values = values_as(dir.path(), &amy, &first, "action").await;
    values.dedup();
    assert_eq!(values, vec!["send the calendar invite".to_string()]);
    let doctor = get(port, "/doctor").await;
    let refusals = &doctor["extraction_refusals"];
    assert!(
        refusals["facts"].as_u64().is_some_and(|n| n >= 1),
        "{doctor}"
    );
    assert!(refusals["last_refused"].is_null(), "{doctor}");
    drop(server);
}

/// A goal set active without `"extract": true` extracts nothing (extraction is opt-in per goal): `GET /goals`,
/// `memstore goal list` and `get`, and `/doctor` say so, with why, rather than leaving it to be noticed.
#[tokio::test(flavor = "multi_thread")]
async fn an_active_goal_that_doesnt_extract_says_so_where_goals_are_listed() {
    let model = Arc::new(Mutex::new(Model::default()));
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    {
        let store = crate::local_store(dir.path()).await;
        store.ensure_scope(&Scope::Org).await.unwrap();
        let mut quiet = goal(false);
        quiet.extract = None;
        let mut loud = goal(false);
        loud.id = "loud".into();
        for g in [quiet, loud] {
            memstore::goal::set(&store, &Scope::Org, MAIN, "admin", g)
                .await
                .unwrap();
        }
    }
    let says = |v: &Value, id: &str| -> Value {
        v.as_array()
            .unwrap_or_else(|| panic!("no list: {v}"))
            .iter()
            .find(|g| g["id"] == id)
            .unwrap_or_else(|| panic!("no goal {id}: {v}"))
            .clone()
    };
    let check = |v: &Value| {
        let deals = says(v, "deals");
        assert_eq!(deals["extracting"], false, "{deals}");
        assert!(
            deals["extracting_reason"]
                .as_str()
                .is_some_and(|r| r.contains("extract not set")),
            "{deals}"
        );
        assert_eq!(says(v, "loud")["extracting"], true, "{v}");
    };
    let port = free_port();
    let server = serve(dir.path(), port, model_port).await;
    check(&get(port, "/goals").await["goals"]);
    check(&get(port, "/doctor").await["goals"]);
    drop(server);

    let (ok, text) = cli(dir.path(), model_port, &["goal", "list", "org"]);
    assert!(ok, "{text}");
    let start = text.find('[').unwrap_or_else(|| panic!("{text}"));
    check(&serde_json::from_str(&text[start..=text.rfind(']').unwrap()]).unwrap());
    let (ok, text) = cli(dir.path(), model_port, &["goal", "get", "org", "deals"]);
    assert!(ok, "{text}");
    assert_eq!(json_of(&text)["extracting"], false, "{text}");
}

/// How far a goal's extraction has got: of the episodes it reads, how many it has read and how many wait.
/// `GET /goals?progress=1` says so for each goal that extracts, and for no other.
#[tokio::test(flavor = "multi_thread")]
async fn a_goal_says_how_far_its_extraction_has_got() {
    let model = Arc::new(Mutex::new(Model::default()));
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    fill(dir.path()).await;
    let progress = |dir: std::path::PathBuf| async move {
        let store = crate::local_store(&dir).await;
        let g = memstore::extract::goals::extracting(&store, &Scope::Org)
            .await
            .unwrap()
            .remove(0);
        memstore::extract::goals::progress(&store, &Scope::Org, &g)
            .await
            .unwrap()
    };
    // Both calls are the goal's sources, and nothing has read them yet.
    assert_eq!(progress(dir.path().to_path_buf()).await, (0, 2));
    {
        let store = crate::local_store(dir.path()).await;
        let mut quiet = goal(false);
        quiet.id = "quiet".into();
        quiet.extract = None;
        memstore::goal::set(&store, &Scope::Org, MAIN, "admin", quiet)
            .await
            .unwrap();
    }

    read_and_summarise(dir.path(), model_port).await;
    assert_eq!(progress(dir.path().to_path_buf()).await, (2, 0));

    let port = free_port();
    let _server = serve(dir.path(), port, model_port).await;
    let goals = get(port, "/goals?status=all&progress=1").await["goals"].clone();
    let of = |id: &str| {
        goals
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["id"] == id)
            .unwrap_or_else(|| panic!("no goal {id}: {goals}"))
            .clone()
    };
    assert_eq!(
        of("deals")["progress"],
        json!({"read": 2, "pending": 0}),
        "{goals}"
    );
    assert!(of("quiet").get("progress").is_none(), "{goals}");
    // Without asking, no goal says it: the list stays as cheap as it was.
    let plain = get(port, "/goals").await;
    assert!(plain["goals"][0].get("progress").is_none(), "{plain}");
    assert!(
        plain.get("base_schema").is_none() && plain.get("episode_types").is_none(),
        "{plain}"
    );

    // `schema=1`: what the slices are laid over. No schema is stored, so each episode type's catalog is
    // what a goal adds to; a meeting's (what `deals` reads) offers its own types.
    let with = get(port, "/goals?schema=1").await;
    assert_eq!(with["base_schema"], Value::Null, "{with}");
    let types = with["episode_types"].as_array().unwrap();
    let meeting = types
        .iter()
        .find(|t| {
            t["source_prefixes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| "ampup:meeting:x".starts_with(p.as_str().unwrap()))
        })
        .unwrap_or_else(|| panic!("no type reads ampup:meeting: {with}"));
    assert!(
        meeting["catalog"]["types"]
            .as_object()
            .is_some_and(|t| !t.is_empty()),
        "{meeting}"
    );
    drop(_server);

    // With a schema stored, it is the base.
    {
        let store = crate::local_store(dir.path()).await;
        let sales = memstore::query::schema::Schema::parse(
            memstore::query::schema::builtin("sales").unwrap(),
        )
        .unwrap();
        store
            .set_schema(&Scope::Org, MAIN, "admin", &sales, false)
            .await
            .unwrap();
    }
    let port = free_port();
    let _server = serve(dir.path(), port, model_port).await;
    let with = get(port, "/goals?schema=1").await;
    assert_eq!(with["base_schema"]["name"], "sales", "{with}");
    assert!(with["base_schema"]["types"]["deal"].is_object(), "{with}");
}
