//! `ampup-memory-client init`: one command that sets up AmpUp Memory on this machine. It signs in (the same
//! sign-in as `join`), installs the plugin in the coding agents it finds (Claude Code, Codex), turns on Claude
//! Code's own OpenTelemetry export to the same org, shows every file change as a diff and asks before writing any,
//! then offers to run one headless session and checks that it arrives as one session: the plugin's transcript and
//! the exported spans together.
//!
//! - **The plugin** goes in as `hooks install` and the plugin's own install put it ([`hook_install::claude_code`],
//!   [`hook_install::apply_with`] for Codex), so a later `hooks uninstall` and `init --remove` take out the same.
//! - **OpenTelemetry** (Claude Code only: the server merges a Claude Code session's spans with the plugin's record
//!   of it, and charges nothing for that copy) goes in the `env` block of `~/.claude/settings.json`, with a new
//!   write-only ingest key for the org whose spans only the person who ran `init` (and the org's admins) read. The
//!   key is written only there, owner-only, and never printed. [`MARK`] in the same block names the key and the
//!   settings `init` added, so running it again updates them and `--remove` takes out exactly those (any the person
//!   had already stay). An export already going elsewhere is never overwritten, nor one an administrator's managed
//!   settings decide.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::client::{self, Config};
use crate::hook::Harness;
use crate::hook_install::{self, Mcp, Preview};

/// The setting in Claude Code's `env` that marks what `init` added: `key=<the ingest key's name>;org=<its org>;set=<names>`.
pub const MARK: &str = "AMPUP_MEMORY_OTEL_INIT";
const HEADERS: &str = "OTEL_EXPORTER_OTLP_HEADERS";
const ENDPOINT: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";
/// The endpoints that send a signal elsewhere when set, whatever [`ENDPOINT`] says.
const SIGNAL_ENDPOINTS: [&str; 2] = [
    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
];

/// What `init` does.
#[derive(Debug, Default)]
pub struct Options {
    /// The memory's server (else the context's, else the plugin's own).
    pub server: Option<String>,
    pub org: Option<String>,
    /// Only these agents: claude-code, codex.
    pub harness: Vec<String>,
    /// Yes to every question.
    pub yes: bool,
    /// Show the changes, and change nothing.
    pub dry_run: bool,
    /// Take out everything `init` put in.
    pub remove: bool,
    /// Set up the agents under this home directory instead of yours.
    pub path: Option<PathBuf>,
    /// Leave Claude Code's OpenTelemetry export off.
    pub no_otel: bool,
    /// Don't offer the check session.
    pub no_verify: bool,
}

