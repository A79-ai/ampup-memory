//! The skills the team imported, where Claude Code loads skills from: each the memory's `/skills/review` `imported`
//! lists for this person is written to `~/.claude/skills/<name>/SKILL.md` (under `CLAUDE_CONFIG_DIR` where that is
//! set), so the agent loads it by name as it loads the person's own, and Skills grades it by the sessions that did.
//!
//! **When.** In the copy a Claude Code session's start hands its work to (never in the hook the person waits on), each
//! start: one read of the list. A skill written mid-session is the agent's from the next session on.
//!
//! **Whose folders.** Only those it wrote: each holds [`MARK`], naming the memory (server and org) it came from and
//! the version written. A folder without one (the person's own skill of that name), or another memory's, is never
//! touched. A skill that is no longer listed (removed, or no longer readable) goes: its `SKILL.md` and the mark, and
//! the folder where nothing else is in it. A version already written isn't written again.
//! `AMPUP_MEMORY_TEAM_SKILLS=off` (or `0`, `false`, `no`) writes nothing and leaves what is there.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::Client;

/// `off` (or `0`, `false`, `no`): no team skill is written.
pub(super) const OFF_VAR: &str = "AMPUP_MEMORY_TEAM_SKILLS";
/// In each folder written: which memory it came from and the version written.
pub(crate) const MARK: &str = ".ampup-memory.json";

fn off() -> bool {
    std::env::var(OFF_VAR).is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false" | "no"
        )
    })
}

/// Where Claude Code loads a person's own skills from.
pub(crate) fn skills_dir() -> Option<PathBuf> {
    match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        Some(d) => Some(PathBuf::from(d).join("skills")),
        None => crate::naming::home_dir().map(|h| h.join(".claude").join("skills")),
    }
}

/// A name a folder may take: what the memory names an imported skill (lowercase letters, digits, `-`, `_`, `.`).
fn safe(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b))
}

/// One skill as listed: its name, the version's episode, and its text as the agent loads it.
struct Listed {
    name: String,
    version: String,
    skill_md: String,
}

/// The mark in `folder`, if it holds one: (memory, version).
fn mark_of(folder: &Path) -> Option<(String, String)> {
    let v: Value = serde_json::from_slice(&std::fs::read(folder.join(MARK)).ok()?).ok()?;
    Some((
        v["memory"].as_str()?.to_string(),
        v["version"].as_str()?.to_string(),
    ))
}

/// Whether `path` is a folder itself (not a link to one).
fn real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// `text` written to `path` whole: a reader never sees half of it.
fn write_whole(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("ampup-memory-tmp");
    std::fs::write(&tmp, text).with_context(|| format!("{}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("{}", path.display()))?;
    Ok(())
}

/// The skills written under `dir` for `memory`, each name with the version written: what [`apply`] would leave as it
/// is.
fn held(dir: &Path, memory: &str) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let folder = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !safe(&name) || !real_dir(&folder) {
            continue;
        }
        if let Some((m, v)) = mark_of(&folder)
            && m == memory
        {
            out.insert(name, Value::String(v));
        }
    }
    out
}

/// Writes `listed` under `dir` for `memory`, and takes away what it wrote there before that is no longer listed:
/// (written, removed), by name.
fn apply(dir: &Path, memory: &str, listed: &[Listed]) -> Result<(Vec<String>, Vec<String>)> {
    let (mut written, mut removed) = (vec![], vec![]);
    let mut names = BTreeSet::new();
    for s in listed.iter().filter(|s| safe(&s.name)) {
        names.insert(s.name.as_str());
        let folder = dir.join(&s.name);
        if folder.exists() || std::fs::symlink_metadata(&folder).is_ok() {
            // Someone else's (no mark, another memory's), or a link: left as it is.
            if !real_dir(&folder) {
                continue;
            }
            match mark_of(&folder) {
                Some((m, v)) if m == memory => {
                    if v == s.version {
                        continue;
                    }
                }
                _ => continue,
            }
        }
        std::fs::create_dir_all(&folder).with_context(|| format!("{}", folder.display()))?;
        write_whole(&folder.join("SKILL.md"), &s.skill_md)?;
        write_whole(
            &folder.join(MARK),
            &json!({"memory": memory, "version": s.version, "name": s.name}).to_string(),
        )?;
        written.push(s.name.clone());
    }
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let folder = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if names.contains(name.as_str()) || !real_dir(&folder) {
            continue;
        }
        if mark_of(&folder).is_some_and(|(m, _)| m == memory) {
            let _ = std::fs::remove_file(folder.join("SKILL.md"));
            let _ = std::fs::remove_file(folder.join(MARK));
            // Only where nothing else is in it: what the person added stays.
            let _ = std::fs::remove_dir(&folder);
            removed.push(name);
        }
    }
    Ok((written, removed))
}

/// Brings the team's imported skills to where Claude Code loads them, as the memory lists them now. A memory
/// before imported skills answers the op as unknown: nothing changes.
pub(super) async fn sync(client: &Client) -> Result<()> {
    if off() {
        return Ok(());
    }
    let Some(dir) = skills_dir() else {
        return Ok(());
    };
    let memory = format!(
        "{}|{}|{}",
        client.url,
        client.org.as_deref().unwrap_or_default(),
        client.team.as_deref().unwrap_or_default()
    );
    // What it wrote before, so a memory whose list is the same answers that alone (one before `held` ignores it and
    // lists them all, as before).
    let answer = match client
        .post(
            "/skills/review",
            &json!({"op": "imported", "held": held(&dir, &memory)}),
        )
        .await
    {
        Ok(a) => a,
        // A memory that doesn't know the op, or doesn't grade skills: none to write, and none taken away.
        Err(e) if e.to_string().contains(": 400 ") || e.to_string().contains(": 404 ") => {
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    // The same as written, or nothing listed at all: nothing to write, and nothing taken away.
    let Some(skills) = answer["skills"].as_array() else {
        return Ok(());
    };
    let listed: Vec<Listed> = skills
        .iter()
        .filter_map(|s| {
            Some(Listed {
                name: s["name"].as_str()?.to_string(),
                version: s["episode_id"].as_str()?.to_string(),
                skill_md: s["skill_md"].as_str()?.to_string(),
            })
        })
        .collect();
    if listed.is_empty() && !dir.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(&dir).with_context(|| format!("{}", dir.display()))?;
    let (written, removed) = apply(&dir, &memory, &listed)?;
    if !written.is_empty() || !removed.is_empty() {
        eprintln!(
            "ampup-memory: team skills in {}: {} written, {} removed",
            dir.display(),
            written.len(),
            removed.len()
        );
    }
    Ok(())
}
