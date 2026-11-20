//! Sources a `serve --local` server reads by itself, with the credentials already on this machine: no account
//! with anyone, no webhook, no public address. `ampup-memory sources add github OWNER/REPO` names one in
//! `DIR/sources.json`; the server reads that file every minute and each source on it every [`EVERY`], writing
//! what changed as episodes through the same path `/ingest` takes (redaction, the episode types' checks, and a
//! record sent again as it was being taken without a write).
//!
//! **GitHub.** A repository's issues and pull requests, each as of its last update (a later update is a new
//! episode beside it), in the format a hosted deployment's GitHub connector writes: source `github:OWNER/REPO#N`,
//! about `repo:OWNER/REPO` and `issue:`/`pr:OWNER/REPO#N`. The token is the one this machine already holds:
//! `GITHUB_TOKEN` or `GH_TOKEN` in the server's environment, else `gh auth token` (`gh` on `PATH`, else where it
//! installs: the background service starts with a bare `PATH`); a public repository is also
//! read with none (at GitHub's lower unauthenticated rate). It is never written to a file or taken on the
//! command line.
//!
//! **What's read.** From `--since` (default [`BACKFILL_DAYS`] days back) on, oldest change first, then what changed
//! from [`OVERLAP`] before the newest change read (the cursor in `DIR/sources-state.json`). GitHub lists and filters
//! by a time that can lag the `updated_at` it shows (a few records in a thousand, by up to days), so a round reads
//! offset pages from one `since` rather than moving `since` along, and once a day a round starts [`SWEEP`] back
//! instead, for a change listed under an older time. What's held already as sent isn't written again. A round reads at
//! most [`MAX_PAGES`] pages of 100 a source; one cut short (that cap, an error) keeps the earliest change on its last
//! page as the cursor, since a record listed early can carry a later time than the pages not yet read.
//!
//! **Who reads it.** The groups the server reads as (`group:local` by default): on `serve --local` that's the one
//! person whose machine it is.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// How often each source is read.
pub const EVERY: Duration = Duration::from_secs(600);
/// How often the list of sources is looked at again (a source just added is read within this).
const TICK: Duration = Duration::from_secs(60);
/// How far back a source just added is read, unless `--since` says otherwise.
pub const BACKFILL_DAYS: i64 = 30;
/// Pages of 100 read from one source in one round.
const MAX_PAGES: u32 = 50;
/// How far before the newest change last read a round starts again.
const OVERLAP: chrono::Duration = chrono::Duration::hours(1);
/// How far back the day's wider round starts, and how often it runs.
const SWEEP: chrono::Duration = chrono::Duration::days(4);
const SWEEP_EVERY: i64 = 86_400;
/// Records written per call (the ingest path takes at most 500).
const BATCH: usize = 100;

const CONFIG: &str = "sources.json";
const STATE: &str = "sources-state.json";

