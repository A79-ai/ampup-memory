//! `wrapped` (`/ampup-memory:wrapped`): a person's year with Claude Code, as a story page of full-screen slides.
//! It asks for the person's email first, checked with a code the memory's server mails (`/wrapped/email`,
//! `/wrapped/verify`): no account is made and no one signs in. In a terminal it asks for both; where it can't ask
//! (a Claude app runs it), `--email` mails the code and `--code` checks it. A checked email is kept, so it asks once.
//! The email is all that leaves this machine: everything else is read here, and the page is written under the
//! client's config directory, readable by its owner alone, and opened in the browser.
//!
//! Claude Code keeps three things this reads (under `CLAUDE_CONFIG_DIR`, else `~/.claude`), each reaching a
//! different way back:
//!
//! | file | what it gives | how far back |
//! |---|---|---|
//! | `history.jsonl` | every prompt typed in the terminal: when, in which project, the slash commands (the desktop app's sessions aren't in it: their prompts are counted from their transcripts) | as long as Claude Code keeps it, usually the whole year |
//! | `stats-cache.json` | token totals per model (`/stats`), the days with activity | from the first `/stats`, usually most of the year |
//! | `projects/<dir>/<session>.jsonl` | the transcripts: tools, connectors, skills, sub-agents, the receipts, the longest session | 30 days by default (`cleanupPeriodDays`) |
//!
//! Sessions a program ran (an `sdk` entrypoint: `claude -p`, the Agent SDK) are left out, as `index` leaves them
//! out: they aren't the person's. The page gets counts and timestamps only, with the first prompt of the year and the
//! names of the top projects, skills and connectors; it buckets times into the reader's own days and hours itself.

use std::collections::{HashMap, HashSet};
use std::io::BufRead as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::index::{civil_from_days, days_from_civil, parse_time, unix_now};

const PAGE: &str = include_str!("wrapped.html");
/// Where the page's data goes: a script value the page reads as `D`.
const SLOT: &str = "/*WRAPPED_DATA*/null";
/// Idle gaps longer than this don't count as time spent.
const GAP: f64 = 600.0;
/// How many names each top list keeps.
const TOP: usize = 8;

pub struct Options {
    /// The calendar year (default: this one).
    pub year: Option<i64>,
    /// The name the cover greets (default: the first word of git's `user.name`).
    pub name: Option<String>,
    pub open: bool,
    /// The email to mail a code to (where the client can't ask for one).
    pub email: Option<String>,
    /// The code that was mailed.
    pub code: Option<String>,
}

pub async fn run(opts: Options) -> Result<()> {
    if !email_gate(&opts).await? {
        return Ok(());
    }
    let now = unix_now();
    let year = opts
        .year
        .unwrap_or_else(|| civil_from_days((now as i64).div_euclid(86_400)).0);
    let root = claude_dir().filter(|d| d.is_dir());
    let Some(root) = root else {
        bail!(
            "no Claude Code history on this machine (looked in ~/.claude, or CLAUDE_CONFIG_DIR): nothing to wrap"
        );
    };
    // The year in UTC, widened by a day each side: the page keeps what falls in the year in the reader's own time.
    let lo = days_from_civil(year, 1, 1) as f64 * 86_400.0 - 86_400.0;
    let hi = days_from_civil(year + 1, 1, 1) as f64 * 86_400.0 + 86_400.0;

    eprintln!(
        "Reading Claude Code history for {year} in {}",
        root.display()
    );
    let stats = read_stats(&root.join("stats-cache.json"), year);
    let mut history = read_history(&root.join("history.jsonl"), lo, hi);
    let mut detail = read_transcripts(&root.join("projects"), lo, hi);
    detail.named_connectors();
    history.add_typed(&detail.typed);
    if history.minutes.is_empty() && detail.sessions == 0 {
        bail!("no Claude Code prompts from {year} on this machine: nothing to wrap yet");
    }

    // Tokens and their value: measured in the transcripts (each reply once across every file, automated runs left
    // out), then scaled to the year by prompts: the sessions read hold `measured` of the year's prompts.
    // `stats-cache.json` (`/stats`) is the fallback only where no transcript does: before Claude Code 2.1.354 it counted
    // a reply once per line it streamed over (often twice or more), it takes in automated runs, and it can miss whole
    // months.
    let prompts = history.minutes.len() as u64;
    let measured: u64 = detail
        .typed
        .keys()
        .filter_map(|id| history.per_session.get(id))
        .sum();
    let m = priced(&detail.models);
    let (tokens, models, usd) = if !m.is_empty() && measured > 0 {
        let scale = (prompts as f64 / measured as f64).max(1.0);
        let m: HashMap<String, Priced> = m
            .into_iter()
            .map(|(k, r)| {
                let tok = r.tok.map(|v| (v as f64 * scale).round() as u64);
                (
                    k,
                    Priced {
                        tok,
                        usd: r.usd * scale,
                    },
                )
            })
            .collect();
        let mut sum = [0u64; 4];
        for r in m.values() {
            for (s, v) in sum.iter_mut().zip(r.tok) {
                *s += v;
            }
        }
        let t = json!({"input": sum[0], "output": sum[1], "cache_read": sum[2], "cache_write": sum[3],
                       "measured_from": detail.coverage_from().map(date_of), "measured_to": detail.last.map(date_of),
                       "measured_prompts": measured, "prompts": prompts, "source": "estimate"});
        let usd = m.values().map(|r| r.usd).sum::<f64>();
        (t, rows(&m), usd)
    } else {
        match &stats.models {
            Some(m) if !m.is_empty() => (
                stats.totals(),
                rows(m),
                m.values().map(|r| r.usd).sum::<f64>(),
            ),
            _ => (json!(null), vec![], 0.0),
        }
    };

    let name = opts.name.or_else(|| claude_name(&root)).or_else(git_name);
    let data = json!({
        "year": year,
        "name": name,
        "made": now as i64,
        "automated": detail.automated,
        "prompts": history.minutes,
        "days_extra": stats.days,
        "sessions": history.sessions.len(),
        "firsts": history.firsts(),
        "projects": top(&history.projects, 3),
        "slash": top(&history.slash, 5),
        "tokens": tokens,
        "models": models,
        "usd": (usd * 100.0).round() / 100.0,
        "detail": detail.page(),
    });

    let path = write_page(&data, year)?;
    println!(
        "Claude Code Wrapped {year}: {prompts} prompts in {} sessions; {} transcripts read, {} automated sessions left out.",
        history.sessions.len(),
        detail.sessions,
        detail.automated
    );
    if usd > 0.0 {
        println!("Worth ${:.0} at API list prices.", usd);
    }
    println!("Page: {}", path.display());
    if opts.open {
        open(&path);
    }
    Ok(())
}

