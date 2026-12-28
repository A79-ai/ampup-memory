//! `export obsidian <DIR>`: the memory as an Obsidian vault, read as the caller reads it (the server and sign-in the
//! hooks use: `AMPUP_MEMORY_URL` and `AMPUP_MEMORY_TOKEN`, else the CLI's context, else the local server).
//!
//! - One note per entity, `Entities/<type>/<name>.md`, with its facts: those that hold now, then the ones that ended
//!   (`## Earlier`). A remembered note is one note of its own, `Notes/<its first words>.md`, holding its text.
//! - One note per source episode a fact cites, `Sources/<day> <title> <id>.md`, holding its text; each fact links
//!   to the episodes it came from.
//! - `AmpUp Memory.md`, an index linking every entity by type.
//!
//! Each note starts with YAML frontmatter (`type`, `aliases`, `updated`) and links with `[[path|title]]`, so the
//! graph view shows the entities and what links them. A fact's value that names another exported entity is a link
//! to it.
//!
//! Every note it writes carries `ampup-memory: "<kind> <id>"` in its frontmatter. Exporting into the same folder
//! again finds its own notes by that marker, wherever they are: it rewrites them in place (and only when they
//! changed), removes those whose entity or episode the caller no longer reads, and never touches a note without
//! the marker, which is the person's own. A name a person's note holds already is never taken.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::{Client, day_of};

/// The frontmatter key that marks a note as this export's.
const MARKER: &str = "ampup-memory";
/// Facts asked for a page (the server's most).
const PAGE: u64 = 500;
/// Episodes read at once.
const AT_ONCE: usize = 8;
/// Longest file name, in characters, before the extension and a suffix that keeps it unique.
const NAME_CHARS: usize = 80;
/// The predicates that name an entity, best first (as the server's pages pick a title).
const NAMED_BY: [&str; 3] = ["_name", "name", "_alias"];
/// A remembered note's predicate and entity type.
const NOTE: &str = "note";
/// The type of an entity with none (its id has no `type:`).
const UNTYPED: &str = "_";

#[derive(clap::Subcommand)]
pub enum ExportCmd {
    /// Write the memory into DIR as an Obsidian vault: a note per entity with its facts, a note per source episode
    /// they cite, `[[links]]` between them and YAML frontmatter. Run again into the same DIR to bring it up to
    /// date: only its own notes (marked `ampup-memory:` in their frontmatter) are rewritten or removed
    Obsidian { dir: PathBuf },
}

pub async fn run(cmd: &ExportCmd) -> Result<()> {
    match cmd {
        ExportCmd::Obsidian { dir } => obsidian(dir).await,
    }
}

/// One entity, from its facts.
struct Entity {
    id: String,
    kind: String,
    title: String,
    aliases: Vec<String>,
    facts: Vec<Value>,
    updated: i64,
}

/// One source episode, as `/browse {op: "episode"}` reads it.
struct Episode {
    id: String,
    source: String,
    at: Option<i64>,
    title: Option<String>,
    body: String,
    truncated: bool,
}

