//! Skills graded by how the sessions that used them went, and revisions proposed from that: a connected
//! repository's own skills (its `SKILL.md` files) and the skills memstore compiled ([`crate::compile`]).
//!
//! **What's graded.** A repository's skill is a versioned document under [`PREFIX`] (`repo-skills/OWNER/REPO/<path>`),
//! written by a source that reads the repository (`sources add skills`, or a hosted connector through `/ingest`):
//! the file as it is there. Its name is its frontmatter's `name`, else its directory's. A compiled skill is its
//! document under [`crate::compile::SKILLS`], named by its slug. A skill an admin imported (a `SKILL.md` uploaded in
//! Studio, or sent by `ampup-memory-client skills push`, [`import`]) is a versioned document under [`IMPORTED`]
//! (`imported-skills/<name>`), readable by everyone who reads the scope, graded as a repository's is: by the sessions
//! that loaded it by its name. Only [`import`] writes one: its prefix and its source are the server's own, which no
//! ingest writes.
//!
//! **Uses.** A session's transcript names each skill its agent loaded itself (a Claude Code `Skill` call), read as
//! the session ends ([`uses_in`]) and kept on the session's row, a skill the person typed (`/name`) among them as
//! the hooks write it; a compiled skill is used where advice handed it in full, alone or linked to its situation
//! (`skill:<slug>` among the session's skills, recorded as it is served). What came of those sessions grades the skill: what became of
//! their pull requests, the person's rating or next moves ([`crate::sessions::checked_outcome`]), and the votes
//! people give it (`feedback_memory` on `skill:<name>`, [`crate::feedback`]).
//!
//! **Revisions.** The dream revises a skill from what came of the sessions that used it ([`crate::skill_dream`]:
//! reconciled against their errors and corrections, kept as a rule ledger), and keeps the result as the skill's
//! proposal, the engine's own document under [`PROPOSALS`]. An imported skill is served revised at once
//! ([`with_revisions`]) until an admin undoes it ([`undo`]); after an undo, later revisions wait for an admin to
//! apply them ([`approve`]). A repository's goes to its pull request, which the org's connector opens on its own or
//! once an admin approves it; nothing is written to a repository by the engine itself, and a compiled skill stays as
//! its compile wrote it.
//!
//! **Who reads one.** A proposal is kept for the engine alone ([`KEEPER`]) and served only by [`proposal`]: to whoever
//! may read its skill now (so a change to the repository's readers applies to it at once), and only while every
//! episode it rests on is there (`rests_on`: the skill's version and the transcripts of the sessions it read). A
//! source deleted, a session's transcript forgotten, or the skill's version retracted hides it at once; the erasure
//! that follows deletes it too (memstore-core's `records_naming`, which reads `rests_on` in its body).
//!
//! **A repository's skill comes first.** An imported skill of the same name as a connected repository's ([`Twins`]) is
//! hidden from whoever reads the repository's (the Skills list says the repository's has a copy, and a lookup by name
//! answers the repository's), and a session in that repository counts toward the
//! repository's alone ([`Skill::twin_repos`]). The team sync still hands the copy out: a repository's skill is on disk
//! only in a checkout of it, and the copy is what agents load everywhere else. What becomes of a copy is an admin's,
//! never the engine's (a retirement is for good): one that differs is merged into the repository as a revision (a pull
//! request, [`merge_copy`]), and either kind is retired ([`retire_copy`]), its votes moving to the repository's, with
//! how often it was used outside the repository in front of them.
//!
//! **When.** The nightly dream revises each skill with new evidence since its last revision ([`due`]: [`ENOUGH_USES`]
//! sessions, a session that failed, a new vote against it, or the skill changed since, with any use at all), in every
//! org that doesn't turn it off (its `skill_review` setting); an admin asks for one now (`/skills/review`, `review`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::Result;
use serde::Serialize;
use serde_json::{Value, json};

use crate::qa_log::Logged;
use crate::{Episode, Principal, Scope, Session, Store, now_micros};

/// Where a repository's skills are kept: `repo-skills/OWNER/REPO/<path of the SKILL.md>`.
pub const PREFIX: &str = "repo-skills/";
/// Where a skill an admin imported is kept: `imported-skills/<name>` ([`import`]).
pub const IMPORTED: &str = "imported-skills/";
/// The source an imported skill's versions are written under: `skill-import:<who imported it>:<name>`, and
/// `skill-import:<who>:~<name>` for one kept under its importer's own key ([`own_key`]).
pub const IMPORT_SOURCE: &str = "skill-import:";
/// Where a skill imported under its importer's own name is kept, after [`IMPORTED`]: `~<who>/<name>`.
const OWN: char = '~';

/// Who reads a skill [`import`] writes. A person's own skill is theirs alone until they share it: a skill imported
/// reaches every reader's agents (the client writes it where they load skills), so nobody's private, half-finished
/// or duplicate skill is handed to the whole org unasked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Share {
    /// The importer alone (`user:<who>`): what an import is unless it says otherwise.
    Me,
    /// A group of the org the importer is in, and the importer (`group:<g>`, `user:<who>`).
    Group(String),
    /// Everyone who reads the scope (`*`).
    Org,
}

impl Share {
    /// `me` (or nothing), `org`, or `group:<g>`.
    pub fn parse(s: Option<&str>) -> std::result::Result<Self, String> {
        match s.map(str::trim) {
            None | Some("" | "me") => Ok(Share::Me),
            Some("org") => Ok(Share::Org),
            Some(other) => match other.strip_prefix("group:") {
                Some(g) if crate::auth::is_acl_id(g) => Ok(Share::Group(g.to_string())),
                _ => Err(format!("share is me, org or group:<name>, not {other:?}")),
            },
        }
    }

    /// The ACL a version of the skill is written with.
    fn acl(&self, user: &str) -> Vec<String> {
        match self {
            Share::Me => vec![format!("user:{user}")],
            Share::Group(g) => vec![format!("group:{g}"), format!("user:{user}")],
            Share::Org => vec!["*".to_string()],
        }
    }

    fn said(&self) -> String {
        match self {
            Share::Me => "me".into(),
            Share::Group(g) => format!("group:{g}"),
            Share::Org => "org".into(),
        }
    }
}

/// The key a skill `user` imports is kept under when it isn't one an import before kept under `imported-skills/<name>`:
/// their own (`imported-skills/~<user>/<name>`), so a skill of theirs never shares a key, nor its versions, with
/// another person's of the same name, which they may not read.
pub(crate) fn own_key(user: &str, name: &str) -> String {
    format!("{IMPORTED}{OWN}{}/{name}", crate::auth::norm_id(user))
}
/// Most skills one import takes.
pub const MAX_IMPORT: usize = 50;
/// Largest `SKILL.md` an import takes: what a repository's source reads ([`crate::sources`]' skills).
pub const MAX_IMPORT_BYTES: usize = 256 * 1024;
/// Where a skill's proposed revision is kept: `skill-proposals/repo/<OWNER/REPO/path>` for a repository's,
/// `skill-proposals/compiled/<slug>` for a compiled one.
pub const PROPOSALS: &str = "skill-proposals/";
/// The source a proposal is written under: the engine's own ([`crate::episode_types::ENGINE_SOURCES`]), whose
/// erasure goes with what it rests on.
const REVIEW_SOURCE: &str = crate::SKILL_REVIEW_SOURCE;
/// Who a proposal is kept for: the engine alone. Nobody reads one directly; [`proposal`] serves it to whoever may
/// read its skill now, while everything it rests on is there.
const KEEPER: &str = "skill-review@memstore.invalid";
/// Most skill names read from one transcript.
const MAX_USES: usize = 50;
/// Longest skill a revision takes.
pub(crate) const MAX_SKILL: usize = 60_000;
/// New sessions that used a skill since its last revision that make it due by themselves.
pub const ENOUGH_USES: usize = 3;

/// Where a skill comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    /// A connected repository's `SKILL.md`.
    Repo,
    /// One memstore compiled from the scope's documents.
    Compiled,
    /// One an admin imported ([`import`]).
    Imported,
}

impl Origin {
    /// Where its skills are kept.
    fn prefix(self) -> &'static str {
        match self {
            Origin::Repo => PREFIX,
            Origin::Compiled => crate::compile::SKILLS,
            Origin::Imported => IMPORTED,
        }
    }

    /// Where a list puts its skills: a repository's, then the imported ones, then the compiled ones.
    fn rank(self) -> u8 {
        match self {
            Origin::Repo => 0,
            Origin::Imported => 1,
            Origin::Compiled => 2,
        }
    }

    /// Its name in a request and an answer (`origin`).
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "repo" => Some(Origin::Repo),
            "compiled" => Some(Origin::Compiled),
            "imported" => Some(Origin::Imported),
            _ => None,
        }
    }
}

/// Where skills of `origin` (none: every one) are kept.
fn prefixes(origin: Option<Origin>) -> Vec<&'static str> {
    match origin {
        Some(o) => vec![o.prefix()],
        None => vec![PREFIX, IMPORTED, crate::compile::SKILLS],
    }
}

/// The skills a transcript's agent loaded itself, each once, in the order first loaded: its `Skill` calls
/// (`  tool Skill {"skill":"name",...}`, as the hooks write a step).
pub fn uses_in(transcript: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for line in transcript.lines() {
        let Some(name) = skill_called(line) else {
            continue;
        };
        if !out.contains(&name) {
            out.push(name);
        }
        if out.len() >= MAX_USES {
            break;
        }
    }
    out
}

/// The skill a transcript line's `Skill` call names, if it is one. The call's input may have been cut (the hooks
/// cut a long one), so the name is read from its start, not as whole JSON.
fn skill_called(line: &str) -> Option<String> {
    let rest = line
        .trim_start()
        .strip_prefix("tool ")?
        .strip_prefix("Skill ")?;
    let after = rest.split_once("\"skill\"")?.1.trim_start();
    let after = after.strip_prefix(':')?.trim_start().strip_prefix('"')?;
    let name = after.split('"').next()?.trim();
    (!name.is_empty() && name.len() <= 200).then(|| name.to_string())
}

/// Whether a loaded skill's name (`name`, or a plugin's `plugin:name`, either with the session's repository after
/// an `@`, [`use_in_repo`]) is the skill named `name`.
pub fn same_skill(loaded: &str, name: &str) -> bool {
    let loaded = loaded.split_once('@').map_or(loaded, |(n, _)| n);
    let bare = loaded.rsplit(':').next().unwrap_or(loaded);
    bare.eq_ignore_ascii_case(name) || loaded.eq_ignore_ascii_case(name)
}

/// The compiled skill a session's use names, where advice handed it one: `skill:<slug>` among its skills (as
/// advice steps record them, `crate::sessions`), or among its served advice.
fn handed(used: &str) -> Option<&str> {
    used.strip_prefix(crate::advice::SKILL)
}

/// The compiled skills advice handed session `s` in full (`skill:<slug>` among its skills), each once, in the order
/// handed: served to it as a note is, at any step, but kept apart from its `served`, which the judge reads as notes.
/// What counts what a session was served counts these beside its notes. None in the holdout arm, which is handed
/// nothing of the team's.
pub fn handed_in(s: &crate::qa_log::SessionPart) -> impl Iterator<Item = &str> {
    s.skills
        .iter()
        .map(String::as_str)
        .filter(|u| handed(u).is_some())
}

/// A use as a session's row keeps it: the skill's name, and the repository the session ran in when it names one
/// (`name@owner/repo`), so two repositories' skills of the same name are each graded by their own sessions.
pub fn use_in_repo(name: &str, repo: Option<&str>) -> String {
    match repo {
        Some(r) => format!("{name}@{r}"),
        None => name.to_string(),
    }
}

/// A skill's name and description from its frontmatter (`---` lines opening it), if it has them.
pub fn frontmatter(md: &str) -> (Option<String>, Option<String>) {
    let mut lines = md.lines();
    if lines.next().map(str::trim) != Some("---") {
        return (None, None);
    }
    let (mut name, mut description) = (None, None);
    let mut lines = lines.peekable();
    while let Some(l) = lines.next() {
        if l.trim() == "---" {
            break;
        }
        let Some((k, v)) = l.split_once(':') else {
            continue;
        };
        let v = v.trim();
        // A block scalar (`>`, `|`, `>-` …): its text is the indented lines under it, folded onto one line.
        let block;
        let v = if v.len() <= 2 && (v.starts_with('>') || v.starts_with('|')) {
            let mut parts = vec![];
            while let Some(n) = lines.next_if(|n| n.starts_with([' ', '\t']) || n.trim().is_empty())
            {
                if !n.trim().is_empty() {
                    parts.push(n.trim());
                }
            }
            block = parts.join(" ");
            block.as_str()
        } else {
            v
        };
        let v = v.trim_matches('"').trim_matches('\'').trim();
        if v.is_empty() {
            continue;
        }
        match k.trim() {
            "name" => name = Some(v.to_string()),
            "description" => description = Some(v.to_string()),
            _ => {}
        }
    }
    (name, description)
}

/// The document key a repository's `SKILL.md` at `path` is kept under.
pub fn key_of(repo: &str, path: &str) -> String {
    format!("{PREFIX}{repo}/{}", path.trim_start_matches('/'))
}

