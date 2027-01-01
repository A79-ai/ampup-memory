//! The hooks a person waits on (a session's start, a prompt, a tool call) never wait on the memory: against a
//! memory that takes 10 s to answer, each returns at once; against one that answers, what it found reaches the
//! agent with the session's next hook.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};

/// The characters of the last `end_session` outcome any fake memory was sent.
static OUTCOME_CHARS: AtomicUsize = AtomicUsize::new(0);

/// Every question any fake memory was asked for advice (`get_advice` with no hook event), in order.
static ADVICE_ASKED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// A memory at `127.0.0.1:<port>` that answers every MCP tool call after `delay`: a session, advice for a question,
/// an inform for a tool event, and nothing for the rest.
fn fake_memory(delay: Duration) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut r = BufReader::new(stream.try_clone().unwrap());
                let mut len = 0;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; len];
                let _ = r.read_exact(&mut body);
                std::thread::sleep(delay);
                let call: Value = serde_json::from_slice(&body).unwrap_or_default();
                let args = &call["params"]["arguments"];
                // Session `gone` ended server-side: every call in it is refused.
                let gone = args["session_id"] == "gone";
                if let Some(o) = args["outcome"].as_str() {
                    OUTCOME_CHARS.store(o.chars().count(), Ordering::SeqCst);
                }
                if call["params"]["name"] == "get_advice"
                    && args["event"].is_null()
                    && let Some(q) = args["question"].as_str()
                {
                    ADVICE_ASKED.lock().unwrap().push(q.to_string());
                }
                let text = match call["params"]["name"].as_str() {
                    _ if gone => "session gone has ended".into(),
                    Some("start_session") => json!({"session_id": "s-1"}).to_string(),
                    Some("get_advice") if !args["event"].is_null() => {
                        json!({"op": "inform", "text": "Check the migration ran first."})
                            .to_string()
                    }
                    Some("get_advice") => "Situation: deploy\nAlways run the smoke test.".into(),
                    Some("search_memory") => {
                        json!([{"entity": "demo", "predicate": "allocator", "value": "jemalloc",
                                "source_episodes": ["private-source"]}])
                        .to_string()
                    }
                    _ => "[]".into(),
                };
                let answer = json!({"jsonrpc": "2.0", "id": 1,
                                    "result": {"isError": gone, "content": [{"type": "text", "text": text}]}})
                .to_string();
                let mut s = stream;
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                    answer.len()
                );
            });
        }
    });
    port
}

/// A memory that records each request (its path, its `x-memstore-org` and its JSON, with who it was signed as
/// under `_as`) in `seen`: while `down` it answers 503 and marks the path "503 ", otherwise it answers as one that
/// took it.
fn flaky_memory(
    down: std::sync::Arc<std::sync::atomic::AtomicBool>,
    seen: std::sync::Arc<std::sync::Mutex<Vec<(String, String, Value)>>>,
) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (down, seen) = (down.clone(), seen.clone());
            std::thread::spawn(move || {
                let mut r = BufReader::new(stream.try_clone().unwrap());
                let (mut len, mut org, mut path) = (0, String::new(), String::new());
                let mut signed_as = String::new();
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if path.is_empty() {
                        path = line.split(' ').nth(1).unwrap_or_default().to_string();
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    if let Some(v) = lower.strip_prefix("x-memstore-org:") {
                        org = v.trim().to_string();
                    }
                    if lower.starts_with("authorization:") {
                        signed_as = line["authorization:".len()..].trim().to_string();
                    }
                }
                let mut body = vec![0; len];
                let _ = r.read_exact(&mut body);
                let mut s = stream;
                let mut call: Value = serde_json::from_slice(&body).unwrap_or_default();
                if let Some(c) = call.as_object_mut() {
                    c.insert("_as".into(), json!(signed_as));
                }
                if down.load(Ordering::SeqCst) {
                    // Refused, and kept as such: its path marked "503 ".
                    seen.lock()
                        .unwrap()
                        .push((format!("503 {path}"), org, call));
                    let _ = write!(
                        s,
                        "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    );
                    return;
                }
                seen.lock().unwrap().push((path.clone(), org, call.clone()));
                let text = match call["params"]["name"].as_str() {
                    Some("start_session") => json!({"session_id": "s-2"}).to_string(),
                    _ => "{}".into(),
                };
                let answer = match path.starts_with("/transcripts") {
                    // It keeps transcripts, and has none of this session yet.
                    true => json!({"kept": call["check"] != true, "off": false}),
                    false => json!({"jsonrpc": "2.0", "id": 1,
                                    "result": {"content": [{"type": "text", "text": text}]}}),
                }
                .to_string();
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                    answer.len()
                );
            });
        }
    });
    port
}

/// A person's home for one test, under cargo's temp directory for these tests rather than the system's. A session's
/// start runs git where its session is, and on a machine whose system temp directory other processes fill and empty
/// by the thousand every lookup there can wait: git there took 0.2 s to 1.9 s a call against 3 ms here, which put a
/// hook that waits on nothing over its limit. That is the machine's time, not the hook's.
fn temp_home() -> tempfile::TempDir {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

/// Runs hook `event` with `input`, as the harness would: its output and how long it took from when it was started.
/// Starting a process isn't the hook's time: under load, a spawn here took 1.7 s to return before the hook ran.
fn hook(port: u16, home: &Path, event: &str, input: Value) -> (String, Duration) {
    hook_in(port, home, event, input, None)
}

/// [`hook`], with `AMPUP_MEMORY_ORG` naming `org`.
fn hook_in(
    port: u16,
    home: &Path,
    event: &str,
    input: Value,
    org: Option<&str>,
) -> (String, Duration) {
    hook_as(port, home, "claude-code", event, input, org)
}

/// [`hook_in`], as `harness`'s hook.
fn hook_as(
    port: u16,
    home: &Path,
    harness: &str,
    event: &str,
    input: Value,
    org: Option<&str>,
) -> (String, Duration) {
    let org: Vec<(&str, &str)> = org.map(|o| ("AMPUP_MEMORY_ORG", o)).into_iter().collect();
    hook_with(
        port,
        home,
        &["hook", event, "--harness", harness],
        input,
        &org,
    )
}

/// `ampup-memory <args>` as a harness runs a hook, with `env` on top of a test's own.
fn hook_with(
    port: u16,
    home: &Path,
    args: &[&str],
    input: Value,
    env: &[(&str, &str)],
) -> (String, Duration) {
    warm_up();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ampup-memory"));
    cmd.args(args)
        .env("AMPUP_MEMORY_URL", format!("http://127.0.0.1:{port}"))
        .env("AMPUP_MEMORY_TOKEN", "test")
        .env("AMPUP_MEMORY_CONFIG_DIR", home.join("config"))
        .env("TMPDIR", home.join("tmp"))
        // Git finds no repository above the person's home: the one these tests are built in is not theirs.
        .env("GIT_CEILING_DIRECTORIES", home.parent().unwrap())
        .env_remove("AMPUP_MEMORY_HOOK_DETACHED")
        .env_remove("MEMSTORE_HOOK_DETACHED")
        .env_remove("AMPUP_MEMORY_ORG")
        .env_remove("MEMSTORE_ORG")
        .env_remove("AMPUP_MEMORY_SCOPE")
        .env_remove("MEMSTORE_SCOPE")
        .env_remove("AMPUP_MEMORY_CAPTURE")
        .env_remove("MEMSTORE_CAPTURE")
        .envs(env.iter().copied());
    let mut child = cmd
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        started.elapsed(),
    )
}

