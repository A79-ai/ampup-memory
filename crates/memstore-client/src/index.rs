//! `index --days N` (`/ampup-memory:index`): the Claude Code sessions on this machine that started in the last N days,
//! read where Claude Code keeps them (`~/.claude/projects/<dir>/<session>.jsonl`, or under `CLAUDE_CONFIG_DIR`), sent
//! to the memory and replayed into a report: Memory Replay.
//!
//! 1. Read: each session's tool calls and what they returned, in the repository it ran in. A program's session
//!    (`claude -p`, an SDK run: an `sdk-*` entrypoint) and a sub-agent's own transcript are left out.
//! 2. Spot: a repeat is a later session of the same repository going back for what an earlier one already had: the
//!    same file read, command run, error hit, lookup (a web page, a search, another MCP server's tool), search of the
//!    code or sub-agent question. Its cost is what the tool returned again (characters ÷ 4), once; the five steps
//!    after an error rank which errors come first but are counted only as themselves. Quick checks (`git status`, `ls`, `pwd`, ...) are no repeat.
//! 3. Remember: each session this memory never had ([`settle`] asks it, by id) is ended into it as the hooks would
//!    have ended it (`end_session` under the harness's own session id: the server opens it by that name, and a
//!    session sent before is found again, never twice), so the memory extracts
//!    from it and learns advice from how it went, dated when it happened (its first entry's time, `occurred_at`). Not
//!    with `AMPUP_MEMORY_CAPTURE=off`, nor `--report-only`.
//!    First the person sees where it goes ([`going`]: the org, and each repository's sessions and skills) and leaves
//!    out what they like (`--skip-repos`): `--estimate` says it, and at a terminal the run asks before it sends.
//!    Then the skills of the projects those sessions ran in (each checkout's `.claude/skills/<name>/SKILL.md`, still on
//!    this machine) are imported, only where the person says who reads them (`--project-skills me`, `org`,
//!    `group:<g>`; a member updates only those they imported, an admin any). Never one the memory wrote there (the
//!    team's) nor AmpUp Memory's own. The person's own
//!    skills (`~/.claude/skills`) are only listed by `--estimate`, each new to the memory or not, and imported only
//!    when named (`--personal-skills`), read by them alone unless they share them (`--share org`, `--share group:<g>`).
//!    Neither takes a skill from who reads it already ([`import`]).
//! 4. Ask: the repeats get no note any more (the page lists them, with what they cost). A model is asked three
//!    things instead ([`insights`]), only where the page is written (`--open`, `--report-only`: what they write is
//!    shown nowhere else) and not with `--notes 0`: the advice other teams' agents could use in the person's own
//!    corrections (the messages they sent that read as one), the fact tables that fit the connectors their agents
//!    read most (from samples of their calls), and what the agents took from the connectors' costly calls. Each is
//!    redacted first, an email address kept to its domain. Whose model: Claude on the memory's server, on its own
//!    account (`--notes-with memory`, the default: `POST /index/notes`; nothing where sending is off), or the
//!    person's own Claude Code (`--notes-with claude`: `claude -p`, which signs in as Claude Code does:
//!    `CLAUDE_CODE_OAUTH_TOKEN` from `claude setup-token`, else their login), never with hooks, plugins or tools, and
//!    nothing it runs is kept as a session. Each ask has [`NOTES_WAIT`]; past that it is stopped and the page says so.
//!
//! 5. Console: where the server names its org's console (`/doctor`'s `console`, or `AMPUP_MEMORY_CONSOLE_URL`), the
//!    run's counts go there too ([`Console`]), as `{days, found, toSend, kept, short, state, ...}`: the estimate
//!    (`estimated`, with `tokens: {read, modelIn, modelOut}`: what the memory reads of the sessions sent, what the
//!    model is asked and about what it writes back, 0 where no model would be asked; `notesIn`/`notesOut` repeat the
//!    last two for consoles that read only those), then while sessions are sent (`running`, `{sent, failed}`), then
//!    how it ended (`done` or `failed`: `{sent, failed, replay, sources}`, and `asked` where the model was asked:
//!    `{by: memory|claude, advice, factTables, questions, error: null|sign_in|failed}`). Counts and codes alone, so
//!    the console can show a person their first index without them saying anything.
//!
//! The report is one HTML page (`index.html`, the data in it), written under the client's config directory with
//! `--open` (and opened in the browser) or `--report-only`; otherwise what it found is the console's to show, and no
//! model is asked.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::{Capped, Client, Harness, clip, entries_of, redact, result_text, segment};

/// The page; its data replaces [`SLOT`].
const PAGE: &str = include_str!("index.html");
const SLOT: &str = "/*DATA*/null";

/// What `index` does.
pub struct Options {
    /// How far back: sessions that started in the last this many days.
    pub days: u64,
    /// Send the sessions the hooks didn't keep to the memory.
    pub send: bool,
    /// 0: no model is asked, so the page has no advice, fact tables or connector questions. Any other number asks
    /// one where the page is written (`open`, or `send` off): it once counted the repeats' notes, which are no longer
    /// written.
    pub notes: usize,
    /// The model that writes the advice, the fact tables and the connector questions.
    pub model: String,
    /// Whose model writes them.
    pub notes_with: NotesWith,
    /// Say what it would read, send and spend, and do nothing.
    pub estimate: bool,
    /// With `estimate`: the sessions and tokens alone, telling the console nothing and asking the server only which of
    /// the sessions it had, by id (a sign-in's offer to index, before the person has said yes).
    pub local: bool,
    /// The person's own skills (`~/.claude/skills`) to import, by folder name (`all`: every one listed): none unless
    /// named.
    pub personal_skills: Vec<String>,
    /// Who reads those: `me`, `org` or `group:<name>`.
    pub share: String,
    /// Who reads the skills of the projects the sessions ran in, imported only where this says.
    pub project_skills: Option<String>,
    /// Repositories left out, with their sessions and skills, by the name [`going`] lists them under.
    pub skip_repos: Vec<String>,
    /// Write the report and open it in the browser: with `send` off it is written too. Only a run that writes it
    /// asks a model for its advice, fact tables and connector questions.
    pub open: bool,
}

/// Whose model writes the advice, the fact tables and the connector questions (the flag keeps its old name).
#[derive(Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum)]
pub enum NotesWith {
    /// The memory's server, on its own model account: nothing to set up.
    Memory,
    /// Claude Code on this machine (`claude -p`), on the person's own sign-in or `claude setup-token` token.
    Claude,
}

/// The kinds of repeat, in the page's order, with its label.
const KINDS: [(&str, &str); 6] = [
    ("read", "Files re-read"),
    ("run", "Commands re-run"),
    ("err", "Errors hit again"),
    ("lookup", "Lookups re-done"),
    ("search", "Searches re-run"),
    ("agent", "Sub-agents re-asked"),
];

/// Commands too cheap to count as a repeat: looking around, not learning.
const QUICK: [&str; 16] = [
    "cd", "pwd", "echo", "which", "true", "sleep", "mkdir", "touch", "rm", "mv", "cp", "date",
    "whoami", "clear", "open", "export",
];
/// git's quick subcommands.
const GIT_QUICK: [&str; 14] = [
    "status",
    "diff",
    "log",
    "branch",
    "show",
    "add",
    "commit",
    "push",
    "checkout",
    "switch",
    "pull",
    "fetch",
    "stash",
    "rev-parse",
];
/// Commands that search the code: a repeat of one is a search, not a run.
const SEARCH: [&str; 7] = ["grep", "rg", "find", "ls", "fd", "ag", "tree"];
/// Commands that read a file: a repeat of one is a file re-read, by the file.
const READS: [&str; 7] = ["cat", "sed", "head", "tail", "less", "bat", "nl"];
/// How a tool result starts where the person or the harness refused the call: no error of the work's.
const REFUSED: [&str; 6] = [
    "The user doesn't want to proceed",
    "Permission for this",
    "Permission to use",
    "This session is isolated in the worktree",
    "User rejected",
    "[Request interrupted",
];
/// What one image a tool returned (a screenshot) costs, in tokens, about: a full screenshot is near this.
const IMAGE_TOKENS: u64 = 1_500;
/// A command's or a tool's answer under this many tokens is a check, not something learned ([`calls_of`]).
const SMALL_ANSWER: u64 = 150;
/// A repeat's key, at most this many characters.
const KEY_MAX: usize = 200;
/// The steps after an error its cost counts.
const AFTER_ERROR: usize = 5;
/// What a model is shown of one call's result, at most.
const SAMPLE_MAX: usize = 1_500;
/// How long a model may take to answer one of index's asks before it is stopped.
const NOTES_WAIT: Duration = Duration::from_secs(300);
/// Arcs on the timeline, at most.
const ARCS_MAX: usize = 3_000;

/// One tool call: its repeat key (none for a call that isn't one, an edit), and what it returned, in tokens.
struct Call {
    /// The tool call's id in the transcript: the same in a forked session's copy of it.
    id: String,
    /// The tool's name as the agent called it (`Read`, `mcp__<server>__<tool>`).
    tool: String,
    /// What the agent sent it, its input, in tokens.
    sent: u64,
    /// Images it returned (a screenshot), each counted as [`IMAGE_TOKENS`] beside `tok`.
    images: u64,
    kind: Option<&'static str>,
    key: String,
    /// What it returned, in tokens: its own output, counted once.
    tok: u64,
    /// An error's: what the steps after it that dealt with it returned. It ranks errors and tells a note's writer
    /// what fixed it, but is no part of what was paid for twice: those steps are counted as themselves.
    after: u64,
    /// Its input and the start of what it returned, for a note's writer.
    sample: String,
    /// The source the console can connect that it reached (GitHub, Linear, ...): see [`source_of`].
    source: Option<&'static str>,
    /// For a connector's call that returned much ([`QUESTION_MIN_TOK`]): what the agent did right after it, its next
    /// words and the calls that followed, so a labeller can tell what it took from the answer. Empty otherwise.
    took: String,
}

struct Session {
    id: String,
    repo: String,
    /// When it started, Unix seconds.
    start: f64,
    prompts: usize,
    calls: Vec<Call>,
    /// What becomes of it: [`settle`] says, but for one too short to keep.
    stand: Stand,
    /// The memory's own ids for it, from the lines the hooks wrote in its transcript ([`hook_ids`]): it ran with AmpUp
    /// Memory on, in this org or another.
    marks: BTreeSet<String>,
    /// Written to in the last [`IN_USE`]: it may still go on.
    fresh: bool,
    /// What `end_session` takes for it (its trace, task, outcome and when it happened), held only until [`settle`]
    /// says it isn't sent.
    end: Option<Value>,
    /// The top of the checkout it ran in, while it is still on this machine: where its project's skills are.
    root: Option<PathBuf>,
    /// The names its MCP servers gave themselves, by server id, where one did ([`server_names`]).
    servers: HashMap<String, String>,
    /// The person's messages that may correct the agent or say how they want work done, each with the agent's answer
    /// before it ([`feedback_candidates`]), redacted.
    replies: Vec<(String, String)>,
}

/// What an index does with a session.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stand {
    /// This memory never had it.
    Send,
    /// This memory has it, from the hooks or an earlier index.
    Kept,
    /// This memory had it and keeps nothing of it (forgotten, discarded), or it ran here with saving off.
    NotKept,
    /// Too short to keep ([`too_short`]): nothing to learn from.
    Short,
    /// This very session, or one still being written: sent now, the rest of it would never be.
    InUse,
}

fn count(sessions: &[Session], stand: Stand) -> usize {
    sessions.iter().filter(|s| s.stand == stand).count()
}

/// How long ago a transcript was last written for its session to count as over.
const IN_USE: f64 = 120.0;

/// A session too short to keep: under [`SHORT_TRACE`] characters of conversation in all (opened and left, a slash
/// command), or one ask, no tool call and under [`SHORT_ASK`] (a quick question and its answer).
fn too_short(prompts: usize, calls: usize, trace: &str) -> bool {
    let len = trace.trim().chars().count();
    len < SHORT_TRACE || (prompts < 2 && calls == 0 && len < SHORT_ASK)
}

/// A session's conversation, at least this many characters to be kept.
const SHORT_TRACE: usize = 400;
/// A one-ask session that called no tool, at least this many characters to be kept.
const SHORT_ASK: usize = 1_500;

/// One thing repeated across sessions: per session (in start order) its tokens.
struct Repeat<'a> {
    kind: &'static str,
    key: &'a str,
    repo: &'a str,
    sessions: Vec<(usize, u64)>,
    /// What the later sessions spent on the steps after it, for an error: how much it cost, beyond itself.
    after: u64,
}

impl Repeat<'_> {
    /// How many times it was done again: once in each session after the first.
    fn times(&self) -> usize {
        self.sessions.len() - 1
    }

    /// What the sessions after the first paid for it again.
    fn respent(&self) -> u64 {
        self.sessions.iter().skip(1).map(|s| s.1).sum()
    }

    /// How much it ranks by: what was paid for it again, and for an error the steps after it too.
    fn weight(&self) -> u64 {
        self.respent() + self.after
    }
}

