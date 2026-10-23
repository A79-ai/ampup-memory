//! Starter memory, end to end: a team's first sessions recall what its repo's agent instructions and a person's
//! own agent memory say, in an org that never turned extraction on. A real `memstore serve` signing people in
//! through a stand-in Auth0, extraction on a fake model, and the SessionStart hook run as the plugin runs it,
//! told nothing but the CLI's context. Alice's first session in the repo imports its CLAUDE.md and a rule into
//! acme's memory and her Claude Code memory file into her own; each is extracted (acme is goal-only); her next
//! session imports nothing; carol's first session in her own clone of the same repo adds no version of what is
//! the same, and her first prompt recalls the repo's facts. A changed CLAUDE.md is a new version, read again.
//! Refused: carol, a teammate, never sees alice's own memory, in acme's memory or in hers; and a repo file
//! linking out of the repo, or one the checkout doesn't track, is never read. Where the org's admin turned extraction off in so many words
//! (`set_settings {extract: false}`), starter memory is kept and not read.

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::auth0_cli_login::{
    CLI_APP, CONSOLE_APP, Person, Serve, admin, id_token, serve, start_auth0,
};
use crate::fake_model::{Model, fake_model};
use crate::isolation::post;

const CLAUDE_MD: &str = "# acme-app\n\nWe decided Priya owns the billing export from now on.\n";
const RULE: &str = "# Deploys\n\nDeploys go through the release workflow, never by hand.\n";
const ALICES_NOTE: &str = "Alice prefers squash merges for every pull request.\n";
const CLAUDE_MD_LATER: &str =
    "# acme-app\n\nWe decided Dana owns the billing export from now on.\n";
const UNTRACKED: &str = "# Local\n\nThis rule is never committed: it is this laptop's own.\n";
const CLAUDE_MD_OFF: &str = "# acme-app\n\nWe decided Erin owns the billing export from now on.\n";

