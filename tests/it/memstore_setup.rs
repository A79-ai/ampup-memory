//! `memstore setup <server> --org <org>`, end to end on a teammate's machine: a real `memstore serve` signing
//! people in through a stand-in Auth0, and a home directory where Claude Code, Codex and Cursor are set up (their
//! config directories exist) and Gemini and Copilot aren't. A dry run changes nothing and signs no one in. Setup
//! signs in, declares the Claude Code plugin in `~/.claude/settings.json` (keeping the user's own settings), and
//! installs the hooks and a `memstore mcp` server in Codex and Cursor with no URL or token in any file. What it
//! installed works as installed: Codex's SessionStart hook command opens a session as the person, and its MCP
//! command lists the tools signed in. Run again, it signs in no one and changes nothing. Refused: the same agent
//! configs on a machine with no sign-in get a 401, so the files carry no credential.

use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};

use crate::auth0_cli_login::{CLI_APP, CONSOLE_APP, Person, Serve, admin, serve, start_auth0};

/// A command run with `p`'s home and config directory, `stdin` on its stdin: (succeeded, stdout + stderr).
async fn sh(p: &Person, command: &str, stdin: String) -> (bool, String) {
    sh_at(p, command, stdin, None).await
}

/// `sh`, with `MEMSTORE_URL` set to `url` when given (a machine pointed at a server it never signed in to).
async fn sh_at(p: &Person, command: &str, stdin: String, url: Option<&str>) -> (bool, String) {
    let mut c = std::process::Command::new("sh");
    c.args(["-c", command])
        .env("HOME", p.home.path())
        .env("MEMSTORE_CONFIG_DIR", p.home.path())
        .env("TMPDIR", p.home.path())
        .env_remove("MEMSTORE_URL")
        .env_remove("MEMSTORE_TOKEN")
        .env_remove("MEMSTORE_SCOPE")
        .env_remove("MEMSTORE_CONTEXT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(url) = url {
        c.env("MEMSTORE_URL", url);
    }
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

/// `memstore <args>` as `p`, failing after 30 s (a setup that tried to sign in again would wait for a browser).
async fn memstore(p: &Person, args: &[&str]) -> (bool, String) {
    tokio::time::timeout(Duration::from_secs(30), p.run(args))
        .await
        .unwrap_or_else(|_| panic!("memstore {args:?} hung"))
}

fn read(p: &Person, rel: &str) -> String {
    std::fs::read_to_string(p.home.path().join(rel)).unwrap_or_default()
}

/// Every file under `p`'s home that a coding agent reads, with its contents.
fn agent_files(p: &Person) -> Vec<(String, String)> {
    let mut out = vec![];
    for dir in [".claude", ".codex", ".cursor", ".gemini", ".copilot"] {
        let mut stack = vec![p.home.path().join(dir)];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                let path = e.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    let text = std::fs::read_to_string(&path).unwrap_or_default();
                    out.push((path.display().to_string(), text));
                }
            }
        }
    }
    out.sort();
    out
}

/// An MCP session over the command `command` (as the agent starts it): initialize, then tools/list.
fn mcp_session() -> String {
    [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    ]
    .map(|m| m.to_string())
    .join("\n")
        + "\n"
}