pub async fn run(opts: Options) -> Result<()> {
    if opts.days == 0 {
        bail!("--days is at least 1");
    }
    let now = unix_now();
    let since = now - opts.days as f64 * 86_400.0;
    let root = projects_dir().context("no home directory to find Claude Code's sessions in")?;
    eprintln!(
        "Reading Claude Code sessions from the last {} days in {}",
        opts.days,
        root.display()
    );
    let files = transcripts(&root, since);
    let mut sessions: Vec<Session> = files
        .iter()
        .filter_map(|f| read_session(f, since))
        .collect();
    sessions.sort_by(|a, b| a.start.total_cmp(&b.start));
    if !sessions.is_empty() && !opts.skip_repos.is_empty() {
        let repos: BTreeSet<&str> = sessions.iter().map(|s| s.repo.as_str()).collect();
        // A name that matches nothing is a repository the person meant to keep back: stop, rather than send it.
        if let Some(r) = opts.skip_repos.iter().find(|r| !repos.contains(r.as_str())) {
            bail!(
                "--skip-repos {r}: no session of the last {} days ran in a repository of that name, so nothing was \
                 sent. There are: {}",
                opts.days,
                Vec::from_iter(repos).join(", ")
            );
        }
        sessions.retain(|s| !opts.skip_repos.contains(&s.repo));
        if sessions.is_empty() {
            println!("Every repository is left out (--skip-repos): nothing to index.");
            return Ok(());
        }
    }
    // A forked or branched session's file starts with a copy of the conversation it came from, the same tool calls
    // by the same ids: those are counted once, in the first session that made them, never as a repeat of themselves.
    let mut seen: HashSet<String> = HashSet::new();
    for s in &mut sessions {
        s.calls
            .retain(|c| c.id.is_empty() || seen.insert(c.id.clone()));
    }
    if sessions.is_empty() {
        println!(
            "No Claude Code sessions started in the last {} days in {}: nothing to index.",
            opts.days,
            root.display()
        );
        return Ok(());
    }
    let client = Client::from_env(Duration::from_secs(60));
    settle(&client, &mut sessions, &opts).await?;
    let repeats = repeats(&sessions);
    eprintln!(
        "{} sessions, {} tool calls, {} things repeated across sessions",
        sessions.len(),
        sessions.iter().map(|s| s.calls.len()).sum::<usize>(),
        repeats.len()
    );

    if opts.estimate && opts.local {
        say_estimate(&sessions, &opts);
        return Ok(());
    }
    let going = going(&client, &sessions, &opts);
    if !opts.estimate
        && opts.send
        && crate::settings::CAPTURE.get()
        && (count(&sessions, Stand::Send) > 0 || opts.project_skills.is_some() || excerpts(&opts))
        && crate::client::confirm(&format!("{going}Send these? [y/N] "), false)? == Some(false)
    {
        println!("Nothing was sent.");
        return Ok(());
    }
    let mut console = Console::of(&client).await;
    if opts.estimate {
        console.run = say_estimate(&sessions, &opts);
        if opts.send {
            print!("{going}");
        }
        say_personal_skills(&client).await;
        console.tell("estimated", Value::Null).await;
        return Ok(());
    }
    {
        console.run = counts(&sessions, opts.days);
    }
    // What the memory holds already, before anything is sent: each connector's sources, how far back they go.
    let held = holdings(&client, since).await;
    let indexed = match opts.send {
        true if !crate::settings::CAPTURE.get() => Indexed {
            skipped: Some("AMPUP_MEMORY_CAPTURE=off".into()),
            ..Default::default()
        },
        true => {
            console
                .tell("running", json!({"sent": 0, "failed": 0}))
                .await;
            send(&client, &sessions, &console).await
        }
        false => Indexed {
            skipped: Some("--report-only".into()),
            ..Default::default()
        },
    };
    let held = coverage(held, &sessions, &indexed, since);
    // The skills of the projects these sessions ran in, where the sessions were sent and the person said who reads them.
    let skills = match &indexed.skipped {
        None => Some(save_skills(&client, &sessions, opts.project_skills.as_deref()).await),
        Some(_) => None,
    };
    // The person's own skills, only those they chose to import.
    let personal = match (&indexed.skipped, opts.personal_skills.is_empty()) {
        (None, false) => {
            Some(save_personal_skills(&client, &opts.personal_skills, &opts.share).await)
        }
        _ => None,
    };

    let mut data = report(&sessions, &repeats, &indexed, opts.days, now);
    data["holds"] = held.clone();
    // The page is written where it is asked for (`--open`) or is all there is (`--report-only`): a person who indexes
    // sees what it found in the org's console, never sent off to a local file.
    let page = opts.open || !opts.send;
    // Feedback advice and connectors' schemas, written where the notes are: only for the page, the one place they
    // are shown, so a run that writes none asks no model.
    // Nothing goes to the memory's server where sending is off (`--report-only`, AMPUP_MEMORY_CAPTURE=off): the
    // passes run through the person's own Claude Code, or not at all.
    let sends = indexed.skipped.is_none();
    data["insights"] = match opts.notes {
        0 => json!({"skipped": "no model asked (--notes 0)"}),
        _ if !page => {
            json!({"skipped": "no model asked, as no page is written: `index --open` asks for them and \
             shows them on the Memory Replay page"})
        }
        _ if !sends && opts.notes_with == NotesWith::Memory => json!({"skipped": format!(
            "nothing was sent to your memory ({}), so its server was asked nothing: run with --notes-with claude \
             to have your own Claude Code write them", indexed.skipped.as_deref().unwrap_or_default())}),
        _ => {
            insights(
                &client,
                &sessions,
                &data["usage"],
                &opts.model,
                opts.notes_with,
            )
            .await
        }
    };
    // Who wrote the advice and fact tables, for the page to say so truly: nobody, where neither was written.
    let wrote = data["insights"]["feedback"]["advice"]
        .as_array()
        .is_some_and(|a| !a.is_empty())
        || data["insights"]["schemas"]["connectors"]
            .as_array()
            .is_some_and(|a| !a.is_empty());
    data["notes_by"] = match (wrote, opts.notes_with) {
        (false, _) => Value::Null,
        (true, NotesWith::Memory) => json!("memory"),
        (true, NotesWith::Claude) => json!("claude"),
    };
    let path = match page {
        true => Some(write_page(&data)?),
        false => None,
    };
    // The sources the console can connect that these sessions reached, most used first.
    let mut reached: Vec<(&str, usize)> = SOURCES
        .iter()
        .map(|k| {
            let n = sessions
                .iter()
                .filter(|s| s.calls.iter().any(|c| c.source == Some(*k)))
                .count();
            (*k, n)
        })
        .filter(|(_, n)| *n > 0)
        .collect();
    reached.sort_by_key(|r| std::cmp::Reverse(r.1));
    if indexed.skipped.is_none() {
        // What the memory turned out to hold already (an earlier index sent it) wasn't this run's to send.
        let mut more = json!({
            "toSend": indexed.sent + indexed.failed,
            "kept": indexed.already,
            "sent": indexed.sent,
            "failed": indexed.failed,
            "replay": {
                "repeats": repeats.iter().map(Repeat::times).sum::<usize>(),
                "tokens": data["respent_tokens"].as_u64().unwrap_or(0),
                // Per kind (files re-read, commands re-run, ...): counts alone, never what was read or run.
                "kinds": KINDS
                    .iter()
                    .map(|(k, _)| {
                        let mine = repeats.iter().filter(|r| r.kind == *k);
                        json!({
                            "kind": k,
                            "repeats": mine.clone().map(Repeat::times).sum::<usize>(),
                            "tokens": mine.map(Repeat::respent).sum::<u64>(),
                        })
                    })
                    .filter(|k| k["repeats"].as_u64() > Some(0))
                    .collect::<Vec<_>>(),
            },
            // The connectable sources the sessions reached, and in how many: names and counts alone.
            "sources": reached
                .iter()
                .map(|(k, n)| json!({ "kind": k, "sessions": n }))
                .collect::<Vec<_>>(),
        });
        // What the model wrote, where it was asked (the page is written): counts and a code, never what it wrote nor
        // its error's text. No `asked` where no model was.
        let ins = &data["insights"];
        if ins["skipped"].is_null() {
            let passes = [&ins["feedback"], &ins["schemas"], &ins["questions"]];
            more["asked"] = json!({
                "by": match opts.notes_with { NotesWith::Memory => "memory", NotesWith::Claude => "claude" },
                "advice": ins["feedback"]["advice"].as_array().map_or(0, Vec::len),
                "factTables": fact_tables(&ins["schemas"]),
                // Costly connector calls labelled with the question each answered.
                "questions": ins["questions"]["labelled"].as_u64().unwrap_or(0),
                // Any pass that came back with nothing but an error. Through Claude Code with none answered, that is
                // most often its sign-in (`sign_in`); one answered, the sign-in worked, so the rest just `failed`, as
                // on the memory's server.
                "error": match (
                    passes.iter().any(|p| p["error"].is_string()),
                    passes.iter().any(|p| p["used"].is_object()),
                    opts.notes_with,
                ) {
                    (false, _, _) => Value::Null,
                    (true, false, NotesWith::Claude) => json!("sign_in"),
                    (true, _, _) => json!("failed"),
                },
            });
        }
        // Stopped with sessions unsent and none sent: the run failed; with some sent, it ended short.
        let state = if indexed.failed > 0 && indexed.sent == 0 {
            "failed"
        } else {
            "done"
        };
        if state == "failed" {
            more["error"] = json!("server");
        }
        console.tell(state, more).await;
    }

    // What the command says back.
    let respent = data["respent_tokens"].as_u64().unwrap_or(0);
    let read = data["tool_tokens"].as_u64().unwrap_or(0);
    println!(
        "Indexed the last {} days: {} Claude Code sessions, {} tool calls, in {}.",
        opts.days,
        sessions.len(),
        data["calls"],
        data["repos"]
            .as_array()
            .into_iter()
            .flatten()
            .take(5)
            .filter_map(|r| r[0].as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    if !reached.is_empty() {
        println!(
            "Sources your sessions reached: {}.",
            reached
                .iter()
                .map(|(k, n)| format!("{k} in {n}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    match &indexed.skipped {
        Some(why) => println!("Not sent to the memory ({why})."),
        None => println!(
            "Sent to the memory at {}: {} sessions ({} were there already, kept by the hooks or an earlier index; {} too \
             short to keep{}{}).",
            indexed.server,
            indexed.sent,
            indexed.already,
            indexed.short,
            left_out(indexed.not_kept, indexed.in_use),
            match (indexed.failed, &indexed.error) {
                (0, _) => String::new(),
                (n, Some(e)) => format!("; {n} not sent: {e}"),
                (n, None) => format!("; {n} not sent"),
            }
        ),
    }
    println!(
        "Paid for twice: {} of the {} tokens of tool output read. Biggest: {}.",
        short(respent),
        short(read),
        data["by_kind"]
            .as_array()
            .into_iter()
            .flatten()
            .take(3)
            .map(|k| format!(
                "{} {}",
                k["label"].as_str().unwrap_or(""),
                short(k["tok"].as_u64().unwrap_or(0))
            ))
            .collect::<Vec<_>>()
            .join(", ")
    );
    say_holdings(&held, opts.days);
    if let Some(line) = &skills {
        println!("Skills: {line}");
    }
    if let Some(line) = &personal {
        println!("Your skills: {line}");
    }
    say_written(&data["insights"], &opts);
    say_questions(&data["insights"]["questions"]);
    if let Some(path) = &path {
        println!("Report: {}", path.display());
    }
    if let Some(page) = console
        .page
        .as_deref()
        .filter(|_| indexed.skipped.is_none())
    {
        println!("In the console: {page}");
    }
    if let (true, Some(path)) = (opts.open, &path) {
        open(path);
    }
    Ok(())
}

/// The connectors the model wrote fact tables for (a connector it skipped has none).
fn fact_tables(schemas: &Value) -> usize {
    schemas["connectors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["tables"].as_array().is_some_and(|t| !t.is_empty()))
        .count()
}

/// What the model wrote for the page (advice, fact tables), by whom, and the tokens all its asks took; or why it
/// wasn't asked. It is asked only where the page is written.
fn say_written(ins: &Value, opts: &Options) {
    if let Some(why) = ins["skipped"].as_str() {
        println!("Advice and fact tables: not written: {why}.");
        return;
    }
    let by = match opts.notes_with {
        NotesWith::Memory => format!("Claude ({}) on the memory's server", opts.model),
        NotesWith::Claude => format!("Claude ({}) through your Claude Code sign-in", opts.model),
    };
    let (fb, sc) = (&ins["feedback"], &ins["schemas"]);
    let advice = match fb["error"].as_str() {
        Some(e) => format!("advice not written ({})", clip(e, 200)),
        None => format!(
            "advice: {} from {} of your messages",
            fb["advice"].as_array().map_or(0, Vec::len),
            fb["candidates"].as_u64().unwrap_or(0)
        ),
    };
    let tables = match sc["error"].as_str() {
        Some(e) => format!("fact tables not written ({})", clip(e, 200)),
        None => format!("fact tables: for {} connectors", fact_tables(sc)),
    };
    println!("Written by {by}: {advice}; {tables}, on the page.");
    let used: Vec<&Value> = [fb, sc, &ins["questions"]]
        .into_iter()
        .map(|p| &p["used"])
        .filter(|u| u["in"].is_u64())
        .collect();
    if !used.is_empty() {
        let sum = |k: &str| used.iter().filter_map(|u| u[k].as_u64()).sum::<u64>();
        let cost: f64 = used.iter().filter_map(|u| u["cost_usd"].as_f64()).sum();
        println!(
            "Tokens the model took: {} in, {} out{}.",
            short(sum("in")),
            short(sum("out")),
            match used.iter().any(|u| u["cost_usd"].is_f64()) {
                true => format!(" (${cost:.2})"),
                false => String::new(),
            }
        );
    }
}

/// Where Claude Code keeps its sessions.
fn projects_dir() -> Option<PathBuf> {
    match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        Some(d) => Some(PathBuf::from(d).join("projects")),
        None => crate::naming::home_dir().map(|h| h.join(".claude").join("projects")),
    }
}

/// Every session transcript written to since `since`: `<dir>/<session>.jsonl`, never a sub-agent's
/// (`<dir>/<session>/subagents/`).
fn transcripts(root: &Path, since: f64) -> Vec<PathBuf> {
    let mut out = vec![];
    for dir in std::fs::read_dir(root).into_iter().flatten().flatten() {
        for f in std::fs::read_dir(dir.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            let p = f.path();
            let fresh = f
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| secs(t) >= since);
            if fresh && p.extension().is_some_and(|e| e == "jsonl") && p.is_file() {
                out.push(p);
            }
        }
    }
    out
}

/// A session, if it started at `since` or later, is a person's (not a program's), and asked anything.
fn read_session(path: &Path, since: f64) -> Option<Session> {
    // Read a line at a time, keeping only the conversation (its prompts, answers, tool calls and results): a long
    // session's file is mostly what else Claude Code keeps (request records, attachments, snapshots), and is never
    // held whole.
    use std::io::BufRead as _;
    let mut marks = BTreeSet::new();
    // A transcript with an owner entry was run by a program on the person's account (`claude -p`, an SDK harness);
    // with one ask and no more, it is a headless run, whatever entrypoint it claims.
    let mut owned = false;
    // Whose asks it has: a person's, a program's (`turnOrigin`). One with a program's and no person's is skipped
    // before its lines are parsed, which on a machine that runs evaluations is most of them.
    let (mut by_person, mut by_sdk) = (false, false);
    let mut text = String::new();
    let mut servers = HashMap::new();
    for line in std::io::BufReader::new(std::fs::File::open(path).ok()?).lines() {
        let line = line.ok()?;
        if line.contains(MARK) {
            marks.extend(hook_ids(&line));
        }
        owned |= line.contains("\"type\":\"session-owner\"");
        by_person |= line.contains("\"turnOrigin\":\"human\"");
        by_sdk |= line.contains("\"turnOrigin\":\"sdk\"");
        if line.contains("\"mcp_instructions_delta\"")
            && let Ok(v) = serde_json::from_str::<Value>(&line)
        {
            server_names(&v["attachment"], &mut servers);
        }
        if [
            "\"type\":\"user\"",
            "\"type\":\"assistant\"",
            "\"type\":\"queued_command\"",
        ]
        .iter()
        .any(|t| line.contains(t))
        {
            text.push_str(&line);
            text.push('\n');
        }
    }
    if by_sdk && !by_person {
        return None;
    }
    let entries = entries_of(&text, Harness::ClaudeCode);
    drop(text);
    let start = entries
        .iter()
        .find_map(|e| e["timestamp"].as_str().and_then(parse_time))?;
    if start < since {
        return None;
    }
    if entries.iter().any(|e| {
        e["entrypoint"]
            .as_str()
            .is_some_and(|p| p.starts_with("sdk"))
    }) {
        return None;
    }
    let id = entries
        .iter()
        .find_map(|e| e["sessionId"].as_str())
        .map(str::to_string)
        .or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned()))?;
    let cwd = entries
        .iter()
        .find_map(|e| e["cwd"].as_str())
        .unwrap_or_default()
        .to_string();
    // A Claude Code worktree (`<checkout>/.claude/worktrees/<name>`) removed since is its checkout's repository still.
    let home = match cwd.split_once("/.claude/worktrees/") {
        Some((checkout, _)) if !Path::new(&cwd).exists() => checkout,
        _ => cwd.as_str(),
    };
    let repo = super::repo_name(&json!({ "cwd": home }));
    let calls = calls_of(&entries, &cwd);
    // Every ask a program's (`turnOrigin: sdk`), none a person's: a harness drove it.
    let origins: Vec<&str> = entries
        .iter()
        .filter(|e| e["type"] == "user" && e["isMeta"] != true && e["isCompactSummary"] != true)
        .filter_map(|e| e["turnOrigin"].as_str())
        .collect();
    let by_program = !origins.is_empty() && origins.iter().all(|o| *o == "sdk");
    let seg = segment(&entries, Harness::ClaudeCode);
    drop(entries);
    if seg.prompts.is_empty() || (owned && seg.prompts.len() == 1) || by_program {
        return None;
    }
    let short = too_short(seg.prompts.len(), seg.calls, &seg.trace);
    let replies = feedback_candidates(&seg.replies);
    let end = (!short).then(|| {
        // The conversation it is, as the hooks name it: resumed with them on, it goes on as one.
        let mut args = json!({"session_id": id, "thread": id, "harness": Harness::ClaudeCode.name(),
                              "transcript": seg.trace,
                              "occurred_at": (start * 1e6) as i64});
        // The repository it ran in, as the hooks name it: the skills it loaded are that repository's, and what is
        // learned from it lands on that repository's entity. One not on GitHub goes by its name alone, as the hooks
        // open a session with. A checkout gone since says none, and so does a session with no folder recorded: an empty
        // one would be read as the folder `index` runs in.
        let at = json!({ "cwd": home });
        if !home.is_empty()
            && let Some(r) = super::github_slug(&at).or_else(|| super::git_repo(&at))
        {
            args["repo"] = json!(r);
        }
        if let Some(t) = seg.prompts.first() {
            args["task"] = json!(clip(&redact(t), 1_000));
        }
        if let Some(o) = &seg.outcome {
            args["outcome"] = json!(o);
        }
        if let Some(u) = &seg.usage {
            args["usage"] = u.clone();
        }
        if let Some(n) = &seg.name {
            args["name"] = json!(redact(n));
        }
        args
    });
    let root = Some(super::repo_root(&json!({ "cwd": cwd }))).filter(|r| r.is_dir());
    Some(Session {
        id,
        repo,
        start,
        prompts: seg.prompts.len(),
        calls,
        stand: if short { Stand::Short } else { Stand::Send },
        marks,
        fresh: path
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| secs(t) > unix_now() - IN_USE),
        end,
        root,
        servers,
        replies,
    })
}

/// How the line the hooks give a session's agent starts, before the memory's id for the session.
const MARK: &str = "AmpUp Memory session: ";

/// The ids in transcript entry `line` that a hook of ours wrote: those its context has a line starting with ([`MARK`]).
/// The same words anywhere else (a file read, a message quoting another session) say nothing of this one.
fn hook_ids(line: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return vec![];
    };
    let said = &v["attachment"];
    if said["type"] != "hook_additional_context" {
        return vec![];
    }
    let texts: Vec<&str> = match &said["content"] {
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
        c => c.as_str().into_iter().collect(),
    };
    texts
        .iter()
        .flat_map(|t| t.lines())
        .filter_map(|l| l.strip_prefix(MARK)?.split_whitespace().next())
        .map(String::from)
        .collect()
}

/// Says what becomes of each session ([`Stand`]), by what this memory (its org, for this person) had of it: asked by
/// id, never by what a transcript says, which names no org. Where it can't be asked (nobody signed in, a server from
/// before `sessions_had`) or can't tell all (`erases`), a session the hooks marked counts as kept; where it doesn't answer, nothing is sent.
async fn settle(client: &Client, sessions: &mut [Session], opts: &Options) -> Result<()> {
    let mut had: HashMap<String, bool> = HashMap::new();
    // Whether the hooks' mark says a session is kept, for want of an answer.
    let mut by_mark = client.unsigned_remote();
    let ids: Vec<&String> = sessions
        .iter()
        .filter(|_| !by_mark)
        .flat_map(|s| std::iter::once(&s.id).chain(&s.marks))
        .collect();
    if by_mark {
        eprintln!(
            "Nobody is signed in to {}, so which sessions it has isn't known: those that ran with AmpUp Memory on count \
             as kept.",
            client.url
        );
    }
    for some in ids.chunks(1000) {
        let ask = json!({"op": "sessions_had", "harness": Harness::ClaudeCode.name(), "ids": some});
        match client.post("/browse", &ask).await {
            Ok(v) => {
                if v["erases"] == true && !by_mark {
                    eprintln!(
                        "{} erases what people forget, so it can't tell those sessions from ones it never had: those \
                         that ran with AmpUp Memory on count as kept.",
                        client.url
                    );
                    by_mark = true;
                }
                for (key, kept) in [("kept", true), ("not_kept", false)] {
                    for id in v[key].as_array().into_iter().flatten() {
                        had.insert(id.as_str().unwrap_or_default().into(), kept);
                    }
                }
            }
            Err(e) => {
                let old = format!("{e:#}").contains("unknown op");
                if !old && opts.send && crate::settings::CAPTURE.get() {
                    return Err(e.context(
                        "couldn't check which sessions the memory has, so nothing was sent: run it again",
                    ));
                }
                eprintln!(
                    "Which sessions {} has isn't known ({}): those that ran with AmpUp Memory on count as kept.",
                    client.url,
                    if old {
                        "it is older than this client".into()
                    } else {
                        format!("{e:#}")
                    }
                );
                by_mark = true;
                break;
            }
        }
    }
    let here = std::env::var("CLAUDE_CODE_SESSION_ID").ok();
    let (sent, unsaved) = (sent_before(client), unsaved());
    for s in sessions {
        let of: Vec<bool> = std::iter::once(&s.id)
            .chain(&s.marks)
            .filter_map(|id| had.get(id).copied())
            .collect();
        s.stand = match s.stand {
            _ if of.contains(&true) => Stand::Kept,
            _ if !of.is_empty() || unsaved.contains(&s.id) => Stand::NotKept,
            Stand::Short => Stand::Short,
            _ if by_mark && (sent.contains(&s.id) || !s.marks.is_empty()) => Stand::Kept,
            // Sent from here once, and this memory has nothing of it now: deleted since.
            _ if sent.contains(&s.id) => Stand::NotKept,
            _ if s.fresh || here.as_ref() == Some(&s.id) => Stand::InUse,
            _ => Stand::Send,
        };
        if s.stand != Stand::Send {
            s.end = None;
        }
    }
    Ok(())
}