async fn obsidian(dir: &Path) -> Result<()> {
    let client = Arc::new(Client::from_env(Duration::from_secs(120)));
    std::fs::create_dir_all(dir).with_context(|| format!("can't make {}", dir.display()))?;
    let dir = dir.canonicalize()?;
    eprintln!("reading the memory at {} ({})", client.url, client.from);
    let facts = all_facts(&client, None).await?;
    let now = now_micros();
    let entities = entities(facts, now);
    let mut cited: Vec<String> = entities
        .iter()
        .flat_map(|e| e.facts.iter())
        .flat_map(|f| f["sources"].as_array().into_iter().flatten())
        .filter_map(|s| s["episode_id"].as_str().map(str::to_string))
        .collect();
    cited.sort();
    cited.dedup();
    let episodes = read_episodes(&client, &cited).await?;

    let mut vault = Vault::scan(&dir)?;
    // Paths first, so every link points at the file it names.
    let mut path_of: HashMap<String, String> = HashMap::new();
    for e in &entities {
        let marker = format!("entity {}", e.id);
        let folder = match e.kind.as_str() {
            NOTE => "Notes".to_string(),
            UNTYPED => "Entities".to_string(),
            k => format!(
                "Entities/{}",
                file_name(k).unwrap_or_else(|| "other".into())
            ),
        };
        let key = e.id.split_once(':').map_or(e.id.as_str(), |(_, k)| k);
        let p = vault.place(&marker, &folder, &e.title, key);
        path_of.insert(marker, p);
    }
    for ep in episodes.values() {
        let marker = format!("source {}", ep.id);
        let name = format!(
            "{} {}",
            ep.at.map(day_of).unwrap_or_default(),
            ep.title.as_deref().unwrap_or(&ep.source)
        );
        // The id's start goes last, after a name cut to fit, so two episodes with one title never share a name.
        let short = &ep.id[..ep.id.len().min(8)];
        let name: String = file_name(&name)
            .unwrap_or_default()
            .chars()
            .take(NAME_CHARS - short.len() - 1)
            .collect();
        let p = vault.place(
            &marker,
            "Sources",
            &format!("{} {short}", name.trim()),
            &ep.id,
        );
        path_of.insert(marker, p);
    }
    let index_path = vault.place("index", "", "AmpUp Memory", "index");

    let link = |marker: &str, label: &str| -> Option<String> {
        path_of.get(marker).map(|p| {
            let target = p.strip_suffix(".md").unwrap_or(p);
            format!("[[{target}|{}]]", label.replace(['|', '[', ']'], " "))
        })
    };
    // A value that is an entity's id or title, in any case, links to it (a note's title is no name).
    let mut ids: HashMap<String, (&str, &str)> = HashMap::new();
    for e in entities.iter().filter(|e| e.kind != NOTE) {
        for k in [&e.id, &e.title] {
            ids.entry(k.to_lowercase())
                .or_insert((e.id.as_str(), e.title.as_str()));
        }
    }
    let mut wrote = Tally::default();
    for e in &entities {
        let text = entity_note(e, &ids, &episodes, &link);
        vault.write(&path_of[&format!("entity {}", e.id)], &text, &mut wrote)?;
    }
    for ep in episodes.values() {
        let text = source_note(ep);
        vault.write(&path_of[&format!("source {}", ep.id)], &text, &mut wrote)?;
    }
    let text = index_note(&entities, &link);
    vault.write(&index_path, &text, &mut wrote)?;
    // A list read a page at a time can miss what moved while it was read, so each is asked for by its id first.
    let (mut removed, mut left) = (0, 0);
    for (marker, rel) in vault.stale() {
        match path_of.contains_key(&marker) || !still_there(&client, &marker, now).await? {
            true => removed += usize::from(vault.remove(&rel)?),
            false => left += 1,
        }
    }
    if left > 0 {
        eprintln!(
            "{left} notes are still in the memory but weren't listed, as it changed while it was read: their files \
             stay as they were. Run the export again to bring them up to date"
        );
    }
    println!(
        "{}: {} entities, {} sources; {} notes written, {} unchanged, {} removed",
        dir.display(),
        entities.len(),
        episodes.len(),
        wrote.written,
        wrote.same,
        removed
    );
    Ok(())
}

/// Every fact the caller may read, history included, a page at a time.
async fn all_facts(client: &Client, entity: Option<&str>) -> Result<Vec<Value>> {
    let mut out = vec![];
    let mut seen = HashSet::new();
    let mut count = 0;
    let mut cursor: Option<String> = None;
    loop {
        let mut q = json!({"limit": PAGE, "status": "any"});
        if let Some(e) = entity {
            q["entity"] = json!(e);
        }
        if let Some(c) = &cursor {
            q["cursor"] = json!(c);
        }
        let v = client.post("/facts/list", &q).await?;
        let page = v["facts"].as_array().cloned().unwrap_or_default();
        let got = page.len();
        count = v["count"].as_u64().unwrap_or(count);
        // One that moved while the pages were read comes on two of them.
        let new = |f: &Value| {
            f["fact_id"]
                .as_str()
                .is_none_or(|id| seen.insert(id.to_string()))
        };
        out.extend(page.into_iter().filter(new));
        match v["cursor"].as_str() {
            Some(c) if got > 0 => cursor = Some(c.to_string()),
            _ => break,
        }
        if entity.is_none() {
            eprint!("\r{} facts read", out.len());
        }
    }
    if entity.is_none() {
        eprintln!("\r{} facts read", out.len());
        if (out.len() as u64) < count {
            eprintln!(
                "{} facts weren't listed, as the memory changed while it was read: run the export again",
                count - out.len() as u64
            );
        }
    }
    Ok(out)
}

