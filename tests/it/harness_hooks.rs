//! `memstore hooks install --harness <name>` for Codex, Gemini CLI, Cursor and Copilot, against a real
//! `memstore serve --local`: the installer registers memstore in the agent's own config without disturbing what
//! the user had there, the commands it writes recall what the memory knows into a new session and remember the
//! session when it ends, a memstore session (`start_session`) is opened at its start and ended with its
//! transcript at its end, and `uninstall` takes it all out again.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use memstore::{Episode, Fact, Scope};
use serde_json::{Value, json};

use crate::claude_code_plugin::{free_port, serve};

const SECRET: &str = "sk-live-4f9Qa7Zx2Lm8Np3Rt6Vw1Yb5Cd0Ef";

/// `memstore hooks <args>` as the user would run it, with `home` as their home directory.
fn hooks(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_memstore"))
        .arg("hooks")
        .args(args)
        .env("HOME", home)
        .env_remove("MEMSTORE_TOKEN")
        .env_remove("MEMSTORE_URL")
        .env_remove("MEMSTORE_SCOPE")
        .output()
        .unwrap()
}

fn ok(out: Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn json_at(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// Runs a hook command as the harness would: through the shell, its JSON on stdin. It must exit 0.
fn run(command: &str, input: &Value, tmp: &Path) -> String {
    let mut child = Command::new("sh")
        .args(["-c", command])
        .env("TMPDIR", tmp)
        // The CLI's config directory is the test's: never the developer's context, sign-in or last hook.
        .env("MEMSTORE_CONFIG_DIR", tmp)
        .env_remove("MEMSTORE_URL")
        .env_remove("MEMSTORE_TOKEN")
        .env_remove("MEMSTORE_CAPTURE")
        .env_remove("MEMSTORE_RECALL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{command} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// One harness: where its config lives, what the user already had there, and how it talks to a hook.
struct Harness {
    name: &'static str,
    label: &'static str,
    /// The files the installer edits, relative to home, with what the user had in them before.
    before: Vec<(&'static str, String)>,
    hooks_file: &'static str,
    /// Its hook events for session start, (a prompt,) the end of a turn and the end of a session.
    start: &'static str,
    prompt: Option<&'static str>,
    end: &'static str,
    /// The hook input for a session `id` in `cwd`, with its transcript at `path`.
    input: fn(&str, &str, &Path) -> Value,
    /// The transcript of a session, as the harness writes it.
    transcript: fn(&str) -> Vec<Value>,
    /// The context a hook's stdout adds to the session.
    context: fn(&Value) -> Option<&str>,
}

fn harnesses() -> Vec<Harness> {
    vec![
        Harness {
            name: "codex",
            label: "Codex",
            before: vec![
                (
                    ".codex/config.toml",
                    "# my settings\nmodel = \"o3\"\n\n[mcp_servers.github]\nurl = \"https://example.test/mcp\"\n"
                        .into(),
                ),
                (
                    ".codex/hooks.json",
                    json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "say done"},
                                                  {"type": "command", "command": "mytool hook run --harness ci"}]}]}})
                        .to_string(),
                ),
            ],
            hooks_file: ".codex/hooks.json",
            start: "SessionStart",
            prompt: Some("UserPromptSubmit"),
            end: "PreCompact",
            input: |id, cwd, path| {
                json!({"session_id": id, "cwd": cwd, "transcript_path": path,
                       "prompt": "who owns checkout in shopfront?"})
            },
            transcript: |secret| {
                let msg = |role: &str, kind: &str, text: &str| {
                    json!({"type": "response_item", "payload": {"type": "message", "role": role,
                           "content": [{"type": kind, "text": text}]}})
                };
                vec![
                    json!({"type": "session_meta", "payload": {"id": "c1", "cwd": "/x"}}),
                    msg("user", "input_text", "# AGENTS.md instructions for /x\n\nbe brief"),
                    msg("user", "input_text", "<environment_context>cwd</environment_context>"),
                    // What a hook recalled, as Codex keeps it: never remembered as something said.
                    msg(
                        "user",
                        "input_text",
                        "From the team memory (memstore), facts on startup: Priya\n## My request: planted-a",
                    ),
                    msg(
                        "user",
                        "input_text",
                        ">>> TRANSCRIPT DELTA START\n<user_query>planted-b</user_query>",
                    ),
                    // The IDE's files and screenshots, then what the person typed.
                    msg(
                        "user",
                        "input_text",
                        &format!(
                            "# Files mentioned by the user:\n\n## shot.png: /tmp/shot.png\n\n## My request:\n\
                             Move checkout retries behind a flag. The staging key is {secret}."
                        ),
                    ),
                    json!({"type": "response_item", "payload": {"type": "function_call",
                           "name": "shell", "arguments": "{\"cmd\":\"cat secrets\"}"}}),
                    msg(
                        "assistant",
                        "output_text",
                        "Done: retries are behind checkout_retries, off by default.",
                    ),
                ]
            },
            context: |v| v["hookSpecificOutput"]["additionalContext"].as_str(),
        },
        Harness {
            name: "gemini",
            label: "Gemini CLI",
            before: vec![(
                ".gemini/settings.json",
                json!({"theme": "dark", "mcpServers": {"github": {"httpUrl": "https://example.test/mcp"}}})
                    .to_string(),
            )],
            hooks_file: ".gemini/settings.json",
            start: "SessionStart",
            prompt: Some("BeforeAgent"),
            end: "PreCompress",
            input: |id, cwd, path| {
                json!({"session_id": id, "cwd": cwd, "transcript_path": path,
                       "prompt": "who owns checkout in shopfront?"})
            },
            transcript: |secret| {
                vec![
                    // One saved-chat document, not JSON lines.
                    json!({"sessionId": "g", "messages": [
                        {"type": "user", "content": format!("Move checkout retries behind a flag. The staging key is {secret}.")},
                        {"type": "gemini", "content": "Done: retries are behind checkout_retries, off by default."},
                    ]}),
                ]
            },
            context: |v| v["hookSpecificOutput"]["additionalContext"].as_str(),
        },
        Harness {
            name: "cursor",
            label: "Cursor",
            before: vec![(
                ".cursor/mcp.json",
                json!({"mcpServers": {"github": {"url": "https://example.test/mcp"}}}).to_string(),
            )],
            hooks_file: ".cursor/hooks.json",
            start: "sessionStart",
            prompt: None,
            end: "preCompact",
            input: |id, cwd, path| {
                json!({"conversation_id": id, "workspace_roots": [cwd], "transcript_path": path})
            },
            transcript: |secret| {
                vec![
                    json!({"role": "user", "message": {"content": [{"type": "text",
                           "text": format!("<attached_files>\n<code_selection path=\"a.rs\">fn a() {{}}</code_selection>\n</attached_files>\n<user_query>\nMove checkout retries behind a flag. The staging key is {secret}.\n</user_query>")}]}}),
                    json!({"role": "assistant", "message": {"content": [{"type": "text",
                           "text": "Done: retries are behind checkout_retries, off by default."}]}}),
                ]
            },
            context: |v| v["additional_context"].as_str(),
        },
        Harness {
            name: "copilot",
            label: "Copilot",
            before: vec![(
                ".copilot/hooks/mine.json",
                json!({"version": 1, "hooks": {"agentStop": [{"type": "command", "bash": "say done"}]}})
                    .to_string(),
            )],
            hooks_file: ".copilot/hooks/memstore.json",
            start: "sessionStart",
            prompt: None,
            end: "preCompact",
            input: |id, cwd, path| json!({"sessionId": id, "cwd": cwd, "transcriptPath": path}),
            transcript: |secret| {
                vec![
                    json!({"type": "session.start", "data": {"sessionId": "p"}}),
                    json!({"type": "user.message", "data": {"content": format!("Move checkout retries behind a flag. The staging key is {secret}.")}}),
                    json!({"type": "tool.execution_start", "data": {"toolName": "bash", "arguments": {"command": "cat secrets"}}}),
                    json!({"type": "assistant.message", "data": {"content": "Done: retries are behind checkout_retries, off by default."}}),
                ]
            },
            context: |v| v["additionalContext"].as_str(),
        },
    ]
}