/// A skill, as the caller may read it.
#[derive(Clone, Debug, Serialize)]
pub struct Skill {
    pub key: String,
    pub origin: Origin,
    /// What it is loaded or served by: a repository skill's name, a compiled skill's slug.
    pub name: String,
    pub title: Option<String>,
    pub description: Option<String>,
    /// A repository skill's `OWNER/REPO`, and its `SKILL.md`'s path there.
    pub repo: Option<String>,
    pub path: Option<String>,
    /// The version read: its episode, and when it was written (µs).
    pub episode_id: String,
    pub at: i64,
    #[serde(skip)]
    pub body: String,
    /// An imported skill's twins: the repositories whose own skill of its name the reader reads ([`mark_twins`]).
    /// Theirs comes first: for that reader the imported one is hidden, and a session in such a repository counts
    /// toward the repository's skill alone.
    #[serde(skip)]
    pub twin_repos: Vec<String>,
    /// An imported skill kept under its importer's own key ([`own_key`]): who imported it. Who reads it is its
    /// ACL's (only them, unless they shared it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

impl Skill {
    /// The skill kept as document `key`, from its version's episode, time and body.
    pub fn of_document(key: &str, episode_id: String, at: i64, body: &[u8]) -> Option<Self> {
        Self::of(key, episode_id, at, body)
    }

    fn of(key: &str, episode_id: String, at: i64, body: &[u8]) -> Option<Self> {
        let text = String::from_utf8_lossy(body).into_owned();
        if let Some(rest) = key.strip_prefix(PREFIX) {
            let mut parts = rest.splitn(3, '/');
            let (owner, repo, path) = (parts.next()?, parts.next()?, parts.next()?);
            let (name, description) = frontmatter(&text);
            let dir_name = path
                .rsplit('/')
                .nth(1)
                .filter(|d| !d.is_empty())
                .unwrap_or(repo);
            return Some(Skill {
                key: key.to_string(),
                origin: Origin::Repo,
                name: name.unwrap_or_else(|| dir_name.to_string()),
                title: None,
                description,
                repo: Some(format!("{owner}/{repo}")),
                path: Some(path.to_string()),
                episode_id,
                at,
                body: text,
                twin_repos: vec![],
                owner: None,
            });
        }
        // Named by its key (what agents load it by, as the memory delivers it); its frontmatter's own name, where it
        // says another, is its title.
        if let Some(slug) = key.strip_prefix(IMPORTED) {
            let (name, description) = frontmatter(&text);
            // `~<who>/<name>`: a person's own.
            let (owner, slug) = match slug.strip_prefix(OWN).and_then(|o| o.split_once('/')) {
                Some((who, name)) if !who.is_empty() && !name.is_empty() => {
                    (Some(who.to_string()), name)
                }
                _ => (None, slug),
            };
            return Some(Skill {
                key: key.to_string(),
                origin: Origin::Imported,
                owner,
                name: slug.to_string(),
                title: name.filter(|n| n != slug),
                description,
                repo: None,
                path: None,
                episode_id,
                at,
                body: text,
                twin_repos: vec![],
            });
        }
        let slug = key.strip_prefix(crate::compile::SKILLS)?;
        if slug.is_empty() || crate::compile::is_index(key) {
            return None;
        }
        // Its first line records its sources: what is read is the skill below it.
        let (_, skill) = crate::compile::parse_skill(body)?;
        let line = |mark: &str| {
            skill
                .lines()
                .find_map(|l| l.trim().strip_prefix(mark))
                .map(|t| t.trim().to_string())
        };
        Some(Skill {
            key: key.to_string(),
            origin: Origin::Compiled,
            name: slug.to_string(),
            title: line("# "),
            description: line("**When:**"),
            repo: None,
            path: None,
            episode_id,
            at,
            body: skill,
            twin_repos: vec![],
            owner: None,
        })
    }

    /// What the skill says it is in a review's prompt.
    pub(crate) fn described(&self) -> String {
        match (&self.repo, &self.path) {
            (Some(r), Some(p)) => format!("{p} in {r}, a SKILL.md coding agents load"),
            _ if self.origin == Origin::Imported => format!(
                "the skill `{}`, a SKILL.md coding agents load, which an admin added to the team memory",
                self.name
            ),
            _ => format!(
                "the skill `{}` the team memory compiled from its documents, served to agents as advice",
                self.name
            ),
        }
    }

    /// Whether session `l` used it: loaded it itself (a repository's), or was served it (a compiled one's).
    fn used_in(&self, l: &Logged) -> bool {
        let Some(s) = l.session.as_ref().filter(|s| s.ended_at.is_some()) else {
            return false;
        };
        match self.origin {
            // A use naming its session's repository counts only for that repository's skill of the name.
            Origin::Repo => s.skills.iter().any(|u| {
                handed(u).is_none()
                    && same_skill(u, &self.name)
                    && u.split_once('@').is_none_or(|(_, r)| {
                        self.repo
                            .as_deref()
                            .is_some_and(|mine| mine.eq_ignore_ascii_case(r))
                    })
            }),
            // Not a session in a repository whose own skill of the name is its twin: that one is the repository's.
            Origin::Imported => s.skills.iter().any(|u| {
                handed(u).is_none()
                    && same_skill(u, &self.name)
                    && u.split_once('@').is_none_or(|(_, r)| {
                        !self.twin_repos.iter().any(|t| t.eq_ignore_ascii_case(r))
                    })
            }),
            Origin::Compiled => s
                .skills
                .iter()
                .chain(s.served.iter())
                .any(|u| handed(u) == Some(self.name.as_str())),
        }
    }
}

/// The name a repository's skill and an imported one are matched by: a compiled skill's slug without its `~<hash>`,
/// any case.
fn twin_key(name: &str) -> String {
    name.split('~').next().unwrap_or(name).to_ascii_lowercase()
}

/// Marks each imported skill in `skills` with its twins among `repos`: the repositories whose own skill of its name
/// is there ([`Skill::twin_repos`]). `repos` is what the same reader reads, so a repository they don't read is never
/// one.
fn mark_twins(skills: &mut [Skill], repos: &[Skill]) {
    let mut by: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for r in repos.iter().filter(|r| r.origin == Origin::Repo) {
        if let Some(repo) = &r.repo {
            let v = by.entry(twin_key(&r.name)).or_default();
            if !v.contains(repo) {
                v.push(repo.clone());
            }
        }
    }
    for s in skills.iter_mut().filter(|s| s.origin == Origin::Imported) {
        s.twin_repos = by.get(&twin_key(&s.name)).cloned().unwrap_or_default();
    }
}

/// Whether two skills' texts are the same file: its lines and words, whatever line endings or edges.
fn same_text(a: &str, b: &str) -> bool {
    let norm = |t: &str| t.replace("\r\n", "\n").trim().to_string();
    norm(a) == norm(b)
}

/// Where a repository's state on GitHub is kept: `repo-state/OWNER/REPO`, a version each time it changes, written by
/// whatever reads the repository's skills (`sources add skills`, the org's connector) under the repository's own
/// source prefix and to its readers. Its body is [`state_body`].
pub const STATE_PREFIX: &str = "repo-state/";

/// The document key of `repo`'s state.
pub fn state_key(repo: &str) -> String {
    format!("{STATE_PREFIX}{repo}")
}

/// A version of a repository's state: whether it is archived, as checked at `checked_at` (which makes each change
/// its own version, archived again after being unarchived included).
pub fn state_body(archived: bool, checked_at: &str) -> String {
    json!({"archived": archived, "checked_at": checked_at}).to_string()
}

/// The repositories `who` reads whose newest state says archived, in lower case. An archived repository is read
/// only: nobody loads its skills from a checkout of it any more, and a skill it holds was usually moved to another
/// repository along with the work, so its skills are not listed (nor graded, reviewed or found by name). Each is still
/// read by its key, and listed again once a newer state says the repository is not archived.
async fn archived_repos(
    session: &Session,
    store: &Store,
    who: &Principal,
) -> Result<std::collections::HashSet<String>> {
    let mut out = std::collections::HashSet::new();
    for key in session.documents(who, STATE_PREFIX, None) {
        let Some((_, _, body)) = session.document(store, who, &key, None).await? else {
            continue;
        };
        let archived = serde_json::from_slice::<Value>(&body).is_ok_and(|v| v["archived"] == true);
        if archived && let Some(repo) = key.strip_prefix(STATE_PREFIX) {
            out.insert(repo.to_lowercase());
        }
    }
    Ok(out)
}

/// `skills` without those of the repositories [`archived_repos`] names.
async fn without_archived(
    session: &Session,
    store: &Store,
    who: &Principal,
    mut skills: Vec<Skill>,
) -> Result<Vec<Skill>> {
    let archived = archived_repos(session, store, who).await?;
    if !archived.is_empty() {
        skills.retain(|s| {
            s.origin != Origin::Repo
                || s.repo
                    .as_deref()
                    .is_none_or(|r| !archived.contains(&r.to_lowercase()))
        });
    }
    Ok(skills)
}

/// One skill per name in each repository. A repository often keeps one skill at several paths, one for each agent
/// that loads it (`.claude/skills/x` for Claude Code, `.agents/skills/x` for the others, a plugin and its fork). A
/// use names only the skill and its repository ([`use_in_repo`]), so each copy would be graded by the same sessions,
/// listed twice, reviewed twice, and a lookup by name would be ambiguous. The copy kept is Claude Code's
/// (`.claude/skills/`), else the shortest path; the others are still read by their key.
fn one_per_name(skills: Vec<Skill>) -> Vec<Skill> {
    let rank = |s: &Skill| {
        let path = s.path.as_deref().unwrap_or_default();
        (
            !(path.starts_with(".claude/skills/") || path.contains("/.claude/skills/")),
            path.len(),
            s.key.clone(),
        )
    };
    let mut kept: std::collections::HashMap<(String, String), Skill> = Default::default();
    let mut out = vec![];
    for s in skills {
        let Some(repo) = s.repo.as_deref().filter(|_| s.origin == Origin::Repo) else {
            out.push(s);
            continue;
        };
        let id = (repo.to_lowercase(), s.name.to_lowercase());
        match kept.get(&id) {
            Some(k) if rank(k) <= rank(&s) => {}
            _ => {
                kept.insert(id, s);
            }
        }
    }
    out.extend(kept.into_values());
    out
}

/// Documents read at once when listing skills: a library holds hundreds, each its own read from storage.
const READS_AT_ONCE: usize = 16;

/// The skills `who` may read: the repositories' by name, then the compiled ones by slug.
pub async fn skills(session: &Session, store: &Store, who: &Principal) -> Result<Vec<Skill>> {
    skills_of(session, store, who, None).await
}

/// The skills `who` may read of one origin (none: both), each read once and several at a time.
pub async fn skills_of(
    session: &Session,
    store: &Store,
    who: &Principal,
    origin: Option<Origin>,
) -> Result<Vec<Skill>> {
    use futures::StreamExt;
    let keys: Vec<String> = prefixes(origin)
        .iter()
        .flat_map(|p| session.documents(who, p, None))
        .filter(|k| !crate::compile::is_index(k))
        .collect();
    let reads: Vec<futures::future::BoxFuture<'_, Result<Option<Skill>>>> = keys
        .into_iter()
        .map(|key| {
            Box::pin(async move {
                Ok(match session.document(store, who, &key, None).await? {
                    Some((id, at, body)) => Skill::of(&key, id, at, &body),
                    None => None,
                })
            }) as futures::future::BoxFuture<'_, _>
        })
        .collect();
    let read: Vec<Result<Option<Skill>>> = futures::stream::iter(reads)
        .buffered(READS_AT_ONCE)
        .collect()
        .await;
    let out: Vec<Skill> = read
        .into_iter()
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    let mut out = without_archived(session, store, who, one_per_name(out)).await?;
    out.sort_by(|a, b| (a.origin.rank(), &a.name, &a.key).cmp(&(b.origin.rank(), &b.name, &b.key)));
    // Imported skills know their twins among the repositories' skills this reader reads.
    if origin.is_none_or(|o| o == Origin::Imported) {
        let repos = match origin {
            None => out.clone(),
            Some(_) => Box::pin(listed(session, store, who, Some(Origin::Repo), false)).await?,
        };
        mark_twins(&mut out, &repos);
    }
    Ok(out)
}

/// Each skill version's summary as a list shows it (no body), by scope namespace, key and episode: a version's body
/// never changes, so a list reads from storage only the versions it hasn't summarised before. One is served only
/// for the version the reader's visibility gives them ([`crate::Vis::version_at`]), and goes from here at the next
/// list of its scope once its episode is gone (retracted, superseded, erased or forgotten).
type Summaries = std::collections::HashMap<(String, String, String), Skill>;
static SUMMARIES: std::sync::LazyLock<std::sync::Mutex<Summaries>> =
    std::sync::LazyLock::new(Default::default);
/// Most summaries kept, every scope's together: past it they are all read again.
const MAX_SUMMARIES: usize = 50_000;

/// [`skills_of`] for a list: each skill without its body, the version `who` may read, its summary read once per
/// version ([`SUMMARIES`]). Only those not summarised before are read from storage, all at once. `proposed`: only
/// the skills with a proposal kept ([`proposed`]), which is all a count of the revisions proposed needs.
pub async fn listed(
    session: &Session,
    store: &Store,
    who: &Principal,
    origin: Option<Origin>,
    proposed_only: bool,
) -> Result<Vec<Skill>> {
    let there = match proposed_only {
        true => Some(proposed(session)),
        false => None,
    };
    let ns = session.scope().namespace();
    let vis = session.vis();
    let seen: Vec<(String, String, i64)> = prefixes(origin)
        .iter()
        .flat_map(|p| session.documents(who, p, None))
        .filter(|k| !crate::compile::is_index(k))
        .filter(|k| {
            there
                .as_ref()
                .is_none_or(|p| proposal_key_of(k).is_some_and(|pk| p.contains(&pk)))
        })
        .filter_map(|k| {
            let (t, id) = vis.version_at(&k, who, None)?;
            let id = id.to_string();
            Some((k, id, t))
        })
        .collect();
    let mut out = vec![];
    let mut missing = vec![];
    {
        let mut kept = SUMMARIES.lock().unwrap();
        // What is gone from the scope goes from here.
        kept.retain(|(n, _, id), _| *n != ns || !vis.is_gone(id));
        for (key, id, t) in seen {
            match kept.get(&(ns.clone(), key.clone(), id.clone())) {
                Some(s) => out.push(s.clone()),
                None => missing.push((key, id, t)),
            }
        }
    }
    if !missing.is_empty() {
        let mut bodies = store
            .episode_bodies(
                session.scope(),
                missing.iter().map(|(_, id, _)| id.clone()).collect(),
            )
            .await?;
        // A body the batched read left out is read again on its own, as a read of its document is: a failure fails
        // the list rather than leaving the skill out of it (and out of every list kept from it). Only a body that is
        // gone leaves its skill out.
        for (_, id, _) in &missing {
            if !bodies.contains_key(id)
                && let Some(b) = session.episode_body(store, who, id).await?
            {
                bodies.insert(id.clone(), b);
            }
        }
        let mut kept = SUMMARIES.lock().unwrap();
        if kept.len() + missing.len() > MAX_SUMMARIES {
            kept.clear();
        }
        for (key, id, t) in missing {
            let Some(body) = bodies.remove(&id) else {
                continue;
            };
            let Some(mut s) = Skill::of(&key, id.clone(), t, &body) else {
                continue;
            };
            s.body = String::new();
            kept.insert((ns.clone(), key, id), s.clone());
            out.push(s);
        }
    }
    let mut out = without_archived(session, store, who, one_per_name(out)).await?;
    out.sort_by(|a, b| (a.origin.rank(), &a.name, &a.key).cmp(&(b.origin.rank(), &b.name, &b.key)));
    // Imported skills know their twins among the repositories' skills this reader reads.
    if origin.is_none_or(|o| o == Origin::Imported) {
        let repos = match (origin, proposed_only) {
            (None, false) => out.clone(),
            _ => Box::pin(listed(session, store, who, Some(Origin::Repo), false)).await?,
        };
        mark_twins(&mut out, &repos);
    }
    Ok(out)
}

/// Reads the summary of each skill's latest version in `scope` ([`SUMMARIES`]), so the first Skills list after a
/// start reads none from storage: how many. Read as one reading every episode some reader may, which serves no one
/// more: a summary is kept by its version's episode and listed only to a reader whose visibility gives them that
/// version. A reader given another version has it read on their first list, as before.
pub async fn warm(store: &Store, scope: &Scope) -> Result<usize> {
    let session = store.pin(scope, crate::MAIN).await?;
    let all = Principal::from_parts("warm-up".into(), vec![]).reading_all();
    Ok(listed(&session, store, &all, None, false).await?.len())
}

/// The skill `who` may read under `key`, or the one named `name`: an [`Ambiguous`] error where several they read go by
/// that name (two repositories', or a repository's and a compiled one's).
pub async fn find(
    session: &Session,
    store: &Store,
    who: &Principal,
    key_or_name: &str,
) -> Result<Option<Skill>> {
    let wanted = key_or_name.strip_prefix("skill:").unwrap_or(key_or_name);
    if wanted.starts_with(PREFIX)
        || wanted.starts_with(IMPORTED)
        || wanted.starts_with(crate::compile::SKILLS)
    {
        let mut found = match session.document(store, who, wanted, None).await? {
            Some((id, at, body)) => Skill::of(wanted, id, at, &body),
            None => None,
        };
        if let Some(s) = found.as_mut().filter(|s| s.origin == Origin::Imported) {
            let repos = listed(session, store, who, Some(Origin::Repo), false).await?;
            mark_twins(std::slice::from_mut(s), &repos);
        }
        return Ok(found);
    }
    let mut named: Vec<Skill> = skills(session, store, who)
        .await?
        .into_iter()
        .filter(|s| s.name.eq_ignore_ascii_case(wanted))
        .collect();
    // A repository's skill comes before an imported twin of it.
    if named.iter().any(|s| s.origin == Origin::Repo) {
        named.retain(|s| s.twin_repos.is_empty());
    }
    // Of imported ones of the name, the reader's own first.
    let (imported, mut named): (Vec<Skill>, Vec<Skill>) = named
        .into_iter()
        .partition(|s| s.origin == Origin::Imported);
    named.extend(mine_first(imported, who));
    if named.len() > 1 {
        let keys: Vec<&str> = named.iter().map(|s| s.key.as_str()).collect();
        return Err(Ambiguous(format!(
            "{} skills go by the name {wanted:?}: name one by its key ({})",
            named.len(),
            keys.join(", ")
        ))
        .into());
    }
    Ok(named.pop())
}

/// What came of the sessions that used a skill.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Graded {
    pub uses: usize,
    pub people: usize,
    pub succeeded: usize,
    pub failed: usize,
    /// Neither yet: no PR outcome, rating or next move graded it.
    pub unknown: usize,
    pub last_used: Option<i64>,
    /// Sessions in the last 7 days.
    pub recent: usize,
    /// Shown beside it as `feedback`.
    #[serde(skip)]
    pub feedback: crate::feedback::Tally,
}