pub async fn run(o: Options) -> Result<()> {
    if let Some(p) = &o.path {
        hook_install::set_home(p.clone());
    }
    let home = home(&o)?;
    let hosts = hosts(&o, &home)?;
    if o.remove {
        return remove(&o, &home, &hosts).await;
    }

    // Sign in once, as `join` does, unless this machine is already signed in to the org asked for.
    let (server, org) = signed_in(&o).await?;
    println!("Signed in: {org} on {server}");

    // OpenTelemetry, for Claude Code: one question, yes by default.
    let claude = hosts.contains(&Harness::ClaudeCode);
    let settings = home.join(".claude/settings.json");
    let mut otel = claude && !o.no_otel;
    if otel {
        if let Some(why) = blocked(&settings, &server)? {
            println!("\nClaude Code's OpenTelemetry export stays as it is:\n{why}");
            otel = false;
        } else if !o.yes {
            otel = yes_no(
                "\nAlso send Claude Code's OpenTelemetry to the same org? It carries each model and tool call's \
                 timings, tokens and cost, and also your prompts, the tools' inputs and outputs and Claude's answers \
                 (as the plugin's transcript does), read by you and the org's admins. Its copy of a session the \
                 plugin records is merged into that session and costs nothing extra. [Y/n] ",
            )?;
        }
    }

    // Every change, worked out as a dry run, shown as a diff.
    let reuse = otel.then(|| our_key(&settings, &server, &org)).flatten();
    // A key a run before made for another org or server, which this run replaces.
    let replaced = match (&reuse, otel) {
        (None, true) => hook_install::read_json(&settings)
            .ok()
            .and_then(|d| mark_parts(&env_of(&d)))
            .filter(|(_, _, set)| set.iter().any(|s| s == HEADERS))
            .map(|(k, o, _)| (k, o)),
        _ => None,
    };
    let key_name = reuse
        .as_ref()
        .map(|(n, _)| n.clone())
        .unwrap_or_else(new_key_name);
    let (notes, previews) = hook_install::previewing(|| {
        let mut notes = plugin(&hosts, false, true)?;
        if otel {
            // The key itself where a run before made it (masked when shown), so an unchanged file shows no change.
            let placeholder = reuse
                .as_ref()
                .map_or_else(|| format!("{}…", crate::KEY_PREFIX), |(_, k)| k.clone());
            if let Some(n) = otel_edit(&settings, &server, &org, &key_name, &placeholder, true)? {
                notes.push(n);
            }
        }
        Ok(notes)
    })?;
    if previews.is_empty() && notes.is_empty() {
        println!("\nNothing to change: AmpUp Memory is already set up here.");
    } else {
        show(&previews, &notes);
    }
    if claude && which("claude").is_some() {
        println!(
            "\nThen runs: claude plugin marketplace add A79-ai/ampup-memory; claude plugin install ampup-memory@ampup-memory"
        );
    }
    if o.dry_run {
        println!("\n--dry-run: nothing was changed.");
        return Ok(());
    }
    if !previews.is_empty() && !o.yes && !yes_no("\nWrite these changes? [Y/n] ")? {
        println!("Nothing was changed.");
        return Ok(());
    }

    // The key, made only now that the person said yes (or reused from a run before).
    let mut key_made = None;
    if otel {
        let key = match reuse {
            Some((_, k)) => Some(k),
            None => match mint(&server, &org, &key_name).await {
                Ok(k) => {
                    key_made = Some(key_name.clone());
                    Some(k)
                }
                Err(e) => {
                    println!(
                        "\nClaude Code's OpenTelemetry export is left off: no ingest key ({e:#})."
                    );
                    if format!("{e:#}").contains("403") {
                        println!(
                            "Making one takes an org admin: they run `ampup-memory apikey create --name {key_name} \
                             --role ingest --org {org} --readers user:<your email>` (and put it in your settings), or \
                             `ampup-memory-client init` themselves."
                        );
                    }
                    None
                }
            },
        };
        otel = key.is_some();
        plugin(&hosts, false, false)?;
        if let Some(k) = key {
            otel_edit(&settings, &server, &org, &key_name, &k, false)?;
        }
    } else {
        plugin(&hosts, false, false)?;
    }
    if hosts.contains(&Harness::ClaudeCode) {
        claude_plugin(&home, o.path.is_some(), false).await?;
    }
    if !previews.is_empty() {
        println!("\nDone.");
    }
    if let (Some(_), Some((old, old_org))) = (&key_made, &replaced) {
        println!(
            "The ingest key {old} that was there (org {}) still works: an admin of that org revokes it with \
             `ampup-memory apikey revoke {old} --org {}`.",
            old_org.as_deref().unwrap_or("?"),
            old_org.as_deref().unwrap_or("<org>")
        );
    }
    if let Some(n) = key_made {
        println!(
            "Made the ingest key {n} for {org} (written to {} only).",
            settings.display()
        );
    }
    if hosts.contains(&Harness::Codex) {
        println!(
            "Codex: trust the new hooks once (run /hooks in Codex). Codex's own OpenTelemetry isn't set up: the \
             server can't merge it with the plugin's record of a session yet."
        );
    }
    println!("Restart your coding agents to load AmpUp Memory.");

    if o.no_verify || !claude {
        return Ok(());
    }
    let go = o.yes
        || yes_no(
            "\nRun one short headless Claude Code session (`claude -p \"say ok\"`) to check it arrives? [Y/n] ",
        )?;
    if go {
        verify(&server, &org, otel).await?;
    }
    Ok(())
}

fn home(o: &Options) -> Result<PathBuf> {
    match &o.path {
        Some(p) => Ok(p.clone()),
        None => crate::naming::home_dir().context("HOME is not set"),
    }
}