/// The facts by entity, each with its title (its best name fact, else its key) and other names.
fn entities(facts: Vec<Value>, now: i64) -> Vec<Entity> {
    let mut by: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for f in facts {
        if let Some(e) = f["entity"].as_str() {
            by.entry(e.to_string()).or_default().push(f);
        }
    }
    let ended = |f: &Value| f["valid_to"].as_i64().is_some_and(|t| t <= now);
    by.into_iter()
        .filter_map(|(id, mut facts)| {
            let kind = facts[0]["entity_type"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| id.split_once(':').map_or("_", |(t, _)| t).to_string());
            // A forgotten note's fact ends: the note goes with it.
            if kind == NOTE && facts.iter().all(ended) {
                return None;
            }
            facts.sort_by(|a, b| {
                (
                    ended(a),
                    a["predicate"].as_str(),
                    -a["valid_from"].as_i64().unwrap_or(0),
                )
                    .cmp(&(
                        ended(b),
                        b["predicate"].as_str(),
                        -b["valid_from"].as_i64().unwrap_or(0),
                    ))
            });
            let mut names: Vec<(usize, bool, i64, String)> = facts
                .iter()
                .filter_map(|f| {
                    let rank = NAMED_BY.iter().position(|p| f["predicate"] == *p)?;
                    let v = f["value"].as_str()?.trim();
                    (!v.is_empty() && v != id && v.chars().count() <= 200).then(|| {
                        (
                            rank,
                            ended(f),
                            -f["valid_from"].as_i64().unwrap_or(0),
                            v.to_string(),
                        )
                    })
                })
                .collect();
            names.sort();
            let key = id.split_once(':').map_or(id.as_str(), |(_, k)| k);
            let title = match kind.as_str() {
                NOTE => note_title(facts[0]["value"].as_str().unwrap_or(key)),
                _ => names
                    .first()
                    .map(|n| n.3.clone())
                    .unwrap_or_else(|| key.to_string()),
            };
            let mut aliases: Vec<String> = vec![];
            for n in names {
                if n.3 != title && !aliases.contains(&n.3) {
                    aliases.push(n.3);
                }
            }
            let updated = facts
                .iter()
                .filter_map(|f| f["valid_from"].as_i64())
                .max()
                .unwrap_or(0);
            Some(Entity {
                id,
                kind,
                title,
                aliases,
                facts,
                updated,
            })
        })
        .collect()
}