/// The feedback target a skill is voted on by: its document's key, never its name alone (two repositories may each
/// hold a skill of the same name, and one's votes are not the other's).
pub fn target(skill: &Skill) -> String {
    format!("skill:{}", skill.key)
}

/// More than one skill the caller reads goes by the name they gave: they name one by its key.
#[derive(Debug)]
pub struct Ambiguous(pub String);

impl std::fmt::Display for Ambiguous {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Ambiguous {}

/// The scope's sessions as they stand, read once for every skill graded from them.
pub async fn sessions(store: &Store, scope: &Scope) -> Result<Vec<Arc<Logged>>> {
    crate::sessions::list(store, scope).await
}

/// How the sessions in `all` that used `skill` went (newest first, as `all` is), and its votes as `who` may see
/// them.
pub async fn grade<'a>(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    skill: &Skill,
    all: &'a [Arc<Logged>],
) -> Result<(Graded, Vec<&'a Logged>)> {
    Ok(
        grade_many(store, scope, who, std::slice::from_ref(skill), all)
            .await?
            .pop()
            .expect("one graded"),
    )
}

/// [`grade`] for each of `skills`, in order, their votes tallied at once (one read of the votes and the visibility,
/// however many skills) and their sessions found in one pass over `all` ([`Uses`]), however many skills.
pub async fn grade_many<'a>(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    skills: &[Skill],
    all: &'a [Arc<Logged>],
) -> Result<Vec<(Graded, Vec<&'a Logged>)>> {
    let targets: Vec<(String, Vec<String>)> = skills
        .iter()
        .map(|s| (target(s), vec![s.episode_id.clone()]))
        .collect();
    let mut tallies = crate::feedback::tallies(store, scope, who, &targets, true).await?;
    crate::phases::mark("skills votes");
    let uses = Uses::of(all);
    Ok(skills
        .iter()
        .map(|skill| {
            let used = uses.of_skill(skill, all);
            let mut g = uses.outcomes(&used, all);
            g.feedback = tallies.remove(&target(skill)).unwrap_or_default();
            (g, used.into_iter().map(|i| &*all[i]).collect())
        })
        .collect())
}

/// The ended sessions of a list that used each skill, found in one pass over them rather than once a skill: a
/// repository's skill by the names its sessions loaded (each as [`same_skill`] matches it: its bare name and its
/// whole name, without the repository, ASCII-lowercased), a compiled one's by the `skill:<slug>` advice they were
/// served. Each holds a session's place in the list once, in the list's order. What came of each session that used
/// any is read once ([`crate::sessions::checked_outcome`] reads its verdicts), however many skills it used.
struct Uses<'a> {
    loaded: std::collections::HashMap<String, Vec<usize>>,
    served: std::collections::HashMap<&'a str, Vec<usize>>,
    outcome: std::collections::HashMap<usize, Option<bool>>,
}

impl<'a> Uses<'a> {
    fn of(all: &'a [Arc<Logged>]) -> Self {
        let mut u = Uses {
            loaded: Default::default(),
            served: Default::default(),
            outcome: Default::default(),
        };
        let add = |v: &mut Vec<usize>, i: usize| {
            if v.last() != Some(&i) {
                v.push(i)
            }
        };
        for (i, l) in all.iter().enumerate() {
            let Some(s) = l.session.as_ref().filter(|s| s.ended_at.is_some()) else {
                continue;
            };
            for used in s.skills.iter() {
                if let Some(slug) = handed(used) {
                    add(u.served.entry(slug).or_default(), i);
                    continue;
                }
                let loaded = used.split_once('@').map_or(used.as_str(), |(n, _)| n);
                let bare = loaded.rsplit(':').next().unwrap_or(loaded);
                for name in [bare, loaded] {
                    add(u.loaded.entry(name.to_ascii_lowercase()).or_default(), i);
                }
            }
            let mut any = !s.skills.is_empty();
            for slug in s.served.iter().filter_map(|a| a.strip_prefix("skill:")) {
                add(u.served.entry(slug).or_default(), i);
                any = true;
            }
            if any {
                u.outcome.insert(i, crate::sessions::checked_outcome(l));
            }
        }
        u
    }

    /// The places of the sessions that used `skill`, in the list's order: those found by its name, each as
    /// [`Skill::used_in`] reads it (a use naming another repository is that repository's).
    fn of_skill(&self, skill: &Skill, all: &'a [Arc<Logged>]) -> Vec<usize> {
        let found = match skill.origin {
            Origin::Repo | Origin::Imported => self.loaded.get(&skill.name.to_ascii_lowercase()),
            Origin::Compiled => self.served.get(skill.name.as_str()),
        };
        found
            .into_iter()
            .flatten()
            .copied()
            .filter(|&i| skill.used_in(&all[i]))
            .collect()
    }

    /// What came of the sessions at `used` that used a skill, its votes aside.
    fn outcomes(&self, used: &[usize], all: &[Arc<Logged>]) -> Graded {
        let mut g = Graded {
            uses: used.len(),
            people: used
                .iter()
                .map(|&i| &all[i].asker)
                .collect::<BTreeSet<_>>()
                .len(),
            last_used: used.iter().map(|&i| all[i].asked_at).max(),
            recent: {
                let since = now_micros() - 7 * DAY_MICROS;
                used.iter().filter(|&&i| all[i].asked_at >= since).count()
            },
            ..Default::default()
        };
        for i in used {
            match self.outcome.get(i).copied().flatten() {
                Some(true) => g.succeeded += 1,
                Some(false) => g.failed += 1,
                None => g.unknown += 1,
            }
        }
        g
    }
}

/// A day, in µs.
const DAY_MICROS: i64 = 86_400_000_000;

/// Sessions of a skill's listed on its page, newest first, at most.
const SESSIONS_SHOWN: usize = 200;

/// The sessions that used a skill, as its page lists them, newest first: when, how it went, and what graded it (its
/// pull request's fate, the person's rating, or their next moves). Who ran it and the task are given only for the
/// caller's own sessions, and everyone's for a caller who reads every session's (`sees_all`: an org's admins where
/// it shows its people's activity, as the advice page decides): to anyone else another person's session is a row
/// with neither. With them, each day of the last 30's sessions by outcome, for its activity chart.
pub fn uses_of(used: &[&Logged], who: &Principal, sees_all: bool) -> Value {
    let now = now_micros();
    let today = now.div_euclid(DAY_MICROS);
    let mut daily = vec![[0usize; 3]; 30];
    let mut rows: Vec<&&Logged> = used.iter().collect();
    rows.sort_by_key(|l| std::cmp::Reverse(l.asked_at));
    for l in &rows {
        let back = today - l.asked_at.div_euclid(DAY_MICROS);
        if (0..30).contains(&back) {
            let slot = match crate::sessions::checked_outcome(l) {
                Some(true) => 0,
                Some(false) => 1,
                None => 2,
            };
            daily[29 - back as usize][slot] += 1;
        }
    }
    let sessions: Vec<Value> = rows
        .iter()
        .take(SESSIONS_SHOWN)
        .map(|l| {
            let outcome = match crate::sessions::checked_outcome(l) {
                Some(true) => "succeeded",
                Some(false) => "failed",
                None => "unknown",
            };
            let shown = sees_all || l.asker == who.user();
            let task = l
                .goal
                .as_deref()
                .filter(|g| !g.trim().is_empty())
                .unwrap_or(&l.question);
            json!({
                "id": l.answer_id,
                "at": l.asked_at,
                "outcome": outcome,
                "graded_by": graded_by(l),
                "person": shown.then_some(l.asker.as_str()),
                "task": shown.then(|| cut(task.trim(), 160)),
                "mine": l.asker == who.user(),
            })
        })
        .collect();
    let daily: Vec<Value> = daily
        .iter()
        .enumerate()
        .map(|(i, [ok, bad, open])| {
            json!({"day": (today - 29 + i as i64) * DAY_MICROS, "succeeded": ok, "failed": bad, "unknown": open})
        })
        .collect();
    json!({"sessions": sessions, "daily": daily})
}