/// The agents to set up: those found here (Claude Code: `~/.claude` or `claude` on the PATH; Codex: `~/.codex` or
/// `codex` on the PATH), only those `--harness` names, and with both found, the ones the person picks.
fn hosts(o: &Options, home: &Path) -> Result<Vec<Harness>> {
    let found: Vec<Harness> = [
        (Harness::ClaudeCode, ".claude", "claude"),
        (Harness::Codex, ".codex", "codex"),
    ]
    .into_iter()
    .filter(|(_, dir, cmd)| home.join(dir).is_dir() || (o.path.is_none() && which(cmd).is_some()))
    .map(|(h, ..)| h)
    .collect();
    let named = o
        .harness
        .iter()
        .flat_map(|s| s.split(','))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| match Harness::parse(s)? {
            h @ (Harness::ClaudeCode | Harness::Codex) => Ok(h),
            _ => bail!("init sets up claude-code and codex; for {s}, run `ampup-memory-client hooks install --harness {s}`"),
        })
        .collect::<Result<Vec<_>>>()?;
    if !named.is_empty() {
        return Ok(named);
    }
    match found.as_slice() {
        [] => bail!(
            "found neither Claude Code nor Codex under {} (nor on the PATH): install one, or name it with --harness",
            home.display()
        ),
        [one] => Ok(vec![*one]),
        _ if o.yes || o.remove => Ok(found),
        _ => {
            if !std::io::stdin().is_terminal() {
                return Ok(found);
            }
            let a = ask(
                "Found Claude Code and Codex. Set up [b]oth, [c]laude Code or code[x]? [B/c/x] ",
            )?;
            Ok(match a.trim().to_ascii_lowercase().as_str() {
                "c" | "claude" | "claude-code" => vec![Harness::ClaudeCode],
                "x" | "codex" => vec![Harness::Codex],
                _ => found,
            })
        }
    }
}

/// Signed in to the org asked for (`--org`, else the context's), signing in with `join` where this machine isn't.
async fn signed_in(o: &Options) -> Result<(String, String)> {
    let ctx = Config::load()?.context();
    let have = (ctx.get("server"), ctx.get("org"));
    let fits = |s: &str, g: &str| {
        o.server
            .as_deref()
            .is_none_or(|w| w.trim_end_matches('/') == s)
            && o.org.as_deref().is_none_or(|w| w == g)
            && client::Credentials::load_for(s, Some(g))
                .ok()
                .flatten()
                .is_some()
    };
    if let (Some(s), Some(g)) = have
        && fits(s, g)
    {
        return Ok((s.to_string(), g.to_string()));
    }
    let (server, org) = client::join_target(o.server.as_deref(), o.org.clone())?;
    let server = client::served_by(&server, org.as_deref()).await;
    client::join(&server, org.as_deref(), None, false, false, false).await?;
    let ctx = Config::load()?.context();
    Ok((
        ctx.get("server")
            .context("no server after sign-in")?
            .to_string(),
        ctx.get("org").context("no org after sign-in")?.to_string(),
    ))
}

/// Installs (or with `remove`, takes out) the plugin in each agent, as a dry run with `dry`. Notes on what isn't a
/// file change come back to be shown.
fn plugin(hosts: &[Harness], remove: bool, dry: bool) -> Result<Vec<String>> {
    let mut notes = vec![];
    for h in hosts {
        let changes = match h {
            Harness::ClaudeCode => hook_install::claude_code(remove, dry)?,
            _ => hook_install::apply_with(*h, None, None, Mcp::SignedIn, remove, dry)?,
        };
        for c in changes {
            if c.what.starts_with("not installed") {
                notes.push(format!("{}: {}", c.path.display(), c.what));
            }
        }
    }
    Ok(notes)
}

/// The settings `init` puts in Claude Code's `env` for the export: those of `docs/guide/coding-agents.md`.
fn otel_env(server: &str, key: &str) -> Vec<(&'static str, String)> {
    let v = |s: &str| s.to_string();
    vec![
        ("CLAUDE_CODE_ENABLE_TELEMETRY", v("1")),
        ("CLAUDE_CODE_ENHANCED_TELEMETRY_BETA", v("1")),
        ("OTEL_TRACES_EXPORTER", v("otlp")),
        ("OTEL_LOGS_EXPORTER", v("otlp")),
        ("OTEL_METRICS_EXPORTER", v("none")),
        ("OTEL_EXPORTER_OTLP_PROTOCOL", v("http/protobuf")),
        (ENDPOINT, server.trim_end_matches('/').to_string()),
        (HEADERS, format!("Authorization=Bearer {key}")),
        ("OTEL_LOG_USER_PROMPTS", v("1")),
        ("OTEL_LOG_TOOL_DETAILS", v("1")),
        ("OTEL_LOG_TOOL_CONTENT", v("1")),
        ("OTEL_LOG_ASSISTANT_RESPONSES", v("1")),
    ]
}

