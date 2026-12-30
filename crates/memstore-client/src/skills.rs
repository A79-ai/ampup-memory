//! `ampup-memory-client skills push <PATH>...`: imports the `SKILL.md` files under each path into the team memory
//! as its skills (memstore's `/skills/review` `import`), read by the person alone unless `--share` names a group of
//! theirs or the org. A skill is named by its frontmatter's `name`,
//! else by its folder (`<name>/SKILL.md`); one the memory holds already in the same words is left as it is, so
//! running it again sends only what changed. The memory's agents then load them by name, and Skills grades each by
//! how the sessions that loaded it went.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::hook::Client;

/// Largest `SKILL.md` the memory takes.
pub(crate) const MAX_BYTES: usize = 256 * 1024;
/// Most skills one request sends (the memory takes 50).
const PER_REQUEST: usize = 50;
/// Most bytes of skills one request sends: the memory reads at most 1 MB a request, JSON's escapes included.
const REQUEST_BYTES: usize = 700 * 1024;
/// Folders never searched for skills.
const SKIPPED: [&str; 4] = [".git", "node_modules", "target", ".venv"];

/// A skill's name and description from its frontmatter (`---` lines opening it), if it has them.
pub fn frontmatter(md: &str) -> (Option<String>, Option<String>) {
    let mut lines = md.lines();
    if lines.next().map(str::trim) != Some("---") {
        return (None, None);
    }
    let (mut name, mut description) = (None, None);
    let mut lines = lines.peekable();
    while let Some(l) = lines.next() {
        if l.trim() == "---" {
            break;
        }
        let Some((k, v)) = l.split_once(':') else {
            continue;
        };
        let v = v.trim();
        // A block scalar (`>`, `|`, `>-` …): its text is the indented lines under it, folded onto one line.
        let block;
        let v = if v.len() <= 2 && (v.starts_with('>') || v.starts_with('|')) {
            let mut parts = vec![];
            while let Some(n) = lines.next_if(|n| n.starts_with([' ', '\t']) || n.trim().is_empty())
            {
                if !n.trim().is_empty() {
                    parts.push(n.trim());
                }
            }
            block = parts.join(" ");
            block.as_str()
        } else {
            v
        };
        let v = v.trim_matches('"').trim_matches('\'').trim();
        if v.is_empty() {
            continue;
        }
        match k.trim() {
            "name" => name = Some(v.to_string()),
            "description" => description = Some(v.to_string()),
            _ => {}
        }
    }
    (name, description)
}

/// The name a skill is imported under, from its file: its frontmatter's `name`, else its folder's
/// (`<name>/SKILL.md`), else the file's own (`<name>.md`). Lowercase letters, digits, `-`, `_` and `.`, at most 64,
/// as coding agents name skills; anything else in it is a `-`.
pub fn import_name(path: &str, body: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    let path = path.trim_matches('/');
    let file = path.rsplit('/').next().unwrap_or(path);
    let named = frontmatter(body).0.or_else(|| {
        if file.eq_ignore_ascii_case("SKILL.md") {
            path.rsplit('/').nth(1).map(String::from)
        } else {
            file.strip_suffix(".md")
                .or_else(|| file.strip_suffix(".MD"))
                .map(String::from)
        }
    })?;
    let mut name = String::new();
    for c in named.trim().to_lowercase().chars() {
        let c = match c {
            'a'..='z' | '0'..='9' | '-' | '_' | '.' => c,
            _ => '-',
        };
        if !(c == '-' && name.ends_with('-')) {
            name.push(c);
        }
    }
    let name = name.trim_matches(|c| c == '-' || c == '.').to_string();
    (!name.is_empty() && name.len() <= 64).then_some(name)
}

/// The `SKILL.md` files under `root` (or `root` itself, a file), each with its path from `root`'s folder.
pub(crate) fn found(root: &Path) -> Result<Vec<(String, PathBuf)>> {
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

/// `skills push`: imports the skills under `paths`; `dry_run` lists them and sends nothing. A skill the memory has
/// already from a connected repository, or compiled, is skipped and said, unless `allow_duplicates`.
pub async fn push(
    paths: &[PathBuf],
    dry_run: bool,
    allow_duplicates: bool,
    share: &str,
) -> Result<()> {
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
            println!("would import {shown}, read by {}", readers(share));
        }
        println!("{} skills; nothing sent (--dry-run)", files.len());
        return Ok(());
    }
    let client = Client::from_env(Duration::from_secs(120));
    let done = import(&client, files, allow_duplicates, share).await?;
    // Who reads them, as the memory says (a server that doesn't identify its callers shares all with all).
    if let Some(said) = &done.share {
        println!("read by {}", readers(said));
    }
    for (word, list) in [
        ("imported", &done.imported),
        ("updated ", &done.updated),
        ("unchanged", &done.unchanged),
    ] {
        for (name, path) in list {
            println!("{word} {name} ({path})");
        }
    }
    for (path, why) in &done.refused {
        println!("refused  {path}: {why}");
    }
    for (path, why) in &done.skipped {
        println!("skipped  {path}: {why}");
    }
    for (name, path) in &done.copies {
        println!(
            "copy     {name} ({path}): the memory has this skill already too; each is graded and revised alone"
        );
    }
    let (imported, updated, unchanged) = (
        done.imported.len(),
        done.updated.len(),
        done.unchanged.len(),
    );
    let (skipped, refused) = (done.skipped.len(), done.refused.len());
    println!(
        "{imported} imported, {updated} updated, {unchanged} unchanged, {skipped} skipped as already there, {refused} refused"
    );
    if skipped > 0 {
        println!(
            "A skipped skill is the memory's already: use that one, or push again with --allow-duplicates for a copy."
        );
    }
    if refused > 0 {
        bail!("{refused} skills were refused");
    }
    Ok(())
}