/// Runs the binary once before any hook is timed: the first start of a freshly linked debug binary (hundreds of
/// MB) takes seconds on macOS, which is no hook's doing.
fn warm_up() {
    static WARM: std::sync::Once = std::sync::Once::new();
    WARM.call_once(|| {
        let _ = Command::new(env!("CARGO_BIN_EXE_ampup-memory"))
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    });
}

/// The hooks' markers directory under `home`'s temp directory.
fn markers(home: &Path) -> PathBuf {
    home.join("tmp").join("memstore-hooks")
}

/// Waits (at most 20 s) until `ready` holds.
fn until(what: &str, ready: impl Fn() -> bool) {
    let t = Instant::now();
    while !ready() {
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "{what} never happened"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn inbox_has_mail(home: &Path, session: &str) -> bool {
    std::fs::read_dir(markers(home)).is_ok_and(|d| {
        d.flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(&format!("inbox-{session}."))
        })
    })
}

#[test]
fn a_slow_memory_holds_up_no_hook() {
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    let port = fake_memory(Duration::from_secs(10));
    let sid = "slow-1";
    let base = json!({"session_id": sid, "cwd": home.path(), "transcript_path": home.path().join("t.jsonl")});
    let with = |extra: Value| {
        let mut v = base.clone();
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        v
    };
    let (_, took) = hook(
        port,
        home.path(),
        "session-start",
        with(json!({"source": "startup"})),
    );
    assert!(took < Duration::from_secs(2), "session-start took {took:?}");
    let (_, took) = hook(
        port,
        home.path(),
        "prompt",
        with(json!({"prompt": "deploy the api"})),
    );
    // A first prompt tries the memory for 1.5 s at most, then goes on.
    assert!(took < Duration::from_secs(3), "prompt took {took:?}");
    // A session served a note: its tool calls have triggers to fire.
    std::fs::create_dir_all(markers(home.path())).unwrap();
    std::fs::write(markers(home.path()).join(format!("session-{sid}")), "s-1").unwrap();
    std::fs::write(markers(home.path()).join(format!("advised-{sid}")), "").unwrap();
    let (_, took) = hook(
        port,
        home.path(),
        "pre-tool",
        with(json!({"tool_name": "Bash", "tool_input": {"command": "ls"}})),
    );
    assert!(took < Duration::from_secs(2), "pre-tool took {took:?}");
    let (_, took) = hook(
        port,
        home.path(),
        "post-tool",
        with(
            json!({"tool_name": "Bash", "tool_input": {}, "tool_response": "error: migration missing"}),
        ),
    );
    assert!(took < Duration::from_secs(2), "post-tool took {took:?}");
}

#[test]
fn late_recall_cannot_cross_memories_or_replay_fact_text() {
    let home = temp_home();
    let home = home.path();
    std::fs::create_dir_all(home.join("tmp")).unwrap();
    let port = fake_memory(Duration::from_millis(10));
    // A later prompt runs in a copy. Its search can finish after this hook has returned.
    let next = json!({"session_id": "late"});
    hook(port, home, "pre-tool", next.clone());
    let dir = markers(home);
    std::fs::write(dir.join("asked-late"), "").unwrap();
    hook(
        port,
        home,
        "prompt",
        json!({"session_id":"late", "prompt":"allocator"}),
    );
    until("the delayed recall", || {
        std::fs::read_dir(&dir).unwrap().flatten().any(|f| {
            f.file_name()
                .to_string_lossy()
                .starts_with("recall-result-")
        })
    });
    let (other, _) = hook_in(port, home, "pre-tool", next.clone(), Some("other-org"));
    assert!(
        !other.contains("private-source") && !other.contains("jemalloc"),
        "{other}"
    );
    let (ours, _) = hook(port, home, "pre-tool", next.clone());
    assert!(
        ours.contains("private-source") && !ours.contains("jemalloc"),
        "{ours}"
    );
    let (again, _) = hook(port, home, "pre-tool", next);
    assert!(!again.contains("private-source"), "{again}");
}

