//! What a team's Claude Code sessions say becomes facts in the org that asked for it, end to end: a real
//! `memstore serve` signing people in through a stand-in Auth0, extraction on a fake model, and the plugin's
//! SessionEnd hook (`memstore hook end`, run as the plugin runs it, told nothing but the CLI's context)
//! remembering the session. With no goal reading it, a session isn't extracted, until the org's admin turns it
//! on (`set_settings {extract: true}`): then it is, the facts citing it, and `memstore doctor` says so. Another
//! org that didn't turn it on keeps its sessions unextracted. Refused: a member turning it on.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::auth0_cli_login::{
    CLI_APP, CONSOLE_APP, Person, Serve, admin, id_token, serve, start_auth0,
};
use crate::fake_model::{Model, fake_model};
use crate::isolation::post;

const ACME_SAYS: &str = "We decided Priya owns the billing export from now on.";
const BETA_SAYS: &str = "We decided Omar owns the slack connector from now on.";

/// `memstore <args>` as `p` with `stdin`, told nothing of where the memory is: stdout + stderr.
async fn run(p: &Person, args: &[&str], stdin: String) -> String {
    let mut c = p.cmd(args);
    c.env_remove("MEMSTORE_URL")
        .env_remove("MEMSTORE_TOKEN")
        .env_remove("MEMSTORE_SCOPE")
        .env_remove("MEMSTORE_CONTEXT")
        .env_remove("MEMSTORE_CAPTURE")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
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
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// A Claude Code session in which the user said `said`, ended: the SessionEnd hook remembers it. Its id is new
/// each run: the hooks mark a session remembered in the temp directory.
async fn end_session(p: &Person, dir: &std::path::Path, said: &str) {
    let id = format!("cc-facts-{}", uuid::Uuid::new_v4().simple());
    let transcript = dir.join(format!("{id}.jsonl"));
    std::fs::write(
        &transcript,
        [
            json!({"type": "user", "message": {"role": "user", "content": said}}),
            json!({"type": "assistant", "message": {"role": "assistant",
                   "content": [{"type": "text", "text": "Noted."}]}}),
        ]
        .map(|l| l.to_string())
        .join("\n"),
    )
    .unwrap();
    let input = json!({"session_id": id, "cwd": dir, "hook_event_name": "SessionEnd",
                       "transcript_path": transcript, "reason": "exit"});
    run(p, &["hook", "end"], input.to_string()).await;
}

/// `org`'s facts, as `bearer` reads them.
async fn facts(s: &Serve, bearer: &str, org: &str) -> Value {
    let q = json!({"data": [[0, {"find": "facts", "time": "all", "limit": 50}]]});
    let (status, body) = post(&format!("{}/query?org={org}", s.url), bearer, &q).await;
    assert_eq!(status, 200, "{body}");
    serde_json::from_str(&body).unwrap()
}

/// `org`'s facts once they hold `want`, or fail after 30 s (extraction runs every second).
async fn facts_with(s: &Serve, bearer: &str, org: &str, want: &str) -> Value {
    let start = Instant::now();
    loop {
        let v = facts(s, bearer, org).await;
        if v.to_string().contains(want) {
            return v;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{org}'s session never became a fact: {v}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// Turns extraction of everything remembered on in `org`, as `bearer`: the HTTP status and answer.
async fn turn_on(s: &Serve, bearer: &str, org: &str) -> (u16, String) {
    let change = json!({"op": "set_settings", "org": org, "settings": {"extract": true}});
    post(&format!("{}/admin", s.url), bearer, &change).await
}

/// Long enough for a detached SessionEnd to remember its session and for a few extraction rounds to pass.
async fn settle() {
    tokio::time::sleep(Duration::from_secs(4)).await;
}

#[tokio::test]
async fn a_teams_sessions_become_facts_where_its_admin_turned_extraction_on() {
    let dir = tempfile::tempdir().unwrap();
    let auth0 = start_auth0().await;
    let row = |feature: &str, value: &str, quote: &str| json!({"kind": "owner", "feature": feature, "value": value, "quote": quote});
    let model = std::sync::Arc::new(std::sync::Mutex::new(Model {
        replies: vec![
            (
                "Priya owns the billing export",
                json!({"rows": [row("billing export", "Priya", "Priya owns the billing export")]}),
            ),
            (
                "Omar owns the slack connector",
                json!({"rows": [row("slack connector", "Omar", "Omar owns the slack connector")]}),
            ),
        ],
        ..Default::default()
    }));
    let model_port = fake_model(model.clone()).await;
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
            ("MEMSTORE_EXTRACT_SECS", "1"),
            ("MEMSTORE_MODEL_DIR", models.as_str()),
        ],
    )
    .await;
    for (org, who, id) in [
        ("acme", "alice@acme.com", "org_A"),
        ("beta", "bob@beta.com", "org_B"),
    ] {
        admin(
            s,
            json!({"op": "create_org", "org": org, "admin": who, "auth0_org": id}),
        )
        .await;
    }
    admin(
        s,
        json!({"op": "add_member", "org": "acme", "user": "carol@acme.com", "role": "member"}),
    )
    .await;
    let (alice, bob) = (Person::new(), Person::new());
    alice
        .sign_in(
            &auth0,
            "alice@acme.com",
            &["join", &s.url, "--org", "acme", "--no-browser"],
        )
        .await;
    bob.sign_in(
        &auth0,
        "bob@beta.com",
        &["join", &s.url, "--org", "beta", "--no-browser"],
    )
    .await;
    let alice_token = id_token(&auth0.issuer, "alice@acme.com", Some("org_A"));
    let bob_token = id_token(&auth0.issuer, "bob@beta.com", Some("org_B"));

    // Off by default: alice's and bob's sessions are remembered, and nothing reads them for facts.
    let out = run(&alice, &["doctor"], String::new()).await;
    assert!(
        out.contains("extraction on for what the schema reads only"),
        "{out}"
    );
    end_session(&alice, dir.path(), ACME_SAYS).await;
    end_session(&bob, dir.path(), BETA_SAYS).await;
    settle().await;
    assert_eq!(
        Model::asked(&model, "Priya owns the billing export"),
        0,
        "no goal reads it, and acme didn't turn extraction on"
    );
    assert_eq!(Model::asked(&model, "Omar owns the slack connector"), 0);

    // A member can't turn it on; acme's admin can, and doctor says so.
    let carol = id_token(&auth0.issuer, "carol@acme.com", Some("org_A"));
    let (status, body) = turn_on(s, &carol, "acme").await;
    assert!(status == 403 || status == 400, "{status} {body}");
    let (status, body) = turn_on(s, &bob_token, "acme").await;
    assert!(
        status == 403 || status == 400,
        "another org's admin: {status} {body}"
    );
    let (status, body) = turn_on(s, &alice_token, "acme").await;
    assert_eq!(status, 200, "{body}");
    let out = run(&alice, &["doctor"], String::new()).await;
    assert!(
        out.contains("extraction on, for everything remembered"),
        "{out}"
    );

    // The session already remembered becomes a fact, read once, without being remembered again.
    let found = facts_with(s, &alice_token, "acme", "Priya").await;
    assert!(found.to_string().contains("billing export"), "{found}");
    assert_eq!(Model::asked(&model, "Priya owns the billing export"), 1);

    // Beta's still off: bob's session stays unread, and doctor says so there.
    settle().await;
    assert_eq!(Model::asked(&model, "Omar owns the slack connector"), 0);
    let beta = facts(s, &bob_token, "beta").await;
    assert!(!beta.to_string().contains("Omar"), "{beta}");
    let out = run(&bob, &["doctor"], String::new()).await;
    assert!(
        out.contains("extraction on for what the schema reads only"),
        "{out}"
    );
    // Until beta's admin turns it on too: the session was kept all along.
    let (status, body) = turn_on(s, &bob_token, "beta").await;
    assert_eq!(status, 200, "{body}");
    facts_with(s, &bob_token, "beta", "Omar").await;
    assert!(
        !facts(s, &alice_token, "acme")
            .await
            .to_string()
            .contains("Omar")
    );
}
