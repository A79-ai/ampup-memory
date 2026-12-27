//! Keeping the Claude Code plugin current for a person who installed it themselves. Claude Code leaves a marketplace
//! that isn't its own on auto-update off, so their plugin stays at the version they installed.
//!
//! The client's own hourly check ([`crate::update`]), in its detached copy, also looks for a newer plugin. Where there
//! is one, the next session a person starts says so in one line, once, and from [`WAIT`] after that line the check
//! updates it through Claude Code's own commands; the session after runs it. Nothing is updated that nobody was told of.
//!
//! Left alone: `AMPUP_MEMORY_PLUGIN_UPDATE=off`, wherever the client doesn't update itself, Claude Code's own switches
//! ([`allowed`]), and any install but a person's own from our repository's default branch ([`installed`]): one Claude
//! Code updates itself or was told not to, one an organization or a project set, a fork, a pinned ref, a folder.

use crate::update::version;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

const PLUGIN: &str = "ampup-memory@ampup-memory";
const MARKETPLACE: &str = "ampup-memory";
const REPO: &str = "A79-ai/ampup-memory";
const DAY: u64 = 24 * 3600;
/// From the line that says a newer plugin is out to its update.
const WAIT: u64 = 3 * DAY;

type Version = (u64, u64, u64);

fn allowed() -> bool {
    // Claude Code's words for these: any value but an empty, 0 or false one is on.
    let on = |k: &str| {
        std::env::var(k).is_ok_and(|v| {
            !["", "0", "false", "no", "off"].contains(&v.trim().to_ascii_lowercase().as_str())
        })
    };
    crate::settings::PLUGIN_UPDATE.get()
        && crate::update::enabled(crate::naming::CLIENT_VERSION)
        && !on("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC")
        && (!on("DISABLE_AUTOUPDATER") || on("FORCE_AUTOUPDATE_PLUGINS"))
}

/// The plugin's version here, where it is a person's own install that this keeps current.
fn installed() -> Option<Version> {
    let plugins = match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => crate::naming::home_dir()?.join(".claude"),
    }
    .join("plugins");
    let read = |name: &str| -> Option<Value> {
        serde_json::from_str(&std::fs::read_to_string(plugins.join(name)).ok()?).ok()
    };
    let market = &read("known_marketplaces.json")?[MARKETPLACE];
    // Set either way, someone chose: on, Claude Code updates it; off, nothing does.
    if market["autoUpdate"].is_boolean()
        || market["source"]["repo"] != REPO
        || !market["source"]["ref"].is_null()
    {
        return None;
    }
    let all = read("installed_plugins.json")?;
    match all["plugins"][PLUGIN].as_array()?.as_slice() {
        [one] if one["scope"] == "user" => version(one["version"].as_str()?),
        _ => None,
    }
}

/// What is known of a newer plugin: `latest`, and `told`, when the person was (seconds since 1970).
fn state_file() -> PathBuf {
    crate::update::cache_dir().join("plugin-update.json")
}

fn state() -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(state_file()).ok()?).ok()
}