/// The sessions that ran here with `AMPUP_MEMORY_CAPTURE=off`, one id a line ([`mark_unsaved`]).
fn unsaved_file() -> PathBuf {
    crate::client::config_dir().join("indexed").join("unsaved")
}

fn unsaved() -> HashSet<String> {
    ids_in(&unsaved_file())
}

/// Lists session `id` as run with saving off: its transcript looks like any other's, and an index into an org it
/// didn't run in would send it.
pub(crate) fn mark_unsaved(id: &str) {
    if !id.is_empty() && !unsaved().contains(id) {
        add_id(&unsaved_file(), id);
    }
}

/// The `SKILL.md` files of the projects `sessions` ran in (each checkout's `.claude/skills`, the checkout still on this
/// machine), each as `<repo>/.claude/skills/<name>/SKILL.md` with its text, once a repository however many checkouts it
/// has: a project's own skills, never one the memory wrote there (the team's, which carry
/// [`super::team_skills::MARK`]) nor AmpUp Memory's own, nor the person's own ([`personal_skills`]), which a session run
/// in their home directory has there too.
fn project_skills<'a>(sessions: impl IntoIterator<Item = &'a Session>) -> Vec<(String, String)> {
    let roots: BTreeSet<(&PathBuf, &str)> = sessions
        .into_iter()
        .filter_map(|s| Some((s.root.as_ref()?, s.repo.as_str())))
        .collect();
    let personal = super::team_skills::skills_dir().and_then(|d| d.canonicalize().ok());
    let mut seen = HashSet::new();
    let mut out = vec![];
    for (root, name) in roots {
        let dir = root.join(".claude").join("skills");
        if personal.is_some() && dir.canonicalize().ok() == personal {
            continue;
        }
        let Ok(found) = crate::skills::found(&dir) else {
            continue;
        };
        let repo = root
            .file_name()
            .map_or_else(|| "repo".into(), |n| n.to_string_lossy().into_owned());
        for (shown, path) in found {
            let theirs = path
                .parent()
                .is_some_and(|d| d.join(super::team_skills::MARK).exists());
            let Ok(body) = std::fs::read_to_string(&path) else {
                continue;
            };
            if theirs
                || crate::hook_install::skills::ours(&body)
                || body.len() > crate::skills::MAX_BYTES
            {
                continue;
            }
            if seen.insert((name, shown.clone())) {
                out.push((format!("{repo}/.claude/skills/{shown}"), body));
            }
        }
    }
    out
}

/// The run's counts for the console: `found` is what the other three add up to.
fn counts(sessions: &[Session], days: u64) -> Value {
    let (send, kept, short) = (
        count(sessions, Stand::Send),
        count(sessions, Stand::Kept),
        count(sessions, Stand::Short),
    );
    json!({"days": days, "found": send + kept + short, "toSend": send, "kept": kept, "short": short})
}

/// The sessions neither sent, kept nor too short, for the end of a line of those: none said where there are none.
fn left_out(not_kept: usize, in_use: usize) -> String {
    let mut out = String::new();
    if not_kept > 0 {
        out.push_str(&format!("; {not_kept} left out as forgotten or not saved"));
    }
    if in_use > 0 {
        out.push_str(&format!("; {in_use} still in use, to index another time"));
    }
    out
}

/// Whether the memory's server is sent parts of the sessions, kept already or not, to write the page from ([`insights`]).
fn excerpts(opts: &Options) -> bool {
    opts.open && opts.notes > 0 && opts.notes_with == NotesWith::Memory
}

/// Where a run goes and what of it, for the person to say yes to: the org and its server, each repository with the
/// sessions it would send and the skills its `.claude/skills` has, the most sessions first, and who would read those.
fn going(client: &Client, sessions: &[Session], opts: &Options) -> String {
    let mut by: BTreeMap<&str, Vec<&Session>> = BTreeMap::new();
    for s in sessions {
        by.entry(&s.repo).or_default().push(s);
    }
    let mut repos: Vec<(usize, usize, &str)> = by
        .into_iter()
        .map(|(repo, of)| {
            let skills = project_skills(of.iter().copied()).len();
            (
                of.iter().filter(|s| s.stand == Stand::Send).count(),
                skills,
                repo,
            )
        })
        .filter(|(send, skills, _)| send + skills > 0)
        .collect();
    repos.sort_by_key(|r| std::cmp::Reverse((r.0, r.1)));
    let org = match (client.org.as_deref(), client.team.as_deref()) {
        (Some(o), Some(t)) => format!("org {o}, team {t}, at "),
        (Some(o), None) => format!("org {o} at "),
        (None, _) => String::new(),
    };
    let mut out = format!("Goes to: {org}{}\n", client.url);
    for (send, skills, repo) in &repos {
        out.push_str(&format!(
            "  {repo}: {send} sessions, {skills} project skills\n"
        ));
    }
    let marked = sessions
        .iter()
        .filter(|s| s.stand == Stand::Send && !s.marks.is_empty())
        .count();
    if marked > 0 {
        out.push_str(&format!(
            "{marked} of these ran with AmpUp Memory on, but this org doesn't have them. If you turned saving off for \
             any, they will be sent too.\n"
        ));
    }
    if repos.iter().any(|r| r.1 > 0) {
        out.push_str(&match &opts.project_skills {
            Some(who) => format!("Project skills: read by {}.\n", crate::skills::readers(who)),
            None => "Project skills: none is imported unless you say who reads them (--project-skills me, org or \
                     group:<name>).\n"
                .into(),
        });
    }
    if repos.len() > 1 {
        out.push_str(
            "To leave some out, run this again with --skip-repos and their names (--skip-repos a,b).\n",
        );
    }
    if excerpts(opts) {
        out.push_str(
            "Memory Replay: Claude on this server reads your messages that read as corrections, and samples of your \
             costly connector calls, secrets blanked (--notes 0: none).\n",
        );
    }
    out
}

/// Imports `files` read by whom `share` says, but for the person's skills more people read already, which it names
/// instead: an import sets who reads every version of a skill, so it would take those from everyone else. An index is
/// never asked for that; `skills push` narrows one on purpose.
async fn import(
    client: &Client,
    files: Vec<(String, String)>,
    share: &str,
) -> Result<(crate::skills::Imported, Vec<String>)> {
    let there = match share {
        "org" => vec![],
        _ => client
            .post("/skills/review", &json!({"op": "imported"}))
            .await?["skills"]
            .as_array()
            .context("the memory didn't say which skills it has")?
            .clone(),
    };
    let (mut rest, mut left) = (vec![], vec![]);
    'files: for (path, body) in files {
        let name = crate::skills::import_name(&path, &body).unwrap_or_default();
        for s in there.iter().filter(|s| s["name"] == name.as_str()) {
            let s = client
                .post("/skills/review", &json!({"op": "get", "skill": s["key"]}))
                .await?;
            // Another person's isn't this import's to change: theirs is kept beside it.
            if s["may_share"] != false && s["share"] != "me" && s["share"] != share {
                left.push(name);
                continue 'files;
            }
        }
        rest.push((path, body));
    }
    let done = crate::skills::import(client, rest, false, share).await?;
    Ok((done, left))
}

/// What an import's line says of the skills [`import`] left out, and how the person narrows one all the same.
fn left_as_they_are(left: &[String], share: &str) -> String {
    match left {
        [] => String::new(),
        _ => format!(
            "; {} left as they are, as more people read them already ({}): to narrow one for everyone, \
             `ampup-memory-client skills push <its folder> --share {share}`",
            left.len(),
            left.join(", ")
        ),
    }
}

/// Imports the skills of the projects `sessions` ran in ([`project_skills`]), read by whom `share` says and only where
/// it says: the line that says what came of it. Never fails the run.
async fn save_skills(client: &Client, sessions: &[Session], share: Option<&str>) -> String {
    let files = project_skills(sessions);
    if files.is_empty() {
        return "none in these projects' .claude/skills".into();
    }
    let found = files.len();
    let Some(share) = share else {
        return format!(
            "{found} found in these projects' .claude/skills, none imported (--project-skills me, org or group:<name> \
             imports them)"
        );
    };
    // One the memory has already from a connected repository (the project's own, connected), or compiled, is skipped:
    // that one is the team's already.
    match import(client, files, share).await {
        Ok((done, left)) => {
            let mut line = format!(
                "{found} found in these projects' .claude/skills: {} imported, {} updated, {} unchanged; read by {}",
                done.imported.len(),
                done.updated.len(),
                done.unchanged.len(),
                crate::skills::readers(done.share.as_deref().unwrap_or(share))
            );
            line.push_str(&left_as_they_are(&left, share));
            if !done.skipped.is_empty() {
                line.push_str(&format!(
                    ", {} skipped as the memory's already (from a connected repository, or compiled)",
                    done.skipped.len()
                ));
            }
            if let Some((path, why)) = done.refused.first() {
                line.push_str(&format!("; {} refused ({path}: {why})", done.refused.len()));
            }
            line
        }
        Err(e) => format!("{found} found in these projects' .claude/skills, not imported: {e:#}"),
    }
}

/// The person's own skills (`~/.claude/skills`, where Claude Code loads them from), each as its folder's name, the
/// path it is sent as and its text: never one the memory wrote there (the team's) nor AmpUp Memory's own.
fn personal_skills() -> Vec<(String, String, String)> {
    let Some(dir) = super::team_skills::skills_dir() else {
        return vec![];
    };
    let Ok(found) = crate::skills::found(&dir) else {
        return vec![];
    };
    let mut out = vec![];
    for (shown, path) in found {
        // Only `<name>/SKILL.md`: a skill's own folder, the one Claude Code loads.
        let Some((name, rest)) = shown.split_once('/') else {
            continue;
        };
        if !rest.eq_ignore_ascii_case("SKILL.md")
            || path
                .parent()
                .is_some_and(|d| d.join(super::team_skills::MARK).exists())
        {
            continue;
        }
        let Ok(body) = std::fs::read_to_string(&path) else {
            continue;
        };
        if crate::hook_install::skills::ours(&body) || body.len() > crate::skills::MAX_BYTES {
            continue;
        }
        out.push((name.to_string(), format!("~/.claude/skills/{shown}"), body));
    }
    out
}

/// `--estimate`'s line on the person's own skills: which the memory has no skill of that name yet, and which it
/// has, so the person can choose which to import (`--personal-skills`). Nothing is sent.
async fn say_personal_skills(client: &Client) {
    let mine = personal_skills();
    if mine.is_empty() {
        println!("Your skills: none in ~/.claude/skills to import.");
        return;
    }
    let held: Option<HashSet<String>> = client
        .post("/skills/review", &json!({"op": "list"}))
        .await
        .ok()
        .and_then(|v| {
            v["skills"].as_array().map(|a| {
                a.iter()
                    .filter_map(|s| s["name"].as_str().map(str::to_string))
                    .collect()
            })
        });
    let names = |l: &[&(String, String, String)]| -> String {
        l.iter()
            .map(|s| s.0.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    match held {
        Some(held) => {
            // The memory's name for one is its file's, which its folder's may differ from.
            let (there, new): (Vec<_>, Vec<_>) = mine.iter().partition(|(_, shown, body)| {
                crate::skills::import_name(shown, body).is_some_and(|n| held.contains(&n))
            });
            println!(
                "Your skills in ~/.claude/skills: {} not in the memory yet ({}); {} it has a skill of that name already{}. \
                 None is imported unless you choose it (--personal-skills).",
                new.len(),
                if new.is_empty() {
                    "-".into()
                } else {
                    names(&new)
                },
                there.len(),
                if there.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", names(&there))
                },
            );
        }
        None => {
            let all: Vec<_> = mine.iter().collect();
            println!(
                "Your skills in ~/.claude/skills: {} ({}). None is imported unless you choose it (--personal-skills).",
                all.len(),
                names(&all)
            );
        }
    }
}

/// Imports the person's own skills that `chosen` names (`all`: every one [`personal_skills`] lists), read by whom
/// `share` says (`me`, the default: them alone): the line that says what came of it. Never fails the run.
async fn save_personal_skills(client: &Client, chosen: &[String], share: &str) -> String {
    let every = chosen.iter().any(|c| c == "all");
    let mine = personal_skills();
    let unknown: Vec<&str> = chosen
        .iter()
        .map(String::as_str)
        .filter(|c| *c != "all" && !mine.iter().any(|(n, _, _)| n == c))
        .collect();
    let files: Vec<(String, String)> = mine
        .into_iter()
        .filter(|(n, _, _)| every || chosen.contains(n))
        .map(|(_, shown, body)| (shown, body))
        .collect();
    let mut line = match files.is_empty() {
        true => "none imported".to_string(),
        false => match import(client, files, share).await {
            Ok((done, left)) => {
                let mut l = format!(
                    "{} imported, {} updated, {} unchanged; read by {}",
                    done.imported.len(),
                    done.updated.len(),
                    done.unchanged.len(),
                    crate::skills::readers(done.share.as_deref().unwrap_or(share))
                );
                l.push_str(&left_as_they_are(&left, share));
                if !done.skipped.is_empty() {
                    let s: Vec<&str> = done.skipped.iter().map(|(p, _)| p.as_str()).collect();
                    l.push_str(&format!(
                        ", {} skipped as the memory's already (from a connected repository, or compiled: {})",
                        s.len(),
                        s.join(", ")
                    ));
                }
                for (path, why) in &done.refused {
                    l.push_str(&format!("; refused {path}: {why}"));
                }
                l
            }
            Err(e) => format!("not imported: {e:#}"),
        },
    };
    if !unknown.is_empty() {
        line.push_str(&format!(
            "; not in ~/.claude/skills: {}",
            unknown.join(", ")
        ));
    }
    line
}

/// The session's tool calls in order, each with its repeat key and what it returned.
fn calls_of(entries: &[Value], cwd: &str) -> Vec<Call> {
    // What each call returned, by its id: (text, failed, images).
    let mut results: HashMap<&str, (String, bool, u64)> = HashMap::new();
    for e in entries.iter().filter(|e| e["type"] == "user") {
        for b in e["message"]["content"].as_array().into_iter().flatten() {
            if b["type"] == "tool_result"
                && let Some(id) = b["tool_use_id"].as_str()
            {
                let images = b["content"].as_array().map_or(0, |a| {
                    a.iter().filter(|c| c["type"] == "image").count() as u64
                });
                results.insert(
                    id,
                    (result_text(&b["content"]), b["is_error"] == true, images),
                );
            }
        }
    }
    let mut calls = vec![];
    // Where each call and each of the agent's own words stand in the transcript, for what it did after a call.
    let (mut at, mut words): (Vec<usize>, Vec<(usize, &str)>) = (vec![], vec![]);
    for (n, e) in entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e["type"] == "assistant" && e["isSidechain"] != true)
    {
        for b in e["message"]["content"].as_array().into_iter().flatten() {
            if b["type"] == "text" {
                if let Some(t) = b["text"].as_str().filter(|t| !t.trim().is_empty()) {
                    words.push((n, t));
                }
                continue;
            }
            if b["type"] != "tool_use" {
                continue;
            }
            at.push(n);
            let name = b["name"].as_str().unwrap_or_default();
            let input = &b["input"];
            let (out, failed, images) = b["id"]
                .as_str()
                .and_then(|id| results.get(id))
                .cloned()
                .unwrap_or_default();
            let tok = out.chars().count() as u64 / 4;
            let (kind, key) = keyed(name, input, cwd);
            let (kind, key) = match (failed, kind) {
                // A call that is no repeat when it works (a quick check, the memory's own tools and commands) is no
                // error of the work's when it fails either.
                (_, None) => (None, String::new()),
                // The person, or the harness's permissions, said no: nothing went wrong in the work.
                (true, _) if REFUSED.iter().any(|r| out.trim_start().starts_with(r)) => {
                    (None, String::new())
                }
                (true, _) => (Some("err"), signature(&out)),
                // A command or a tool that answers a line (a status, a task list ticked, a disk check) was called to
                // do or check something, not to learn what it said: no lesson to keep, however often it ran.
                (false, Some("run" | "lookup")) if tok < SMALL_ANSWER => (None, String::new()),
                (false, kind) => (kind, key),
            };
            let shown = super::compact(input);
            calls.push(Call {
                source: source_of(name, input),
                id: b["id"].as_str().unwrap_or_default().to_string(),
                tool: name.to_string(),
                sent: input.to_string().chars().count() as u64 / 4,
                images,
                kind: kind.filter(|_| !key.is_empty()),
                key: clip(&key, KEY_MAX),
                tok,
                after: 0,
                sample: format!("{name} {shown}\n-> {}", clip(&out, SAMPLE_MAX)),
                took: String::new(),
            });
        }
    }
    // What the agent did after a connector's costly answer: its next words, and the calls that followed.
    for i in 0..calls.len() {
        if !asks_question(&calls[i]) {
            continue;
        }
        let said = words
            .iter()
            .find(|(n, _)| *n > at[i])
            .map_or(String::new(), |(_, t)| clip(t, TOOK_WORDS));
        let next: Vec<String> = calls[i + 1..]
            .iter()
            .take(TOOK_CALLS)
            .map(|c| clip(c.sample.lines().next().unwrap_or_default(), 200))
            .collect();
        calls[i].took = format!("said: {said}\nthen: {}", next.join("\n      "));
    }
    // What came after an error, the steps that dealt with it: kept beside its own cost, not in it.
    for i in 0..calls.len() {
        if calls[i].kind == Some("err") {
            let after: u64 = calls[i + 1..].iter().take(AFTER_ERROR).map(|c| c.tok).sum();
            let next: Vec<String> = calls[i + 1..]
                .iter()
                .take(AFTER_ERROR)
                .map(|c| clip(c.sample.lines().next().unwrap_or_default(), 300))
                .collect();
            calls[i].after = after;
            if !next.is_empty() {
                calls[i]
                    .sample
                    .push_str(&format!("\nThe steps after it:\n{}", next.join("\n")));
            }
        }
    }
    calls
}