/// What graded session `l`, in a few words: its pull request's fate first, else the person's rating, else their next
/// moves; none while nothing has.
fn graded_by(l: &Logged) -> Option<String> {
    let s = l.session.as_ref()?;
    for p in s.prs.iter() {
        let n = p.number.map(|n| format!(" #{n}")).unwrap_or_default();
        let fate = ["reverted", "regression", "merged", "closed"]
            .into_iter()
            .find(|k| p.events.iter().any(|e| e.kind == *k));
        if let Some(k) = fate {
            return Some(match k {
                "regression" => format!("PR{n} caused a regression"),
                "closed" => format!("PR{n} closed without merging"),
                k => format!("PR{n} {k}"),
            });
        }
    }
    match l.rating.as_deref() {
        Some("helpful") => return Some("Rated helpful".into()),
        Some("not_helpful") => return Some("Rated not helpful".into()),
        _ => {}
    }
    if let Some((_, graded)) = crate::sessions::graded_tasks(l) {
        if graded.iter().any(|(_, _, ok)| !ok) {
            return Some("The person corrected it".into());
        }
        if graded.iter().any(|(_, _, ok)| *ok) {
            return Some("The person went on".into());
        }
    }
    s.prs.first().map(|p| {
        format!(
            "PR{} still open",
            p.number.map(|n| format!(" #{n}")).unwrap_or_default()
        )
    })
}

/// Versions of a skill shown on its page, at most.
const VERSIONS_SHOWN: usize = 20;

/// Every version of `skill` the caller reads, newest first: each one's episode, when it was written and its text (a
/// compiled skill's without the compiler's record line), for its history and the diff between any two.
pub async fn versions(
    session: &Session,
    store: &Store,
    who: &Principal,
    skill: &Skill,
) -> Result<Vec<Value>> {
    let all = session.versions(store, who, &skill.key).await?;
    Ok(all
        .iter()
        .take(VERSIONS_SHOWN)
        .map(|(id, at, body)| {
            let text = String::from_utf8_lossy(body);
            let text = match text.split_once('\n') {
                Some((first, rest)) if first.starts_with("<!-- memstore skill ") => rest,
                _ => text.as_ref(),
            };
            json!({"episode_id": id, "at": at, "body": text, "live": *id == skill.episode_id})
        })
        .collect())
}

/// What a skill's row in a list shows ([`list`]): what names it and where it is from, how many sessions used it and
/// how they went, its votes and its newest proposal's verdict. Its description, version, the rest of its grades and
/// the proposal's summary are on its page ([`summary`]): a large library's list is a few hundred bytes a skill.
pub fn row(s: &Skill, g: &Graded, p: &Option<Value>) -> Value {
    json!({
        "key": s.key, "origin": s.origin, "name": s.name, "title": s.title, "repo": s.repo, "path": s.path,
        // An imported skill kept under its importer's own key: who imported it (a reader reads it as they shared it).
        "owner": s.owner,
        "description": s.description.as_deref().map(|d| cut(d, 200)),
        "graded": {"uses": g.uses, "succeeded": g.succeeded, "failed": g.failed, "last_used": g.last_used,
            "recent": g.recent},
        "feedback": g.feedback.to_json(),
        // Its pull request (what the list's badge says of it) and whether an admin approved one.
        "proposal": p.as_ref().map(|p| json!({
            "verdict": p["verdict"], "stale": p["stale"], "approved": p["approved"],
            "pr": p["pr"].is_object().then(|| json!({
                "number": p["pr"]["number"], "url": p["pr"]["url"], "state": p["pr"]["state"],
            })),
        })),
    })
}

/// What a skill shows on its page: the skill (no body), how the sessions that used it went, its votes, and its
/// newest proposal's verdict and summary.
pub fn summary(s: &Skill, g: &Graded, p: &Option<Value>) -> Value {
    let mut v = json!(s);
    v["graded"] = json!(g);
    v["feedback"] = g.feedback.to_json();
    v["proposal"] = json!(p.as_ref().map(|p| json!({
        "verdict": p["verdict"], "summary": p["summary"], "stale": p["stale"], "proposed_at": p["proposed_at"],
        "pr": p["pr"], "approved": p["approved"],
    })));
    v
}

/// The Skills lists, kept by memory state ([`crate::kept_answers`]): a Studio page's read, answered from its kept
/// answer however old while memory lost nothing since ([`crate::kept_answers::Kept::however_old`]), as the
/// Explorer's skills listing is.
static LISTS: std::sync::LazyLock<crate::kept_answers::Kept<Vec<Value>>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::summary(200)
            .however_old()
            .sized("skills lists", crate::kept_answers::values_bytes)
    });

/// The skills `who` reads of `origin` (none: both; `proposed_only`: only those with a proposal), each as [`row`]
/// has it, kept by memory state ([`crate::kept_answers`]) for main as it is now: working one out reads every session
/// of the scope. Kept by the reader (who, and every group they read as), what they asked for, main's state, the
/// sessions log (and the sessions held here for its next flush) and the votes: a session, a vote, a skill or a
/// proposal written since is a newer state, answered as main moving on is (the last answer while the next is worked
/// out in the background), and anything forgotten, retracted, erased or narrowed since (here, or a session row or a
/// vote another server took away) is a loss, never answered from what was kept before it. A read of a branch or of a
/// past state works its list out itself.
pub async fn list(
    store: &Store,
    session: &Session,
    who: &Principal,
    origin: Option<Origin>,
    proposed_only: bool,
) -> Result<std::sync::Arc<Vec<Value>>> {
    let scope = session.scope();
    let at = match session.on_main_now() {
        true => {
            let mark = crate::kept_answers::Mark::read(store, scope).await?;
            let now = store.lagging_visibility(scope, crate::MAIN).await?;
            match std::ptr::eq(session.vis(), &*now) {
                true => {
                    let log = crate::kept_answers::Log::read(store, scope).await?;
                    let mut at = crate::kept_answers::At::with_log(mark, &now, log);
                    let (held, newest) = crate::sessions::held_mark(store, scope);
                    at.heads.push(format!("held sessions {held} {newest}"));
                    // The votes, as the log is: one taken away since (a person forgotten on another server) is a
                    // loss, never answered from before.
                    let votes =
                        crate::kept_answers::Log::read_table(store, scope, crate::FEEDBACK).await?;
                    Some(at.reading(votes))
                }
                false => None,
            }
        }
        false => None,
    };
    crate::phases::mark("skills state");
    let Some(at) = at else {
        return Ok(std::sync::Arc::new(
            list_now(store, session, who, origin, proposed_only).await?,
        ));
    };
    let key = format!(
        "{}\n{origin:?}\n{proposed_only}",
        crate::kept_answers::reader_key(who)
    );
    let (store2, session2, who2) = (store.clone(), session.clone(), who.clone());
    LISTS
        .get(&scope.namespace(), &key, at, true, move || async move {
            list_now(&store2, &session2, &who2, origin, proposed_only).await
        })
        .await
}

/// A skill whose newest review proposes a change nobody has acted on yet (no pull request of it merged, nor the
/// skill changed since): what Skills' "Needs attention" lists.
fn needs_attention(row: &Value) -> bool {
    let p = &row["proposal"];
    p["verdict"] == "revise" && p["stale"] != true && p["pr"]["state"] != "merged"
}

/// What a [`page`] lists: the rows `q` names, with `attention` only those needing it, and of `origin` and `source`
/// where they say one.
pub struct PageFilter<'a> {
    pub q: &'a str,
    pub attention: bool,
    pub origin: Option<Origin>,
    pub source: Option<&'a str>,
}

/// A page of a [`list`]: the rows `q` names (in their name, title, description or repository, any case), those
/// needing attention only with `attention`, the most used first whatever their source (then the most recently used,
/// then by name), `limit` of them from `offset`. With the totals the
/// tabs count: every skill, and those needing attention, of those `q` names. With `origin`, only that origin's, and
/// with `source`, only that source's (a repository's `OWNER/REPO`, else the origin: `compiled`, `imported`). The count
/// of each origin (`origin_totals`) is of every one `q` names; of each source (`source_totals`), of those of `origin`;
/// and the use totals (`uses_total`, …) of those the page lists (before `attention`), for the Studio's tiles.
pub fn page(
    rows: &[Value],
    PageFilter {
        q,
        attention,
        origin,
        source,
    }: PageFilter,
    offset: usize,
    limit: usize,
    may_review: bool,
) -> Value {
    let q = q.trim().to_lowercase();
    let named = |r: &&Value| {
        q.is_empty()
            || ["name", "title", "description", "repo"].iter().any(|k| {
                r[*k]
                    .as_str()
                    .is_some_and(|t| t.to_lowercase().contains(&q))
            })
    };
    let mut matched: Vec<&Value> = rows.iter().filter(named).collect();
    let mut origin_totals = serde_json::Map::new();
    for r in &matched {
        if let Some(o) = r["origin"].as_str() {
            let n = origin_totals.get(o).and_then(Value::as_u64).unwrap_or(0);
            origin_totals.insert(o.to_string(), json!(n + 1));
        }
    }
    if let Some(o) = origin {
        matched.retain(|r| r["origin"].as_str().and_then(Origin::parse) == Some(o));
    }
    let source_of = |r: &Value| -> String {
        r["repo"]
            .as_str()
            .or(r["origin"].as_str())
            .unwrap_or_default()
            .to_string()
    };
    let mut source_totals = serde_json::Map::new();
    for r in &matched {
        let n = source_totals
            .get(&source_of(r))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        source_totals.insert(source_of(r), json!(n + 1));
    }
    if let Some(src) = source.filter(|s| !s.is_empty()) {
        matched.retain(|r| source_of(r) == src);
    }
    let sum = |k: &str| -> u64 {
        matched
            .iter()
            .map(|r| r["graded"][k].as_u64().unwrap_or(0))
            .sum()
    };
    let (uses_total, recent_total) = (sum("uses"), sum("recent"));
    let (succeeded_total, failed_total) = (sum("succeeded"), sum("failed"));
    let attention_total = matched.iter().filter(|r| needs_attention(r)).count();
    let total = matched.len();
    if attention {
        matched.retain(|r| needs_attention(r));
    }
    matched.sort_by(|a, b| {
        let graded = |r: &Value, k: &str| r["graded"][k].as_i64().unwrap_or(0);
        graded(b, "uses")
            .cmp(&graded(a, "uses"))
            .then_with(|| graded(b, "last_used").cmp(&graded(a, "last_used")))
            .then_with(|| {
                let shown = |r: &Value| {
                    r["title"]
                        .as_str()
                        .or(r["name"].as_str())
                        .unwrap_or_default()
                        .to_lowercase()
                };
                shown(a).cmp(&shown(b))
            })
    });
    let shown = matched.len();
    let skills: Vec<&Value> = matched.into_iter().skip(offset).take(limit).collect();
    let next = offset + skills.len();
    json!({
        "skills": skills,
        "may_review": may_review,
        "total": total,
        "attention_total": attention_total,
        "origin_totals": origin_totals,
        "source_totals": source_totals,
        "uses_total": uses_total,
        "recent_total": recent_total,
        "succeeded_total": succeeded_total,
        "failed_total": failed_total,
        "repo_total": rows.iter().filter(|r| r["origin"] == "repo").count(),
        "next_offset": (next < shown).then_some(next),
    })
}