#[test]
fn what_a_copy_finds_reaches_the_next_hook() {
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    // Slower than the first prompt's try: the session opens and the advice is asked past it.
    let port = fake_memory(Duration::from_millis(1_000));
    let sid = "fast-1";
    let base = json!({"session_id": sid, "cwd": home.path(), "transcript_path": home.path().join("t.jsonl")});
    let with = |extra: Value| {
        let mut v = base.clone();
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        v
    };
    hook(
        port,
        home.path(),
        "session-start",
        with(json!({"source": "startup"})),
    );
    // The prompt waits for the session to open and for the advice no longer than its try (1.5 s).
    let (prompted, took) = hook(
        port,
        home.path(),
        "prompt",
        with(json!({"prompt": "deploy the api"})),
    );
    assert!(took < Duration::from_secs(3), "prompt took {took:?}");
    assert!(
        !prompted.contains("smoke test"),
        "the prompt waited for the advice: {prompted}"
    );
    until("the advice reaching the inbox", || {
        inbox_has_mail(home.path(), sid)
    });
    // The next hook hands on the session and its advice, once.
    let tool = json!({"tool_name": "Bash", "tool_input": {"command": "make deploy"}});
    let (said, _) = hook(port, home.path(), "pre-tool", with(tool.clone()));
    let v: Value = serde_json::from_str(said.trim()).expect("the pre-tool hook said nothing");
    let said = prompted;
    let context = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    // The session's line comes with the prompt where the session opened within its try, else with this hook: once.
    assert_eq!(
        format!("{said}{context}")
            .matches("AmpUp Memory session: s-1")
            .count(),
        1,
        "{said}{context}"
    );
    assert!(context.contains("Always run the smoke test."), "{context}");
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PreToolUse");
    // That tool call fired the note's triggers in a copy: its inform comes with the next hook.
    until("the inform reaching the inbox", || {
        inbox_has_mail(home.path(), sid)
    });
    let (said, _) = hook(
        port,
        home.path(),
        "post-tool",
        with(json!({"tool_name": "Bash", "tool_input": {}, "tool_response": "ok"})),
    );
    assert!(said.contains("Check the migration ran first."), "{said}");
    assert!(
        !said.contains("smoke test"),
        "advice handed on twice: {said}"
    );
}

/// A hook input for session `sid` in `cwd`, with `extra` fields.
fn input(sid: &str, cwd: &Path, extra: Value) -> Value {
    let mut v = json!({"session_id": sid, "cwd": cwd, "transcript_path": cwd.join("t.jsonl")});
    v.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    v
}

/// Codex runs its start hook with the first prompt: the first prompt hands on the session's line itself, though the
/// start's opening has only begun, whichever of the two opens it first.
#[test]
fn codex_first_prompt_hands_on_its_session_though_the_start_runs_with_it() {
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    let port = fake_memory(Duration::from_millis(10));
    let (sid, cwd) = ("codex-1", home.path().to_path_buf());
    let start = {
        let cwd = cwd.clone();
        let input = input(sid, &cwd, json!({"source": "startup"}));
        std::thread::spawn(move || hook_as(port, &cwd, "codex", "session-start", input, None))
    };
    let (said, took) = hook_as(
        port,
        &cwd,
        "codex",
        "prompt",
        input(sid, &cwd, json!({"prompt": "deploy the api"})),
        None,
    );
    start.join().unwrap();
    assert!(took < Duration::from_secs(5), "prompt took {took:?}");
    assert!(said.contains("AmpUp Memory session: s-1"), "{said}");
}

/// A memory that refuses Codex's first prompt's opening: the next prompt doesn't open the session again itself, as it
/// would on every prompt, each waiting on the memory; a copy retries it, as for any other agent.
#[test]
fn codex_prompts_open_their_session_themselves_once() {
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
    let port = flaky_memory(
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        seen.clone(),
    );
    let cwd = home.path();
    // The openings a prompt asked for itself, with the prompt as context (a copy's carries none).
    let prompt_openings = || {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(_, _, c)| {
                c["params"]["name"] == "start_session"
                    && c["params"]["arguments"]["context"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty())
            })
            .count()
    };
    let prompt = |text: &str| {
        let input = input("codex-down", cwd, json!({"prompt": text}));
        hook_as(port, cwd, "codex", "prompt", input, None)
    };
    prompt("deploy the api");
    assert_eq!(
        prompt_openings(),
        1,
        "the first prompt didn't open the session"
    );
    until("its copy retrying the opening", || {
        markers(cwd).join("opening-codex-down").exists()
    });
    prompt("and the worker");
    assert_eq!(
        prompt_openings(),
        1,
        "a later prompt opened the session itself"
    );
}

/// Cursor has no hook after its start that can add to the context, so its start is the one hook that waits on the
/// memory: within its 2.5 s it hands on the session's line itself.
#[test]
fn cursor_start_hands_on_its_session_itself() {
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    let port = fake_memory(Duration::from_millis(10));
    let cwd = home.path().to_path_buf();
    let (said, took) = hook_as(
        port,
        &cwd,
        "cursor",
        "session-start",
        input("cursor-1", &cwd, json!({})),
        None,
    );
    assert!(took < Duration::from_secs(3), "session-start took {took:?}");
    assert!(said.contains("AmpUp Memory session: s-1"), "{said}");
}

/// A memory too slow for Cursor's start: the start gives up within its budget, and a copy still opens the session.
#[test]
fn cursor_start_waits_no_longer_than_its_budget() {
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    let port = fake_memory(Duration::from_secs(10));
    let cwd = home.path().to_path_buf();
    let (said, took) = hook_as(
        port,
        &cwd,
        "cursor",
        "session-start",
        input("cursor-2", &cwd, json!({})),
        None,
    );
    assert!(took < Duration::from_secs(3), "session-start took {took:?}");
    assert!(!said.contains("AmpUp Memory session:"), "{said}");
    until("the copy opening the session", || {
        markers(home.path()).join("session-cursor-2").exists()
    });
}

#[test]
fn a_first_prompt_hands_on_the_open_session_and_its_advice() {
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    let port = fake_memory(Duration::from_millis(10));
    let (sid, cwd) = ("open-1", home.path());
    hook(
        port,
        cwd,
        "session-start",
        input(sid, cwd, json!({"source": "startup"})),
    );
    until("the session opening", || {
        markers(cwd).join(format!("session-{sid}")).exists()
    });
    // A memory that answers in time: the first prompt hands on the session's line and its advice itself, before the
    // agent's first turn, not a hook later.
    let (said, took) = hook(
        port,
        cwd,
        "prompt",
        input(sid, cwd, json!({"prompt": "deploy the api"})),
    );
    assert!(took < Duration::from_secs(3), "prompt took {took:?}");
    assert!(said.contains("AmpUp Memory session: s-1"), "{said}");
    assert!(said.contains("Situation: deploy"), "no advice: {said}");
    // The next prompt hands on neither again: each is handed on once.
    let (said, _) = hook(
        port,
        cwd,
        "prompt",
        input(sid, cwd, json!({"prompt": "and the worker"})),
    );
    assert!(
        !said.contains("AmpUp Memory session: s-1") && !said.contains("Situation: deploy"),
        "handed on twice: {said}"
    );
}

