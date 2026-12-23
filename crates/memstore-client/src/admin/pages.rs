//! The console's pages as commands, under the names its side menu gives them: what a page lists, `list` prints (a
//! page's name alone is its `list`), and what it changes is a command beside it. Every one is an op the pages
//! themselves call; nothing is worked out here that the server doesn't say.
//!
//! JSON (`--json`, or whenever the output isn't a terminal) is the server's own rows. A table shows the columns a
//! person reads.

use std::path::PathBuf;

use anyhow::Context as _;
use base64::Engine as _;
use clap::{Args, Subcommand};
use serde_json::{Map, Value, json};

use super::saved::{self, Page};
use super::{
    Exit, Server, call, confirm, current_settings, in_editor, is_json, op, printable,
    send_settings, server, setting_keys, table, utc,
};

/// The most items `/learn` takes in one request, and a request's rows on a page of sessions.
const PAGE: usize = 200;
/// How long `import --wait` waits for the documents to be read.
const WAIT_SECS: u64 = 120;

#[derive(Args, Default)]
pub struct Overview {
    /// The days sessions are counted over (1 to 365; default 30)
    #[arg(long)]
    days: Option<u32>,
    /// Each day's sessions too
    #[arg(long)]
    daily: bool,
}

#[derive(Args)]
pub struct Search {
    /// What to look for
    #[arg(required = true)]
    query: Vec<String>,
    #[arg(long, default_value_t = 10)]
    limit: u32,
}

#[derive(Args)]
pub struct Import {
    /// Files (text, Markdown, CSV, JSON, YAML, PDF, Word) or public https pages, which the server fetches
    #[arg(required = true)]
    what: Vec<String>,
    /// Wait until each is read, and say how many facts it gave (two minutes at most)
    #[arg(long)]
    wait: bool,
}

#[derive(Args, Default)]
pub struct AdviceList {
    /// Count only the sessions of the last D days (default: all)
    #[arg(long)]
    days: Option<u32>,
    /// Only: served, unserved, held, ratified or review (its evidence doesn't back it yet)
    #[arg(long)]
    status: Option<String>,
    /// served (default), helped or recent
    #[arg(long)]
    sort: Option<String>,
    /// Only notes whose name or text holds this
    #[arg(long)]
    search: Option<String>,
    #[command(flatten)]
    page: Page,
}