/// [`list`], worked out now.
async fn list_now(
    store: &Store,
    session: &Session,
    who: &Principal,
    origin: Option<Origin>,
    proposed_only: bool,
) -> Result<Vec<Value>> {
    let scope = session.scope();
    let t = std::time::Instant::now();
    let all = sessions(store, scope).await?;
    crate::phases::mark("skills sessions");
    let read_sessions = t.elapsed();
    let mut skills = listed(session, store, who, origin, proposed_only).await?;
    // An imported skill whose repository's own skill this reader reads isn't listed: theirs is, saying it has a copy.
    let hidden: Vec<Skill> = skills
        .iter()
        .filter(|s| !s.twin_repos.is_empty())
        .cloned()
        .collect();
    skills.retain(|s| s.twin_repos.is_empty());
    crate::phases::mark("skills read");
    let read = t.elapsed();
    let graded = grade_many(store, scope, who, &skills, &all).await?;
    crate::phases::mark("skills graded");
    let tallied = t.elapsed();
    let proposals = proposals(session, store, &skills).await?;
    crate::phases::mark("skills proposals");
    eprintln!(
        "skills list in {scope} ({}{}): {} skills ({} sessions), sessions {} ms, read {} ms, graded {} ms, proposals {} ms",
        match origin {
            Some(Origin::Repo) => "repo",
            Some(Origin::Compiled) => "compiled",
            Some(Origin::Imported) => "imported",
            None => "all",
        },
        if proposed_only { ", proposed" } else { "" },
        skills.len(),
        all.len(),
        read_sessions.as_millis(),
        (read - read_sessions).as_millis(),
        (tallied - read).as_millis(),
        (t.elapsed() - tallied).as_millis()
    );
    Ok(skills
        .iter()
        .zip(&graded)
        .zip(&proposals)
        .map(|((s, (g, _)), p)| {
            let mut v = row(s, g, p);
            if s.origin == Origin::Imported {
                v["share"] = json!(shared_with(session, s));
            }
            if s.origin == Origin::Repo
                && let Some(h) = hidden.iter().find(|h| {
                    twin_key(&h.name) == twin_key(&s.name)
                        && s.repo.as_ref().is_some_and(|r| h.twin_repos.contains(r))
                })
            {
                v["imported_copy"] = json!(h.key);
            }
            v
        })
        .collect())
}

/// The proposal key of the skill kept under `key`, as [`proposal_key`] has it.
fn proposal_key_of(key: &str) -> Option<String> {
    if let Some(rest) = key.strip_prefix(PREFIX) {
        return Some(format!("{PROPOSALS}repo/{rest}"));
    }
    if let Some(name) = key.strip_prefix(IMPORTED) {
        return Some(format!("{PROPOSALS}imported/{name}"));
    }
    let slug = key.strip_prefix(crate::compile::SKILLS)?;
    Some(format!("{PROPOSALS}compiled/{slug}"))
}

/// A skill's proposal key.
pub fn proposal_key(skill: &Skill) -> String {
    match skill.origin {
        Origin::Repo => format!(
            "{PROPOSALS}repo/{}",
            skill.key.strip_prefix(PREFIX).unwrap_or(&skill.key)
        ),
        Origin::Imported => format!(
            "{PROPOSALS}imported/{}",
            skill.key.strip_prefix(IMPORTED).unwrap_or(&skill.key)
        ),
        Origin::Compiled => format!("{PROPOSALS}compiled/{}", skill.name),
    }
}

/// The keys of the proposals there are: a skill with none isn't read for one.
pub fn proposed(session: &Session) -> std::collections::HashSet<String> {
    session.engine_documents(PROPOSALS).into_iter().collect()
}

/// [`proposal`] for each of `skills`, in order, read only where there is one, several at a time.
pub async fn proposals(
    session: &Session,
    store: &Store,
    skills: &[Skill],
) -> Result<Vec<Option<Value>>> {
    use futures::StreamExt;
    let there = proposed(session);
    let reads: Vec<futures::future::BoxFuture<'_, Result<Option<Value>>>> = skills
        .iter()
        .map(|s| {
            let there = there.contains(&proposal_key(s));
            Box::pin(async move {
                match there {
                    true => proposal(session, store, s).await,
                    false => Ok(None),
                }
            }) as futures::future::BoxFuture<'_, _>
        })
        .collect();
    let read: Vec<Result<Option<Value>>> = futures::stream::iter(reads)
        .buffered(READS_AT_ONCE)
        .collect()
        .await;
    read.into_iter().collect()
}

/// The newest proposal for `skill`, which the caller found readable, as written, with when it was made and whether
/// the skill changed since (`stale`): none while anything it rests on is gone (retracted, forgotten, erased).
pub async fn proposal(session: &Session, store: &Store, skill: &Skill) -> Result<Option<Value>> {
    // The engine's own document, read as the engine reads its own: no reader is asked (none may read it).
    let Some(body) = session.engine_document(store, &proposal_key(skill)).await? else {
        return Ok(None);
    };
    let Ok(mut v) = serde_json::from_slice::<Value>(&body) else {
        return Ok(None);
    };
    let rests_on: Vec<&str> = v["rests_on"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if rests_on.is_empty() || rests_on.iter().any(|e| session.vis().is_gone(e)) {
        return Ok(None);
    }
    v["stale"] = json!(v["skill_episode"].as_str() != Some(skill.episode_id.as_str()));
    shown(&mut v);
    Ok(Some(v))
}

/// Whether the dream revises `skill` now, given the sessions that used it (newest first), its votes and its last
/// proposal: only on evidence since it was last read for one (`passed_at`, else when it was proposed):
/// [`ENOUGH_USES`] new sessions, a new one that failed, more votes against it than the last revision read, or the
/// skill changed since (with a use).
pub fn due(used: &[&Logged], g: &Graded, last: Option<&Value>, now: i64) -> bool {
    if used.is_empty() {
        return false;
    }
    let Some(last) = last else {
        // Never reviewed: once it has evidence of either kind.
        return used.len() >= ENOUGH_USES
            || g.failed > 0
            || g.feedback.negative + g.feedback.very_negative > 0;
    };
    let _ = now;
    let at = last["passed_at"]
        .as_i64()
        .or(last["proposed_at"].as_i64())
        .unwrap_or(0);
    let new: Vec<&Logged> = used.iter().copied().filter(|l| l.asked_at > at).collect();
    let against = (g.feedback.negative + g.feedback.very_negative) as u64;
    new.len() >= ENOUGH_USES
        || new
            .iter()
            .any(|l| crate::sessions::checked_outcome(l) == Some(false))
        || against > last["evidence"]["negative"].as_u64().unwrap_or(0)
        || last["stale"] == true
}

/// What follows the line where `skill` was first loaded (a repository's or an imported one's) or served (a compiled
/// one's: from the first advice asked for) in `transcript`.
pub(crate) fn after_use_all<'a>(transcript: &'a str, skill: &Skill) -> Option<&'a str> {
    let at = |l: &str| match skill.origin {
        Origin::Repo | Origin::Imported => {
            skill_called(l).is_some_and(|u| same_skill(&u, &skill.name))
        }
        Origin::Compiled => l.contains("get_advice") || l.contains(&skill.name),
    };
    let mut from = 0;
    for l in transcript.split_inclusive('\n') {
        from += l.len();
        if at(l) {
            return Some(&transcript[from..]);
        }
    }
    None
}

/// Revise `skill` now, as the nightly dream does ([`crate::skill_dream::revise`]): an admin's review. `excerpts`:
/// whether what happened after the skill was loaded in each session is read too (only where the scope learns advice
/// from its sessions).
pub async fn review(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    cx: &crate::extract::Extractor,
    skill: &Skill,
    all: &[Arc<Logged>],
    excerpts: bool,
) -> Result<Value> {
    crate::skill_dream::revise(store, scope, who, cx, skill, all, excerpts, false).await
}

/// `skills` as agents are served them: an imported skill whose revision the dream applied ([`crate::skill_dream`]) is
/// its revised text, while that revision stands: made from the version read now, not undone, and every session it
/// rests on still there ([`proposal`]). Its `episode_id` then names the revision too, so a client that holds the
/// imported version alone reads the revised one. Others are as they are.
pub async fn with_revisions(
    session: &Session,
    store: &Store,
    skills: Vec<Skill>,
) -> Result<Vec<Skill>> {
    let there = proposed(session);
    let mut out = Vec::with_capacity(skills.len());
    for mut s in skills {
        if s.origin == Origin::Imported
            && there.contains(&proposal_key(&s))
            && let Some(p) = proposal(session, store, &s).await?
            && let Some(md) = applied(&p)
        {
            s.body = md.to_string();
            s.episode_id = format!(
                "{}+{}",
                s.episode_id,
                p["proposed_at"].as_i64().unwrap_or(0)
            );
        }
        out.push(s);
    }
    Ok(out)
}

/// The revised text proposal `p` (as [`proposal`] serves it) applies: a revision the dream applied, made from the
/// version read now, not undone.
pub fn applied(p: &Value) -> Option<&str> {
    (p["verdict"] == "revise"
        && p["applied"].is_object()
        && p["undone"].is_null()
        && p["stale"] == false)
        .then(|| p["skill_md"].as_str())
        .flatten()
        .filter(|md| !md.trim().is_empty())
}

/// An admin undoes an imported skill's applied revision: it is served as imported again, its ledger is cleared, and
/// what it said joins the revisions rejected, which every later revision is shown ([`crate::skill_dream`]). Answers
/// the proposal as `get` serves it.
pub async fn undo(store: &Store, scope: &Scope, who: &Principal, skill: &Skill) -> Result<Value> {
    let refuse = |m: String| -> anyhow::Error { Refused(m).into() };
    if skill.origin != Origin::Imported {
        return Err(refuse(format!(
            "{} isn't an imported skill: a repository's revision is undone by closing its pull request",
            skill.key
        )));
    }
    let Some(mut p) = current(store, scope, skill).await? else {
        return Err(refuse(format!("{} has no revision", skill.key)));
    };
    if !p["applied"].is_object() || !p["undone"].is_null() {
        return Err(refuse(format!("{} has no revision applied", skill.key)));
    }
    // Every rule and amendment the revision held is rejected, not only what its last pass changed, with the
    // sessions they rest on (they go with them).
    let ledger = &p["ledger"];
    let rules: Vec<Value> = ledger["rules"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["status"] != "refuted")
        .filter_map(|r| r["text"].as_str())
        .chain(
            ledger["amends"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| a["new"].as_str()),
        )
        .map(|t| json!(cut(t, 400)))
        .collect();
    let mut rejected = p["rejected"].as_array().cloned().unwrap_or_default();
    rejected.push(json!({
        "summary": p["summary"], "changes": p["changes"], "rules": rules, "reason": "undone by an admin",
        "rests_on": p["rests_on"],
    }));
    let from = rejected.len().saturating_sub(MAX_REJECTED);
    p["rejected"] = json!(rejected[from..]);
    p["undone"] = json!({"by": who.user(), "at": now_micros()});
    // Later revisions wait for an admin to apply them ([`approve`]): the dream doesn't serve again by itself what
    // an admin took away.
    p["held"] = p["undone"].clone();
    p["ledger"] = Value::Null;
    keep(store, scope, skill, &p).await?;
    shown(&mut p);
    p["stale"] = json!(false);
    Ok(p)
}

/// `p` as it is served: without the episodes it rests on (its own, its ledger's, its rejected revisions' and its
/// pull request's), which are the engine's to check.
pub fn shown(p: &mut Value) {
    // Read with `pointer_mut`: indexing a missing field mutably would add it.
    p.as_object_mut().map(|o| o.remove("rests_on"));
    for list in ["/ledger/rules", "/ledger/amends", "/rejected"] {
        for v in p
            .pointer_mut(list)
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            v.as_object_mut().map(|o| o.remove("rests_on"));
        }
    }
    if let Some(o) = p.pointer_mut("/pr/holds").and_then(Value::as_object_mut) {
        o.remove("rests_on");
    }
}

/// A request about a skill that can't be met, said back to its caller as is.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Writes `proposal` as the newest version of `skill`'s proposal: the engine's own record, kept for it alone.
pub(crate) async fn keep(
    store: &Store,
    scope: &Scope,
    skill: &Skill,
    proposal: &Value,
) -> Result<()> {
    // What it rests on covers what it keeps of earlier revisions too (the rejected ones, the one its pull request
    // holds): their words were drawn from their sessions, so they go with them.
    let mut proposal = proposal.clone();
    let ids = |v: &Value| -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    };
    let mut on: std::collections::BTreeSet<String> =
        ids(&proposal["rests_on"]).into_iter().collect();
    for earlier in proposal["rejected"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(std::iter::once(&proposal["pr"]["holds"]))
    {
        on.extend(ids(&earlier["rests_on"]));
    }
    proposal["rests_on"] = json!(on.into_iter().collect::<Vec<_>>());
    let proposal = &proposal;
    let keeper = format!("user:{KEEPER}");
    let mut ep = Episode::sourced(REVIEW_SOURCE, &serde_json::to_vec(proposal)?, &[&keeper])
        .version_of(&proposal_key(skill))
        .without_text_index();
    ep.occurred_at = now_micros();
    store
        .commit_derived(scope, "skill-review", &[ep], &[], &[], &[])
        .await?;
    Ok(())
}

/// `skill`'s newest proposal as kept (what it rests on included), whether or not everything it rests on is there,
/// with the episodes it rests on that are gone: what a revision salvages ([`crate::skill_dream`]), never served.
pub(crate) async fn kept(
    store: &Store,
    scope: &Scope,
    skill: &Skill,
) -> Result<Option<(Value, std::collections::BTreeSet<String>)>> {
    let session = store.pin(scope, crate::MAIN).await?;
    let Some(body) = session.engine_document(store, &proposal_key(skill)).await? else {
        return Ok(None);
    };
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return Ok(None);
    };
    let gone = v["rests_on"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|e| session.vis().is_gone(e))
        .map(str::to_string)
        .collect();
    Ok(Some((v, gone)))
}