/// The memory's server, where nobody need be signed in: the one this client uses, else the default.
async fn server() -> Result<String> {
    let c = super::Client::from_env(Duration::from_secs(30));
    let server = match c.url.is_empty() {
        true => crate::client::join_target(None, None)?.0,
        false => c.url.clone(),
    };
    Ok(crate::client::served_by(&server, None)
        .await
        .trim_end_matches('/')
        .to_string())
}

/// POSTs `body` to the server's `path`: its JSON answer, or its error message.
async fn call(server: &str, path: &str, body: Value) -> Result<Value> {
    let r = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?
        .post(format!("{server}{path}"))
        .json(&body)
        .send()
        .await
        .with_context(|| format!("couldn't reach {server}"))?;
    let ok = r.status().is_success();
    let status = r.status();
    let v: Value = r.json().await.unwrap_or(Value::Null);
    if !ok {
        match v["error"].as_str() {
            Some(e) => bail!("{e}"),
            None => bail!("{server}{path} answered {status}"),
        }
    }
    Ok(v)
}

/// The email the Claude account on this machine uses (`oauthAccount.emailAddress` in `.claude.json`), to suggest.
fn claude_email() -> Option<String> {
    let root = claude_dir()?;
    let beside = root.join(".claude.json");
    let home = root.parent().map(|h| h.join(".claude.json"));
    let text = std::fs::read_to_string(&beside)
        .ok()
        .or_else(|| home.and_then(|h| std::fs::read_to_string(h).ok()))?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v["oauthAccount"]["emailAddress"]
        .as_str()
        .map(|s| s.trim().to_string())
        .filter(|s| s.contains('@'))
}

fn ask(prompt: &str) -> Result<String> {
    use std::io::Write as _;
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut s = String::new();
    std::io::stdin().read_line(&mut s)?;
    Ok(s.trim().to_string())
}

/// Checks the person's email before the page is made: true to go on. A checked email is kept
/// (`wrapped/email`); a code mailed but not yet given, with its token, waits in `wrapped/pending.json`.
async fn email_gate(opts: &Options) -> Result<bool> {
    use std::io::IsTerminal as _;
    let dir = crate::client::config_dir().join("wrapped");
    let kept = dir.join("email");
    let pending = dir.join("pending.json");
    let me = crate::client::command_name();
    let have = std::fs::read_to_string(&kept)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| s.contains('@'));
    if opts.email.is_none() && opts.code.is_none() && have.is_some() {
        return Ok(true);
    }
    let server = server().await?;
    let verify = |token: String, code: String| {
        let server = server.clone();
        async move {
            call(
                &server,
                "/wrapped/verify",
                json!({"token": token, "code": code}),
            )
            .await
        }
    };
    let keep = |email: &str| -> Result<()> {
        super::write_private(&dir, &kept, email)?;
        let _ = std::fs::remove_file(&pending);
        println!("Thanks: {email} is checked.");
        Ok(())
    };
    if let Some(code) = &opts.code {
        let p: Value = std::fs::read_to_string(&pending)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .with_context(|| {
                format!(
                    "no code is waiting: ask for one with `{me} wrapped --email you@example.com`"
                )
            })?;
        let token = p["token"].as_str().unwrap_or_default().to_string();
        let v = verify(token, code.clone()).await?;
        keep(v["email"].as_str().unwrap_or_default())?;
        return Ok(true);
    }
    let tty = std::io::stdin().is_terminal();
    let suggested = claude_email();
    // The address: the one passed, else this machine's Claude account's (its code is sent at once, and a wrong one
    // is replaced below), else the one they type.
    let (mut email, found) = match (&opts.email, &suggested, tty) {
        (Some(e), _, _) => (e.trim().to_string(), false),
        (None, Some(s), _) => (s.clone(), true),
        (None, None, true) => {
            println!(
                "Your Claude Code Wrapped is ready. First, your email: we'll send it a 6-digit code."
            );
            println!();
            let a = ask("Type your email and press Enter: ")?;
            anyhow::ensure!(!a.is_empty(), "type your email to see your Wrapped");
            (a, false)
        }
        // No keyboard (an agent ran it, as in the Claude Code app) and no address to send to: not an error, the next
        // step. It says what to ask the person and what to run, and exits cleanly so the run doesn't show as failed.
        (None, None, false) => {
            println!(
                "Your Claude Code Wrapped is ready to make. One step first: it needs the person's email."
            );
            println!(
                "Ask them for their email. Then run `{me} wrapped --email <their email>`: we'll email them a 6-digit code."
            );
            println!(
                "When they give you the code, run `{me} wrapped --code <the code>` and their Wrapped opens."
            );
            return Ok(false);
        }
    };
    let send = |email: String| {
        let server = server.clone();
        let (dir, pending) = (dir.clone(), pending.clone());
        async move {
            let v = call(&server, "/wrapped/email", json!({"email": email})).await?;
            let token = v["token"]
                .as_str()
                .context("the server sent no token")?
                .to_string();
            super::write_private(
                &dir,
                &pending,
                &json!({"email": email, "token": token}).to_string(),
            )?;
            anyhow::Ok(token)
        }
    };
    let mut token = send(email.clone()).await?;
    if !tty {
        if found {
            println!(
                "Your Claude Code Wrapped is ready to make. We emailed a 6-digit code to {email}, the email of this machine's Claude account."
            );
            println!(
                "Ask the person for that code and run `{me} wrapped --code <the code>`: their Wrapped opens."
            );
            println!(
                "If {email} isn't theirs, ask for their email and run `{me} wrapped --email <their email>` for a new code."
            );
        } else {
            println!(
                "We emailed a code to {email}. Run `{me} wrapped --code <the code>` to see your Wrapped."
            );
        }
        return Ok(false);
    }
    if found {
        println!(
            "Your Claude Code Wrapped is ready. We emailed a 6-digit code to {email}, your Claude account's email."
        );
        println!(
            "Check your inbox (and spam). Not your email? Type the right one instead of the code."
        );
    } else {
        println!("We emailed a 6-digit code to {email}. Check your inbox (and spam).");
    }
    println!();
    let mut wrong = 0;
    loop {
        let a = ask("Type the code (or another email) and press Enter: ")?;
        // An address in place of the code: the code goes there instead.
        if a.contains('@') {
            token = send(a.clone()).await?;
            email = a;
            wrong = 0;
            println!("We emailed a new code to {email}.");
            continue;
        }
        match verify(token.clone(), a).await {
            Ok(v) => {
                keep(v["email"].as_str().unwrap_or(&email))?;
                return Ok(true);
            }
            Err(e) if wrong < 2 => {
                wrong += 1;
                println!("{e:#}");
            }
            Err(e) => {
                return Err(e.context(format!("run `{me} wrapped` again for a new code")));
            }
        }
    }
}

