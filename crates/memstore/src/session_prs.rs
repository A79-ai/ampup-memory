//! The pull requests a session opened or pushed to, and what later came of them: an outcome no model reads in.
//!
//! **Linking.** As a session ends, its transcript is read for the PRs it opened or pushed to ([`links_in`]): a
//! `gh pr create` (or a `create_pull_request` tool) whose result names the PR's URL (with the branch it names, so a
//! push to that branch is the same PR), and a `git push` whose result names the repository and the branch (a PR on
//! that branch is matched to it later), but a push to `main` or `master`, which no PR is. A harness whose transcript
//! carries no tool calls (Codex's) gives what the agent said: a PR's URL in a line saying it opened one. The links
//! are kept on the session (`prs`), which Studio shows.
//!
//! **Grading.** What became of a PR reaches its sessions as events (`POST /sessions/prs`, [`crate::sessions::pr_event`]),
//! sent for the person whose sessions they are (a recorder key names them in `x-memstore-as`, as a CI job does
//! at a merge), or by the org's connector (its own ingest key, as the GitHub App's webhook sends a PR closed) for
//! every session of the org's memory that links it, whoever's: `merged`, `closed` (unmerged), `reverted`, and `regression` (a later PR said "Regression from #N"
//! of it). What the transcript the session ended with shows is an event too, for the person's sessions that opened
//! or pushed to that PR, so a repository with no CI job that reports merges still teaches: a merge the agent ran
//! (`gh pr merge`, its result saying it merged: [`merges_in`]), a state a `gh pr view` showed (`merged` or `closed`:
//! [`states_in`]; gh prints nothing when it merges for a tool, so a view after it is what shows the merge), and a
//! branch the agent merged into the default branch with git and pushed ([`landed_in`]). [`outcome`] turns them into the session's reward, the surest kind ([`crate::advice`]'s outcome): a PR
//! reverted, or one a later PR fixed a regression of, is a failure; one merged is a success, a firm one once it
//! has stood [`STANDING_DAYS`] days with neither; one closed unmerged says nothing either way.

use serde::{Deserialize, Serialize};

/// Days a merged PR stands with no revert or regression before its sessions count as firmly right.
pub const STANDING_DAYS: i64 = 14;

/// The most PRs one session keeps.
const MAX_PRS: usize = 20;
/// The most events one PR keeps.
const MAX_EVENTS: usize = 20;

/// A PR a session opened or pushed to.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Pr {
    /// `owner/repo`; a GitLab merge request's project, `group/…/project`, its number the merge request's `!iid`.
    pub repo: String,
    /// The GitLab instance a merge request is on (`gitlab.com`, a self-managed one's host), for a link to it; none for
    /// a GitHub PR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Its number, once known: from its URL, or from an event matched by its branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<u64>,
    /// The branch pushed to, for a push that named no PR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// `created` (a tool opened it), `pushed` (a push to its branch) or `said` (the agent said it opened it).
    pub how: String,
    /// What later came of it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<Event>,
}

/// What came of a PR.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// `merged`, `closed`, `reverted` or `regression`.
    pub kind: String,
    /// When (µs).
    pub at: i64,
    /// The PR that reverted it, or that fixed a regression it caused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<u64>,
    /// On `merged`, as the GitHub App's webhook read the PR: the reviews by people that asked for changes before it
    /// merged (each a round the author had to answer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_rounds: Option<u32>,
    /// On `merged`: whether CI passed on the PR's first pushed commit, as its check runs there ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_first_push: Option<bool>,
}

/// The event kinds [`crate::sessions::pr_event`] takes.
pub const KINDS: [&str; 4] = ["merged", "closed", "reverted", "regression"];

impl Pr {
    /// `owner/repo#number`, or its branch while its number isn't known.
    pub(crate) fn named(&self) -> String {
        match self.number {
            Some(n) => format!("{}#{n}", self.repo),
            None => format!(
                "{} (branch {})",
                self.repo,
                self.branch.as_deref().unwrap_or("?")
            ),
        }
    }

    /// Whether an event about `repo`'s PR `number` on `branch` is about this one.
    pub fn is(&self, repo: &str, number: u64, branch: Option<&str>) -> bool {
        self.repo.eq_ignore_ascii_case(repo)
            && (self.number == Some(number)
                || (self.number.is_none() && branch.is_some() && self.branch.as_deref() == branch))
    }
}

