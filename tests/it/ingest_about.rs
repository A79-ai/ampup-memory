//! `/ingest` into a typed scope, end to end: an episode `about` an id that names no type of the scope's schema is
//! the caller's mistake, answered 400 with the episode's place in the batch and why, and the batch is refused
//! whole; an `about` the schema types is committed.

use std::time::{Duration, Instant};

use memstore::auth::{self, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{Scope, Store};
use serde_json::{Value, json};
use sha2::Digest;

use crate::isolation::{ADMIN_KEY, admin, post};

#[tokio::test(flavor = "multi_thread")]
async fn an_about_id_the_schema_has_no_type_for_is_a_400_naming_the_episode() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = memstore::platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    Store::new(catalog.clone())
        .ensure_scope(&Scope::Org)
        .await
        .unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let auth = TokenAuth::new(Some(&keys.to_string()), None).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog),
            token_auth: Some(auth),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while reqwest::get(s).await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    admin(
        s,
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
    )
    .await;
    admin(
        s,
        json!({"op": "set_schema", "org": "acme", "schema": "sales"}),
    )
    .await;

    let episode = |n: u32, about: &str| {
        json!({"source": format!("github:acme/app#{n}"), "occurred_at": 1_700_000_000_000_000i64,
               "acl": ["group:eng"], "about": [about], "body": format!("PR {n}: retry the billing export")})
    };
    // The second is about a repo, which the sales schema has no type for: the whole batch is refused.
    let (status, body) = post(
        &format!("{s}/ingest?org=acme"),
        ADMIN_KEY,
        &json!({"episodes": [episode(1, "account:Globex"), episode(2, "repo:acme/app")]}),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    let why = serde_json::from_str::<Value>(&body).unwrap()["error"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        why.starts_with("episodes[1]: ")
            && why.contains(r#"is about "repo:acme/app", which names no type of schema sales"#),
        "{why}"
    );

    // Without it, the batch commits.
    let (status, body) = post(
        &format!("{s}/ingest?org=acme"),
        ADMIN_KEY,
        &json!({"episodes": [episode(1, "account:Globex")]}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["committed"],
        1,
        "{body}"
    );
}
