//! `ampup-memory import`: a fresh local memory starts out knowing the person, from what they already have: their
//! ChatGPT, claude.ai and Gemini conversations, and a folder of notes (an Obsidian vault, Markdown, text).
//!
//! Each conversation (or note) becomes one episode, dated when it happened, under a stable source id
//! (`chatgpt:<conversation id>`, `claude:<uuid>`, `gemini:<chat id>`, `file:<folder>/<path>`), and is a version of
//! a document of the same key, so a conversation that grew since it was last imported replaces its older text
//! rather than standing beside it. Its id is the engine's own (`Episode::sourced`: the source and the body), so
//! importing the same export again adds nothing.
//!
//! Where it goes: the `serve --local` directory (`--dir`, default the data directory). Where a server owns that
//! directory (it holds `<dir>/.lock`) and answers on its port, the episodes go to it, as its one local caller: what
//! it holds already is asked first (`POST /episode`), and the rest is sent to `/ingest` in batches while it keeps
//! serving. Where nothing owns the directory, they are committed to its store directly, as `/ingest` commits them,
//! holding the directory (and the start lock a session's start takes, so no session starts a server on it
//! meanwhile); the server reads them once it starts.
//!
//! The server learns from what was imported in the background with the model saved in `<dir>/llm.json`
//! (extraction), as it learns from anything else; a conversation longer than extraction reads at once is split into
//! parts at turn boundaries.

mod chatgpt;
mod claude;
mod folder;
mod gemini;
mod time;

use std::collections::HashSet;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use clap::ValueEnum;
use serde_json::{Value, json};

use crate::digest::plural;
use crate::service::{Answer, probe};
use crate::{Scope, Store};

/// What is imported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Kind {
    /// ChatGPT's data export: the zip it emails, or its conversations.json
    Chatgpt,
    /// claude.ai's data export: the zip it emails, or its conversations.json
    Claude,
    /// Gemini Apps activity from Google Takeout (JSON): the Takeout zip, its folder, or MyActivity.json
    Gemini,
    /// A folder of Markdown or text notes, such as an Obsidian vault
    Folder,
}

pub struct Args {
    pub kind: Kind,
    pub path: PathBuf,
    pub dir: Option<PathBuf>,
    pub port: Option<u16>,
    pub dry_run: bool,
    pub since: Option<String>,
    pub limit: Option<usize>,
    pub yes: bool,
    pub price: Option<String>,
}

/// One conversation as an export holds it, in the order it was had.
pub struct Conversation {
    /// `chatgpt:<id>`.
    pub source: String,
    pub title: String,
    /// Who the other side is: `ChatGPT`, `Claude`, `Gemini`.
    pub app: &'static str,
    pub turns: Vec<Turn>,
    /// When it was started and last changed, where the export says, for a conversation whose turns carry no time.
    pub created: Option<i64>,
    pub updated: Option<i64>,
    /// Lines said about it under its title (the custom GPT or project it was in).
    pub about: Vec<String>,
}

pub struct Turn {
    /// `User`, or the app's name.
    pub who: String,
    pub at: Option<i64>,
    pub text: String,
}

/// A note from a folder: its text, kept as it is.
pub struct Note {
    pub source: String,
    pub title: String,
    pub at: i64,
    /// Its header lines (where it is, its properties), then its text.
    pub header: Vec<String>,
    pub text: String,
}

/// What an export reads as, before it is dated, filtered and rendered.
pub enum Item {
    Conversation(Conversation),
    Note(Note),
}

/// One episode to write.
#[derive(Clone)]
pub struct Episode {
    pub id: String,
    pub source: String,
    pub title: String,
    pub occurred_at: i64,
    pub body: String,
    /// Characters of it extraction reads: a note whole, a conversation's title and the person's own turns (the
    /// engine never reads the assistant's).
    pub read_chars: u64,
}

/// What reading an export found besides its items: things left out, and why, to say.
#[derive(Default)]
pub struct Found {
    pub items: Vec<Item>,
    /// (what, how many): left out with a reason, as it reads for one and for many.
    pub skipped: Vec<(Reason, usize)>,
    /// Attachments referenced by name (their bytes aren't imported).
    pub attachments: usize,
}

/// Why something was left out, as it reads after a count: of one, and of any other number.
#[derive(Clone, Copy, PartialEq)]
pub struct Reason {
    pub one: &'static str,
    pub many: &'static str,
}

/// A conversation or activity record without a word in it.
const NOTHING_SAID: Reason = Reason {
    one: "with nothing said in it",
    many: "with nothing said in them",
};

impl Found {
    pub fn skip(&mut self, why: Reason) {
        match self.skipped.iter_mut().find(|(w, _)| *w == why) {
            Some((_, n)) => *n += 1,
            None => self.skipped.push((why, 1)),
        }
    }
}

/// Longest text one episode holds: extraction reads an episode up to 60,000 characters, so a conversation or
/// note longer than this is split into parts at turn (or paragraph) boundaries, each an episode of its own.
const PART_CHARS: usize = 50_000;
/// Ids asked about per `/episode` request: the most rows the engine's row protocol takes in one.
const ASK_BATCH: usize = 100;
/// Episodes per write (one commit each; `/ingest` takes up to 500): progress is shown per write.
const INGEST_BATCH: usize = 100;
/// Bytes of bodies per write: `/ingest` takes a request of up to 8 MiB, JSON escaping included.
const INGEST_BYTES: usize = 4 << 20;
/// The scope a local server serves (`serve org <port> --local`), and so the one its memory is in.
const LOCAL_SCOPE: &str = "org";
/// Held by a session's start while it starts a server on the directory (the client's autostart).
const START_LOCK: &str = "autostart.lock";
/// How long the import waits for a start under way, or for a server that is warming up.
const START_WAIT: Duration = Duration::from_secs(120);