/// The sources the console connects, as `source_of` names them; the console's onboarding offers the ones a
/// person's sessions reached first.
const SOURCES: [&str; 11] = [
    "github",
    "slack",
    "linear",
    "sentry",
    "hubspot",
    "salesforce",
    "dynamics",
    "gong",
    "granola",
    "fireflies",
    "fathom",
];

/// Which connectable source a tool call reached, if any: an MCP server's tool named for it
/// (`mcp__linear__list_issues`, `mcp__plugin_sentry_sentry__...`), a page of its site fetched, or its command line
/// run (`gh`, `sentry-cli`, `sf`). Only the source's name is kept, never what was asked of it.
fn source_of(name: &str, input: &Value) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    if let Some(server) = lower.strip_prefix("mcp__") {
        // The server's part of the name: `linear` in `mcp__linear__x`, `plugin_sentry_sentry` in a plugin's.
        let server = server.split("__").next().unwrap_or_default();
        let named = |s: &str| server.split(['_', '-']).any(|w| w == s);
        return SOURCES
            .iter()
            .copied()
            .find(|s| named(s))
            .or_else(|| (named("dynamics") || named("dynamics365")).then_some("dynamics"));
    }
    match name {
        "WebFetch" => {
            let url = input["url"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase();
            let host = url
                .split("://")
                .nth(1)
                .unwrap_or(&url)
                .split(['/', '?', '#'])
                .next()
                .unwrap_or_default()
                .to_string();
            let on = |d: &str| host == d || host.ends_with(&format!(".{d}"));
            [
                ("github.com", "github"),
                ("slack.com", "slack"),
                ("linear.app", "linear"),
                ("sentry.io", "sentry"),
                ("hubspot.com", "hubspot"),
                ("salesforce.com", "salesforce"),
                ("force.com", "salesforce"),
                ("dynamics.com", "dynamics"),
                ("gong.io", "gong"),
                ("granola.ai", "granola"),
                ("fireflies.ai", "fireflies"),
                ("fathom.video", "fathom"),
            ]
            .into_iter()
            .find(|(d, _)| on(d))
            .map(|(_, s)| s)
        }
        "Bash" => {
            let cmd = input["command"].as_str().unwrap_or_default();
            // Each command of a chain, by its first word: `cd x && gh pr view 1`.
            cmd.split(['&', ';', '|', '\n'])
                .filter_map(|part| part.split_whitespace().next())
                .find_map(|word| match word.rsplit('/').next().unwrap_or(word) {
                    "gh" => Some("github"),
                    "sentry-cli" => Some("sentry"),
                    "sf" | "sfdx" => Some("salesforce"),
                    _ => None,
                })
        }
        _ => None,
    }
}

/// A call's kind of repeat and its key; none for one that isn't a repeat (an edit, a quick check).
fn keyed(name: &str, input: &Value, cwd: &str) -> (Option<&'static str>, String) {
    let s = |k: &str| input[k].as_str().unwrap_or_default();
    match name {
        "Read" | "NotebookRead" => (Some("read"), relative(s("file_path"), cwd)),
        "Grep" => (
            Some("search"),
            format!("grep {} {}", s("pattern"), relative(s("path"), cwd))
                .trim()
                .to_string(),
        ),
        "Glob" => (Some("search"), format!("glob {}", s("pattern"))),
        "WebFetch" => (Some("lookup"), s("url").to_string()),
        "WebSearch" => (Some("lookup"), format!("search: {}", s("query"))),
        "Task" | "Agent" => {
            let d = match s("description") {
                "" => s("prompt"),
                d => d,
            };
            (Some("agent"), clip(d, 120))
        }
        "Bash" => {
            let whole: String = s("command")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            // What it does after any `cd <dir> &&`: the command is the same from wherever it was typed.
            let mut cmd = whole.as_str();
            while let Some(rest) = cmd.strip_prefix("cd ").and_then(|r| r.split_once(" && ")) {
                cmd = rest.1;
            }
            let mut words = cmd.split(' ');
            let first = words.next().unwrap_or_default();
            let second = words.next().unwrap_or_default();
            // Its first step's file, when it only reads one (`sed -n 1,80p src/a.rs; grep ...`): a file read.
            let step = cmd.split([';', '|', '&']).next().unwrap_or_default();
            let file = step
                .split(' ')
                .skip(1)
                .filter(|w| !w.starts_with('-') && !w.contains(['>', '<', '$', '*', '\'', '"']))
                .filter(|w| w.contains('.') || w.contains('/'))
                .last();
            if cmd.is_empty()
                || QUICK.contains(&first)
                || (first == "git" && GIT_QUICK.contains(&second))
                || first.contains("ampup-memory")
            {
                (None, String::new())
            } else if let (true, Some(f)) = (READS.contains(&first), file) {
                (Some("read"), relative(f, cwd))
            } else if SEARCH.contains(&first) {
                (Some("search"), cmd.to_string())
            } else {
                (Some("run"), cmd.to_string())
            }
        }
        n if n.starts_with("mcp__") => {
            let tool = n.rsplit("__").next().unwrap_or(n);
            // One asked nothing (`{}`) reads where things stand now (a status, a list): no answer that holds.
            let asked_nothing = input
                .as_object()
                .is_none_or(|o| o.values().all(|v| v.is_null()));
            match super::transcripts::memory_tool(tool) || asked_nothing {
                true => (None, String::new()),
                false => (
                    Some("lookup"),
                    format!("{tool}:{}", clip(&input.to_string(), 160)),
                ),
            }
        }
        _ => (None, String::new()),
    }
}

/// The names `entries`' MCP servers gave themselves (a Claude Code transcript's instructions attachments), by server
/// id ([`server_names`]).
pub fn named_servers(entries: &[Value]) -> HashMap<String, String> {
    let mut named = HashMap::new();
    for v in entries.iter().filter(|v| v["type"] == "attachment") {
        server_names(&v["attachment"], &mut named);
    }
    named
}

/// The names MCP servers gave themselves in their instructions (`## <server id> <Name>: …`), from an attachment that
/// adds them: only a short capitalised phrase is taken as a name, never the first words of a sentence.
fn server_names(attachment: &Value, into: &mut HashMap<String, String>) {
    for b in attachment["addedBlocks"].as_array().into_iter().flatten() {
        let Some(rest) = b.as_str().and_then(|t| t.strip_prefix("## ")) else {
            continue;
        };
        let Some((id, after)) = rest.split_once(char::is_whitespace) else {
            continue;
        };
        let Some((head, _)) = after.trim_start().split_once(':') else {
            continue;
        };
        let words: Vec<&str> = head.split_whitespace().collect();
        if (1..=3).contains(&words.len())
            && words
                .iter()
                .all(|w| w.chars().next().is_some_and(char::is_uppercase))
        {
            into.insert(id.to_string(), words.join(" "));
        }
    }
}

/// An MCP tool's server and tool (`mcp__<server>__<tool>`); none for one of the host's own tools.
fn mcp_parts(name: &str) -> Option<(&str, &str)> {
    name.strip_prefix("mcp__")?.split_once("__")
}

/// What a connector is called on the page: the name it gave itself, else one its server id spells out
/// (`claude_ai_Gmail`, `plugin_slack_slack`), else its id.
fn connector_name(id: &str, named: &HashMap<String, String>) -> String {
    if let Some(n) = named.get(id) {
        return n.clone();
    }
    if let Some(n) = id.strip_prefix("claude_ai_") {
        return n.replace('_', " ");
    }
    if id.starts_with("plugin_") {
        return id.rsplit('_').next().unwrap_or(id).to_string();
    }
    id.to_string()
}

