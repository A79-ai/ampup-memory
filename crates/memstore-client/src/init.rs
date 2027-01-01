//! `ampup-memory-client init`: one command that sets up AmpUp Memory on this machine. It signs in (the same
//! sign-in as `join`), installs the plugin in the coding agents it finds (Claude Code, Codex), turns on Claude
//! Code's own OpenTelemetry export to the same org, shows every file change as a diff and asks before writing any,
//! then offers to run one headless session and checks that it arrives as one session: the plugin's transcript and
//! the exported spans together.
//!
//! - **The plugin** goes in as `hooks install` and the plugin's own install put it ([`hook_install::claude_code`],
//!   [`hook_install::apply_with`] for Codex), so a later `hooks uninstall` and `init --remove` take out the same.
//! - **OpenTelemetry** (Claude Code only: the server merges a Claude Code session's spans with the plugin's record
//!   of it, and charges nothing for that copy) goes in the `env` block of `~/.claude/settings.json`, and its
//!   `otelHeadersHelper` runs `ampup-memory-client otel-headers`, which hands Claude Code the person's own personal
//!   ingest key: one `init` makes for them, signed in as themselves, that sends only their traces (`/v1/traces` and
//!   `/v1/logs`, nothing else) to them alone (and the org's admins), as the plugin's own record of the session goes.
//!   It is kept beside the sign-in, readable by the person only, never in the settings, and renewed before it
//!   expires. [`MARK`] in the same block names the org and the
//!   settings `init` added, so running it again updates them and `--remove` takes out exactly those (any the person
//!   had already stay). An install from before, with an ingest key in the settings, is moved to the helper and its
//!   key revoked. An export already going elsewhere is never overwritten, nor one an administrator's managed
//!   settings decide.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::client::{self, Config};
use crate::hook::Harness;
use crate::hook_install::{self, Mcp, Preview};

pub mod telemetry;

/// The setting in Claude Code's `env` that marks what `init` added: `org=<org>;set=<names>` (an older install's
/// also `key=<the ingest key's name>`).
pub const MARK: &str = "AMPUP_MEMORY_OTEL_INIT";
/// Claude Code's setting naming the command whose output is the export's headers.
const HELPER: &str = "otelHeadersHelper";
/// How often Claude Code runs the helper again (its default is 29 minutes).
const HELPER_EVERY_MS: u64 = 300_000;
/// Where the personal ingest keys `init` made are kept, beside the sign-in, readable by the person only.
const KEYS_FILE: &str = "otel-keys.json";
/// How long a personal ingest key lasts, and how long before it expires the helper makes the next.
/// A day short of the most a personal key may last, so a clock ahead of the server's doesn't ask for more.
const KEY_LASTS_SECS: i64 = 364 * 86_400;
const KEY_RENEW_SECS: i64 = 30 * 86_400;
/// What the export carries and who reads it, said before anyone is asked to turn it on.
const CARRIES: &str = "It carries each model and tool call's timings, tokens and cost, and also your prompts, the \
                       tools' inputs and outputs and Claude's answers (as the plugin's transcript does), read by you \
                       and the org's admins. Its copy of a session the plugin records is merged into that session and \
                       costs nothing extra.";
/// The same where only the numbers go ([`NUMBERS`]).
const CARRIES_NUMBERS: &str = "It carries numbers: each model call's model, tokens, cost and timings, and each tool \
                               call's tool (an MCP server's by name), timings and whether it failed, with your Claude \
                               account's email and ids. Not your prompts, Claude's answers, or what a tool was given \
                               or returned, but which program a shell command ran (git, cat). Read by you and the \
                               org's admins.";
/// The settings that say how much of a session's words the export carries, each with its value where all of them go
/// and where only the numbers do. The words of a turn are its log events', so without them no log is sent.
const NUMBERS: [(&str, &str, &str); 5] = [
    ("OTEL_LOGS_EXPORTER", "otlp", "none"),
    ("OTEL_LOG_USER_PROMPTS", "1", "0"),
    ("OTEL_LOG_TOOL_DETAILS", "1", "0"),
    ("OTEL_LOG_TOOL_CONTENT", "1", "0"),
    ("OTEL_LOG_ASSISTANT_RESPONSES", "1", "0"),
];
const HEADERS: &str = "OTEL_EXPORTER_OTLP_HEADERS";
const ENDPOINT: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";
/// The endpoints that send a signal elsewhere when set, whatever [`ENDPOINT`] says.
const SIGNAL_ENDPOINTS: [&str; 2] = [
    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
];

