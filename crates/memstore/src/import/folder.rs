//! A folder of notes: Markdown and text files (`.md`, `.markdown`, `.txt`), such as an Obsidian vault. Each note
//! is one episode under `file:<folder>/<path in it>`. It is dated by the first valid frontmatter value in
//! updated, modified, date, created order, or by its modification time if none is valid. Its YAML frontmatter is kept
//! as its properties (under its heading, as `key: value` lines, as written), and `[[wikilinks]]`, tags and
//! everything else in the text are kept as they are. Hidden folders (`.obsidian`, `.git`, `.trash`) and the
//! dependency folders tools leave behind are skipped.

use std::path::Path;
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, bail};

use super::{Found, Item, Note, Reason, time, walk};

const TYPES: &[&str] = &["md", "markdown", "txt"];
/// Folders never read: what tools keep beside notes.
const SKIP_DIRS: &[&str] = &["node_modules", "target", "__pycache__"];
/// A note larger than this is not a note (an export, a log): left out.
const MAX_BYTES: u64 = 4 << 20;

pub fn read(path: &Path) -> Result<Found> {
    if !path.is_dir() {
        bail!("{} isn't a folder", path.display());
    }
    let root = super::canonical(path)?;
    let label = root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "notes".into());
    let mut names = Vec::new();
    walk(&root, &root, &mut names);
    names.sort();
    let mut found = Found::default();
    for rel in names {
        let segs: Vec<&str> = rel.split('/').collect();
        if segs[..segs.len() - 1]
            .iter()
            .any(|d| d.starts_with('.') || SKIP_DIRS.contains(d))
            || segs.last().is_some_and(|f| f.starts_with('.'))
        {
            continue;
        }
        let ext = rel
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .unwrap_or_default();
        if !TYPES.contains(&ext.as_str()) {
            found.skip(Reason {
                one: "file that isn't Markdown or text (.md, .markdown, .txt)",
                many: "files that aren't Markdown or text (.md, .markdown, .txt)",
            });
            continue;
        }
        let p = root.join(&rel);
        let meta = std::fs::metadata(&p).with_context(|| format!("{}", p.display()))?;
        if meta.len() > MAX_BYTES {
            found.skip(Reason {
                one: "file over 4 MB",
                many: "files over 4 MB",
            });
            continue;
        }
        let Ok(text) = String::from_utf8(std::fs::read(&p)?) else {
            found.skip(Reason {
                one: "file that isn't UTF-8 text",
                many: "files that aren't UTF-8 text",
            });
            continue;
        };
        let text = text.replace("\r\n", "\n");
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let (props, body) = frontmatter(text);
        let at = frontmatter_date(&props).or_else(|| {
            meta.modified()
                .ok()
                .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                .and_then(|d| i64::try_from(d.as_micros()).ok())
                .filter(|t| *t > 0)
        });
        let Some(at) = at else {
            found.skip(Reason {
                one: "file with no modification time",
                many: "files with no modification time",
            });
            continue;
        };
        if body.trim().is_empty() && props.is_empty() {
            found.skip(Reason {
                one: "empty file",
                many: "empty files",
            });
            continue;
        }
        let stem = segs
            .last()
            .and_then(|f| f.rsplit_once('.').map(|(s, _)| s))
            .unwrap_or(&rel)
            .to_string();
        let title = props
            .iter()
            .find_map(|l| l.strip_prefix("title:"))
            .map(|t| t.trim().trim_matches(['"', '\'']).to_string())
            .filter(|t| !t.is_empty())
            .unwrap_or(stem);
        let mut header = vec![format!(
            "Note {label}/{rel}, last changed {}",
            time::minute(at)
        )];
        if !props.is_empty() {
            header.push(String::new());
            header.push("Properties:".into());
            header.extend(props);
        }
        found.items.push(Item::Note(Note {
            source: format!("file:{label}/{rel}"),
            title,
            at,
            header,
            text: body.to_string(),
        }));
    }
    Ok(found)
}

/// A note's YAML frontmatter (between `---` lines at its top) as its lines, and the text after it. Kept as
/// written: a property's value is whatever follows its key.
fn frontmatter(text: &str) -> (Vec<String>, &str) {
    let Some(rest) = text.strip_prefix("---\n") else {
        return (vec![], text);
    };
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if matches!(line.trim_end(), "---" | "...") {
            let props = rest[..offset]
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(str::to_string)
                .collect();
            return (props, &rest[offset + line.len()..]);
        }
        offset += line.len();
    }
    (vec![], text)
}

/// The first usable date in priority order, regardless of property order in the note.
fn frontmatter_date(props: &[String]) -> Option<i64> {
    ["updated", "modified", "date", "created"]
        .iter()
        .find_map(|key| {
            props
                .iter()
                .filter_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    (name == *key).then_some(value.trim())
                })
                .find_map(|value| {
                    let value = value
                        .strip_prefix('"')
                        .and_then(|v| v.strip_suffix('"'))
                        .or_else(|| {
                            value
                                .strip_prefix(char::from(39))
                                .and_then(|v| v.strip_suffix(char::from(39)))
                        })
                        .unwrap_or(value);
                    time::parse(value).filter(|t| *t > 0)
                })
        })
}