/// The engine's episode id for `source` and `body` (`Episode::sourced`): the same source and text give the same
/// id, so a second import is a no-op.
pub fn episode_id(source: &str, body: &str) -> String {
    crate::Episode::sourced(source, body.as_bytes(), &[]).episode_id
}

pub async fn run(a: Args) -> Result<()> {
    let since = match &a.since {
        Some(s) => Some(time::parse(s).ok_or_else(|| {
            anyhow!("--since {s:?} isn't a date: write it as 2024-03-14 (or an RFC 3339 time)")
        })?),
        None => None,
    };
    if a.limit == Some(0) {
        bail!("--limit 0 imports nothing");
    }
    let price = a.price.as_deref().map(parse_price).transpose()?;
    if !a.path.exists() {
        bail!("{} doesn't exist", a.path.display());
    }
    let what = match a.kind {
        Kind::Chatgpt => "ChatGPT export",
        Kind::Claude => "claude.ai export",
        Kind::Gemini => "Gemini Apps activity (Google Takeout)",
        Kind::Folder => "folder of notes",
    };
    println!("Reading the {what} at {}…", a.path.display());
    let found = match a.kind {
        Kind::Chatgpt => chatgpt::read(&a.path)?,
        Kind::Claude => claude::read(&a.path)?,
        Kind::Gemini => gemini::read(&a.path)?,
        Kind::Folder => folder::read(&a.path)?,
    };
    let (items, attachments, skipped) = (found.items, found.attachments, found.skipped);
    let total = items.len();

    // Dated, then the window asked for: --since, then the newest --limit.
    let mut dated: Vec<(i64, Item)> = Vec::new();
    let mut undated = 0;
    for it in items {
        match last_time(&it) {
            Some(t) => dated.push((t, it)),
            None => undated += 1,
        }
    }
    if let Some(s) = since {
        dated.retain(|(t, _)| *t >= s);
    }
    dated.sort_by_key(|x| std::cmp::Reverse(x.0));
    if let Some(n) = a.limit {
        dated.truncate(n);
    }
    let chosen = dated.len();
    let mut episodes: Vec<Episode> = Vec::new();
    for (_, it) in &dated {
        episodes.extend(render(it));
    }
    let units = |n: usize| match a.kind {
        Kind::Folder => plural(n, "note", "notes"),
        _ => plural(n, "conversation", "conversations"),
    };
    println!(
        "  found           {}{}",
        units(total),
        attachment_words(attachments)
    );
    for (why, n) in &skipped {
        println!("  left out        {}", plural(*n, why.one, why.many));
    }
    if undated > 0 {
        println!(
            "  left out        {}",
            plural(
                undated,
                "with no date anywhere in it",
                "with no date anywhere in them"
            )
        );
    }
    if since.is_some() || a.limit.is_some() {
        println!(
            "  chosen          {}{}{}",
            units(chosen),
            a.since
                .as_ref()
                .map(|s| format!(" since {s}"))
                .unwrap_or_default(),
            a.limit
                .map(|n| format!(" (the newest {n} at most)"))
                .unwrap_or_default()
        );
    }
    if episodes.is_empty() {
        println!("Nothing to import.");
        return Ok(());
    }
    // The engine takes nothing dated more than a day ahead, and refuses the whole batch for one. A note whose
    // modification time is that far ahead (saved under a wrong clock, or touched with a future date) is dated now
    // instead, its text kept as it is, so importing it again still finds it there; the rest goes on as it is.
    let now = crate::now_micros();
    let mut ahead = 0;
    for e in episodes
        .iter_mut()
        .filter(|e| e.occurred_at > now + DAY_MICROS)
    {
        e.occurred_at = now;
        ahead += 1;
    }
    if ahead > 0 {
        println!(
            "  warning         {ahead} of them dated more than a day ahead (a wrong clock or a future modification \
             time): dated now instead"
        );
    }
    let (first, last) = (
        episodes.iter().map(|e| e.occurred_at).min().unwrap_or(0),
        episodes.iter().map(|e| e.occurred_at).max().unwrap_or(0),
    );
    let parts = episodes.len() - chosen;
    println!(
        "  episodes        {} ({} to {}{}), {} of text",
        episodes.len(),
        time::day(first),
        time::day(last),
        if parts > 0 {
            format!(
                "; {parts} more as the long ones are split in parts of up to {}k characters",
                PART_CHARS / 1000
            )
        } else {
            String::new()
        },
        human_bytes(episodes.iter().map(|e| e.body.len() as u64).sum())
    );

    let dir = resolve_dir(a.dir.as_deref())?;
    let port = local_port(a.port, &dir);
    let model = read_llm(&dir);

    if a.dry_run {
        println!("\nThe newest of them, as they would be imported:");
        let mut newest: Vec<&Episode> = episodes.iter().collect();
        newest.sort_by_key(|x| std::cmp::Reverse(x.occurred_at));
        for e in newest.iter().take(10) {
            println!(
                "  {}  {}  {}",
                time::day(e.occurred_at),
                e.source,
                one_line(&e.title, 60)
            );
        }
        if episodes.len() > 10 {
            println!("  … and {} more", episodes.len() - 10);
        }
        println!();
        cost(&episodes, model.as_ref(), price);
        println!("Dry run: nothing was written. Run it again without --dry-run to import.");
        return Ok(());
    }

    // Every episode is of a type that claims its source and reads its body, checked before anything is written.
    for (i, e) in episodes.iter().enumerate() {
        crate::episode_types::check(&as_engine(e))
            .map_err(|err| anyhow!("episode {i} ({}): {err:#}", e.source))?;
    }

    let target = Target::open(&dir, port).await?;
    // What the memory holds already: only the rest is written, and with nothing new nothing is.
    let have = target.held(&episodes).await?;
    let mut new: Vec<Episode> = episodes
        .iter()
        .filter(|e| !have.contains(&e.id))
        .cloned()
        .collect();
    println!("  already there   {} of them", episodes.len() - new.len());
    if new.is_empty() {
        println!("Nothing new: every one of them is in this memory already.");
        return Ok(());
    }
    // A changed note is a new version of its source. Move only its metadata date, after
    // checking the content-derived id, so the rendered text and id remain stable on re-import.
    if a.kind == Kind::Folder {
        for episode in &mut new {
            if let Some(previous) = target.document_time(&episode.source).await?
                && episode.occurred_at <= previous
            {
                episode.occurred_at = previous
                    .checked_add(1)
                    .ok_or_else(|| anyhow!("stored date overflow for {}", episode.source))?;
            }
        }
    }
    let estimate = cost(&new, model.as_ref(), price);
    if estimate.paid && estimate.big && !a.yes {
        if !std::io::stdin().is_terminal() {
            bail!(
                "this import costs money at your model's provider (above): run it again with --yes to go ahead, or \
                 with --since or --limit to import less"
            );
        }
        print!(
            "Import {}? [y/N] ",
            plural(new.len(), "episode", "episodes")
        );
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes" | "Yes") {
            println!("Nothing was imported.");
            return Ok(());
        }
    }

    let (added, already) = target.write(&new).await?;
    println!(
        "Imported {} into {}{}.",
        plural(added, "episode", "episodes"),
        dir.display(),
        if already > 0 {
            format!(" ({already} were there already)")
        } else {
            String::new()
        }
    );
    let when = match target {
        Target::Server { .. } => "The server reads them in the background",
        Target::Store { .. } => "The server reads them in the background once it starts",
    };
    match model.as_ref().map(|m| m.provider.as_str()) {
        None | Some("off") => println!(
            "No model is set (`off`), so nothing is learned from them: they are kept and found by search. \
             `ampup-memory service save-model {}` saves the one your environment names; the server then reads them \
             in the background.",
            dir.display()
        ),
        Some(_) => println!(
            "{when} with {} (it may take a while for many; nothing waits on it). The Studio (`ampup-memory studio`) \
             shows what it learns as it goes.",
            model.as_ref().map(Llm::words).unwrap_or_default()
        ),
    }
    Ok(())
}