/// A note's title: its first line, cut at a word to about 60 characters.
fn note_title(text: &str) -> String {
    let line = text
        .lines()
        .map(|l| l.trim().trim_start_matches('#').trim())
        .find(|l| !l.is_empty())
        .unwrap_or("note");
    let mut out = String::new();
    for w in line.split_whitespace() {
        if out.chars().count() + w.chars().count() > 60 && !out.is_empty() {
            out.push_str(" …");
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
    }
    out
}

/// The episodes facts cite, read as the caller may read them: one the caller may not read (or that is gone) is left
/// out, and its facts cite its source by name instead.
async fn read_episodes(client: &Arc<Client>, ids: &[String]) -> Result<BTreeMap<String, Episode>> {
    let mut out = BTreeMap::new();
    for chunk in ids.chunks(AT_ONCE) {
        let mut set = tokio::task::JoinSet::new();
        for id in chunk {
            let (client, id) = (client.clone(), id.clone());
            set.spawn(async move {
                let v = client
                    .post("/browse", &json!({"op": "episode", "id": id}))
                    .await;
                (id, v)
            });
        }
        while let Some(done) = set.join_next().await {
            let (id, v) = done?;
            let v = match v {
                Ok(v) => v,
                // Not found, or not the caller's to read: the status, not a "404" in the URL or the answer.
                Err(e) if format!("{e:#}").contains(": 404 ") => continue,
                Err(e) => return Err(e),
            };
            out.insert(
                id.clone(),
                Episode {
                    id,
                    source: v["source"].as_str().unwrap_or_default().to_string(),
                    at: v["occurred_at"].as_i64(),
                    title: v["title"]
                        .as_str()
                        .map(str::to_string)
                        .filter(|t| !t.trim().is_empty()),
                    body: v["body"].as_str().unwrap_or_default().to_string(),
                    truncated: v["truncated"] == true,
                },
            );
        }
        eprint!("\r{} of {} sources read", out.len(), ids.len());
    }
    if !ids.is_empty() {
        eprintln!();
    }
    Ok(out)
}

/// Whether an export would write what the note marked `marker` is of, asked for by its id and held to the rule the
/// whole export is ([`entities`]: a forgotten note, whose fact has ended, is none). An error where the server can't
/// say, and then nothing more is removed.
async fn still_there(client: &Client, marker: &str, now: i64) -> Result<bool> {
    match marker.split_once(' ') {
        Some(("entity", id)) => {
            let facts = all_facts(client, Some(id)).await?;
            Ok(!entities(facts, now).is_empty())
        }
        Some(("source", id)) => {
            let q = json!({"op": "episode", "id": id});
            match client.post("/browse", &q).await {
                Ok(v) => {
                    let facts = v["facts"].as_array().cloned().unwrap_or_default();
                    Ok(!entities(facts, now).is_empty())
                }
                Err(e) if format!("{e:#}").contains(": 404 ") => Ok(false),
                Err(e) => Err(e),
            }
        }
        _ => Ok(false),
    }
}

fn entity_note(
    e: &Entity,
    ids: &HashMap<String, (&str, &str)>,
    episodes: &BTreeMap<String, Episode>,
    link: &dyn Fn(&str, &str) -> Option<String>,
) -> String {
    let kind = match e.kind.as_str() {
        UNTYPED => "entity",
        k => k,
    };
    let mut out = frontmatter(
        kind,
        &e.aliases,
        e.updated,
        &[("id", &e.id)],
        &format!("entity {}", e.id),
    );
    out.push_str(&format!("# {}\n\n", one_line(&e.title)));
    let now = now_micros();
    let cites = |f: &Value| -> String {
        let links: Vec<String> = f["sources"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| {
                let id = s["episode_id"].as_str()?;
                match episodes.get(id) {
                    Some(ep) => {
                        let label = ep.at.map(day_of).unwrap_or_else(|| "source".into());
                        link(&format!("source {id}"), &label)
                    }
                    None => s["source"].as_str().map(|s| format!("`{s}`")),
                }
            })
            .collect();
        match links.is_empty() {
            true => String::new(),
            false => format!(" · from {}", links.join(", ")),
        }
    };
    if e.kind == NOTE {
        let f = &e.facts[0];
        out.push_str(defuse(f["value"].as_str().unwrap_or_default()).trim_end());
        out.push_str("\n\n");
        let from = cites(f);
        if !from.is_empty() {
            out.push_str(&format!("Remembered {}{from}\n", day_of(e.updated)));
        }
        return out;
    }
    let value = |f: &Value| -> String {
        let v = f["value"].as_str().unwrap_or_default();
        let shown = match ids.get(&v.trim().to_lowercase()) {
            Some((id, title)) if *id != e.id => {
                link(&format!("entity {id}"), title).unwrap_or_else(|| one_line(v))
            }
            _ => one_line(v),
        };
        match f["unit"].as_str() {
            Some(u) => format!("{shown} {u}"),
            None => shown,
        }
    };
    let (now_facts, ended): (Vec<&Value>, Vec<&Value>) = e
        .facts
        .iter()
        .partition(|f| f["valid_to"].as_i64().is_none_or(|t| t > now));
    for f in &now_facts {
        let since = f["valid_from"].as_i64().map(day_of).unwrap_or_default();
        out.push_str(&format!(
            "- **{}**: {} · since {since}{}\n",
            f["predicate"].as_str().unwrap_or("?"),
            value(f),
            cites(f)
        ));
        if let Some(q) = f["quote"].as_str().filter(|q| !q.trim().is_empty()) {
            out.push_str(&format!("  > {}\n", one_line(q)));
        }
    }
    if !ended.is_empty() {
        out.push_str("\n## Earlier\n\n");
        for f in &ended {
            let from = f["valid_from"].as_i64().map(day_of).unwrap_or_default();
            let to = f["valid_to"].as_i64().map(day_of).unwrap_or_default();
            out.push_str(&format!(
                "- **{}**: {} · {from} to {to}{}\n",
                f["predicate"].as_str().unwrap_or("?"),
                value(f),
                cites(f)
            ));
        }
    }
    out
}

fn source_note(ep: &Episode) -> String {
    let mut out = frontmatter(
        "source",
        &[],
        ep.at.unwrap_or(0),
        &[("source", &ep.source), ("id", &ep.id)],
        &format!("source {}", ep.id),
    );
    out.push_str(&format!(
        "# {}\n\n",
        one_line(ep.title.as_deref().unwrap_or(&ep.source))
    ));
    out.push_str(&format!("Source: `{}`\n\n", ep.source));
    out.push_str(defuse(&ep.body).trim_end());
    out.push('\n');
    if ep.truncated {
        out.push_str("\n(The rest of this episode is in the memory, not in this export.)\n");
    }
    out
}

fn index_note(entities: &[Entity], link: &dyn Fn(&str, &str) -> Option<String>) -> String {
    let updated = entities.iter().map(|e| e.updated).max().unwrap_or(0);
    let mut out = frontmatter("index", &[], updated, &[], "index");
    // Only the entities: words about the export itself would be learned as facts by a memory that imports the vault.
    out.push_str("# AmpUp Memory\n");
    let mut by: BTreeMap<&str, Vec<&Entity>> = BTreeMap::new();
    for e in entities {
        by.entry(e.kind.as_str()).or_default().push(e);
    }
    for (kind, mut es) in by {
        es.sort_by_key(|e| e.title.to_lowercase());
        let heading = match kind {
            UNTYPED => "Entities",
            NOTE => "Notes",
            k => k,
        };
        out.push_str(&format!("\n## {heading} ({})\n\n", es.len()));
        for e in es {
            if let Some(l) = link(&format!("entity {}", e.id), &e.title) {
                out.push_str(&format!("- {l}\n"));
            }
        }
    }
    out
}

/// YAML frontmatter: every string quoted as JSON, which YAML reads as a double-quoted string.
fn frontmatter(
    kind: &str,
    aliases: &[String],
    updated: i64,
    extra: &[(&str, &str)],
    marker: &str,
) -> String {
    let q = |s: &str| serde_json::to_string(s).unwrap_or_default();
    let mut out = format!("---\ntype: {}\n", q(kind));
    if !aliases.is_empty() {
        out.push_str("aliases:\n");
        for a in aliases {
            out.push_str(&format!("  - {}\n", q(a)));
        }
    }
    if updated > 0 {
        out.push_str(&format!("updated: {}\n", day_of(updated)));
    }
    for (k, v) in extra {
        out.push_str(&format!("{k}: {}\n", q(v)));
    }
    out.push_str(&format!("{MARKER}: {}\n---\n\n", q(marker)));
    out
}

/// A value on one line of a list, its links defused ([`defuse`]).
fn one_line(s: &str) -> String {
    defuse(&s.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Text from the memory with `[[links]]` and `![[embeds]]` as plain brackets: what a source says links to notes of
/// wherever it was written, not of this vault, and Obsidian would show each as a note that doesn't exist.
fn defuse(s: &str) -> String {
    s.replace("[[", "[").replace("]]", "]")
}

/// `s` as a file name Obsidian links to: no path separators or characters a link or a file system refuses, at
/// most [`NAME_CHARS`]; None when nothing is left.
fn file_name(s: &str) -> Option<String> {
    let cleaned: String = s
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '#' | '^' | '[' | ']' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let words = one_line(&cleaned);
    let cut: String = words.chars().take(NAME_CHARS).collect();
    let name = cut
        .trim()
        .trim_end_matches('…')
        .trim()
        .trim_matches('.')
        .trim()
        .to_string();
    (!name.is_empty()).then_some(name)
}

#[derive(Default)]
struct Tally {
    written: usize,
    same: usize,
}

/// The vault's files: this export's (by marker) and everyone else's paths, which are never taken.
struct Vault {
    root: PathBuf,
    /// Marker to the path (relative, `/`-separated) of this export's note carrying it.
    ours: HashMap<String, String>,
    /// Paths taken, lower-cased (a Mac's and Windows' file systems don't tell case apart): the person's notes
    /// and those placed in this run.
    taken: HashSet<String>,
    /// This export's paths kept by this run.
    kept: HashSet<String>,
}

impl Vault {
    fn scan(root: &Path) -> Result<Vault> {
        let mut v = Vault {
            root: root.to_path_buf(),
            ours: HashMap::new(),
            taken: HashSet::new(),
            kept: HashSet::new(),
        };
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            for entry in std::fs::read_dir(&d).with_context(|| format!("{}", d.display()))? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                let path = entry.path();
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    stack.push(path);
                    continue;
                }
                let rel = rel_of(root, &path);
                match kind.is_file() && name.ends_with(".md") {
                    true => match marker_of(&path) {
                        Some(m) => {
                            v.ours.insert(m, rel);
                        }
                        None => {
                            v.taken.insert(rel.to_lowercase());
                        }
                    },
                    false => {
                        v.taken.insert(rel.to_lowercase());
                    }
                }
            }
        }
        Ok(v)
    }

    /// The path the note marked `marker` is written to: where it is already when its name still fits its title,
    /// else `<folder>/<title>.md`, else that with `key` (and then a number) added, whichever no other note holds.
    fn place(&mut self, marker: &str, folder: &str, title: &str, key: &str) -> String {
        let join = |name: &str| match folder.is_empty() {
            true => format!("{name}.md"),
            false => format!("{folder}/{name}.md"),
        };
        let base = file_name(title)
            .or_else(|| file_name(key))
            .unwrap_or_else(|| "untitled".into());
        if let Some(have) = self.ours.get(marker) {
            let fits = have
                .strip_prefix(&format!("{folder}/"))
                .or(folder.is_empty().then_some(have.as_str()))
                .is_some_and(|name| !name.contains('/') && name.starts_with(&base));
            if fits && !self.taken.contains(&have.to_lowercase()) {
                let have = have.clone();
                self.claim(&have);
                return have;
            }
        }
        let keyed = file_name(key).unwrap_or_else(|| "x".into());
        let mut tries = vec![join(&base), join(&format!("{base} ({keyed})"))];
        tries.extend(
            (2..)
                .take(1000)
                .map(|n| join(&format!("{base} ({keyed}) {n}"))),
        );
        let free = tries
            .into_iter()
            .find(|p| {
                let l = p.to_lowercase();
                // Another marker's note there now is ours to move (or remove) in this run, but not to overwrite.
                let other_ours = self.ours.iter().any(|(m, have)| {
                    m != marker && have.to_lowercase() == l && !self.kept.contains(have)
                });
                !self.taken.contains(&l) && !other_ours
            })
            .unwrap_or_else(|| join(&format!("{base} ({keyed}) {}", self.taken.len())));
        self.claim(&free);
        free
    }

    fn claim(&mut self, rel: &str) {
        self.taken.insert(rel.to_lowercase());
        self.kept.insert(rel.to_string());
    }

    /// Write `text` to `rel`, unless it holds it already.
    fn write(&self, rel: &str, text: &str, tally: &mut Tally) -> Result<()> {
        let path = self.root.join(rel);
        if std::fs::read_to_string(&path).is_ok_and(|have| have == text) {
            tally.same += 1;
            return Ok(());
        }
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        // Never over a note of the person's: `place` keeps their paths out, and one made since is left alone.
        if path.exists() && marker_of(&path).is_none() {
            bail!(
                "{} appeared during the export and isn't one of its notes: left alone",
                path.display()
            );
        }
        let tmp = path.with_extension("md.tmp");
        std::fs::write(&tmp, text).with_context(|| format!("{}", tmp.display()))?;
        std::fs::rename(&tmp, &path)?;
        tally.written += 1;
        Ok(())
    }

    /// This export's notes that this run didn't write, each its marker and path: their entity or episode is gone, or
    /// no longer read by the caller, or wasn't listed, or the note moved to a new name.
    fn stale(&self) -> Vec<(String, String)> {
        let kept = |rel: &String| self.kept.contains(rel);
        let ours = self.ours.iter().filter(|(_, rel)| !kept(rel));
        ours.map(|(m, rel)| (m.clone(), rel.clone())).collect()
    }

    /// Remove the note at `rel`, if it still carries the marker. A folder left empty by that goes too.
    fn remove(&self, rel: &str) -> Result<bool> {
        let path = self.root.join(rel);
        if marker_of(&path).is_none() {
            return Ok(false);
        }
        std::fs::remove_file(&path)?;
        let mut d = path.parent();
        while let Some(dir) = d.filter(|d| *d != self.root) {
            if std::fs::remove_dir(dir).is_err() {
                break;
            }
            d = dir.parent();
        }
        Ok(true)
    }
}

fn rel_of(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join("/")
}

/// The export's marker in a note's frontmatter, if it has one.
fn marker_of(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let rest = text.strip_prefix("---\n")?;
    for line in rest.lines() {
        if matches!(line.trim_end(), "---" | "...") {
            return None;
        }
        if let Some(v) = line.strip_prefix(&format!("{MARKER}:")) {
            let v = v.trim();
            return serde_json::from_str::<String>(v)
                .ok()
                .or_else(|| Some(v.trim_matches(['"', '\'']).to_string()))
                .filter(|m| !m.is_empty());
        }
    }
    None
}

fn now_micros() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}