#[derive(Subcommand)]
pub enum AdviceCmd {
    /// Every note, the most served first
    List(AdviceList),
    /// One note in full: its text, what it was learned from and the sessions it was served in
    Show {
        /// category/situation, as `advice list` names it
        key: String,
        #[command(flatten)]
        page: Page,
    },
    /// Hold advice back from being served (key: category/situation)
    Hold { keys: Vec<String> },
    /// Serve held advice again
    Release { keys: Vec<String> },
    /// Mark advice as checked by the admin
    Ratify { keys: Vec<String> },
    /// Rewrite advice the server learned for its own caller (on a local server, all of it): the note opens in
    /// $EDITOR, or comes from --file (markdown: `## When`, `## Steps`, `## Pitfalls`)
    Edit {
        /// category/situation, as `advice list` names it
        key: String,
        #[arg(long)]
        file: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub enum SkillsCmd {
    /// Every skill, how often it was used and how those sessions went
    List {
        /// Only those with a revision proposed
        #[arg(long)]
        proposed: bool,
    },
    /// One skill's text, use and proposed revision
    Show { name: String },
    /// Ask for a revision now, from the sessions that used it (needs a learning model)
    Review { name: String },
    /// Approve the revision proposed
    Approve { name: String },
    /// Undo a revision that was applied: the skill is served as it was imported
    Undo { name: String },
}

#[derive(Args, Default)]
pub struct FactsList {
    /// Only facts about this entity
    #[arg(long)]
    entity: Option<String>,
    /// Only facts about entities of this type
    #[arg(long = "type")]
    kind: Option<String>,
    #[arg(long)]
    predicate: Option<String>,
    /// Only facts from sources starting with this (`slack:`, `mcp:remember_memory:`)
    #[arg(long)]
    source: Option<String>,
    /// Only facts whose value or quote holds this
    #[arg(long)]
    search: Option<String>,
    /// open (still true) or ended (default: both)
    #[arg(long)]
    status: Option<String>,
    /// Only facts true since this date (YYYY-MM-DD)
    #[arg(long)]
    since: Option<String>,
    /// At most this many (default 50, 500 at most)
    #[arg(long)]
    limit: Option<u32>,
}

#[derive(Subcommand)]
pub enum FactsCmd {
    /// The facts, newest first
    List(FactsList),
    /// What the facts are about: the types, or one type's entities
    Entities {
        #[arg(name = "TYPE")]
        kind: Option<String>,
    },
    /// One entity: every fact about it, and where each came from
    Show { entity: String },
    /// State a fact yourself: `facts add "customer:acme" owner "Dana"`
    Add {
        entity: String,
        predicate: String,
        value: String,
        /// Why, kept with it
        #[arg(long)]
        note: Option<String>,
    },
    /// Take facts back by id (from `facts list`): they stop being served at once
    Retract {
        ids: Vec<String>,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Args, Default)]
pub struct EpisodesList {
    /// Only this kind of source: slack, github, memstore, otel, ...
    #[arg(long)]
    kind: Option<String>,
    /// Only sources starting with this
    #[arg(long)]
    source: Option<String>,
    /// Only records about this entity
    #[arg(long)]
    about: Option<String>,
    /// Only what happened on or after this date (YYYY-MM-DD)
    #[arg(long)]
    since: Option<String>,
    /// Only what happened before this date (YYYY-MM-DD)
    #[arg(long)]
    until: Option<String>,
    /// At most this many (default 50, 200 at most)
    #[arg(long)]
    limit: Option<u32>,
}

#[derive(Subcommand)]
pub enum EpisodesCmd {
    /// The source records the memory was given, newest first
    List(EpisodesList),
    /// One record in full, with the facts that cite it
    Show { id: String },
}

#[derive(Args, Default)]
pub struct TracesList {
    /// The last D days (default 30; model-call traces go back 30 at most)
    #[arg(long)]
    days: Option<u32>,
    /// Only sessions that ended: good, bad, unclear or open
    #[arg(long)]
    outcome: Option<String>,
    /// Only this agent's sessions (tera, claude-code, codex, ...)
    #[arg(long)]
    agent: Option<String>,
    /// Only this person's sessions
    #[arg(long)]
    person: Option<String>,
    /// Only sessions a person or a script started
    #[arg(long)]
    by: Option<String>,
    /// Only those whose title, repository or topic holds this
    #[arg(long)]
    search: Option<String>,
    /// session (an agent's conversations) or model (OpenTelemetry model calls); default: both
    #[arg(long = "type")]
    kind: Option<String>,
    /// At most this many (default 50)
    #[arg(long)]
    limit: Option<u32>,
    #[command(flatten)]
    page: Page,
}

#[derive(Subcommand)]
pub enum TracesCmd {
    /// Agents' sessions and model-call traces, newest first
    List(TracesList),
    /// One session's conversation and what memory gave it, or one model-call trace's spans
    Show {
        id: String,
        #[command(flatten)]
        page: Page,
    },
    /// Grade a session: advice is learned from what went well and what didn't
    Review {
        id: String,
        #[arg(long, conflicts_with = "bad")]
        good: bool,
        #[arg(long)]
        bad: bool,
        /// What went wrong, or right
        #[arg(long)]
        reason: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum ReviewCmd {
    /// Facts that contradict each other
    Conflicts {
        #[command(subcommand)]
        what: Option<ConflictsCmd>,
    },
    /// What background consolidation (dreaming) changed or waits to change
    Dream {
        #[command(subcommand)]
        what: Option<DreamCmd>,
    },
    /// Changes to owned entities waiting for a decision
    Proposals {
        #[command(subcommand)]
        what: Option<ProposalsCmd>,
    },
}

#[derive(Subcommand)]
pub enum ConflictsCmd {
    /// Settle two contradicting facts: keep one, or replace both with a value
    Resolve {
        a: String,
        b: String,
        /// The fact to keep
        #[arg(long, conflicts_with = "value")]
        keep: Option<String>,
        /// The value that replaces both
        #[arg(long)]
        value: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum DreamCmd {
    /// Apply a decision that waits
    Apply { id: String },
    /// Undo an applied decision
    Undo { id: String },
    /// Dismiss a decision that waits
    Dismiss { id: String },
    /// Run consolidation now
    Now,
}

#[derive(Subcommand)]
pub enum ProposalsCmd {
    /// What a proposal changes
    Show { id: String },
    Approve {
        id: String,
        #[arg(long)]
        note: Option<String>,
    },
    Reject {
        id: String,
        #[arg(long)]
        note: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum ContextCmd {
    /// The context as it is, and any change proposed
    Show,
    /// Edit it in $EDITOR, or take it from --file (markdown; an empty file unsets it)
    Edit {
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Its earlier versions
    History,
    /// Approve the change proposed, as it is or as --file says
    Approve {
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Reject the change proposed
    Reject,
}

#[derive(Subcommand)]
pub enum ModelsCmd {
    /// Each job and the model set for it
    List,
    /// Set a job's model, by the name your model gateway knows: `models set extract=glm-5.3-flash`
    Set {
        #[arg(required = true)]
        pairs: Vec<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Put jobs back on the server's own model
    Reset {
        #[arg(required = true)]
        jobs: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum AboutCmd {
    Show,
    /// Your name, what agents call you, and your work ("" clears one)
    Set {
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        call_me: Option<String>,
        #[arg(long)]
        work: Option<String>,
    },
    /// Add a line your agents should know
    Add {
        text: String,
    },
    /// Forget a line, by its number in `about show`
    Forget {
        line: usize,
        #[arg(long)]
        yes: bool,
    },
}

/// Prints `v` as JSON, or with `human` at a terminal.
fn show(v: &Value, as_json: bool, human: impl Fn(&Value)) {
    match is_json(as_json) {
        true => println!("{}", serde_json::to_string_pretty(v).unwrap_or_default()),
        false => human(v),
    }
}

fn arr(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

/// Text of many lines as a terminal may show it: its line breaks kept, everything else a server could hide cleaned.
fn lines(s: &str) -> String {
    s.lines().map(printable).collect::<Vec<_>>().join("\n")
}

fn when(v: &Value) -> String {
    v.as_i64()
        .map_or("-".into(), |t| format!("{} UTC", utc(t / 1_000_000)))
}

/// A server's rows as a table's: each column's name and where in the row its value is (`/a/b`).
fn rows(from: &[Value], cols: &[(&str, &str)]) -> Value {
    from.iter()
        .map(|r| {
            Value::Object(
                cols.iter()
                    .map(|(c, at)| (c.to_string(), r.pointer(at).cloned().unwrap_or_default()))
                    .collect(),
            )
        })
        .collect()
}

fn print_rows(from: &[Value], cols: &[(&str, &str)]) {
    let names: Vec<&str> = cols.iter().map(|(c, _)| *c).collect();
    table(&rows(from, cols), &names);
}

/// A JSON object of the filters given: those left out are the server's defaults.
fn given(pairs: Vec<(&str, Value)>) -> Value {
    Value::Object(
        pairs
            .into_iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

fn one_of(what: &str, v: &str, allowed: &[&str]) -> Result<(), Exit> {
    match allowed.contains(&v) {
        true => Ok(()),
        false => Err(Exit(
            2,
            format!("{what} is one of {}, not {v:?}", allowed.join(", ")),
        )),
    }
}

/// Whether the memory shows its people's activity: with that setting off the server refuses its admins the sessions
/// and what is counted from them.
async fn shows_activity(s: &Server) -> Result<bool, Exit> {
    Ok(current_settings(s).await?.get("activity") != Some(&json!(false)))
}

const HIDDEN: &str = "hidden: the activity setting is off (`admin settings set activity=true`)";

pub async fn overview(o: Overview, as_json: bool) -> Result<(), Exit> {
    let s = server()?;
    let days = o.days.unwrap_or(30);
    let shown = shows_activity(&s).await?;
    let held = op(&s, "admin", "show", json!({})).await?;
    let home = op(&s, "browse", "home", json!({})).await?;
    let facts = op(&s, "browse", "facts", json!({"limit": 1})).await?;
    let notes = op(
        &s,
        "browse",
        "lessons",
        json!({"as_usage": true, "light": true, "days": days}),
    )
    .await?;
    let sessions = match shown {
        true => {
            op(
                &s,
                "browse",
                "agent_sessions",
                json!({"whose": "all", "days": days, "limit": 1}),
            )
            .await?
        }
        false => Value::Null,
    };
    let served: u64 = arr(&notes["lessons"])
        .iter()
        .filter_map(|n| n["served_in"]["sessions"].as_u64())
        .sum();
    let mut v = json!({
        "days": days,
        "episodes": held["usage"]["episodes"],
        "facts": facts["count"],
        "entities": home["counts"]["entities"],
        "advice": notes["count"],
        "advice_served": if shown { json!(served) } else { Value::Null },
        "sessions": sessions["totals"]["sessions"],
        "went_well": sessions["totals"]["went_well"],
        "with_outcome": sessions["totals"]["with_outcome"],
        "model_tokens": held["usage"]["model_tokens"],
        "month": held["usage"]["month"],
        "waiting": {
            "conflicts": home["conflicts"],
            "dream": home["dream"]["counts"]["waiting"],
            "proposals": home["proposals"]["pending"],
            "advice": home["advice"]["waiting"],
        },
        "activity_shown": shown,
    });
    if o.daily {
        v["by_day"] = sessions["by_day"].clone();
    }
    show(&v, as_json, |v| {
        let line = |name: &str, x: String| println!("{name:<22}{x}");
        line("Episodes", v["episodes"].to_string());
        line(
            "Facts",
            format!("{} about {} entities", v["facts"], v["entities"]),
        );
        line("Advice notes", v["advice"].to_string());
        line(
            "Model tokens",
            format!("{} ({})", v["model_tokens"], text(&v["month"])),
        );
        println!("\nLast {days} days");
        if shown {
            line("  Sessions", v["sessions"].to_string());
            line(
                "  Went well",
                format!("{} of {} graded", v["went_well"], v["with_outcome"]),
            );
            line("  Served advice", format!("{served} times"));
        } else {
            println!("  Sessions are {HIDDEN}");
        }
        println!("\nWaiting for you");
        for (name, k) in [
            ("  Conflicts", "conflicts"),
            ("  Dream decisions", "dream"),
            ("  Proposals", "proposals"),
            ("  Advice", "advice"),
        ] {
            line(name, v["waiting"][k].to_string());
        }
        if o.daily && shown {
            println!();
            print_rows(
                arr(&v["by_day"]),
                &[
                    ("day", "/day"),
                    ("sessions", "/sessions"),
                    ("went_well", "/went_well"),
                    ("with_outcome", "/with_outcome"),
                ],
            );
        }
    });
    Ok(())
}

pub async fn search(q: Search, as_json: bool) -> Result<(), Exit> {
    let s = server()?;
    let query = q.query.join(" ");
    let v = call(&s, "/search", &json!({"calls": [[query, q.limit, -1]]})).await?;
    let v = v["replies"][0].clone();
    if let Some(e) = v["error"].as_str() {
        return Err(Exit(1, e.to_string()));
    }
    show(&v, as_json, |v| {
        // `named`: what the query names outright, then the passages that match, once each.
        let mut seen = std::collections::HashSet::new();
        let found: Vec<Value> = arr(&v["named"])
            .iter()
            .chain(arr(&v["passages"]))
            .filter(|p| seen.insert(p["episode_id"].to_string()))
            .take(q.limit as usize)
            .cloned()
            .collect();
        let hits = arr(&v["hits"]);
        if !hits.is_empty() {
            print_rows(
                hits,
                &[
                    ("entity", "/entity"),
                    ("predicate", "/predicate"),
                    ("value", "/value"),
                    ("fact_id", "/fact_id"),
                ],
            );
            println!();
        }
        print_rows(
            &found,
            &[
                ("kind", "/kind"),
                ("title", "/title"),
                ("occurred_at", "/occurred_at"),
                ("episode_id", "/episode_id"),
            ],
        );
    });
    Ok(())
}

/// A file or a page as `/learn` takes it: text as it is, anything else as base64 (a PDF, a Word file).
fn item(what: &str) -> Result<Value, Exit> {
    let lower = what.to_ascii_lowercase();
    if lower.starts_with("https://") {
        return Ok(json!({"kind": "url", "url": what}));
    }
    if lower.starts_with("http://") {
        return Err(Exit(2, format!("{what}: only https pages are fetched")));
    }
    let path = std::path::Path::new(what);
    let bytes = std::fs::read(path).with_context(|| format!("read {what}"))?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| what.to_string());
    Ok(match String::from_utf8(bytes) {
        Ok(t) if !lower.ends_with(".pdf") => json!({"kind": "file", "name": name, "text": t}),
        Ok(t) => json!({"kind": "file", "name": name,
                        "base64": base64::engine::general_purpose::STANDARD.encode(t)}),
        Err(e) => json!({"kind": "file", "name": name,
                         "base64": base64::engine::general_purpose::STANDARD.encode(e.as_bytes())}),
    })
}

pub async fn import(i: Import, as_json: bool) -> Result<(), Exit> {
    // Every file is read before anything is sent: a name mistyped sends nothing.
    let items: Vec<Value> = i.what.iter().map(|w| item(w)).collect::<Result<_, _>>()?;
    let s = server()?;
    let (mut added, mut refused, mut extraction) = (vec![], vec![], Value::Null);
    // One a request: a request's size is capped, and a large file takes most of it.
    for it in items {
        let v = call(&s, "/learn", &json!({"items": [it], "for": "team"})).await?;
        added.extend(arr(&v["added"]).iter().cloned());
        refused.extend(arr(&v["refused"]).iter().cloned());
        extraction = v["extraction"].clone();
    }
    if i.wait && extraction != "none" && !added.is_empty() {
        let ids: Vec<Value> = added.iter().map(|a| a["episode_id"].clone()).collect();
        let started = std::time::Instant::now();
        loop {
            let mut left = false;
            for part in ids.chunks(50) {
                let v = call(&s, "/learn/status", &json!({"episode_ids": part})).await?;
                for it in arr(&v["items"]) {
                    left |= it["status"] == "pending";
                    if let Some(a) = added
                        .iter_mut()
                        .find(|a| a["episode_id"] == it["episode_id"])
                    {
                        a["status"] = it["status"].clone();
                        a["facts"] = json!(arr(&it["facts"]).len());
                    }
                }
            }
            if !left || started.elapsed().as_secs() >= WAIT_SECS {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        }
    }
    let v = json!({"added": added, "refused": refused, "extraction": extraction});
    show(&v, as_json, |v| {
        if !added.is_empty() {
            let mut cols = vec![("name", "/name"), ("new", "/new")];
            if i.wait {
                cols.extend([("status", "/status"), ("facts", "/facts")]);
            }
            cols.push(("episode_id", "/episode_id"));
            print_rows(arr(&v["added"]), &cols);
        }
        if v["extraction"] == "none" && !added.is_empty() {
            println!(
                "Kept and searchable. No model is set on this server, so no facts are read from them."
            );
        }
    });
    if !refused.is_empty() {
        let why: Vec<String> = refused
            .iter()
            .map(|r| {
                format!(
                    "{}: {}",
                    r["name"].as_str().unwrap_or("item"),
                    r["reason"].as_str().unwrap_or("refused")
                )
            })
            .collect();
        return Err(Exit(2, why.join("; ")));
    }
    Ok(())
}

/// `category/situation`, as `advice list` names a note.
fn advice_key(key: &str) -> Result<(String, String), Exit> {
    match key.split_once('/') {
        Some((c, s)) if !c.trim().is_empty() && !s.trim().is_empty() => {
            Ok((c.trim().into(), s.trim().into()))
        }
        _ => Err(Exit(2, format!("{key:?} is not category/situation"))),
    }
}

/// The note `key` names, in full: its own key on the server says whose it is, which a person needn't type.
async fn note(s: &Server, key: &str) -> Result<Value, Exit> {
    let (category, situation) = advice_key(key)?;
    let all = op(
        s,
        "browse",
        "lessons",
        json!({"as_usage": true, "light": true}),
    )
    .await?;
    let found = arr(&all["lessons"])
        .iter()
        .find(|n| n["category"] == category.as_str() && n["situation"] == situation.as_str())
        .ok_or_else(|| {
            Exit(
                4,
                format!("no advice {key:?} (`admin advice list` names them)"),
            )
        })?;
    let v = op(
        s,
        "browse",
        "lessons",
        json!({"as_usage": true, "key": found["key"], "limit": 50}),
    )
    .await?;
    v["lessons"]
        .get(0)
        .cloned()
        .ok_or_else(|| Exit(4, format!("no advice {key:?}")))
}

/// `category/situation` beside a note's own fields: what every command here takes.
fn named(mut n: Value) -> Value {
    n["name"] = json!(format!(
        "{}/{}",
        text(&n["category"]),
        text(&n["situation"])
    ));
    n
}

pub async fn advice(cmd: Option<AdviceCmd>, as_json: bool) -> Result<(), Exit> {
    match cmd.unwrap_or(AdviceCmd::List(AdviceList::default())) {
        AdviceCmd::List(l) => {
            let sort = l.sort.as_deref().unwrap_or("served");
            one_of("--sort", sort, &["served", "helped", "recent"])?;
            if let Some(st) = &l.status {
                one_of(
                    "--status",
                    st,
                    &["served", "unserved", "held", "ratified", "review"],
                )?;
            }
            let s = server()?;
            if l.page.asked() {
                if l.status.is_some() || l.sort.is_some() || l.search.is_some() {
                    return Err(Exit(
                        2,
                        "the page holds every note, and sorts, filters and searches them itself: leave out --status, --sort and --search".into(),
                    ));
                }
                return l.page.give(&s, saved::advice_list(&s, l.days).await?).await;
            }
            let mut body = json!({"as_usage": true});
            if let Some(d) = l.days {
                body["days"] = json!(d);
            }
            let v = op(&s, "browse", "lessons", body).await?;
            let sessions = |n: &Value| n["served_in"]["sessions"].as_u64().unwrap_or(0);
            let needle = l.search.as_deref().unwrap_or_default().to_lowercase();
            let mut notes: Vec<Value> = arr(&v["lessons"])
                .iter()
                .cloned()
                .map(named)
                .filter(|n| match l.status.as_deref() {
                    Some("served") => sessions(n) > 0,
                    Some("unserved") => sessions(n) == 0,
                    Some("held") => n["status"] == "held",
                    Some("ratified") => n["ratified"] == true,
                    Some("review") => !n["needs_backing"].is_null(),
                    _ => true,
                })
                .filter(|n| {
                    needle.is_empty()
                        || ["name", "title", "when", "lesson"]
                            .iter()
                            .any(|k| text(&n[*k]).to_lowercase().contains(&needle))
                })
                .collect();
            notes.sort_by_key(|n| {
                let recent = n["learned_at"].as_i64().unwrap_or(0);
                std::cmp::Reverse(match sort {
                    "recent" => (recent, 0),
                    "helped" => (n["served_in"]["helped"].as_i64().unwrap_or(0), recent),
                    _ => (sessions(n) as i64, recent),
                })
            });
            show(&Value::Array(notes), as_json, |v| {
                print_rows(
                    arr(v),
                    &[
                        ("name", "/name"),
                        ("served", "/served_in/sessions"),
                        ("helped", "/served_in/helped"),
                        ("status", "/status"),
                        ("ratified", "/ratified"),
                        ("learned_at", "/learned_at"),
                    ],
                )
            });
        }
        AdviceCmd::Show { key, page } => {
            let s = server()?;
            if page.asked() {
                let n = note(&s, &key).await?;
                return page.give(&s, saved::advice_note(&s, &n).await?).await;
            }
            let n = named(note(&s, &key).await?);
            show(&n, as_json, |n| {
                println!("{}", printable(text(&n["title"])));
                println!("Name       {}", printable(text(&n["name"])));
                println!("Use when   {}", printable(text(&n["when"])));
                println!(
                    "Status     {}{}",
                    text(&n["status"]),
                    if n["ratified"] == true {
                        ", ratified"
                    } else {
                        ""
                    }
                );
                println!("Learned    {}", when(&n["learned_at"]));
                if let Some(l) = n["written_by"]["label"].as_str() {
                    println!("Written    by an admin ({})", printable(l));
                }
                println!("\n{}\n", lines(text(&n["lesson"])));
                let f = &n["learned_from"];
                println!(
                    "Learned from {} runs: {} right, {} wrong",
                    f["runs"], f["right"], f["wrong"]
                );
                if !arr(&f["trail"]).is_empty() {
                    print_rows(
                        arr(&f["trail"]),
                        &[
                            ("at", "/at"),
                            ("outcome", "/outcome"),
                            ("question", "/question"),
                            ("id", "/id"),
                        ],
                    );
                }
                let d = &n["served_in"];
                println!(
                    "\nServed in {} sessions, helped in {}",
                    d["sessions"], d["helped"]
                );
                if !arr(&d["trail"]).is_empty() {
                    print_rows(
                        arr(&d["trail"]),
                        &[
                            ("at", "/at"),
                            ("outcome", "/outcome"),
                            ("helped", "/helped"),
                            ("question", "/question"),
                            ("id", "/id"),
                        ],
                    );
                }
            });
        }
        AdviceCmd::Edit { key, file } => {
            let (category, situation) = advice_key(&key)?;
            let s = server()?;
            let now = text(&note(&s, &key).await?["lesson"]).to_string();
            let new = match file {
                Some(f) => {
                    std::fs::read_to_string(&f).with_context(|| format!("read {}", f.display()))?
                }
                None => in_editor("advice.md", &now)?,
            };
            if new == now {
                println!("No change.");
                return Ok(());
            }
            let v = op(
                &s,
                "admin",
                "edit_own_advice",
                json!({"category": category, "situation": situation, "note": new}),
            )
            .await?;
            show(&v, as_json, |_| println!("Saved {key}."));
        }
        AdviceCmd::Hold { keys } => {
            mark(keys, "hold_advice", json!({"hold": true}), as_json).await?
        }
        AdviceCmd::Release { keys } => {
            mark(keys, "hold_advice", json!({"hold": false}), as_json).await?
        }
        AdviceCmd::Ratify { keys } => {
            mark(keys, "ratify_advice", json!({"ratify": true}), as_json).await?
        }
    }
    Ok(())
}

async fn mark(keys: Vec<String>, o: &str, mut body: Value, as_json: bool) -> Result<(), Exit> {
    if keys.is_empty() {
        return Err(Exit(2, "name the advice as category/situation".into()));
    }
    let s = server()?;
    body["keys"] = json!(keys);
    let v = op(&s, "admin", o, body).await?;
    done(&v, as_json, "Done.");
    Ok(())
}

/// What a change answered: a word at a terminal, the answer itself as JSON.
fn done(v: &Value, as_json: bool, word: &str) {
    show(v, as_json, |v| {
        println!("{word}");
        if let Some(a) = v["applies"].as_str() {
            println!("{}", printable(a));
        }
    });
}

pub async fn skills(cmd: Option<SkillsCmd>, as_json: bool) -> Result<(), Exit> {
    let s = server()?;
    // A skill's key, from its key or its name.
    let key = async |name: &str| -> Result<Value, Exit> {
        let v = call(&s, "/skills/review", &json!({"op": "list"})).await?;
        let all = arr(&v["skills"]);
        if let Some(k) = all.iter().find(|k| k["key"] == name) {
            return Ok(k["key"].clone());
        }
        let same: Vec<&Value> = all.iter().filter(|k| k["name"] == name).collect();
        match same[..] {
            [one] => Ok(one["key"].clone()),
            [] => Err(Exit(
                4,
                format!("no skill {name:?} (`admin skills list` names them)"),
            )),
            _ => Err(Exit(
                2,
                format!(
                    "{name:?} is more than one skill: name it by its key, {}",
                    same.iter()
                        .map(|k| text(&k["key"]))
                        .collect::<Vec<_>>()
                        .join(" or ")
                ),
            )),
        }
    };
    let (o, name, word) = match cmd.unwrap_or(SkillsCmd::List { proposed: false }) {
        SkillsCmd::List { proposed } => {
            let mut body = json!({"op": "list"});
            if proposed {
                body["proposed"] = json!(true);
            }
            let v = call(&s, "/skills/review", &body).await?;
            show(&v["skills"], as_json, |v| {
                print_rows(
                    arr(v),
                    &[
                        ("name", "/name"),
                        ("origin", "/origin"),
                        ("uses", "/graded/uses"),
                        ("went_well", "/graded/succeeded"),
                        ("failed", "/graded/failed"),
                        ("revision", "/proposal/status"),
                        ("description", "/description"),
                    ],
                )
            });
            return Ok(());
        }
        SkillsCmd::Show { name } => {
            let body = json!({"op": "get", "skill": key(&name).await?});
            let v = call(&s, "/skills/review", &body).await?;
            show(&v, as_json, |v| {
                println!("{} ({})", printable(text(&v["name"])), text(&v["origin"]));
                println!("{}", printable(text(&v["description"])));
                println!(
                    "Used in {} sessions: {} went well, {} failed",
                    v["graded"]["uses"], v["graded"]["succeeded"], v["graded"]["failed"]
                );
                println!("\n{}", lines(text(&v["body"])));
                if !v["proposal"].is_null() {
                    println!(
                        "\nA revision is proposed: --json shows it, `skills approve` applies it."
                    );
                }
            });
            return Ok(());
        }
        SkillsCmd::Review { name } => (
            "review",
            name,
            "Reviewed: `skills show` says what it proposes.",
        ),
        SkillsCmd::Approve { name } => ("approve", name, "Approved."),
        SkillsCmd::Undo { name } => ("undo", name, "Undone."),
    };
    let body = json!({"op": o, "skill": key(&name).await?});
    let v = call(&s, "/skills/review", &body).await?;
    done(&v, as_json, word);
    Ok(())
}

/// An entity's place in the memory's tree: `deal:42` is `entities/deal/42`, and a name with no type is under `_`.
async fn entity_path(s: &Server, entity: &str) -> Result<Value, Exit> {
    if let Some((t, k)) = entity.split_once(':') {
        let v = op(s, "browse", "ls", json!({"path": ["entities"]})).await?;
        if arr(&v["children"]).iter().any(|c| c["name"] == t) {
            return Ok(json!(["entities", t, k]));
        }
    }
    Ok(json!(["entities", "_", entity]))
}

const FACT_COLS: [(&str, &str); 5] = [
    ("entity", "/entity"),
    ("predicate", "/predicate"),
    ("value", "/value"),
    ("valid_from", "/valid_from"),
    ("fact_id", "/fact_id"),
];

pub async fn facts(cmd: Option<FactsCmd>, as_json: bool) -> Result<(), Exit> {
    match cmd.unwrap_or(FactsCmd::List(FactsList::default())) {
        FactsCmd::List(l) => {
            if let Some(st) = &l.status {
                one_of("--status", st, &["open", "ended", "any"])?;
            }
            let body = given(vec![
                ("entity", json!(l.entity)),
                ("entity_type", json!(l.kind)),
                ("predicate", json!(l.predicate)),
                ("source", json!(l.source)),
                ("text", json!(l.search)),
                ("status", json!(l.status)),
                (
                    "valid_from",
                    l.since.map_or(Value::Null, |d| json!({"gte": d})),
                ),
                ("limit", json!(l.limit)),
            ]);
            let s = server()?;
            let v = op(&s, "browse", "facts", body).await?;
            show(&v["facts"], as_json, |v| print_rows(arr(v), &FACT_COLS));
            more(arr(&v["facts"]).len(), &v["count"]);
        }
        FactsCmd::Entities { kind } => {
            let s = server()?;
            let path = match &kind {
                Some(k) => json!(["entities", k]),
                None => json!(["entities"]),
            };
            let v = op(&s, "browse", "ls", json!({"path": path, "limit": 1000})).await?;
            show(&v["children"], as_json, |v| match &kind {
                Some(_) => print_rows(
                    arr(v),
                    &[
                        ("entity", "/entity"),
                        ("facts", "/count"),
                        ("title", "/title"),
                    ],
                ),
                None => print_rows(
                    arr(v),
                    &[
                        ("type", "/name"),
                        ("entities", "/count"),
                        ("facts", "/facts"),
                    ],
                ),
            });
        }
        FactsCmd::Show { entity } => {
            let s = server()?;
            let path = entity_path(&s, &entity).await?;
            let v = op(&s, "browse", "entity", json!({"path": path})).await?;
            show(&v, as_json, |v| {
                println!("{}", printable(text(&v["entity"])));
                print_rows(
                    arr(&v["facts"]),
                    &[
                        ("predicate", "/predicate"),
                        ("value", "/value"),
                        ("valid_from", "/valid_from"),
                        ("valid_to", "/valid_to"),
                        ("said_by", "/said_by"),
                        ("fact_id", "/fact_id"),
                    ],
                );
                println!("\nSources");
                let from: Vec<Value> = v["episodes"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(id, e)| {
                        let mut e = e.clone();
                        e["episode_id"] = json!(id);
                        e
                    })
                    .collect();
                print_rows(
                    &from,
                    &[
                        ("title", "/title"),
                        ("occurred_at", "/occurred_at"),
                        ("episode_id", "/episode_id"),
                    ],
                );
            });
        }
        FactsCmd::Add {
            entity,
            predicate,
            value,
            note,
        } => {
            let s = server()?;
            let v = op(
                &s,
                "admin",
                "add_fact",
                given(vec![
                    ("entity", json!(entity)),
                    ("predicate", json!(predicate)),
                    ("value", json!(value)),
                    ("note", json!(note)),
                ]),
            )
            .await?;
            done(&v, as_json, "Added.");
        }
        FactsCmd::Retract { ids, reason, yes } => {
            if ids.is_empty() {
                return Err(Exit(2, "name the facts to retract by id".into()));
            }
            confirm(
                yes,
                &format!(
                    "Retract {} fact(s)? They stop being served at once.",
                    ids.len()
                ),
            )?;
            let s = server()?;
            let v = op(
                &s,
                "admin",
                "retract_facts",
                json!({"fact_ids": ids, "reason": reason}),
            )
            .await?;
            show(&v, as_json, |v| {
                println!(
                    "Retracted {}, already gone {}, unknown {}",
                    arr(&v["retracted"]).len(),
                    arr(&v["already_gone"]).len(),
                    arr(&v["unknown"]).len()
                )
            });
        }
    }
    Ok(())
}

/// Says a list was cut, on standard error (a script's rows stay rows), so its end isn't taken for the last of it.
fn more(shown: usize, count: &Value) {
    if let Some(n) = count.as_u64().filter(|n| *n > shown as u64) {
        eprintln!("{shown} of {n}: narrow it, or --limit shows more.");
    }
}

pub async fn episodes(cmd: Option<EpisodesCmd>, as_json: bool) -> Result<(), Exit> {
    let s = server()?;
    match cmd.unwrap_or(EpisodesCmd::List(EpisodesList::default())) {
        EpisodesCmd::List(l) => {
            let occurred = given(vec![("gte", json!(l.since)), ("lt", json!(l.until))]);
            let body = given(vec![
                ("kind", json!(l.kind)),
                ("source", json!(l.source)),
                ("about", json!(l.about)),
                (
                    "occurred",
                    match occurred.as_object().is_some_and(Map::is_empty) {
                        true => Value::Null,
                        false => occurred,
                    },
                ),
                ("limit", json!(l.limit)),
            ]);
            let v = op(&s, "browse", "episodes", body).await?;
            show(&v["episodes"], as_json, |v| {
                print_rows(
                    arr(v),
                    &[
                        ("occurred_at", "/occurred_at"),
                        ("kind", "/kind"),
                        ("title", "/title"),
                        ("facts", "/facts"),
                        ("episode_id", "/episode_id"),
                    ],
                )
            });
            more(arr(&v["episodes"]).len(), &v["count"]);
        }
        EpisodesCmd::Show { id } => {
            let v = op(&s, "browse", "episode", json!({"id": id})).await?;
            show(&v, as_json, |v| {
                println!("{}", printable(text(&v["title"])));
                println!("Source    {}", printable(text(&v["source"])));
                println!("Happened  {}", when(&v["occurred_at"]));
                println!("\n{}", lines(text(&v["body"])));
                if v["truncated"] == true {
                    println!("(cut here: the record is longer)");
                }
                if !arr(&v["facts"]).is_empty() {
                    println!("\nFacts from it");
                    print_rows(arr(&v["facts"]), &FACT_COLS);
                }
            });
        }
    }
    Ok(())
}

/// Whether an id is a model-call trace's (OpenTelemetry: 32 hex digits), not a session's.
fn is_model_trace(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

pub async fn traces(cmd: Option<TracesCmd>, as_json: bool) -> Result<(), Exit> {
    match cmd.unwrap_or(TracesCmd::List(TracesList::default())) {
        TracesCmd::List(l) => list_traces(l, as_json).await,
        TracesCmd::Show { id, page } if page.asked() => {
            let s = server()?;
            let data = match is_model_trace(&id) {
                true => saved::model_trace(&s, &id).await?,
                false => saved::session(&s, &id).await?,
            };
            page.give(&s, data).await
        }
        TracesCmd::Show { id, .. } if is_model_trace(&id) => {
            let s = server()?;
            let v = op(&s, "browse", "otel_trace", json!({"trace_id": id})).await?;
            show(&v, as_json, |v| {
                println!("Model-call trace {}", printable(&id));
                let spans: Vec<Value> = arr(&v["spans"]).iter().map(span).collect();
                table(
                    &Value::Array(spans),
                    &[
                        "name",
                        "ms",
                        "model",
                        "input_tokens",
                        "output_tokens",
                        "status",
                    ],
                );
                println!("\n--json has every span's attributes.");
            });
            Ok(())
        }
        TracesCmd::Show { id, .. } => {
            let s = server()?;
            let v = op(&s, "admin", "conversation", json!({"id": id, "full": true})).await?;
            show(&v, as_json, |v| {
                let x = &v["session"];
                println!("{}", printable(text(&v["question"])));
                println!(
                    "Agent     {}",
                    printable(x["harness"].as_str().unwrap_or("-"))
                );
                println!("By        {}", printable(text(&v["user"])));
                println!("Started   {}", when(&v["asked_at"]));
                println!("Ended     {}", when(&x["ended_at"]));
                println!("Outcome   {}", outcome(&v["outcome"]));
                if let Some(g) = v["reward"].as_f64().filter(|g| *g != 0.0) {
                    println!(
                        "Graded    {}{}",
                        if g > 0.0 { "good" } else { "bad" },
                        v["reward_reason"]
                            .as_str()
                            .map_or(String::new(), |r| format!(" ({})", printable(r)))
                    );
                }
                if !arr(&x["served"]).is_empty() {
                    println!("\nAdvice it was given");
                    for a in arr(&x["served"]) {
                        println!("- {}", printable(a.as_str().unwrap_or(&a.to_string())));
                    }
                }
                println!("\n{}", lines(text(&v["transcript_text"])));
                if v["transcript_cut"] == true {
                    println!("(cut here: the conversation is longer)");
                }
            });
            Ok(())
        }
        TracesCmd::Review {
            id,
            good,
            bad,
            reason,
        } => {
            if good == bad {
                return Err(Exit(2, "say how it went: --good or --bad".into()));
            }
            if is_model_trace(&id) {
                return Err(Exit(
                    2,
                    "only an agent's session is graded here, not a model-call trace".into(),
                ));
            }
            let s = server()?;
            let v = op(
                &s,
                "admin",
                "review_conversation",
                given(vec![
                    ("id", json!(id)),
                    ("reward", json!(if good { 1 } else { -1 })),
                    ("reason", json!(reason)),
                ]),
            )
            .await?;
            done(
                &v,
                as_json,
                match good {
                    true => {
                        "Marked good: learning advice counts it. The session's own outcome stays as it was."
                    }
                    false => {
                        "Marked bad: learning advice counts it. The session's own outcome stays as it was."
                    }
                },
            );
            Ok(())
        }
    }
}

/// How a session went, in the words `--outcome` takes.
fn outcome(v: &Value) -> &'static str {
    match v.as_str() {
        Some("went_well" | "good" | "right" | "success") => "good",
        Some("went_wrong" | "bad" | "wrong" | "failure") => "bad",
        Some("running") => "open",
        _ => "unclear",
    }
}

/// One span of a model-call trace as a row: OTLP's attributes are a list of `{key, value: {type: value}}`.
fn span(s: &Value) -> Value {
    let s = &s["span"];
    let attr = |k: &str| {
        arr(&s["attributes"])
            .iter()
            .find(|a| a["key"] == k)
            .and_then(|a| a["value"].as_object()?.values().next().cloned())
            .unwrap_or_default()
    };
    let at = |k: &str| {
        s[k].as_str()
            .and_then(|t| t.parse::<i128>().ok())
            .or_else(|| s[k].as_i64().map(i128::from))
    };
    let ms = match (at("startTimeUnixNano"), at("endTimeUnixNano")) {
        (Some(a), Some(b)) => json!(((b - a) / 1_000_000) as i64),
        _ => Value::Null,
    };
    json!({
        "name": s["name"],
        "ms": ms,
        "model": attr("gen_ai.request.model"),
        "input_tokens": attr("gen_ai.usage.input_tokens"),
        "output_tokens": attr("gen_ai.usage.output_tokens"),
        "status": if s["status"]["code"] == 2 { "error" } else { "ok" },
    })
}

async fn list_traces(l: TracesList, as_json: bool) -> Result<(), Exit> {
    let kind = l.kind.as_deref().unwrap_or("all");
    one_of("--type", kind, &["all", "session", "model"])?;
    let days = l.days.unwrap_or(30);
    let limit = l.limit.unwrap_or(50) as usize;
    let ended = match l.outcome.as_deref() {
        None => None,
        Some("good") => Some("went_well"),
        Some("bad") => Some("went_wrong"),
        Some("unclear") => Some("none"),
        Some("open") => Some("running"),
        Some(o) => {
            one_of("--outcome", o, &["good", "bad", "unclear", "open"])?;
            None
        }
    };
    let automated = match l.by.as_deref() {
        None => None,
        Some("person") => Some(false),
        Some("script") => Some(true),
        Some(b) => {
            one_of("--by", b, &["person", "script"])?;
            None
        }
    };
    // Filters only a session has: with one of them, model calls aren't what is asked for.
    let sessions_only =
        ended.is_some() || automated.is_some() || l.agent.is_some() || l.person.is_some();
    if sessions_only && kind == "model" {
        return Err(Exit(
            2,
            "--outcome, --agent, --person and --by are a session's: a model-call trace has none"
                .into(),
        ));
    }
    let s = server()?;
    // Each as a row here, and as the server answered it (what a saved page is given).
    let mut all: Vec<(Value, Value)> = vec![];
    let mut cut = false;
    if kind != "model" {
        if !shows_activity(&s).await? {
            if kind == "session" || sessions_only {
                return Err(Exit(3, format!("sessions are {HIDDEN}")));
            }
            eprintln!("Sessions are {HIDDEN}");
        } else {
            let mut after = Value::Null;
            loop {
                let v = op(
                    &s,
                    "browse",
                    "agent_sessions",
                    given(vec![
                        ("whose", json!("all")),
                        ("days", json!(days)),
                        ("outcome", json!(ended)),
                        ("harness", json!(l.agent)),
                        ("user", json!(l.person)),
                        ("automated", json!(automated)),
                        ("q", json!(l.search)),
                        ("limit", json!((limit - all.len()).clamp(1, PAGE))),
                        ("after", after),
                    ]),
                )
                .await?;
                for raw in arr(&v["rows"]) {
                    let mut r = raw.clone();
                    r["type"] = json!("session");
                    r["started_at"] = r["asked_at"].clone();
                    r["outcome"] = json!(match r["running"] == true {
                        true => "open",
                        false => outcome(&r["outcome"]),
                    });
                    all.push((r, raw.clone()));
                }
                after = v["next"].clone();
                if after.is_null() || arr(&v["rows"]).is_empty() || all.len() >= limit {
                    cut = !after.is_null();
                    break;
                }
            }
        }
    }
    if kind != "session" && !sessions_only {
        let v = op(
            &s,
            "browse",
            "otel_traces",
            given(vec![("days", json!(days.min(30))), ("q", json!(l.search))]),
        )
        .await?;
        for raw in arr(&v["traces"]) {
            let mut r = raw.clone();
            r["type"] = json!("model");
            r["id"] = r["trace_id"].clone();
            r["title"] = r["root"].clone();
            r["harness"] = r["service"].clone();
            r["tokens"] = json!(
                r["input_tokens"].as_u64().unwrap_or(0) + r["output_tokens"].as_u64().unwrap_or(0)
            );
            r["outcome"] = json!(if r["failed"] == true { "failed" } else { "-" });
            r["started_at"] = json!(
                crate::hook::index::parse_time(text(&r["started_at"])).map(|t| (t * 1e6) as i64)
            );
            all.push((r, raw.clone()));
        }
    }
    all.sort_by_key(|(r, _)| std::cmp::Reverse(r["started_at"].as_i64()));
    cut |= all.len() > limit;
    all.truncate(limit);
    if l.page.asked() {
        let rows = all.into_iter().map(|(r, raw)| (r["type"] == "model", raw));
        let data = saved::trace_list(&s, rows.collect(), days, cut).await?;
        return l.page.give(&s, data).await;
    }
    let all: Vec<Value> = all.into_iter().map(|(r, _)| r).collect();
    show(&Value::Array(all), as_json, |v| {
        print_rows(
            arr(v),
            &[
                ("started_at", "/started_at"),
                ("type", "/type"),
                ("agent", "/harness"),
                ("outcome", "/outcome"),
                ("tokens", "/tokens"),
                ("title", "/title"),
                ("id", "/id"),
            ],
        );
    });
    if cut {
        eprintln!("The newest {limit}: narrow it, or --limit shows more.");
    }
    Ok(())
}

pub async fn feed(as_json: bool) -> Result<(), Exit> {
    let s = server()?;
    let on = current_settings(&s).await?.get("live_feed") == Some(&json!(true));
    if !on {
        return Err(Exit(
            3,
            "the live feed is off: `admin settings set live_feed=true` turns it on".into(),
        ));
    }
    let v = op(&s, "browse", "live", json!({})).await?;
    show(&v["sessions"], as_json, |v| {
        print_rows(
            arr(v),
            &[
                ("started_at", "/started_at"),
                ("person", "/person"),
                ("agent", "/harness"),
                ("task", "/task"),
                ("doing", "/last/tool"),
                ("on", "/last/target"),
            ],
        )
    });
    Ok(())
}

pub async fn review(cmd: Option<ReviewCmd>, as_json: bool) -> Result<(), Exit> {
    let s = server()?;
    match cmd {
        None => {
            let conflicts = op(&s, "admin", "list_conflicts", json!({})).await?;
            let dream = op(&s, "admin", "dream_decisions", json!({"view": "org"})).await?;
            let proposals = op(&s, "admin", "list_proposals", json!({})).await?;
            let v = json!({
                "conflicts": conflicts["result"]["total"],
                "dream": dream["result"]["counts"]["waiting"],
                "proposals": arr(&proposals["result"]["proposals"])
                    .iter()
                    .filter(|p| p["status"] == "pending")
                    .count(),
            });
            show(&v, as_json, |v| {
                println!("Waiting for a decision");
                println!(
                    "  {:<18}{:>4}   review conflicts",
                    "Conflicts",
                    v["conflicts"].to_string()
                );
                println!(
                    "  {:<18}{:>4}   review dream",
                    "Dream decisions",
                    v["dream"].to_string()
                );
                println!(
                    "  {:<18}{:>4}   review proposals",
                    "Proposals",
                    v["proposals"].to_string()
                );
            });
        }
        Some(ReviewCmd::Conflicts { what: None }) => {
            let v = op(&s, "admin", "list_conflicts", json!({})).await?;
            show(&v["result"]["conflicts"], as_json, |v| {
                let sides: Vec<Value> = arr(v)
                    .iter()
                    .flat_map(|c| {
                        arr(&c["facts"]).iter().map(|f| {
                            let mut f = f.clone();
                            f["entity"] = c["entity"].clone();
                            f["predicate"] = c["predicate"].clone();
                            f
                        })
                    })
                    .collect();
                print_rows(&sides, &FACT_COLS);
                if !sides.is_empty() {
                    println!(
                        "\n`review conflicts resolve <fact> <fact> --keep <fact>` settles two."
                    );
                }
            });
        }
        Some(ReviewCmd::Conflicts {
            what: Some(ConflictsCmd::Resolve { a, b, keep, value }),
        }) => {
            let mut body = json!({"facts": [a, b]});
            match (keep, value) {
                (Some(k), None) => body["keep"] = json!(k),
                (None, Some(v)) => body["value"] = json!(v),
                _ => return Err(Exit(2, "say how: --keep <fact> or --value <value>".into())),
            }
            let v = op(&s, "admin", "resolve_conflict", body).await?;
            done(&v, as_json, "Settled.");
        }
        Some(ReviewCmd::Dream { what: None }) => {
            let v = op(&s, "admin", "dream_decisions", json!({"view": "org"})).await?;
            show(&v["result"]["decisions"], as_json, |v| {
                print_rows(
                    arr(v),
                    &[
                        ("at", "/at"),
                        ("kind", "/kind"),
                        ("status", "/status"),
                        ("summary", "/summary"),
                        ("id", "/id"),
                    ],
                )
            });
        }
        Some(ReviewCmd::Dream { what: Some(d) }) => {
            let (o, id, word) = match d {
                DreamCmd::Apply { id } => ("apply_dream_decision", Some(id), "Applied."),
                DreamCmd::Undo { id } => ("undo_dream_decision", Some(id), "Undone."),
                DreamCmd::Dismiss { id } => ("dismiss_dream_decision", Some(id), "Dismissed."),
                DreamCmd::Now => ("dream_now", None, "Started."),
            };
            let v = op(&s, "admin", o, given(vec![("id", json!(id))])).await?;
            done(&v, as_json, word);
        }
        Some(ReviewCmd::Proposals { what: None }) => {
            let v = op(&s, "admin", "list_proposals", json!({})).await?;
            show(&v["result"]["proposals"], as_json, |v| {
                print_rows(
                    arr(v),
                    &[
                        ("created_at", "/created_at"),
                        ("status", "/status"),
                        ("entity", "/first/entity"),
                        ("predicate", "/first/predicate"),
                        ("value", "/first/value"),
                        ("changes", "/changes"),
                        ("id", "/id"),
                    ],
                )
            });
        }
        Some(ReviewCmd::Proposals {
            what: Some(ProposalsCmd::Show { id }),
        }) => {
            let v = op(&s, "admin", "get_proposal", json!({"proposal": id})).await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&v["result"]).unwrap_or_default()
            );
        }
        Some(ReviewCmd::Proposals { what: Some(p) }) => {
            let (id, note, decision, word) = match p {
                ProposalsCmd::Approve { id, note } => (id, note, "approve", "Approved."),
                ProposalsCmd::Reject { id, note } => (id, note, "reject", "Rejected."),
                ProposalsCmd::Show { .. } => unreachable!("handled above"),
            };
            // A decision names what it decides by its digest: a proposal changed since is refused.
            let v = op(&s, "admin", "list_proposals", json!({"limit": 500})).await?;
            let digest = arr(&v["result"]["proposals"])
                .iter()
                .find(|p| p["id"] == id.as_str())
                .map(|p| p["digest"].clone())
                .ok_or_else(|| Exit(4, format!("no proposal {id:?}")))?;
            let v = op(
                &s,
                "admin",
                "review_proposal",
                given(vec![
                    ("proposal", json!(id)),
                    ("digest", digest),
                    ("decision", json!(decision)),
                    ("note", json!(note)),
                ]),
            )
            .await?;
            done(&v, as_json, word);
        }
    }
    Ok(())
}

pub async fn context(cmd: Option<ContextCmd>, as_json: bool) -> Result<(), Exit> {
    let s = server()?;
    let from = |f: &PathBuf| -> Result<String, Exit> {
        Ok(std::fs::read_to_string(f).with_context(|| format!("read {}", f.display()))?)
    };
    match cmd.unwrap_or(ContextCmd::Show) {
        ContextCmd::Show => {
            let v = op(&s, "browse", "context", json!({})).await?;
            show(&v, as_json, |v| {
                match v["org_context"].as_str().filter(|c| !c.is_empty()) {
                    Some(c) => println!("{}", lines(c)),
                    None => println!(
                        "No context set: `context edit` writes who you are, for the models that read it."
                    ),
                }
                let p = &v["proposals"]["org"];
                if p["verdict"] == "revise" && p["decided"].is_null() {
                    println!("\nA change is proposed: {}", printable(text(&p["summary"])));
                    println!("{}", lines(text(&p["context"])));
                    println!("`context approve` or `context reject` decides it.");
                }
            });
        }
        ContextCmd::Edit { file } => {
            let v = op(&s, "browse", "context", json!({})).await?;
            let now = text(&v["org_context"]).to_string();
            let new = match &file {
                Some(f) => from(f)?,
                None => in_editor("context.md", &now)?,
            };
            if new.trim() == now.trim() {
                println!("No change.");
                return Ok(());
            }
            let mut change = Map::new();
            change.insert("context".into(), json!(new.trim()));
            let v = send_settings(&s, change, false).await?;
            done(
                &v,
                as_json,
                "Saved: the models read it from their next request.",
            );
        }
        ContextCmd::History => {
            let v = op(&s, "browse", "context_history", json!({})).await?;
            show(&v["org_history"], as_json, |v| table(v, &[]));
        }
        ContextCmd::Approve { file } => {
            let mut body = json!({"decision": "approve"});
            if let Some(f) = &file {
                body["context"] = json!(from(f)?);
            }
            let v = op(&s, "admin", "decide_context", body).await?;
            done(&v, as_json, "Approved.");
        }
        ContextCmd::Reject => {
            let v = op(&s, "admin", "decide_context", json!({"decision": "reject"})).await?;
            done(&v, as_json, "Rejected.");
        }
    }
    Ok(())
}

/// The settings that name a job's model, by the job (`extract` for `extract_model`).
async fn jobs(s: &Server) -> Result<Vec<String>, Exit> {
    Ok(setting_keys(s)
        .await?
        .into_iter()
        .filter_map(|(k, _)| k.strip_suffix("_model").map(String::from))
        .collect())
}

fn job(name: &str, all: &[String]) -> Result<String, Exit> {
    let name = name.trim();
    let name = name.strip_suffix("_model").unwrap_or(name);
    match all.iter().any(|j| j == name) {
        true => Ok(format!("{name}_model")),
        false => Err(Exit(
            2,
            format!("no job {name:?}: they are {}", all.join(", ")),
        )),
    }
}

pub async fn models(cmd: Option<ModelsCmd>, as_json: bool) -> Result<(), Exit> {
    let s = server()?;
    let all = jobs(&s).await?;
    let (change, dry_run, word) = match cmd.unwrap_or(ModelsCmd::List) {
        ModelsCmd::List => {
            let now = current_settings(&s).await?;
            let list: Vec<Value> = all
                .iter()
                .map(|j| {
                    json!({"job": j, "model": now
                        .get(&format!("{j}_model"))
                        .filter(|m| m.as_str() != Some(""))})
                })
                .collect();
            show(&Value::Array(list), as_json, |v| {
                let list: Vec<Value> = arr(v)
                    .iter()
                    .map(|r| match r["model"].is_null() {
                        true => json!({"job": r["job"], "model": "(the server's own)"}),
                        false => r.clone(),
                    })
                    .collect();
                table(&Value::Array(list), &["job", "model"]);
            });
            return Ok(());
        }
        ModelsCmd::Set { pairs, dry_run } => {
            let mut change = Map::new();
            for p in &pairs {
                let Some((j, m)) = p.split_once('=').filter(|(_, m)| !m.trim().is_empty()) else {
                    return Err(Exit(2, format!("{p:?} is not job=model")));
                };
                change.insert(job(j, &all)?, json!(m.trim()));
            }
            let word = match dry_run {
                true => "Checked; nothing changed (--dry-run).",
                false => {
                    "Set, from the next model call. The server doesn't check the name: a wrong one fails in its log."
                }
            };
            (change, dry_run, word)
        }
        ModelsCmd::Reset { jobs } => {
            let mut change = Map::new();
            for j in &jobs {
                change.insert(job(j, &all)?, json!(""));
            }
            (
                change,
                false,
                "Reset: the server's own model, from the next call.",
            )
        }
    };
    let v = send_settings(&s, change, dry_run).await?;
    done(&v, as_json, word);
    Ok(())
}

pub async fn ontology(as_json: bool) -> Result<(), Exit> {
    let s = server()?;
    let v = op(&s, "browse", "schema", json!({})).await?;
    show(&v["schema"], as_json, |v| {
        if v.is_null() {
            println!("None set: facts are kept without declared types.");
            return;
        }
        println!("{} v{}", printable(text(&v["name"])), v["version"]);
        println!("{}\n", printable(text(&v["description"])));
        let list: Vec<Value> = v["types"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(t, d)| {
                let p: Vec<&str> = d["predicates"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(p, _)| p.as_str())
                    .collect();
                json!({"type": t, "predicates": p.len(), "names": p.join(", ")})
            })
            .collect();
        table(&Value::Array(list), &["type", "predicates", "names"]);
    });
    Ok(())
}

pub async fn about(cmd: Option<AboutCmd>, as_json: bool) -> Result<(), Exit> {
    let s = server()?;
    let now = call(&s, "/about", &json!({"op": "get"})).await?;
    let v = match cmd.unwrap_or(AboutCmd::Show) {
        AboutCmd::Show => now,
        AboutCmd::Set {
            name,
            call_me,
            work,
        } => {
            let mut about = now["about"].clone();
            let mut any = false;
            for (k, x) in [("name", name), ("call_me", call_me), ("work", work)] {
                if let Some(x) = x {
                    any = true;
                    about[k] = match x.trim().is_empty() {
                        true => Value::Null,
                        false => json!(x),
                    };
                }
            }
            if !any {
                return Err(Exit(
                    2,
                    "say what to set: --name, --call-me or --work".into(),
                ));
            }
            call(&s, "/about", &json!({"op": "set", "about": about})).await?
        }
        AboutCmd::Add { text } => call(&s, "/about", &json!({"op": "add", "text": text})).await?,
        AboutCmd::Forget { line, yes } => {
            let found = line
                .checked_sub(1)
                .and_then(|i| now["lines"].get(i))
                .ok_or_else(|| Exit(4, format!("no line {line} (`about show` numbers them)")))?;
            confirm(
                yes,
                &format!("Forget {:?}?", printable(text(&found["text"]))),
            )?;
            call(
                &s,
                "/about",
                &json!({"op": "forget", "notes": found["notes"]}),
            )
            .await?
        }
    };
    show(&v, as_json, |v| {
        for (label, k) in [("Name", "name"), ("Call me", "call_me"), ("Work", "work")] {
            println!(
                "{label:<9}{}",
                printable(v["about"][k].as_str().unwrap_or("-"))
            );
        }
        println!();
        for (i, l) in arr(&v["lines"]).iter().enumerate() {
            println!("{:>3}. {}", i + 1, printable(text(&l["text"])));
        }
    });
    Ok(())
}
