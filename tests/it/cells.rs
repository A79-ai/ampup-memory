//! Cells: the default cell's server forwards a request for another cell's org to that cell, serves it itself
//! where that cell can't be reached, and a cell's servers keep a writer lease of their own.

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

async fn serve(dir: &std::path::Path, port: u16, env: &[(&str, String)]) -> Server {
    let models = format!("{}/.cache/memstore/models", std::env::var("HOME").unwrap());
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_memstore"));
    cmd.env("HOME", dir.with_extension("home"))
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
        .stderr(Stdio::inherit());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let server = Server(cmd.spawn().unwrap());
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

/// Another cell's server: answers anything with `x-cell: acme`, and sends back the request it got.
async fn fake_cell() -> (u16, tokio::sync::mpsc::UnboundedReceiver<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (mut conn, _) = listener.accept().await.unwrap();
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut buf = vec![0; 64 << 10];
                let n = conn.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return; // the reachability probe
                }
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
                let _ = conn
                    .write_all(b"HTTP/1.1 201 Created\r\nx-cell: acme\r\ncontent-length: 4\r\nconnection: close\r\n\r\ncell")
                    .await;
            });
        }
    });
    (port, rx)
}

#[tokio::test]
async fn the_default_cell_forwards_another_cells_org_and_never_serves_it_when_that_cell_is_down() {
    let dir = tempfile::tempdir().unwrap();
    let (cell, mut got) = fake_cell().await;
    let port = free_port();
    let _server = serve(
        dir.path(),
        port,
        &[
            (
                "MEMSTORE_CELL_MAP",
                r#"{"acme": "acme", "gone": "gone"}"#.into(),
            ),
            (
                "MEMSTORE_CELL_URLS",
                format!(
                    r#"{{"acme": "http://127.0.0.1:{cell}", "gone": "http://127.0.0.1:{}"}}"#,
                    free_port()
                ),
            ),
        ],
    )
    .await;
    let http = reqwest::Client::new();

    let res = http
        .post(format!("http://127.0.0.1:{port}/mcp?org=acme"))
        .header("authorization", "Bearer t0ken")
        .body("{\"jsonrpc\": \"2.0\"}")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 201);
    assert_eq!(res.headers()["x-cell"], "acme");
    assert_eq!(res.text().await.unwrap(), "cell");
    let sent = got.recv().await.unwrap();
    assert!(sent.starts_with("POST /mcp?org=acme HTTP/1.1"), "{sent}");
    assert!(
        sent.to_ascii_lowercase()
            .contains("authorization: bearer t0ken"),
        "{sent}"
    );
    assert!(sent.ends_with("{\"jsonrpc\": \"2.0\"}"), "{sent}");

    // Selected by header too.
    let res = http
        .get(format!("http://127.0.0.1:{port}/v1/facts"))
        .header("x-memstore-org", "acme")
        .send()
        .await
        .unwrap();
    assert_eq!(
        res.headers().get("x-cell").map(|v| v.to_str().unwrap()),
        Some("acme")
    );

    // The default cell's own org: served here.
    let res = http
        .get(format!("http://127.0.0.1:{port}/v1/facts?org=other"))
        .send()
        .await
        .unwrap();
    assert!(res.headers().get("x-cell").is_none(), "other was forwarded");
    assert_ne!(res.status().as_u16(), 503);

    // An org whose cell can't be reached: asked again later, never served (or loaded) here.
    let res = http
        .get(format!("http://127.0.0.1:{port}/v1/facts?org=gone"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 503);
}

#[tokio::test]
async fn a_cells_servers_keep_a_writer_lease_of_their_own() {
    let dir = tempfile::tempdir().unwrap();
    let _server = serve(dir.path(), free_port(), &[("MEMSTORE_CELL", "acme".into())]).await;
    let found = |name: &str| {
        walkdir(dir.path())
            .iter()
            .any(|p| p.file_name().is_some_and(|f| f == name))
    };
    let up = Instant::now();
    while !found("_writer-acme") {
        assert!(
            up.elapsed() < Duration::from_secs(60),
            "no _writer-acme lease"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(!found("_writer"), "the default cell's lease was taken");
}

fn walkdir(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = vec![];
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walkdir(&p));
        }
        out.push(p);
    }
    out
}