fn keep(state: &Value) -> bool {
    std::fs::write(state_file(), state.to_string()).is_ok()
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The plugin version our repository's default branch has, which is what an update installs.
async fn latest() -> Option<String> {
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .user_agent(crate::naming::CLIENT_BIN)
        .build()
        .ok()?;
    let url = format!(
        "https://raw.githubusercontent.com/{REPO}/HEAD/clients/plugins/ampup-memory/.claude-plugin/plugin.json"
    );
    let answer = http.get(url).send().await.ok()?.error_for_status().ok()?;
    let v: Value = answer.json().await.ok()?;
    Some(v["version"].as_str()?.to_string())
}

/// In the client's detached check: notes a newer plugin for the next session's start to say ([`notice`]), and
/// updates one it said [`WAIT`] ago.
pub async fn check() {
    if !allowed() {
        return;
    }
    let Some(have) = installed() else {
        return;
    };
    let Some(latest) = latest().await else {
        return;
    };
    if version(&latest).is_none_or(|v| v <= have) {
        let _ = std::fs::remove_file(state_file());
        return;
    }
    // One still newer doesn't start the wait again: releases closer together than it would put it off for ever.
    let mut s = state().unwrap_or_else(|| json!({}));
    s["latest"] = json!(latest);
    let due = s["told"].as_u64().is_some_and(|t| now() >= t + WAIT)
        // One that failed is tried again a day on, not every hour.
        && s["tried"].as_u64().is_none_or(|t| now() >= t + DAY);
    if due {
        s["tried"] = json!(now());
    }
    if !keep(&s) || !due {
        return;
    }
    claude(&["plugin", "marketplace", "update", MARKETPLACE]).await;
    claude(&["plugin", "update", PLUGIN, "--scope", "user"]).await;
    if installed().is_some_and(|v| v > have) {
        let _ = std::fs::remove_file(state_file());
    }
}

/// Runs one of Claude Code's own commands to its end, asking nobody anything.
async fn claude(args: &[&str]) {
    // An app that starts Claude Code may not have its PATH: then where its installer puts it.
    let own = || {
        let bin = format!(".local/bin/claude{}", std::env::consts::EXE_SUFFIX);
        crate::naming::home_dir()
            .map(|h| h.join(bin))
            .filter(|p| p.is_file())
    };
    let Some(bin) = crate::init::which("claude").or_else(own) else {
        return;
    };
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let _ = tokio::time::timeout(Duration::from_secs(180), cmd.status()).await;
}

/// The version waiting to be installed and when the person was told of it, if one is.
fn waiting() -> Option<(String, Option<u64>)> {
    let s = state()?;
    if !allowed() {
        return None;
    }
    let latest = s["latest"].as_str()?;
    (version(latest)? > installed()?).then(|| (latest.to_string(), s["told"].as_u64()))
}

/// The line a session's start shows the person, once for an update; the wait runs from it.
pub fn notice() -> Option<String> {
    let (latest, None) = waiting()? else {
        return None;
    };
    keep(&json!({"latest": latest, "told": now()})).then(|| {
        format!(
            "AmpUp Memory plugin {latest} is out and installs itself in 3 days. {}=off stops that.",
            crate::settings::PLUGIN_UPDATE.name()
        )
    })
}

/// Once a week, to a person signed in to memory whose AmpUp Gateway plugin isn't signed in: the same sign-in covers it.
pub fn gateway_notice() -> Option<String> {
    let me = crate::client::Credentials::load(None).ok()??;
    // A key, or an org's own provider, can't sign in to Gateway.
    if crate::local::personal() || me.api_key.is_some() || me.org().is_some() {
        return None;
    }
    let age = |p: &PathBuf| p.metadata().ok()?.modified().ok()?.elapsed().ok();
    let file = crate::naming::home_dir()?.join(".ampup/gateway/session.json");
    let s: Value = serde_json::from_str(&std::fs::read_to_string(&file).ok()?).ok()?;
    let busy = s["device_code"].is_string() && s["expires"].as_u64()? > now();
    // Gateway empties the file while it renews, which it often does as a session starts.
    if busy
        || s["access_token"].is_string()
        || s["refresh_token"].is_string()
        || age(&file)? < Duration::from_secs(60)
    {
        return None;
    }
    let told = crate::client::config_dir().join("gateway-notice");
    if age(&told).is_some_and(|a| a.as_secs() < 7 * DAY) {
        return None;
    }
    std::fs::write(told, "").ok()?;
    Some(
        "AmpUp Gateway is installed but not signed in. Run /ampup-memory:login once to use your team's connectors."
            .into(),
    )
}

/// For the status report: the version waiting, and when it installs.
pub fn pending() -> Option<String> {
    let (latest, told) = waiting()?;
    let left = told.map_or(WAIT, |t| (t + WAIT).saturating_sub(now()));
    Some(match left.div_ceil(DAY) {
        0 => format!("{latest} is out, installs itself today"),
        1 => format!("{latest} is out, installs itself in 1 day"),
        n => format!("{latest} is out, installs itself in {n} days"),
    })
}
