//! Every episode is of a defined episode type: `/ingest` takes the records connectors write (a Slack thread, a
//! call transcript, a pull request, an agent's note, a synced CRM record), and refuses, with a 400 naming the
//! record, a source no type claims or a body that doesn't read as its type. One such record refuses its whole
//! batch: nothing in it lands.

use std::time::{Duration, Instant};

use memstore::auth::{self, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{Principal, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const OPS_KEY: &str = "msk_ops_admin_key_for_typed_episodes";

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn record(source: &str, body: &str) -> Value {
    json!({"source": source, "occurred_at": 1_760_000_000_000_000i64, "acl": ["group:o1"],
           "about": ["deal:42"], "body": body})
}

#[tokio::test]
async fn ingest_takes_typed_records_and_refuses_the_rest_whole() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "ops", "sha256": auth::hex(&sha2::Sha256::digest(OPS_KEY.as_bytes())),
                       "user": "svc:ops", "groups": [], "admin": true}]);
    let port = free_port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            catalog: Some(catalog),
            token_auth: Some(TokenAuth::new(Some(&keys.to_string()), None).unwrap()),
            ..Default::default()
        },
    ));
    let http = reqwest::Client::new();
    let up = Instant::now();
    while http
        .get(format!("http://127.0.0.1:{port}/"))
        .send()
        .await
        .is_err()
    {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let ingest = async |episodes: Vec<Value>| -> (u16, Value) {
        let r = http
            .post(format!("http://127.0.0.1:{port}/ingest"))
            .bearer_auth(OPS_KEY)
            .body(json!({ "episodes": episodes }).to_string())
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    };
    let reader = Principal::new("ana@o1.example", &["o1"]);
    let landed = async |id: &str| {
        store
            .episode_body(&Scope::Org, &reader, id)
            .await
            .unwrap()
            .is_some()
    };

    // What connectors write today, each of its type.
    let thread = json!({"messages": [
        {"ts": "1712.1", "user": "U1", "text": "xqthread the deck went out to Acme"},
        {"ts": "1712.2", "user": "U2", "text": "and the demo is booked for Friday"}]});
    let call = json!({"meeting": "meeting:9ec4", "participants": [{"id": "person:dana", "name": "Dana Lee"}],
        "turns": [{"speaker": "Dana Lee", "start_ms": 1000, "text": "xqcall we need security review first"}]});
    let typed = vec![
        record("slack:C09:1712.1", &thread.to_string()),
        record("meeting:9ec4", &call.to_string()),
        record(
            "github:A79-ai/ampup-memory#15",
            "# xqpr Typed episodes (pr A79-ai/ampup-memory#15, open)\n\nBy riley\n\nRefuses untyped writes.",
        ),
        record(
            "mcp:remember_memory:ana@o1.example:standup",
            "xqnote Priya owns the billing export.",
        ),
        // A Slack message as the connector sends it: one `author in #channel: text` line.
        record(
            "slack:C09:1712.3",
            "<@U1> in #C09: xqslackline renewal is on track",
        ),
        // A CRM record as the Ampersand sync sends it: its fields as one JSON object.
        record(
            "hubspot:deal:42",
            r#"{"id": "42", "dealname": "xqcrm Acme renewal", "dealstage": "closedwon"}"#,
        ),
    ];
    let (status, body) = ingest(typed).await;
    assert_eq!(status, 200, "{body}");
    let ids: Vec<String> = body["episode_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i.as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids.len(), 6, "{body}");
    for id in &ids {
        let up = Instant::now();
        while !landed(id).await {
            assert!(up.elapsed() < Duration::from_secs(10), "{id} never landed");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    // Refused: a source no type claims, a transcript that isn't one, a CRM record that isn't JSON, a body
    // with nothing in it. Each refuses its whole batch, the good record beside it too.
    let good = record("slack:C09:1800.1", "<@U1> in #C09: xqgood this one is fine");
    let refused = [
        (
            record("owner:1", "xqowner Priya owns billing"),
            "is of no episode type",
        ),
        (
            record("smoke", "xqsmoke a bare source"),
            "is of no episode type",
        ),
        (
            record("meeting:bad", r#"{"turns": "not a list of turns"}"#),
            "sales_call",
        ),
        (
            record("meeting:cut", "{\"turns\": [{\"speaker\""),
            "sales_call",
        ),
        (
            record("meeting:empty", r#"{"turns": []}"#),
            "nothing a sales_call reads",
        ),
        (record("hubspot:deal:43", "deal 43 closed"), "crm_update"),
        (record("note:blank", "  \n\n  "), "nothing a doc reads"),
    ];
    for (bad, why) in refused {
        let (status, body) = ingest(vec![good.clone(), bad.clone()]).await;
        assert_eq!(status, 400, "{bad}: {body}");
        let error = body["error"].as_str().unwrap_or_default();
        assert!(error.contains("episodes[1]"), "names the record: {error}");
        assert!(
            error.contains(bad["source"].as_str().unwrap()),
            "names the source: {error}"
        );
        assert!(error.contains(why), "says why: {error}");
    }
    // An unknown source is told what the types are, and what each claims.
    let (_, body) = ingest(vec![record("owner:1", "xqowner")]).await;
    let error = body["error"].as_str().unwrap_or_default();
    for known in [
        "sales_call (meeting:",
        "slack_thread (slack:)",
        "doc (mcp:remember_memory:",
    ] {
        assert!(error.contains(known), "{known}: {error}");
    }

    // Nothing refused landed: not the bad records, and not the good one sent beside them.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let good_id = memstore::Episode::sourced(
        "slack:C09:1800.1",
        good["body"].as_str().unwrap().as_bytes(),
        &[],
    )
    .episode_id;
    assert!(!landed(&good_id).await, "the batch was refused whole");
    let owner_id =
        memstore::Episode::sourced("owner:1", b"xqowner Priya owns billing", &[]).episode_id;
    assert!(!landed(&owner_id).await);
}