#[test]
fn every_later_prompt_asks_for_its_advice_without_holding_anyone_up() {
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    let port = fake_memory(Duration::from_millis(10));
    let (sid, cwd) = ("every-1", home.path());
    hook(
        port,
        cwd,
        "session-start",
        input(sid, cwd, json!({"source": "startup"})),
    );
    until("the session opening", || {
        markers(cwd).join(format!("session-{sid}")).exists()
    });
    let asked = |q: &str| {
        ADVICE_ASKED
            .lock()
            .unwrap()
            .iter()
            .filter(|a| a.as_str() == q)
            .count()
    };
    hook(
        port,
        cwd,
        "prompt",
        input(
            sid,
            cwd,
            json!({"prompt": "every-1: review the pull request"}),
        ),
    );
    assert_eq!(asked("every-1: review the pull request"), 1);
    // A later prompt that starts another task is asked about too, in a copy: the person doesn't wait on it.
    let (_, took) = hook(
        port,
        cwd,
        "prompt",
        input(
            sid,
            cwd,
            json!({"prompt": "every-1: now fix the finding and push"}),
        ),
    );
    assert!(
        took < Duration::from_secs(1),
        "a later prompt took {took:?}"
    );
    until("the later prompt's ask", || {
        asked("every-1: now fix the finding and push") == 1
    });
    // What it found reaches the agent with the next hook.
    until("the later prompt's advice in the inbox", || {
        inbox_has_mail(cwd, sid)
    });
    let (said, _) = hook(
        port,
        cwd,
        "pre-tool",
        input(
            sid,
            cwd,
            json!({"tool_name": "Bash", "tool_input": {"command": "git push"}}),
        ),
    );
    assert!(said.contains("Situation: deploy"), "not handed on: {said}");
    // The same words again ask nothing new: the memory would answer them as it did.
    hook(
        port,
        cwd,
        "prompt",
        input(
            sid,
            cwd,
            json!({"prompt": "every-1: now fix the finding and push"}),
        ),
    );
    std::thread::sleep(Duration::from_millis(1_500));
    assert_eq!(asked("every-1: now fix the finding and push"), 1);
}

#[test]
fn a_session_the_memory_ended_is_dropped_and_reopened() {
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    let port = fake_memory(Duration::from_millis(10));
    let (sid, cwd) = ("dead-1", home.path());
    let tool = json!({"tool_name": "Bash", "tool_input": {"command": "ls"}});
    // The markers directory, made as the hooks make it; then a session the server has since ended.
    hook(port, cwd, "pre-tool", input(sid, cwd, tool.clone()));
    let session = markers(cwd).join(format!("session-{sid}"));
    std::fs::write(&session, "gone").unwrap();
    std::fs::write(markers(cwd).join(format!("advised-{sid}")), "").unwrap();
    // A tool call asks in it, is refused, and drops it.
    hook(port, cwd, "pre-tool", input(sid, cwd, tool));
    until("the dead session dropped", || !session.exists());
    // The next prompt opens a new one.
    hook(
        port,
        cwd,
        "prompt",
        input(sid, cwd, json!({"prompt": "deploy the api"})),
    );
    until("a new session opened", || {
        std::fs::read_to_string(&session).is_ok_and(|s| s.trim() == "s-1")
    });
}

#[test]
fn a_long_last_answer_ends_within_the_servers_outcome_cap() {
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    let port = fake_memory(Duration::from_millis(10));
    let (sid, cwd) = ("long-1", home.path());
    let tool = json!({"tool_name": "Bash", "tool_input": {}});
    hook(port, cwd, "pre-tool", input(sid, cwd, tool));
    std::fs::write(markers(cwd).join(format!("session-{sid}")), "s-1").unwrap();
    let said = |t: &str, text: &str| {
        json!({"type": t, "message": {"role": t, "content": [{"type": "text", "text": text}]}})
            .to_string()
    };
    let transcript = [
        said("user", "write it up"),
        said("assistant", &"word ".repeat(1_000)),
    ]
    .join("\n")
        + "\n";
    std::fs::write(cwd.join("t.jsonl"), transcript).unwrap();
    hook(port, cwd, "end", input(sid, cwd, json!({"reason": "exit"})));
    until("the session ended", || {
        OUTCOME_CHARS.load(Ordering::SeqCst) > 0
    });
    let n = OUTCOME_CHARS.load(Ordering::SeqCst);
    assert!((1_000..=2_000).contains(&n), "outcome of {n} characters");
}

#[test]
fn a_clear_opens_a_new_session_and_asks_its_first_prompt_again() {
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
    let port = flaky_memory(
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        seen.clone(),
    );
    let cwd = home.path();
    let calls = |name: &str| {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(_, _, c)| c["params"]["name"] == name)
            .count()
    };
    let asked = |q: &str| {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(_, _, c)| {
                c["params"]["name"] == "get_advice" && c["params"]["arguments"]["question"] == q
            })
            .count()
    };
    hook(
        port,
        cwd,
        "session-start",
        input("clear-1", cwd, json!({"source": "startup"})),
    );
    until("the first session opening", || calls("start_session") == 1);
    // A compaction carries on the open session: no new one.
    std::fs::write(markers(cwd).join("session-clear-1"), "s-1").unwrap();
    hook(
        port,
        cwd,
        "session-start",
        input("clear-1", cwd, json!({"source": "compact"})),
    );
    std::thread::sleep(Duration::from_millis(1_000));
    assert_eq!(calls("start_session"), 1, "a compaction opened a session");
    // `/clear`: the harness starts a new conversation (a new session id, `source: clear`), and the memory a new
    // session for it.
    hook(
        port,
        cwd,
        "session-start",
        input("clear-2", cwd, json!({"source": "clear"})),
    );
    until("the cleared conversation's session opening", || {
        calls("start_session") == 2
    });
    until("its session marker", || {
        markers(cwd).join("session-clear-2").exists()
    });
    // Its first prompt is a first prompt again: asked for its advice.
    hook(
        port,
        cwd,
        "prompt",
        input(
            "clear-2",
            cwd,
            json!({"prompt": "clear-2: plan the release"}),
        ),
    );
    until("the cleared conversation's first ask", || {
        asked("clear-2: plan the release") == 1
    });
}

