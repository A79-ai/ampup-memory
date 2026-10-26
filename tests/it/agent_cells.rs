//! The deployment agent gives a cell's Deployments (`MEMSTORE_AGENT_ALSO_DEPLOYMENTS`) the same version
//! and flags as the engine's own.

use std::collections::BTreeMap;

use memstore::agent::{Kubernetes, Target};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn a_version_change_goes_to_every_cells_deployment() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (mut conn, _) = listener.accept().await.unwrap();
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut buf = vec![0; 64 << 10];
                let n = conn.read(&mut buf).await.unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
                let _ = conn
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
                    )
                    .await;
            });
        }
    });
    let k = Kubernetes::at(
        &format!("http://127.0.0.1:{port}"),
        None,
        None,
        "acme".into(),
        "memstore-a".into(),
        "memstore".into(),
    )
    .unwrap()
    .with_also(vec!["memstore-b".into()])
    .unwrap();
    let env = BTreeMap::from([("MEMSTORE_FLAG_X".to_string(), Some("1".to_string()))]);
    k.set("repo/memstore@sha256:abc", &env).await.unwrap();
    let mut got = vec![];
    while let Ok(r) = rx.try_recv() {
        got.push(r);
    }
    let lines: Vec<&str> = got.iter().map(|r| r.lines().next().unwrap()).collect();
    assert_eq!(
        lines,
        [
            "PATCH /apis/apps/v1/namespaces/acme/deployments/memstore-a HTTP/1.1",
            "PATCH /apis/apps/v1/namespaces/acme/deployments/memstore-b HTTP/1.1",
        ]
    );
    for r in &got {
        assert!(
            r.contains("repo/memstore@sha256:abc") && r.contains("MEMSTORE_FLAG_X"),
            "{r}"
        );
    }
    assert!(
        Kubernetes::at(
            "http://127.0.0.1:1",
            None,
            None,
            "acme".into(),
            "m".into(),
            "m".into()
        )
        .unwrap()
        .with_also(vec!["Not_A/Name".into()])
        .is_err()
    );
}