/// Who reads a skill imported with `share` (`me`, `org` or `group:<name>`), as a person reads it.
pub(crate) fn readers(share: &str) -> String {
    match share {
        "me" => "you alone".into(),
        "org" => "everyone in the org".into(),
        g => format!(
            "{} and you",
            g.strip_prefix("group:")
                .map_or(g.to_string(), |g| format!("group {g}"))
        ),
    }
}

/// What an import did: each skill imported, updated or unchanged (its name and the path it was sent as), each file
/// skipped as a skill the memory has already as another kind (its path and why, naming that one), each file refused
/// (its path and why), and each skill imported as a copy of one there (`allow_duplicates`: its name and path).
#[derive(Default)]
pub(crate) struct Imported {
    /// Who reads them, as the memory answered (`me`, `org` or `group:<name>`).
    pub share: Option<String>,
    pub imported: Vec<(String, String)>,
    pub updated: Vec<(String, String)>,
    pub unchanged: Vec<(String, String)>,
    pub skipped: Vec<(String, String)>,
    pub refused: Vec<(String, String)>,
    pub copies: Vec<(String, String)>,
}

/// Imports `files` (each its path as shown and its text) into the memory as its skills, a request at a time
/// ([`PER_REQUEST`] skills, [`REQUEST_BYTES`]): the memory's `/skills/review` `import`; a skill someone else imported is
/// refused unless the caller is an admin. A skill the memory has already from a connected repository, or compiled, is
/// skipped (`skipped`), unless `allow_duplicates` imports it as a copy (`copies`).
pub(crate) async fn import(
    client: &Client,
    files: Vec<(String, String)>,
    allow_duplicates: bool,
    share: &str,
) -> Result<Imported> {
    let mut done = Imported::default();
    let mut batch: Vec<Value> = vec![];
    let mut bytes = 0;
    let send = async |batch: &mut Vec<Value>, done: &mut Imported| -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let answer = client
            .post(
                "/skills/review",
                &json!({
                    "op": "import", "skills": std::mem::take(batch),
                    "duplicates": if allow_duplicates { "import" } else { "skip" },
                    "share": share,
                }),
            )
            .await?;
        let named = |part: &str| -> Vec<(String, String)> {
            answer[part]
                .as_array()
                .into_iter()
                .flatten()
                .map(|s| {
                    (
                        s["name"].as_str().unwrap_or("?").to_string(),
                        s["path"].as_str().unwrap_or("?").to_string(),
                    )
                })
                .collect()
        };
        if let Some(said) = ["imported", "updated", "unchanged"]
            .iter()
            .find_map(|p| answer[*p].as_array()?.first()?["share"].as_str())
        {
            done.share = Some(said.to_string());
        }
        done.imported.extend(named("imported"));
        done.updated.extend(named("updated"));
        done.unchanged.extend(named("unchanged"));
        // A refusal naming the skill there is a skip: that one is the memory's already.
        for s in answer["refused"].as_array().into_iter().flatten() {
            let line = (
                s["path"].as_str().unwrap_or("?").to_string(),
                s["why"].as_str().unwrap_or("?").to_string(),
            );
            match s["duplicate_of"].is_array() {
                true => done.skipped.push(line),
                false => done.refused.push(line),
            }
        }
        done.copies.extend(named("duplicates"));
        Ok(())
    };
    for (shown, body) in files {
        if !batch.is_empty() && (batch.len() == PER_REQUEST || bytes + body.len() > REQUEST_BYTES) {
            send(&mut batch, &mut done).await?;
            bytes = 0;
        }
        bytes += body.len();
        batch.push(json!({"path": shown, "body": body}));
    }
    send(&mut batch, &mut done).await?;
    Ok(done)
}