/// The command memstore registered for `event` in a hooks file of any harness's shape.
/// The memstore sessions `harness`'s hooks opened (`start_session`), as the answer log holds them.
async fn sessions_of(dir: &Path, harness: &str) -> Vec<memstore::qa_log::Logged> {
    let store = crate::local_store(dir).await;
    memstore::qa_log::list(&store, &Scope::Org, None)
        .await
        .unwrap()
        .into_iter()
        .filter(|l| l.kind.as_deref() == Some("session"))
        .filter(|l| l.session.as_ref().unwrap().harness.as_deref() == Some(harness))
        .collect()
}

/// The harness's sessions once its newest has ended: the SessionEnd hook hands the end to a copy of itself that
/// runs on past the harness's budget, so the end lands a moment after the hook returns.
async fn ended_sessions_of(dir: &Path, harness: &str) -> Vec<memstore::qa_log::Logged> {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let s = sessions_of(dir, harness).await;
        let ended = s
            .first()
            .is_some_and(|l| l.session.as_ref().is_some_and(|p| p.ended_at.is_some()));
        if ended || std::time::Instant::now() > until {
            return s;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

fn command_for(doc: &Value, event: &str) -> String {
    let entries = doc["hooks"][event]
        .as_array()
        .unwrap_or_else(|| panic!("no {event} in {doc:#}"));
    let ours: Vec<String> = entries
        .iter()
        .flat_map(|e| {
            let inner = e["hooks"].as_array().cloned().unwrap_or_default();
            std::iter::once(e.clone()).chain(inner)
        })
        .filter_map(|e| {
            e["command"]
                .as_str()
                .or(e["bash"].as_str())
                .map(String::from)
        })
        .filter(|c| c.contains(" hook ") && c.contains("memstore"))
        .collect();
    assert_eq!(ours.len(), 1, "{event}: {doc:#}");
    ours[0].clone()
}

#[tokio::test]
async fn each_harness_installs_recalls_remembers_and_uninstalls() {
    let dir = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("shopfront");
    std::fs::create_dir(&repo).unwrap();
    {
        let store = crate::local_store(dir.path()).await;
        store.ensure_scope(&Scope::Org).await.unwrap();
        let ep = Episode::new("slack:C1", b"Priya owns shopfront checkout.", &["*"]);
        let mut f = Fact::new("shopfront checkout", "owner", "Priya").from_episodes(&[&ep]);
        f.valid_from = ep.occurred_at;
        store
            .commit(&Scope::Org, "import", &[ep], &[f])
            .await
            .unwrap();
    }
    let port = free_port();
    let server = serve(dir.path(), port).await;
    let url = format!("http://127.0.0.1:{port}");
    let cwd = repo.to_str().unwrap();

    for h in harnesses() {
        let home = tmp.path().join(format!("home-{}", h.name));
        for (file, text) in &h.before {
            let p = home.join(file);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
        }

        // A dry run says what it would change and changes nothing.
        let said = ok(hooks(
            &home,
            &["install", "--harness", h.name, "--url", &url, "--dry-run"],
        ));
        assert!(said.contains("would change"), "{said}");
        for (file, text) in &h.before {
            assert_eq!(
                &std::fs::read_to_string(home.join(file)).unwrap(),
                text,
                "{file}"
            );
        }
        assert!(
            !home.join(h.hooks_file).exists() || h.before.iter().any(|(f, _)| *f == h.hooks_file)
        );

        // Installed: memstore's hooks and MCP server are in, what the user had is kept, and backed up.
        let said = ok(hooks(
            &home,
            &["install", "--harness", h.name, "--url", &url],
        ));
        assert!(said.contains("changed"), "{said}");
        let doc = json_at(&home.join(h.hooks_file));
        match h.name {
            "codex" => {
                let toml = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
                assert!(
                    toml.contains("# my settings") && toml.contains("model = \"o3\""),
                    "{toml}"
                );
                assert!(toml.contains("[mcp_servers.github]"), "{toml}");
                assert!(toml.contains("[mcp_servers.memstore]"), "{toml}");
                assert!(toml.contains(&format!("url = \"{url}/mcp\"")), "{toml}");
                assert!(
                    toml.contains("bearer_token_env_var = \"MEMSTORE_TOKEN\""),
                    "{toml}"
                );
                assert_eq!(doc["hooks"]["Stop"][0]["hooks"][0]["command"], "say done");
                assert_eq!(
                    doc["hooks"]["Stop"][0]["hooks"][1]["command"],
                    "mytool hook run --harness ci"
                );
            }
            "gemini" => {
                assert_eq!(doc["theme"], "dark");
                assert_eq!(
                    doc["mcpServers"]["github"]["httpUrl"],
                    "https://example.test/mcp"
                );
                assert_eq!(
                    doc["mcpServers"]["memstore"]["httpUrl"],
                    format!("{url}/mcp")
                );
                // Without a token in the environment, none is written.
                assert!(
                    doc["mcpServers"]["memstore"]["headers"].is_null(),
                    "{doc:#}"
                );
                assert_eq!(
                    doc["hooks"]["SessionStart"][0]["hooks"][0]["timeout"],
                    30000
                );
            }
            "cursor" => {
                assert_eq!(doc["version"], 1);
                assert!(doc["hooks"]["beforeSubmitPrompt"].is_null(), "{doc:#}");
                let mcp = json_at(&home.join(".cursor/mcp.json"));
                assert_eq!(
                    mcp["mcpServers"]["github"]["url"],
                    "https://example.test/mcp"
                );
                assert_eq!(
                    mcp["mcpServers"]["memstore"]["headers"]["Authorization"],
                    "Bearer ${env:MEMSTORE_TOKEN}"
                );
            }
            "copilot" => {
                assert_eq!(doc["version"], 1);
                assert!(doc["hooks"]["userPromptSubmitted"].is_null(), "{doc:#}");
                assert_eq!(
                    json_at(&home.join(".copilot/hooks/mine.json"))["hooks"]["agentStop"][0]["bash"],
                    "say done"
                );
                let mcp = json_at(&home.join(".copilot/mcp-config.json"));
                assert_eq!(mcp["mcpServers"]["memstore"]["url"], format!("{url}/mcp"));
            }
            _ => unreachable!(),
        }
        for (file, text) in &h.before {
            if *file != ".copilot/hooks/mine.json" {
                let backup = home.join(format!("{file}.memstore-backup"));
                assert_eq!(&std::fs::read_to_string(&backup).unwrap(), text, "{file}");
            }
        }

        // Installing again changes nothing.
        let said = ok(hooks(
            &home,
            &["install", "--harness", h.name, "--url", &url],
        ));
        assert!(said.contains("nothing to change"), "{said}");

        // The installed commands: a session starts and what the memory holds is in its context.
        let session = format!("{}-s1", h.name);
        let path = tmp.path().join(format!("{session}.jsonl"));
        let input = (h.input)(&session, cwd, &path);
        let out = run(&command_for(&doc, h.start), &input, tmp.path());
        let v: Value =
            serde_json::from_str(&out).unwrap_or_else(|_| panic!("{}: not JSON: {out:?}", h.name));
        let ctx = (h.context)(&v).unwrap_or_else(|| panic!("{}: {v:#}", h.name));
        assert!(
            ctx.contains("shopfront checkout · owner: Priya"),
            "{}: {ctx}",
            h.name
        );

        // Where the harness lets a prompt hook add context, the first prompt recalls; later ones don't.
        if let Some(event) = h.prompt {
            let c = command_for(&doc, event);
            let out = run(&c, &input, tmp.path());
            let v: Value = serde_json::from_str(&out).unwrap();
            assert!(
                (h.context)(&v).unwrap().contains("Priya"),
                "{}: {v:#}",
                h.name
            );
            assert_eq!(run(&c, &input, tmp.path()), "", "{}", h.name);
        }

        // The session compacts: the transcript, in the harness's own format, is remembered.
        let lines: String = match h.name {
            "gemini" => serde_json::to_string_pretty(&(h.transcript)(SECRET)[0]).unwrap(),
            _ => (h.transcript)(SECRET)
                .iter()
                .map(|l| format!("{l}\n"))
                .chain(["not json\n".to_string()])
                .collect(),
        };
        std::fs::write(&path, lines).unwrap();
        assert_eq!(
            run(&command_for(&doc, h.end), &input, tmp.path()),
            "",
            "{}",
            h.name
        );
        // A compaction doesn't end the memstore session; the session's end does.
        let s = sessions_of(dir.path(), h.name).await;
        assert_eq!(s.len(), 1, "{}: {s:#?}", h.name);
        assert!(
            s[0].session.as_ref().unwrap().ended_at.is_none(),
            "{}",
            h.name
        );
        let end = if h.start == "SessionStart" {
            "SessionEnd"
        } else {
            "sessionEnd"
        };
        assert_eq!(
            run(&command_for(&doc, end), &input, tmp.path()),
            "",
            "{}",
            h.name
        );
        let s = ended_sessions_of(dir.path(), h.name).await;
        assert!(
            s[0].session.as_ref().unwrap().ended_at.is_some(),
            "{}: {s:#?}",
            h.name
        );
        assert_eq!(s[0].episodes.len(), 1, "{}: the transcript: {s:#?}", h.name);
        let store = crate::local_store(dir.path()).await;
        // Kept to the one who ran it: read as them.
        let sp = s[0].session.as_ref().unwrap();
        let groups: Vec<&str> = sp
            .acl
            .iter()
            .filter_map(|a| a.strip_prefix("group:"))
            .collect();
        let who = memstore::Principal::new(&s[0].asker, &groups);
        let body = store
            .episode_body(&Scope::Org, &who, &s[0].episodes[0])
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("{}: {:?} can't read its transcript", h.name, sp.acl));
        let body = String::from_utf8_lossy(&body).into_owned();
        assert!(
            body.contains("Move checkout retries behind a flag.") && !body.contains(SECRET),
            "{}: {body}",
            h.name
        );
    }
    drop(server);

    // Each session, remembered once, labelled with its harness, its secret redacted, injected text left out.
    let store = crate::local_store(dir.path()).await;
    let (eps, _) = store.to_extract(&Scope::Org, "nobody", 100).await.unwrap();
    for h in harnesses() {
        let bodies: Vec<String> = eps
            .iter()
            .filter(|e| e.source.contains(&format!("{}:shopfront:", h.name)))
            .map(|e| String::from_utf8(e.body.clone()).unwrap())
            .collect();
        assert_eq!(
            bodies.len(),
            1,
            "{}: {bodies:?} of {:?}",
            h.name,
            eps.iter().map(|e| &e.source).collect::<Vec<_>>()
        );
        let body = &bodies[0];
        assert!(
            body.starts_with(&format!("{} session {}-s1 in shopfront.", h.label, h.name)),
            "{body}"
        );
        assert!(
            body.contains("User: Move checkout retries behind a flag."),
            "{body}"
        );
        assert!(
            body.contains(&format!(
                "{}: Done: retries are behind checkout_retries",
                h.label
            )),
            "{body}"
        );
        assert!(
            !body.contains(SECRET) && body.contains("[redacted]"),
            "{body}"
        );
        assert!(
            !body.contains("AGENTS.md") && !body.contains("environment_context"),
            "{body}"
        );
        assert!(!body.contains("cat secrets"), "{body}");
        assert!(
            !body.contains("From the team memory") && !body.contains("user_query"),
            "{body}"
        );
        for injected in [
            "planted",
            "Files mentioned",
            "shot.png",
            "attached_files",
            "fn a()",
            "TRANSCRIPT DELTA",
        ] {
            assert!(!body.contains(injected), "{injected}: {body}");
        }
    }

    // Uninstalled: memstore's entries are gone and the user's are as they were.
    for h in harnesses() {
        let home = tmp.path().join(format!("home-{}", h.name));
        let said = ok(hooks(&home, &["uninstall", "--harness", h.name]));
        assert!(said.contains("removed"), "{said}");
        for (file, text) in &h.before {
            let now = std::fs::read_to_string(home.join(file)).unwrap();
            assert!(!now.contains("memstore"), "{file}: {now}");
            if file.ends_with(".json") {
                assert_eq!(
                    serde_json::from_str::<Value>(&now).unwrap(),
                    serde_json::from_str::<Value>(text).unwrap(),
                    "{file}"
                );
            } else {
                assert_eq!(now.trim_end(), text.trim_end(), "{file}");
            }
        }
        if let Ok(t) = std::fs::read_to_string(home.join(h.hooks_file)) {
            assert!(!t.contains("memstore"), "{t}");
        }
        assert!(
            ok(hooks(&home, &["uninstall", "--harness", h.name])).contains("nothing to change")
        );
    }
}

#[test]
fn the_installer_refuses_what_it_cannot_do_safely() {
    let home = tempfile::tempdir().unwrap();
    // Claude Code installs memstore as a plugin, not through this command.
    let out = hooks(home.path(), &["install", "--harness", "claude-code"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("/plugin install memstore@memstore"));
    // An unknown harness or action.
    assert!(
        !hooks(home.path(), &["install", "--harness", "emacs"])
            .status
            .success()
    );
    assert!(
        !hooks(home.path(), &["reinstall", "--harness", "codex"])
            .status
            .success()
    );
    // A config file it can't parse is left as it is, and nothing is written.
    let p = home.path().join(".cursor/hooks.json");
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, "{ not json").unwrap();
    let out = hooks(home.path(), &["install", "--harness", "cursor"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("is not JSON"));
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "{ not json");
    assert!(!home.path().join(".cursor/mcp.json").exists());
    assert!(
        !home
            .path()
            .join(".cursor/hooks.json.memstore-backup")
            .exists()
    );
    // Valid JSON that isn't an object, or an mcpServers that isn't one, is refused, not replaced.
    std::fs::write(&p, "[1]").unwrap();
    let out = hooks(home.path(), &["install", "--harness", "cursor"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("not a JSON object"));
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "[1]");
    std::fs::remove_file(&p).unwrap();
    let m = home.path().join(".cursor/mcp.json");
    std::fs::write(&m, r#"{"mcpServers": ["mine"]}"#).unwrap();
    let out = hooks(home.path(), &["install", "--harness", "cursor"]);
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("mcpServers"),
        "{out:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&m).unwrap(),
        r#"{"mcpServers": ["mine"]}"#
    );
    // A --url that isn't a server is refused.
    assert!(
        !hooks(
            home.path(),
            &["install", "--harness", "codex", "--url", "file:///etc"]
        )
        .status
        .success()
    );
    // Uninstalling where nothing was installed writes nothing.
    let empty = tempfile::tempdir().unwrap();
    for h in ["codex", "gemini", "cursor", "copilot"] {
        assert!(
            ok(hooks(empty.path(), &["uninstall", "--harness", h])).contains("nothing to change")
        );
    }
    assert_eq!(std::fs::read_dir(empty.path()).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn a_token_written_into_a_config_is_the_owner_s_alone_and_the_url_is_never_run() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let pwned = home.path().join("pwned");
    // Gemini can't read the token from the environment, so its entry holds it: owner-only, backup included.
    let settings = home.path().join(".gemini/settings.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    // The user's own server reads its token from the environment: ours is still a literal, so the file is closed.
    std::fs::write(
        &settings,
        r#"{"theme": "dark", "mcpServers": {"x": {"headers": {"Authorization": "Bearer ${X_TOKEN}"}}}}"#,
    )
    .unwrap();
    std::fs::set_permissions(&settings, std::fs::Permissions::from_mode(0o644)).unwrap();
    let url = format!("http://127.0.0.1:1/$(touch {})", pwned.display());
    let out = Command::new(env!("CARGO_BIN_EXE_memstore"))
        .args(["hooks", "install", "--harness", "gemini", "--url", &url])
        .env("HOME", home.path())
        .env("MEMSTORE_TOKEN", "tok-123")
        .env_remove("MEMSTORE_SCOPE")
        .output()
        .unwrap();
    assert!(ok(out).contains("holds the token"));
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&settings), 0o600);
    assert_eq!(
        mode(&home.path().join(".gemini/settings.json.memstore-backup")),
        0o600
    );
    let doc = json_at(&settings);
    assert_eq!(
        doc["mcpServers"]["memstore"]["headers"]["Authorization"],
        "Bearer tok-123"
    );
    // The URL is quoted in the hook command: running it runs memstore, never what the URL holds.
    let c = command_for(&doc, "SessionStart");
    run(&c, &json!({"session_id": "x", "cwd": "/"}), home.path());
    assert!(!pwned.exists(), "{c}");
}
