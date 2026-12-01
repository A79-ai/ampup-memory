//! `ampup-memory-client skills push <PATH>...`: imports the `SKILL.md` files under each path into the team memory
//! as its skills (memstore's `/skills/review` `import`, an admin's). A skill is named by its frontmatter's `name`,
//! else by its folder (`<name>/SKILL.md`); one the memory holds already in the same words is left as it is, so
//! running it again sends only what changed. The memory's agents then load them by name, and Skills grades each by
//! how the sessions that loaded it went.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::hook::Client;

/// Largest `SKILL.md` the memory takes.
const MAX_BYTES: usize = 256 * 1024;
/// Most skills one request sends (the memory takes 50).
const PER_REQUEST: usize = 50;
/// Most bytes of skills one request sends: the memory reads at most 1 MB a request, JSON's escapes included.
const REQUEST_BYTES: usize = 700 * 1024;
/// Folders never searched for skills.
const SKIPPED: [&str; 4] = [".git", "node_modules", "target", ".venv"];

/// The `SKILL.md` files under `root` (or `root` itself, a file), each with its path from `root`'s folder.
fn found(root: &Path) -> Result<Vec<(String, PathBuf)>> {
    let meta = std::fs::metadata(root).with_context(|| format!("{}", root.display()))?;
    if meta.is_file() {
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        // A file names itself by its folder when it is a SKILL.md.
        let shown = match root.parent().and_then(Path::file_name) {
            Some(dir) if name.eq_ignore_ascii_case("SKILL.md") => {
                format!("{}/{name}", dir.to_string_lossy())
            }
            _ => name,
        };
        return Ok(vec![(shown, root.to_path_buf())]);
    }
    let mut out = vec![];
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let mut entries: Vec<_> = std::fs::read_dir(&dir)
            .with_context(|| format!("{}", dir.display()))?
            .filter_map(|e| e.ok())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let path = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(kind) = e.file_type() else { continue };
            if kind.is_dir() {
                if !SKIPPED.contains(&name.as_str()) {
                    dirs.push(path);
                }
            } else if name.eq_ignore_ascii_case("SKILL.md") {
                let rel = path.strip_prefix(root).unwrap_or(&path);
                let mut shown = rel.to_string_lossy().replace('\\', "/");
                // A skill's own folder given (`.claude/skills/deploy`): its name is the folder's.
                if !shown.contains('/')
                    && let Some(dir) = std::fs::canonicalize(root)
                        .ok()
                        .and_then(|r| r.file_name().map(|n| n.to_string_lossy().into_owned()))
                {
                    shown = format!("{dir}/{shown}");
                }
                out.push((shown, path));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// `skills push`: imports the skills under `paths`; `dry_run` lists them and sends nothing.
pub async fn push(paths: &[PathBuf], dry_run: bool) -> Result<()> {
    let mut files: Vec<(String, String)> = vec![];
    for root in paths {
        let found = found(root)?;
        if found.is_empty() {
            eprintln!("{}: no SKILL.md under it", root.display());
        }
        for (shown, path) in found {
            let body = std::fs::read_to_string(&path)
                .with_context(|| format!("{}: not text", path.display()))?;
            if body.len() > MAX_BYTES {
                eprintln!(
                    "skipped {shown}: over {} KB, more than the memory takes",
                    MAX_BYTES / 1024
                );
                continue;
            }
            files.push((shown, body));
        }
    }
    if files.is_empty() {
        bail!(
            "no skills to import: point it at a folder of <name>/SKILL.md files, such as .claude/skills"
        );
    }
    if dry_run {
        for (shown, _) in &files {
            println!("would import {shown}");
        }
        println!("{} skills; nothing sent (--dry-run)", files.len());
        return Ok(());
    }
    let client = Client::from_env(Duration::from_secs(120));
    let mut tally = [0usize; 4];
    let mut batch: Vec<Value> = vec![];
    let mut bytes = 0;
    let mut send = async |batch: &mut Vec<Value>| -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let answer = client
            .post(
                "/skills/review",
                &json!({"op": "import", "skills": std::mem::take(batch)}),
            )
            .await?;
        for (i, (word, part)) in [
            ("imported", "imported"),
            ("updated ", "updated"),
            ("unchanged", "unchanged"),
        ]
        .into_iter()
        .enumerate()
        {
            for s in answer[part].as_array().into_iter().flatten() {
                tally[i] += 1;
                println!(
                    "{word} {} ({})",
                    s["name"].as_str().unwrap_or("?"),
                    s["path"].as_str().unwrap_or("?")
                );
            }
        }
        for s in answer["refused"].as_array().into_iter().flatten() {
            tally[3] += 1;
            println!(
                "refused  {}: {}",
                s["path"].as_str().unwrap_or("?"),
                s["why"].as_str().unwrap_or("?")
            );
        }
        Ok(())
    };
    for (shown, body) in files {
        if !batch.is_empty() && (batch.len() == PER_REQUEST || bytes + body.len() > REQUEST_BYTES) {
            send(&mut batch).await?;
            bytes = 0;
        }
        bytes += body.len();
        batch.push(json!({"path": shown, "body": body}));
    }
    send(&mut batch).await?;
    let [imported, updated, unchanged, refused] = tally;
    println!("{imported} imported, {updated} updated, {unchanged} unchanged, {refused} refused");
    if refused > 0 {
        bail!("{refused} skills were refused");
    }
    Ok(())
}