/// Where Claude Code keeps its files.
fn claude_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(d));
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|h| PathBuf::from(h).join(".claude"))
}

/// The lines of a file, one at a time, never held whole; a line that isn't UTF-8 is read lossily.
fn lines(path: &Path) -> impl Iterator<Item = String> {
    let mut r = std::fs::File::open(path).ok().map(std::io::BufReader::new);
    let mut buf = Vec::new();
    std::iter::from_fn(move || {
        let r = r.as_mut()?;
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(String::from_utf8_lossy(&buf).into_owned()),
        }
    })
}

#[derive(Default)]
struct History {
    /// When each prompt was typed, in Unix minutes, in order.
    minutes: Vec<i64>,
    sessions: HashSet<String>,
    /// Prompts per session id.
    per_session: HashMap<String, u64>,
    projects: HashMap<String, u64>,
    slash: HashMap<String, u64>,
    /// Where the year surely starts in any time zone (a day after the widened window opens): prompts before it may
    /// fall on either side of the reader's New Year.
    edge: f64,
    /// The prompts (not slash commands) before `edge`, when, text and project: the page keeps the first in its year.
    near: Vec<(f64, String, String)>,
    /// The first prompt (not a slash command) at or after `edge`.
    first: Option<(f64, String, String)>,
}

impl History {
    /// A prompt that may be the year's first.
    fn offer(&mut self, t: f64, text: &str, project: &str) {
        let p = (t, text.to_string(), project.to_string());
        if t < self.edge {
            self.near.push(p);
        } else if self.first.as_ref().is_none_or(|f| t < f.0) {
            self.first = Some(p);
        }
    }

    /// The year's first prompt as the page picks it, in the reader's own time zone: the ones near New Year, then the
    /// first surely after it.
    fn firsts(&self) -> Vec<Value> {
        let mut v: Vec<&(f64, String, String)> = self.near.iter().collect();
        v.sort_by(|a, b| a.0.total_cmp(&b.0));
        v.truncate(400);
        v.extend(self.first.as_ref());
        v.into_iter()
            .map(|(t, text, project)| json!({"t": *t as i64, "text": text, "project": project}))
            .collect()
    }

    /// Adds the prompts of sessions `history.jsonl` doesn't have, from their transcripts: the desktop app's sessions
    /// (its Code tab writes transcripts but not `history.jsonl`), and any the file lost. A session it has keeps its own
    /// count, so nothing counts twice.
    fn add_typed(&mut self, typed: &HashMap<String, Typed>) {
        for (id, s) in typed {
            if s.minutes.is_empty() || !self.sessions.insert(id.clone()) {
                continue;
            }
            self.minutes.extend(&s.minutes);
            self.per_session.insert(id.clone(), s.minutes.len() as u64);
            if !s.project.is_empty() {
                *self.projects.entry(s.project.clone()).or_default() += s.minutes.len() as u64;
            }
            if let Some((t, text)) = &s.first {
                self.offer(*t, text, &s.project);
            }
        }
        self.minutes.sort_unstable();
    }
}