/// The time an item is dated by: its last turn's (a conversation's last message), else when it was last changed
/// or started; a note's frontmatter date or mtime.
fn last_time(it: &Item) -> Option<i64> {
    match it {
        Item::Conversation(c) => c
            .turns
            .iter()
            .filter_map(|t| t.at)
            .max()
            .or(c.updated)
            .or(c.created),
        Item::Note(n) => Some(n.at),
    }
}

/// An item as the episodes it is loaded as: one, or parts of up to [`PART_CHARS`] for a long one.
fn render(it: &Item) -> Vec<Episode> {
    match it {
        Item::Conversation(c) => render_conversation(c),
        Item::Note(n) => render_note(n),
    }
}

fn render_conversation(c: &Conversation) -> Vec<Episode> {
    let created = c
        .turns
        .iter()
        .filter_map(|t| t.at)
        .min()
        .or(c.created)
        .or(c.updated);
    let last = c
        .turns
        .iter()
        .filter_map(|t| t.at)
        .max()
        .or(c.updated)
        .or(c.created)
        .unwrap_or(0);
    let when = match created {
        Some(s) if time::day(s) != time::day(last) => {
            format!("{} to {}", time::day(s), time::day(last))
        }
        _ => time::day(last),
    };
    let mut header = vec![format!("{} conversation, {when}", c.app)];
    header.extend(c.about.iter().cloned());
    let mut blocks = Vec::new();
    let mut times = Vec::new();
    let mut read = Vec::new();
    for t in &c.turns {
        let at = t.at.map(|a| format!(" ({})", time::minute(a)));
        blocks.push(format!(
            "**{}**{}: {}",
            t.who,
            at.unwrap_or_default(),
            t.text.trim()
        ));
        times.push(t.at);
        read.push(PERSON.iter().any(|p| t.who.eq_ignore_ascii_case(p)));
    }
    parts(&c.source, &c.title, &header, &blocks, &times, &read, last)
}

/// The names a conversation's own person's turns go under, as the engine reads them (`User`, or `You`).
const PERSON: [&str; 2] = ["User", "You"];