/// `skill`'s newest proposal as kept (what it rests on included), while everything it rests on is there.
pub(crate) async fn current(store: &Store, scope: &Scope, skill: &Skill) -> Result<Option<Value>> {
    let session = store.pin(scope, crate::MAIN).await?;
    let Some(body) = session.engine_document(store, &proposal_key(skill)).await? else {
        return Ok(None);
    };
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return Ok(None);
    };
    let there = v["rests_on"].as_array().is_some_and(|a| {
        !a.is_empty()
            && a.iter()
                .filter_map(Value::as_str)
                .all(|e| !session.vis().is_gone(e))
    });
    Ok(there.then_some(v))
}

/// The newest proposal for a repository's `skill`, as it is kept, if it proposes a revision of the version read
/// now: what a pull request may be opened for.
async fn current_revision(store: &Store, scope: &Scope, skill: &Skill) -> Result<Value> {
    let refuse = |m: String| -> anyhow::Error { Refused(m).into() };
    if skill.origin != Origin::Repo {
        return Err(refuse(format!(
            "{} isn't a repository's: only a repository's skill takes a pull request",
            skill.key
        )));
    }
    let Some(p) = current(store, scope, skill).await? else {
        return Err(refuse(format!("{} has no proposal", skill.key)));
    };
    revises(skill, &p).map_err(refuse)?;
    Ok(p)
}

/// Whether proposal `p` revises the version of `skill` read now: why not, otherwise.
fn revises(skill: &Skill, p: &Value) -> std::result::Result<(), String> {
    if p["verdict"] != "revise" || !p["skill_md"].is_string() {
        return Err(format!("{}'s newest review proposes no change", skill.key));
    }
    if p["skill_episode"].as_str() != Some(skill.episode_id.as_str()) {
        return Err(format!(
            "{} changed since its proposal: review it again first",
            skill.key
        ));
    }
    Ok(())
}

/// An admin approves `skill`'s proposed revision: a repository's for a pull request, kept on the proposal
/// (`approved`), which the org's connector then opens (or updates, while one is open); an imported one's is applied
/// ([`apply`]). Answers the proposal as `get` serves it.
pub async fn approve(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    skill: &Skill,
) -> Result<Value> {
    if skill.origin == Origin::Imported {
        return apply(store, scope, who, skill).await;
    }
    let mut p = current_revision(store, scope, skill).await?;
    p["approved"] = json!({"by": who.user(), "at": now_micros()});
    keep(store, scope, skill, &p).await?;
    shown(&mut p);
    p["stale"] = json!(false);
    Ok(p)
}

/// An admin applies an imported skill's revision the dream holds (one made after an undo) or one undone: it is
/// served revised at once, and later revisions are applied by the dream again.
async fn apply(store: &Store, scope: &Scope, who: &Principal, skill: &Skill) -> Result<Value> {
    let refuse = |m: String| -> anyhow::Error { Refused(m).into() };
    let Some(mut p) = current(store, scope, skill).await? else {
        return Err(refuse(format!("{} has no revision", skill.key)));
    };
    if p["verdict"] != "revise" || p["skill_md"].as_str().is_none_or(|md| md.trim().is_empty()) {
        return Err(refuse(format!("{} has no revision to apply", skill.key)));
    }
    if p["skill_episode"].as_str() != Some(skill.episode_id.as_str()) {
        return Err(refuse(format!(
            "{} changed since its revision was made: the next pass revises the new version",
            skill.key
        )));
    }
    if p["applied"].is_object() && p["undone"].is_null() {
        return Err(refuse(format!(
            "{}'s revision is applied already",
            skill.key
        )));
    }
    p["applied"] = json!({"by": who.user(), "at": now_micros()});
    if let Some(o) = p.as_object_mut() {
        o.remove("undone");
        o.remove("held");
    }
    keep(store, scope, skill, &p).await?;
    shown(&mut p);
    p["stale"] = json!(false);
    Ok(p)
}

/// Rejected revisions a proposal remembers, newest last.
const MAX_REJECTED: usize = 5;

/// What the org's connector reports of `skill`'s pull request: opened (`open`, with its number, address and
/// branch), `merged`, or `closed` unmerged (a rejection, with the reviewers' reason when they gave one: the next
/// review is told of it). Kept on the newest proposal.
pub async fn pr_reported(store: &Store, scope: &Scope, skill: &Skill, pr: &Value) -> Result<Value> {
    let Some(mut p) = current(store, scope, skill).await? else {
        return Err(Refused(format!("{} has no proposal", skill.key)).into());
    };
    let state = pr["state"].as_str().unwrap_or_default();
    if !matches!(state, "open" | "merged" | "closed") {
        return Err(Refused("pr.state is open, merged or closed".into()).into());
    }
    let mut kept = json!({
        "number": pr["number"], "url": pr["url"], "branch": pr["branch"], "state": state,
        "at": now_micros(),
    });
    if let Some(r) = pr["reason"].as_str().filter(|r| !r.trim().is_empty()) {
        kept["reason"] = json!(cut(r.trim(), 1000));
    }
    // Which revision the pull request holds: the one the connector wrote to it (`revision`, its `proposed_at`), not
    // whichever proposal is newest when it closes, since a newer one may never have been written to it. Its summary
    // and changes are kept with it, for a rejection to name what was rejected.
    let before = &p["pr"];
    let holds = match pr["revision"].as_i64() {
        Some(r) if p["proposed_at"].as_i64() == Some(r) => {
            json!({"proposed_at": r, "summary": p["summary"], "changes": p["changes"], "rests_on": p["rests_on"]})
        }
        Some(r) if before["holds"]["proposed_at"].as_i64() == Some(r) => before["holds"].clone(),
        Some(r) => json!({"proposed_at": r}),
        None => before["holds"].clone(),
    };
    if !holds.is_null() {
        kept["holds"] = holds;
    }
    // The branch's head as the connector left it: a different one next time is someone else's commit, kept.
    let head = match pr["head"].as_str() {
        Some(h) => json!(cut(h, 64)),
        None => before["head"].clone(),
    };
    if !head.is_null() {
        kept["head"] = head;
    }
    if state == "closed" {
        let mut rejected = p["rejected"].as_array().cloned().unwrap_or_default();
        let what = match kept["holds"].is_object() {
            true => &kept["holds"],
            false => &p,
        };
        rejected.push(json!({
            "summary": what["summary"], "changes": what["changes"], "reason": kept["reason"], "pr": kept["url"],
            "rests_on": what["rests_on"],
        }));
        let from = rejected.len().saturating_sub(MAX_REJECTED);
        p["rejected"] = json!(rejected[from..]);
    }
    p["pr"] = kept;
    keep(store, scope, skill, &p).await?;
    Ok(p["pr"].clone())
}

/// For the org's connector, which opens the pull requests: every repository skill's newest proposal that revises
/// the version read now (approved by an admin, or not yet, for an org that opens them on its own), with its
/// revised text and the pull request it has; and each made from an older version whose pull request is still open
/// (`stale`, as is one whose newest review proposes no change: no pull request is opened or updated for it, but
/// what came of it is kept). Read as the engine: the connector reads no memory.
///
/// Read from one state of main as it is now (not one served while the next is built, so a proposal resting on
/// what was just taken away is never listed): the skills that have a proposal, from their summaries, and their
/// proposals several at a time. Each skill pinned main and read its proposal on its own, twice for one that revises
/// nothing: seconds for every call, and the connector calls once per repository at the same time.
pub async fn for_connector(store: &Store, scope: &Scope) -> Result<Vec<Value>> {
    let who = engine();
    let session = store.pin(scope, crate::MAIN).await?;
    let skills = listed(&session, store, &who, Some(Origin::Repo), true).await?;
    let found = proposals(&session, store, &skills).await?;
    let mut out = vec![];
    for (skill, p) in skills.iter().zip(found) {
        // A revision of the version read now, to open a pull request for; or one made from an older version whose
        // pull request is still open (its merge is what changed the skill, say), for what came of it to be said.
        let Some(p) = p else {
            continue;
        };
        let stale = match revises(skill, &p) {
            Ok(()) => false,
            Err(_) if p["pr"]["state"] == "open" => true,
            Err(_) => continue,
        };
        out.push(json!({
            "skill_key": skill.key, "repo": skill.repo, "path": skill.path, "name": skill.name,
            "proposed_at": p["proposed_at"], "approved": p["approved"], "pr": p["pr"],
            "summary": p["summary"], "changes": p["changes"], "evidence": p["evidence"],
            "skill_md": p["skill_md"], "stale": stale,
        }));
    }
    Ok(out)
}

/// The name a skill is imported under, from its file: its frontmatter's `name`, else its folder's
/// (`<name>/SKILL.md`), else the file's own (`<name>.md`). Lowercase letters, digits, `-`, `_` and `.`, at most 64,
/// as coding agents name skills; anything else in it is a `-`.
pub fn import_name(path: &str, body: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    let path = path.trim_matches('/');
    let file = path.rsplit('/').next().unwrap_or(path);
    let named = frontmatter(body).0.or_else(|| {
        if file.eq_ignore_ascii_case("SKILL.md") {
            path.rsplit('/').nth(1).map(String::from)
        } else {
            file.strip_suffix(".md")
                .or_else(|| file.strip_suffix(".MD"))
                .map(String::from)
        }
    })?;
    let mut name = String::new();
    for c in named.trim().to_lowercase().chars() {
        let c = match c {
            'a'..='z' | '0'..='9' | '-' | '_' | '.' => c,
            _ => '-',
        };
        if !(c == '-' && name.ends_with('-')) {
            name.push(c);
        }
    }
    let name = name.trim_matches(|c| c == '-' || c == '.').to_string();
    (!name.is_empty() && name.len() <= 64).then_some(name)
}

/// The imported skills `who` may read, each in full: what a person's coding agent is given to load (the client
/// writes them where it loads skills from) and the `skills` tool serves.
///
/// Every Claude Code session's start asks for them, so they are read from the caller's pinned visibility state alone
/// once each version was read: which version of each skill they read is worked out for them on every call
/// ([`crate::Vis::version_at`]), and only that version's text is served, from [`HELD_IMPORTED`] when it was read
/// before. No storage read when nothing changed.
pub async fn imported(session: &Session, store: &Store, who: &Principal) -> Result<Vec<Skill>> {
    use futures::StreamExt;
    // Every one, a repository skill's twin too: a repository's skill is on disk only in a checkout of it, and the copy
    // is what the agent loads everywhere else (a session in the repository counts toward the repository's alone). So
    // neither the repositories' skills (twins) nor their state (archived) is read: they change nothing served here.
    let ns = session.scope().namespace();
    // Read before any body is: what was taken away while bodies are read is never kept.
    let mark = held_mark(&ns);
    let vis = session.vis();
    let seen: Vec<(String, String, i64)> = session
        .documents(who, IMPORTED, None)
        .into_iter()
        .filter(|k| !crate::compile::is_index(k))
        .filter_map(|k| {
            let (t, id) = vis.version_at(&k, who, None)?;
            let id = id.to_string();
            Some((k, id, t))
        })
        .collect();
    let mut out = vec![];
    let mut missing = vec![];
    {
        let mut held = HELD_IMPORTED.lock().unwrap();
        held.settle(&ns, mark, vis);
        for (key, id, t) in seen {
            match held.skills.get(&(ns.clone(), key.clone(), id.clone())) {
                Some(s) => out.push(s.clone()),
                None => missing.push((key, id, t)),
            }
        }
    }
    if !missing.is_empty() {
        let read: Vec<Result<Option<Skill>>> =
            futures::stream::iter(missing.into_iter().map(|(key, id, t)| async move {
                Ok(match session.episode_body(store, who, &id).await? {
                    Some(body) => Skill::of(&key, id, t, &body),
                    None => None,
                })
            }))
            .buffered(READS_AT_ONCE)
            .collect()
            .await;
        let read: Vec<Skill> = read
            .into_iter()
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect();
        let mut held = HELD_IMPORTED.lock().unwrap();
        // Kept only while nothing was taken away since the mark: else the next call reads them again.
        if held.marks.get(&ns) == Some(&mark) && held_mark(&ns) == mark {
            for s in &read {
                held.keep(&ns, s.clone());
            }
        }
        out.extend(read);
    }
    out.sort_by(|a, b| (&a.name, &a.key).cmp(&(&b.name, &b.key)));
    // One a name: what the client writes is a folder a name.
    Ok(mine_first(out, who))
}

/// Each imported skill version read for [`imported`], text and all, by scope namespace, document key and episode: a
/// version's text never changes, so it is read from storage once. One is served only to a caller whose visibility
/// gives them that version ([`crate::Vis::version_at`], worked out on each call), so a caller is never served a
/// version they don't read, whoever's call read it first. A version gone from its scope (retracted, superseded,
/// erased or forgotten: [`crate::Vis::is_gone`]) goes at that scope's next call, and every version of a scope goes once
/// it lost anything ([`crate::losses`]) or this server changed its imported skills ([`crate::kept_answers::changed`]).
static HELD_IMPORTED: std::sync::LazyLock<std::sync::Mutex<HeldImported>> =
    std::sync::LazyLock::new(Default::default);