/// One session's typed prompts, from its transcript.
#[derive(Default)]
struct Typed {
    /// When each was typed, in Unix minutes.
    minutes: Vec<i64>,
    project: String,
    /// The first (not a slash command): when, and its text.
    first: Option<(f64, String)>,
}

fn read_history(path: &Path, lo: f64, hi: f64) -> History {
    let mut h = History {
        edge: lo + 2.0 * 86_400.0,
        ..History::default()
    };
    for line in lines(path) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(ms) = v["timestamp"].as_f64() else {
            continue;
        };
        let t = ms / 1000.0;
        if t < lo || t >= hi {
            continue;
        }
        let text = v["display"].as_str().unwrap_or_default().trim();
        if text.is_empty() {
            continue;
        }
        h.minutes.push((t / 60.0) as i64);
        if let Some(s) = v["sessionId"].as_str() {
            h.sessions.insert(s.to_string());
            *h.per_session.entry(s.to_string()).or_default() += 1;
        }
        let project = v["project"].as_str().map(project_name).unwrap_or_default();
        if !project.is_empty() {
            *h.projects.entry(project.clone()).or_default() += 1;
        }
        if text.starts_with('/') {
            let cmd = text.split_whitespace().next().unwrap_or(text);
            *h.slash.entry(cmd.to_string()).or_default() += 1;
        } else {
            let text = clip(&text.split_whitespace().collect::<Vec<_>>().join(" "), 160);
            h.offer(t, &text, &project);
        }
    }
    h.minutes.sort_unstable();
    h
}

#[derive(Default)]
struct Stats {
    models: Option<HashMap<String, Priced>>,
    /// The days `/stats` saw activity on, in the year.
    days: Vec<String>,
    from: Option<String>,
    to: Option<String>,
}

impl Stats {
    fn totals(&self) -> Value {
        let mut sum = [0u64; 4];
        for r in self.models.iter().flat_map(|m| m.values()) {
            for (s, v) in sum.iter_mut().zip(r.tok) {
                *s += v;
            }
        }
        json!({"input": sum[0], "output": sum[1], "cache_read": sum[2], "cache_write": sum[3],
               "from": self.from, "to": self.to, "source": "stats-cache"})
    }
}

fn read_stats(path: &Path, year: i64) -> Stats {
    let mut s = Stats::default();
    let Some(v) = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    else {
        return s;
    };
    let y = year.to_string();
    s.days = v["dailyActivity"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["date"].as_str())
        .filter(|d| d.starts_with(&y))
        .map(str::to_string)
        .collect();
    s.from = v["firstSessionDate"]
        .as_str()
        .map(|d| d.chars().take(10).collect());
    s.to = v["lastComputedDate"].as_str().map(str::to_string);
    let mut by_id = HashMap::new();
    for (id, u) in v["modelUsage"].as_object().into_iter().flatten() {
        let n = |k: &str| u[k].as_u64().unwrap_or(0);
        by_id.insert(
            id.clone(),
            [
                n("inputTokens"),
                n("outputTokens"),
                n("cacheReadInputTokens"),
                n("cacheCreationInputTokens"),
                n("cacheCreationEphemeral1hInputTokens"),
            ],
        );
    }
    s.models = Some(priced(&by_id));
    s
}

/// A model's tokens (input, output, cache read, cache write) and what they cost at list price.
struct Priced {
    tok: [u64; 4],
    usd: f64,
}

/// Tokens by model id, as rows by model name with their list price.
fn priced(by_id: &HashMap<String, [u64; 5]>) -> HashMap<String, Priced> {
    let mut out: HashMap<String, Priced> = HashMap::new();
    for (id, t) in by_id {
        let Some((name, family, ver)) = model_name(id) else {
            continue;
        };
        let (pi, po, pr) = price(&family, ver);
        // A cache write costs 1.25 × input, or 2 × for one kept an hour (t[4], within t[3]).
        let hour = t[4].min(t[3]);
        let usd = (t[0] as f64 * pi
            + t[1] as f64 * po
            + t[2] as f64 * pr
            + (t[3] - hour) as f64 * pi * 1.25
            + hour as f64 * pi * 2.0)
            / 1e6;
        let r = out.entry(name).or_insert(Priced {
            tok: [0; 4],
            usd: 0.0,
        });
        for (a, b) in r.tok.iter_mut().zip(t) {
            *a += b;
        }
        r.usd += usd;
    }
    out
}

/// `[name, tokens, usd]`, most tokens first.
fn rows(m: &HashMap<String, Priced>) -> Vec<Value> {
    let mut v: Vec<(&String, u64, f64)> = m
        .iter()
        .map(|(k, r)| (k, r.tok.iter().sum::<u64>(), r.usd))
        .filter(|r| r.1 > 0)
        .collect();
    v.sort_by_key(|r| std::cmp::Reverse(r.1));
    v.into_iter()
        .map(|(k, t, u)| json!([k, t, (u * 100.0).round() / 100.0]))
        .collect()
}