#[test]
fn a_session_ends_with_where_the_hooks_handed_it_advice() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    let seen = Arc::new(std::sync::Mutex::new(vec![]));
    let port = flaky_memory(Arc::new(AtomicBool::new(false)), seen.clone());
    let (sid, cwd) = ("handed-1", home.path());
    let tool = json!({"tool_name": "Bash", "tool_input": {}});
    hook(port, cwd, "pre-tool", input(sid, cwd, tool));
    std::fs::write(markers(cwd).join(format!("session-{sid}")), "s-1").unwrap();
    let said = |t: &str, text: &str| {
        json!({"type": t, "message": {"role": t, "content": [{"type": "text", "text": text}]}})
            .to_string()
    };
    let lead =
        "Advice from the team memory (AmpUp Memory), learned from past sessions like this one";
    let handed = |event: &str, text: String| {
        json!({"type": "attachment", "attachment": {"type": "hook_additional_context",
               "hookEvent": event, "content": [text]}})
        .to_string()
    };
    let transcript = [
        said("user", "review the pull request"),
        handed(
            "UserPromptSubmit",
            format!(
                "{lead}:\nSituation: `code-review/review-a-pull-request`\nPost at most 3 findings."
            ),
        ),
        said("assistant", "Three findings."),
        said("user", "now fix the first and push"),
        handed(
            "PreToolUse",
            format!("{lead}: Check the migration ran first."),
        ),
        // Another hook's context is not the memory's: no line for it.
        handed("PreToolUse", "Lint passed.".into()),
        said("assistant", "Pushed."),
    ]
    .join("\n")
        + "\n";
    std::fs::write(cwd.join("t.jsonl"), transcript).unwrap();
    hook(port, cwd, "end", input(sid, cwd, json!({"reason": "exit"})));
    let ended = || {
        seen.lock()
            .unwrap()
            .iter()
            .find(|(_, _, c)| c["params"]["name"] == "end_session")
            .cloned()
    };
    until("the session ended", || ended().is_some());
    let (_, _, call) = ended().unwrap();
    let trace = call["params"]["arguments"]["transcript"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let at = |l: &str| {
        trace
            .find(l)
            .unwrap_or_else(|| panic!("no {l:?} in {trace}"))
    };
    // Each where it reached the agent: the first with the note it named, the step's with none to name.
    assert!(
        at("User: review the pull request")
            < at("  advice handed UserPromptSubmit code-review/review-a-pull-request")
    );
    assert!(at("  advice handed UserPromptSubmit") < at("Three findings."));
    assert!(at("User: now fix the first and push") < at("  advice handed PreToolUse\n"));
    assert_eq!(trace.matches("advice handed").count(), 2, "{trace}");
    assert!(
        !trace.contains("Post at most 3 findings"),
        "the advice's text: {trace}"
    );
}

#[test]
fn an_end_the_memory_couldnt_take_is_sent_again_where_it_was_going() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    let down = Arc::new(AtomicBool::new(true));
    let seen = Arc::new(std::sync::Mutex::new(vec![]));
    let port = flaky_memory(down.clone(), seen.clone());
    let (sid, cwd) = ("down-1", home.path());
    let tool = json!({"tool_name": "Bash", "tool_input": {}});
    hook_in(port, cwd, "pre-tool", input(sid, cwd, tool), Some("acme"));
    std::fs::write(markers(cwd).join(format!("session-{sid}")), "s-1").unwrap();
    let said = |t: &str, text: &str| {
        json!({"type": t, "message": {"role": t, "content": [{"type": "text", "text": text}]}})
            .to_string()
    };
    let transcript = [
        said("user", "draft the launch plan"),
        said("assistant", "the launch plan, drafted"),
    ]
    .join("\n")
        + "\n";
    std::fs::write(cwd.join("t.jsonl"), transcript).unwrap();
    // The session ends in org acme while the memory is down: its end waits in the outbox.
    hook_in(
        port,
        cwd,
        "end",
        input(sid, cwd, json!({"reason": "exit"})),
        Some("acme"),
    );
    let waiting = home
        .path()
        .join("config/outbox")
        .join(format!("end-{sid}.json"));
    until("the end kept to send again", || waiting.exists());
    // The memory is back, and the person has moved to org globex: the next session's start sends the end
    // to acme, as it was going, once its back-off is out (made due here, rather than waited out).
    down.store(false, Ordering::SeqCst);
    let mut item: Value =
        serde_json::from_str(&std::fs::read_to_string(&waiting).unwrap()).unwrap();
    assert!(item["next_at"].as_u64().is_some(), "{item}");
    item["next_at"] = json!(0);
    std::fs::write(&waiting, item.to_string()).unwrap();
    hook_in(
        port,
        cwd,
        "session-start",
        input("next-1", cwd, json!({"source": "startup"})),
        Some("globex"),
    );
    let ended = || {
        seen.lock()
            .unwrap()
            .iter()
            .find(|(p, _, c)| !p.starts_with("503") && c["params"]["name"] == "end_session")
            .cloned()
    };
    until("the end sent again", || ended().is_some());
    let (_, org, call) = ended().unwrap();
    assert_eq!(org, "acme");
    let args = &call["params"]["arguments"];
    assert_eq!(args["session_id"], "s-1");
    assert!(
        args["transcript"]
            .as_str()
            .is_some_and(|t| t.contains("draft the launch plan")),
        "{args}"
    );
    assert!(
        args["discard"].is_null(),
        "a kept session discarded: {args}"
    );
    until("the outbox emptied", || !waiting.exists());
}