/// Most text [`HELD_IMPORTED`] holds, every scope's together: past it, all of it is read again.
const MAX_HELD_IMPORTED_BYTES: usize = 4 << 20;

#[derive(Default)]
struct HeldImported {
    skills: std::collections::HashMap<(String, String, String), Skill>,
    /// Each scope's [`held_mark`] its versions were read under.
    marks: std::collections::HashMap<String, (u64, u64)>,
    bytes: usize,
}

/// What, moved, drops a scope's held versions: its loss count and this server's changes to its imported skills.
fn held_mark(ns: &str) -> (u64, u64) {
    (crate::losses(ns), crate::kept_answers::generation(ns))
}

impl HeldImported {
    /// Scope `ns`'s versions as of `mark` and `vis`: all of them dropped when the mark moved, and those gone from it.
    fn settle(&mut self, ns: &str, mark: (u64, u64), vis: &crate::Vis) {
        let moved = self.marks.get(ns) != Some(&mark);
        let mut freed = 0;
        self.skills.retain(|(n, _, id), s| {
            let keep = n != ns || (!moved && !vis.is_gone(id));
            if !keep {
                freed += s.body.len();
            }
            keep
        });
        self.bytes -= freed;
        self.marks.insert(ns.to_string(), mark);
    }

    fn keep(&mut self, ns: &str, skill: Skill) {
        let size = skill.body.len();
        if size > MAX_HELD_IMPORTED_BYTES {
            return;
        }
        if self.bytes + size > MAX_HELD_IMPORTED_BYTES {
            self.skills.clear();
            self.bytes = 0;
        }
        let id = (ns.to_string(), skill.key.clone(), skill.episode_id.clone());
        if let Some(was) = self.skills.insert(id, skill) {
            self.bytes -= was.body.len();
        }
        self.bytes += size;
    }
}

/// Every version of document `key`, whoever may read it, newest first.
fn versions_of(session: &Session, key: &str) -> Vec<String> {
    session
        .vis()
        .document_versions(key)
        .into_iter()
        .find(|(k, _)| *k == key)
        .map(|(_, ids)| ids.into_iter().map(str::to_string).collect())
        .unwrap_or_default()
}

/// Of the imported skills of one name `who` reads, one: their own first ([`own_key`]), then one kept under
/// `imported-skills/<name>`, then another person's they were shared. A person's own skill is never refused for a
/// name another's has, so they may read both.
fn mine_first(skills: Vec<Skill>, who: &Principal) -> Vec<Skill> {
    let me = crate::auth::norm_id(who.user());
    let rank = |s: &Skill| match &s.owner {
        Some(o) if *o == me => 0,
        None => 1,
        Some(_) => 2,
    };
    let mut best: BTreeMap<String, Skill> = BTreeMap::new();
    for s in skills {
        let name = s.name.to_ascii_lowercase();
        match best.get(&name) {
            Some(b) if rank(b) <= rank(&s) => {}
            _ => {
                best.insert(name, s);
            }
        }
    }
    best.into_values().collect()
}

/// An imported skill's text as an agent loads it: its frontmatter names it by its key's name (what Claude Code
/// loads a skill by, lowercase with `-`) and says when it applies (its `description`, else its first line), the
/// rest as it was imported.
pub fn as_loaded(skill: &Skill) -> String {
    let body = skill.body.as_str();
    // The frontmatter's own lines, and what follows it.
    let (head, rest): (Vec<&str>, &str) = match body
        .strip_prefix("---\n")
        .or_else(|| body.strip_prefix("---\r\n"))
    {
        Some(after) => match after.find("\n---") {
            Some(end) => (after[..end].lines().collect(), &after[end + 1..]),
            None => (vec![], body),
        },
        None => (vec![], body),
    };
    let rest = if head.is_empty() && !body.starts_with("---") {
        body
    } else if head.is_empty() {
        rest
    } else {
        // Past the closing `---` line.
        rest.split_once('\n').map_or("", |(_, r)| r)
    };
    let key = |l: &str| l.split_once(':').map(|(k, _)| k.trim().to_string());
    let mut lines: Vec<String> = vec![format!("name: {}", skill.name)];
    lines.extend(
        head.iter()
            .filter(|l| key(l).as_deref() != Some("name"))
            .map(|l| l.to_string()),
    );
    if !head
        .iter()
        .any(|l| key(l).as_deref() == Some("description"))
    {
        let first = rest
            .lines()
            .map(|l| l.trim().trim_start_matches('#').trim())
            .find(|l| !l.is_empty())
            .unwrap_or(&skill.name)
            .to_string();
        lines.push(format!(
            "description: {}",
            skill
                .description
                .clone()
                .unwrap_or(first)
                .replace('\n', " ")
        ));
    }
    format!("---\n{}\n---\n{rest}", lines.join("\n"))
}

/// What an import does with a file whose skill the memory has already as another kind: a connected repository's, or
/// one it compiled, that the importer reads (one they don't read is never named to them).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnDuplicate {
    /// Refused, naming the skill there: the importer uses that one (its uses, votes and revisions are already that
    /// skill's), or imports a copy anyway.
    Skip,
    /// Imported all the same, said beside it (`duplicates`): two skills of one name, each graded and revised alone.
    Import,
}

