//! The files the front reads and writes in the data directory, and small helpers around them.
//!
//! - `personal.json`: personal mode's file (`{"version":1,"port":P,"created":...}`), whose presence turns personal
//!   mode on for the client and the plugin. The front reads the engine's port from it and never writes it.
//! - `front.json` and `front/`: the front's settings, certificates and keys (see `crate::front`).
//! - `oauth/`: paired apps, their tokens and their sealed engine keys (see `crate::oauth::store`).

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

pub use memstore_client::local::PERSONAL_FILE;
pub const LLM_FILE: &str = "llm.json";
/// Personal mode's own state (the last backup).
pub const STATE_FILE: &str = "personal-server.json";
/// The engine's local-store lock: held by the process that owns the directory, which writes its pid into it.
pub const ENGINE_LOCK: &str = ".lock";
/// Held by whoever is starting the engine on this directory (the client's session-start autostart too).
pub const START_LOCK: &str = "autostart.lock";
/// The port the client and the engine use when nothing names another.
pub const DEFAULT_PORT: u16 = memstore_client::local::PORT;

pub fn home() -> Result<PathBuf> {
    match std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        Some(h) => Ok(PathBuf::from(h)),
        None => bail!("HOME isn't set"),
    }
}

/// The data directory asked for (or the default, where `serve --local` and the client keep it), absolute and,
/// where it exists, with symlinks resolved, the way the engine resolves it (its store records absolute paths).
pub fn resolve_dir(dir: Option<&Path>) -> Result<PathBuf> {
    let d = match dir {
        Some(d) => expand_tilde(d)?,
        None => memstore_client::local::data_dir(),
    };
    canonical(&d)
}

fn expand_tilde(p: &Path) -> Result<PathBuf> {
    match p.to_str().and_then(|s| s.strip_prefix("~/")) {
        Some(rest) => Ok(home()?.join(rest)),
        None => Ok(p.to_path_buf()),
    }
}

/// `p` absolute with symlinks resolved; for a path that doesn't exist yet, its nearest existing parent resolved
/// and the rest appended.
pub fn canonical(p: &Path) -> Result<PathBuf> {
    let abs = std::path::absolute(p).with_context(|| format!("{}", p.display()))?;
    if let Ok(c) = abs.canonicalize() {
        return Ok(c);
    }
    let mut tail = Vec::new();
    let mut cur = abs.as_path();
    loop {
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                if let Ok(c) = parent.canonicalize() {
                    let mut out = c;
                    for t in tail.iter().rev() {
                        out.push(t);
                    }
                    return Ok(out);
                }
                cur = parent;
            }
            _ => return Ok(abs),
        }
    }
}

pub fn now_rfc3339() -> String {
    humantime::format_rfc3339_seconds(SystemTime::now()).to_string()
}

/// `personal.json` as a JSON object, where there is one. A file that isn't JSON still turns personal mode on for
/// the client, so it reads here as an empty object.
pub fn read_personal(dir: &Path) -> Option<Map<String, Value>> {
    let text = std::fs::read_to_string(dir.join(PERSONAL_FILE)).ok()?;
    Some(
        serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default(),
    )
}

pub fn personal_port(p: &Map<String, Value>) -> Option<u16> {
    p.get("port")
        .and_then(Value::as_u64)
        .and_then(|n| u16::try_from(n).ok())
        .filter(|n| *n > 0)
}

/// The data directory set up for personal mode, and the engine's local port (`personal.json`'s). The front,
/// `connect`, `devices` and `ca` run only on such a directory: the front is one person's door to their own memory,
/// never a hosted server's.
pub fn setup(dir: Option<&Path>) -> Result<(PathBuf, u16)> {
    let dir = resolve_dir(dir)?;
    let Some(p) = read_personal(&dir) else {
        bail!(
            "{} isn't a local memory set up for personal mode (no {PERSONAL_FILE}): the front, `connect`, `devices` \
             and `ca` serve one person's local memory only. Set personal mode up there first (the personal \
             server's `init` writes {PERSONAL_FILE} and starts the engine with a keyed port)",
            dir.display()
        );
    };
    Ok((dir, personal_port(&p).unwrap_or(DEFAULT_PORT)))
}

pub fn write_json(path: &Path, v: &Value) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    let mut text = serde_json::to_string_pretty(v)?;
    text.push('\n');
    std::fs::write(&tmp, text).with_context(|| format!("{}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("{}", path.display()))?;
    Ok(())
}

/// Writes `bytes` to `path` readable by its owner alone (0600), through a temporary file of the same mode, so a
/// reader never sees half of it and the secret is never readable by others, even for a moment.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    let tmp = path.with_file_name(name);
    let _ = std::fs::remove_file(&tmp);
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut f = o.open(&tmp).with_context(|| format!("{}", tmp.display()))?;
    f.write_all(bytes)
        .and_then(|_| f.sync_all())
        .with_context(|| format!("{}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("{}", path.display()))?;
    Ok(())
}

/// Creates `dir` readable by its owner alone, where it doesn't exist; true where it was created.
pub fn create_private_dir(dir: &Path) -> Result<bool> {
    if dir.exists() {
        return Ok(false);
    }
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    set_mode(dir, 0o700)?;
    Ok(true)
}

pub fn set_mode(p: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))
            .with_context(|| format!("chmod {}", p.display()))?;
    }
    let _ = (p, mode);
    Ok(())
}