/// The headers of one signal, as [`HEADERS`] is of both.
const SIGNAL_HEADERS: [&str; 2] = [
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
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
    let settings = claude_settings(&home, o.path.is_some());
    let mut otel = claude && !o.no_otel;
    // As it is here now: `init` run again never sends words a person chose to keep.
    let numbers = numbers_only(&settings);
    if otel {
        if let Some(why) = blocked(&settings, &server)? {
            println!("\nClaude Code's OpenTelemetry export stays as it is:\n{why}");
            otel = false;
        } else if !o.yes {
            otel = yes_no(&format!(
                "\nAlso send Claude Code's OpenTelemetry to the same org? {} [Y/n] ",
                carries(numbers)
            ))?;
        }
    }

    // Every change, worked out as a dry run, shown as a diff.
    let old = otel.then(|| old_key(&settings)).flatten();
    let (notes, previews) = hook_install::previewing(|| {
        let mut notes = plugin(&hosts, false, true)?;
        if otel && let Some(n) = otel_edit(&settings, &server, &org, numbers, true)? {
            notes.push(n);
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

    plugin(&hosts, false, false)?;
    if otel {
        otel_edit(&settings, &server, &org, numbers, false)?;
    }
    if hosts.contains(&Harness::ClaudeCode) {
        claude_plugin(&home, o.path.is_some(), false).await?;
    }
    if !previews.is_empty() {
        println!("\nDone.");
    }
    if let Some(name) = &old {
        revoke(&server, &org, name).await;
    }
    if otel {
        let k = own_key(&server, &org, true).await?;
        println!(
            "Claude Code's OpenTelemetry sends with your personal ingest key {}.",
            k.name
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

/// The settings Claude Code reads the export's from: under `CLAUDE_CONFIG_DIR` where that is set and no other home
/// was named, else `~/.claude`.
fn claude_settings(home: &Path, home_named: bool) -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|d| !d.is_empty() && !home_named)
        .map_or_else(|| home.join(".claude"), PathBuf::from)
        .join("settings.json")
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

/// The settings `init` puts in Claude Code's `env` for the export: those of `docs/guide/coding-agents.md`; with
/// `numbers`, those that send no words ([`NUMBERS`]).
fn otel_env(server: &str, numbers: bool) -> Vec<(&'static str, String)> {
    let v = |s: &str| s.to_string();
    let words = NUMBERS.map(|(k, all, none)| (k, v(if numbers { none } else { all })));
    let mut env = vec![
        ("CLAUDE_CODE_ENABLE_TELEMETRY", v("1")),
        ("CLAUDE_CODE_ENHANCED_TELEMETRY_BETA", v("1")),
        ("OTEL_TRACES_EXPORTER", v("otlp")),
        ("OTEL_METRICS_EXPORTER", v("none")),
        ("OTEL_EXPORTER_OTLP_PROTOCOL", v("http/protobuf")),
        (ENDPOINT, server.trim_end_matches('/').to_string()),
        (
            "CLAUDE_CODE_OTEL_HEADERS_HELPER_DEBOUNCE_MS",
            HELPER_EVERY_MS.to_string(),
        ),
    ];
    env.extend(words);
    env
}

/// Whether [`MARK`] says the numbers alone were asked for (`mode=numbers`; one with no mode: everything).
fn marked_numbers(env: &serde_json::Map<String, Value>) -> bool {
    env.get(MARK)
        .and_then(Value::as_str)
        .is_some_and(|m| m.split(';').any(|p| p == "mode=numbers"))
}

/// Whether the export these settings turn on was asked to send the numbers alone.
fn numbers_only(settings: &Path) -> bool {
    settings_doc(settings).is_ok_and(|doc| marked_numbers(&env_of(&doc)))
}

/// The settings a person turned on since that send words, where the numbers alone were asked for.
fn words_on(settings: &Path) -> Vec<&'static str> {
    let env = settings_doc(settings)
        .map(|d| env_of(&d))
        .unwrap_or_default();
    NUMBERS
        .iter()
        .filter(|(k, _, none)| env.get(*k).and_then(Value::as_str) != Some(none))
        .map(|(k, ..)| *k)
        .collect()
}

/// What the export carries, as it is said before anyone is asked.
fn carries(numbers: bool) -> &'static str {
    if numbers { CARRIES_NUMBERS } else { CARRIES }
}

/// What [`MARK`] says: the key's name and the settings `init` added.
fn mark_of(env: &serde_json::Map<String, Value>) -> Option<(Option<String>, Vec<String>)> {
    mark_parts(env).map(|(k, _, s)| (k, s))
}

/// [`MARK`]'s key name (an older install's), org and settings.
fn mark_parts(
    env: &serde_json::Map<String, Value>,
) -> Option<(Option<String>, Option<String>, Vec<String>)> {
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
    Some((key, org, set))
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

/// The command Claude Code runs for the export's headers: this binary's `otel-headers` for `server` and `org`.
fn helper_command(server: &str, org: &str) -> String {
    format!(
        "{} otel-headers {} --org {}",
        hook_install::self_command(),
        server.trim_end_matches('/'),
        org
    )
}

/// Whether a helper command is one `init` wrote.
fn our_helper(v: &str) -> bool {
    v.contains(" otel-headers ")
}

/// Where an export `init` turned on goes: the server and org its helper names, or for an older `init`'s, with its key in
/// the settings, their endpoint and the mark's org (else the one in use).
fn export_target(doc: &Value) -> Option<(String, String)> {
    let env = env_of(doc);
    let (_, org, set) = mark_parts(&env)?;
    if let Some((_, args)) = doc[HELPER]
        .as_str()
        .and_then(|h| h.split_once(" otel-headers "))
    {
        let (server, org) = args.split_once(" --org ")?;
        return Some((server.trim().to_string(), org.trim().to_string()));
    }
    set.iter().find(|s| *s == HEADERS)?;
    let ours = env
        .get(HEADERS)
        .and_then(Value::as_str)
        .is_some_and(our_key);
    let server = env.get(ENDPOINT).and_then(Value::as_str).filter(|_| ours)?;
    let org = org.or_else(|| Config::load().ok()?.context().get("org").map(String::from))?;
    Some((server.trim_end_matches('/').to_string(), org))
}

/// Whether headers are an ingest key's, as an older `init` wrote them.
fn our_key(v: &str) -> bool {
    v.starts_with(&format!("Authorization=Bearer {}", crate::KEY_PREFIX))
}

/// Whether a setting [`MARK`] names still holds what `init` wrote, `server` being where its export went: a value the
/// person changed since is theirs. `numbers`: what it was asked for then ([`marked_numbers`]), as a person who turned
/// one kind of text off by hand holds the value the other mode would have written.
fn init_wrote(name: &str, value: &str, server: Option<&str>, numbers: bool) -> bool {
    match name {
        HEADERS => our_key(value),
        ENDPOINT => server.is_some_and(|s| s.trim_end_matches('/') == value.trim_end_matches('/')),
        _ => otel_env("", numbers)
            .iter()
            .any(|(k, w)| *k == name && w == value),
    }
}

/// The ingest key an older `init` wrote into the settings, by name, where it is still there: replaced by the helper
/// and revoked.
fn old_key(settings: &Path) -> Option<String> {
    let doc = settings_doc(settings).ok()?;
    let env = env_of(&doc);
    let (name, _, set) = mark_parts(&env)?;
    let ours = env
        .get(HEADERS)
        .and_then(Value::as_str)
        .is_some_and(our_key);
    (set.iter().any(|s| s == HEADERS) && ours)
        .then_some(name)
        .flatten()
}

/// Puts the export's settings in Claude Code's `env`. Settings the person already had are kept as they are, and not
/// marked as `init`'s; but where only the `numbers` are to go, one that would send words is refused, not kept.
fn otel_edit(
    settings: &Path,
    server: &str,
    org: &str,
    numbers: bool,
    dry: bool,
) -> Result<Option<String>> {
    let mut doc = settings_doc(settings)?;
    if !doc.is_object() {
        bail!("{} is not a JSON object", settings.display());
    }
    let mut env = env_of(&doc);
    let mut set: Vec<String> = mark_of(&env).map(|(_, s)| s).unwrap_or_default();
    // What the person changed since is theirs: kept, and no longer marked.
    let was_numbers = marked_numbers(&env);
    let went = export_target(&doc).map(|(s, _)| s);
    set.retain(|s| {
        env.get(s)
            .and_then(Value::as_str)
            .is_none_or(|v| init_wrote(s, v, went.as_deref(), was_numbers))
    });
    // An older install's ingest key: the helper sends the person's sign-in instead.
    if set.iter().any(|s| s == HEADERS) {
        env.remove(HEADERS);
        set.retain(|s| s != HEADERS);
    }
    let mut kept = vec![];
    for (name, value) in otel_env(server, numbers) {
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
    let words: Vec<&str> = (kept.iter().copied())
        .filter(|k| numbers && NUMBERS.iter().any(|(n, ..)| n == k))
        .collect();
    if !words.is_empty() {
        bail!(
            "your own {} in {} would send more than the numbers: take it out first",
            words.join(", "),
            settings.display()
        );
    }
    env.insert(
        MARK.into(),
        json!(format!(
            "org={org};{}set={}",
            if numbers { "mode=numbers;" } else { "" },
            set.join(",")
        )),
    );
    doc["env"] = Value::Object(env);
    doc[HELPER] = json!(helper_command(server, org));
    hook_install::write(settings, &format!("{doc:#}\n"), dry, false)?;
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
    let was_numbers = marked_numbers(&env);
    let went = export_target(&doc)
        .map(|(s, _)| s)
        .or(server.map(String::from));
    for s in &set {
        let v = env.get(s).and_then(Value::as_str);
        if v.is_some_and(|v| init_wrote(s, v, went.as_deref(), was_numbers)) {
            env.remove(s);
        }
    }
    env.remove(MARK);
    if doc[HELPER].as_str().is_some_and(our_helper) {
        doc.as_object_mut().map(|d| d.remove(HELPER));
    }
    match env.is_empty() {
        true => {
            doc.as_object_mut().map(|d| d.remove("env"));
        }
        false => doc["env"] = Value::Object(env),
    }
    hook_install::write(settings, &format!("{doc:#}\n"), dry, false)?;
    Ok(name)
}

/// Why the export can't be turned on here, if it can't: an administrator's managed settings decide it, or it
/// already goes elsewhere (in the settings or this shell's environment). Said with what to do instead.
fn blocked(settings: &Path, server: &str) -> Result<Option<String>> {
    let server = server.trim_end_matches('/');
    if telemetry::managed() {
        return Ok(Some(
            "  your organization's administrator already sends it to AmpUp Memory for everyone."
                .into(),
        ));
    }
    let path = managed_settings();
    if let Ok(doc) = hook_install::read_json(&path) {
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
    let set: Vec<String> = mark_of(&env).map(|(_, s)| s).unwrap_or_default();
    let was_numbers = marked_numbers(&env);
    let went = export_target(&doc).map(|(s, _)| s);
    // Claude Code hands its commands the settings' `env`: what `init` set there, as this session started with it, is
    // not the person's own.
    let shell_set: Vec<String> = std::env::var(MARK)
        .ok()
        .and_then(|m| {
            m.split(';')
                .find_map(|p| p.strip_prefix("set="))
                .map(|s| s.split(',').map(String::from).collect())
        })
        .unwrap_or_default();
    let theirs = |k: &str| -> Vec<(String, &'static str)> {
        let file = env.get(k).and_then(Value::as_str).filter(|v| {
            !(set.iter().any(|s| s == k) && init_wrote(k, v, went.as_deref(), was_numbers))
        });
        let shell = std::env::var(k)
            .ok()
            .filter(|v| !v.is_empty() && !shell_set.iter().any(|s| s == k));
        file.map(|v| (v.to_string(), "settings"))
            .into_iter()
            .chain(shell.map(|v| (v, "your shell's environment")))
            .collect()
    };
    let mut elsewhere = vec![];
    if let Some(h) = doc[HELPER].as_str().filter(|h| !our_helper(h)) {
        elsewhere.push(format!("{HELPER}={h} (settings)"));
    }
    for k in std::iter::once(ENDPOINT).chain(SIGNAL_ENDPOINTS) {
        for (v, at) in theirs(k) {
            if !v.trim_end_matches('/').starts_with(server) {
                elsewhere.push(format!("{k}={v} ({at})"));
            }
        }
    }
    // Their own headers go with every export, to whatever endpoint: never on to ours. Named without the value, a secret.
    for k in std::iter::once(HEADERS).chain(SIGNAL_HEADERS) {
        for (_, at) in theirs(k) {
            elsewhere.push(format!("{k} ({at})"));
        }
    }
    // Set so the export is off, or so it can't reach an OTLP server over HTTP.
    let fits = |k: &str, v: &str| match k {
        "CLAUDE_CODE_ENABLE_TELEMETRY" => v == "1" || v == "true",
        "OTEL_EXPORTER_OTLP_PROTOCOL" => v.starts_with("http/"),
        _ => v.contains("otlp"),
    };
    for k in [
        "CLAUDE_CODE_ENABLE_TELEMETRY",
        "OTEL_TRACES_EXPORTER",
        "OTEL_LOGS_EXPORTER",
        "OTEL_EXPORTER_OTLP_PROTOCOL",
    ] {
        for (v, at) in theirs(k) {
            // The settings' `env` comes before the shell's, so only what the settings leave out is the shell's to say.
            if !fits(k, &v) && at == "settings" {
                elsewhere.push(format!("{k}={v} ({at})"));
            }
        }
    }
    if elsewhere.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "  your own settings decide it: {}.\n  They aren't overwritten. To send to both, point Claude Code at an \
         OpenTelemetry Collector whose\n  pipelines have two otlphttp exporters, yours and AmpUp Memory's:\n    \
         exporters:\n      otlphttp/yours: {{endpoint: <your endpoint>}}\n      otlphttp/ampup: {{endpoint: {server}, \
         headers: {{Authorization: \"Bearer <an ingest key of the org>\"}}}}\n    service:\n      pipelines:\n        traces: \
         {{receivers: [otlp], exporters: [otlphttp/yours, otlphttp/ampup]}}\n        logs:   {{receivers: [otlp], \
         exporters: [otlphttp/yours, otlphttp/ampup]}}",
        elsewhere.join(", ")
    )))
}

/// Claude Code's managed settings on this OS.
fn managed_settings() -> PathBuf {
    let p = if cfg!(target_os = "macos") {
        "/Library/Application Support/ClaudeCode/managed-settings.json"
    } else if cfg!(windows) {
        r"C:\Program Files\ClaudeCode\managed-settings.json"
    } else {
        "/etc/claude-code/managed-settings.json"
    };
    PathBuf::from(p)
}

/// `init --remove`: the plugin out of each agent, `init`'s export settings out of Claude Code's, and its key revoked.
async fn remove(o: &Options, home: &Path, hosts: &[Harness]) -> Result<()> {
    let settings = claude_settings(home, o.path.is_some());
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
    if let (Some(s), Some(g)) = (&server, &org)
        && let Some(k) = take_key(s, g)?
    {
        revoke(s, g, &k.name).await;
    }
    if let Some(name) = key {
        match (&server, &org) {
            (Some(s), Some(g)) => revoke(s, g, &name).await,
            _ => println!(
                "The ingest key {name} an older init made still works (not signed in): an org admin revokes it with \
                 `ampup-memory apikey revoke {name} --org <org>`."
            ),
        }
    }
    Ok(())
}

/// Revokes an ingest key `init` made, or says how an admin does.
async fn revoke(server: &str, org: &str, name: &str) {
    let body = json!({"op": "revoke_key", "org": org, "name": name});
    match client::call_on(server, Some(org), None, "POST", "/admin", Some(body)).await {
        Ok(_) => println!("Revoked the ingest key {name}."),
        Err(e) => println!(
            "The ingest key {name} still works ({e:#}): an org admin revokes it with \
             `ampup-memory apikey revoke {name} --org {org}`."
        ),
    }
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
    if !remove {
        plugin_client(home, path_set).await;
    }
    Ok(())
}

/// Has the plugin install its client now, as its launcher does for any command but a hook (it waits for the
/// install), so the first session already records: left to itself, a session's start installs it in the background
/// and the memory is on from the next session only, and `init`'s check of the first would fail.
async fn plugin_client(home: &Path, path_set: bool) {
    let installed = home.join(".claude/plugins/installed_plugins.json");
    let root = std::fs::read_to_string(&installed)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| {
            v["plugins"]["ampup-memory@ampup-memory"][0]["installPath"]
                .as_str()
                .map(PathBuf::from)
        });
    let Some(root) = root else {
        return;
    };
    let mut cmd = match cfg!(windows) {
        // Claude Code starts the plugin's MCP server through this launcher, which runs the script with Git Bash.
        true => tokio::process::Command::new(root.join("bin/ampup-memory-client.exe")),
        false => {
            let mut c = tokio::process::Command::new("sh");
            c.arg(root.join("bin/ampup-memory-client"));
            c
        }
    };
    cmd.arg("--version").stdin(std::process::Stdio::null());
    if path_set {
        cmd.env("HOME", home).env("USERPROFILE", home);
    }
    println!("Installing the plugin's client …");
    match tokio::time::timeout(Duration::from_secs(120), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => {}
        Ok(Ok(out)) => println!(
            "note: the plugin couldn't install its client now ({}): it does at your next session's start",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Ok(Err(e)) => println!(
            "note: the plugin's client didn't run ({e}): it installs at your next session's start"
        ),
        Err(_) => println!(
            "note: the plugin's client is still installing: it is on from your next session"
        ),
    }
}

/// A command on the PATH, as Windows finds it too (`claude.exe`, `codex.cmd`).
pub(crate) fn which(cmd: &str) -> Option<PathBuf> {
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

fn keys_lock() -> Result<std::fs::File> {
    let dir = client::config_dir();
    std::fs::create_dir_all(&dir)?;
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("otel-keys.lock"))?;
    f.lock()?;
    Ok(f)
}

/// A personal ingest key `init` made for Claude Code's export ([`KEYS_FILE`]).
#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct OwnKey {
    name: String,
    key: String,
    /// Seconds since the epoch.
    expires_at: i64,
    /// Whose it is, as their sign-in names them: another person signing in on this machine makes their own. None: made
    /// before this was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user: Option<String>,
}

impl OwnKey {
    /// Known to be the person's who is signed in to its org now, and not about to expire.
    fn good(&self, user: Option<&str>) -> bool {
        self.fresh() && user.is_some() && self.user.as_deref() == user
    }

    fn fresh(&self) -> bool {
        self.expires_at > now_secs() + KEY_RENEW_SECS
    }

    fn anothers(&self, user: Option<&str>) -> bool {
        matches!((self.user.as_deref(), user), (Some(a), Some(b)) if a != b)
    }
}

/// Who is signed in to `org` on `server`.
pub(crate) fn signed_in_as(server: &str, org: &str) -> Option<String> {
    client::Credentials::load_for(server, Some(org))
        .ok()
        .flatten()
        .map(|c| c.user)
        .filter(|u| !u.is_empty())
}

/// The key kept for `server` and `org`, whoever's it is.
fn key_of(server: &str, org: &str) -> Option<OwnKey> {
    serde_json::from_value(read_keys().remove(&keys_slot(server, org))?).ok()
}

/// Whether a key for `server` and `org` is kept here that the person signed in can go on using.
fn kept_key(server: &str, org: &str) -> bool {
    key_of(server, org).is_some_and(|k| k.good(signed_in_as(server, org).as_deref()))
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn keys_slot(server: &str, org: &str) -> String {
    format!("{}|{org}", server.trim_end_matches('/'))
}

fn read_keys() -> serde_json::Map<String, Value> {
    std::fs::read_to_string(client::config_dir().join(KEYS_FILE))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn write_keys(keys: &serde_json::Map<String, Value>) -> Result<()> {
    client::write_private(KEYS_FILE, &serde_json::to_string_pretty(keys)?)
}

/// The key kept for `server` and `org`, and takes it out of the file (`init --remove`).
fn take_key(server: &str, org: &str) -> Result<Option<OwnKey>> {
    let mut keys = read_keys();
    let Some(v) = keys.remove(&keys_slot(server, org)) else {
        return Ok(None);
    };
    write_keys(&keys)?;
    Ok(serde_json::from_value(v).ok())
}

/// The person's personal ingest key for `server` and `org`: the one kept, or, when none is or it expires within
/// [`KEY_RENEW_SECS`], a new one made signed in as them (the one it replaces revoked). `say`: print what happens.
async fn own_key(server: &str, org: &str, say: bool) -> Result<OwnKey> {
    // One helper at a time renews: two Claude Code sessions starting together would each make a key, and the one
    // written over would never be revoked.
    let _lock = keys_lock()?;
    let slot = keys_slot(server, org);
    let kept: Option<OwnKey> = read_keys()
        .get(&slot)
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let user = signed_in_as(server, org);
    if let Some(k) = kept.as_ref().filter(|k| k.good(user.as_deref())) {
        return Ok(k.clone());
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    let k = OwnKey {
        name: format!("otel_{}", &id[..12]),
        key: format!(
            "{}{}{}",
            crate::KEY_PREFIX,
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        ),
        expires_at: now_secs() + KEY_LASTS_SECS,
        user,
    };
    let body = json!({
        "op": "create_key",
        "org": org,
        "name": k.name,
        "role": "ingest",
        "personal": true,
        "key": k.key,
        "expires_at": k.expires_at,
    });
    client::call_on(server, Some(org), None, "POST", "/admin", Some(body))
        .await
        .context("make your personal ingest key for Claude Code's OpenTelemetry")?;
    let mut keys = read_keys();
    keys.insert(slot, serde_json::to_value(&k)?);
    write_keys(&keys)?;
    if let Some(old) = kept {
        match say {
            true => revoke(server, org, &old.name).await,
            false => {
                let body = json!({"op": "revoke_key", "org": org, "name": old.name});
                let _ =
                    client::call_on(server, Some(org), None, "POST", "/admin", Some(body)).await;
            }
        }
    }
    Ok(k)
}

/// `ampup-memory-client otel-headers <server> --org <org>`: Claude Code's `otelHeadersHelper`. Prints the export's
/// headers as JSON: `Authorization` carrying the person's personal ingest key for `org` (renewed first when it
/// expires within [`KEY_RENEW_SECS`] and they are signed in), `x-memstore-org` naming the org. With no key kept it
/// prints nothing and fails, and Claude Code exports nothing until `init` runs again.
pub async fn otel_headers(server: &str, org: &str) -> Result<()> {
    let kept: Option<OwnKey> = read_keys()
        .get(&keys_slot(server, org))
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let user = signed_in_as(server, org);
    let k = match kept {
        // Someone else's: this session is never sent as theirs, nor as this person's before they said yes to it.
        Some(k) if k.anothers(user.as_deref()) => bail!(
            "the telemetry key here is another person's: `ampup-memory-client telemetry on` makes yours"
        ),
        // One from before keys said whose they are goes on until the next sign-in, which asks and replaces it.
        Some(k) if k.fresh() => k,
        Some(k) => own_key(server, org, false).await.unwrap_or(k),
        None => {
            bail!("no personal ingest key for {org} on {server}: run `ampup-memory-client init`")
        }
    };
    println!(
        "{}",
        json!({"Authorization": format!("Bearer {}", k.key), "x-memstore-org": org})
    );
    Ok(())
}
