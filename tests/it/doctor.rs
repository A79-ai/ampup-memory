//! `memstore doctor` (also `memstore hook status`, the plugin's `/memstore:status`) against a real
//! `memstore serve` signing people in through a stand-in Auth0, run as the plugin runs it: told nothing but the
//! CLI's context. It says where the memory is and that it's up, who is calling and how long their token has
//! left, the org, what the server lets them do there and what the memory runs (extraction, compiling, advice
//! learning and its evidence bar, the session arms), all from `GET /doctor`, and how the last hook went,
//! warnings included: a harness shows the person nothing a hook says on stderr. Against a server that isn't
//! there it says so and fails. Refused: `/doctor` for an org the caller isn't in, and for nobody signed in.

use serde_json::{Value, json};

use crate::auth0_cli_login::{
    CLI_APP, CONSOLE_APP, Person, Serve, admin, id_token, serve, start_auth0,
};
use crate::fake_model::fake_model;
use crate::isolation::post;
use crate::session_lifecycle::{helped, model};

/// `memstore <args>` as `p`, told nothing of where the memory is: (succeeded, stdout + stderr).
async fn run(p: &Person, env: &[(&str, &str)], args: &[&str], stdin: &str) -> (bool, String) {
    let mut c = p.cmd(args);
    c.env_remove("MEMSTORE_URL")
        .env_remove("MEMSTORE_TOKEN")
        .env_remove("MEMSTORE_SCOPE")
        .env_remove("MEMSTORE_CONTEXT")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (k, v) in env {
        c.env(k, v);
    }
    let stdin = stdin.to_string();
    let out = tokio::task::spawn_blocking(move || {
        let mut child = c.spawn().unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    })
    .await
    .unwrap();
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// A GET of `/doctor` with `bearer` (none: unsigned): the status and the answer.
async fn doctor_as(s: &Serve, sel: &str, bearer: Option<&str>) -> (u16, Value) {
    let mut r = reqwest::Client::new().get(format!("{}/doctor{sel}", s.url));
    if let Some(b) = bearer {
        r = r.bearer_auth(b);
    }
    let r = r.send().await.unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn doctor_says_who_where_what_runs_and_how_the_last_hook_went() {
    let dir = tempfile::tempdir().unwrap();
    let auth0 = start_auth0().await;
    let model_port = fake_model(model(helped())).await;
    let ids = format!("{CONSOLE_APP},{CLI_APP}");
    let callback = crate::claude_code_plugin::free_port().to_string();
    let model_url = format!("http://127.0.0.1:{model_port}/v1");
    let models = std::env::var("MEMSTORE_MODEL_DIR").unwrap_or(format!(
        "{}/.cache/memstore/models",
        std::env::var("HOME").unwrap()
    ));
    let s: &Serve = &serve(
        dir.path(),
        &[
            ("MEMSTORE_AUTH0_ISSUER", auth0.issuer.as_str()),
            ("MEMSTORE_AUTH0_CLIENT_IDS", ids.as_str()),
            ("MEMSTORE_AUTH0_CLI_CLIENT_ID", CLI_APP),
            ("MEMSTORE_AUTH0_CLI_CALLBACK_PORT", callback.as_str()),
            ("MEMSTORE_EXTRACT", "openai"),
            ("MEMSTORE_EXTRACT_URL", model_url.as_str()),
            ("MEMSTORE_EXTRACT_MODEL", "fake-model"),
            ("MEMSTORE_MODEL_DIR", models.as_str()),
            ("MEMSTORE_ADVICE_HOLDOUT", "0.15"),
        ],
    )
    .await;
    admin(
        s,
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com", "auth0_org": "org_A"}),
    )
    .await;
    admin(
        s,
        json!({"op": "create_org", "org": "beta", "admin": "bob@beta.com", "auth0_org": "org_B"}),
    )
    .await;
    let alice = Person::new();
    alice
        .sign_in(
            &auth0,
            "alice@acme.com",
            &["join", &s.url, "--org", "acme", "--no-browser"],
        )
        .await;

    // Signed in, before any hook: where, who and until when, the org, and what runs there.
    let (ok, out) = run(&alice, &[], &["doctor"], "").await;
    assert!(ok, "{out}");
    for want in [
        format!("memstore at {}: up (from ", s.url),
        "calling as alice@acme.com (signed in; token renews itself, ".into(),
        "m left on this one)".into(),
        "org acme".into(),
        "the server sees you as alice@acme.com in org:acme: reads and writes".into(),
        "extraction on for what the schema reads only: sessions and notes its `extract` section doesn't name aren't".into(),
        "; skills compile: off (no compile sources: an admin's set_settings {compile_sources: [\"<source prefix>\"]})".into(),
        "advice: 0 notes, 0 past the evidence bar (helped 3 people); learning off, routing on; sessions: 20% trial, 15% holdout".into(),
        "last hook: none has run here yet".into(),
    ] {
        assert!(out.contains(&want), "{want:?} in:\n{out}");
    }

    // The org's admin turns learning on: doctor says so, and the plugin's status command says the same.
    let (status, body) = post(
        &format!("{}/admin", s.url),
        &id_token(&auth0.issuer, "alice@acme.com", Some("org_A")),
        &json!({"op": "set_settings", "org": "acme", "settings": {"advice": true}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (ok, status_out) = run(&alice, &[], &["hook", "status"], "").await;
    assert!(ok && status_out.contains("learning on"), "{status_out}");

    // A hook that works is recorded as ok.
    let input =
        json!({"session_id": "cc-doctor-1", "cwd": dir.path(), "hook_event_name": "SessionStart"});
    let (ok, out) = run(&alice, &[], &["hook", "session-start"], &input.to_string()).await;
    assert!(ok && out.contains("memstore session: "), "{out}");
    let (_, out) = run(&alice, &[], &["doctor"], "").await;
    assert!(out.contains("last hook: session-start "), "{out}");
    assert!(out.contains("s ago: ok"), "{out}");

    // One that couldn't reach the memory fails silently in the harness, but doctor shows what went wrong.
    let gone = format!(
        "http://127.0.0.1:{}",
        crate::claude_code_plugin::free_port()
    );
    let env = [("MEMSTORE_URL", gone.as_str())];
    let (ok, _) = run(&alice, &env, &["hook", "session-start"], &input.to_string()).await;
    assert!(ok, "a hook never fails the harness");
    let (ok, out) = run(&alice, &env, &["doctor"], "").await;
    assert!(!ok, "doctor fails when the memory is down: {out}");
    assert!(
        out.contains(&format!("memstore at {gone} (from MEMSTORE_URL): down")),
        "{out}"
    );
    // A server that answers but refuses the caller is up, and doctor says it refused them.
    let env = [
        ("MEMSTORE_URL", s.url.as_str()),
        ("MEMSTORE_TOKEN", "not-a-token"),
    ];
    let (ok, refused) = run(&alice, &env, &["doctor"], "").await;
    assert!(!ok, "{refused}");
    assert!(
        refused.contains(&format!(
            "memstore at {} (from MEMSTORE_URL): up, but it refused this caller",
            s.url
        )),
        "{refused}"
    );
    assert!(out.contains("last hook: session-start "), "{out}");
    assert!(
        out.contains(&format!("no session: no memstore at {gone}")),
        "the hook's warning, kept: {out}"
    );

    // Refused: another org's member asking about acme, and nobody signed in.
    let bob = id_token(&auth0.issuer, "bob@beta.com", Some("org_B"));
    let (status, v) = doctor_as(s, "?org=acme", Some(&bob)).await;
    assert_eq!(status, 403, "{v}");
    let (status, v) = doctor_as(s, "?org=beta", Some(&bob)).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["user"], "bob@beta.com");
    assert_eq!(v["advice"]["learning"], false, "beta's own settings: {v}");
    let (status, v) = doctor_as(s, "?org=acme", None).await;
    assert_eq!(status, 401, "{v}");

    // An ingest key learns who it is and what it may do there, nothing of what the memory runs or holds.
    let feed = format!("msk_{}feed", uuid::Uuid::new_v4().simple());
    admin(
        s,
        json!({"op": "create_key", "org": "acme", "name": "feed", "role": "ingest", "key": feed}),
    )
    .await;
    let (status, v) = doctor_as(s, "", Some(&feed)).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["may"], json!({"read": false, "write": true}), "{v}");
    for hidden in ["advice", "extraction", "compile"] {
        assert!(
            v.get(hidden).is_none(),
            "{hidden} shown to an ingest key: {v}"
        );
    }
}