/// `~/.ampup-memory`: the directory the engine's `serve --local` and the client use by default.
pub fn default_dir() -> Result<PathBuf> {
    Ok(memstore_client::local::data_dir())
}

/// Writes `personal.json` (through a temporary file, so a reader never sees half of it).
pub fn write_personal(dir: &Path, p: &Map<String, Value>) -> Result<()> {
    write_json(&dir.join(PERSONAL_FILE), &Value::Object(p.clone()))
}

/// A new `personal.json`: the contract's schema.
pub fn new_personal(port: u16) -> Map<String, Value> {
    let v = json!({"version": 1, "port": port, "created": now_rfc3339()});
    v.as_object().cloned().unwrap_or_default()
}

/// Creates `path` empty, readable by its owner alone (0600), for another program (tar) to write into: it keeps the
/// mode of a file that exists. Refuses where something is there already.
pub fn write_private_new(path: &Path) -> Result<()> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
        .with_context(|| format!("{}", path.display()))?;
    Ok(())
}

/// The model saved in `llm.json`, in words, never with its key: None where none is saved.
pub fn model_words(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(LLM_FILE)).ok()?;
    let v: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return Some("unreadable llm.json".into()),
    };
    let provider = v.get("provider").and_then(Value::as_str).unwrap_or("?");
    if provider == "off" {
        return Some("off (memory is kept and searched; nothing is extracted or learned)".into());
    }
    let mut s = match v.get("command").and_then(Value::as_str) {
        // Claude Code or Codex (or a command line), run for each call.
        Some(c) if provider == "command" => {
            let name = Path::new(c.split_whitespace().next().unwrap_or(c))
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(c);
            match name {
                "claude" => format!("Claude Code ({c}, signed in as you are)"),
                "codex" => format!("Codex ({c}, signed in as you are)"),
                _ => format!("the command `{c}`"),
            }
        }
        _ => provider.to_string(),
    };
    if let Some(m) = v.get("model").and_then(Value::as_str) {
        s += &format!(" {m}");
    }
    if let Some(u) = v.get("url").and_then(Value::as_str) {
        s += &format!(" at {u}");
    }
    if v.get("key").is_some_and(|k| !k.is_null()) {
        s += " (key saved in llm.json, readable by you alone)";
    }
    Some(s)
}

/// The CLI (or command line) `llm.json` runs for each model call, for the `command` provider.
pub fn model_command(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(LLM_FILE)).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v.get("command")
        .and_then(Value::as_str)
        .map(|c| c.split_whitespace().next().unwrap_or(c).to_string())
}

pub fn model_provider(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(LLM_FILE)).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v.get("provider")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// The last backup this program recorded for `dir`: (path, when, bytes).
pub fn last_backup(dir: &Path) -> Option<(String, String, u64)> {
    let text = std::fs::read_to_string(dir.join(STATE_FILE)).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let b = v.get("last_backup")?;
    Some((
        b.get("path")?.as_str()?.to_string(),
        b.get("at")?.as_str()?.to_string(),
        b.get("bytes").and_then(Value::as_u64).unwrap_or(0),
    ))
}

pub fn record_backup(dir: &Path, path: &Path, bytes: u64) -> Result<()> {
    let f = dir.join(STATE_FILE);
    let mut v: Value = std::fs::read_to_string(&f)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    v["last_backup"] =
        json!({"path": path.display().to_string(), "at": now_rfc3339(), "bytes": bytes});
    write_json(&f, &v)
}

/// Bytes under `p`, symlinks not followed.
pub fn dir_size(p: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(p) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    std::fs::read_dir(p)
        .map(|rd| rd.flatten().map(|e| dir_size(&e.path())).sum())
        .unwrap_or(0)
}

pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

/// How long ago an RFC 3339 time was, in words.
pub fn age(at: &str) -> Option<String> {
    let t = humantime::parse_rfc3339(at).ok()?;
    let secs = SystemTime::now().duration_since(t).ok()?.as_secs();
    Some(match secs {
        0..=89 => "just now".into(),
        90..=5399 => format!("{} min ago", secs / 60),
        5400..=129_599 => format!("{} h ago", secs / 3600),
        _ => format!("{} days ago", secs / 86_400),
    })
}

pub fn age_secs(at: &str) -> Option<u64> {
    let t = humantime::parse_rfc3339(at).ok()?;
    Some(SystemTime::now().duration_since(t).ok()?.as_secs())
}
