//! **GitLab.** A project's issues and merge requests, each as of its last update (a later update is a new version
//! that retires the earlier ones, `replaces_source`): source `gitlab:GROUP/PROJECT#N` for an issue and
//! `gitlab:GROUP/PROJECT#!N` for a merge request, about `repo:GROUP/PROJECT` and `issue:GROUP/PROJECT#N` or
//! `pr:GROUP/PROJECT!N`. Titles, descriptions and states; comments aren't read. Confidential issues are left out:
//! the server's groups may read what GitLab wouldn't show them.
//!
//! The token is `GITLAB_TOKEN` in the server's environment (a public project is also read with none). It is never
//! written to a file or taken on the command line. GitLab is `GITLAB_URL` (or `AMPUP_MEMORY_GITLAB_URL`), else
//! `https://gitlab.com`.
//!
//! **What's read.** As [`super::github`]: from `--since` on, oldest change first, then from [`OVERLAP`] before the
//! newest change read, and once a day [`SWEEP`] back. The two lists are numbered apart and each keeps its own
//! cursor, so one that can't be read (merge requests turned off) doesn't hold the other back.

use anyhow::{Context, Result, bail};
use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{BATCH, MAX_PAGES, OVERLAP, Progress, SWEEP, SWEEP_EVERY, Source, http, micros};