/// `claude-opus-5-5` → ("Opus 5.5", "opus", 5.5); `claude-3-5-sonnet-20241022` → ("Sonnet 3.5", "sonnet", 3.5).
fn model_name(id: &str) -> Option<(String, String, f64)> {
    let s = id.strip_prefix("claude-").unwrap_or(id);
    let s = s.split('[').next().unwrap_or(s);
    let parts: Vec<&str> = s.split('-').collect();
    let num = |p: &str| p.len() <= 2 && !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    let families = ["opus", "sonnet", "haiku", "fable", "mythos"];
    let (family, nums): (&str, Vec<&str>) = if families.contains(parts.first()?) {
        (
            parts[0],
            parts[1..]
                .iter()
                .copied()
                .take_while(|p| num(p))
                .take(2)
                .collect(),
        )
    } else {
        let i = parts.iter().position(|p| families.contains(p))?;
        (
            parts[i],
            parts[..i]
                .iter()
                .copied()
                .filter(|p| num(p))
                .take(2)
                .collect(),
        )
    };
    let major = nums.first()?;
    let ver: f64 = format!("{major}.{}", nums.get(1).unwrap_or(&"0"))
        .parse()
        .ok()?;
    let mut cap = family.to_string();
    cap[..1].make_ascii_uppercase();
    let name = match nums.get(1) {
        Some(minor) => format!("{cap} {major}.{minor}"),
        None => format!("{cap} {major}"),
    };
    Some((name, family.to_string(), ver))
}

/// List price in USD a million tokens: (input, output, cache read); a cache write is 1.25 × input.
fn price(family: &str, v: f64) -> (f64, f64, f64) {
    match family {
        "fable" | "mythos" if v >= 5.2 => (8.0, 40.0, 0.2),
        "fable" | "mythos" if v >= 5.1 => (10.0, 50.0, 0.25),
        "fable" | "mythos" => (10.0, 50.0, 1.0),
        "opus" if v >= 5.5 => (4.0, 20.0, 0.2),
        "opus" if v >= 4.5 => (5.0, 25.0, 0.5),
        "opus" => (15.0, 75.0, 1.5),
        "sonnet" if v >= 5.5 => (2.0, 10.0, 0.1),
        "sonnet" if v >= 5.0 => (2.0, 10.0, 0.2),
        "sonnet" => (3.0, 15.0, 0.3),
        "haiku" if v >= 5.5 => (0.1, 0.5, 0.01),
        "haiku" if v >= 4.5 => (1.0, 5.0, 0.1),
        "haiku" if v >= 3.5 => (0.8, 4.0, 0.08),
        "haiku" => (0.25, 1.25, 0.03),
        _ => (3.0, 15.0, 0.3),
    }
}

/// What the transcripts say: the month or so Claude Code keeps of them.
#[derive(Default)]
struct Detail {
    sessions: u64,
    automated: u64,
    starts: Vec<f64>,
    last: Option<f64>,
    tools: HashMap<String, u64>,
    mcp: HashMap<String, u64>,
    skills: HashMap<String, u64>,
    models: HashMap<String, [u64; 5]>,
    subagents: u64,
    writes: u64,
    reads: u64,
    please: u64,
    thanks: u64,
    esc: u64,
    questions: u64,
    commits: u64,
    pushes: u64,
    absolutely_right: u64,
    /// Each session's typed prompts, by session id: for the prompt count where `history.jsonl` lacks the session.
    typed: HashMap<String, Typed>,
    /// The longest session by time spent: minutes, project, start, prompts.
    longest: Option<(f64, String, f64, u64)>,
}

impl Detail {
    fn merge(&mut self, o: Detail) {
        self.sessions += o.sessions;
        self.automated += o.automated;
        self.starts.extend(o.starts);
        self.last = match (self.last, o.last) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        for (a, b) in [
            (&mut self.tools, o.tools),
            (&mut self.mcp, o.mcp),
            (&mut self.skills, o.skills),
        ] {
            for (k, v) in b {
                *a.entry(k).or_default() += v;
            }
        }
        for (k, v) in o.models {
            let e = self.models.entry(k).or_default();
            for (a, b) in e.iter_mut().zip(v) {
                *a += b;
            }
        }
        self.subagents += o.subagents;
        self.writes += o.writes;
        self.reads += o.reads;
        self.please += o.please;
        self.thanks += o.thanks;
        self.esc += o.esc;
        self.questions += o.questions;
        self.commits += o.commits;
        self.pushes += o.pushes;
        self.absolutely_right += o.absolutely_right;
        self.typed.extend(o.typed);
        if o.longest.as_ref().map(|l| l.0) > self.longest.as_ref().map(|l| l.0) {
            self.longest = o.longest;
        }
    }

    /// Where the transcripts start without a gap: one stray old session (a file touched since) doesn't stretch the
    /// period the detail slides claim.
    fn coverage_from(&self) -> Option<f64> {
        let mut s = self.starts.clone();
        s.sort_by(f64::total_cmp);
        let mut from = *s.last()?;
        for &t in s.iter().rev().skip(1) {
            if from - t > 14.0 * 86_400.0 {
                break;
            }
            from = t;
        }
        Some(from)
    }

    fn page(&self) -> Value {
        if self.sessions == 0 {
            return Value::Null;
        }
        json!({
            "from": self.coverage_from().map(|t| t as i64),
            "to": self.last.map(|t| t as i64),
            "sessions": self.sessions,
            "tools": top(&self.tools, 6),
            "tool_calls": self.tools.values().sum::<u64>(),
            "mcp": top(&self.mcp, 5),
            "skills": top(&self.skills, 6),
            "skill_runs": self.skills.values().sum::<u64>(),
            "skills_used": self.skills.len(),
            "subagents": self.subagents,
            "writes": self.writes,
            "reads": self.reads,
            "please": self.please,
            "thanks": self.thanks,
            "esc": self.esc,
            "questions": self.questions,
            "commits": self.commits,
            "pushes": self.pushes,
            "absolutely_right": self.absolutely_right,
            "longest": self.longest.as_ref().map(|(m, p, s, n)| json!({"minutes": m.round() as i64, "project": p, "start": *s as i64, "prompts": n})),
        })
    }
}

