//! The Claude Code plugin's hooks (`plugins/claude-code`, `memstore hook <event>`) against a real
//! `memstore serve --local`: a session is remembered as it goes, condensed and with its secrets redacted, and
//! what the memory knows is recalled into the next session's context. A hook never gets in a session's way.

use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use memstore::{Episode, Fact, Scope, Store, platform};
use serde_json::{Value, json};

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn serve(dir: &std::path::Path, port: u16) -> Server {
    let models = format!("{}/.cache/memstore/models", std::env::var("HOME").unwrap());
    let child = Command::new(env!("CARGO_BIN_EXE_memstore"))
        .args(["serve", "--local"])
        .arg(dir)
        .args(["org", &port.to_string()])
        .env("HOME", dir.with_extension("home"))
        .env(
            "MEMSTORE_MODEL_DIR",
            std::env::var("MEMSTORE_MODEL_DIR").unwrap_or(models),
        )
        .env_remove("MEMSTORE_EXTRACT")
        .env_remove("MEMSTORE_CALLER_IDENTITY")
        .env_remove("MEMSTORE_SERVE_BIND")
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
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

/// Run `memstore hook <event>` as Claude Code would: the hook's JSON on stdin. Returns its stdout; the
/// hook must always exit 0.
fn hook(event: &str, input: &Value, url: &str, tmp: &std::path::Path) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_memstore"))
        .args(["hook", event])
        .env("MEMSTORE_URL", url)
        .env("TMPDIR", tmp)
        .env_remove("MEMSTORE_TOKEN")
        .env_remove("MEMSTORE_CAPTURE")
        .env_remove("MEMSTORE_PLATFORM")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "hook {event} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn context(out: &str) -> String {
    let v: Value = serde_json::from_str(out).unwrap_or_else(|_| panic!("not JSON: {out:?}"));
    v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .to_string()
}

/// A transcript as Claude Code writes it: one JSON object per line.
fn transcript(lines: &[Value]) -> String {
    lines.iter().map(|l| format!("{l}\n")).collect()
}

fn user(text: &str) -> Value {
    json!({"type": "user", "message": {"role": "user", "content": text}})
}

fn claude(text: &str) -> Value {
    json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}})
}

const SECRET: &str = "sk-live-4f9Qa7Zx2Lm8Np3Rt6Vw1Yb5Cd0Ef";

/// The episodes in the store no extractor has read, which is all of them here: what the hooks remembered.
async fn remembered(dir: &std::path::Path) -> Vec<String> {
    let store = Store::new(platform::local_dir(dir).await.unwrap());
    let (eps, _) = store.to_extract(&Scope::Org, "nobody", 100).await.unwrap();
    eps.into_iter()
        .map(|e| String::from_utf8(e.body).unwrap())
        .filter(|b| b.starts_with("Claude Code session"))
        .collect()
}