/// What [`MARK`] says: the key's name and the settings `init` added.
fn mark_of(env: &serde_json::Map<String, Value>) -> Option<(String, Vec<String>)> {
    mark_parts(env).map(|(k, _, s)| (k, s))
}

/// [`MARK`]'s key name, org and settings.
fn mark_parts(
    env: &serde_json::Map<String, Value>,
) -> Option<(String, Option<String>, Vec<String>)> {
    let m = env.get(MARK)?.as_str()?;
    let mut org = None;
    let mut key = None;
    let mut set = vec![];
    for part in m.split(';') {
        match part.split_once('=') {
            Some(("key", k)) => key = Some(k.to_string()),
            Some(("org", o)) => org = Some(o.to_string()),
            Some(("set", s)) => {
                set = s
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            }
            _ => {}
        }
    }
    Some((key?, org, set))
}

/// `settings` as JSON: as a dry run being previewed left it, else as it is on disk.
fn settings_doc(settings: &Path) -> Result<Value> {
    match hook_install::previewed(settings) {
        Some(t) => Ok(serde_json::from_str(&t)?),
        None => hook_install::read_json(settings),
    }
}

/// The settings file's `env`, as a map (empty where there is none).
fn env_of(doc: &Value) -> serde_json::Map<String, Value> {
    doc["env"].as_object().cloned().unwrap_or_default()
}

/// The ingest key a run before wrote, and its name: reused, so running `init` again makes no second key.
fn our_key(settings: &Path, server: &str, org: &str) -> Option<(String, String)> {
    let doc = hook_install::read_json(settings).ok()?;
    let env = env_of(&doc);
    let (name, key_org, set) = mark_parts(&env)?;
    let endpoint = env
        .get(ENDPOINT)
        .and_then(Value::as_str)
        .unwrap_or_default();
    // Only a key of the same org, sending to the same server: one for another is never sent here.
    if !set.iter().any(|s| s == HEADERS)
        || key_org.as_deref() != Some(org)
        || endpoint != server.trim_end_matches('/')
    {
        return None;
    }
    let key = env
        .get(HEADERS)?
        .as_str()?
        .strip_prefix("Authorization=Bearer ")?
        .to_string();
    key.starts_with(crate::KEY_PREFIX).then_some((name, key))
}

