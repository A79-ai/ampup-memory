//! Flagged held writes, told to the person, run by the front on a thread of its own.
//!
//! What a paired app writes waits in the engine's held queue, and the engine's safety check flags what looks planted
//! (instructions aimed at agents, keys sent to a URL): a flagged write is never approved automatically, so it waits
//! for the person. Every [`EVERY`] the front asks the engine's local port for `held_list` (which also approves what an
//! auto-approved app wrote and is due) and tells the person of each flagged write it hasn't told of yet: a log line,
//! and on macOS a notification (Notification Center through `osascript`, the text passed as arguments, never as
//! script). The ids told are kept in `<dir>/held/notified.json`, so each is told once; those no longer waiting
//! (approved, rejected, expired) are forgotten.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde_json::json;

use crate::files;
use crate::oauth::keys;

/// How often the engine's held queue is looked at.
const EVERY: Duration = Duration::from_secs(30);
/// The ids of the flagged writes told of, a JSON list, in the data directory.
const NOTIFIED: &str = "held/notified.json";

/// Starts telling of flagged held writes for `dir`, whose engine answers on 127.0.0.1:`port`. It runs as long as the
/// front does.
pub fn spawn(dir: PathBuf, port: u16) {
    let spawned = std::thread::Builder::new()
        .name("held-notify".into())
        .spawn(move || {
            // The last failure said, so it is said once, not every tick.
            let mut said = String::new();
            loop {
                std::thread::sleep(EVERY);
                match tick(&dir, port) {
                    Ok(()) => said.clear(),
                    Err(e) => {
                        let e = format!("{e:#}");
                        if e != said {
                            log(&e);
                            said = e;
                        }
                    }
                }
            }
        });
    if let Err(e) = spawned {
        log(&format!(
            "couldn't start telling of flagged writes ({e}): `ampup-memory held list` shows them"
        ));
    }
}

/// One look: each flagged write waiting that wasn't told of yet, told of now.
fn tick(dir: &Path, port: u16) -> Result<()> {
    let v = keys::admin(port, &json!({"op": "held_list"}))?;
    let items = v["held"]
        .as_array()
        .ok_or_else(|| anyhow!("the engine's held_list answered no list"))?;
    let path = dir.join(NOTIFIED);
    let mut told: Vec<String> = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let before = told.clone();
    // Only after a list was read: an engine that doesn't answer forgets nothing.
    told.retain(|id| items.iter().any(|i| i["id"] == id.as_str()));
    let mut new = vec![];
    for i in items {
        let (Some(id), Some(reason)) = (i["id"].as_str(), i["flag"]["reason"].as_str()) else {
            continue;
        };
        if told.iter().any(|t| t == id) {
            continue;
        }
        told.push(id.to_string());
        new.push((id, i["app"].as_str().unwrap_or("an app"), reason));
    }
    if told != before {
        // Kept before anything is told: a record that can't be written stops the telling, not repeats it.
        write(&path, &told)?;
    }
    for (id, app, reason) in new {
        let app = line(app.strip_prefix("oauth_").unwrap_or(app), 60);
        let reason = line(reason.trim_end_matches('.'), 160);
        log(&format!(
            "held back {} from {app}: {reason}. `ampup-memory held list` shows it",
            line(id, 80)
        ));
        notify(
            "AmpUp Memory held a suspicious write",
            &format!("From {app}: {reason}"),
        );
    }
    Ok(())
}

fn write(path: &Path, told: &[String]) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(told)?)
        .with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("write {}", path.display()))
}

/// `s` without control characters, at most `n` characters.
fn line(s: &str, n: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(n).collect()
}

/// A desktop notification on macOS (`osascript` from PATH, else /usr/bin's, the text passed as arguments, never as
/// script); nothing elsewhere.
fn notify(title: &str, body: &str) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let run = |program: &str| {
        Command::new(program)
            .args([
                "-e",
                "on run argv",
                "-e",
                "display notification (item 2 of argv) with title (item 1 of argv)",
                "-e",
                "end run",
                title,
                body,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
    };
    let shown = match run("osascript") {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => run("/usr/bin/osascript"),
        r => r,
    };
    if let Err(e) = shown {
        log(&format!("couldn't show a notification ({e})"));
    }
}

fn log(what: &str) {
    eprintln!("{} held: {what}", files::now_rfc3339());
}