/// The tools' output by connector (an MCP server, merged by name where two ids are one service), each with its
/// tools, the costliest first; the host's own tools as one row beside them, and the memory's own tools apart.
fn connectors(sessions: &[Session]) -> Value {
    #[derive(Default)]
    struct Tally {
        calls: u64,
        out: u64,
        sent: u64,
        images: u64,
        sessions: HashSet<usize>,
    }
    impl Tally {
        fn add(&mut self, i: usize, c: &Call) {
            self.calls += 1;
            self.out += c.tok;
            self.sent += c.sent;
            self.images += c.images;
            self.sessions.insert(i);
        }
        fn cost(&self) -> u64 {
            self.out + self.images * IMAGE_TOKENS
        }
        fn json(&self) -> Value {
            json!({"calls": self.calls, "out_tok": self.out, "sent_tok": self.sent, "images": self.images,
                   "image_tok": self.images * IMAGE_TOKENS, "sessions": self.sessions.len(),
                   "avg_out_tok": self.cost() / self.calls.max(1)})
        }
    }
    let mut named: HashMap<String, String> = HashMap::new();
    for s in sessions {
        named.extend(s.servers.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    // By connector name: its ids, its tally and its tools'.
    type Conn = (BTreeSet<String>, Tally, HashMap<String, Tally>);
    let mut by: HashMap<String, Conn> = HashMap::new();
    let (mut host, mut host_tools, mut memory) = (
        Tally::default(),
        HashMap::<String, Tally>::new(),
        Tally::default(),
    );
    for (i, s) in sessions.iter().enumerate() {
        for c in &s.calls {
            match mcp_parts(&c.tool) {
                _ if super::transcripts::memory_tool(&c.tool) => memory.add(i, c),
                Some((server, tool)) => {
                    let e = by
                        .entry(connector_name(server, &named).to_lowercase())
                        .or_default();
                    e.0.insert(server.to_string());
                    e.1.add(i, c);
                    e.2.entry(tool.to_string()).or_default().add(i, c);
                }
                None => {
                    host.add(i, c);
                    host_tools.entry(c.tool.clone()).or_default().add(i, c);
                }
            }
        }
    }
    let tools_json = |tools: &HashMap<String, Tally>, max: usize| {
        let mut t: Vec<(&String, &Tally)> = tools.iter().collect();
        t.sort_by_key(|(n, t)| (std::cmp::Reverse(t.cost()), (*n).clone()));
        t.into_iter()
            .take(max)
            .map(|(n, t)| {
                let mut v = t.json();
                v["tool"] = json!(n);
                v
            })
            .collect::<Vec<_>>()
    };
    let mut rows: Vec<(u64, Value)> = by
        .values()
        .map(|(ids, t, tools)| {
            let first = ids.iter().next().cloned().unwrap_or_default();
            let mut name = connector_name(&first, &named);
            // An id with no name of its own is told apart by what it does.
            if name == first && first.len() >= 32 {
                let mut top: Vec<(&String, &Tally)> = tools.iter().collect();
                top.sort_by_key(|(_, t)| std::cmp::Reverse(t.calls));
                name = format!(
                    "{} ({})",
                    &first[..8],
                    top.iter()
                        .take(3)
                        .map(|(n, _)| n.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            let mut v = t.json();
            v["name"] = json!(name);
            v["ids"] = json!(ids);
            v["tools"] = json!(tools_json(tools, 12));
            (t.cost(), v)
        })
        .collect();
    rows.sort_by_key(|(c, _)| std::cmp::Reverse(*c));
    let mut h = host.json();
    h["tools"] = json!(tools_json(&host_tools, 10));
    json!({
        "image_tokens_each": IMAGE_TOKENS,
        "connectors": rows.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
        "host": h,
        "memory": memory.json(),
    })
}

/// `path` from the session's directory, when it is under it.
fn relative(path: &str, cwd: &str) -> String {
    match (cwd.is_empty(), path.strip_prefix(cwd)) {
        (false, Some(rest)) => rest.trim_start_matches('/').to_string(),
        _ => path.to_string(),
    }
}

/// An error, by what it said: its first line that says what went wrong, numbers and paths taken out, so the same
/// failure reads the same in each session.
fn signature(out: &str) -> String {
    let lines: Vec<&str> = out
        .lines()
        .map(|l| l.trim())
        .map(|l| {
            l.trim_start_matches("<tool_use_error>")
                .trim_end_matches("</tool_use_error>")
                .trim()
        })
        .map(|l| l.trim_start_matches('#').trim())
        .filter(|l| {
            !l.is_empty()
                && !l.starts_with("Exit code")
                && !matches!(*l, "Error" | "Error:" | "error")
        })
        .collect();
    let line = lines
        .iter()
        .find(|l| {
            let l = l.to_ascii_lowercase();
            l.contains("error")
                || l.contains("failed")
                || l.contains("not found")
                || l.contains("panicked")
        })
        .or(lines.first())
        .copied()
        .unwrap_or_default();
    let words: Vec<String> = line
        .split_whitespace()
        .map(|w| match w.contains('/') {
            true => "<path>".to_string(),
            false => w
                .chars()
                .map(|c| if c.is_ascii_digit() { 'N' } else { c })
                .collect(),
        })
        .collect();
    // A bare path or a word (`<path>`, `Dockerfile`) says nothing of what went wrong: no error to know again by it.
    if words
        .iter()
        .filter(|w| w.chars().any(char::is_alphabetic) && *w != "<path>")
        .count()
        < 3
    {
        return String::new();
    }
    clip(&words.join(" "), 160)
}

/// What was repeated across sessions of the same repository, the costliest first.
fn repeats(sessions: &[Session]) -> Vec<Repeat<'_>> {
    // By (repo, kind, key): each session that went for it, and its tokens.
    type Seen = (Vec<(usize, u64)>, u64);
    let mut by: BTreeMap<(&str, &str, &str), Seen> = BTreeMap::new();
    for (i, s) in sessions.iter().enumerate() {
        for c in &s.calls {
            let Some(kind) = c.kind else { continue };
            let seen = by
                .entry((s.repo.as_str(), kind, c.key.as_str()))
                .or_default();
            match seen.0.last_mut() {
                Some(last) if last.0 == i => last.1 += c.tok,
                _ => seen.0.push((i, c.tok)),
            }
            // The steps after an error, in the sessions after the first that hit it.
            if seen.0.first().is_some_and(|f| f.0 != i) {
                seen.1 += c.after;
            }
        }
    }
    let mut out: Vec<Repeat> = by
        .into_iter()
        .filter(|(_, v)| v.0.len() > 1)
        // Re-spending a few dozen tokens is no lesson missed: it is left out of the page and its totals alike.
        .filter(|(_, v)| v.0.iter().skip(1).map(|s| s.1).sum::<u64>() + v.1 >= NOTE_WORTH)
        .map(|((repo, kind, key), (sessions, after))| Repeat {
            kind,
            key,
            repo,
            sessions,
            after,
        })
        .collect();
    out.sort_by_key(|r| std::cmp::Reverse(r.weight()));
    out
}

/// Tokens a model's answer takes, about, per thing it answers about: a lesson of advice (title, when, do, why, the
/// quotes it comes from), a connector's fact tables (tables, predicates and 3 to 5 example rows) and a costly call's
/// label (twelve short fields). Read off the answers' schemas, not measured: for the estimate before it is asked.
const ADVICE_OUT_TOKENS: u64 = 150;
const TABLES_OUT_TOKENS: u64 = 600;
const LABEL_OUT_TOKENS: u64 = 120;
/// The lessons of advice one answer gives, at most (the prompt says so).
const ADVICE_MAX: usize = 12;

/// What `index` would read, send and spend, said before it runs (`--estimate`): the sessions, those it would send
/// and those too short to, and the tokens: what the model that writes the advice and fact tables is asked and about
/// what it writes back (on whose model `--notes-with` names; none where no page would be written, the one place they
/// show), and what the memory reads of the sessions sent (on the memory's own account, whoever writes them). About
/// four characters a token.
fn say_estimate(sessions: &[Session], opts: &Options) -> Value {
    // Only those to send have one still ([`settle`]).
    let sent_chars: usize = sessions
        .iter()
        .filter_map(|s| s.end.as_ref())
        .map(|e| e["transcript"].as_str().map_or(0, str::len))
        .sum();
    // What the model is asked (`insights`), priced as it would be sent: the prompts and their answers' schemas; and
    // what it writes back. Asked only where the page is written, as `run` does.
    let page = opts.open || !opts.send;
    let asks = match (opts.notes, opts.send, opts.notes_with) {
        (0, _, _) => Err("no model asked (--notes 0)"),
        _ if !page => Err(
            "no model is asked for advice or fact tables, as no page is written (--open writes the Memory Replay page \
             with them, and adds the model's tokens)",
        ),
        (_, false, NotesWith::Memory) => Err(
            "its server writes no advice or fact tables (--notes-with claude has your own Claude Code write them)",
        ),
        _ => {
            let fb = feedback_asked(sessions);
            let sc = schema_asked(sessions, &connectors(sessions));
            let (qa, _, _) = questions_asked(sessions);
            let size = |prompt: Result<String>, schema: Value, n: usize| match n {
                0 => 0,
                _ => (prompt.unwrap_or_default().len() + schema.to_string().len()) as u64 / 4,
            };
            // Out: a best guess from the answers' shapes. Every costly call gets a label and every connector its
            // tables (or a line why not); the advice is fewer lessons than messages, so its share is the most it
            // writes ([`ADVICE_MAX`]).
            let out = fb.len().min(ADVICE_MAX) as u64 * ADVICE_OUT_TOKENS
                + sc.len() as u64 * TABLES_OUT_TOKENS
                + qa.len() as u64 * LABEL_OUT_TOKENS;
            Ok((
                size(feedback_prompt(&fb), feedback_schema(), fb.len())
                    + size(schema_prompt(&sc), schema_schema(), sc.len())
                    + size(questions_prompt(&qa), questions_schema(), qa.len()),
                out,
                (fb.len(), sc.len(), qa.len()),
            ))
        }
    };
    let by = match opts.notes_with {
        NotesWith::Memory => "the memory's server (nothing to set up)",
        NotesWith::Claude => "your own Claude Code (your sign-in, your plan)",
    };
    println!(
        "Last {} days: {} Claude Code sessions. Would send {} to the memory ({} kept already, {} too short to keep{}).",
        opts.days,
        sessions.len(),
        count(sessions, Stand::Send),
        count(sessions, Stand::Kept),
        count(sessions, Stand::Short),
        left_out(
            count(sessions, Stand::NotKept),
            count(sessions, Stand::InUse)
        )
    );
    let read = match opts.send {
        true => format!(
            "the memory reads ~{} of the sessions sent, on its own account",
            short(sent_chars as u64 / 4)
        ),
        false => "nothing is sent to the memory (--report-only)".into(),
    };
    match &asks {
        Err(why) => println!("Tokens, about: {read}; {why}."),
        Ok((tokens, out, (fb, sc, qa))) => println!(
            "Tokens, about: Claude on {by} reads ~{} and writes ~{} for advice from {fb} of your messages, fact \
             tables for {sc} connectors and what your agents took from {qa} costly connector calls; {read}.",
            short(*tokens),
            short(*out)
        ),
    }
    println!("Estimate only: no session was sent and no model was asked.");
    let (model_in, model_out) = asks.map_or((0, 0), |a| (a.0, a.1));
    let mut run = counts(sessions, opts.days);
    // What the model is asked (`modelIn`) and writes back (`modelOut`, the estimate from the answers' shapes above, not
    // measured), 0 where no model would be asked. `notesIn`/`notesOut` repeat them for consoles from before `modelIn`:
    // drop them once the console reads `modelIn`.
    run["tokens"] = json!({"read": sent_chars as u64 / 4, "modelIn": model_in, "modelOut": model_out,
                           "notesIn": model_in, "notesOut": model_out});
    run
}

/// The org's console, told how a backfill is going so its first-run page can show the estimate and the progress
/// without the person saying anything: counts and codes alone (never a session's text, a repeat or a note), sent
/// with the person's own sign-in to the console the server names (`/doctor`'s `console`, else
/// `AMPUP_MEMORY_CONSOLE_URL`). Nothing is told where no console is known or no org is selected, and telling
/// never holds a run up or fails it.
#[derive(Clone)]
struct Console {
    /// `<console>/orgs/<org>/onboarding/index`, and the bearer to send it.
    to: Option<(String, String)>,
    /// Where the org's console shows the run: its first-run page.
    page: Option<String>,
    http: reqwest::Client,
    /// What every report of this run carries: the days and what was found.
    run: Value,
}

/// Whether `url` is this machine's: `http(s)://localhost`, `127.0.0.1` or `[::1]`, with any port and path.
fn on_this_machine(url: &str) -> bool {
    let rest = url
        .trim()
        .strip_prefix("http://")
        .or_else(|| url.trim().strip_prefix("https://"))
        .unwrap_or("");
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    // No user-info: `http://localhost@elsewhere` names elsewhere.
    if authority.contains('@') {
        return false;
    }
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority.split(':').next().unwrap_or(""),
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// How long the console has to take a report.
const TELL_WAIT: Duration = Duration::from_secs(4);

impl Console {
    async fn of(client: &Client) -> Self {
        let mut page = None;
        let to = async {
            if client.unsigned_remote() {
                return None;
            }
            let org = client.org.as_deref()?;
            // The console the server names: it holds this sign-in already. One named here instead
            // (`AMPUP_MEMORY_CONSOLE_URL`, which anything that sets this process's environment can) is told only
            // on this machine, so a sign-in never goes to a host the server didn't name.
            let base = match crate::settings::CONSOLE_URL.readable() {
                Some(v) if on_this_machine(&v) => v,
                _ => tokio::time::timeout(TELL_WAIT, client.get("/doctor"))
                    .await
                    .ok()?
                    .ok()?["console"]
                    .as_str()?
                    .to_string(),
            };
            // Never in the clear to another machine.
            if !base.starts_with("https://") && !on_this_machine(&base) {
                return None;
            }
            page = Some(format!(
                "{}/o/{}/start",
                base.trim_end_matches('/'),
                super::path_segment(org)
            ));
            let bearer = client.bearer().await.ok()??;
            Some((
                format!(
                    "{}/orgs/{}/onboarding/index",
                    base.trim_end_matches('/'),
                    super::path_segment(org)
                ),
                bearer,
            ))
        }
        .await;
        Console {
            to,
            page,
            http: reqwest::Client::builder()
                .timeout(TELL_WAIT)
                .user_agent(concat!("ampup-memory-client/", env!("CARGO_PKG_VERSION")))
                .build()
                .expect("http client"),
            run: Value::Null,
        }
    }

    /// Reports `state` with this run's counts and `more` laid over them.
    async fn tell(&self, state: &str, more: Value) {
        let Some((url, bearer)) = &self.to else {
            return;
        };
        let mut body = self.run.clone();
        if !body.is_object() {
            return;
        }
        body["state"] = json!(state);
        if let Some(m) = more.as_object() {
            for (k, v) in m {
                body[k] = v.clone();
            }
        }
        let _ = self
            .http
            .post(url)
            .bearer_auth(bearer)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await;
    }
}

/// What sending the sessions did.
#[derive(Default)]
struct Indexed {
    server: String,
    sent: usize,
    already: usize,
    /// Too short to keep ([`too_short`]), not sent.
    short: usize,
    /// Had here before and not kept, not sent ([`Stand::NotKept`]).
    not_kept: usize,
    /// Still going on, not sent ([`Stand::InUse`]).
    in_use: usize,
    failed: usize,
    error: Option<String>,
    /// Why nothing was sent.
    skipped: Option<String>,
}

/// Sessions [`send`] has in flight at once: two, so the next commits while one waits for its own (the server writes
/// ends that arrive together in one group commit). Each commit makes the server build its memory's state again, so
/// more at once is a burst a busy server pays for in memory.
const SENDING: usize = 2;
/// How long one session's end may take to answer: it waits for its commit, which a busy server can take a minute
/// or more over.
const SEND_WAIT: Duration = Duration::from_secs(180);
/// Tries for each session's end that went unanswered. One that timed out may have landed all the same: sent again,
/// the server finds it ended, and it counts as there already.
const SEND_TRIES: u32 = 3;
/// How long [`send`] waits once the server stopped answering (restarting, say) before it sends again.
const SEND_PAUSE: Duration = Duration::from_secs(30);
/// How long the server may go on answering nothing before [`send`] stops: longer than a server takes to restart.
const SEND_DOWN_FOR: Duration = Duration::from_secs(15 * 60);
/// Sessions in a row the server refused before [`send`] stops: it refuses them all.
const SEND_GIVE_UP: usize = 20;

/// Where the sessions an index sent to this memory (its server, org, team and scope, for `person`; none before they
/// were told apart) are listed, one id a line. The memory says which it had ([`settle`]); this says it of one deleted
/// there for good since, and where the memory can't say. Never cleared: a session the person forgot isn't sent again.
fn sent_file(client: &Client, person: Option<&str>) -> PathBuf {
    use sha2::{Digest, Sha256};
    let to = [
        Some(client.url.as_str()),
        client.org.as_deref(),
        client.team.as_deref(),
        client.scope.as_deref(),
    ]
    .into_iter()
    .chain(person.map(Some))
    .map(Option::unwrap_or_default)
    .collect::<Vec<_>>()
    .join("\n");
    let name: String = Sha256::digest(to.as_bytes())[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    crate::client::config_dir().join("indexed").join(name)
}

/// Who is signed in to this memory here.
fn person(client: &Client) -> Option<String> {
    crate::init::signed_in_as(&client.url, client.org.as_deref()?)
}

/// The sessions an earlier index sent to this memory ([`sent_file`]).
fn sent_before(client: &Client) -> HashSet<String> {
    let mut sent = ids_in(&sent_file(client, None));
    if let Some(p) = person(client) {
        sent.extend(ids_in(&sent_file(client, Some(&p))));
    }
    sent
}

fn ids_in(file: &Path) -> HashSet<String> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

/// Lists the session `args` ended as sent to this memory ([`sent_file`]). A failed write only means the next run
/// sends it again, which the server answers as there already.
fn mark_sent(client: &Client, args: &Value) {
    if let Some(id) = args["session_id"].as_str() {
        add_id(&sent_file(client, person(client).as_deref()), id);
    }
}

fn add_id(file: &Path, id: &str) {
    use std::io::Write as _;
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .and_then(|mut f| writeln!(f, "{id}"));
}

/// Ends each session the memory never had into it, as the hooks would have at its end, [`SENDING`] at a
/// time. A slow or lost answer is tried again; while the server answers nothing, its sessions wait their turn again
/// and the sending pauses. Only the day's most, the server answering nothing for [`SEND_DOWN_FOR`], or
/// [`SEND_GIVE_UP`] refusals in a row stop it.
async fn send(client: &Client, sessions: &[Session], console: &Console) -> Indexed {
    let mut done = Indexed {
        server: client.url.clone(),
        ..Default::default()
    };
    if client.unsigned_remote() {
        done.skipped = Some(format!(
            "nobody is signed in to {}: sign in with {} first",
            client.url,
            client.join_hint()
        ));
        return done;
    }
    let mut todo: std::collections::VecDeque<Value> =
        sessions.iter().filter_map(|s| s.end.clone()).collect();
    done.short = count(sessions, Stand::Short);
    done.already = count(sessions, Stand::Kept);
    done.not_kept = count(sessions, Stand::NotKept);
    done.in_use = count(sessions, Stand::InUse);
    let (total, before) = (todo.len(), done.already + done.not_kept);
    let client = std::sync::Arc::new(Client::from_env(SEND_WAIT));
    let mut flying = tokio::task::JoinSet::new();
    let (mut refused, mut stopped) = (0, false);
    // When the console was last told how far the run is.
    let mut told = std::time::Instant::now();
    // Since when the server has answered nothing, and until when nothing more is sent.
    let (mut down_since, mut paused_until) =
        (None::<std::time::Instant>, std::time::Instant::now());
    loop {
        if !stopped && flying.is_empty() && !todo.is_empty() {
            tokio::time::sleep_until(paused_until.into()).await;
        }
        while !stopped && flying.len() < SENDING && std::time::Instant::now() >= paused_until {
            let Some(args) = todo.pop_front() else { break };
            let client = client.clone();
            flying.spawn(async move {
                let mut tries = 0;
                loop {
                    tries += 1;
                    // On `/mcp/hook`, as a hook's end: when it happened (`occurred_at`) and what it used are the
                    // hook client's to say.
                    match client.hook_tool("end_session", args.clone()).await {
                        Err(e) if super::worth_retrying(&e) && tries < SEND_TRIES => {
                            tokio::time::sleep(Duration::from_secs(5 * tries as u64)).await
                        }
                        r => break (args, r),
                    }
                }
            });
        }
        let Some(r) = flying.join_next().await else {
            if stopped || todo.is_empty() {
                break;
            }
            continue;
        };
        let (args, r) = match r {
            Ok(r) => r,
            Err(e) => {
                done.failed += 1;
                done.error = Some(format!("{e:#}"));
                continue;
            }
        };
        match r {
            Ok(said) => {
                // Forgotten since it was asked: the server took it and kept nothing.
                match said.contains("\"forgotten\":true") {
                    true => done.not_kept += 1,
                    false => done.sent += 1,
                }
                (refused, down_since) = (0, None);
                mark_sent(&client, &args);
            }
            // Sent by an earlier index, or by a try of this one whose answer was lost: the server found it ended.
            Err(e) if super::session_gone(&e) || format!("{e:#}").contains("has ended") => {
                match format!("{e:#}").contains("isn't kept") {
                    true => done.not_kept += 1,
                    false => done.already += 1,
                }
                (refused, down_since) = (0, None);
                mark_sent(&client, &args);
            }
            // At the day's most: the rest would fare the same.
            Err(e) if e.downcast_ref::<Capped>().is_some() => {
                done.failed += 1;
                done.error = Some(format!("{e:#}"));
                stopped = true;
            }
            // Answering nothing (restarting, say): it waits its turn again, and nothing is sent for a while.
            Err(e) if super::worth_retrying(&e) => {
                let since = *down_since.get_or_insert_with(std::time::Instant::now);
                if since.elapsed() >= SEND_DOWN_FOR {
                    done.failed += 1;
                    done.error = Some(format!("{e:#}"));
                    stopped = true;
                } else {
                    todo.push_back(args);
                    paused_until = std::time::Instant::now() + SEND_PAUSE;
                }
            }
            Err(e) => {
                done.failed += 1;
                done.error = Some(format!("{e:#}"));
                refused += 1;
                stopped |= refused >= SEND_GIVE_UP;
            }
        }
        eprint!(
            "\rSending sessions to the memory: {}/{total}",
            done.sent + done.failed + done.already + done.not_kept - before
        );
        if told.elapsed() >= Duration::from_secs(2) {
            told = std::time::Instant::now();
            console
                .tell("running", json!({"sent": done.sent, "failed": done.failed}))
                .await;
        }
    }
    done.failed += todo.len();
    eprintln!();
    done
}

/// The connectors a source's first segment names: those that write sources (the hosted connectors, the sources a local
/// server reads, the coding agents' hooks). The memory's own sources (what people remembered, advice, the engine's
/// passes and documents) are no connector's, and aren't listed.
const CONNECTORS: [&str; 30] = [
    "slack",
    "github",
    "git",
    "linear",
    "sentry",
    "ampup",
    "gong",
    "zoom",
    "recall",
    "meeting",
    "hubspot",
    "salesforce",
    "dynamics_crm",
    "crm",
    "gmail",
    "outlook",
    "email",
    "granola",
    "fireflies",
    "fathom",
    "doc",
    "claude-code",
    "codex",
    "gemini",
    "cursor",
    "copilot",
    "droid",
    "qwen",
    "cline",
    "opencode",
];

/// What the memory holds that the caller may read (`/browse {op: "sources", since}`): each source with its episodes,
/// those in the window, and when its oldest and newest happened. An error says why it couldn't be read.
async fn holdings(client: &Client, since: f64) -> Result<Vec<Value>> {
    if client.unsigned_remote() {
        bail!("nobody is signed in to {}", client.url);
    }
    let since_us = (since * 1e6) as i64;
    let v = client
        .post(
            "/browse",
            &json!({"op": "sources", "since": since_us, "top": 0}),
        )
        .await?;
    v["sources"]
        .as_array()
        .cloned()
        .context("the memory answered no sources (a server from before `/browse`'s sources?)")
}

/// Each connector the memory holds, its sources summed, and whether it covers the window: `covered` (it goes back
/// past the window's start), `partial` (it starts inside the window: the days before it are missing), `stale`
/// (nothing in the window) or, for Claude Code, what this index read on this machine and sent.
fn coverage(
    held: Result<Vec<Value>>,
    sessions: &[Session],
    indexed: &Indexed,
    since: f64,
) -> Value {
    let us = |v: &Value| v.as_i64().map(|t| t as f64 / 1e6);
    let sources = match held {
        Ok(s) => s,
        Err(e) => return json!({"error": format!("{e:#}"), "connectors": []}),
    };
    let mut by: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for s in sources {
        let kind = s["source"]
            .as_str()
            .unwrap_or_default()
            .split(':')
            .next()
            .unwrap_or_default()
            .to_string();
        if CONNECTORS.contains(&kind.as_str()) {
            by.entry(kind).or_default().push(s);
        }
    }
    let mut connectors: Vec<Value> = by
        .into_iter()
        .map(|(kind, mut list)| {
            list.sort_by_key(|s| std::cmp::Reverse(s["episodes"].as_u64()));
            let episodes: u64 = list.iter().filter_map(|s| s["episodes"].as_u64()).sum();
            let window: u64 = list.iter().filter_map(|s| s["since_episodes"].as_u64()).sum();
            let first = list.iter().filter_map(|s| us(&s["first_occurred"])).reduce(f64::min);
            let last = list.iter().filter_map(|s| us(&s["last_occurred"])).reduce(f64::max);
            // A server from before `first_occurred` says only when the newest happened: whether it is recent.
            let dated = list.iter().any(|s| s.get("first_occurred").is_some());
            let status = match (first, last) {
                (_, Some(l)) if l < since => "stale",
                _ if !dated => "recent",
                (Some(f), _) if f > since => "partial",
                _ => "covered",
            };
            json!({
                "kind": kind,
                "label": label(&kind),
                "episodes": episodes,
                "in_window": if dated { json!(window) } else { Value::Null },
                "first": first.map(day_label),
                "last": last.map(day_label),
                "missing_days": first.filter(|f| *f > since).map(|f| ((f - since) / 86_400.0).floor() as u64),
                "status": status,
                "sources": list.iter().take(8).map(|s| json!({
                    "source": s["source"], "episodes": s["episodes"], "in_window": s["since_episodes"],
                    "first": us(&s["first_occurred"]).map(day_label), "last": us(&s["last_occurred"]).map(day_label),
                })).collect::<Vec<_>>(),
                "more_sources": list.len().saturating_sub(8),
            })
        })
        .collect();
    connectors.sort_by_key(|c| std::cmp::Reverse(c["in_window"].as_u64()));
    // Claude Code, from this machine: what was in the window, what the memory had, what this sent.
    let on_disk = sessions.len();
    let row = connectors.iter().position(|c| c["kind"] == "claude-code");
    let local = json!({
        "on_disk": on_disk,
        // Kept by the hooks or an earlier index, whether or not this sent the rest.
        "already": match indexed.skipped {
            Some(_) => count(sessions, Stand::Kept),
            None => indexed.already,
        },
        "sent": indexed.sent,
        "short": indexed.short,
        "not_kept": indexed.not_kept,
        "in_use": indexed.in_use,
        "failed": indexed.failed,
        "skipped": indexed.skipped,
    });
    match row {
        Some(i) => connectors[i]["local"] = local,
        None => connectors.insert(
            0,
            json!({"kind": "claude-code", "label": label("claude-code"), "episodes": 0, "in_window": 0,
                   "status": "partial", "sources": [], "more_sources": 0, "local": local}),
        ),
    }
    if let Some(c) = connectors.iter_mut().find(|c| c["kind"] == "claude-code") {
        // Every session of the window is there once this sent the rest, but one still going on.
        if indexed.skipped.is_none() && indexed.failed == 0 && indexed.in_use == 0 {
            c["status"] = json!(if indexed.sent > 0 {
                "filled"
            } else {
                "covered"
            });
        }
    }
    json!({"connectors": connectors})
}

/// A connector's name as people know it.
fn label(kind: &str) -> String {
    match kind {
        "claude-code" => "Claude Code",
        "codex" => "Codex",
        "gemini" => "Gemini CLI",
        "cursor" => "Cursor",
        "copilot" => "Copilot",
        "slack" => "Slack",
        "github" => "GitHub",
        "gitlab" => "GitLab",
        "git" => "git history",
        "linear" => "Linear",
        "sentry" => "Sentry",
        "hubspot" => "HubSpot",
        "salesforce" => "Salesforce",
        "dynamics_crm" => "Dynamics CRM",
        "gong" => "Gong",
        "zoom" => "Zoom",
        "granola" => "Granola",
        "gmail" => "Gmail",
        "outlook" => "Outlook",
        "meeting" => "Meetings",
        "crm" => "CRM",
        "email" => "Email",
        "recall" => "Recall",
        "fireflies" => "Fireflies",
        "fathom" => "Fathom",
        "doc" => "Documents",
        "ampup" => "AmpUp",
        k => k,
    }
    .to_string()
}

/// What the memory holds, for the command to say.
fn say_holdings(held: &Value, days: u64) {
    if let Some(e) = held["error"].as_str() {
        println!("What the memory holds: couldn't be read ({e}).");
        return;
    }
    println!("What the memory holds for the last {days} days, by connector:");
    for c in held["connectors"].as_array().into_iter().flatten() {
        let name = c["label"].as_str().unwrap_or_default();
        let line = match (c["kind"].as_str(), c["status"].as_str()) {
            (Some("claude-code"), _) => {
                let l = &c["local"];
                match l["skipped"].as_str() {
                    Some(why) => format!(
                        "{} sessions on this machine, {} of them captured already by the hooks as they ended (or an earlier index); the rest not sent ({why})",
                        l["on_disk"], l["already"]
                    ),
                    None => format!(
                        "{} sessions on this machine: {} captured already by the hooks as they ended (or an earlier index), {} sent now{}{}",
                        l["on_disk"],
                        l["already"],
                        l["sent"],
                        match l["failed"].as_u64() {
                            Some(0) | None => String::new(),
                            Some(n) => format!(", {n} not sent"),
                        },
                        left_out(
                            l["not_kept"].as_u64().unwrap_or(0) as usize,
                            l["in_use"].as_u64().unwrap_or(0) as usize
                        )
                    ),
                }
            }
            (_, Some("recent")) => format!(
                "{} episodes, the newest {} (how far back isn't known: the server is older than this client)",
                c["episodes"],
                c["last"].as_str().unwrap_or("?")
            ),
            (_, Some("stale")) => format!(
                "nothing in the window ({} episodes, the newest {}): it may have stopped",
                c["episodes"],
                c["last"].as_str().unwrap_or("?")
            ),
            (_, Some("partial")) => format!(
                "missing early days: {} in the window, but it starts {}, so the {} days before that need a backfill",
                c["in_window"],
                c["first"].as_str().unwrap_or("?"),
                c["missing_days"]
            ),
            _ => format!(
                "{} in the window, back to {}: covered",
                c["in_window"],
                c["first"].as_str().unwrap_or("?")
            ),
        };
        println!("  {name}: {line}");
    }
}

/// What a repeat must have cost again, in tokens, to count. Under it there is nothing to spare a later
/// session: a tool that answers a line (a task list ticked, a status) was called again to do something, not to
/// learn what it said.
const NOTE_WORTH: u64 = 200;

/// `prompt` answered by `claude -p` as JSON of `schema`: the answer, and what it took (`{in, out, cost_usd}`). Run with
/// no tools, and none of the person's customizations (`--safe-mode`: their CLAUDE.md, skills, plugins, hooks, MCP
/// servers and commands, AmpUp Memory's own among them), and no session kept. It needs none of them: what it reads is
/// in the prompt and the answer comes back as structured output.
fn claude_json(prompt: &str, schema: &Value, model: &str) -> Result<(Value, Value)> {
    let mut child = std::process::Command::new("claude")
        .args([
            "-p",
            "--safe-mode",
            "--model",
            model,
            "--output-format",
            "json",
            "--tools",
            "",
            "--no-session-persistence",
            "--disable-slash-commands",
        ])
        .args([
            "--strict-mcp-config",
            "--setting-sources",
            "",
            "--json-schema",
        ])
        .arg(schema.to_string())
        // AmpUp Memory's hooks, which Claude Code runs anyway where managed settings turn the plugin on, do nothing,
        // and the run keeps no memory of its own.
        .env("AMPUP_MEMORY_HOOKS", "off")
        .env("AMPUP_MEMORY_CAPTURE", "off")
        .env("AMPUP_MEMORY_STARTER", "off")
        .env("AMPUP_MEMORY_AUTOSTART", "0")
        .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
        // Claude Code refuses to start inside a session of its own, and index may run from one.
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("can't run `claude` (is Claude Code installed and on PATH?)")?;
    // Its output read as it comes, so a full pipe never stalls it, while this waits at most NOTES_WAIT: a `claude`
    // stuck on a sign-in prompt or a stalled network is stopped, and the report is still written, without notes.
    let read = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = vec![];
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    };
    let stdout = read(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
    );
    let stderr = read(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
    );
    {
        use std::io::Write as _;
        let mut stdin = child.stdin.take().context("claude's stdin")?;
        stdin.write_all(prompt.as_bytes())?;
    }
    let deadline = std::time::Instant::now() + NOTES_WAIT;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("timed out after {} minutes", NOTES_WAIT.as_secs() / 60);
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let (out, err) = (
        stdout.join().unwrap_or_default(),
        stderr.join().unwrap_or_default(),
    );
    let v: Value = serde_json::from_slice(&out).with_context(|| {
        let err = String::from_utf8_lossy(&err);
        format!(
            "claude answered no JSON (exit {status}): {}{}",
            clip(err.trim(), 300),
            if err.contains("safe-mode") {
                " (Claude Code too old for --safe-mode: update it)"
            } else {
                ""
            }
        )
    })?;
    if v["is_error"] == true || !status.success() {
        bail!(
            "{}",
            clip(v["result"].as_str().unwrap_or("claude failed"), 300)
        );
    }
    let answer = Some(v["structured_output"].clone())
        .filter(Value::is_object)
        .or_else(|| {
            v["result"]
                .as_str()
                .and_then(|r| serde_json::from_str::<Value>(r).ok())
        })
        .context("claude answered no JSON object")?;
    let u = &v["usage"];
    let tokens_in: u64 = [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ]
    .iter()
    .map(|k| u[*k].as_u64().unwrap_or(0))
    .sum();
    let used = json!({"in": tokens_in,
                      "out": u["output_tokens"].as_u64().unwrap_or(0),
                      "cost_usd": v["total_cost_usd"]});
    Ok((answer, used))
}

/// Words a message that corrects the agent, or says how the person wants work done, mostly has. A message without
/// any is a new ask, not feedback; the model decides which of the rest teach something.
const FEEDBACK_MARKS: [&str; 30] = [
    "don't",
    "dont",
    "do not",
    "never",
    "always",
    "instead",
    "stop ",
    "prefer",
    "please use",
    "should",
    "shouldn't",
    "wrong",
    "why did",
    "why are you",
    "not what",
    "no,",
    "avoid",
    "make sure",
    "from now on",
    "rather",
    "too much",
    "too long",
    "homework",
    "i told you",
    "again",
    "you missed",
    "you forgot",
    "not working",
    "use ",
    "remember",
];
/// A message this long or shorter is a reply; longer is a new brief.
const FEEDBACK_MAX: usize = 1_200;
/// The most candidate messages one session gives, and the most the model reads.
const FEEDBACK_PER_SESSION: usize = 12;
const FEEDBACK_ASKED: usize = 150;

/// The replies that may be feedback: short enough to be a reply, with a mark of one ([`FEEDBACK_MARKS`]), redacted.
fn feedback_candidates(replies: &[(String, String)]) -> Vec<(String, String)> {
    replies
        .iter()
        .filter(|(_, ask)| {
            let n = ask.chars().count();
            let l = ask.to_lowercase();
            (12..=FEEDBACK_MAX).contains(&n) && FEEDBACK_MARKS.iter().any(|m| l.contains(m))
        })
        .take(FEEDBACK_PER_SESSION)
        .map(|(a, ask)| (clip(&redact(a), 400), redact(ask)))
        .collect()
}

/// The candidate messages the model reads, one session at a time in turn so none fills the list: each with its id,
/// repository, day, the agent's answer before it and the message.
fn feedback_asked(sessions: &[Session]) -> Vec<Value> {
    let mut out = vec![];
    for round in 0..FEEDBACK_PER_SESSION {
        for s in sessions.iter().rev() {
            if let Some((a, ask)) = s.replies.get(round)
                && out.len() < FEEDBACK_ASKED
            {
                out.push(
                    json!({"id": out.len(), "repo": s.repo, "day": day_label(s.start),
                                "agent_said": a, "person_said": ask}),
                );
            }
        }
    }
    out
}

const FEEDBACK_PROMPT: &str = "These are messages a person sent their coding agent, each right after the agent's \
answer (`agent_said`, clipped). Pick those where the person corrected the agent, or said how they want work done, \
AND where the lesson would help other people's coding agents too: a working practice (how to check work before \
calling it done, when to ask and when not to, what never to do, how to report), not this person's taste in wording, \
not a fact about one task, one repository or one tool's setup. Merge messages that teach the same thing, citing each. \
For each lesson: `title` (one line), `when` (the situation it applies in), `do` (what the agent should do, one or two \
sentences), `why` (what went wrong without it, from the messages), `sources` (each message it comes from: its `id` \
and a `quote`, a few words copied exactly from `person_said` that say the lesson), `general` \
(high when nearly any team would want it, medium when many would). At most 12, the most general first. No names of \
people, companies or hosts; never a secret. A lesson says what the person asked for, never its opposite, and a \
message asking for something no other team would want teaches nothing. An empty list is a fine answer.";

pub fn feedback_schema() -> Value {
    json!({"type": "object", "required": ["advice"], "properties": {"advice": {"type": "array", "items": {
        "type": "object", "required": ["title", "when", "do", "why", "sources", "general"],
        "properties": {"title": {"type": "string"}, "when": {"type": "string"}, "do": {"type": "string"},
                       "why": {"type": "string"}, "sources": {"type": "array", "items": {"type": "object", "required": ["id", "quote"],
                           "properties": {"id": {"type": "integer"}, "quote": {"type": "string"}}}},
                       "general": {"type": "string", "enum": ["high", "medium"]}}}}}})
}

/// A connector is worth a schema when its calls returned this many tokens, and its average call this many: one that
/// answers a line acts rather than looks something up.
const SCHEMA_MIN_TOK: u64 = 5_000;
const SCHEMA_MIN_AVG: u64 = 150;
/// The connectors the model reads, the tools of each, and samples of each tool.
const SCHEMA_CONNECTORS: usize = 10;
const SCHEMA_TOOLS: usize = 5;
const SCHEMA_SAMPLES: usize = 3;

/// What the model reads to propose each connector's fact tables: per connector worth one ([`SCHEMA_MIN_TOK`]), its
/// costliest tools with their counts and a few real calls each (input and the start of what it returned, redacted),
/// by sample id.
fn schema_asked(sessions: &[Session], usage: &Value) -> Vec<Value> {
    let mut named: HashMap<String, String> = HashMap::new();
    for s in sessions {
        named.extend(s.servers.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    let mut samples: HashMap<(String, String), Vec<String>> = HashMap::new();
    for s in sessions.iter().rev() {
        for c in &s.calls {
            let Some((server, tool)) = mcp_parts(&c.tool) else {
                continue;
            };
            let k = (server.to_string(), tool.to_string());
            let v = samples.entry(k).or_default();
            if v.len() < SCHEMA_SAMPLES && c.tok > 0 && !v.iter().any(|x| x == &c.sample) {
                v.push(c.sample.clone());
            }
        }
    }
    let mut n = 0;
    usage["connectors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["out_tok"].as_u64().unwrap_or(0) >= SCHEMA_MIN_TOK)
        .filter(|c| c["avg_out_tok"].as_u64().unwrap_or(0) >= SCHEMA_MIN_AVG)
        .take(SCHEMA_CONNECTORS)
        .map(|c| {
            let name = c["name"].as_str().unwrap_or_default();
            let tools: Vec<Value> = c["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .take(SCHEMA_TOOLS)
                .map(|t| {
                    let tool = t["tool"].as_str().unwrap_or_default();
                    // By the connector's server ids: a name made from its tools names no server.
                    let got: Vec<String> = c["ids"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|id| samples.get(&(id.as_str()?.to_string(), tool.to_string())))
                        .flatten()
                        .take(SCHEMA_SAMPLES)
                        .cloned()
                        .collect();
                    json!({"tool": tool, "calls": t["calls"], "tokens_returned": t["out_tok"],
                           "samples": got.iter().map(|x| { n += 1; json!({"id": format!("s{n}"), "call": mask_emails(&clip(&redact(x), 1_200))}) }).collect::<Vec<_>>()})
                })
                .collect();
            json!({"connector": name, "calls": c["calls"], "sessions": c["sessions"], "tools": tools})
        })
        .collect()
}

const SCHEMA_PROMPT: &str = "A person's coding agents called these connectors' tools over many sessions (counts and \
a few real calls each: the input and the start of what came back). For each connector, propose the fact tables a \
memory should keep so that next time the agent reads a row instead of making the call again: what it looked up that \
holds for a while (a log index's fields, an issue's status and owner, a page's purpose), not what it did (a click, \
a screenshot, a status that changes by the minute). Per table: `name` (snake_case), `entity` (what one row is about \
and how it is keyed, from the calls' arguments), `predicates` (name, type text|number|date, card one|many, one-line \
description), `answers` (the tools whose calls a row would spare). Then 3 to 5 example `rows`, each taken from one \
sample: its table, entity key, the values (predicate and value, each value copied exactly from the sample, never \
summarised) and `from` (the sample id). Where nothing holds long enough to keep, give no tables and say why in \
`skip`: a connector that drives the agent's own app, browser or UI (clicks, screenshots, task lists, a pull request's \
or a session's live status) is skipped. Never invent a value; never a secret.";

/// What the model is asked, to draw lessons from `asked` (the candidate messages): the same through Claude Code or
/// the memory's server, which holds this text itself and takes only the messages.
pub fn feedback_prompt(asked: &[Value]) -> Result<String> {
    Ok(format!(
        "{FEEDBACK_PROMPT}\n\n{}",
        serde_json::to_string_pretty(asked)?
    ))
}

/// What the model is asked, to propose fact tables from `asked` (the connectors, their tools and samples).
pub fn schema_prompt(asked: &[Value]) -> Result<String> {
    Ok(format!(
        "{SCHEMA_PROMPT}\n\n{}",
        serde_json::to_string_pretty(asked)?
    ))
}

pub fn schema_schema() -> Value {
    json!({"type": "object", "required": ["connectors"], "properties": {"connectors": {"type": "array", "items": {
        "type": "object", "required": ["connector", "tables", "rows"],
        "properties": {
            "connector": {"type": "string"}, "skip": {"type": "string"},
            "tables": {"type": "array", "items": {"type": "object", "required": ["name", "entity", "predicates", "answers"],
                "properties": {"name": {"type": "string"}, "entity": {"type": "string"},
                    "answers": {"type": "array", "items": {"type": "string"}},
                    "predicates": {"type": "array", "items": {"type": "object", "required": ["name", "type", "card", "description"],
                        "properties": {"name": {"type": "string"}, "type": {"type": "string"}, "card": {"type": "string"},
                                       "description": {"type": "string"}}}}}}},
            "rows": {"type": "array", "items": {"type": "object", "required": ["table", "entity", "values", "from"],
                "properties": {"table": {"type": "string"}, "entity": {"type": "string"}, "from": {"type": "string"},
                    "values": {"type": "array", "items": {"type": "object", "required": ["predicate", "value"],
                        "properties": {"predicate": {"type": "string"}, "value": {"type": "string"}}}}}}}}}}}})
}

/// A connector's call is worth asking what the agent took from it when it returned this many tokens: an answer that
/// size is what memory would spare the next time.
const QUESTION_MIN_TOK: u64 = 1_000;
/// What a labeller sees of the agent's next words after the call, and how many of its next calls.
const TOOK_WORDS: usize = 600;
const TOOK_CALLS: usize = 3;
/// The calls one labelling reads: the costliest of each tool first, a few a tool, so one busy tool doesn't fill it.
const QUESTIONS_MAX: usize = 60;
const QUESTIONS_PER_TOOL: usize = 15;
/// The connector's tools a label may name as the better call, most used first.
const OTHER_TOOLS_MAX: usize = 30;
/// The type names a label reuses where one fits, so that two connectors' answers about one thing group together:
/// the built-in schemas' own.
const KNOWN_TYPES: &str = "person, team, project, account, deal, contact, lead, meeting, commitment, objection, \
competitor, issue, pr, repo, service, change, incident, decision, procedure, feature, channel, thread, topic";

/// MCP servers that drive the agent's own app, browser, screen or sessions rather than read a source of the team's,
/// by the start of their server id: what they return describes the moment, never something to keep.
const OWN_APP_SERVERS: [&str; 12] = [
    "ccd_",
    "Claude_Browser",
    "claude-in-chrome",
    "Control_Chrome",
    "computer-use",
    "playwright",
    "plugin_playwright",
    "puppeteer",
    "visualize",
    "show-your-work",
    "terminal",
    "claude-artifacts",
];
/// Tools that return their own server's manual, not anything of the team's.
const MANUAL_TOOLS: [&str; 3] = ["guide", "read_me", "help"];

/// Whether `c` is a connector's call whose answer was worth asking about: an MCP tool that reads a source (not the
/// memory's own, nor one driving the agent's app or returning its manual), worked, returned text rather than an
/// image, and returned much.
fn asks_question(c: &Call) -> bool {
    reads_a_source(&c.tool) && c.kind != Some("err") && c.images == 0 && c.tok >= QUESTION_MIN_TOK
}

/// Whether the tool `name` is a connector's that reads a source of the team's: an MCP tool, not the memory's own, nor
/// one driving the agent's app or returning its manual.
fn reads_a_source(name: &str) -> bool {
    mcp_parts(name).is_some_and(|(server, tool)| {
        !super::transcripts::memory_tool(tool)
            && !OWN_APP_SERVERS.iter().any(|p| server.starts_with(p))
            && !MANUAL_TOOLS.contains(&tool)
    })
}

/// What a session's trace says of a connector's costly answer, ahead of its start: `[<tokens> tok] `, where the tool
/// `name` reads a source and its answer `text` came to [`QUESTION_MIN_TOK`] tokens or more. The server reads the
/// answers so marked, and what the agent said after each, for what holds (`extract::connector_answers`). Empty for
/// any other call.
pub fn costly_mark(name: &str, text: &str) -> String {
    let tok = (text.chars().count() / 4) as u64;
    match reads_a_source(name) && tok >= QUESTION_MIN_TOK {
        true => format!("[{tok} tok] "),
        false => String::new(),
    }
}

/// Where a labelled call came from, kept on this machine to sum the labels: its session, connector, tool and cost.
struct Asked {
    session: usize,
    connector: String,
    tool: String,
    tok: u64,
}

/// The connectors' costly calls a labeller reads (each its id, connector, tool, cost, the call and what the agent did
/// after it, redacted), and beside them where each came from; also how many such calls there were and what they cost.
fn questions_asked(sessions: &[Session]) -> (Vec<Value>, Vec<Asked>, (usize, u64)) {
    let mut named: HashMap<String, String> = HashMap::new();
    for s in sessions {
        named.extend(s.servers.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    // Every tool the agents used on each server, its calls and tokens: what a cheaper call could be.
    let mut used: HashMap<&str, HashMap<&str, (u64, u64)>> = HashMap::new();
    for c in sessions.iter().flat_map(|s| &s.calls) {
        if let Some((server, tool)) = mcp_parts(&c.tool) {
            let e = used.entry(server).or_default().entry(tool).or_default();
            e.0 += 1;
            e.1 += c.tok;
        }
    }
    let tools_of = |server: &str| -> Vec<String> {
        let mut t: Vec<(&str, (u64, u64))> = used
            .get(server)
            .map(|m| m.iter().map(|(k, v)| (*k, *v)).collect())
            .unwrap_or_default();
        t.sort_by_key(|(k, (n, _))| (std::cmp::Reverse(*n), *k));
        t.into_iter()
            .take(OTHER_TOOLS_MAX)
            .map(|(k, (n, tok))| format!("{k} ({n} calls, {} tok each)", tok / n.max(1)))
            .collect()
    };
    let mut all: Vec<(usize, &Call)> = sessions
        .iter()
        .enumerate()
        .flat_map(|(i, s)| s.calls.iter().map(move |c| (i, c)))
        .filter(|(_, c)| asks_question(c))
        .collect();
    let total = (all.len(), all.iter().map(|(_, c)| c.tok).sum());
    all.sort_by_key(|(_, c)| std::cmp::Reverse(c.tok));
    let mut per_tool: HashMap<&str, usize> = HashMap::new();
    let (mut items, mut from) = (vec![], vec![]);
    for (i, c) in all {
        let n = per_tool.entry(c.tool.as_str()).or_default();
        if *n >= QUESTIONS_PER_TOOL {
            continue;
        }
        *n += 1;
        let (server, tool) = mcp_parts(&c.tool).unwrap_or_default();
        let connector = connector_name(server, &named);
        items.push(json!({
            "id": format!("q{}", items.len() + 1), "connector": connector, "tool": tool, "tokens": c.tok,
            "call": mask_emails(&clip(&redact(&c.sample), 900)),
            "took": mask_emails(&clip(&redact(&c.took), 900)),
            "tools": tools_of(server),
        }));
        from.push(Asked {
            session: i,
            connector,
            tool: tool.to_string(),
            tok: c.tok,
        });
        if items.len() == QUESTIONS_MAX {
            break;
        }
    }
    (items, from, total)
}

const QUESTIONS_PROMPT: &str = "Each item is one call a person's coding agent made to a connector's tool that returned a lot: the call (its \
input and the start of what came back) and `took`, what the agent did right after (its next words and calls). \
Say what the agent took from the answer: the value it would not have needed the call for, had a memory already \
held it. Per item you label: `id`; `type`, what one record of it is about (snake_case; one of these where it \
fits: {types}); `field`, the value it took (snake_case: status, assignee, error_message); `question`, the \
question the call answered, in one general line with no names of people, customers or values; `value`, the \
answer itself in at most 20 words, as the call or `took` gives it: the answer alone, never what the agent did, \
read or planned next, and for an answer about now, only that: a setting it mentions goes in `behind`; `quote`, 3 to 12 words copied exactly from \
`took` or from the call that show what was taken.\n\
\n\
`asked_again`: a question a different session, on a different day and task, would ask that this answer settles, \
in one general line; empty when you can't think of one.\n\
\n\
`stability`, how long that answer stays true:\n\
- `stated`: true until someone changes it on purpose, and a later session could ask it again: a setting, limit, \
threshold, schedule or sequence of steps as configured; a definition, rule, schema or mapping (which name means \
which id, where a thing lives); how a part of the system behaves (what it skips, what it \
refuses, what triggers it); the cause of a failure once found, saying why it failed (what in the code, data or \
setup was wrong: a missing import, a wrong setting, a race. An error message alone, or the error class, where it \
was thrown and the name it couldn't find, is an `event`, not a cause, however much it explains); who owns or \
decided something; a limitation the code itself admits (a TODO, FIXME or HACK comment saying what is slow, \
missing or unsafe, and in what). It must be something the system or team set or does, not content the agent was handed (text, \
a script, a document, a list of rows to copy), nor which of the connector's tools does the job its name says \
(the connector lists them anyway: that is `nothing`). A guess or a hedge (\"appears to be\", \"likely\", \"probably\") \
is not `stated`: label it by what was actually seen. Write `value` as a general statement a later session could \
use without this one: name the thing it is about (which service, cache, table, client or job, never just \
`the client` or `it`), and the value.\n\
- `event`: something that happened once (who created it, when it was cleared, that it was signed or merged, an \
error message seen at one time). True for good, but about that occasion only: a later session would not ask it \
again.\n\
- `measured`: a number taken at one moment: a latency, duration, count, rate, size, cost or percentile. It \
describes that run or that window, not the system, even when it repeats.\n\
- `state`: what something is right now and will be different soon: a status, the version or image running, \
whether a job is done, which items exist or were used lately.\n\
- `nothing`: the agent took nothing from the answer.\n\
- `action`: the call did something rather than look something up, or the agent only copied, saved or moved what \
came back.\n\
\n\
When unsure, test it: asked the same question next week, with nothing changed on purpose in between, would the \
answer be the same? Yes: `stated`. No, because time passed or things moved on: `measured` or `state`. It was \
only ever about that one time: `event`.\n\
\n\
Then say how to stop paying for it, `remedy`:\n\
- `facts` only for `stated` with an `asked_again` (never for `event`, `measured` or `state`): the memory keeps \
it, read once from the source and served after.\n\
- `call` when another of the connector's `tools` (each with how often the agents used it and what it returned on \
average) gets the same answer for much less: a search, a filter, a count, an aggregation or a narrower query \
instead of reading or listing everything. `better` names that tool first, then in one line how to call it.\n\
- `none` when neither fits: a `measured` or `state` answer the agent must look up fresh and already looked up \
the cheapest way.\n\
With `facts` or `none`, `better` is empty.\n\
\n\
`behind`: for an `event`, `measured` or `state` answer, the `stated` fact that explains it where the call or \
`took` says so (the configured timeout behind a latency, the schedule behind a delay, the limit behind a count, \
the rule behind a status, where the alerts of the monitors that exist are routed, a TODO or FIXME in the code \
behind a slow or failing path, the code's own words kept). Not a date or a count that moves with time: logs that \
reach back to a day are `state`, logs kept for N days are `stated`. In at most 20 words, with `behind_quote`, 3 to 12 words copied exactly from `took` or \
the call that say it; else both empty. Never guess one: no quote, no `behind`; and \
never a premise the agent started from rather than found. Name the thing it is about, as for `value`.\n\
\n\
Give calls that answer the same question the same type and field, and the same `value` wording where the answer \
is the same, across tools and connectors. Label every item, one label each, in order: an item the agent took \
nothing from gets `stability` `nothing`, `remedy` `none` and the other fields empty. Judge each item on its own, \
as carefully as the first. Never invent a value; never a secret.";

/// What the model is asked, to label `asked` (the costly calls) with the question each answered.
pub fn questions_prompt(asked: &[Value]) -> Result<String> {
    Ok(format!(
        "{}\n\n{}",
        QUESTIONS_PROMPT.replace("{types}", KNOWN_TYPES),
        serde_json::to_string_pretty(asked)?
    ))
}

/// How long an answer stays true: `stated` until someone changes it (the only kind kept as facts), `event` once
/// and for good but about that occasion, `measured` for one moment or window, `state` for now, `action` none.
/// `nothing` where the agent took nothing: every call is labelled, so none is passed over by chance.
pub const STABILITY: [&str; 6] = ["stated", "event", "measured", "state", "action", "nothing"];

pub fn questions_schema() -> Value {
    json!({"type": "object", "required": ["labels"], "properties": {"labels": {"type": "array", "items": {
        "type": "object",
        "required": ["id", "type", "field", "question", "value", "asked_again", "stability", "quote", "remedy", "better", "behind",
            "behind_quote"],
        "properties": {"id": {"type": "string"}, "type": {"type": "string"}, "field": {"type": "string"},
            "question": {"type": "string"}, "value": {"type": "string"}, "asked_again": {"type": "string"},
            "stability": {"type": "string", "enum": STABILITY}, "quote": {"type": "string"},
            "remedy": {"type": "string", "enum": ["facts", "call", "none"]}, "better": {"type": "string"},
            "behind": {"type": "string"}, "behind_quote": {"type": "string"}}}}}})
}

/// `s` as a schema name: lower case, words joined by `_`, at most 40 characters, or None where it has no letters.
fn ident(s: &str) -> Option<String> {
    let words: Vec<String> = s
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let out: String = words.join("_").chars().take(40).collect();
    out.starts_with(|c: char| c.is_ascii_alphabetic())
        .then_some(out)
}

/// One question's tally: the first wording of it, the tools and sessions that asked it, and what they paid.
#[derive(Default)]
struct Asking {
    question: String,
    /// Calls better kept as facts, and the cheaper calls named for the rest, each by how often it came.
    facts: usize,
    better: BTreeMap<String, usize>,
    /// The first few answers kept as facts, as the model wrote them, each with its own question.
    kept: Vec<Value>,
    tools: BTreeSet<String>,
    sessions: BTreeSet<usize>,
    calls: usize,
    tok: u64,
}

/// The labels summed by question: per connector and `type.field`, the calls, sessions and tokens that went to it,
/// costliest first. A label counts only where its quote is in the call or in what the agent did after it, and an
/// answer that doesn't hold is counted apart. Names and counts only: no value leaves the labels.
fn questions_summed(
    labels: &Value,
    asked: &[Value],
    from: &[Asked],
    total: (usize, u64),
    checked: Option<&BTreeMap<String, (bool, String)>>,
) -> Value {
    // Whether the facts check dropped the candidate `key` (`q12:v`, a label's value; `q12:b`, the fact beneath it),
    // and as what.
    let dropped = |key: String| match checked.and_then(|c| c.get(&key)) {
        Some((false, judged)) => Some(judged.clone()),
        _ => None,
    };
    let mut checked_out: BTreeMap<String, usize> = BTreeMap::new();
    let mut by: BTreeMap<(String, String), Asking> = BTreeMap::new();
    let (mut unquoted, mut labelled) = (0, BTreeSet::new());
    // Answers that don't hold, by how long they do; and the stated facts found beneath them.
    let mut passing: BTreeMap<String, usize> = BTreeMap::new();
    let mut beneath: Vec<Value> = vec![];
    for l in labels.as_array().into_iter().flatten() {
        let Some(i) = l["id"]
            .as_str()
            .and_then(|id| id.strip_prefix('q')?.parse::<usize>().ok())
            .and_then(|n| n.checked_sub(1))
            .filter(|n| *n < from.len())
        else {
            continue;
        };
        if l["stability"] == "nothing" {
            continue;
        }
        let quote = l["quote"].as_str().unwrap_or_default();
        let seen = [&asked[i]["took"], &asked[i]["call"]]
            .iter()
            .any(|t| says(t.as_str().unwrap_or_default(), quote));
        if quote.split_whitespace().count() < 3 || !seen {
            unquoted += 1;
            continue;
        }
        let (Some(ty), Some(field)) = (
            ident(l["type"].as_str().unwrap_or_default()),
            ident(l["field"].as_str().unwrap_or_default()),
        ) else {
            continue;
        };
        if !labelled.insert(i) {
            continue;
        }
        let f = &from[i];
        // A better call counts only where it names another of the connector's tools the agents used.
        let better = l["better"].as_str().unwrap_or_default().trim();
        let named_tool = better
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .next()
            .unwrap_or_default();
        let call = l["remedy"] == "call"
            && named_tool != f.tool
            && asked[i]["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|t| t.split(' ').next() == Some(named_tool));
        // A label from a server older than this client says `holds` instead.
        let stability = match l["stability"].as_str() {
            Some(s) => s,
            None if l["holds"] == "days" => "stated",
            None => "state",
        };
        let id = l["id"].as_str().unwrap_or_default();
        // The rule or setting a passing answer stands on, where the call or what came after says it: a fact like
        // any other, unless the check dropped it.
        let behind = l["behind"].as_str().unwrap_or_default().trim();
        let behind_quote = l["behind_quote"].as_str().unwrap_or_default();
        if !behind.is_empty()
            && behind_quote.split_whitespace().count() >= 3
            && [&asked[i]["took"], &asked[i]["call"]]
                .iter()
                .any(|t| says(t.as_str().unwrap_or_default(), behind_quote))
        {
            if let Some(judged) = dropped(format!("{id}:b")) {
                *checked_out.entry(judged).or_insert(0usize) += 1;
            } else {
                beneath.push(
                    json!({"connector": f.connector, "fact": mask_emails(&clip(behind, 200)),
                "under": format!("{ty}.{field}"), "session": f.session}),
                );
            }
        }
        // A stated answer no other session would ask for again isn't worth keeping either.
        let again = l["asked_again"]
            .as_str()
            .is_none_or(|q| !q.trim().is_empty());
        let stability = if stability == "stated" && !again {
            "once"
        } else {
            stability
        };
        if stability != "stated" && !call {
            *passing.entry(stability.to_string()).or_insert(0usize) += 1;
            continue;
        }
        // A stated answer the check doesn't judge a fact (transient, the agent's action, not worth keeping, a guess).
        if !call && let Some(judged) = dropped(format!("{id}:v")) {
            *checked_out.entry(judged).or_insert(0usize) += 1;
            continue;
        }
        let e = by
            .entry((f.connector.clone(), format!("{ty}.{field}")))
            .or_insert_with(|| Asking {
                question: l["question"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .take(200)
                    .collect(),
                ..Default::default()
            });
        if call {
            // Less the usage the prompt showed beside the tool's name, where the model copied it.
            let said = match (better.find(" ("), better.find(" tok each)")) {
                (Some(a), Some(b)) if a < b => format!("{}{}", &better[..a], &better[b + 10..]),
                _ => better.to_string(),
            };
            *e.better
                .entry(said.chars().take(200).collect())
                .or_default() += 1;
        } else {
            e.facts += 1;
            let value = l["value"].as_str().unwrap_or_default().trim();
            let value = mask_emails(&clip(value, 200));
            if !value.is_empty() && e.kept.len() < 3 && !e.kept.iter().any(|k| k["value"] == value)
            {
                let question: String = l["question"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .take(200)
                    .collect();
                e.kept.push(json!({"question": question, "value": value}));
            }
        }
        e.tools.insert(f.tool.clone());
        e.sessions.insert(f.session);
        e.calls += 1;
        e.tok += f.tok;
    }
    let mut rows: Vec<Value> = by
        .into_iter()
        .map(|((connector, key), a)| {
            let call = a.better.values().sum::<usize>() > a.facts;
            let better = call
                .then(|| {
                    a.better
                        .iter()
                        .max_by_key(|(_, n)| **n)
                        .map(|(b, _)| b.clone())
                })
                .flatten();
            json!({"connector": connector, "key": key, "question": a.question, "tools": a.tools,
                   "sessions": a.sessions.len(), "calls": a.calls, "tokens": a.tok,
                   "remedy": if call { "call" } else { "facts" }, "better": better,
                   "kept": if call { vec![] } else { a.kept }})
        })
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r["tokens"].as_u64().unwrap_or(0)));
    let facts = rows
        .iter()
        .flat_map(|r| r["kept"].as_array().cloned().unwrap_or_default())
        .count()
        + beneath.len();
    json!({"questions": rows, "facts": facts, "checked": checked.is_some(),
           "checked_out": checked_out.values().sum::<usize>(), "checked_out_by": checked_out, "asked": asked.len(), "labelled": labelled.len(), "unquoted": unquoted,
           "passing": passing.values().sum::<usize>(), "passing_by": passing, "beneath": beneath,
           "costly_calls": total.0, "costly_tokens": total.1})
}

/// `text` with each email address's name part replaced (`<person>@example.com`): an example row shows what a table
/// holds, not who is in it.
pub fn mask_emails(text: &str) -> String {
    let word = |c: char| c.is_alphanumeric() || "._%+-".contains(c);
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '@' {
            let mut start = out.chars().count();
            let mut kept: Vec<char> = out.chars().collect();
            while start > 0 && word(kept[start - 1]) {
                start -= 1;
            }
            let domain: String = chars[i + 1..].iter().take_while(|c| word(**c)).collect();
            if start < kept.len() && domain.contains('.') {
                kept.truncate(start);
                out = kept.into_iter().collect::<String>() + "<person>@";
                i += 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Whether `text` holds `quote`, ignoring case, spacing and quote marks: what a model copied from it.
fn says(text: &str, quote: &str) -> bool {
    let norm = |t: &str| {
        t.to_lowercase()
            .replace(['"', '\'', '`', '\\'], "")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let q = norm(quote);
    !q.is_empty() && norm(text).contains(&q)
}

/// The facts check of the labels' candidates, on the memory's server (`POST /index/notes`, task `check`): by
/// candidate (`q12:v`, a stated label's value; `q12:b`, the fact found beneath an answer), whether it stays and what
/// the decisions model judged it. Asked whichever writes the labels: the person's Claude Code has no decisions model.
async fn check_facts(
    client: &Client,
    labels: &Value,
) -> std::result::Result<BTreeMap<String, (bool, String)>, String> {
    let mut items = vec![];
    for l in labels.as_array().into_iter().flatten() {
        let id = l["id"].as_str().unwrap_or_default();
        let question = l["question"].as_str().unwrap_or_default();
        let stated =
            l["stability"] == "stated" || (l["stability"].is_null() && l["holds"] == "days");
        let value = l["value"].as_str().unwrap_or_default().trim();
        if stated && !value.is_empty() {
            items.push(json!({"id": format!("{id}:v"), "question": question, "fact": value}));
        }
        let behind = l["behind"].as_str().unwrap_or_default().trim();
        if !behind.is_empty() {
            items.push(json!({"id": format!("{id}:b"), "question": question, "fact": behind}));
        }
    }
    if items.is_empty() {
        return Ok(BTreeMap::new());
    }
    if client.unsigned_remote() {
        return Err(format!("nobody is signed in to {}", client.url));
    }
    let v = Client::from_env(NOTES_WAIT)
        .post("/index/notes", &json!({"task": "check", "items": items}))
        .await
        .map_err(|e| format!("{e:#}"))?;
    if let Some(e) = v["error"].as_str() {
        return Err(e.to_string());
    }
    let Some(checks) = v["answer"]["checks"].as_array() else {
        return Err("the memory's server is older than this report: facts weren't checked".into());
    };
    Ok(checks
        .iter()
        .filter_map(|c| {
            Some((
                c["id"].as_str()?.to_string(),
                (
                    c["keep"].as_bool().unwrap_or(true),
                    c["judged"].as_str().unwrap_or_default().to_string(),
                ),
            ))
        })
        .collect())
}

/// One pass's answer and what it took (`{in, out, cost_usd}`): through the person's Claude Code, or on the memory's
/// server (`POST /index/notes` with the `task`), which holds the same prompt and checks the answer itself.
async fn ask_model(
    client: &Client,
    with: NotesWith,
    task: &str,
    asked: &[Value],
    model: &str,
) -> Result<(Value, Value)> {
    let (prompt, schema) = match task {
        "feedback" => (feedback_prompt(asked)?, feedback_schema()),
        "questions" => (questions_prompt(asked)?, questions_schema()),
        _ => (schema_prompt(asked)?, schema_schema()),
    };
    match with {
        NotesWith::Claude => claude_json(&prompt, &schema, model),
        NotesWith::Memory => {
            if client.unsigned_remote() {
                bail!("nobody is signed in to {}", client.url);
            }
            let client = Client::from_env(NOTES_WAIT);
            let v = client
                .post(
                    "/index/notes",
                    &json!({"task": task, "items": asked, "model": model}),
                )
                .await?;
            if let Some(e) = v["error"].as_str() {
                bail!("{e}");
            }
            // A server older than this client writes notes whatever the task: it has no answer to give.
            if !v["answer"].is_object() {
                bail!(
                    "the memory's server is older than this report: run index again with --notes-with claude"
                );
            }
            Ok((
                v["answer"].clone(),
                json!({"in": v["tokens"]["in"], "out": v["tokens"]["out"], "cost_usd": v["cost_usd"]}),
            ))
        }
    }
}

/// The feedback advice and the connectors' schemas, written by Claude through the person's Claude Code or on the
/// memory's server: what each read (`asked`), and what came back or why nothing did.
async fn insights(
    client: &Client,
    sessions: &[Session],
    usage: &Value,
    model: &str,
    with: NotesWith,
) -> Value {
    let fb = feedback_asked(sessions);
    let sc = schema_asked(sessions, usage);
    let (qa, q_from, q_total) = questions_asked(sessions);
    let feedback = match fb.is_empty() {
        true => json!({"candidates": 0, "advice": [], "note": "no message read as feedback"}),
        false => {
            eprintln!(
                "Reading {} of your messages for advice others could use",
                fb.len()
            );
            match ask_model(client, with, "feedback", &fb, model).await {
                Ok((v, used)) => {
                    // A source counts only where its quote is in the message it names: a lesson none of whose
                    // sources say it is dropped.
                    let (mut dropped, mut advice) = (0, vec![]);
                    for a in v["advice"].as_array().into_iter().flatten() {
                        let sources: Vec<Value> = a["sources"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|src| {
                                let m = fb.get(src["id"].as_u64()? as usize)?;
                                let said = m["person_said"].as_str().unwrap_or_default();
                                let quote = src["quote"].as_str().unwrap_or_default();
                                (quote.split_whitespace().count() >= 3 && says(said, quote)).then(
                                    || {
                                        json!({
                                    "repo": m["repo"], "day": m["day"], "quote": quote,
                                    "said": clip(said, 300)})
                                    },
                                )
                            })
                            .collect();
                        if sources.is_empty() {
                            dropped += 1;
                            continue;
                        }
                        let mut a = a.clone();
                        a["sources"] = json!(sources);
                        a["status"] = json!("candidate");
                        advice.push(a);
                    }
                    json!({"candidates": fb.len(), "advice": advice, "dropped_unquoted": dropped, "used": used})
                }
                Err(e) => json!({"candidates": fb.len(), "advice": [], "error": format!("{e:#}")}),
            }
        }
    };
    let schemas = match sc.is_empty() {
        true => json!({"connectors": [], "note": "no connector returned enough to keep"}),
        false => {
            eprintln!("Proposing fact tables for {} connectors", sc.len());
            match ask_model(client, with, "schema", &sc, model).await {
                Ok((v, used)) => {
                    // Each value checked against the sample its row names: a row with none found there is dropped.
                    let samples: HashMap<&str, &str> = sc
                        .iter()
                        .flat_map(|c| c["tools"].as_array().into_iter().flatten())
                        .flat_map(|t| t["samples"].as_array().into_iter().flatten())
                        .filter_map(|x| Some((x["id"].as_str()?, x["call"].as_str()?)))
                        .collect();
                    let mut dropped = 0;
                    let connectors: Vec<Value> = v["connectors"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|c| {
                            let mut c = c.clone();
                            let rows: Vec<Value> = c["rows"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(|r| {
                                    let sample = samples
                                        .get(r["from"].as_str()?)
                                        .copied()
                                        .unwrap_or_default();
                                    let values: Vec<Value> = r["values"]
                                        .as_array()
                                        .into_iter()
                                        .flatten()
                                        .filter(|x| {
                                            says(sample, x["value"].as_str().unwrap_or_default())
                                        })
                                        .cloned()
                                        .collect();
                                    if values.is_empty() {
                                        dropped += 1;
                                        return None;
                                    }
                                    let mut r = r.clone();
                                    r["values"] = json!(values);
                                    Some(r)
                                })
                                .collect();
                            c["rows"] = json!(rows);
                            c
                        })
                        .collect();
                    json!({"connectors": connectors, "asked": sc.iter().map(|c| c["connector"].clone()).collect::<Vec<_>>(),
                           "dropped_rows": dropped, "used": used})
                }
                Err(e) => json!({"connectors": [], "error": format!("{e:#}")}),
            }
        }
    };
    let questions = match qa.is_empty() {
        true => {
            json!({"questions": [], "costly_calls": 0, "note": "no connector's call returned much"})
        }
        false => {
            eprintln!(
                "Asking what your agents took from {} of {} costly connector calls",
                qa.len(),
                q_total.0
            );
            match ask_model(client, with, "questions", &qa, model).await {
                Ok((v, used)) => {
                    let checked = check_facts(client, &v["labels"]).await;
                    let mut q = questions_summed(
                        &v["labels"],
                        &qa,
                        &q_from,
                        q_total,
                        checked.as_ref().ok(),
                    );
                    q["used"] = used;
                    if let Err(e) = checked {
                        q["check_error"] = json!(e);
                    }
                    q
                }
                Err(e) => json!({"questions": [], "error": format!("{e:#}")}),
            }
        }
    };
    json!({"feedback": feedback, "schemas": schemas, "questions": questions})
}

/// What the agents kept paying connectors to answer, costliest first: the questions a memory's fields would answer.
fn say_questions(q: &Value) {
    if let Some(e) = q["error"].as_str() {
        println!("Questions: not labelled ({e})");
        return;
    }
    let rows = q["questions"].as_array().cloned().unwrap_or_default();
    if q["costly_calls"].as_u64().unwrap_or(0) == 0 {
        return;
    }
    println!(
        "Questions your agents paid connectors to answer: {} of {} costly calls ({} tokens) labelled, {} answers \
         that don't hold ({}), {} labels without a quote dropped",
        q["labelled"],
        q["costly_calls"],
        short(q["costly_tokens"].as_u64().unwrap_or(0)),
        q["passing"],
        q["passing_by"]
            .as_object()
            .map(|m| m
                .iter()
                .map(|(k, v)| format!("{v} {k}"))
                .collect::<Vec<_>>()
                .join(", "))
            .unwrap_or_default(),
        q["unquoted"]
    );
    match (q["checked"].as_bool(), q["check_error"].as_str()) {
        (_, Some(e)) => println!("  Facts not checked ({e})"),
        (Some(true), _) if q["checked_out"] == 0 => {
            println!(
                "  {} facts to keep; the facts check dropped none",
                q["facts"]
            )
        }
        (Some(true), _) => println!(
            "  {} facts to keep; the facts check dropped {} ({})",
            q["facts"],
            q["checked_out"],
            q["checked_out_by"]
                .as_object()
                .map(|m| m
                    .iter()
                    .map(|(k, v)| format!("{v} {k}"))
                    .collect::<Vec<_>>()
                    .join(", "))
                .unwrap_or_default()
        ),
        _ => {}
    }
    for r in rows.iter().take(15) {
        println!(
            "  {:>7} tok  {:>3} calls  {:>3} sessions  {} {}: {}",
            short(r["tokens"].as_u64().unwrap_or(0)),
            r["calls"],
            r["sessions"],
            r["connector"].as_str().unwrap_or_default(),
            r["key"].as_str().unwrap_or_default(),
            r["question"].as_str().unwrap_or_default()
        );
        match r["better"].as_str() {
            Some(b) => println!("{:>38}instead: {b}", ""),
            None => {
                println!("{:>38}keep as facts", "");
                // Facts filed under one field but asking different questions each say their own.
                for k in r["kept"].as_array().into_iter().flatten() {
                    let q = k["question"].as_str().unwrap_or_default();
                    if !q.is_empty() && q != r["question"].as_str().unwrap_or_default() {
                        println!("{:>40}{q}", "");
                    }
                    println!("{:>40}{}", "", k["value"].as_str().unwrap_or_default());
                }
            }
        }
    }
    let beneath = q["beneath"].as_array().cloned().unwrap_or_default();
    if !beneath.is_empty() {
        println!("  Also facts: the rule or setting found beneath answers that don't hold:");
        for b in beneath.iter().take(15) {
            println!(
                "    {} (under {}): {}",
                b["connector"].as_str().unwrap_or_default(),
                b["under"].as_str().unwrap_or_default(),
                b["fact"].as_str().unwrap_or_default()
            );
        }
    }
}

/// The page's data.
fn report(
    sessions: &[Session],
    repeats: &[Repeat],
    indexed: &Indexed,
    days: u64,
    now: f64,
) -> Value {
    let calls: usize = sessions.iter().map(|s| s.calls.len()).sum();
    let tool_tokens: u64 = sessions.iter().flat_map(|s| &s.calls).map(|c| c.tok).sum();
    let mut by_kind: Vec<Value> = KINDS
        .iter()
        .map(|(k, label)| {
            let tok: u64 = repeats
                .iter()
                .filter(|r| r.kind == *k)
                .map(Repeat::respent)
                .sum();
            json!({"kind": k, "label": label, "tok": tok})
        })
        .filter(|k| k["tok"].as_u64() > Some(0))
        .collect();
    by_kind.sort_by_key(|k| std::cmp::Reverse(k["tok"].as_u64()));
    let respent: u64 = repeats.iter().map(Repeat::respent).sum();
    let mut arcs = vec![];
    for r in repeats {
        let first = r.sessions[0].0;
        for &(i, tok) in &r.sessions[1..] {
            if arcs.len() < ARCS_MAX {
                arcs.push(json!({"from": short_id(&sessions[first].id), "to": short_id(&sessions[i].id), "kind": r.kind, "tok": tok}));
            }
        }
    }
    let mut top = serde_json::Map::new();
    for (k, _) in KINDS {
        let t: Vec<Value> = repeats
            .iter()
            .filter(|r| r.kind == k)
            .take(8)
            .map(|r| json!({"key": redact(r.key), "sessions": r.sessions.len(), "tok": r.respent(), "repo": r.repo}))
            .collect();
        if !t.is_empty() {
            top.insert(k.into(), json!(t));
        }
    }
    let mut repos: HashMap<&str, usize> = HashMap::new();
    for s in sessions {
        *repos.entry(s.repo.as_str()).or_default() += 1;
    }
    let mut repos: Vec<(&str, usize)> = repos.into_iter().collect();
    repos.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    json!({
        "usage": connectors(sessions),
        "generated": time_label(now),
        "days": days,
        "sessions": sessions.len(),
        "repos": repos.iter().take(6).map(|(r, n)| json!([r, n])).collect::<Vec<_>>(),
        "prompts": sessions.iter().map(|s| s.prompts).sum::<usize>(),
        "calls": calls,
        "tool_tokens": tool_tokens,
        "respent_tokens": respent,
        "by_kind": by_kind,
        "timeline": sessions.iter().map(|s| json!({"id": short_id(&s.id), "t": s.start, "h": "claude-code", "repo": s.repo, "calls": s.calls.len()})).collect::<Vec<_>>(),
        "arcs": arcs,
        "top": top,
        "indexed": {
            "server": indexed.server,
            "sent": indexed.sent,
            "already": indexed.already,
            "failed": indexed.failed,
            "skipped": indexed.skipped,
            "repeated_things": repeats.len(),
            "distinct": sessions.iter().map(|s| s.repo.as_str()).collect::<HashSet<_>>().len(),
        },
    })
}

/// Writes the page under the client's config directory, readable by its owner alone.
fn write_page(data: &Value) -> Result<PathBuf> {
    let dir = crate::client::config_dir().join("index");
    std::fs::create_dir_all(&dir)?;
    // To the second: two runs in a minute (a short window, then a longer one) each keep their page.
    let now = unix_now();
    let name = format!(
        "memory-replay-{}-{:02}.html",
        time_label(now).replace([':', ' '], "-"),
        now as i64 % 60
    );
    let path = dir.join(name);
    // `</` can't close the script it sits in.
    let json = data.to_string().replace("</", "<\\/");
    let page = PAGE.replacen(SLOT, &json, 1);
    super::write_private(&dir, &path, &page)?;
    Ok(path)
}

/// Opens the page in the browser, if this machine has one to open it with.
fn open(path: &Path) {
    let opener = match cfg!(target_os = "macos") {
        true => "open",
        false => "xdg-open",
    };
    let _ = std::process::Command::new(opener)
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

fn short_id(id: &str) -> &str {
    &id[..id.len().min(8)]
}

fn short(n: u64) -> String {
    match n {
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n if n >= 1_000 => format!("{}k", (n as f64 / 1e3).round()),
        n => n.to_string(),
    }
}

pub(super) fn unix_now() -> f64 {
    secs(SystemTime::now())
}

fn secs(t: SystemTime) -> f64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// An RFC 3339 time (`2026-11-12T09:30:00.123Z`, or with an offset) as Unix seconds.
pub(crate) fn parse_time(s: &str) -> Option<f64> {
    let n = |r: std::ops::Range<usize>| s.get(r).and_then(|x| x.parse::<i64>().ok());
    let (y, mo, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (h, mi, sec) = (n(11..13)?, n(14..16)?, n(17..19)?);
    let mut rest = &s[19..];
    let mut frac = 0.0;
    if let Some(r) = rest.strip_prefix('.') {
        let digits: String = r.chars().take_while(char::is_ascii_digit).collect();
        frac = format!("0.{digits}").parse().unwrap_or(0.0);
        rest = &r[digits.len()..];
    }
    let offset = match rest {
        "" | "Z" | "z" => 0,
        o if o.len() >= 6 => {
            let sign = if o.starts_with('-') { -1 } else { 1 };
            sign * (o[1..3].parse::<i64>().ok()? * 3600 + o[4..6].parse::<i64>().ok()? * 60)
        }
        _ => return None,
    };
    let days = days_from_civil(y, mo, d);
    Some((days * 86_400 + h * 3600 + mi * 60 + sec - offset) as f64 + frac)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm).
pub(super) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date of Unix day `z`: (year, month, day).
pub(super) fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `Nov 12` (UTC).
fn day_label(t: f64) -> String {
    let (_, m, d) = civil_from_days((t as i64).div_euclid(86_400));
    format!("{} {d}", MONTHS[(m - 1) as usize])
}

/// `2026-11-23 14:05` (UTC).
fn time_label(t: f64) -> String {
    let t = t as i64;
    let (y, m, d) = civil_from_days(t.div_euclid(86_400));
    let s = t.rem_euclid(86_400);
    format!("{y}-{m:02}-{d:02} {:02}:{:02}", s / 3600, s % 3600 / 60)
}