/// A new key's name: `claude_code_otel_` and 8 random hex digits.
fn new_key_name() -> String {
    format!(
        "claude_code_otel_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    )
}

/// Puts the export's settings in Claude Code's `env`. Settings the person already had are kept as they are, and not
/// marked as `init`'s.
fn otel_edit(
    settings: &Path,
    server: &str,
    org: &str,
    key_name: &str,
    key: &str,
    dry: bool,
) -> Result<Option<String>> {
    let mut doc = settings_doc(settings)?;
    if !doc.is_object() {
        bail!("{} is not a JSON object", settings.display());
    }
    let mut env = env_of(&doc);
    let mut set: Vec<String> = mark_of(&env).map(|(_, s)| s).unwrap_or_default();
    let mut kept = vec![];
    for (name, value) in otel_env(server, key) {
        let ours = set.iter().any(|s| s == name);
        match env.get(name).and_then(Value::as_str) {
            Some(had) if !ours && had != value => kept.push(name),
            Some(_) if !ours => {}
            _ => {
                env.insert(name.into(), json!(value));
                if !ours {
                    set.push(name.into());
                }
            }
        }
    }
    env.insert(
        MARK.into(),
        json!(format!("key={key_name};org={org};set={}", set.join(","))),
    );
    doc["env"] = Value::Object(env);
    hook_install::write(settings, &format!("{doc:#}\n"), dry, true)?;
    Ok((!kept.is_empty()).then(|| {
        format!(
            "{}: kept your own {} as they are",
            settings.display(),
            kept.join(", ")
        )
    }))
}

/// Takes out of Claude Code's `env` the settings `init` added, where they still hold what it wrote (a value the
/// person changed since is theirs now). The key's name, to revoke, comes back.
fn otel_remove(settings: &Path, server: Option<&str>, dry: bool) -> Result<Option<String>> {
    let Ok(mut doc) = settings_doc(settings) else {
        return Ok(None);
    };
    let mut env = env_of(&doc);
    let Some((name, set)) = mark_of(&env) else {
        return Ok(None);
    };
    for s in &set {
        let ours = match (s.as_str(), env.get(s).and_then(Value::as_str)) {
            (HEADERS, Some(v)) => {
                v.starts_with(&format!("Authorization=Bearer {}", crate::KEY_PREFIX))
            }
            (ENDPOINT, Some(v)) => server.is_none_or(|w| w.trim_end_matches('/') == v),
            (n, Some(v)) => otel_env("", "").iter().any(|(k, w)| *k == n && w == v),
            (_, None) => false,
        };
        if ours {
            env.remove(s);
        }
    }
    env.remove(MARK);
    match env.is_empty() {
        true => {
            doc.as_object_mut().map(|d| d.remove("env"));
        }
        false => doc["env"] = Value::Object(env),
    }
    hook_install::write(settings, &format!("{doc:#}\n"), dry, true)?;
    Ok(Some(name))
}

/// Why the export can't be turned on here, if it can't: an administrator's managed settings decide it, or it
/// already goes elsewhere (in the settings or this shell's environment). Said with what to do instead.
fn blocked(settings: &Path, server: &str) -> Result<Option<String>> {
    let server = server.trim_end_matches('/');
    if let Some(path) = managed_settings()
        && let Ok(doc) = hook_install::read_json(&path)
    {
        let env = env_of(&doc);
        let off = env
            .get("CLAUDE_CODE_ENABLE_TELEMETRY")
            .and_then(Value::as_str)
            .is_some_and(|v| v != "1");
        let decided: Vec<&str> = std::iter::once(ENDPOINT)
            .chain(SIGNAL_ENDPOINTS)
            .chain([HEADERS, "OTEL_TRACES_EXPORTER", "OTEL_LOGS_EXPORTER"])
            .filter(|k| env.contains_key(*k))
            .collect();
        if off || !decided.is_empty() {
            return Ok(Some(format!(
                "  your administrator's managed settings ({}) decide it{}. To send it to AmpUp Memory, they set in \
                 that file's env:\n    CLAUDE_CODE_ENABLE_TELEMETRY=1, OTEL_TRACES_EXPORTER=otlp, \
                 OTEL_LOGS_EXPORTER=otlp,\n    OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf, {ENDPOINT}={server},\n    \
                 {HEADERS}=Authorization=Bearer <an ingest key of the org>\n  (or point it at a collector that fans \
                 out to theirs and to {server}).",
                path.display(),
                match off {
                    true => " (telemetry is off there)".to_string(),
                    false => format!(" ({} set there)", decided.join(", ")),
                }
            )));
        }
    }
    let doc = hook_install::read_json(settings).unwrap_or(Value::Null);
    let env = env_of(&doc);
    let ours: Vec<String> = mark_of(&env).map(|(_, s)| s).unwrap_or_default();
    let mut elsewhere = vec![];
    for k in std::iter::once(ENDPOINT).chain(SIGNAL_ENDPOINTS) {
        let in_file = env
            .get(k)
            .and_then(Value::as_str)
            .filter(|_| !ours.iter().any(|o| o == k));
        let in_shell = std::env::var(k).ok().filter(|v| !v.is_empty());
        for (v, where_) in [
            (in_file.map(String::from), "settings"),
            (in_shell, "your shell's environment"),
        ] {
            if let Some(v) = v
                && !v.trim_end_matches('/').starts_with(server)
            {
                elsewhere.push(format!("{k}={v} ({where_})"));
            }
        }
    }
    if elsewhere.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "  it already goes elsewhere: {}.\n  init doesn't overwrite that. To send to both, point Claude Code at an \
         OpenTelemetry Collector whose\n  pipelines have two otlphttp exporters, yours and AmpUp Memory's:\n    \
         exporters:\n      otlphttp/yours: {{endpoint: <your endpoint>}}\n      otlphttp/ampup: {{endpoint: {server}, \
         headers: {{Authorization: \"Bearer <an ingest key>\"}}}}\n    service:\n      pipelines:\n        traces: \
         {{receivers: [otlp], exporters: [otlphttp/yours, otlphttp/ampup]}}\n        logs:   {{receivers: [otlp], \
         exporters: [otlphttp/yours, otlphttp/ampup]}}",
        elsewhere.join(", ")
    )))
}