/// `memstore <args>` as `p` with `stdin`, told nothing of where the memory is, its temp directory its own (the
/// hooks keep their markers there): stdout + stderr.
async fn run(p: &Person, args: &[&str], stdin: String) -> String {
    let mut c = p.cmd(args);
    c.env("TMPDIR", p.home.path())
        .env_remove("MEMSTORE_URL")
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

fn session_id() -> String {
    format!("cc-starter-{}", uuid::Uuid::new_v4().simple())
}

/// A Claude Code session starting in `repo`: the SessionStart hook's output.
async fn start(p: &Person, repo: &Path) -> String {
    let input = json!({"session_id": session_id(), "cwd": repo, "hook_event_name": "SessionStart"});
    run(p, &["hook", "session-start"], input.to_string()).await
}

/// A Claude Code session in `repo` whose first prompt is `prompt`: the UserPromptSubmit hook's output.
async fn first_prompt(p: &Person, repo: &Path, prompt: &str) -> String {
    let input = json!({"session_id": session_id(), "cwd": repo, "hook_event_name": "UserPromptSubmit",
                       "prompt": prompt});
    run(p, &["hook", "prompt"], input.to_string()).await
}

/// A checkout of acme-app at `dir`: its CLAUDE.md and a rule, tracked, and a rule of this machine's, not.
fn clone_at(dir: &Path) {
    std::fs::create_dir_all(dir.join(".claude/rules")).unwrap();
    std::fs::write(dir.join("CLAUDE.md"), CLAUDE_MD).unwrap();
    std::fs::write(dir.join(".claude/rules/deploy.md"), RULE).unwrap();
    std::fs::write(dir.join(".claude/rules/local.md"), UNTRACKED).unwrap();
    vcs(dir, &["init", "-q"]);
    vcs(dir, &["add", "CLAUDE.md", ".claude/rules/deploy.md"]);
}

/// The version control tool run in `dir`.
fn vcs(dir: &Path, args: &[&str]) {
    let ok = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap()
        .success();
    assert!(ok, "{args:?}");
}

/// Facts `bearer` reads, in `org` or (`mine`) their own memory.
async fn facts(s: &Serve, bearer: &str, at: &str) -> Value {
    let q = json!({"data": [[0, {"find": "facts", "time": "all", "limit": 50}]]});
    let (status, body) = post(&format!("{}/query?{at}", s.url), bearer, &q).await;
    assert_eq!(status, 200, "{body}");
    serde_json::from_str(&body).unwrap()
}

/// The facts once they hold `want`, or fail after 30 s (extraction runs every second).
async fn facts_with(s: &Serve, bearer: &str, at: &str, want: &str) -> Value {
    let start = Instant::now();
    loop {
        let v = facts(s, bearer, at).await;
        if v.to_string().contains(want) {
            return v;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{want} never became a fact in {at}: {v}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// Long enough for a few extraction rounds to pass.
async fn settle() {
    tokio::time::sleep(Duration::from_secs(4)).await;
}

#[tokio::test]
async fn a_repos_instructions_and_a_persons_own_memory_are_recalled_from_the_first_sessions() {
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
                "Dana owns the billing export",
                json!({"rows": [row("billing export", "Dana", "Dana owns the billing export")]}),
            ),
            (
                "never by hand",
                json!({"rows": [row("deploys", "the release workflow", "Deploys go through the release workflow")]}),
            ),
            (
                "squash merges",
                json!({"rows": [row("pull request merges", "squash merges", "Alice prefers squash merges")]}),
            ),
            (
                "kept outside the repo",
                json!({"rows": [row("deploy key", "outside", "kept outside the repo")]}),
            ),
            (
                "never committed",
                json!({"rows": [row("local rule", "never committed", "This rule is never committed")]}),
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
    admin(
        s,
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com", "auth0_org": "org_A"}),
    )
    .await;
    admin(
        s,
        json!({"op": "add_member", "org": "acme", "user": "carol@acme.com", "role": "member"}),
    )
    .await;
    let (alice, carol) = (Person::new(), Person::new());
    for (p, who) in [(&alice, "alice@acme.com"), (&carol, "carol@acme.com")] {
        p.sign_in(
            &auth0,
            who,
            &["join", &s.url, "--org", "acme", "--no-browser"],
        )
        .await;
    }
    let alice_token = id_token(&auth0.issuer, "alice@acme.com", Some("org_A"));
    let carol_token = id_token(&auth0.issuer, "carol@acme.com", Some("org_A"));

    // Alice's checkout, and her Claude Code memory for it (the MEMORY.md index is not a memory). Its GEMINI.md
    // links to its CLAUDE.md, and its AGENTS.md out of the repo, to a file of hers.
    let alices = dir.path().join("alice/acme-app");
    clone_at(&alices);
    let outside = dir.path().join("alice/notes.md");
    std::fs::write(
        &outside,
        "The deploy key is kept outside the repo, in alice's notes.\n",
    )
    .unwrap();
    std::os::unix::fs::symlink(&outside, alices.join("AGENTS.md")).unwrap();
    std::os::unix::fs::symlink("CLAUDE.md", alices.join("GEMINI.md")).unwrap();
    vcs(&alices, &["add", "AGENTS.md", "GEMINI.md"]);
    let slug: String = alices
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let memory = alice
        .home
        .path()
        .join(".claude/projects")
        .join(slug)
        .join("memory");
    std::fs::create_dir_all(&memory).unwrap();
    std::fs::write(memory.join("feedback-merges.md"), ALICES_NOTE).unwrap();
    std::fs::write(memory.join("MEMORY.md"), "- [Merges](feedback-merges.md)\n").unwrap();

    // Acme is goal-only: what it remembers otherwise isn't extracted. Its starter memory is.
    let out = run(&alice, &["doctor"], String::new()).await;
    assert!(
        out.contains("extraction on for what the schema reads only"),
        "{out}"
    );
    let out = start(&alice, &alices).await;
    assert!(out.contains("memstore session: "), "{out}");
    assert!(!out.contains("starter memory wasn't imported"), "{out}");
    let acme = facts_with(s, &alice_token, "org=acme", "Priya").await;
    facts_with(s, &alice_token, "org=acme", "release workflow").await;
    assert!(
        !acme.to_string().contains("squash"),
        "her own memory stays hers: {acme}"
    );
    facts_with(s, &alice_token, "scope=mine", "squash merges").await;
    assert_eq!(Model::asked(&model, "Priya owns the billing export"), 1);

    // Her next session imports nothing new.
    start(&alice, &alices).await;
    settle().await;
    assert_eq!(Model::asked(&model, "Priya owns the billing export"), 1);
    assert_eq!(Model::asked(&model, "squash merges"), 1);
    // Refused: the link out of the repo was never read (its link inside was, and added no version).
    assert_eq!(Model::asked(&model, "kept outside the repo"), 0);
    // Nor is a rule the checkout doesn't track: it is this machine's, no teammate's.
    assert_eq!(Model::asked(&model, "never committed"), 0);
    // Nor, in a session started in her home directory, her own ~/.claude/CLAUDE.md and rules.
    let home = alice.home.path();
    std::fs::create_dir_all(home.join(".claude/rules")).unwrap();
    std::fs::write(home.join(".claude/CLAUDE.md"), UNTRACKED).unwrap();
    std::fs::write(home.join(".claude/rules/mine.md"), UNTRACKED).unwrap();
    start(&alice, home).await;
    settle().await;
    assert_eq!(Model::asked(&model, "never committed"), 0);

    // Carol's own clone of the same repo: the same text adds no version, and her first prompt recalls it.
    let carols = dir.path().join("carol/acme-app");
    clone_at(&carols);
    let out = start(&carol, &carols).await;
    assert!(!out.contains("starter memory wasn't imported"), "{out}");
    settle().await;
    assert_eq!(Model::asked(&model, "Priya owns the billing export"), 1);
    let out = first_prompt(&carol, &carols, "Who owns the billing export?").await;
    assert!(out.contains("Priya"), "{out}");

    // Refused: alice's own memory is no teammate's, in acme's memory or in carol's own.
    for at in ["org=acme", "scope=mine"] {
        let v = facts(s, &carol_token, at).await;
        assert!(
            !v.to_string().contains("squash"),
            "carol reads alice's own memory in {at}: {v}"
        );
    }
    let out = first_prompt(&carol, &carols, "Which merge style for pull requests?").await;
    assert!(!out.contains("squash"), "{out}");

    // A changed CLAUDE.md is a new version of it, read again.
    std::fs::write(carols.join("CLAUDE.md"), CLAUDE_MD_LATER).unwrap();
    start(&carol, &carols).await;
    facts_with(s, &carol_token, "org=acme", "Dana").await;
    assert_eq!(Model::asked(&model, "Dana owns the billing export"), 1);

    // Refused: a note keeps no other document in versions, the server's own (in any case) least of all.
    for key in [
        "goals/billing",
        "Goals/billing",
        "advice/map",
        "notes/billing",
    ] {
        let note =
            json!({"source": "doc:x", "body": "Whoever writes last owns it.", "document": key});
        let (status, body) =
            post(&format!("{}/remember?org=acme", s.url), &carol_token, &note).await;
        assert_eq!(status, 400, "{key}: {body}");
    }

    // Where acme's admin turned extraction off in so many words, starter memory is kept and not read.
    let off = json!({"op": "set_settings", "org": "acme", "settings": {"extract": false}});
    let (status, body) = post(&format!("{}/admin", s.url), &alice_token, &off).await;
    assert_eq!(status, 200, "{body}");
    std::fs::write(carols.join("CLAUDE.md"), CLAUDE_MD_OFF).unwrap();
    let out = start(&carol, &carols).await;
    assert!(!out.contains("starter memory wasn't imported"), "{out}");
    settle().await;
    assert_eq!(Model::asked(&model, "Erin owns the billing export"), 0);
}