fn render_note(n: &Note) -> Vec<Episode> {
    let blocks: Vec<String> = n
        .text
        .split("\n\n")
        .map(str::trim_end)
        .filter(|p| !p.trim().is_empty())
        .map(str::to_string)
        .collect();
    let times = vec![None; blocks.len()];
    let read = vec![true; blocks.len()];
    parts(&n.source, &n.title, &n.header, &blocks, &times, &read, n.at)
}

/// `blocks` (turns, paragraphs) under a title and header, as one episode, or as parts of up to [`PART_CHARS`]
/// cut between blocks, each its own source (`<source>/part-<n>` after the first) and dated by its last block
/// with a time (else `at`). Cut from the front, so a conversation that grows changes only its last part. `read`
/// says which blocks extraction reads (a conversation's person's turns, every paragraph of a note).
fn parts(
    source: &str,
    title: &str,
    header: &[String],
    blocks: &[String],
    times: &[Option<i64>],
    read: &[bool],
    at: i64,
) -> Vec<Episode> {
    let head = |n: usize| -> String {
        let title = match n {
            1 => title.to_string(),
            n => format!("{title} (part {n})"),
        };
        let mut s = format!("# {}\n\n", one_line(&title, 200));
        for h in header {
            s.push_str(h);
            s.push('\n');
        }
        s
    };
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut start = 0;
    let mut len = head(1).len();
    for (i, b) in blocks.iter().enumerate() {
        let add = b.len() + 2;
        if i > start && len + add > PART_CHARS {
            groups.push((start, i));
            start = i;
            len = head(groups.len() + 1).len();
        }
        len += add;
    }
    groups.push((start, blocks.len()));
    let mut out = Vec::new();
    for (k, (s, e)) in groups.iter().enumerate() {
        let n = k + 1;
        let mut body = head(n);
        let mut read_chars = 0;
        for (b, r) in blocks[*s..*e].iter().zip(&read[*s..*e]) {
            body.push('\n');
            body.push_str(cut(b, PART_CHARS));
            body.push('\n');
            if *r {
                read_chars += cut(b, PART_CHARS).chars().count() as u64 + 2;
            }
        }
        // A part with nothing extraction reads costs nothing; one with something, its title too.
        if read_chars > 0 {
            read_chars += title.chars().count() as u64 + 4;
        }
        let src = match n {
            1 => source.to_string(),
            n => format!("{source}/part-{n}"),
        };
        let occurred_at = times[*s..*e].iter().flatten().max().copied().unwrap_or(at);
        out.push(Episode {
            id: episode_id(&src, &body),
            source: src,
            title: match n {
                1 => title.to_string(),
                n => format!("{title} (part {n})"),
            },
            occurred_at,
            body,
            read_chars,
        });
    }
    out
}

/// A day, in microseconds: how far ahead of now the engine takes a record's date.
const DAY_MICROS: i64 = 86_400_000_000;

/// `s` up to `n` bytes, at a character boundary.
fn cut(s: &str, n: usize) -> &str {
    if s.len() <= n {
        return s;
    }
    let mut i = n;
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    &s[..i]
}

/// `s` on one line, at most `n` characters.
pub fn one_line(s: &str, n: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(n) {
        Some((i, _)) => format!("{}…", &flat[..i]),
        None => flat,
    }
}

fn attachment_words(n: usize) -> String {
    match n {
        0 => String::new(),
        n => format!(
            ", {} (kept as references by name: their contents aren't imported)",
            plural(n, "attachment", "attachments")
        ),
    }
}

/// The model `llm.json` names.
pub struct Llm {
    pub provider: String,
    pub model: Option<String>,
    pub url: Option<String>,
    /// The CLI `command` runs (Claude Code, Codex), by its path.
    pub command: Option<String>,
}

impl Llm {
    fn words(&self) -> String {
        let mut s = match &self.command {
            Some(c) if self.provider == "command" => c.clone(),
            _ => self.provider.clone(),
        };
        if let Some(m) = &self.model {
            s += &format!(" {m}");
        }
        s
    }

    /// Whether its calls cost money: a vendor's, or an OpenAI-compatible server that isn't on this machine.
    fn paid(&self) -> bool {
        match self.provider.as_str() {
            "off" | "ollama" => false,
            _ => !self.url.as_deref().is_some_and(|u| {
                u.contains("://127.0.0.1") || u.contains("://localhost") || u.contains("://[::1]")
            }),
        }
    }
}

/// The model `llm.json` in `dir` names (never its key), where one is saved.
fn read_llm(dir: &Path) -> Option<Llm> {
    let text = std::fs::read_to_string(dir.join("llm.json")).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    Some(Llm {
        provider: s("provider")?,
        model: s("model"),
        url: s("url"),
        command: s("command"),
    })
}

/// What an import is likely to cost at the model's provider.
struct Estimate {
    paid: bool,
    big: bool,
}

/// About what extraction sends a model per episode besides its text (instructions and the catalog), and what it
/// writes back, in tokens. Rough: it says the order of magnitude, not a bill.
const PROMPT_TOKENS: u64 = 3_000;
const OUTPUT_TOKENS: u64 = 700;
/// Characters extraction reads of one episode.
const READ_CHARS: u64 = 60_000;
/// Past these, a paid import asks first.
const BIG_EPISODES: usize = 100;
const BIG_TOKENS: u64 = 1_000_000;