/// Claude Code's managed settings on this OS (`AMPUP_MEMORY_MANAGED_SETTINGS` names another file).
fn managed_settings() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("AMPUP_MEMORY_MANAGED_SETTINGS") {
        return (!p.is_empty()).then(|| PathBuf::from(p));
    }
    let p = if cfg!(target_os = "macos") {
        "/Library/Application Support/ClaudeCode/managed-settings.json"
    } else if cfg!(windows) {
        r"C:\Program Files\ClaudeCode\managed-settings.json"
    } else {
        "/etc/claude-code/managed-settings.json"
    };
    Some(PathBuf::from(p))
}

/// A new ingest key for `org`, its readers the person signed in: it writes and reads nothing, and the spans it sends
/// are read by them (and the org's admins), as the plugin's own record of their sessions is.
async fn mint(server: &str, org: &str, name: &str) -> Result<String> {
    let me = client::call_on(server, Some(org), None, "GET", "/me", None).await?;
    let user = me["user"]
        .as_str()
        .filter(|u| !u.is_empty())
        .context("the server didn't say who you are")?;
    let key = format!(
        "{}{}{}",
        crate::KEY_PREFIX,
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let body = json!({
        "op": "create_key",
        "org": org,
        "name": name,
        "role": "ingest",
        "key": key,
        "readers": [format!("user:{user}")],
    });
    client::call_on(server, Some(org), None, "POST", "/admin", Some(body)).await?;
    Ok(key)
}

/// `init --remove`: the plugin out of each agent, `init`'s export settings out of Claude Code's, and its key revoked.
async fn remove(o: &Options, home: &Path, hosts: &[Harness]) -> Result<()> {
    let settings = home.join(".claude/settings.json");
    let ctx = Config::load()?.context();
    let server = o.server.clone().or(ctx.get("server").map(String::from));
    let org = o.org.clone().or(ctx.get("org").map(String::from));
    let ((notes, key), previews) = hook_install::previewing(|| {
        let notes = plugin(hosts, true, true)?;
        let key = otel_remove(&settings, server.as_deref(), true)?;
        Ok((notes, key))
    })?;
    if previews.is_empty() {
        println!("Nothing to take out: init's changes aren't here.");
        return Ok(());
    }
    show(&previews, &notes);
    if o.dry_run {
        println!("\n--dry-run: nothing was changed.");
        return Ok(());
    }
    if !o.yes && !yes_no("\nTake these out? [Y/n] ")? {
        println!("Nothing was changed.");
        return Ok(());
    }
    if hosts.contains(&Harness::ClaudeCode) {
        claude_plugin(home, o.path.is_some(), true).await?;
    }
    plugin(hosts, true, false)?;
    otel_remove(&settings, server.as_deref(), false)?;
    println!("\nDone. Restart your coding agents.");
    if let Some(name) = key {
        let revoked = match (&server, &org) {
            (Some(s), Some(g)) => client::call_on(
                s,
                Some(g),
                None,
                "POST",
                "/admin",
                Some(json!({"op": "revoke_key", "org": g, "name": name})),
            )
            .await
            .map(|_| ()),
            _ => Err(anyhow::anyhow!("not signed in")),
        };
        match revoked {
            Ok(()) => println!("Revoked the ingest key {name}."),
            Err(e) => println!(
                "The ingest key {name} still works ({e:#}): an org admin revokes it with `ampup-memory apikey revoke \
                 {name} --org {}`.",
                org.as_deref().unwrap_or("<org>")
            ),
        }
    }
    Ok(())
}

/// Prints each file's change as a diff, a key's secret masked, then the notes.
fn show(previews: &[Preview], notes: &[String]) {
    // One diff per file: from what it held before the first change to what the last leaves.
    let mut files: Vec<(PathBuf, Option<String>, String)> = vec![];
    for p in previews {
        match files.iter_mut().find(|(path, ..)| *path == p.path) {
            Some(f) => f.2 = p.after.clone(),
            None => files.push((p.path.clone(), p.before.clone(), p.after.clone())),
        }
    }
    for (path, before, after) in &files {
        println!(
            "\n{} {}",
            if before.is_some() { "---" } else { "new" },
            path.display()
        );
        let before = before.as_deref().unwrap_or("");
        let lines = diff(before, after);
        for line in lines.iter().take(40) {
            println!("{}", mask(line));
        }
        if lines.len() > 40 {
            println!("  … and {} more lines", lines.len() - 40);
        }
    }
    for n in notes {
        println!("note: {n}");
    }
}

/// A key's secret as `msk_…`.
fn mask(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(i) = rest.find(crate::KEY_PREFIX) {
        out.push_str(&rest[..i + crate::KEY_PREFIX.len()]);
        rest = &rest[i + crate::KEY_PREFIX.len()..];
        let end = rest
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '…')
            .unwrap_or(rest.len());
        out.push('…');
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// The lines of a unified-style diff of `a` to `b`: changed lines with two lines of context around them.
fn diff(a: &str, b: &str) -> Vec<String> {
    let a: Vec<&str> = a.lines().collect();
    let b: Vec<&str> = b.lines().collect();
    // Longest common subsequence, by table: settings files are small.
    let (n, m) = (a.len(), b.len());
    let mut t = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            t[i][j] = if a[i] == b[j] {
                t[i + 1][j + 1] + 1
            } else {
                t[i + 1][j].max(t[i][j + 1])
            };
        }
    }
    let mut ops: Vec<(char, &str)> = vec![];
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            ops.push((' ', a[i]));
            i += 1;
            j += 1;
        } else if j < m && (i == n || t[i][j + 1] >= t[i + 1][j]) {
            ops.push(('+', b[j]));
            j += 1;
        } else {
            ops.push(('-', a[i]));
            i += 1;
        }
    }
    let near = |k: usize| {
        ops[k.saturating_sub(2)..(k + 3).min(ops.len())]
            .iter()
            .any(|(c, _)| *c != ' ')
    };
    let mut out = vec![];
    let mut gap = false;
    for (k, (c, l)) in ops.iter().enumerate() {
        if *c != ' ' || near(k) {
            if gap {
                out.push("  …".to_string());
                gap = false;
            }
            out.push(format!("{c} {l}"));
        } else {
            gap = !out.is_empty();
        }
    }
    out
}