/// `GROUP/PROJECT`, under any number of subgroups.
fn check_project(project: &str) -> Result<()> {
    let ok = |p: &str| {
        !matches!(p, "" | "." | "..")
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if project.len() > 255 || !project.contains('/') || !project.split('/').all(ok) {
        bail!("{project:?} isn't GROUP/PROJECT");
    }
    Ok(())
}

/// `sources add gitlab GROUP/PROJECT`.
pub fn source(project: &str, since: String) -> Result<Source> {
    check_project(project)?;
    Ok(Source::Gitlab {
        project: project.to_string(),
        since,
    })
}

fn env(var: &str) -> Option<String> {
    std::env::var(var)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

struct Api {
    base: String,
    token: Option<String>,
    project: String,
}

#[derive(Clone, Copy, PartialEq)]
enum List {
    Issues,
    MergeRequests,
}

#[derive(Deserialize)]
struct Item {
    iid: u64,
    title: String,
    description: Option<String>,
    web_url: String,
    state: String,
    updated_at: String,
    merged_at: Option<String>,
    author: Option<Author>,
}

#[derive(Deserialize)]
struct Author {
    username: String,
}

/// A time in UTC, so that cursors compare as text: a self-hosted GitLab answers in its own time zone.
fn utc(time: &str) -> Result<String> {
    Ok(chrono::DateTime::parse_from_rfc3339(time)?
        .to_utc()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

impl Api {
    /// One page of a list's items changed since `since`, oldest first.
    async fn page(&self, list: List, since: &str, page: u32) -> Result<Vec<Item>> {
        let project = &self.project;
        let path = match list {
            List::Issues => "issues",
            List::MergeRequests => "merge_requests",
        };
        let page = page.to_string();
        let mut query = vec![
            ("order_by", "updated_at"),
            ("sort", "asc"),
            ("per_page", "100"),
            ("updated_after", since),
            ("page", &page),
        ];
        if list == List::Issues {
            query.push(("confidential", "false"));
        }
        let mut req = http()
            .get(format!(
                "{}/api/v4/projects/{}/{path}",
                self.base,
                project.replace('/', "%2F")
            ))
            .query(&query);
        // As `Authorization`, which a redirect to another host drops.
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        let res = req
            .send()
            .await
            .with_context(|| format!("gitlab {project}"))?;
        let status = res.status();
        if status.is_success() {
            let mut items: Vec<Item> = res.json().await?;
            for i in &mut items {
                i.updated_at = utc(&i.updated_at)?;
            }
            return Ok(items);
        }
        let text = res.text().await.unwrap_or_default();
        let anonymous = self.token.is_none();
        match status.as_u16() {
            401 if anonymous => bail!(
                "gitlab {project}: a token is needed (401); set GITLAB_TOKEN where the server runs"
            ),
            401 => bail!("gitlab {project}: GITLAB_TOKEN was refused (401)"),
            403 => bail!(
                "gitlab {project}: {path} not allowed (403){}",
                if anonymous {
                    " (no token found: set GITLAB_TOKEN)"
                } else {
                    "; the token needs the read_api scope and access to them"
                }
            ),
            404 => bail!(
                "gitlab {project}: not found{}",
                if anonymous {
                    " (no token found: a private project needs GITLAB_TOKEN)"
                } else {
                    " or not readable with this token"
                }
            ),
            429 => bail!("gitlab {project}: rate limited; read again next round"),
            _ => bail!(
                "gitlab {project}: {status} {}",
                text.chars().take(300).collect::<String>()
            ),
        }
    }
}

/// An issue, or a merge request, as of its last update, in the hosted GitLab connector's format.
fn episode(project: &str, list: List, i: &Item, acl: &[String]) -> Result<Value> {
    let n = i.iid;
    let (source, kind, id, entity) = match list {
        List::Issues => (
            format!("gitlab:{project}#{n}"),
            "issue",
            format!("{project}#{n}"),
            format!("issue:{project}#{n}"),
        ),
        List::MergeRequests => (
            format!("gitlab:{project}#!{n}"),
            "mr",
            format!("{project}!{n}"),
            format!("pr:{project}!{n}"),
        ),
    };
    let state = match (i.state.as_str(), &i.merged_at) {
        ("opened", _) => "open".to_string(),
        // A merged one says the day, as the connectors write it.
        ("merged", Some(at)) => format!("merged {}", &utc(at)?[..10]),
        (other, _) => other.to_string(),
    };
    let body = [
        format!("# {} ({kind} {id}, {state})", i.title),
        format!(
            "By {} · {}",
            i.author.as_ref().map_or("unknown", |a| &a.username),
            i.web_url
        ),
        super::as_people_wrote(i.description.as_deref().unwrap_or_default()),
    ]
    .join("\n\n");
    Ok(json!({
        "source": source,
        "occurred_at": micros(&i.updated_at)?,
        "acl": acl,
        "about": [format!("repo:{project}"), entity],
        "index_text": true,
        "body": body,
        "replaces_source": true,
    }))
}

/// Read one GitLab source from its cursors, writing as it goes.
pub(super) async fn read<W>(
    project: &str,
    since: &str,
    p: &mut Progress,
    acl: &[String],
    write: &W,
) -> Result<()>
where
    W: Fn(Value) -> BoxFuture<'static, Result<usize>>,
{
    let api = Api {
        base: env("GITLAB_URL")
            .or_else(|| crate::settings::GITLAB_URL.given())
            .unwrap_or_else(|| "https://gitlab.com".into())
            .trim_end_matches('/')
            .to_string(),
        token: env("GITLAB_TOKEN"),
        project: project.to_string(),
    };
    let mut mrs = p.merge_requests.take().unwrap_or_default();
    let issues = read_list(&api, List::Issues, since, p, acl, write).await;
    let merge_requests = read_list(&api, List::MergeRequests, since, &mut mrs, acl, write).await;
    // The source's count is of both.
    p.records += std::mem::take(&mut mrs.records);
    p.merge_requests = Some(mrs);
    issues.and(merge_requests)
}

/// One list read from its cursor, page by page; the cursor moves only past what was written.
async fn read_list<W>(
    api: &Api,
    list: List,
    since: &str,
    p: &mut Progress,
    acl: &[String],
    write: &W,
) -> Result<()>
where
    W: Fn(Value) -> BoxFuture<'static, Result<usize>>,
{
    let now = chrono::Utc::now().timestamp();
    // As in `github::read_issues`: a round after one cut short starts at the cursor itself.
    let sweep = p.cursor.is_some() && !p.partial && now - p.swept_at >= SWEEP_EVERY;
    let back = if p.partial {
        chrono::Duration::zero()
    } else if sweep {
        SWEEP
    } else {
        OVERLAP
    };
    if sweep {
        p.swept_at = now;
    }
    let from = match &p.cursor {
        Some(c) => (chrono::DateTime::parse_from_rfc3339(c)? - back)
            .to_utc()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        None => since.to_string(),
    };
    let mut newest = p.cursor.clone();
    let mut last_page_earliest: Option<String> = None;
    let mut done = false;
    let mut failed = None;
    'pages: for page in 1..=MAX_PAGES {
        let items = match api.page(list, &from, page).await {
            Ok(i) => i,
            Err(e) => {
                failed = Some(e);
                break;
            }
        };
        let episodes: Vec<Value> = items
            .iter()
            .map(|i| episode(&api.project, list, i, acl))
            .collect::<Result<_>>()?;
        for chunk in episodes.chunks(BATCH) {
            match write(json!({ "episodes": chunk })).await {
                Ok(n) => p.records += n as u64,
                Err(e) => {
                    failed = Some(e);
                    break 'pages;
                }
            }
        }
        for i in &items {
            if newest.as_ref().is_none_or(|c| &i.updated_at > c) {
                newest = Some(i.updated_at.clone());
            }
        }
        last_page_earliest = items.iter().map(|i| i.updated_at.clone()).min();
        if items.len() < 100 {
            done = true;
            break;
        }
    }
    if done {
        p.cursor = newest;
        p.partial = false;
    } else if let Some(earliest) = last_page_earliest {
        // Cut short: on from the earliest change on the last page, or, where that wouldn't move, the newest read.
        p.cursor = match p.cursor.as_ref().is_none_or(|c| &earliest > c) {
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