#[tokio::test]
async fn setup_signs_in_and_installs_memstore_in_every_agent_found_with_no_secret_in_any_file() {
    let dir = tempfile::tempdir().unwrap();
    let auth0 = start_auth0().await;
    let ids = format!("{CONSOLE_APP},{CLI_APP}");
    let callback = crate::claude_code_plugin::free_port().to_string();
    let s: &Serve = &serve(
        dir.path(),
        &[
            ("MEMSTORE_AUTH0_ISSUER", auth0.issuer.as_str()),
            ("MEMSTORE_AUTH0_CLIENT_IDS", ids.as_str()),
            ("MEMSTORE_AUTH0_CLI_CLIENT_ID", CLI_APP),
            ("MEMSTORE_AUTH0_CLI_CALLBACK_PORT", callback.as_str()),
        ],
    )
    .await;
    admin(
        s,
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com", "auth0_org": "org_A"}),
    )
    .await;

    // Alice's machine: Claude Code (with settings of her own), Codex and Cursor.
    let alice = Person::new();
    let home = alice.home.path();
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::write(
        home.join(".claude/settings.json"),
        json!({"theme": "dark", "enabledPlugins": {"other@market": true}}).to_string(),
    )
    .unwrap();
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    std::fs::create_dir_all(home.join(".cursor")).unwrap();
    let before = agent_files(&alice);

    // A dry run says what it would do, and does none of it.
    let (ok, out) = memstore(&alice, &["setup", &s.url, "--org", "acme", "--dry-run"]).await;
    assert!(ok, "{out}");
    assert!(
        out.contains(&format!("would sign in to {}", s.url)),
        "{out}"
    );
    for agent in [
        ".claude/settings.json",
        ".codex/hooks.json",
        ".cursor/mcp.json",
    ] {
        assert!(
            out.contains(&format!("would change {}", home.join(agent).display())),
            "{agent}: {out}"
        );
    }
    assert!(!out.contains("gemini") && !out.contains("copilot"), "{out}");
    assert_eq!(agent_files(&alice), before, "a dry run writes nothing");
    assert!(
        !home.join("credentials.json").exists(),
        "and signs no one in"
    );

    // Setup: signs in, sets up the three agents found, and checks it all.
    let (out, _) = alice
        .sign_in(
            &auth0,
            "alice@acme.com",
            &["setup", &s.url, "--org", "acme", "--no-browser"],
        )
        .await;
    assert!(out.contains(&format!("memstore at {}: up", s.url)), "{out}");
    assert!(out.contains("org acme"), "{out}");

    // Claude Code: the plugin declared, her own settings kept.
    let claude: Value = serde_json::from_str(&read(&alice, ".claude/settings.json")).unwrap();
    assert_eq!(claude["theme"], "dark");
    assert_eq!(claude["enabledPlugins"]["other@market"], true);
    assert_eq!(claude["enabledPlugins"]["memstore@memstore"], true);
    assert_eq!(
        claude["extraKnownMarketplaces"]["memstore"]["source"],
        json!({"source": "github", "repo": "A79-ai/ampup-memory"})
    );

    // Codex and Cursor: hooks and a `memstore mcp` server, no URL or token anywhere; Gemini and Copilot untouched.
    let bin = env!("CARGO_BIN_EXE_memstore");
    let codex = read(&alice, ".codex/config.toml");
    let cfg: toml_edit::DocumentMut = codex.parse().unwrap();
    let entry = &cfg["mcp_servers"]["memstore"];
    assert_eq!(entry["command"].as_str(), Some(bin), "{codex}");
    let args: Vec<&str> = entry["args"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    assert_eq!(args, ["mcp"], "{codex}");
    let cursor: Value = serde_json::from_str(&read(&alice, ".cursor/mcp.json")).unwrap();
    assert_eq!(
        cursor["mcpServers"]["memstore"],
        json!({"command": bin, "args": ["mcp"]})
    );
    let token = alice.token().await;
    for (path, text) in agent_files(&alice) {
        for secret in [
            token.as_str(),
            "MEMSTORE_URL",
            "MEMSTORE_TOKEN",
            s.url.as_str(),
        ] {
            assert!(!text.contains(secret), "{path} holds {secret}: {text}");
        }
    }
    assert!(!home.join(".gemini").exists() && !home.join(".copilot").exists());

    // What it installed works as installed: Codex's SessionStart hook opens a session as alice.
    let hooks: Value = serde_json::from_str(&read(&alice, ".codex/hooks.json")).unwrap();
    let start = hooks.to_string();
    let command = hooks["hooks"]["SessionStart"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap_or_else(|| panic!("no SessionStart hook: {start}"))
        .to_string();
    let input =
        json!({"session_id": "codex-setup-1", "cwd": home, "hook_event_name": "SessionStart"});
    let (ok, out) = sh(&alice, &command, input.to_string()).await;
    assert!(ok && out.contains("memstore session: "), "{command}: {out}");

    // And the MCP server it registered lists the tools, signed in as alice.
    let mcp = format!("{bin} mcp");
    let (ok, out) = sh(&alice, &mcp, mcp_session()).await;
    assert!(ok && out.contains("\"start_session\""), "{out}");

    // Run again: no sign-in, nothing changed.
    let after = agent_files(&alice);
    let (ok, out) = memstore(&alice, &["setup", &s.url, "--org", "acme", "--no-browser"]).await;
    assert!(ok, "{out}");
    assert!(
        out.contains(&format!("Signed in to {} already", s.url)),
        "{out}"
    );
    for agent in ["claude-code", "codex", "cursor"] {
        assert!(
            out.contains(&format!("{agent}: already set up")),
            "{agent}: {out}"
        );
    }
    assert_eq!(agent_files(&alice), after);

    // Refused: the same MCP command on a machine pointed at the server but never signed in carries no credential.
    let bare = Person::new();
    let (_, out) = sh_at(&bare, &mcp, mcp_session(), Some(&s.url)).await;
    assert!(out.contains("401"), "{out}");
    assert!(!out.contains("\"start_session\""), "{out}");
}