/// Runs one headless session and waits for it to arrive: once as the plugin's record and, with the export on, as
/// its merged spans. Says what went wrong by name where it doesn't.
async fn verify(server: &str, org: &str, otel: bool) -> Result<()> {
    let Some(claude) = which("claude") else {
        println!("check: `claude` isn't on the PATH, so no session was run");
        return Ok(());
    };
    // The server answers, and takes this sign-in, before a session is spent on it.
    if let Err(e) = client::call_on(server, Some(org), None, "GET", "/me", None).await {
        let e = format!("{e:#}");
        let named = if e.contains("401") {
            "401: the server refused this sign-in; run `ampup-memory-client join` again"
        } else if e.contains("403") {
            "wrong org: this sign-in isn't a member of it"
        } else {
            "unreachable: the server didn't answer"
        };
        bail!("check failed before the session: {named} ({e})");
    }
    println!("check: running `claude -p \"say ok\"` …");
    let out = tokio::process::Command::new(&claude)
        .args(["-p", "say ok", "--output-format", "json"])
        .stdin(std::process::Stdio::null())
        .output();
    let out = tokio::time::timeout(Duration::from_secs(180), out)
        .await
        .context("check: the session took over 3 minutes")??;
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    let Some(session) = answer["session_id"].as_str().map(String::from) else {
        bail!(
            "check: the session didn't run ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    };
    // A session that never reached the model (Claude Code not signed in, say) still has an id, and nothing to send.
    if answer["is_error"].as_bool() == Some(true) {
        bail!(
            "check: Claude Code's session failed before it answered: {} (sign Claude Code in, then run `ampup-memory-client init` again)",
            answer["result"]
                .as_str()
                .unwrap_or("no reason given")
                .trim()
        );
    }
    println!("check: session {session}; waiting for it to arrive (up to 2 minutes) …");
    let start = Instant::now();
    let mut last = (0, 0);
    while start.elapsed() < Duration::from_secs(120) {
        last = arrived(server, org, &session).await.unwrap_or(last);
        let (records, spans) = last;
        if records == 1 && (!otel || spans > 0) {
            println!(
                "check passed: one session{}. Open it in Studio: {}/studio",
                if otel {
                    ", the plugin's transcript and its OpenTelemetry spans merged"
                } else {
                    ""
                },
                server.trim_end_matches('/')
            );
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    let named = match last {
        (0, 0) => {
            "nothing arrived: the plugin didn't record it (restart Claude Code once so it installs the plugin, then \
             run `ampup-memory-client init` again) and no spans came"
        }
        (0, _) => {
            "spans only: the export arrived but the plugin didn't record the session (is the plugin installed? \
             `/plugin` in Claude Code)"
        }
        (1, 0) => {
            "plugin only: the export didn't arrive (a collector or another endpoint in between? `ampup-memory-client \
             init --dry-run` says what is set)"
        }
        _ => {
            "two sessions: the session was recorded more than once (an older `memstore` plugin also installed?)"
        }
    };
    bail!("check failed for session {session}: {named}")
}

/// Of `session`, how many records the plugin made of it (`…:claude-code:<repo>:<session>`) and how many traces its
/// export has, as the person reads them.
async fn arrived(server: &str, org: &str, session: &str) -> Result<(usize, usize)> {
    let browse =
        |body: Value| client::call_on(server, Some(org), None, "POST", "/browse", Some(body));
    let listed =
        browse(json!({"op": "ls", "path": ["sessions", "claude-code"], "limit": 20})).await?;
    let mut records = 0;
    for e in listed["children"].as_array().into_iter().flatten() {
        let Some(id) = e["episode_id"].as_str() else {
            continue;
        };
        let ep = browse(json!({"op": "episode", "id": id})).await?;
        let source = ep["source"].as_str().unwrap_or_default();
        if source.ends_with(&format!(":{session}")) && source.contains(":claude-code:") {
            records += 1;
        }
    }
    let traces = browse(json!({"op": "otel_traces", "session": session})).await?;
    let spans = traces["traces"].as_array().map_or(0, Vec::len);
    Ok((records, spans))
}

/// Claude Code's own plugin commands: add the marketplace and install the plugin (with `remove`, uninstall it), so a
/// headless session has it from its first run (Claude Code installs a plugin settings only declare at its next
/// interactive start). Without `claude` on the PATH, the settings alone do it then.
async fn claude_plugin(home: &Path, path_set: bool, remove: bool) -> Result<()> {
    let Some(claude) = which("claude") else {
        return Ok(());
    };
    let steps: &[&[&str]] = match remove {
        false => &[
            &["plugin", "marketplace", "add", "A79-ai/ampup-memory"],
            &["plugin", "install", "ampup-memory@ampup-memory"],
        ],
        true => &[&["plugin", "uninstall", "ampup-memory@ampup-memory"]],
    };
    for args in steps {
        let mut cmd = tokio::process::Command::new(&claude);
        cmd.args(*args).stdin(std::process::Stdio::null());
        if path_set {
            cmd.env("HOME", home).env("USERPROFILE", home);
        }
        let out = cmd.output().await?;
        let text = String::from_utf8_lossy(&out.stdout).to_string()
            + &String::from_utf8_lossy(&out.stderr);
        if !out.status.success() && !text.contains("already") && !text.contains("not installed") {
            println!(
                "note: `claude {}` didn't succeed: {}",
                args.join(" "),
                text.trim()
            );
        }
    }
    Ok(())
}

/// A command on the PATH, as Windows finds it too (`claude.exe`, `codex.cmd`).
fn which(cmd: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exts: Vec<String> = match cfg!(windows) {
        true => std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT".into())
            .split(';')
            .map(|e| e.to_ascii_lowercase())
            .chain([String::new()])
            .collect(),
        false => vec![String::new()],
    };
    std::env::split_paths(&path).find_map(|d| {
        exts.iter()
            .map(|e| d.join(format!("{cmd}{e}")))
            .find(|p| p.is_file())
    })
}

/// A yes or no; an empty answer is yes. With no terminal to ask, no.
fn yes_no(q: &str) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        println!("{q}(no terminal to ask: taken as no; --yes says yes)");
        return Ok(false);
    }
    Ok(matches!(
        ask(q)?.trim().to_ascii_lowercase().as_str(),
        "" | "y" | "yes"
    ))
}

fn ask(q: &str) -> Result<String> {
    use std::io::Write;
    print!("{q}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line)
}