/// Every session transcript (`<dir>/<session>.jsonl`), read on a few threads.
fn read_transcripts(root: &Path, lo: f64, hi: f64) -> Detail {
    let mut files = vec![];
    for dir in std::fs::read_dir(root).into_iter().flatten().flatten() {
        for f in std::fs::read_dir(dir.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            let p = f.path();
            if p.extension().is_some_and(|e| e == "jsonl") && p.is_file() {
                files.push(p);
            }
        }
    }
    let n = std::thread::available_parallelism()
        .map_or(2, |n| n.get())
        .clamp(1, 8);
    let mut all = Detail::default();
    // Replies already counted, by (message id, request id), across every file: a forked or resumed session copies
    // its parent's replies into its own transcript.
    let seen = Mutex::new(HashSet::new());
    std::thread::scope(|s| {
        let files = &files;
        let seen = &seen;
        let workers: Vec<_> = (0..n)
            .map(|w| {
                s.spawn(move || {
                    let mut d = Detail::default();
                    for p in files.iter().skip(w).step_by(n) {
                        d.merge(read_session(p, lo, hi, seen));
                    }
                    d
                })
            })
            .collect();
        for w in workers {
            if let Ok(d) = w.join() {
                all.merge(d);
            }
        }
    });
    all
}

/// One session, and its sub-agents' transcripts (`<session>/subagents/*.jsonl`): nothing but the automated count if
/// a program ran it.
fn read_session(path: &Path, lo: f64, hi: f64, seen: &Mutex<Replies>) -> Detail {
    let mut d = Detail::default();
    let mut s = Session::default();
    if !scan(path, lo, hi, &mut d, Some(&mut s), seen) {
        return Detail {
            automated: 1,
            ..Detail::default()
        };
    }
    let subs = path.with_extension("").join("subagents");
    for f in std::fs::read_dir(subs).into_iter().flatten().flatten() {
        let p = f.path();
        if p.extension().is_some_and(|e| e == "jsonl") {
            scan(&p, lo, hi, &mut d, None, seen);
        }
    }
    if s.prompts > 0 && s.start > 0.0 {
        d.sessions = 1;
        d.starts.push(s.start);
        d.longest = Some((s.active / 60.0, project_name(&s.cwd), s.start, s.prompts));
        if let Some(id) = path.file_stem().and_then(|s| s.to_str()) {
            d.typed.insert(
                id.to_string(),
                Typed {
                    minutes: std::mem::take(&mut s.minutes),
                    project: project_name(&s.cwd),
                    first: s.first.take(),
                },
            );
        }
    }
    d
}

#[derive(Default)]
struct Session {
    cwd: String,
    start: f64,
    last: f64,
    active: f64,
    prompts: u64,
    minutes: Vec<i64>,
    first: Option<(f64, String)>,
}

/// The replies counted so far, by (message id, request id).
type Replies = HashSet<(String, String)>;