/// Prices per million tokens (input, output) in dollars, for models whose price is well known, as of late 2025.
/// Any other model's cost is given in tokens, or in dollars with --price.
const PRICES: &[(&str, f64, f64)] = &[
    ("gemini-2.5-flash-lite", 0.10, 0.40),
    ("gemini-2.5-flash", 0.30, 2.50),
    ("gemini-2.5-pro", 1.25, 10.0),
    ("gpt-4.1-mini", 0.40, 1.60),
    ("gpt-4.1-nano", 0.10, 0.40),
    ("gpt-4o-mini", 0.15, 0.60),
    ("claude-haiku-4-5", 1.0, 5.0),
    ("claude-sonnet-4-5", 3.0, 15.0),
];

fn parse_price(s: &str) -> Result<(f64, f64)> {
    let bad =
        || anyhow!("--price is <input>,<output> in dollars per million tokens, such as 0.30,2.50");
    let (i, o) = s.split_once(',').ok_or_else(bad)?;
    let (i, o): (f64, f64) = (
        i.trim().parse().map_err(|_| bad())?,
        o.trim().parse().map_err(|_| bad())?,
    );
    if i < 0.0 || o < 0.0 {
        return Err(bad());
    }
    Ok((i, o))
}

/// Says what reading `episodes` will take with `model`, and returns whether it costs money and is big.
fn cost(episodes: &[Episode], model: Option<&Llm>, price: Option<(f64, f64)>) -> Estimate {
    // What extraction reads: a conversation's person's turns (never the assistant's), a note whole. An episode with
    // nothing it reads (a part that is all the assistant's) costs no call.
    let read: Vec<u64> = episodes
        .iter()
        .map(|e| e.read_chars)
        .filter(|c| *c > 0)
        .collect();
    let input: u64 = read
        .iter()
        .map(|c| c.min(&READ_CHARS) / 4 + PROMPT_TOKENS)
        .sum();
    let output = read.len() as u64 * OUTPUT_TOKENS;
    let tokens = input + output;
    let big = read.len() > BIG_EPISODES || tokens > BIG_TOKENS;
    let Some(m) = model.filter(|m| m.provider != "off") else {
        println!(
            "  learning        none: no model is set (`off`), so nothing is extracted; they are kept and found by \
             search"
        );
        return Estimate { paid: false, big };
    };
    let mtok = |t: u64| match t {
        t if t >= 1_000_000 => format!("{:.1}M", t as f64 / 1e6),
        t => format!("{}k", t.div_ceil(1000)),
    };
    if m.provider == "command" {
        println!(
            "  learning        in the background with {}, signed in as you are: about {} tokens, counted against \
             your plan's usage",
            m.words(),
            mtok(tokens)
        );
        return Estimate { paid: false, big };
    }
    if !m.paid() {
        println!(
            "  learning        in the background with {} on this machine: about {} tokens, no cost",
            m.words(),
            mtok(tokens)
        );
        return Estimate { paid: false, big };
    }
    let known = price.or_else(|| {
        let name = m.model.as_deref().unwrap_or_default().to_ascii_lowercase();
        let name = name.rsplit('/').next().unwrap_or_default().to_string();
        PRICES
            .iter()
            .find(|(p, _, _)| name.starts_with(p))
            .map(|(_, i, o)| (*i, *o))
    });
    let dollars = known
        .map(|(i, o)| {
            let d = input as f64 / 1e6 * i + output as f64 / 1e6 * o;
            format!(
                ", roughly ${d:.2}{}",
                if price.is_some() { " at --price" } else { "" }
            )
        })
        .unwrap_or_else(|| {
            " (--price <in>,<out> in $ per million tokens turns that into dollars)".to_string()
        });
    println!(
        "  learning        in the background with {}, a paid provider: about {} tokens in and {} out{dollars}",
        m.words(),
        mtok(input),
        mtok(output)
    );
    Estimate { paid: true, big }
}

/// Where the episodes are written: the server that owns the directory, or, where none does, its store.
enum Target {
    /// A server owns the directory and serves it on `port`: written through its `/ingest`, as its local caller.
    Server { port: u16 },
    /// Nobody owns the directory: committed to its store here, holding it (`<dir>/.lock`, through the catalog) and
    /// the start lock, so no session starts a server on it meanwhile.
    Store {
        store: Box<Store>,
        scope: Scope,
        /// Personal identifiers are replaced before the id is made, where the directory says so for the scope.
        pii: bool,
        _start: std::fs::File,
    },
}