#[test]
fn a_run_that_kept_no_transcript_ends_its_session_discarded() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    let seen = Arc::new(std::sync::Mutex::new(vec![]));
    let port = flaky_memory(Arc::new(AtomicBool::new(false)), seen.clone());
    // A `--no-session-persistence` run (a summarizer's): its hooks name a transcript that is never written.
    let (sid, cwd) = ("no-transcript-1", home.path());
    let tool = json!({"tool_name": "Bash", "tool_input": {}});
    hook(port, cwd, "pre-tool", input(sid, cwd, tool));
    std::fs::write(markers(cwd).join(format!("session-{sid}")), "s-1").unwrap();
    hook(
        port,
        cwd,
        "end",
        input(sid, cwd, json!({"reason": "other"})),
    );
    let ended = || {
        seen.lock()
            .unwrap()
            .iter()
            .find(|(_, _, c)| c["params"]["name"] == "end_session")
            .cloned()
    };
    until("the session ended", || ended().is_some());
    let (_, _, call) = ended().unwrap();
    let args = &call["params"]["arguments"];
    assert_eq!(args["session_id"], "s-1");
    assert_eq!(args["discard"], true, "{args}");
}

#[test]
fn a_prompt_the_memory_couldnt_answer_is_asked_again() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    let down = Arc::new(AtomicBool::new(true));
    let seen = Arc::new(std::sync::Mutex::new(vec![]));
    let port = flaky_memory(down.clone(), seen.clone());
    let (sid, cwd) = ("retry-1", home.path());
    let tool = json!({"tool_name": "Bash", "tool_input": {}});
    hook(port, cwd, "pre-tool", input(sid, cwd, tool));
    std::fs::write(markers(cwd).join(format!("session-{sid}")), "s-1").unwrap();
    // The first prompt's question never reaches the memory.
    hook(
        port,
        cwd,
        "prompt",
        input(sid, cwd, json!({"prompt": "deploy the api"})),
    );
    until("the first prompt's ask refused", || {
        seen.lock().unwrap().iter().any(|(p, _, c)| {
            p.starts_with("503") && c["params"]["arguments"]["question"] == "deploy the api"
        })
    });
    // Its copy lets go of the ask a moment after the refusal.
    std::thread::sleep(Duration::from_millis(500));
    // The memory is back.
    down.store(false, Ordering::SeqCst);
    hook(
        port,
        cwd,
        "prompt",
        input(sid, cwd, json!({"prompt": "and the worker"})),
    );
    // Asked again once the memory is back: by the first prompt's copy (a first prompt that tried and was refused
    // hands its ask to one), or by the next prompt.
    until("the ask made again", || {
        seen.lock().unwrap().iter().any(|(p, _, c)| {
            !p.starts_with("503")
                && ["deploy the api", "and the worker"].contains(
                    &c["params"]["arguments"]["question"]
                        .as_str()
                        .unwrap_or_default(),
                )
        })
    });
}

#[test]
fn a_session_is_remembered_whole_with_what_it_wrote() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    let seen = Arc::new(std::sync::Mutex::new(vec![]));
    let port = flaky_memory(Arc::new(AtomicBool::new(false)), seen.clone());
    let (sid, cwd) = ("whole-1", home.path());
    // A long answer (past the 60,000 characters a session body was cut to) and a document written whole.
    let answer = format!(
        "ANSWER-START {} ANSWER-MIDDLE {} ANSWER-END",
        "a ".repeat(40_000),
        "b ".repeat(40_000)
    );
    let lines = [
        json!({"type": "user", "message": {"role": "user", "content": "write the design doc"}}),
        json!({"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "tool_use", "name": "Write", "input": {"file_path": "/repo/docs/design.md",
             "content": format!("# Design\n\nDOC-START {} DOC-END", "c ".repeat(5_000))}},
            {"type": "text", "text": answer}]}}),
    ];
    let transcript: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(cwd.join("t.jsonl"), transcript).unwrap();
    hook(port, cwd, "end", input(sid, cwd, json!({"reason": "exit"})));
    let remembered = || {
        seen.lock()
            .unwrap()
            .iter()
            .find(|(path, _, _)| path.starts_with("/remember"))
            .map(|(_, _, b)| b["body"].as_str().unwrap_or_default().to_string())
    };
    until("the session remembered", || remembered().is_some());
    let body = remembered().unwrap();
    for part in [
        "ANSWER-START",
        "ANSWER-MIDDLE",
        "ANSWER-END",
        "wrote /repo/docs/design.md",
        "DOC-START",
        "DOC-END",
    ] {
        assert!(
            body.contains(part),
            "{part} missing from the remembered session"
        );
    }
}

#[test]
fn the_inbox_hands_on_what_the_context_takes() {
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    let port = fake_memory(Duration::from_millis(10));
    let (sid, cwd) = ("full-1", home.path());
    let tool = json!({"tool_name": "Bash", "tool_input": {}});
    // The markers directory, made as the hooks make it.
    hook(port, cwd, "pre-tool", input(sid, cwd, tool.clone()));
    // Two answers waiting that together outgrow the 10,000 characters a hook may add.
    for (n, word) in [(1, "first"), (2, "second")] {
        let text = format!("{word} {}", "x".repeat(6_000));
        std::fs::write(markers(cwd).join(format!("inbox-{sid}.{n:024}.1")), text).unwrap();
    }
    let (said, _) = hook(port, cwd, "pre-tool", input(sid, cwd, tool.clone()));
    assert!(
        said.contains("first") && !said.contains("second"),
        "{}",
        &said[..80.min(said.len())]
    );
    let (said, _) = hook(port, cwd, "pre-tool", input(sid, cwd, tool.clone()));
    assert!(
        said.contains("second") && !said.contains("first"),
        "{}",
        &said[..80.min(said.len())]
    );
    let (said, _) = hook(port, cwd, "pre-tool", input(sid, cwd, tool));
    assert!(said.trim().is_empty(), "{said}");
}

/// One turn of a transcript: what the person asked and what the agent answered, each a line.
fn turn(tag: &str) -> String {
    let said = |t: &str, text: String| {
        json!({"type": t, "message": {"role": t, "content": [{"type": "text", "text": text}]}})
            .to_string()
    };
    format!(
        "{}\n{}\n",
        said("user", format!("{tag} what the person asked")),
        said("assistant", format!("{tag} what the agent answered"))
    )
}

