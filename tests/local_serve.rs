//! `memstore serve --local`: one binary on a laptop, no cloud and no Docker. Memories survive a restart, and a
//! server that answers everyone without sign-in refuses to listen beyond this machine.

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

/// The real binary, serving `dir` on `port`.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A home directory of its own, so nothing the server writes can land in the real `~/.cache`; the
/// embedding model is still read from the real cache rather than downloaded again.
fn home_of(dir: &std::path::Path) -> std::path::PathBuf {
    dir.with_extension("home")
}

async fn serve_local(dir: &std::path::Path, port: u16) -> Server {
    let models = format!("{}/.cache/memstore/models", std::env::var("HOME").unwrap());
    let child = Command::new(env!("CARGO_BIN_EXE_memstore"))
        .env("HOME", home_of(dir))
        .env(
            "MEMSTORE_MODEL_DIR",
            std::env::var("MEMSTORE_MODEL_DIR").unwrap_or(models),
        )
        .args(["serve", "--local"])
        .arg(dir)
        .args(["org", &port.to_string()])
        .env_remove("MEMSTORE_CALLER_IDENTITY")
        .env_remove("MEMSTORE_SERVE_BIND")
        .env_remove("MEMSTORE_PLATFORM")
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let server = Server(child);
    let http = reqwest::Client::new();
    let up = Instant::now();
    while http
        .get(format!("http://127.0.0.1:{port}/"))
        .send()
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

/// What `search_memory` answers over MCP, as an agent (Claude Code) would call it.
async fn search(port: u16, query: &str) -> String {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": "search_memory", "arguments": {"query": query}}});
    let res = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .header("accept", "application/json, text/event-stream")
        .json(&call)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let v: Value = res.json().await.unwrap();
    v["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// Write one fact, cited by one episode shared with the local caller, straight into the directory (no
/// server holds it), the way an import would.
async fn remember(dir: &std::path::Path, entity: &str, value: &str) {
    let store = Store::new(platform::local_dir(dir).await.unwrap());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let ep = Episode::new(
        "note",
        format!("{entity} is owned by {value}").as_bytes(),
        &["group:local"],
    );
    let fact = Fact::new(entity, "owner", value).from_episodes(&[&ep]);
    store
        .commit(&Scope::Org, "test", &[ep], &[fact])
        .await
        .unwrap();
}

#[tokio::test]
async fn memories_written_locally_are_searchable_and_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    remember(dir.path(), "billing export", "priya").await;

    let port = free_port();
    let server = serve_local(dir.path(), port).await;
    let hits = search(port, "billing export owner").await;
    assert!(hits.contains("priya"), "first start: {hits}");
    drop(server);

    // The server is gone; the directory alone carries what's in it, and takes new writes.
    remember(dir.path(), "slack connector", "omar").await;
    let port = free_port();
    let _server = serve_local(dir.path(), port).await;
    let hits = search(port, "billing export owner").await;
    assert!(hits.contains("priya"), "after restart: {hits}");
    let hits = search(port, "slack connector owner").await;
    assert!(hits.contains("omar"), "written between runs: {hits}");

    // The index was built inside the directory, and nothing went to the default index location.
    let indexed = Instant::now();
    while !dir.path().join("index").exists() {
        assert!(
            indexed.elapsed() < Duration::from_secs(60),
            "no index under the directory"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let stray = home_of(dir.path()).join(".cache/memstore/index");
    assert!(
        !stray.exists(),
        "an index was written to {}",
        stray.display()
    );
}

#[tokio::test]
async fn a_local_server_refuses_to_listen_beyond_this_machine() {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_memstore"))
        .args(["serve", "--local"])
        .arg(dir.path())
        .args(["org", &free_port().to_string()])
        .env("MEMSTORE_SERVE_BIND", "0.0.0.0")
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "a no-sign-in server bound to every interface"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("127.0.0.1 only"), "{err}");
}

#[tokio::test]
async fn a_web_page_that_rebinds_its_domain_to_this_machine_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    remember(dir.path(), "billing export", "priya").await;
    let port = free_port();
    let _server = serve_local(dir.path(), port).await;
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": "search_memory", "arguments": {"query": "billing export"}}});
    let http = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/mcp");
    // DNS rebinding: the browser connects to 127.0.0.1 but still names the attacker's domain.
    for (why, host, origin) in [
        ("a foreign Host", format!("evil.example:{port}"), None),
        (
            "a foreign Origin",
            format!("127.0.0.1:{port}"),
            Some("http://evil.example".to_string()),
        ),
    ] {
        let mut req = http.post(&url).header("host", host).json(&call);
        if let Some(o) = origin {
            req = req.header("origin", o);
        }
        let res = req.send().await.unwrap();
        assert_eq!(res.status().as_u16(), 403, "{why}");
        let body = res.text().await.unwrap();
        assert!(!body.contains("priya"), "{why}: {body}");
    }
    // The same call addressed to this machine is answered.
    assert!(search(port, "billing export owner").await.contains("priya"));
}

#[tokio::test]
async fn a_search_during_the_first_index_build_reads_the_facts_directly() {
    use std::sync::Arc;

    use arrow_array::{RecordBatch, RecordBatchIterator, StringArray};
    use arrow_schema::{DataType, Field, Schema};

    let dir = tempfile::tempdir().unwrap();
    remember(dir.path(), "billing export", "priya").await;
    // The first build writes `open` before its full-text index, and `files` (the commit point) last.
    // Caught in between: an `open` part with no index and no `files` marker beside it.
    let open = dir.path().join("index/memory_org/v6/open.lance");
    let schema = Arc::new(Schema::new(vec![Field::new("x", DataType::Utf8, false)]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![Arc::new(StringArray::from(vec!["half built"]))],
    )
    .unwrap();
    lance::Dataset::write(
        RecordBatchIterator::new(vec![Ok(batch)], schema),
        open.to_str().unwrap(),
        None,
    )
    .await
    .unwrap();

    let port = free_port();
    let _server = serve_local(dir.path(), port).await;
    let hits = search(port, "billing export owner").await;
    assert!(hits.contains("priya"), "mid-build search: {hits}");
}

/// An MCP `tools/call`'s text and whether it failed.
async fn tool(port: u16, name: &str, args: Value) -> (String, bool) {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": name, "arguments": args}});
    let v: Value = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .json(&call)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let r = &v["result"];
    (
        r["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        r["isError"].as_bool().unwrap_or(false),
    )
}

#[tokio::test]
async fn an_agent_remembers_on_a_laptop_and_reads_it_back_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let server = serve_local(dir.path(), port).await;

    // Over MCP, as Claude Code calls it.
    let (text, failed) = tool(
        port,
        "remember_memory",
        json!({"source": "session:memstore", "body": "we chose closures over deletes for supersession"}),
    )
    .await;
    assert!(
        !failed && text.contains("remembered in org as episode"),
        "{text}"
    );
    let by_mcp = text
        .split("episode ")
        .nth(1)
        .unwrap()
        .split(',')
        .next()
        .unwrap()
        .to_string();

    // Over plain HTTP, as a hook or a script does.
    let res = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/remember"))
        .json(&json!({"source": "hook:stop", "body": "session ended: G4 shipped"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let body: Value = res.json().await.unwrap();
    let by_http = body["episode_id"].as_str().unwrap().to_string();

    drop(server);
    let port = free_port();
    let _server = serve_local(dir.path(), port).await;
    for (id, text) in [(&by_mcp, "closures over deletes"), (&by_http, "G4 shipped")] {
        let (got, failed) = tool(port, "get_episode", json!({"episode_id": id})).await;
        assert!(!failed && got.contains(text), "{id}: {got}");
    }
}