impl Target {
    /// The server that owns `dir`, where one does (it must answer on `port`); else `dir`'s store, opened here.
    async fn open(dir: &Path, port: u16) -> Result<Target> {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let started = Instant::now();
        loop {
            if let Some(pid) = lock_holder(dir) {
                return Target::server(dir, port, pid).await;
            }
            // Nobody owns it: the start lock first, then a second look (a start that finished between the two
            // left a server), then the directory itself.
            let Some(start) = try_take(&dir.join(START_LOCK))? else {
                if started.elapsed() > START_WAIT {
                    bail!(
                        "a server start on {} has been under way for {}s ({} is held): try again in a minute",
                        dir.display(),
                        START_WAIT.as_secs(),
                        dir.join(START_LOCK).display()
                    );
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                continue;
            };
            if lock_holder(dir).is_some() {
                continue;
            }
            println!(
                "  writing to       {} (no server owns it now)",
                dir.display()
            );
            let catalog = crate::platform::local_dir(dir).await?;
            crate::search::embed_cache::default_to(dir.join("embeddings").display().to_string());
            let store = Store::new(catalog).with_index_base(local_index(dir));
            let scope = Scope::parse(LOCAL_SCOPE)?;
            store.ensure_scope(&scope).await?;
            let pii = store.directory().await?.dir.redacts_pii(&scope);
            return Ok(Target::Store {
                store: Box::new(store),
                scope,
                pii,
                _start: start,
            });
        }
    }

    /// The server on `port`, checked to be the one `pid` (which owns `dir`) runs, waiting while it warms up.
    async fn server(dir: &Path, port: u16, pid: u32) -> Result<Target> {
        let started = Instant::now();
        loop {
            match probe(port).await {
                Answer::Ours { ready: true } => break,
                Answer::Ours { ready: false } if started.elapsed() < START_WAIT => {
                    tokio::time::sleep(Duration::from_secs(1)).await
                }
                Answer::Ours { ready: false } => bail!(
                    "the server on port {port} has been starting for {}s: try again in a minute",
                    START_WAIT.as_secs()
                ),
                _ => bail!(
                    "{} is in use by {}, which doesn't serve it on port {port}: pass --port with the port it serves on, \
                     or stop it (with nothing running on it, the import writes to the directory itself)",
                    dir.display(),
                    who(pid)
                ),
            }
        }
        // Something else answering on the port (a server of another directory) is never written to.
        if let Some(l) = listener(port)
            && pid != 0
            && l != pid
        {
            bail!(
                "the server on port {port} ({}) isn't the one that owns {} ({}): pass --port with the port that one \
                 serves on",
                who(Some(l)),
                dir.display(),
                who(Some(pid))
            );
        }
        println!(
            "  writing to       the server on port {port}, which serves {}",
            dir.display()
        );
        Ok(Target::Server { port })
    }

    /// Which of `episodes` the memory holds already, by id.
    async fn held(&self, episodes: &[Episode]) -> Result<HashSet<String>> {
        match self {
            Target::Server { port } => held(*port, episodes).await,
            Target::Store {
                store, scope, pii, ..
            } => {
                let engine: Vec<crate::Episode> = episodes
                    .iter()
                    .map(|e| redacted(as_engine(e), *pii))
                    .collect();
                // What main holds, read from its tables: this process has no state of it cached.
                let vis = store.visibility(scope, crate::MAIN).await?;
                Ok(episodes
                    .iter()
                    .zip(&engine)
                    .filter(|(_, x)| vis.acls.contains_key(&x.episode_id))
                    .map(|(e, _)| e.id.clone())
                    .collect())
            }
        }
    }

    /// The date of the current version of a document, if one is stored.
    async fn document_time(&self, source: &str) -> Result<Option<i64>> {
        match self {
            Target::Server { port } => {
                let (status, text) = post(
                    *port,
                    "/document",
                    &json!({"data": [[0, source]]}),
                    Duration::from_secs(60),
                )
                .await?;
                if status != 200 {
                    bail!(
                        "the server answered /document with {status}: {}",
                        text.trim()
                    );
                }
                let response: Value = serde_json::from_str(text.trim())
                    .context("the server's answer to /document")?;
                let row = response["data"]
                    .as_array()
                    .and_then(|rows| rows.first())
                    .ok_or_else(|| anyhow!("the server's /document answered {response}"))?;
                if row[1].is_null() {
                    return Ok(None);
                }
                let at = row[1]["occurred_at"]
                    .as_i64()
                    .ok_or_else(|| anyhow!("the server's /document answered {response}"))?;
                Ok(Some(at))
            }
            Target::Store { store, scope, .. } => Ok(store
                .document(
                    scope,
                    &crate::Principal::new(crate::server::SERVICE_PRINCIPAL, &[]),
                    source,
                    None,
                )
                .await?
                .map(|(_, at, _)| at)),
        }
    }

    /// Writes `episodes`, in batches of up to [`INGEST_BATCH`] and [`INGEST_BYTES`], saying how far it got.
    /// (added, there already).
    async fn write(&self, episodes: &[Episode]) -> Result<(usize, usize)> {
        let batches = batches(episodes);
        let total = episodes.len();
        let mut done = 0;
        for (k, batch) in batches.iter().enumerate() {
            match self {
                Target::Server { port } => ingest(*port, batch, k == 0, done, total).await?,
                Target::Store {
                    store, scope, pii, ..
                } => {
                    let engine: Vec<crate::Episode> =
                        batch.iter().map(|e| redacted(as_engine(e), *pii)).collect();
                    store
                        .commit(scope, crate::server::SERVICE_PRINCIPAL, &engine, &[])
                        .await
                        .with_context(|| {
                            format!(
                                "the import stopped: {done} of {} added before it (importing again adds only the \
                                 rest)",
                                plural(total, "episode was", "episodes were")
                            )
                        })?;
                }
            }
            done += batch.len();
            println!(
                "  [{}/{}] {done}/{} added",
                k + 1,
                batches.len(),
                plural(total, "episode", "episodes")
            );
        }
        Ok((done, 0))
    }
}

/// `episodes` in batches of up to [`INGEST_BATCH`] and [`INGEST_BYTES`] of bodies.
fn batches(episodes: &[Episode]) -> Vec<&[Episode]> {
    let mut out: Vec<&[Episode]> = Vec::new();
    let mut i = 0;
    while i < episodes.len() {
        let mut j = i;
        let mut bytes = 0;
        while j < episodes.len()
            && j - i < INGEST_BATCH
            && (j == i || bytes + episodes[j].body.len() <= INGEST_BYTES)
        {
            bytes += episodes[j].body.len();
            j += 1;
        }
        out.push(&episodes[i..j]);
        i = j;
    }
    out
}

/// An episode as the engine writes it, as `/ingest` makes it for a local server's caller: its own source's, dated
/// when it happened, readable by everyone who reads this memory (`*`, as its notes are), and a version of the
/// document its source names.
fn as_engine(e: &Episode) -> crate::Episode {
    let mut ep = crate::Episode::sourced(&e.source, e.body.as_bytes(), &[]);
    ep.occurred_at = e.occurred_at;
    ep.acl = vec!["*".to_string()];
    ep.document = Some(e.source.clone());
    ep
}

/// `ep` with credentials masked and personal identifiers replaced where `pii`, as `/ingest` stores it (and its id
/// made again from what is kept).
fn redacted(ep: crate::Episode, pii: bool) -> crate::Episode {
    let (text, found) = crate::pii::ingested(&String::from_utf8_lossy(&ep.body), pii);
    if found.total() == 0 {
        return ep;
    }
    found.count();
    let mut out = crate::Episode::sourced(&ep.source, text.as_bytes(), &[]);
    out.occurred_at = ep.occurred_at;
    out.acl = ep.acl;
    out.document = ep.document;
    out
}

/// Which of `episodes` the server on `port` holds already: `POST /episode` with their ids (it answers null for one
/// it doesn't hold; a local server's one caller reads everything).
async fn held(port: u16, episodes: &[Episode]) -> Result<HashSet<String>> {
    let mut have = HashSet::new();
    for chunk in episodes.chunks(ASK_BATCH) {
        let rows: Vec<Value> = chunk
            .iter()
            .enumerate()
            .map(|(i, e)| json!([i, e.id, null, 1]))
            .collect();
        let (status, text) = post(
            port,
            "/episode",
            &json!({ "data": rows }),
            Duration::from_secs(60),
        )
        .await?;
        if status != 200 {
            bail!(
                "the server answered /episode with {status}: {}",
                text.trim()
            );
        }
        let v: Value =
            serde_json::from_str(text.trim()).context("the server's answer to /episode")?;
        let data = v["data"]
            .as_array()
            .ok_or_else(|| anyhow!("the server's /episode answered {v}"))?;
        for row in data {
            if let (Some(i), Some(_)) = (row[0].as_u64(), row[1].as_str())
                && let Some(e) = chunk.get(i as usize)
            {
                have.insert(e.id.clone());
            }
        }
    }
    Ok(have)
}

/// Sends `batch` to the server on `port` through `/ingest`, as its local caller. A server from before its local
/// caller could ingest, or before the episode types that claim these sources, is said so on the first batch.
async fn ingest(
    port: u16,
    batch: &[Episode],
    first: bool,
    done: usize,
    total: usize,
) -> Result<()> {
    let body = json!({
        "episodes": batch
            .iter()
            .map(|e| json!({
                "source": e.source,
                "occurred_at": e.occurred_at,
                "acl": ["*"],
                "document": e.source,
                "body": e.body,
            }))
            .collect::<Vec<_>>(),
    });
    let (status, text) = post(port, "/ingest", &body, Duration::from_secs(600)).await?;
    if first && older_engine(status, &text) {
        bail!(
            "the server on port {port} is older than this import ({status}: {}): update it (the AmpUp Memory \
             installer) and restart it, or stop it and import again (with nothing running, the import writes to \
             the directory itself)",
            text.trim()
        );
    }
    if status != 200 {
        bail!(
            "the server refused the import ({status}: {}); {done} of {} added before it (importing again adds only \
             the rest)",
            text.trim(),
            plural(total, "episode was", "episodes were")
        );
    }
    Ok(())
}

/// Whether a server's answer to the first `/ingest` says it is older than this import needs: its local caller may
/// not ingest (403), or no episode type of its claims a source sent (400). Anything else is the import's error.
fn older_engine(status: u16, text: &str) -> bool {
    match status {
        403 => text.contains("can't ingest") || text.contains("ingest key"),
        400 => text.contains("of no episode type"),
        _ => false,
    }
}

/// `POST <path>` with a JSON body to the server on 127.0.0.1:`port`: its status and body, waiting up to `wait`.
async fn post(port: u16, path: &str, body: &Value, wait: Duration) -> Result<(u16, String)> {
    let client = reqwest::Client::builder()
        .timeout(wait)
        .connect_timeout(Duration::from_secs(2))
        .no_proxy()
        .build()?;
    let r = client
        .post(format!("http://127.0.0.1:{port}{path}"))
        .header("accept", "application/json")
        .json(body)
        .send()
        .await
        .with_context(|| format!("the server on port {port} doesn't answer {path}"))?;
    let status = r.status().as_u16();
    Ok((status, r.text().await.unwrap_or_default()))
}

/// The process holding `dir`'s lock (`<dir>/.lock`, which the process that owns the directory holds and writes its
/// pid into): Some(pid) while it is held (0 where the pid can't be read), None where nobody holds it.
fn lock_holder(dir: &Path) -> Option<u32> {
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join(".lock"))
        .ok()?;
    match f.try_lock() {
        Ok(()) => None,
        Err(std::fs::TryLockError::WouldBlock) => {
            let mut s = String::new();
            let _ = f.read_to_string(&mut s);
            Some(s.trim().parse().unwrap_or(0))
        }
        Err(std::fs::TryLockError::Error(_)) => None,
    }
}