/// One turn of session `sid` as its harness runs it, with `env`: the prompt's hook, the turn written to its
/// transcript, then the turn's end.
fn take_turn(port: u16, cwd: &Path, sid: &str, tag: &str, env: &[(&str, &str)]) {
    use std::io::Write as _;
    let prompt = input(
        sid,
        cwd,
        json!({"prompt": format!("{tag} what the person asked")}),
    );
    hook_with(
        port,
        cwd,
        &["hook", "prompt", "--harness", "claude-code"],
        prompt,
        env,
    );
    std::fs::OpenOptions::new()
        .append(true)
        .open(cwd.join("t.jsonl"))
        .unwrap()
        .write_all(turn(tag).as_bytes())
        .unwrap();
    let stop = input(sid, cwd, json!({}));
    hook_with(
        port,
        cwd,
        &["hook", "stop", "--harness", "claude-code"],
        stop,
        env,
    );
}

/// Every request in `seen` whose words hold `tag`: what it was (its path, or the tool it called, after "503 " where
/// it was refused) and who it was signed as.
fn carried(
    seen: &std::sync::Mutex<Vec<(String, String, Value)>>,
    tag: &str,
) -> Vec<(String, String)> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(_, _, call)| call.to_string().contains(tag))
        .map(|(path, _, call)| {
            let what = match (path.starts_with("503"), call["params"]["name"].as_str()) {
                (true, Some(tool)) => format!("503 {tool}"),
                (false, Some(tool)) => tool.to_string(),
                (_, None) => path.clone(),
            };
            (what, call["_as"].as_str().unwrap_or_default().to_string())
        })
        .collect()
}

/// What a person says while sessions aren't remembered (`AMPUP_MEMORY_CAPTURE=off`) never reaches the memory, not
/// then and not once they are remembered again: its transcript's parts, the session's end and the note of it all
/// leave that stretch out, and carry what came before and after. (The prompt itself is still asked for advice
/// while it is off, as before: that is the asking, not the remembering.)
#[test]
fn what_is_said_while_sessions_arent_remembered_is_never_sent() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    let seen = Arc::new(std::sync::Mutex::new(vec![]));
    let port = flaky_memory(Arc::new(AtomicBool::new(false)), seen.clone());
    let (sid, cwd) = ("off-1", home.path());
    std::fs::write(cwd.join("t.jsonl"), "").unwrap();
    let start = input(sid, cwd, json!({"source": "startup"}));
    hook(port, cwd, "session-start", start);
    until("the session opened", || {
        markers(cwd).join(format!("session-{sid}")).exists()
    });
    take_turn(port, cwd, sid, "ONE-KEPT", &[]);
    take_turn(
        port,
        cwd,
        sid,
        "TWO-UNKEPT",
        &[("AMPUP_MEMORY_CAPTURE", "off")],
    );
    take_turn(port, cwd, sid, "THREE-KEPT", &[]);
    hook(port, cwd, "end", input(sid, cwd, json!({"reason": "exit"})));
    let sent = |tag: &str, what: &str| carried(&seen, tag).iter().any(|(w, _)| w.starts_with(what));
    for what in ["end_session", "/remember", "/transcripts"] {
        until(&format!("{what} carrying the turn after"), || {
            sent("THREE-KEPT", what)
        });
        assert!(sent("ONE-KEPT", what), "{what} lost the turn before");
    }
    // Only the asking for advice at that prompt carried it, and no later one did.
    let unkept: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(path, _, call)| (path.clone(), call.to_string()))
        .filter(|(_, said)| said.contains("TWO-UNKEPT"))
        .filter(|(_, said)| !said.contains("\"get_advice\"") || said.contains("THREE-KEPT"))
        .collect();
    assert!(
        unkept.is_empty(),
        "said while not remembered, and sent: {unkept:?}"
    );
}

/// A session is kept in one memory, as one person: where its first hook sent it. Once the person is signed in to
/// another memory, or as someone else, none of it goes there: not what it said before, not what it says after, by
/// its hooks. A new session there is kept as any is.
#[test]
fn a_session_is_sent_only_where_and_as_whom_it_began() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    let (first, second) = (
        Arc::new(std::sync::Mutex::new(vec![])),
        Arc::new(std::sync::Mutex::new(vec![])),
    );
    let up = || Arc::new(AtomicBool::new(false));
    let (a, b) = (
        flaky_memory(up(), first.clone()),
        flaky_memory(up(), second.clone()),
    );
    let (sid, cwd) = ("moved-1", home.path());
    std::fs::write(cwd.join("t.jsonl"), "").unwrap();
    // It begins in org acme, for the whole org.
    let org = ("AMPUP_MEMORY_ORG", "acme");
    hook_with(
        a,
        cwd,
        &["hook", "session-start", "--harness", "claude-code"],
        input(sid, cwd, json!({"source": "startup"})),
        &[org],
    );
    until("the session opened", || {
        markers(cwd).join(format!("session-{sid}")).exists()
    });
    take_turn(a, cwd, sid, "BEGAN-HERE", &[org]);
    until("its first turn sent where it began", || {
        !carried(&first, "BEGAN-HERE").is_empty()
    });
    // What went where it began, once its first turn's hooks are done.
    let asked = || first.lock().unwrap().len();
    let last = std::cell::Cell::new(asked());
    until("its hooks to finish", || {
        std::thread::sleep(Duration::from_secs(2));
        last.replace(asked()) == asked()
    });
    let began = carried(&first, "BEGAN-HERE").len();
    // Signed in to another memory, then to the first one as someone else, then to it for another part of the org (a
    // team, the person's own memory): the session goes on in each.
    let bob = [org, ("AMPUP_MEMORY_TOKEN", "bob")];
    let (team, mine) = (
        [org, ("AMPUP_MEMORY_TEAM", "payments")],
        [org, ("AMPUP_MEMORY_SCOPE", "mine")],
    );
    for (port, env, tag) in [
        (b, &[org][..], "SAID-ELSEWHERE"),
        (a, &bob[..], "SAID-AS-BOB"),
        (a, &team[..], "SAID-IN-A-TEAM"),
        (a, &mine[..], "SAID-AS-MINE"),
    ] {
        take_turn(port, cwd, sid, tag, env);
        hook_with(
            port,
            cwd,
            &["hook", "end", "--harness", "claude-code"],
            input(sid, cwd, json!({"reason": "exit"})),
            env,
        );
        // A new session of theirs there is kept: by then the hooks above have sent what they would.
        let next = format!("next-{port}-{}", tag.len());
        std::fs::write(cwd.join("t.jsonl.next"), "").unwrap();
        let mut start = input(&next, cwd, json!({"source": "startup"}));
        start["transcript_path"] = json!(cwd.join("t.jsonl.next"));
        hook_with(
            port,
            cwd,
            &["hook", "session-start", "--harness", "claude-code"],
            start,
            env,
        );
        until("the new session opened", || {
            markers(cwd).join(format!("session-{next}")).exists()
        });
    }
    std::thread::sleep(Duration::from_secs(2));
    for tag in ["BEGAN-HERE", "SAID-ELSEWHERE", "SAID-AS-BOB"] {
        let there = carried(&second, tag);
        assert!(there.is_empty(), "{tag} reached another memory: {there:?}");
        let as_bob: Vec<_> = carried(&first, tag)
            .into_iter()
            .filter(|(_, who)| who.ends_with("bob"))
            .collect();
        assert!(
            as_bob.is_empty(),
            "{tag} was sent as someone else: {as_bob:?}"
        );
    }
    assert_eq!(
        carried(&first, "BEGAN-HERE").len(),
        began,
        "what it said where it began was sent again, for another team or scope"
    );
    for tag in [
        "SAID-ELSEWHERE",
        "SAID-AS-BOB",
        "SAID-IN-A-TEAM",
        "SAID-AS-MINE",
    ] {
        let back = carried(&first, tag);
        assert!(
            back.is_empty(),
            "{tag}, said while kept elsewhere, was sent: {back:?}"
        );
    }
}