/// The PRs transcript `t` shows a session opened or pushed to, as the plugin's trace writes tool calls
/// (`  tool <name> <arguments>`, its result on the next line after `    -> `), each once.
pub fn links_in(t: &str) -> Vec<Pr> {
    let lines: Vec<&str> = t.lines().collect();
    let mut out: Vec<Pr> = vec![];
    let mut calls = 0;
    for (i, line) in lines.iter().enumerate() {
        let Some(call) = line.trim_start().strip_prefix("tool ") else {
            continue;
        };
        calls += 1;
        let result = lines
            .get(i + 1)
            .and_then(|l| l.trim_start().strip_prefix("-> "))
            .unwrap_or_default();
        let creates = call.contains("gh pr create") || call.contains("create_pull_request");
        // GitLab's: `glab mr create`, or a GitLab MCP server's `create_merge_request`.
        let creates_mr = call.contains("glab mr create") || call.contains("create_merge_request");
        if creates {
            // The branch it opened the PR from, when the call names it, so a push to that branch is the same PR.
            let head = created_branch(call);
            for (repo, n) in pr_urls(result) {
                add(&mut out, repo, None, Some(n), head.clone(), "created");
            }
        } else if creates_mr {
            let head = created_mr_branch(call);
            for (host, repo, n) in mr_urls(result) {
                add(&mut out, repo, Some(host), Some(n), head.clone(), "created");
            }
        } else if call.contains("git push")
            && let Some((repo, host)) = pushed_repo(result)
                .map(|r| (r, None))
                .or_else(|| pushed_project(result).map(|(h, r)| (r, Some(h))))
            && let Some(branch) = pushed_branch(call, result)
            // A push to the default branch is no PR's: nothing that becomes of a PR would ever reach it.
            && !DEFAULT_BRANCHES.contains(&branch.as_str())
        {
            add(&mut out, repo, host, None, Some(branch), "pushed");
        }
    }
    // A transcript with no tool calls (another harness's): the PRs the agent said it opened.
    if calls == 0 {
        for line in &lines {
            let l = line.to_ascii_lowercase();
            let said = ["opened", "created", "raised", "filed", "pr is up", "pr up"]
                .iter()
                .any(|w| l.contains(w));
            if said && !l.trim_start().starts_with("user:") {
                for (repo, n) in pr_urls(line) {
                    add(&mut out, repo, None, Some(n), None, "said");
                }
                for (host, repo, n) in mr_urls(line) {
                    add(&mut out, repo, Some(host), Some(n), None, "said");
                }
            }
        }
    }
    out
}

/// The PRs transcript `t` shows the agent merging, as `(repo, number)`, each once: a `gh pr merge` whose result
/// says it merged (gh's "Merged pull request", or a `gh pr view` after it answering `MERGED`), not one it only
/// queued (`--auto`). The repository is the one the call names (`--repo`, `-R`, a PR's URL) or its result does;
/// `None` when neither does (the PR of the directory the agent was in), for the caller to match by number.
pub fn merges_in(t: &str) -> Vec<(Option<String>, u64)> {
    let lines: Vec<&str> = t.lines().collect();
    let mut out: Vec<(Option<String>, u64)> = vec![];
    for (i, line) in lines.iter().enumerate() {
        let Some(call) = line.trim_start().strip_prefix("tool ") else {
            continue;
        };
        let Some(after) = call.split("gh pr merge").nth(1) else {
            continue;
        };
        let result = lines
            .get(i + 1)
            .and_then(|l| l.trim_start().strip_prefix("-> "))
            .unwrap_or_default();
        let lower = result.to_ascii_lowercase();
        let merged = (lower.contains("merged pull request") && !lower.contains("will be"))
            || result.split_whitespace().any(|w| w == "MERGED");
        if !merged {
            continue;
        }
        let args: Vec<&str> = after
            .split(['&', ';', '|', '"', '\\'])
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .collect();
        let named = args
            .iter()
            .position(|a| *a == "--repo" || *a == "-R")
            .and_then(|p| args.get(p + 1))
            .map(|r| r.trim_matches(|c| c == '\'' || c == '"').to_string())
            .filter(|r| r.split('/').count() == 2 && r.split('/').all(name_ok));
        let url = pr_urls(after).into_iter().chain(pr_urls(result)).next();
        let number = args
            .iter()
            .find_map(|a| a.parse::<u64>().ok())
            .or(url.as_ref().map(|u| u.1))
            .or_else(|| said_number(result));
        let Some(number) = number else {
            continue;
        };
        let repo = named.or(url.map(|u| u.0)).or_else(|| said_repo(result));
        if !out.iter().any(|(r, n)| *n == number && *r == repo) {
            out.push((repo, number));
        }
    }
    out
}