/// Opens `path` and locks it: None where another process holds it.
fn try_take(path: &Path) -> Result<Option<std::fs::File>> {
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("{}", path.display()))?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// The process listening on 127.0.0.1:`port`, by `lsof`, where it can tell.
fn listener(port: u16) -> Option<u32> {
    let out = std::process::Command::new(tool("lsof"))
        .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-t"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.trim().parse().ok())
}

/// `name` where macOS and Linux keep it, else from the PATH.
fn tool(name: &str) -> PathBuf {
    for d in ["/usr/sbin", "/usr/bin", "/bin", "/sbin"] {
        let p = Path::new(d).join(name);
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from(name)
}

/// A process in words, for messages: `pid 123`, or `a process` where its pid is unknown.
fn who(pid: impl Into<Option<u32>>) -> String {
    match pid.into() {
        Some(p) if p != 0 => format!("pid {p}"),
        _ => "another process".into(),
    }
}

/// The `serve --local` directory asked for (default the data directory a session's start serves), absolute and,
/// where it exists, with symlinks resolved, as the engine resolves it.
fn resolve_dir(dir: Option<&Path>) -> Result<PathBuf> {
    let d = match dir {
        Some(d) => crate::service::data_dir(&d.to_string_lossy())?,
        None => memstore_client::local::data_dir(),
    };
    canonical(&d)
}

/// The local server's port: `--port`, else `AMPUP_MEMORY_LOCAL_PORT`, else personal mode's file in `dir`, else the
/// default, as a session's start finds it.
fn local_port(flag: Option<u16>, dir: &Path) -> u16 {
    use memstore_client::local;
    flag.or_else(|| crate::settings::LOCAL_PORT.given())
        .or_else(|| local::personal_file_in(dir).and_then(|f| f.port))
        .unwrap_or(local::PORT)
}

/// Where a local store's search index lives, as `serve --local` puts it: `index` in its directory.
fn local_index(dir: &Path) -> String {
    dir.join("index").display().to_string()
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

fn human_bytes(n: u64) -> String {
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

/// Every file of an export whose name (`/`-separated, relative) `want` accepts, with its bytes: `path` itself
/// where it is a file that isn't a zip (whatever its name), the members of a zip, the files under a folder, and the
/// members of the zips in that folder (an export that came as several zips, unpacked or not, side by side).
pub fn files_in(path: &Path, want: &dyn Fn(&str) -> bool) -> Result<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    if path.is_dir() {
        let mut names = Vec::new();
        walk(path, path, &mut names);
        names.sort();
        for n in names {
            let p = path.join(&n);
            if n.to_ascii_lowercase().ends_with(".zip") {
                zip_members(&p, &n, want, &mut out)?;
            } else if want(&n) {
                out.push((
                    n.clone(),
                    std::fs::read(&p).with_context(|| format!("{}", p.display()))?,
                ));
            }
        }
    } else if is_zip(path)? {
        let n = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        zip_members(path, &n, want, &mut out)?;
    } else {
        out.push((
            path.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            std::fs::read(path).with_context(|| format!("{}", path.display()))?,
        ));
    }
    Ok(out)
}

fn is_zip(path: &Path) -> Result<bool> {
    let mut f = std::fs::File::open(path).with_context(|| format!("{}", path.display()))?;
    let mut magic = [0u8; 4];
    let n = f.read(&mut magic)?;
    Ok(n == 4 && &magic == b"PK\x03\x04")
}

fn zip_members(
    path: &Path,
    label: &str,
    want: &dyn Fn(&str) -> bool,
    out: &mut Vec<(String, Vec<u8>)>,
) -> Result<()> {
    let f = std::fs::File::open(path).with_context(|| format!("{}", path.display()))?;
    let mut z = zip::ZipArchive::new(f)
        .with_context(|| format!("{} isn't a zip that can be read", path.display()))?;
    let mut members = Vec::new();
    for i in 0..z.len() {
        let mut m = z
            .by_index(i)
            .with_context(|| format!("member {i} of {}", path.display()))?;
        let n = m
            .name()
            .map(|n| n.to_string())
            .with_context(|| format!("member {i} of {}", path.display()))?;
        if m.is_dir() || !want(&n) {
            continue;
        }
        let mut v = Vec::new();
        m.read_to_end(&mut v)
            .with_context(|| format!("{n} in {}", path.display()))?;
        members.push((format!("{label}/{n}"), v));
    }
    members.sort_by(|x, y| x.0.cmp(&y.0));
    out.extend(members);
    Ok(())
}

pub fn walk(root: &Path, d: &Path, out: &mut Vec<String>) {
    let Ok(rd) = std::fs::read_dir(d) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            walk(root, &p, out);
        } else if ft.is_file()
            && let Ok(rel) = p.strip_prefix(root)
        {
            out.push(
                rel.components()
                    .map(|c| c.as_os_str().to_string_lossy().to_string())
                    .collect::<Vec<_>>()
                    .join("/"),
            );
        }
    }
}

/// The last path segment of a member's name.
pub fn base(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

/// A file's bytes as JSON.
pub fn read_json(bytes: &[u8], name: &str) -> Result<Value> {
    serde_json::from_slice(bytes).with_context(|| format!("{name} isn't JSON"))
}