/// Imports `files` (each a `SKILL.md`'s path where it was, and its text) by `who`, who reads `scope` (`admin` when they
/// are an admin of it), read by whom `share` says ([`Share`]): each the newest version of its key, unless it is the
/// version there already. Answers what became of each: `imported` (new), `updated` (a new version, or the same one
/// now read by whom `share` says), `unchanged`, and `refused` with why. Nothing is written where nothing is new.
///
/// **Its key.** The org's `imported-skills/<name>` where the newest version there is `who`'s, or nothing is there and
/// the skill is shared with the org, or an admin shares the one there with the org again; else `who`'s own key
/// ([`own_key`]), which no one else's skill shares. Who reads it is set on every version under its key at once,
/// whoever wrote it, so a skill shared more narrowly than before is gone at once from whoever no longer reads it.
///
/// **Its name.** A skill shared (with a group, or the org) is refused where `who` reads another person's imported
/// skill of that name: a member's import reaches everyone's agents, so it never stands beside or replaces another's
/// (an admin updates one kept under `imported-skills/<name>`). A skill kept to oneself is never refused for a name: no
/// one else reads it, and for its importer it comes before another's of its name ([`mine_first`]). A skill the memory
/// has already as another kind is refused, naming it, unless `on_duplicate` says to import it anyway ([`OnDuplicate`]).
pub async fn import(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    admin: bool,
    files: &[(String, String)],
    on_duplicate: OnDuplicate,
    share: &Share,
) -> Result<Value> {
    if files.is_empty() || files.len() > MAX_IMPORT {
        return Err(Refused(format!(
            "an import takes 1 to {MAX_IMPORT} skills at a time, not {}",
            files.len()
        ))
        .into());
    }
    // A group is shared with by its members (an admin, with any).
    if let Share::Group(g) = share
        && !admin
        && !who.can_see(&[format!("group:{g}")])
    {
        return Err(Refused(format!(
            "you aren't in group {g}: a skill is shared with a group of yours"
        ))
        .into());
    }
    let user = who.user().to_string();
    // A server that doesn't identify its callers serves them all as one, who reads all of it: there is no one to keep
    // a skill from, and no id to keep it for, so it is the scope's.
    let share = match crate::auth::is_user_id(&user) {
        true => share,
        false => &Share::Org,
    };
    let acl = share.acl(&user);
    let session = store.pin(scope, crate::MAIN).await?;
    let now = now_micros();
    // The skills of other kinds the importer reads, by the name an import is compared by, and the imported ones.
    let mut there: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut imported_there: BTreeMap<String, Vec<Skill>> = BTreeMap::new();
    for s in listed(&session, store, who, None, false).await? {
        if s.origin != Origin::Imported {
            there.entry(twin_key(&s.name)).or_default().push(json!({
                "key": s.key, "origin": s.origin, "name": s.name, "repo": s.repo, "path": s.path,
            }));
        } else {
            imported_there
                .entry(s.name.to_ascii_lowercase())
                .or_default()
                .push(s);
        }
    }
    let mine = format!("{IMPORT_SOURCE}{user}:");
    // Who imported a version is read as the engine: whether a key is someone's is never told to the caller.
    let everything = Principal::from_parts("skill-import".into(), vec![]).reading_all();
    let mut duplicates = vec![];
    let (mut imported, mut updated, mut unchanged, mut refused) = (vec![], vec![], vec![], vec![]);
    let mut seen = BTreeSet::new();
    let mut eps = vec![];
    // Each skill's versions there before, and what it was reported as, for who reads them to be set once its new
    // version is written.
    let mut keys: Vec<(Vec<String>, Value, bool)> = vec![];
    for (path, body) in files {
        let refuse = |why: &str| json!({"path": path, "why": why});
        if body.trim().is_empty() {
            refused.push(refuse("it is empty"));
            continue;
        }
        if body.len() > MAX_IMPORT_BYTES {
            refused.push(refuse(&format!(
                "it is over {} KB",
                MAX_IMPORT_BYTES / 1024
            )));
            continue;
        }
        let Some(name) = import_name(path, body) else {
            refused.push(refuse(
                "it names no skill: give it a frontmatter `name`, or keep it as <name>/SKILL.md",
            ));
            continue;
        };
        if !seen.insert(name.clone()) {
            refused.push(refuse(&format!(
                "another file in this import is the skill {name} too"
            )));
            continue;
        }
        if let Some(same) = there.get(&twin_key(&name)) {
            let said: Vec<String> = same
                .iter()
                .map(|d| match (d["repo"].as_str(), d["path"].as_str()) {
                    (Some(r), Some(p)) => format!("{r}'s {p}"),
                    _ => format!("the compiled skill {}", d["name"].as_str().unwrap_or("")),
                })
                .collect();
            match on_duplicate {
                OnDuplicate::Skip => {
                    refused.push(json!({
                        "path": path, "name": name, "duplicate_of": same,
                        "why": format!(
                            "{name} is already a skill here ({}): use that one, or import a copy anyway",
                            said.join(", ")
                        ),
                    }));
                    continue;
                }
                OnDuplicate::Import => {
                    duplicates.push(json!({"path": path, "name": name, "duplicate_of": same}))
                }
            }
        }
        // Its key. The org's `imported-skills/<name>` where it is the importer's (whoever reads it now), or free and
        // the skill is shared with the org, or an admin shares one there with the org again; else the importer's own.
        let shared_key = format!("{IMPORTED}{name}");
        let own = own_key(&user, &name);
        let shared_by = match versions_of(&session, &shared_key).first() {
            Some(id) => Some(
                session
                    .episode_sources(store, &everything, std::slice::from_ref(id))
                    .await?
                    .remove(id)
                    .map(|(src, _)| src)
                    .unwrap_or_default(),
            ),
            None => None,
        };
        let shared_mine = shared_by.as_ref().is_some_and(|src| src.starts_with(&mine));
        let key = if shared_mine {
            shared_key.clone()
        } else if !versions_of(&session, &own).is_empty() {
            own.clone()
        } else if *share == Share::Org
            && (shared_by.is_none()
                || (admin
                    && session
                        .document(store, who, &shared_key, None)
                        .await?
                        .is_some()))
        {
            shared_key.clone()
        } else {
            own.clone()
        };
        let source = match key == own {
            true => format!("{IMPORT_SOURCE}{user}:{OWN}{name}"),
            false => format!("{IMPORT_SOURCE}{user}:{name}"),
        };
        // Another person's skill of this name the importer reads: one shared stands beside it nowhere.
        if *share != Share::Me {
            let theirs: Vec<&Skill> = imported_there
                .get(&name)
                .into_iter()
                .flatten()
                .filter(|s| s.key != key)
                .collect();
            if let Some(t) = theirs.first() {
                let by = match &t.owner {
                    Some(o) => format!("{o} shared one"),
                    None => "someone else imported one".to_string(),
                };
                refused.push(refuse(&format!(
                    "{by} named {name} already: share yours under another name, or keep it to yourself"
                )));
                continue;
            }
        }
        let current = session.document(store, who, &key, None).await?;
        let done = json!({"path": path, "name": name, "key": key, "share": share.said()});
        match current {
            Some((_, _, b)) if b == body.as_bytes() => {
                keys.push((versions_of(&session, &key), done, true));
                continue;
            }
            Some(_) => updated.push(done.clone()),
            None => imported.push(done.clone()),
        }
        let mut ep = Episode::sourced(
            &source,
            body.as_bytes(),
            &acl.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .version_of(&key);
        ep.occurred_at = now;
        eps.push(ep);
        keys.push((versions_of(&session, &key), done, false));
    }
    if !eps.is_empty() {
        store.commit(scope, who.user(), &eps, &[]).await?;
    }
    // Every version of each is read by whom `share` says, whoever wrote it: one read more narrowly than before is gone
    // from the rest at once, its earlier versions with it.
    for (before, done, same_words) in keys {
        let targets: Vec<crate::AclTarget> =
            before.into_iter().map(crate::AclTarget::Episode).collect();
        let changed = match targets.is_empty() {
            true => 0,
            false => {
                store
                    .change_acl_all(scope, who.user(), &targets, &acl)
                    .await?
            }
        };
        if same_words {
            match changed {
                0 => unchanged.push(done),
                _ => updated.push(done),
            }
        }
    }
    if !imported.is_empty() || !updated.is_empty() {
        crate::kept_answers::changed(&scope.namespace(), "skills imported");
    }
    Ok(json!({
        "imported": imported, "updated": updated, "unchanged": unchanged, "refused": refused,
        "duplicates": duplicates,
    }))
}

/// The repository skill `key` names, read as the engine (for the org's connector, which reads no memory).
pub async fn by_key(store: &Store, scope: &Scope, key: &str) -> Result<Option<Skill>> {
    if !key.starts_with(PREFIX) {
        return Ok(None);
    }
    let session = store.pin_lagging(scope, crate::MAIN).await?;
    find(&session, store, &engine(), key).await
}

/// A connected repository's skill and an imported twin of it (the same name), as one reader reads both, read whole:
/// the repository's comes first ([`Skill::twin_repos`]).
pub struct Twins {
    pub repo: Skill,
    pub imported: Skill,
    /// Whether the imported copy's text is the repository's file as it is.
    pub same: bool,
}

/// The twins `key_or_name` names (either one's key, or their name), as `who` reads both: None when it names no pair.
/// An imported skill whose name more than one repository's skill has is refused: which one it goes with is named by
/// that repository skill's key.
pub async fn twins(
    session: &Session,
    store: &Store,
    who: &Principal,
    key_or_name: &str,
) -> Result<Option<Twins>> {
    let Some(skill) = find(session, store, who, key_or_name).await? else {
        return Ok(None);
    };
    let (repo_key, imported_key) = match skill.origin {
        Origin::Compiled => return Ok(None),
        Origin::Repo => {
            let copies = listed(session, store, who, Some(Origin::Imported), false).await?;
            let Some(c) = copies.into_iter().find(|c| {
                twin_key(&c.name) == twin_key(&skill.name)
                    && skill
                        .repo
                        .as_ref()
                        .is_some_and(|r| c.twin_repos.contains(r))
            }) else {
                return Ok(None);
            };
            (skill.key.clone(), c.key)
        }
        Origin::Imported => {
            let repos: Vec<Skill> = listed(session, store, who, Some(Origin::Repo), false)
                .await?
                .into_iter()
                .filter(|r| twin_key(&r.name) == twin_key(&skill.name))
                .collect();
            match repos.as_slice() {
                [] => return Ok(None),
                [r] => (r.key.clone(), skill.key.clone()),
                many => {
                    let keys: Vec<&str> = many.iter().map(|r| r.key.as_str()).collect();
                    return Err(Refused(format!(
                        "{} is a skill in {} repositories: name the one it goes with by its key ({})",
                        skill.name,
                        many.len(),
                        keys.join(", ")
                    ))
                    .into());
                }
            }
        }
    };
    let (Some(repo), Some(imported)) = (
        find(session, store, who, &repo_key).await?,
        find(session, store, who, &imported_key).await?,
    ) else {
        return Ok(None);
    };
    let same = same_text(&repo.body, &imported.body);
    Ok(Some(Twins {
        repo,
        imported,
        same,
    }))
}

/// Retires the imported copy of a repository's skill, an admin's decision (never the engine's): each person's newest
/// vote on it moves to the repository's ([`crate::feedback::move_votes`]), and every version of it is retracted, by
/// `by`, for good. The copy goes from everyone's agents with it (the team sync), where a repository's skill loads only
/// in a checkout of the repository, which is why its page says how often it was used elsewhere first. Answers what it
/// did.
pub async fn retire_copy(store: &Store, scope: &Scope, by: &str, t: &Twins) -> Result<Value> {
    let moved = crate::feedback::move_votes(
        store,
        scope,
        &target(&t.imported),
        &target(&t.repo),
        std::slice::from_ref(&t.repo.episode_id),
    )
    .await?;
    let session = store.pin(scope, crate::MAIN).await?;
    let versions: Vec<crate::AclTarget> = session
        .vis()
        .document_versions(&t.imported.key)
        .into_iter()
        .filter(|(k, _)| *k == t.imported.key)
        .flat_map(|(_, ids)| {
            ids.into_iter()
                .map(|i| crate::AclTarget::Episode(i.to_string()))
        })
        .collect();
    let retracted = store.retract_all(scope, by, &versions).await?;
    crate::kept_answers::changed(
        &scope.namespace(),
        "an imported skill retired for its repository's",
    );
    eprintln!(
        "skills {scope}: {} retired for {} by {by}: {} versions, {moved} votes moved",
        t.imported.key,
        t.repo.key,
        retracted.len()
    );
    Ok(json!({
        "retired": t.imported.key, "kept": t.repo.key, "versions": retracted.len(), "votes_moved": moved,
    }))
}

/// Who imported `s`, an imported skill: its own key's owner, else the importer of its first version
/// (`skill-import:<who>:<name>`), as [`import`] decides whose a shared skill is.
pub async fn importer(session: &Session, store: &Store, s: &Skill) -> Result<Option<String>> {
    if s.owner.is_some() {
        return Ok(s.owner.clone());
    }
    let Some(first) = versions_of(session, &s.key).into_iter().next() else {
        return Ok(None);
    };
    let everything = Principal::from_parts("skill-import".into(), vec![]).reading_all();
    let source = session
        .episode_sources(store, &everything, std::slice::from_ref(&first))
        .await?
        .remove(&first)
        .map(|(src, _)| src)
        .unwrap_or_default();
    Ok(source
        .strip_prefix(IMPORT_SOURCE)
        .and_then(|rest| rest.rsplit_once(':'))
        .map(|(user, _)| user.to_string()))
}

/// Who reads a skill: its version's ACL.
pub fn readers(session: &Session, s: &Skill) -> Vec<String> {
    session
        .vis()
        .acls
        .get(s.episode_id.as_str())
        .cloned()
        .unwrap_or_default()
}

/// Who reads an imported skill, as an import says it (`me`, `group:<g>` or `org`): its version's ACL.
pub fn shared_with(session: &Session, s: &Skill) -> String {
    let acl = readers(session, s);
    if acl.iter().any(|a| a == "*") {
        return Share::Org.said();
    }
    match acl.iter().find_map(|a| a.strip_prefix("group:")) {
        Some(g) => Share::Group(g.to_string()).said(),
        None => Share::Me.said(),
    }
}

/// Imports an imported skill again for other readers: `import` naming the skill (its `skill`), by its importer or an
/// admin (`admin`). Its text (`body`) must be its live version's: an admin changes who reads another person's skill,
/// never what it says. Every version of it is read by whom `share` says, counted from its importer
/// (`user:<importer>` stays one of them), whoever asks; shared with more than its importer, a name another person's
/// shared skill has already is refused, as an import refuses it. Answers as an import does.
#[allow(clippy::too_many_arguments)]
pub async fn reshare(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    admin: bool,
    s: &Skill,
    importer: &str,
    body: &str,
    share: &Share,
) -> Result<Value> {
    if s.origin != Origin::Imported {
        return Err(Refused(format!(
            "{} isn't an imported skill: a repository's skill is read as its repository says",
            s.key
        ))
        .into());
    }
    // A server that doesn't identify its callers keeps every skill the scope's, as `import` does: there is no one to
    // keep one to.
    if !crate::auth::is_user_id(importer) {
        return Err(Refused(
            "this memory doesn't tell its readers apart: every skill imported here is everyone's"
                .into(),
        )
        .into());
    }
    // A group is shared with by its members (an admin, with any).
    if let Share::Group(g) = share
        && !admin
        && !who.can_see(&[format!("group:{g}")])
    {
        return Err(Refused(format!(
            "you aren't in group {g}: a skill is shared with a group of yours"
        ))
        .into());
    }
    let session = store.pin(scope, crate::MAIN).await?;
    let live = session.document(store, who, &s.key, None).await?;
    if !live.is_some_and(|(_, _, b)| b == body.as_bytes()) {
        return Err(Refused(format!(
            "{}'s text isn't its live version's: importing it for other readers changes only who reads it",
            s.key
        ))
        .into());
    }
    if *share != Share::Me {
        let everything = Principal::from_parts("skill-import".into(), vec![]).reading_all();
        let theirs = listed(&session, store, &everything, Some(Origin::Imported), false)
            .await?
            .into_iter()
            .find(|t| t.name == s.name && t.key != s.key && shared_with(&session, t) != "me");
        if let Some(t) = theirs {
            let by = t.owner.as_deref().unwrap_or("someone else");
            return Err(Refused(format!(
                "{by} shared a skill named {} already: rename yours and import it again, or keep it to yourself",
                s.name
            ))
            .into());
        }
    }
    let versions: Vec<crate::AclTarget> = versions_of(&session, &s.key)
        .into_iter()
        .map(crate::AclTarget::Episode)
        .collect();
    store
        .change_acl_all(scope, who.user(), &versions, &share.acl(importer))
        .await?;
    crate::kept_answers::changed(&scope.namespace(), "skills imported");
    eprintln!(
        "skills {scope}: {} shared with {} by {}",
        s.key,
        share.said(),
        who.user()
    );
    let done = json!({"path": format!("{}/SKILL.md", s.name), "name": s.name, "key": s.key, "share": share.said()});
    Ok(json!({
        "imported": [], "updated": [done], "unchanged": [], "refused": [], "duplicates": [],
    }))
}

/// Deletes an imported skill, every version of it, for every reader. Released, not deleted for good: the same
/// SKILL.md imported again later is a skill again (its versions' ids are their source and text).
pub async fn delete(store: &Store, scope: &Scope, by: &str, s: &Skill) -> Result<Value> {
    if s.origin != Origin::Imported {
        return Err(Refused(format!(
            "{} isn't an imported skill: a repository's skill is removed from its repository",
            s.key
        ))
        .into());
    }
    let session = store.pin(scope, crate::MAIN).await?;
    let versions: Vec<crate::AclTarget> = versions_of(&session, &s.key)
        .into_iter()
        .map(crate::AclTarget::Episode)
        .collect();
    let deleted = store.release_all(scope, by, &versions).await?;
    crate::kept_answers::changed(&scope.namespace(), "an imported skill deleted");
    eprintln!(
        "skills {scope}: {} deleted by {by}: {} versions",
        s.key,
        deleted.len()
    );
    Ok(json!({"deleted": s.key, "versions": deleted.len()}))
}

/// Merges an imported copy's text into its repository: a revision of the repository's skill whose text is the copy's,
/// proposed by `who` (an admin), which the org's connector opens as a pull request once approved, as any revision is.
/// Once it is merged the two are the same file, and the copy is the admin's to retire. Answers the proposal as `get`
/// serves it.
pub async fn merge_copy(store: &Store, scope: &Scope, who: &Principal, t: &Twins) -> Result<Value> {
    if t.same {
        return Err(Refused(format!(
            "{} is the same file as {}: nothing to merge, retire the copy instead",
            t.imported.key, t.repo.key
        ))
        .into());
    }
    let before = current(store, scope, &t.repo).await?;
    let open_pr = before
        .as_ref()
        .map(|p| p["pr"].clone())
        .filter(|pr| pr["state"] == "open");
    let rejected = before
        .as_ref()
        .and_then(|p| p["rejected"].as_array().cloned())
        .unwrap_or_default();
    let proposal = json!({
        "skill_key": t.repo.key,
        "skill_name": t.repo.name,
        "skill_episode": t.repo.episode_id,
        "origin": t.repo.origin,
        "repo": t.repo.repo,
        "path": t.repo.path,
        "verdict": "revise",
        "summary": format!(
            "The team's imported copy of {}, merged into the repository's file: its text replaces this one.",
            t.repo.name
        ),
        "changes": [format!("{} takes the text of the imported skill {}", t.repo.path.as_deref().unwrap_or("SKILL.md"), t.imported.key)],
        "skill_md": t.imported.body,
        "evidence": {},
        "model": "imported copy",
        "by": who.user(),
        "proposed_at": now_micros(),
        // Served only while both are there, and erased with either.
        "rests_on": [t.repo.episode_id, t.imported.episode_id],
        "pr": open_pr.unwrap_or(Value::Null),
        "rejected": rejected,
    });
    keep(store, scope, &t.repo, &proposal).await?;
    crate::kept_answers::changed(
        &scope.namespace(),
        "an imported copy proposed into its repository",
    );
    let mut p = proposal;
    shown(&mut p);
    p["stale"] = json!(false);
    Ok(p)
}

/// Who the engine reads as (the connector's list, a lookup by key): every skill some reader may read.
fn engine() -> Principal {
    Principal::new("memstore:skill-review", &[]).reading_all()
}

/// The JSON object in a model's reply, which may wrap it in prose or a code fence.
pub(crate) fn json_object(reply: &str) -> Option<Value> {
    let (a, b) = (reply.find('{')?, reply.rfind('}')?);
    serde_json::from_str::<Value>(reply.get(a..=b)?)
        .ok()
        .filter(Value::is_object)
}

/// At most `max` characters of `text`.
pub(crate) fn cut(text: &str, max: usize) -> &str {
    match text.char_indices().nth(max) {
        Some((i, _)) => &text[..i],
        None => text,
    }
}