/// The default branches: a push to one is no PR's, and a branch merged into one and pushed has landed.
const DEFAULT_BRANCHES: [&str; 2] = ["main", "master"];

/// What the agent's `gh pr view` calls in transcript `t` show became of PRs, as `(repo, number, kind)`, `kind`
/// `merged` or `closed` ([`KINDS`]), each PR once. gh prints nothing when it merges for a tool (its output isn't a
/// terminal), so a merge run by the agent shows only in a view after it: `gh pr view 12 --json state --jq .state`
/// answering `MERGED`, or `{"state":"MERGED"}`. Read only where the state can only be that PR's: each view in the
/// call names the one PR (its number or URL, never `$n`), asks for its `state` in JSON and for nothing that could
/// carry free text (its body, title, comments); no other command in it prints a PR's or an issue's state (`gh pr
/// list`, `gh issue`, `graphql`) or names a state itself (`echo MERGED`, `select(.state=="MERGED")`); and its result
/// shows as many states as views asked for one (a state more came from a command past where the trace cut). The last
/// state a PR's views showed decides (a PR closed, reopened and still open was not closed), and once merged it
/// stays merged. The repository is the one a view names (`--repo`, `-R`, a PR's URL); `None` when none does, for
/// the caller to match against the session's own PRs.
pub fn states_in(t: &str) -> Vec<(Option<String>, u64, &'static str)> {
    let lines: Vec<&str> = t.lines().collect();
    // Each PR's state as last shown, and whether it was ever shown merged.
    let mut seen: Vec<(Option<String>, u64, &'static str, bool)> = vec![];
    for (i, line) in lines.iter().enumerate() {
        let Some(call) = line.trim_start().strip_prefix("tool ") else {
            continue;
        };
        let cmd = command_of(call);
        if !cmd.contains("gh pr view")
            || [
                "gh pr list",
                "gh pr status",
                "gh pr diff",
                "gh issue",
                "gh search",
                "graphql",
                "MERGED",
                "CLOSED",
                "OPEN",
            ]
            .iter()
            .any(|w| cmd.contains(w))
        {
            continue;
        }
        let Some((repo, number, asks)) = viewed(&cmd) else {
            continue;
        };
        let result = lines
            .get(i + 1)
            .and_then(|l| l.trim_start().strip_prefix("-> "))
            .unwrap_or_default();
        // As many states as views that asked for one: a state more is another command's (a view or an echo past
        // where the trace cut the command), which leaves whose it is unknown.
        let (shown, Some(state)) = last_state(result) else {
            continue;
        };
        if shown != asks {
            continue;
        }
        match seen.iter_mut().find(|(r, n, ..)| {
            *n == number
                && (r.is_none()
                    || repo.is_none()
                    || r.as_deref().map(str::to_ascii_lowercase)
                        == repo.as_deref().map(str::to_ascii_lowercase))
        }) {
            Some(s) => {
                if s.0.is_none() {
                    s.0 = repo;
                }
                s.2 = state;
                s.3 |= state == "merged";
            }
            None => seen.push((repo, number, state, state == "merged")),
        }
    }
    seen.into_iter()
        .filter_map(|(repo, n, last, merged)| match (merged, last) {
            (true, _) => Some((repo, n, "merged")),
            (false, "closed") => Some((repo, n, "closed")),
            _ => None,
        })
        .collect()
}

/// The one PR every `gh pr view` in command `cmd` is of, as `(repo, number, views)`, `views` how many ask for its
/// state, when at least one does: none when a view names no PR it can read (the current branch's, `$n`, a branch),
/// names another, or asks for something with free text in it.
fn viewed(cmd: &str) -> Option<(Option<String>, u64, usize)> {
    let mut pr: Option<(Option<String>, u64)> = None;
    let mut asks = 0;
    let views: Vec<&str> = cmd
        .split("gh pr view")
        .skip(1)
        .map(|after| {
            after
                .split(['&', ';', '|', '"', '\\', ')', '`'])
                .next()
                .unwrap_or_default()
                .trim()
        })
        .collect();
    for view in &views {
        // One cut short where the trace cut the command (`gh pr view 12 --js…`): the same as a whole one after it
        // (the hook adds a cut step again, whole) when what it shows names the same PR, or else unreadable.
        if let Some((shown, _)) = view.split_once('…') {
            let shown = shown.trim_start();
            let named = shown.contains(char::is_whitespace);
            match named
                && views
                    .iter()
                    .any(|v| !v.contains('…') && v.starts_with(shown))
            {
                true => continue,
                false => return None,
            }
        }
        let args: Vec<&str> = view.split_whitespace().collect();
        let (mut repo, mut number, mut fields) = (None::<String>, None::<u64>, None::<String>);
        let mut i = 0;
        while i < args.len() {
            let a = args[i].trim_matches('\'');
            let (flag, inline) = match a.split_once('=') {
                Some((f, v)) if f.starts_with('-') => (f, Some(v)),
                _ => (a, None),
            };
            let takes =
                ["-R", "--repo", "--json", "-q", "--jq", "-t", "--template"].contains(&flag);
            let value = match (takes, inline) {
                (false, _) => None,
                (true, Some(v)) => Some(v.to_string()),
                (true, None) => {
                    i += 1;
                    Some(args.get(i)?.trim_matches('\'').to_string())
                }
            };
            match flag {
                "-R" | "--repo" => {
                    let r = value?;
                    if !(r.split('/').count() == 2 && r.split('/').all(name_ok)) {
                        return None;
                    }
                    repo = Some(r);
                }
                "--json" => fields = value,
                // Its comments are free text.
                "-c" | "--comments" => return None,
                f if f.starts_with('-') => {}
                // The PR it views: its number or URL, read only when it is the first argument that isn't a flag.
                _ if number.is_none() => {
                    let (r, n) = match pr_urls(a).into_iter().next() {
                        Some((r, n)) => (Some(r), n),
                        None => (None, a.trim_start_matches('#').parse().ok()?),
                    };
                    number = Some(n);
                    if r.is_some() {
                        repo = r;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        let number = number?;
        let fields = fields?;
        let fields: Vec<&str> = fields.split(',').map(str::trim).collect();
        const FREE_TEXT: [&str; 9] = [
            "body",
            "title",
            "comments",
            "reviews",
            "latestReviews",
            "commits",
            "labels",
            "milestone",
            "files",
        ];
        if fields.iter().any(|f| FREE_TEXT.contains(f)) {
            return None;
        }
        asks += usize::from(fields.contains(&"state"));
        match &mut pr {
            None => pr = Some((repo, number)),
            Some((r, n)) => {
                if *n != number
                    || matches!((&*r, &repo), (Some(a), Some(b)) if !a.eq_ignore_ascii_case(b))
                {
                    return None;
                }
                if r.is_none() {
                    *r = repo;
                }
            }
        }
    }
    let (repo, number) = pr?;
    (asks > 0).then_some((repo, number, asks))
}

/// How many PR states a view's output shows, and the last: gh's `MERGED`, `CLOSED` or `OPEN` as a word of its own,
/// or as the value of a JSON `"state"`.
fn last_state(result: &str) -> (usize, Option<&'static str>) {
    let words: Vec<&str> = result.split_whitespace().collect();
    let mut last = None;
    let mut shown = 0;
    let state = |s: &str| match s {
        "MERGED" => Some("merged"),
        "CLOSED" => Some("closed"),
        "OPEN" => Some("open"),
        _ => None,
    };
    for (i, w) in words.iter().enumerate() {
        if let Some(s) = state(w) {
            last = Some(s);
            shown += 1;
            continue;
        }
        for (at, m) in w.match_indices("\"state\":") {
            let v = &w[at + m.len()..];
            // Pretty JSON puts the value in the next word.
            let v = match v.is_empty() {
                true => words.get(i + 1).copied().unwrap_or_default(),
                false => v,
            };
            let v: String = v
                .trim_start_matches('"')
                .chars()
                .take_while(char::is_ascii_uppercase)
                .collect();
            if let Some(s) = state(&v) {
                last = Some(s);
                shown += 1;
            }
        }
    }
    (shown, last)
}

/// The branches transcript `t` shows the agent merging into a default branch itself, with git, as `(repo, branch)`,
/// each once: one call that runs `git merge <branch>` and then a `git push` whose result shows the default branch
/// updated (`… HEAD -> main`, the repository in its `To …` line), with no sign of a failure (a conflict, a
/// rejected push). Only a merge of one branch named plainly counts (not `$b`, not a default branch).
pub fn landed_in(t: &str) -> Vec<(String, String)> {
    let lines: Vec<&str> = t.lines().collect();
    let mut out: Vec<(String, String)> = vec![];
    for (i, line) in lines.iter().enumerate() {
        let Some(call) = line.trim_start().strip_prefix("tool ") else {
            continue;
        };
        let cmd = command_of(call);
        let (Some(merge_at), Some(push_at)) = (cmd.find("git merge "), cmd.rfind("git push"))
        else {
            continue;
        };
        if push_at < merge_at {
            continue;
        }
        let result = lines
            .get(i + 1)
            .and_then(|l| l.trim_start().strip_prefix("-> "))
            .unwrap_or_default();
        let lower = result.to_ascii_lowercase();
        if [
            "error", "fatal", "rejected", "conflict", "failed", "abort", "unmerged",
        ]
        .iter()
        .any(|w| lower.contains(w))
        {
            continue;
        }
        let words: Vec<&str> = result.split_whitespace().collect();
        let to_default = words.windows(2).any(|w| {
            w[0] == "->" && DEFAULT_BRANCHES.contains(&w[1].trim_start_matches("refs/heads/"))
        });
        if !to_default
            || !pushed_branch(&cmd[push_at..], result)
                .is_some_and(|b| DEFAULT_BRANCHES.contains(&b.as_str()))
        {
            continue;
        }
        let Some(repo) = pushed_repo(result) else {
            continue;
        };
        // The branches its merges named, before the push.
        let mut branches: Vec<String> = vec![];
        for after in cmd[..push_at].split("git merge ").skip(1) {
            let args: Vec<&str> = after
                .split(['&', ';', '|', '"', '\\', ')', '`'])
                .next()
                .unwrap_or_default()
                .split_whitespace()
                .collect();
            let mut i = 0;
            while i < args.len() {
                let a = args[i];
                if ["-m", "-F", "-s", "-X", "--message", "--file", "--strategy"].contains(&a) {
                    i += 2;
                    continue;
                }
                // Not a flag, nor a redirect (`2>&1`, cut at its `&`), nor cut short where the trace cut the command
                // (the hook adds that step again, whole).
                if !a.starts_with('-') && !a.contains(['<', '>', '…']) {
                    branches.push(a.trim_start_matches("origin/").to_string());
                }
                i += 1;
            }
        }
        branches.dedup();
        let [branch] = branches.as_slice() else {
            continue;
        };
        if branch.is_empty()
            || branch == "HEAD"
            || DEFAULT_BRANCHES.contains(&branch.as_str())
            || !branch.chars().all(branch_char)
        {
            continue;
        }
        if !out
            .iter()
            .any(|(r, b)| r.eq_ignore_ascii_case(&repo) && b == branch)
        {
            out.push((repo, branch.clone()));
        }
    }
    out
}

/// A call's command line without its `description`, whose words (`gh pr view 12`, "MERGED") the agent wrote, not ran.
fn command_of(call: &str) -> String {
    const MARK: &str = "\"description\":\"";
    let mut out = String::new();
    let mut rest = call;
    while let Some(at) = rest.find(MARK) {
        out.push_str(&rest[..at]);
        let after = &rest[at + MARK.len()..];
        // To the string's closing quote: the first not escaped.
        let mut end = after.len();
        let mut escaped = false;
        for (i, c) in after.char_indices() {
            match (escaped, c) {
                (true, _) => escaped = false,
                (false, '\\') => escaped = true,
                (false, '"') => {
                    end = i + 1;
                    break;
                }
                _ => {}
            }
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// The branch a `gh pr create` call opened its PR from: its `--head` (`-H`), or the branch a `git push` in the same
/// call pushed (`git push -u origin <branch> && gh pr create …`). Never a default branch.
fn created_branch(call: &str) -> Option<String> {
    let cmd = command_of(call);
    let create = cmd.split("gh pr create").nth(1).unwrap_or_default();
    let args: Vec<&str> = create
        .split(['&', ';', '|', '"', '\\'])
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .collect();
    let head = args
        .iter()
        .position(|a| *a == "--head" || *a == "-H")
        .and_then(|p| args.get(p + 1))
        .map(|b| b.trim_matches('\'').to_string())
        .or_else(|| {
            args.iter()
                .find_map(|a| a.strip_prefix("--head="))
                .map(|b| b.trim_matches('\'').to_string())
        })
        .or_else(|| {
            let push = cmd.find("git push")?;
            (push < cmd.find("gh pr create")?)
                .then(|| pushed_branch(&cmd[push..], ""))
                .flatten()
        })?;
    // `owner:branch` names a fork's.
    let head = head.rsplit(':').next().unwrap_or_default();
    (!head.is_empty()
        && head != "HEAD"
        && !DEFAULT_BRANCHES.contains(&head)
        && head.chars().all(branch_char))
    .then(|| head.to_string())
}

/// The number in gh's "Merged pull request owner/repo#12" or "#12".
fn said_number(result: &str) -> Option<u64> {
    let at = result.find('#')?;
    result[at + 1..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()
}

/// The repository in gh's "Merged pull request owner/repo#12".
fn said_repo(result: &str) -> Option<String> {
    let at = result.find('#')?;
    let word = result[..at].rsplit(' ').next()?;
    (word.split('/').count() == 2 && word.split('/').all(name_ok)).then(|| word.to_string())
}

fn add(
    out: &mut Vec<Pr>,
    repo: String,
    host: Option<String>,
    number: Option<u64>,
    branch: Option<String>,
    how: &str,
) {
    // The same PR seen again: a push to its branch, or its opening after a push to its branch (which takes its number).
    if let Some(p) = out
        .iter_mut()
        .find(|p| same(p, &repo, number, branch.as_deref()))
    {
        if p.number.is_none() {
            p.number = number;
        }
        if p.branch.is_none() {
            p.branch = branch;
        }
        if p.host.is_none() {
            p.host = host;
        }
        if how == "created" {
            p.how = how.into();
        }
        return;
    }
    if out.len() >= MAX_PRS {
        return;
    }
    out.push(Pr {
        repo,
        host,
        number,
        branch,
        how: how.into(),
        events: vec![],
    });
}

/// Whether `p` is `repo`'s PR `number` or the one on `branch`: by its number, or by its branch while one of the two
/// numbers isn't known (two PRs opened from one branch in turn stay two).
fn same(p: &Pr, repo: &str, number: Option<u64>, branch: Option<&str>) -> bool {
    p.repo.eq_ignore_ascii_case(repo)
        && ((number.is_some() && p.number == number)
            || (branch.is_some()
                && p.branch.as_deref() == branch
                && (p.number.is_none() || number.is_none())))
}

/// Each `github.com/<owner>/<repo>/pull/<n>` in `text`.
fn pr_urls(text: &str) -> Vec<(String, u64)> {
    let mut out = vec![];
    let mut rest = text;
    while let Some(at) = rest.find("github.com/") {
        rest = &rest[at + "github.com/".len()..];
        let parts: Vec<&str> = rest.splitn(4, '/').collect();
        if parts.len() >= 4 && parts[2] == "pull" {
            let digits: String = parts[3].chars().take_while(char::is_ascii_digit).collect();
            if let (Ok(n), true) = (
                digits.parse::<u64>(),
                name_ok(parts[0]) && name_ok(parts[1]),
            ) {
                out.push((format!("{}/{}", parts[0], parts[1]), n));
            }
        }
    }
    out
}

/// Each GitLab merge request's URL in `text`, `https://<host>/<group/…/project>/-/merge_requests/<iid>`, on any
/// instance (the `/-/merge_requests/` is GitLab's own), as (host, project, iid). Not `…/merge_requests/new`, the
/// link a push prints to open one.
fn mr_urls(text: &str) -> Vec<(String, String, u64)> {
    const MARK: &str = "/-/merge_requests/";
    let mut out = vec![];
    let mut from = 0;
    while let Some(at) = text[from..].find(MARK).map(|i| i + from) {
        from = at + MARK.len();
        let digits: String = text[from..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        let Ok(n) = digits.parse::<u64>() else {
            continue;
        };
        let Some(start) = text[..at].rfind("://").map(|i| i + 3) else {
            continue;
        };
        let Some((host, project)) = text[start..at].split_once('/') else {
            continue;
        };
        if host_ok(host) && project_ok(project) {
            out.push((host.to_ascii_lowercase(), project.to_string(), n));
        }
    }
    out
}

/// The GitLab project a push's result names, as (host, `group/…/project`): `To gitlab.com:<project>.git`, its https
/// form, or the link GitLab prints to open a merge request. Only a host whose name says GitLab (`gitlab.com`,
/// `gitlab.example.com`), unless its merge request link is printed.
fn pushed_project(result: &str) -> Option<(String, String)> {
    let mut rest = result;
    while let Some(at) = rest.find("To ") {
        rest = &rest[at + 3..];
        let url = rest.split_whitespace().next().unwrap_or_default();
        let url = url.split_once("://").map_or(url, |(_, u)| u);
        let url = url.rsplit_once('@').map_or(url, |(_, u)| u);
        let Some((host, path)) = url.split_once([':', '/']) else {
            continue;
        };
        // `host:22/…`: a port, not a path.
        let path = path
            .strip_prefix(|c: char| c.is_ascii_digit())
            .map_or(path, |p| {
                p.trim_start_matches(|c: char| c.is_ascii_digit())
                    .trim_start_matches('/')
            });
        let project = path.trim_end_matches('/').trim_end_matches(".git");
        if host.to_ascii_lowercase().contains("gitlab") && host_ok(host) && project_ok(project) {
            return Some((host.to_ascii_lowercase(), project.to_string()));
        }
    }
    let at = result.find("/-/merge_requests/new")?;
    let start = result[..at].rfind("://")? + 3;
    let (host, project) = result[start..at].split_once('/')?;
    (host_ok(host) && project_ok(project)).then(|| (host.to_ascii_lowercase(), project.to_string()))
}

fn host_ok(h: &str) -> bool {
    h.contains('.')
        && h.len() <= 253
        && h.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | ':'))
}

/// A GitLab project's path: a group, any subgroups and the project, each a name.
fn project_ok(p: &str) -> bool {
    let parts: Vec<&str> = p.split('/').collect();
    (2..=20).contains(&parts.len()) && parts.iter().all(|s| name_ok(s))
}

/// The branch a `glab mr create` opened its merge request from: its `--source-branch` (`-s`), or the branch a
/// `git push` before it in the same call pushed. Never a default branch.
fn created_mr_branch(call: &str) -> Option<String> {
    let cmd = command_of(call);
    let create = cmd.split("glab mr create").nth(1).unwrap_or_default();
    let args: Vec<&str> = create
        .split(['&', ';', '|', '"', '\\'])
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .collect();
    let head = args
        .iter()
        .position(|a| *a == "--source-branch" || *a == "-s")
        .and_then(|p| args.get(p + 1))
        .map(|b| b.trim_matches('\'').to_string())
        .or_else(|| {
            args.iter()
                .find_map(|a| a.strip_prefix("--source-branch="))
                .map(|b| b.trim_matches('\'').to_string())
        })
        .or_else(|| {
            let push = cmd.find("git push")?;
            (push < cmd.find("glab mr create")?)
                .then(|| pushed_branch(&cmd[push..], ""))
                .flatten()
        })?;
    (!head.is_empty()
        && head != "HEAD"
        && !DEFAULT_BRANCHES.contains(&head.as_str())
        && head.chars().all(branch_char))
    .then_some(head)
}

/// The repository a push's result names: `To github.com:<owner>/<repo>.git`, or its https form.
fn pushed_repo(result: &str) -> Option<String> {
    for marker in ["github.com:", "github.com/"] {
        let mut rest = result;
        while let Some(at) = rest.find(marker) {
            rest = &rest[at + marker.len()..];
            let mut parts = rest.splitn(3, '/');
            let (Some(owner), Some(repo)) = (parts.next(), parts.next()) else {
                continue;
            };
            let repo: String = repo
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                .collect();
            let repo = repo.trim_end_matches(".git").trim_end_matches('.');
            if name_ok(owner) && name_ok(repo) {
                return Some(format!("{owner}/{repo}"));
            }
        }
    }
    None
}

/// The branch a push went to: `<from> -> <to>` in its result, a `pull/new/<branch>` link, or the last argument of
/// the command (`git push -u origin <branch>`). Never `HEAD`.
fn pushed_branch(call: &str, result: &str) -> Option<String> {
    let ok = |b: &str| {
        let b = b.trim_matches(|c: char| c == '"' || c == '\'' || c == ',' || c == '}');
        (!b.is_empty() && b != "HEAD" && b.chars().all(branch_char)).then(|| b.to_string())
    };
    if let Some(at) = result.find("pull/new/") {
        let b: String = result[at + "pull/new/".len()..]
            .chars()
            .take_while(|c| branch_char(*c))
            .collect();
        if let Some(b) = ok(&b) {
            return Some(b);
        }
    }
    let words: Vec<&str> = result.split_whitespace().collect();
    if let Some(i) = words.iter().position(|w| *w == "->")
        && let Some(b) = words.get(i + 1).and_then(|w| ok(w))
    {
        return Some(b.trim_start_matches("refs/heads/").to_string());
    }
    let cmd = call.split("git push").nth(1)?;
    let cmd = cmd
        .split(['&', ';', '|', '"', '\\'])
        .next()
        .unwrap_or_default();
    let args: Vec<&str> = cmd
        .split_whitespace()
        .filter(|a| !a.starts_with('-'))
        .collect();
    // `git push origin <branch>` or `git push origin <local>:<remote>`; `git push` alone names none.
    let last = args.get(1)?;
    ok(last.rsplit(':').next().unwrap_or(last))
}

fn branch_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/')
}

fn name_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// `links` added to `into`, each once, with their events: a PR `into` holds by its branch takes the number one
/// names, and the events of both. PRs and their events only grow, so the PRs of every row a session was written as
/// are one list ([`crate::qa_log::list`]): a row another pod wrote from a read taken before an event landed loses
/// it from no one.
pub fn merge(into: &mut Vec<Pr>, links: Vec<Pr>) {
    for l in links {
        if let Some(have) = into
            .iter_mut()
            .find(|p| same(p, &l.repo, l.number, l.branch.as_deref()))
        {
            if have.number.is_none() {
                have.number = l.number;
            }
            if have.branch.is_none() {
                have.branch = l.branch;
            }
            if have.host.is_none() {
                have.host = l.host;
            }
            if have.how != "created" && l.how == "created" {
                have.how = l.how;
            }
            for e in l.events {
                note(have, e);
            }
            continue;
        }
        if into.len() < MAX_PRS {
            into.push(l);
        }
    }
    dedupe(into);
}

/// `prs` with each PR once: a push linked by its branch and an opening linked by its number are one PR once an
/// event names both, kept as the opening (with the branch) and holding the events of both.
pub fn dedupe(prs: &mut Vec<Pr>) {
    let mut out: Vec<Pr> = vec![];
    for p in prs.drain(..) {
        match out.iter_mut().find(|o| {
            o.repo.eq_ignore_ascii_case(&p.repo) && o.number.is_some() && o.number == p.number
        }) {
            Some(o) => {
                if o.branch.is_none() {
                    o.branch = p.branch;
                }
                if o.host.is_none() {
                    o.host = p.host;
                }
                if p.how == "created" {
                    o.how = p.how;
                }
                for e in p.events {
                    note(o, e);
                }
            }
            None => out.push(p),
        }
    }
    *prs = out;
}

/// Adds `e` to `pr`'s events, once; whether it was new. The same event again fills in what the first didn't say
/// (a merge git saw first, then the webhook's with its review rounds and CI).
pub fn note(pr: &mut Pr, e: Event) -> bool {
    if let Some(x) = pr
        .events
        .iter_mut()
        .find(|x| x.kind == e.kind && x.by == e.by)
    {
        let more = (x.review_rounds.is_none() && e.review_rounds.is_some())
            || (x.ci_first_push.is_none() && e.ci_first_push.is_some());
        x.review_rounds = x.review_rounds.or(e.review_rounds);
        x.ci_first_push = x.ci_first_push.or(e.ci_first_push);
        return more;
    }
    if pr.events.len() >= MAX_EVENTS {
        return false;
    }
    pr.events.push(e);
    true
}

/// The reward what came of a session's PRs gives it, and why, at `now` (µs); none while nothing decisive came of
/// them. Any PR reverted, or that a later PR fixed a regression of, makes it a failure. Else any merged makes it
/// a success: 1 once every merged one has stood [`STANDING_DAYS`] days, 0.5 before.
pub fn outcome(prs: &[Pr], now: i64) -> Option<(f64, String)> {
    for p in prs {
        for e in &p.events {
            let by = e.by.map(|n| format!(" (#{n})")).unwrap_or_default();
            match e.kind.as_str() {
                "reverted" => {
                    return Some((-1.0, format!("its PR {} was reverted{by}", p.named())));
                }
                "regression" => {
                    return Some((
                        -1.0,
                        format!(
                            "a later PR{by} fixed a regression its PR {} caused",
                            p.named()
                        ),
                    ));
                }
                _ => {}
            }
        }
    }
    let merged: Vec<(&Pr, i64)> = prs
        .iter()
        .filter_map(|p| {
            p.events
                .iter()
                .find(|e| e.kind == "merged")
                .map(|e| (p, e.at))
        })
        .collect();
    let (first, _) = merged.first()?;
    let standing = merged
        .iter()
        .all(|(_, at)| now - at >= STANDING_DAYS * 86_400_000_000);
    Some(match standing {
        true => (
            1.0,
            format!(
                "its PR {} merged and stood {STANDING_DAYS} days with no revert or regression",
                first.named()
            ),
        ),
        false => (
            0.5,
            format!(
                "its PR {} merged; no revert or regression reported yet",
                first.named()
            ),
        ),
    })
}