#[derive(Serialize, Deserialize, Default)]
struct Config {
    #[serde(default)]
    sources: Vec<Source>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Source {
    Github {
        repo: String,
        /// RFC 3339: nothing last changed before it is read.
        since: String,
    },
}

impl Source {
    fn key(&self) -> String {
        match self {
            Source::Github { repo, .. } => format!("github:{repo}"),
        }
    }
}

#[derive(Serialize, Deserialize, Default, Clone)]
struct Progress {
    /// The newest change read (GitHub's `updated_at`): the next round reads from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cursor: Option<String>,
    /// When it was last read, in seconds since the epoch.
    #[serde(default)]
    read_at: i64,
    /// When a round last started [`SWEEP`] back, in seconds since the epoch.
    #[serde(default)]
    swept_at: i64,
    /// The last round was cut short: the next starts at the cursor itself, not [`OVERLAP`] before it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    partial: bool,
    /// Records sent to memory (one already held as sent is taken without a write).
    #[serde(default)]
    records: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn read_json<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> Result<T> {
    match std::fs::read_to_string(path) {
        Ok(s) => {
            serde_json::from_str(&s).with_context(|| format!("{} isn't valid", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Written whole and renamed into place, so the server never reads half a file.
fn write_json(path: &Path, v: &impl Serialize) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(v)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn check_repo(repo: &str) -> Result<()> {
    let ok = |p: &str| {
        !p.is_empty()
            && p.len() <= 100
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    match repo.split_once('/') {
        Some((owner, name)) if ok(owner) && ok(name) => Ok(()),
        _ => bail!("{repo:?} isn't OWNER/REPO"),
    }
}

/// `sources add github OWNER/REPO [--since DATE]`: kept in `dir`; a running server reads it within a minute.
pub fn add_github(dir: &Path, repo: &str, since: Option<&str>) -> Result<Source> {
    check_repo(repo)?;
    let since = match since {
        Some(d) => parse_since(d)?,
        None => chrono::Utc::now() - chrono::Duration::days(BACKFILL_DAYS),
    }
    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    std::fs::create_dir_all(dir)?;
    let path = dir.join(CONFIG);
    let mut config: Config = read_json(&path)?;
    let source = Source::Github {
        repo: repo.to_string(),
        since,
    };
    if config.sources.iter().any(|s| s.key() == source.key()) {
        bail!(
            "{} is already a source (`sources remove github {repo}` first)",
            source.key()
        );
    }
    config.sources.push(source.clone());
    write_json(&path, &config)?;
    Ok(source)
}

fn parse_since(d: &str) -> Result<chrono::DateTime<chrono::Utc>> {
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(d) {
        return Ok(t.with_timezone(&chrono::Utc));
    }
    let day = chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d")
        .with_context(|| format!("--since {d:?} isn't a date (YYYY-MM-DD) or an RFC 3339 time"))?;
    Ok(day.and_hms_opt(0, 0, 0).unwrap().and_utc())
}

/// `sources remove github OWNER/REPO`: no longer read. What it wrote stays in memory.
pub fn remove(dir: &Path, kind: &str, target: &str) -> Result<bool> {
    let path = dir.join(CONFIG);
    let mut config: Config = read_json(&path)?;
    let key = format!("{kind}:{target}");
    let before = config.sources.len();
    config.sources.retain(|s| s.key() != key);
    if config.sources.len() == before {
        return Ok(false);
    }
    write_json(&path, &config)?;
    let state_path = dir.join(STATE);
    let mut state: BTreeMap<String, Progress> = read_json(&state_path)?;
    if state.remove(&key).is_some() {
        write_json(&state_path, &state)?;
    }
    Ok(true)
}

/// `sources list`: each source, how many records it has sent, when it was last read and what went wrong then.
pub fn list(dir: &Path) -> Result<Vec<Value>> {
    let config: Config = read_json(&dir.join(CONFIG))?;
    let state: BTreeMap<String, Progress> = read_json(&dir.join(STATE))?;
    Ok(config
        .sources
        .iter()
        .map(|s| {
            let p = state.get(&s.key()).cloned().unwrap_or_default();
            let mut v = serde_json::to_value(s).unwrap_or_default();
            v["records"] = json!(p.records);
            v["cursor"] = json!(p.cursor);
            v["read_at"] = match p.read_at {
                0 => Value::Null,
                t => json!(chrono::DateTime::from_timestamp(t, 0).map(|t| t.to_rfc3339())),
            };
            if let Some(e) = p.error {
                v["error"] = json!(e);
            }
            v
        })
        .collect())
}

/// Where `gh` is looked for when it isn't on `PATH`: the background service starts with the system's bare `PATH`.
const GH_PLACES: &[&str] = &["/opt/homebrew/bin/gh", "/usr/local/bin/gh", "/usr/bin/gh"];

/// The GitHub token this machine already holds, if any: the environment's, else the `gh` CLI's.
async fn github_token() -> Option<String> {
    for var in ["GITHUB_TOKEN", "GH_TOKEN"] {
        if let Ok(t) = std::env::var(var)
            && !t.trim().is_empty()
        {
            return Some(t.trim().to_string());
        }
    }
    for gh in std::iter::once("gh").chain(GH_PLACES.iter().copied()) {
        let Ok(Ok(out)) = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::process::Command::new(gh)
                .args(["auth", "token"])
                .stdin(std::process::Stdio::null())
                .output(),
        )
        .await
        else {
            continue;
        };
        let t = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if out.status.success() && !t.is_empty() {
            return Some(t);
        }
    }
    None
}

#[derive(Deserialize)]
struct Issue {
    number: u64,
    title: String,
    body: Option<String>,
    html_url: String,
    state: String,
    updated_at: String,
    user: Option<Login>,
    pull_request: Option<Value>,
}

#[derive(Deserialize)]
struct Login {
    login: String,
}

fn http() -> &'static reqwest::Client {
    static HTTP: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .user_agent(concat!("ampup-memory/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(60))
            .build()
            .expect("an HTTP client")
    });
    &HTTP
}

/// One page of a repository's issues and pull requests changed since `since`, oldest first.
async fn issues_since(
    repo: &str,
    token: Option<&str>,
    since: &str,
    page: u32,
) -> Result<Vec<Issue>> {
    let base = std::env::var("AMPUP_MEMORY_GITHUB_API")
        .unwrap_or_else(|_| "https://api.github.com".into());
    let mut req = http()
        .get(format!(
            "{}/repos/{repo}/issues",
            base.trim_end_matches('/')
        ))
        .query(&[
            ("state", "all"),
            ("sort", "updated"),
            ("direction", "asc"),
            ("per_page", "100"),
            ("since", since),
            ("page", &page.to_string()),
        ])
        .header("accept", "application/vnd.github+json")
        .header("x-github-api-version", "2022-11-28");
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let res = req.send().await.with_context(|| format!("github {repo}"))?;
    let status = res.status();
    if status.is_success() {
        return Ok(res.json().await?);
    }
    let remaining = res
        .headers()
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let text = res.text().await.unwrap_or_default();
    match status.as_u16() {
        401 => {
            bail!("github {repo}: the token was refused (401); sign in again with `gh auth login`")
        }
        403 | 429 if remaining.as_deref() == Some("0") => bail!(
            "github {repo}: rate limited{}; read again next round",
            if token.is_none() {
                " (no token: set GITHUB_TOKEN or sign in with `gh auth login`)"
            } else {
                ""
            }
        ),
        404 => bail!(
            "github {repo}: not found{}",
            if token.is_none() {
                " (no token found: a private repository needs GITHUB_TOKEN, GH_TOKEN or `gh auth login`)"
            } else {
                " or not readable with this token"
            }
        ),
        _ => bail!(
            "github {repo}: {status} {}",
            text.chars().take(300).collect::<String>()
        ),
    }
}

fn micros(rfc3339: &str) -> Result<i64> {
    Ok(chrono::DateTime::parse_from_rfc3339(rfc3339)?.timestamp_micros())
}

/// An issue, or a pull request, as of its last update: the hosted GitHub connector's format.
fn issue_episode(repo: &str, i: &Issue, acl: &[String]) -> Result<Value> {
    let kind = if i.pull_request.is_some() {
        "pr"
    } else {
        "issue"
    };
    let n = i.number;
    let body = [
        format!("# {} ({kind} {repo}#{n}, {})", i.title, i.state),
        format!(
            "By {} · {}",
            i.user.as_ref().map_or("unknown", |u| u.login.as_str()),
            i.html_url
        ),
        i.body.clone().unwrap_or_default(),
    ]
    .join("\n\n");
    Ok(json!({
        "source": format!("github:{repo}#{n}"),
        "occurred_at": micros(&i.updated_at)?,
        "acl": acl,
        "about": [format!("repo:{repo}"), format!("{kind}:{repo}#{n}")],
        "index_text": true,
        "body": body,
    }))
}

/// Read one GitHub source from its cursor, writing as it goes; the cursor moves only past what was written.
async fn read_github<W>(
    repo: &str,
    since: &str,
    p: &mut Progress,
    acl: &[String],
    write: &W,
) -> Result<()>
where
    W: Fn(Value) -> BoxFuture<'static, Result<usize>>,
{
    let token = github_token().await;
    let now = chrono::Utc::now().timestamp();
    // Picking up after a round cut short starts at the cursor itself: more records than a round reads can share
    // the overlap, and starting before it again would read the same pages forever.
    let sweep = p.cursor.is_some() && !p.partial && now - p.swept_at >= SWEEP_EVERY;
    let back = if p.partial {
        chrono::Duration::zero()
    } else if sweep {
        SWEEP
    } else {
        OVERLAP
    };
    // Counted when it starts: one cut short isn't run again every round.
    if sweep {
        p.swept_at = now;
    }
    let from = match &p.cursor {
        Some(c) => (chrono::DateTime::parse_from_rfc3339(c)? - back)
            .to_utc()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        None => since.to_string(),
    };
    // The newest change read this round, and the earliest on the last page written: a round cut short keeps the
    // latter, as a record listed early may carry a later time than pages not read yet.
    let mut newest = p.cursor.clone();
    let mut last_page_earliest: Option<String> = None;
    let mut done = false;
    let mut failed = None;
    for page in 1..=MAX_PAGES {
        let issues = match issues_since(repo, token.as_deref(), &from, page).await {
            Ok(i) => i,
            Err(e) => {
                failed = Some(e);
                break;
            }
        };
        let mut episodes = Vec::with_capacity(issues.len());
        for i in &issues {
            episodes.push(issue_episode(repo, i, acl)?);
        }
        for chunk in episodes.chunks(BATCH) {
            match write(json!({ "episodes": chunk })).await {
                Ok(n) => p.records += n as u64,
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        if failed.is_some() {
            break;
        }
        for i in &issues {
            if newest.as_deref().is_none_or(|c| i.updated_at.as_str() > c) {
                newest = Some(i.updated_at.clone());
            }
        }
        last_page_earliest = issues.iter().map(|i| i.updated_at.clone()).min();
        if issues.len() < 100 {
            done = true;
            break;
        }
    }
    if done {
        p.cursor = newest;
        p.partial = false;
    } else if let Some(earliest) = last_page_earliest {
        // Cut short: on from the earliest change on the last page, or, where that wouldn't move (more records in
        // one second than a round reads), from the newest read.
        p.cursor = match p.cursor.as_deref().is_none_or(|c| earliest.as_str() > c) {
            true => Some(earliest),
            false => newest,
        };
        p.partial = true;
    }
    match failed {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// The loop `serve --local` runs: every minute, each source due is read and written through `write` (the server's
/// ingest), as `acl`'s readers.
pub async fn run<W>(dir: PathBuf, acl: Vec<String>, write: W)
where
    W: Fn(Value) -> BoxFuture<'static, Result<usize>>,
{
    loop {
        if let Err(e) = round(&dir, &acl, &write).await {
            eprintln!("sources: {e:#}");
        }
        tokio::time::sleep(TICK).await;
    }
}

async fn round<W>(dir: &Path, acl: &[String], write: &W) -> Result<()>
where
    W: Fn(Value) -> BoxFuture<'static, Result<usize>>,
{
    let config: Config = read_json(&dir.join(CONFIG))?;
    if config.sources.is_empty() {
        return Ok(());
    }
    let state_path = dir.join(STATE);
    let now = chrono::Utc::now().timestamp();
    for source in &config.sources {
        let key = source.key();
        let state: BTreeMap<String, Progress> = read_json(&state_path)?;
        let mut p = state.get(&key).cloned().unwrap_or_default();
        if now - p.read_at < EVERY.as_secs() as i64 {
            continue;
        }
        let before = p.records;
        let read = match source {
            Source::Github { repo, since } => read_github(repo, since, &mut p, acl, write).await,
        };
        p.read_at = now;
        p.error = read.as_ref().err().map(|e| format!("{e:#}"));
        match &read {
            Ok(()) => eprintln!("sources: {key}: {} records read", p.records - before),
            Err(e) => eprintln!("sources: {e:#}"),
        }
        // Re-read: `sources remove` may have dropped it meanwhile.
        let mut state: BTreeMap<String, Progress> = read_json(&state_path)?;
        let still: Config = read_json(&dir.join(CONFIG))?;
        if still.sources.iter().any(|s| s.key() == key) {
            state.insert(key, p);
            write_json(&state_path, &state)?;
        }
    }
    Ok(())
}