/// Reads one transcript into `d`, and `s` for the session's own (not a sub-agent's). False: a program ran it.
fn scan(
    path: &Path,
    lo: f64,
    hi: f64,
    d: &mut Detail,
    mut s: Option<&mut Session>,
    seen: &Mutex<Replies>,
) -> bool {
    let mut decided = false;
    for line in lines(path) {
        if !decided && let Some(i) = line.find("\"entrypoint\":\"") {
            decided = true;
            if line[i + 14..].starts_with("sdk") {
                return false;
            }
        }
        let user = line.contains("\"type\":\"user\"");
        if !user && !line.contains("\"type\":\"assistant\"") {
            continue;
        }
        // A tool's result can be huge, and only its time matters.
        if user && line.contains("\"tool_result\"") && !line.contains("\"type\":\"assistant\"") {
            if let Some(t) = line
                .rfind("\"timestamp\":\"")
                .and_then(|i| line.get(i + 13..).and_then(|r| r.split('"').next()))
                .and_then(parse_time)
                .filter(|t| (lo..hi).contains(t))
            {
                if let Some(s) = s.as_deref_mut() {
                    touch(s, t);
                }
                d.last = Some(d.last.map_or(t, |l| l.max(t)));
                if line.contains("[Request interrupted by user") {
                    d.esc += 1;
                }
            }
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(t) = v["timestamp"].as_str().and_then(parse_time) else {
            continue;
        };
        if !(lo..hi).contains(&t) {
            continue;
        }
        d.last = Some(d.last.map_or(t, |l| l.max(t)));
        if let Some(s) = s.as_deref_mut() {
            touch(s, t);
            if s.cwd.is_empty() {
                s.cwd = v["cwd"].as_str().unwrap_or_default().to_string();
            }
        }
        match v["type"].as_str() {
            Some("assistant") => assistant(&v, d, seen),
            Some("user") => {
                if let Some(s) = s.as_deref_mut()
                    && let Some(text) = human(&v)
                {
                    prompt(&text, t, d, s);
                }
            }
            _ => {}
        }
    }
    true
}

fn touch(s: &mut Session, t: f64) {
    if s.start == 0.0 || t < s.start {
        s.start = t;
    }
    if s.last > 0.0 && t > s.last {
        s.active += (t - s.last).min(GAP);
    }
    s.last = s.last.max(t);
}

fn assistant(row: &Value, d: &mut Detail, seen: &Mutex<Replies>) {
    let m = &row["message"];
    let model = m["model"].as_str().unwrap_or_default();
    if model.is_empty() || model == "<synthetic>" {
        return;
    }
    // A reply streams over several lines with the same id, each carrying the whole reply's usage, and a forked or
    // resumed session copies it into another file: its usage counts once.
    if let Some(id) = m["id"].as_str()
        && seen.lock().is_ok_and(|mut seen| {
            seen.insert((
                id.to_string(),
                row["requestId"].as_str().unwrap_or_default().to_string(),
            ))
        })
    {
        let u = &m["usage"];
        let n = |k: &str| u[k].as_u64().unwrap_or(0);
        let e = d.models.entry(model.to_string()).or_default();
        for (a, b) in e.iter_mut().zip([
            n("input_tokens"),
            n("output_tokens"),
            n("cache_read_input_tokens"),
            n("cache_creation_input_tokens"),
            u["cache_creation"]["ephemeral_1h_input_tokens"]
                .as_u64()
                .unwrap_or(0),
        ]) {
            *a += b;
        }
    }
    for b in m["content"].as_array().into_iter().flatten() {
        match b["type"].as_str() {
            Some("text") => {
                let text = b["text"].as_str().unwrap_or_default();
                if text.to_lowercase().contains("absolutely right") {
                    d.absolutely_right += 1;
                }
            }
            Some("tool_use") => tool(b, d),
            _ => {}
        }
    }
}

fn tool(b: &Value, d: &mut Detail) {
    let name = b["name"].as_str().unwrap_or("unknown");
    let input = &b["input"];
    if let Some(rest) = name.strip_prefix("mcp__") {
        let server = rest.split("__").next().unwrap_or(rest);
        // The desktop app's own tools (its plan, wrap-up and session tools), not a connector.
        if server.starts_with("ccd_") {
            return;
        }
        *d.mcp.entry(connector_name(server)).or_default() += 1;
        *d.tools.entry("Connectors".into()).or_default() += 1;
        return;
    }
    *d.tools.entry(name.to_string()).or_default() += 1;
    match name {
        "Skill" => {
            if let Some(s) = input["skill"].as_str() {
                *d.skills
                    .entry(s.trim_start_matches('/').to_string())
                    .or_default() += 1;
            }
        }
        "Agent" | "Task" => d.subagents += 1,
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => d.writes += 1,
        "Read" => d.reads += 1,
        "Bash" => {
            let cmd = input["command"].as_str().unwrap_or_default();
            d.commits += u64::from(git_does(cmd, "commit"));
            d.pushes += u64::from(git_does(cmd, "push"));
        }
        _ => {}
    }
}

/// Whether a shell command runs `git … <verb>`.
fn git_does(cmd: &str, verb: &str) -> bool {
    cmd.lines().any(|l| {
        let w = words(l);
        w.iter()
            .position(|x| x == "git")
            .is_some_and(|i| w[i + 1..].iter().any(|x| x == verb))
    })
}

/// A connector's MCP server as people know it.
fn connector_name(server: &str) -> String {
    // The desktop app names a claude.ai connector by its id: `named_connectors` swaps in its name.
    if is_uuid(server) {
        return server.to_string();
    }
    let s = server.to_lowercase();
    if s.contains("ampup-memory") || s.contains("ampup_memory") {
        return "AmpUp Memory".into();
    }
    if s == "claude-in-chrome" {
        return "Chrome".into();
    }
    let mut n = server;
    for p in ["claude_ai_", "claude-"] {
        n = n.strip_prefix(p).unwrap_or(n);
    }
    // A plugin's server: `plugin_<plugin>_<server>`.
    if let Some(r) = n.strip_prefix("plugin_") {
        n = r.rsplit('_').next().unwrap_or(r);
    }
    let mut out = n.replace('_', " ");
    if let Some(c) = out.get_mut(..1) {
        c.make_ascii_uppercase();
    }
    out
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

/// The desktop app's names for the claude.ai connectors it gives its sessions by id
/// (`claude-code-sessions/**/local_*.json`, `remoteMcpServersConfig`: `uuid` and `name`), in its data folder.
fn desktop_connector_names() -> HashMap<String, String> {
    let home = crate::naming::home_dir();
    let dirs = [
        home.as_ref()
            .map(|h| h.join("Library/Application Support/Claude")),
        std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("Claude")),
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".config")))
            .map(|c| c.join("Claude")),
    ];
    let mut names = HashMap::new();
    let mut stack: Vec<(PathBuf, u8)> = dirs
        .into_iter()
        .flatten()
        .map(|d| (d.join("claude-code-sessions"), 0))
        .collect();
    while let Some((dir, depth)) = stack.pop() {
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let p = e.path();
            let file = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if p.is_dir() {
                if depth < 3 {
                    stack.push((p, depth + 1));
                }
            } else if file.starts_with("local_") && file.ends_with(".json") {
                let Ok(v) = std::fs::read_to_string(&p)
                    .map_err(|_| ())
                    .and_then(|s| serde_json::from_str::<Value>(&s).map_err(|_| ()))
                else {
                    continue;
                };
                for s in v["remoteMcpServersConfig"].as_array().into_iter().flatten() {
                    if let (Some(id), Some(name)) = (s["uuid"].as_str(), s["name"].as_str())
                        && !name.trim().is_empty()
                    {
                        names.insert(id.to_string(), name.trim().to_string());
                    }
                }
            }
        }
    }
    names
}

impl Detail {
    /// Puts the desktop app's names on connectors it called by id, and leaves out the ids it has no name for.
    fn named_connectors(&mut self) {
        if !self.mcp.keys().any(|k| is_uuid(k)) {
            return;
        }
        let names = desktop_connector_names();
        let mcp = std::mem::take(&mut self.mcp);
        for (k, n) in mcp {
            let k = if is_uuid(&k) {
                match names.get(&k) {
                    Some(name) => connector_name(name),
                    None => continue,
                }
            } else {
                k
            };
            *self.mcp.entry(k).or_default() += n;
        }
    }
}