#[tokio::test]
async fn a_session_is_remembered_condensed_and_recalled_in_the_next() {
    let dir = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("shopfront");
    std::fs::create_dir(&repo).unwrap();
    // What the memory already knows about the repo.
    {
        let store = Store::new(platform::local_dir(dir.path()).await.unwrap());
        store.ensure_scope(&Scope::Org).await.unwrap();
        let ep = Episode::new("slack:C1", b"Priya owns shopfront checkout.", &["*"]);
        let mut f = Fact::new("shopfront checkout", "owner", "Priya").from_episodes(&[&ep]);
        f.valid_from = ep.occurred_at;
        store
            .commit(&Scope::Org, "import", &[ep], &[f])
            .await
            .unwrap();
    }
    let port = free_port();
    let server = serve(dir.path(), port).await;
    let url = format!("http://127.0.0.1:{port}");
    let cwd = repo.to_str().unwrap();

    // A session starts in the repo: what the memory holds about it is in Claude's context.
    let start = json!({"hook_event_name": "SessionStart", "session_id": "s1", "cwd": cwd, "source": "startup"});
    let ctx = context(&hook("session-start", &start, &url, tmp.path()));
    assert!(ctx.contains("shopfront checkout · owner: Priya"), "{ctx}");

    // The first prompt recalls what bears on it; later prompts don't repeat it.
    let prompt = json!({"hook_event_name": "UserPromptSubmit", "session_id": "s1", "cwd": cwd,
                        "prompt": "who owns checkout in shopfront?"});
    assert!(context(&hook("prompt", &prompt, &url, tmp.path())).contains("Priya"));
    assert_eq!(hook("prompt", &prompt, &url, tmp.path()), "");

    // The session compacts: it is remembered, condensed, its secret redacted.
    let path = tmp.path().join("s1.jsonl");
    let mut lines = vec![
        json!({"type": "user", "isMeta": true, "message": {"role": "user", "content": "<local-command-caveat>ignore</local-command-caveat>"}}),
        user("<command-name>/clear</command-name>"),
        user(&format!(
            "Move checkout retries behind a flag. The staging key is {SECRET} if you need it."
        )),
        json!({"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "thinking", "thinking": "private reasoning"},
            {"type": "text", "text": "Done: retries are behind checkout_retries, off by default."},
            {"type": "tool_use", "name": "Edit", "input": {"file_path": format!("{cwd}/src/checkout.rs")}},
        ]}}),
        json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "content": "file contents nobody needs"}]}}),
        "not json at all".into(),
    ];
    std::fs::write(&path, transcript(&lines)).unwrap();
    let end = json!({"hook_event_name": "PreCompact", "session_id": "s1", "cwd": cwd,
                     "transcript_path": path, "trigger": "auto"});
    assert_eq!(hook("session-end", &end, &url, tmp.path()), "");
    drop(server);
    let bodies = remembered(dir.path()).await;
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    let body = &bodies[0];
    assert!(
        body.contains("Claude Code session s1 in shopfront."),
        "{body}"
    );
    assert!(
        body.contains(&format!("Files changed: {cwd}/src/checkout.rs")),
        "{body}"
    );
    assert!(
        body.contains("User: Move checkout retries behind a flag."),
        "{body}"
    );
    assert!(
        body.contains("Claude: Done: retries are behind checkout_retries"),
        "{body}"
    );
    assert!(
        body.contains("[redacted]") && !body.contains(SECRET),
        "{body}"
    );
    for gone in [
        "private reasoning",
        "file contents nobody needs",
        "/clear",
        "caveat",
    ] {
        assert!(!body.contains(gone), "{gone} in {body}");
    }

    // The Stop hook remembers it again only once there are five new prompts.
    let port = free_port();
    let _server = serve(dir.path(), port).await;
    let url = format!("http://127.0.0.1:{port}");
    let stop =
        json!({"hook_event_name": "Stop", "session_id": "s1", "cwd": cwd, "transcript_path": path});
    lines.extend((1..=4).map(|i| user(&format!("follow-up {i}"))));
    std::fs::write(&path, transcript(&lines)).unwrap();
    hook("stop", &stop, &url, tmp.path());
    lines.push(user("follow-up 5"));
    lines.push(claude("Answered the fifth follow-up."));
    std::fs::write(&path, transcript(&lines)).unwrap();
    hook("stop", &stop, &url, tmp.path());
    drop(_server);
    let bodies = remembered(dir.path()).await;
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    assert!(bodies.iter().any(|b| b.contains("follow-up 5")));
}

#[tokio::test]
async fn a_hook_never_gets_in_the_way() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("s.jsonl");
    std::fs::write(&path, transcript(&[user("hello")])).unwrap();
    // No memstore listening: every hook exits 0 and adds nothing to the session.
    let url = format!("http://127.0.0.1:{}", free_port());
    let input = json!({"hook_event_name": "SessionEnd", "session_id": "s", "cwd": tmp.path(),
                       "transcript_path": path, "prompt": "hi", "reason": "other"});
    for event in ["session-start", "prompt", "stop", "session-end"] {
        assert_eq!(hook(event, &input, &url, tmp.path()), "", "{event}");
    }
    // Nor does input it can't read.
    let mut child = Command::new(env!("CARGO_BIN_EXE_memstore"))
        .args(["hook", "session-end"])
        .env("MEMSTORE_URL", &url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"not json").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success() && out.stdout.is_empty());
}
