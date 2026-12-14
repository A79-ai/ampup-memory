//! **A repository's skills.** Each `SKILL.md` a GitHub repository holds on its default branch (Claude Code's
//! `.claude/skills/<name>/SKILL.md`, a plugin's `skills/<name>/SKILL.md`, wherever it is), as it is there: a version
//! of the document `repo-skills/OWNER/REPO/<path>` ([`crate::skill_review`]), source `github:OWNER/REPO#skill/<path>` (under the repository's own prefix, which a forget retracts),
//! about `repo:OWNER/REPO`. Read with the token this machine already holds, as [`super::github`] reads.
//!
//! **What's read.** The default branch's tree, each round: a file whose blob changed since it was last written is
//! written again (its next version), one unchanged is not. At most [`MAX_SKILLS`] files of at most [`MAX_BYTES`].
//!
//! **An archived repository** is not read: its state is written instead (`repo-state/OWNER/REPO`, source
//! `github:OWNER/REPO#state`), once each time it changes, and its skills are no longer listed.

use anyhow::{Context, Result, bail};
use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};

use super::github::github_token;
use super::{Progress, Source, Version, http};

/// Most `SKILL.md` files read from one repository.
const MAX_SKILLS: usize = 200;
/// Largest `SKILL.md` read.
const MAX_BYTES: usize = 256 * 1024;

/// `sources add skills OWNER/REPO`.
pub fn source(repo: &str) -> Result<Source> {
    super::github::check_repo(repo)?;
    Ok(Source::Skills {
        repo: repo.to_string(),
    })
}

fn api() -> String {
    std::env::var("AMPUP_MEMORY_GITHUB_API")
        .unwrap_or_else(|_| "https://api.github.com".into())
        .trim_end_matches('/')
        .to_string()
}

async fn get(url: &str, token: Option<&str>, accept: &str) -> Result<reqwest::Response> {
    let mut req = http()
        .get(url)
        .header("accept", accept)
        .header("x-github-api-version", "2022-11-28");
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let res = req.send().await.with_context(|| format!("github {url}"))?;
    match res.status().as_u16() {
        200..=299 => Ok(res),
        401 => bail!("github: the token was refused (401); sign in again with `gh auth login`"),
        404 => bail!("github {url}: not found or not readable with this token"),
        s => bail!(
            "github {url}: {s} {}",
            res.text()
                .await
                .unwrap_or_default()
                .chars()
                .take(300)
                .collect::<String>()
        ),
    }
}

#[derive(Deserialize)]
struct Repo {
    default_branch: String,
    #[serde(default)]
    archived: bool,
}

/// Where [`read`] keeps, among the source's versions, the repository's state as last written (`archived` or
/// `active`): a state is written only when it changes. No path of a `SKILL.md` is this.
const STATE: &str = "#archived";

#[derive(Deserialize)]
struct Tree {
    tree: Vec<Entry>,
    #[serde(default)]
    truncated: bool,
}

#[derive(Deserialize)]
struct Entry {
    path: String,
    #[serde(rename = "type")]
    kind: String,
    sha: String,
    #[serde(default)]
    size: Option<usize>,
}

/// Whether `path` is a skill's file.
fn is_skill(path: &str) -> bool {
    path == "SKILL.md" || path.ends_with("/SKILL.md")
}

