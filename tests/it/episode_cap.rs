//! A trial deployment is capped (`MEMSTORE_MAX_EPISODES`): writes past the cap are refused with a 403 the
//! caller can act on, over HTTP and MCP alike, while reads go on; and a cap that isn't a number stops the
//! server from starting.

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn serve(dir: &std::path::Path, port: u16, cap: &str) -> Command {
    let models = format!("{}/.cache/memstore/models", std::env::var("HOME").unwrap());
    let mut c = Command::new(env!("CARGO_BIN_EXE_memstore"));
    c.env("HOME", dir.with_extension("home"))
        .env(
            "MEMSTORE_MODEL_DIR",
            std::env::var("MEMSTORE_MODEL_DIR").unwrap_or(models),
        )
        .env("MEMSTORE_MAX_EPISODES", cap)
        .args(["serve", "--local"])
        .arg(dir)
        .args(["org", &port.to_string()])
        .env_remove("MEMSTORE_CALLER_IDENTITY")
        .env_remove("MEMSTORE_SERVE_BIND")
        .env_remove("MEMSTORE_PLATFORM")
        .env_remove("MEMSTORE_DEPLOYMENT_CREDENTIAL");
    c
}

async fn remember(port: u16, body: &str) -> (u16, Value) {
    let r = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/remember"))
        .json(&json!({"source": "notes", "body": body}))
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or_default())
}

async fn mcp(port: u16, tool: &str, args: Value) -> Value {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": tool, "arguments": args}});
    reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .header("accept", "application/json, text/event-stream")
        .json(&call)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["result"]
        .clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_capped_deployment_refuses_writes_past_its_cap_and_still_answers() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let child = serve(dir.path(), port, "3")
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let _server = Server(child);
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

    // From empty, six writes at once: exactly three land.
    let burst: Vec<_> = (0..6)
        .map(|i| {
            tokio::spawn(async move {
                remember(
                    port,
                    &format!("trial note {i}: the Acme renewal is owned by Priya"),
                )
                .await
                .0
            })
        })
        .collect();
    let mut landed = 0;
    for b in burst {
        landed += (b.await.unwrap() == 200) as u32;
    }
    assert_eq!(landed, 3, "a burst of writes overshot the cap");
    // Over the cap, over HTTP: a 403 that says what the cap is and what to do.
    let (status, body) = remember(port, "one note too many").await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["cap_reached"], true);
    let msg = body["error"].as_str().unwrap();
    assert!(
        msg.contains("capped at 3 episodes") && msg.contains("reached"),
        "{msg}"
    );
    // The count spans every org on the deployment: it stays out of what one caller sees.
    assert!(!msg.contains("has 3"), "{msg}");

    // And over MCP: the agent is told the same, not "tool failed".
    let r = mcp(
        port,
        "remember_memory",
        json!({"source": "agent", "body": "and another"}),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");
    let text = r["content"][0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("capped at 3 episodes"), "{text}");

    // Reads go on.
    let r = mcp(port, "search_memory", json!({"query": "Acme renewal"})).await;
    assert_ne!(r["isError"], true, "{r}");
}

#[test]
fn a_cap_that_is_not_a_number_stops_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let out = serve(dir.path(), free_port(), "a thousand")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("MEMSTORE_MAX_EPISODES is a whole number"),
        "{err}"
    );
}

/// A writer whose request goes away while it leads a group commit doesn't take the writers queued behind
/// it down with it: theirs land (an extraction run's commit queued behind an HTTP write whose client hung
/// up failed whole before), and (with a cap set, which holds a lock per queued commit) every write after
/// them goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_commit_leader_strands_no_one() {
    if !crate::own_process("episode_cap::a_cancelled_commit_leader_strands_no_one") {
        return;
    }
    // Set before any write, in a process of its own.
    unsafe { std::env::set_var("MEMSTORE_MAX_EPISODES", "1000") };
    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(crate::local_store(dir.path()).await);
    store.ensure_scope(&memstore::Scope::Org).await.unwrap();
    let write = |s: std::sync::Arc<memstore::Store>, i: usize| async move {
        let ep = memstore::Episode::new(
            "note:owner",
            format!("note {i}").as_bytes(),
            &["group:local"],
        );
        s.commit(&memstore::Scope::Org, "test", &[ep], &[]).await
    };
    // A commit of facts alone, as an extraction run makes: no episode, so no cap lock to wait on first; it
    // joins the queue behind whichever write is leading.
    let base = memstore::Episode::new("note:base", b"the base note", &["group:local"]);
    store
        .commit(
            &memstore::Scope::Org,
            "test",
            std::slice::from_ref(&base),
            &[],
        )
        .await
        .unwrap();
    let facts = |s: std::sync::Arc<memstore::Store>, i: usize, base: memstore::Episode| async move {
        let f = memstore::Fact::new(&format!("e{i}"), "note", "v").from_episodes(&[&base]);
        s.commit(&memstore::Scope::Org, "test", &[], &[f]).await
    };
    // The abort lands at a different point of the leader's commit each round.
    for round in 0..40 {
        let leader = tokio::spawn(write(store.clone(), round * 10));
        tokio::time::sleep(Duration::from_millis(1 + round as u64 % 8)).await;
        let queued: Vec<_> = (1..4)
            .map(|i| tokio::spawn(facts(store.clone(), round * 10 + i, base.clone())))
            .collect();
        tokio::time::sleep(Duration::from_micros(250 * (round as u64 % 5))).await;
        leader.abort();
        for q in queued {
            tokio::time::timeout(Duration::from_secs(20), q)
                .await
                .expect("a queued writer was stranded by a cancelled leader")
                .unwrap()
                .expect("a queued writer's commit failed with its leader's caller");
        }
        // And the next write isn't held up by a lock a stranded commit kept.
        tokio::time::timeout(
            Duration::from_secs(20),
            write(store.clone(), round * 10 + 9),
        )
        .await
        .expect("a write after a cancelled leader deadlocked")
        .unwrap();
    }
}