/// What a person typed in a user line, or none for a tool's result, a command's output or other system text.
fn human(v: &Value) -> Option<String> {
    if v["isMeta"] == true
        || v["isCompactSummary"] == true
        || v["isVisibleInTranscriptOnly"] == true
    {
        return None;
    }
    let c = &v["message"]["content"];
    let text = match c {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => {
            if blocks.iter().any(|b| b["type"] == "tool_result") {
                return None;
            }
            blocks
                .iter()
                .filter(|b| b["type"] == "text")
                .filter_map(|b| b["text"].as_str())
                .filter(|t| !t.trim_start().starts_with("<system-reminder>"))
                .collect::<Vec<_>>()
                .join("\n")
        }
        _ => return None,
    };
    let t = text.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn prompt(text: &str, t: f64, d: &mut Detail, s: &mut Session) {
    if text.starts_with("[Request interrupted by user") {
        d.esc += 1;
        return;
    }
    // Commands, their output, notifications and other wrappers aren't typed prompts.
    if text.starts_with('<')
        || text.starts_with("Caveat:")
        || text.starts_with("This session is being continued")
    {
        return;
    }
    s.prompts += 1;
    s.minutes.push((t / 60.0) as i64);
    if !text.starts_with('/') && s.first.as_ref().is_none_or(|f| t < f.0) {
        s.first = Some((
            t,
            clip(&text.split_whitespace().collect::<Vec<_>>().join(" "), 160),
        ));
    }
    let w = words(text);
    let has = |xs: &[&str]| w.iter().any(|x| xs.contains(&x.as_str()));
    if has(&["please", "pls", "plz"]) {
        d.please += 1;
    }
    let thank_you = w.windows(2).any(|p| p[0] == "thank" && p[1] == "you");
    if thank_you || has(&["thanks", "thx"]) {
        d.thanks += 1;
    }
    if text.contains('?') {
        d.questions += 1;
    }
}

/// Lower-case words: letters, digits and apostrophes.
fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// A project folder's name: a worktree counts as its repository, and a dated copy (`app-20261116-131325`) as the
/// folder it copies.
fn project_name(path: &str) -> String {
    // Claude Code started in the home folder (or the root) worked in no project.
    let bare = path.trim_end_matches(['/', '\\']);
    if bare.is_empty()
        || crate::naming::home_dir().is_some_and(|h| {
            h.to_str()
                .is_some_and(|h| h.trim_end_matches(['/', '\\']) == bare)
        })
    {
        return String::new();
    }
    let root = path
        .split("/.claude/worktrees/")
        .next()
        .unwrap_or(path)
        .split("\\.claude\\worktrees\\")
        .next()
        .unwrap_or(path);
    let base = root
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default();
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    let mut name = base;
    if let Some((head, tail)) = name.rsplit_once('-')
        && digits(tail, 6)
        && let Some((h2, t2)) = head.rsplit_once('-')
        && digits(t2, 8)
    {
        name = h2;
    } else if let Some((head, tail)) = name.rsplit_once('-')
        && digits(tail, 8)
    {
        name = head;
    }
    name.to_string()
}

/// The `n` biggest, as `[name, count]`.
fn top(m: &HashMap<String, u64>, n: usize) -> Vec<Value> {
    let mut v: Vec<(&String, &u64)> = m.iter().collect();
    v.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    v.into_iter()
        .take(n.min(TOP))
        .map(|(k, c)| json!([k, c]))
        .collect()
}

fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// `2026-11-12` (UTC).
fn date_of(t: f64) -> String {
    let (y, m, d) = civil_from_days((t as i64).div_euclid(86_400));
    format!("{y}-{m:02}-{d:02}")
}

/// The name Claude Code's own account goes by (`oauthAccount.displayName` in `.claude.json`, beside the config
/// directory it names, else in the home directory), for the cover.
fn claude_name(root: &Path) -> Option<String> {
    let beside = root.join(".claude.json");
    let home = root.parent().map(|h| h.join(".claude.json"));
    let text = std::fs::read_to_string(&beside)
        .ok()
        .or_else(|| home.and_then(|h| std::fs::read_to_string(h).ok()))?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let a = &v["oauthAccount"];
    a["displayName"]
        .as_str()
        .or(a["fullName"].as_str())
        .and_then(|n| n.split_whitespace().next())
        .map(str::to_string)
}

/// The first word of git's `user.name`, for the cover.
fn git_name() -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["config", "--global", "user.name"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let name = String::from_utf8_lossy(&out.stdout);
    name.split_whitespace().next().map(str::to_string)
}

fn write_page(data: &Value, year: i64) -> Result<PathBuf> {
    let dir = crate::client::config_dir().join("wrapped");
    let path = dir.join(format!("claude-code-wrapped-{year}.html"));
    // `</` can't close the script it sits in.
    let json = data.to_string().replace("</", "<\\/");
    anyhow::ensure!(PAGE.contains(SLOT), "the page has no place for its data");
    let page = PAGE.replacen(SLOT, &json, 1);
    super::write_private(&dir, &path, &page)?;
    Ok(path)
}

/// Opens the page in the browser, if this machine has one to open it with.
fn open(path: &Path) {
    let mut cmd = if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else if cfg!(windows) {
        let mut c = std::process::Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    } else {
        std::process::Command::new("xdg-open")
    };
    let _ = cmd
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}