/// Read the repository's skills, writing each one changed since it was last written.
pub(super) async fn read<W>(repo: &str, p: &mut Progress, acl: &[String], write: &W) -> Result<()>
where
    W: Fn(Value) -> BoxFuture<'static, Result<usize>>,
{
    let token = github_token().await;
    let token = token.as_deref();
    let base = api();
    let info: Repo = get(
        &format!("{base}/repos/{repo}"),
        token,
        "application/vnd.github+json",
    )
    .await?
    .json()
    .await?;
    let now = chrono::Utc::now();
    // An archived repository's state is written once, and its skills are not read (nor listed: [`crate::skill_review`]
    // leaves an archived repository's out). Unarchived, the state is written again and its skills read as before.
    let state = if info.archived { "archived" } else { "active" };
    let last = p.versions.get(STATE).map(|v| v.key.as_str());
    if last != Some(state) && (info.archived || last.is_some()) {
        let checked_at = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let episode = json!({
            "source": format!("github:{repo}#state"),
            "occurred_at": now.timestamp_micros(),
            "acl": acl,
            "about": [format!("repo:{repo}")],
            "index_text": false,
            "document": crate::skill_review::state_key(repo),
            "body": crate::skill_review::state_body(info.archived, &checked_at),
        });
        p.records += write(json!({ "episodes": [episode] })).await? as u64;
        p.versions.insert(
            STATE.into(),
            Version {
                key: state.into(),
                seen: String::new(),
                at: now.timestamp(),
            },
        );
    }
    if info.archived {
        p.cursor = Some(now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
        return Ok(());
    }
    let branch = info.default_branch;
    let tree: Tree = get(
        &format!("{base}/repos/{repo}/git/trees/{branch}?recursive=1"),
        token,
        "application/vnd.github+json",
    )
    .await?
    .json()
    .await?;
    if tree.truncated {
        eprintln!(
            "sources: skills {repo}: its tree is larger than GitHub lists at once; some skills may be missed"
        );
    }
    let files: Vec<&Entry> = tree
        .tree
        .iter()
        .filter(|e| e.kind == "blob" && is_skill(&e.path))
        .filter(|e| e.size.is_none_or(|s| s <= MAX_BYTES))
        .take(MAX_SKILLS)
        .collect();
    for e in files {
        if p.versions.get(&e.path).is_some_and(|v| v.key == e.sha) {
            continue;
        }
        let body = get(
            &format!("{base}/repos/{repo}/contents/{}?ref={branch}", e.path),
            token,
            "application/vnd.github.raw+json",
        )
        .await?
        .text()
        .await?;
        if body.trim().is_empty() {
            continue;
        }
        let episode = json!({
            "source": format!("github:{repo}#skill/{}", e.path),
            "occurred_at": now.timestamp_micros(),
            "acl": acl,
            "about": [format!("repo:{repo}")],
            "index_text": true,
            "document": crate::skill_review::key_of(repo, &e.path),
            "body": body,
        });
        p.records += write(json!({ "episodes": [episode] })).await? as u64;
        p.versions.insert(
            e.path.clone(),
            Version {
                key: e.sha.clone(),
                seen: branch.clone(),
                at: now.timestamp(),
            },
        );
    }
    p.cursor = Some(now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    Ok(())
}

/// Most `SKILL.md` files one public repository's import lists.
const MAX_PUBLIC: usize = 100;
/// Most bytes of skills one public repository's read answers: the rest are listed as left out.
const MAX_PUBLIC_BYTES: usize = 5 * 1024 * 1024;
/// `SKILL.md` files read at once from a public repository.
const READS_AT_ONCE: usize = 8;

/// Where a public repository's files are read from: `AMPUP_MEMORY_GITHUB_RAW`, else GitHub's raw host.
fn raw() -> String {
    std::env::var("AMPUP_MEMORY_GITHUB_RAW")
        .unwrap_or_else(|_| "https://raw.githubusercontent.com".into())
        .trim_end_matches('/')
        .to_string()
}

/// A public repository's skills as an import reads them ([`public`]).
#[derive(Debug, serde::Serialize)]
pub struct Public {
    /// `OWNER/REPO`.
    pub repo: String,
    /// The branch, tag or commit read.
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// The folder read (empty: the whole repository).
    pub folder: String,
    /// Each `SKILL.md` read: its path in the repository, its text and its size in bytes.
    pub files: Vec<PublicFile>,
    /// Each one left out, and why.
    pub skipped: Vec<Value>,
    /// More were there than [`MAX_PUBLIC`], or than GitHub lists at once: some are left out.
    pub truncated: bool,
}

#[derive(Debug, serde::Serialize)]
pub struct PublicFile {
    pub path: String,
    pub body: String,
    pub size: usize,
}

/// What a person names a public repository by: `OWNER/REPO`, its `https://github.com/OWNER/REPO` page, or a folder or
/// `SKILL.md` in it (`.../tree/<ref>/<folder>`, `.../blob/<ref>/<path>`): the repository, the ref named (none: its
/// default branch) and the folder or file (none: all of it). A ref with a `/` in it can't be told from its folder
/// in a link: the first segment is read as the ref.
pub fn parse_public(spec: &str) -> Result<(String, Option<String>, String)> {
    let s = spec.trim().trim_end_matches('/');
    let s = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s);
    let s = s.strip_prefix("www.").unwrap_or(s);
    // Only github.com: another host (`gitlab.com/...`), an SSH remote or another scheme is refused, not read as an
    // owner named after it.
    let s = match s.strip_prefix("github.com/") {
        Some(rest) => rest,
        None if s.contains("://")
            || s.starts_with("git@")
            || s.split('/')
                .next()
                .is_some_and(|h| h.contains('.') || h.contains(':')) =>
        {
            bail!(
                "only public repositories on github.com are read: OWNER/REPO, or its https://github.com/OWNER/REPO link"
            )
        }
        None => s,
    };
    let s = s.split(['?', '#']).next().unwrap_or_default();
    let mut parts = s.split('/').filter(|p| !p.is_empty());
    let (Some(owner), Some(name)) = (parts.next(), parts.next()) else {
        bail!("name a repository as OWNER/REPO, or its https://github.com/OWNER/REPO link");
    };
    let repo = format!("{owner}/{}", name.trim_end_matches(".git"));
    super::github::check_repo(&repo)?;
    let rest: Vec<&str> = parts.collect();
    let (git_ref, folder) = match rest.as_slice() {
        [] => (None, String::new()),
        ["tree" | "blob", r, path @ ..] => (Some(r.to_string()), path.join("/")),
        _ => bail!(
            "a link into a repository names a branch: https://github.com/{repo}/tree/<branch>/<folder>"
        ),
    };
    let ok = |t: &str| {
        !t.is_empty()
            && t.len() <= 255
            && !t.split('/').any(|p| p == ".." || p == ".")
            && t.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_./@+".contains(c))
    };
    if let Some(r) = &git_ref
        && !ok(r)
    {
        bail!("{r:?} isn't a branch, tag or commit");
    }
    if !folder.is_empty() && !ok(&folder) {
        bail!("{folder:?} isn't a folder of the repository");
    }
    Ok((repo, git_ref, folder))
}

#[derive(Deserialize)]
struct Visibility {
    default_branch: String,
    #[serde(default)]
    private: bool,
    #[serde(default)]
    visibility: Option<String>,
}

/// A public GitHub repository's `SKILL.md` files (all of it, or under a folder, on a branch), with their text, for a
/// person to import as their own skills ([`crate::skill_review::import`]). Only a public repository is read: this
/// machine's token, where it has one, only lifts GitHub's rate limit, and a repository it shows to be private or
/// internal is refused, so no one imports from a repository they couldn't read themselves. Files are read from
/// GitHub's raw host with no token at all.
pub async fn public(spec: &str) -> Result<Public> {
    let (repo, git_ref, folder) = parse_public(spec)?;
    let token = github_token().await;
    let base = api();
    let info: Visibility = match get(
        &format!("{base}/repos/{repo}"),
        token.as_deref(),
        "application/vnd.github+json",
    )
    .await
    {
        Ok(r) => r.json().await?,
        Err(e) if format!("{e:#}").contains("not found") => {
            bail!("{repo} isn't a public repository on GitHub (or doesn't exist)")
        }
        Err(e) => return Err(e),
    };
    if info.private || info.visibility.as_deref().is_some_and(|v| v != "public") {
        bail!("{repo} isn't a public repository on GitHub (or doesn't exist)");
    }
    let git_ref = git_ref.unwrap_or(info.default_branch);
    let tree: Tree = match get(
        &format!("{base}/repos/{repo}/git/trees/{git_ref}?recursive=1"),
        token.as_deref(),
        "application/vnd.github+json",
    )
    .await
    {
        Ok(r) => r.json().await?,
        Err(e) if format!("{e:#}").contains("not found") => {
            bail!("{repo} has no branch, tag or commit {git_ref:?}")
        }
        Err(e) => return Err(e),
    };
    let within = |p: &str| folder.is_empty() || p == folder || p.starts_with(&format!("{folder}/"));
    let found: Vec<&Entry> = tree
        .tree
        .iter()
        .filter(|e| e.kind == "blob" && is_skill(&e.path) && within(&e.path))
        .collect();
    let truncated = tree.truncated || found.len() > MAX_PUBLIC;
    let mut skipped = vec![];
    let mut want = vec![];
    for e in found.into_iter().take(MAX_PUBLIC) {
        match e.size {
            Some(s) if s > MAX_BYTES => skipped.push(json!({
                "path": e.path, "why": format!("it is over {} KB", MAX_BYTES / 1024),
            })),
            _ => want.push(e.path.clone()),
        }
    }
    use futures::StreamExt;
    let raw = raw();
    let read: Vec<(String, Result<String>)> = futures::stream::iter(want.into_iter().map(|path| {
        let url = format!("{raw}/{repo}/{git_ref}/{path}");
        async move {
            let body = async {
                let r = get(&url, None, "text/plain").await?;
                Ok::<_, anyhow::Error>(r.text().await?)
            }
            .await;
            (path, body)
        }
    }))
    .buffered(READS_AT_ONCE)
    .collect()
    .await;
    let mut files = vec![];
    let mut total = 0;
    for (path, body) in read {
        match body {
            Ok(b) if b.trim().is_empty() => {
                skipped.push(json!({"path": path, "why": "it is empty"}))
            }
            Ok(b) if b.len() > MAX_BYTES => skipped.push(json!({
                "path": path, "why": format!("it is over {} KB", MAX_BYTES / 1024),
            })),
            Ok(b) if total + b.len() > MAX_PUBLIC_BYTES => skipped.push(json!({
                "path": path,
                "why": format!(
                    "the skills before it are {} MB, the most one read lists: name its folder to import it",
                    MAX_PUBLIC_BYTES / 1024 / 1024
                ),
            })),
            Ok(b) => {
                total += b.len();
                files.push(PublicFile {
                    size: b.len(),
                    path,
                    body: b,
                })
            }
            Err(e) => {
                eprintln!("skills from github: {repo} {path}: {e:#}");
                skipped.push(json!({"path": path, "why": "it couldn't be read from GitHub"}));
            }
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    if files.is_empty() && skipped.is_empty() {
        bail!(
            "{repo} has no SKILL.md {} on {git_ref}",
            if folder.is_empty() {
                "files".to_string()
            } else {
                format!("under {folder}")
            }
        );
    }
    Ok(Public {
        repo,
        git_ref,
        folder,
        files,
        skipped,
        truncated,
    })
}