/// What the memory couldn't take waits on the machine for the sign-in that left it: another person signed in to
/// the same memory since never sends it as theirs, and it doesn't go while sessions aren't remembered here. Its
/// own sign-in, with sessions remembered, sends it.
#[test]
fn what_waits_in_the_outbox_goes_only_as_who_left_it() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    let home = temp_home();
    std::fs::create_dir_all(home.path().join("tmp")).unwrap();
    let down = Arc::new(AtomicBool::new(true));
    let seen = Arc::new(std::sync::Mutex::new(vec![]));
    let port = flaky_memory(down.clone(), seen.clone());
    let (sid, cwd) = ("alices-1", home.path());
    let alice = [("AMPUP_MEMORY_TOKEN", "alice")];
    // No copy of a hook stays to send what waits once the memory is back (one on a machine does, and this test is
    // it): what waits goes only when a later hook sends it.
    let outbox = home.path().join("config/outbox");
    std::fs::create_dir_all(&outbox).unwrap();
    let the_one = std::fs::File::create(outbox.join(".waiting")).unwrap();
    the_one.try_lock().unwrap();
    let run = |event: &str, sid: &str, extra: Value, env: &[(&str, &str)]| {
        hook_with(
            port,
            cwd,
            &["hook", event, "--harness", "claude-code"],
            input(sid, cwd, extra),
            env,
        )
    };
    run(
        "pre-tool",
        sid,
        json!({"tool_name": "Bash", "tool_input": {}}),
        &alice,
    );
    std::fs::write(markers(cwd).join(format!("session-{sid}")), "s-1").unwrap();
    std::fs::write(cwd.join("t.jsonl"), turn("ALICES-WORDS")).unwrap();
    run("end", sid, json!({"reason": "exit"}), &alice);
    let waiting = home
        .path()
        .join("config/outbox")
        .join(format!("end-{sid}.json"));
    until("the end kept to send again", || waiting.exists());
    // Alice's own hooks are done: nothing more of hers is on its way when the memory comes back.
    let asked = || seen.lock().unwrap().len();
    let last = std::cell::Cell::new(asked());
    until("her hooks to finish", || {
        std::thread::sleep(Duration::from_secs(2));
        last.replace(asked()) == asked()
    });
    down.store(false, Ordering::SeqCst);
    let due = || {
        let mut item: Value =
            serde_json::from_str(&std::fs::read_to_string(&waiting).unwrap()).unwrap();
        item["next_at"] = json!(0);
        std::fs::write(&waiting, item.to_string()).unwrap();
    };
    let sent = || {
        carried(&seen, "ALICES-WORDS")
            .into_iter()
            .filter(|(what, _)| !what.starts_with("503"))
            .collect::<Vec<_>>()
    };
    // Someone else's session starts here, then Alice's own with sessions not remembered: each drains the outbox.
    let off = [
        ("AMPUP_MEMORY_TOKEN", "alice"),
        ("AMPUP_MEMORY_CAPTURE", "off"),
    ];
    for (who, env) in [
        ("bobs-1", &[("AMPUP_MEMORY_TOKEN", "bob")][..]),
        ("alices-2", &off[..]),
    ] {
        due();
        run("session-start", who, json!({"source": "startup"}), env);
        until("the other session opened", || {
            markers(cwd).join(format!("session-{who}")).exists()
        });
        std::thread::sleep(Duration::from_secs(2));
        assert!(
            sent().is_empty(),
            "sent from {who}'s hooks: {:?}\n{:#?}",
            sent(),
            seen.lock()
                .unwrap()
                .iter()
                .map(|(p, _, c)| format!("{p} {} {}", c["params"]["name"], c["_as"]))
                .collect::<Vec<_>>()
        );
        assert!(waiting.exists(), "what waited was dropped");
    }
    due();
    run(
        "session-start",
        "alices-3",
        json!({"source": "startup"}),
        &alice,
    );
    until("the end sent as who left it", || !sent().is_empty());
    assert!(
        sent().iter().all(|(_, who)| who.ends_with("alice")),
        "{:?}",
        sent()
    );
    until("the outbox emptied", || !waiting.exists());
}
