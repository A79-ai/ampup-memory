//! One purge of a team's memory at a time, and never of a team made since.
//!
//! `purge_team`, a remake of a purged name (`create_team`, `sync`) and the nightly retry all delete what is under a
//! team's name. Each first holds two things ([`TeamPurge::begin`]):
//!
//! - the **claim**, whose purge it is: a `team.purged` row in the directory with an id of its own ([`Step::Claim`]),
//!   in the compare-and-set commit that finds the team gone (or takes it out). While a claim is open no server makes
//!   the team ([`crate::people::directory::plan`]). Only its holder ends it, with a row that names the id
//!   ([`Step::Done`]), in the same commit as the team's making where it is a remake;
//! - the **lease**, whether that purge still runs: a task lease ([`Turn`]), by its heartbeat. Free, or not beating,
//!   with the claim open: the purge stopped, and the next one takes the claim over with a new id, after which the old
//!   holder can end nothing.
//!
//! What is deleted is deleted under the lease: checked before each table, and a delete under way is dropped as the
//! lease is lost ([`while_held`]), [`crate::writer::FENCE`] after its last heartbeat; no one takes it over before
//! [`crate::writer::TTL`].
//!
//! What this doesn't cover:
//! - a request the storage or the catalog received before the lease was lost and carries out after the takeover: a
//!   catalog's drop names a table, not a version of it;
//! - a server of a release before claims, which makes a team while one is open, until it is upgraded;
//! - a catalog no lease can be kept on: there a purge someone asks for goes ahead by its claim alone, one at a time
//!   on a server ([`Alone`]) but not between servers; nothing is retried, and a team is not made while a claim is open.

use std::collections::BTreeSet;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::people::directory::{Directory, Event, OPS_VERSION};
use crate::search::dropping::Unfinished;
use crate::writer::{Turn, Unavailable};
use crate::{Fenced, Scope, Store};

/// How long a purge someone asked for waits for another of the same team: longer than one that died keeps its lease.
pub const ASKED_WAIT: Duration = Duration::from_secs(75);
/// How long making a team again waits for the purge of its name.
pub const REMAKE_WAIT: Duration = Duration::from_secs(10);
/// How long the nightly retry and an import do: a purge still running is left alone.
const RETRY_WAIT: Duration = Duration::from_secs(5);
/// Purges the nightly retry takes on in a night.
pub const RETRIES_PER_NIGHT: usize = 20;

/// What a `team.purged` row says of the claim on the team's purge, in its detail. A row without one is of a release
/// before claims: a purge, with nothing to end.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    /// The purge of this id begins.
    Claim(String),
    /// It is over: nothing of the team's is left in the tables, nor in its folder where the catalog keeps one.
    Done(String),
}

impl Step {
    pub fn of(e: &Event) -> Option<Step> {
        serde_json::from_str(e.detail.as_deref()?).ok()
    }

    /// The row, at the version an engine from before purges stops at.
    fn row(&self, by: &str, org: &str, team: &str) -> Result<Event> {
        let mut e = Event::new(by, "team.purged", org)
            .team(team)
            .detail(&serde_json::to_string(self)?);
        e.version = OPS_VERSION;
        Ok(e)
    }
}

/// A team can't be made, nor purged, now: the purge of its name is still running, or stopped with no one to take it
/// over yet. Nothing changed; the same request can be made again after a wait, unless `by_hand`.
#[derive(Debug)]
pub struct StillPurging {
    pub org: String,
    pub team: String,
    /// No lease can be kept here ([`by_hand`]), so nothing takes a stopped purge over: it has to be run again.
    pub by_hand: bool,
}

impl std::fmt::Display for StillPurging {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (org, team) = (&self.org, &self.team);
        match self.by_hand {
            false => write!(
                f,
                "the memory of team {org}/{team} is still being deleted: try again in a minute"
            ),
            true => write!(
                f,
                "the purge of team {org}/{team} isn't finished, and no server here finishes a stopped one by itself: \
                 unless it is running now, run purge_team for {team} again, then make the team"
            ),
        }
    }
}

impl std::error::Error for StillPurging {}

/// A purge that ended without finishing: its team was made again while it ran. Some of what was under the name is
/// deleted, so a server drops what it holds of it, and the purge isn't to be asked for again: that would delete the
/// new team.
#[derive(Debug)]
pub struct MadeAgain {
    pub org: String,
    pub team: String,
}

impl std::fmt::Display for MadeAgain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the purge of team {}/{} is over: the team was made again while it ran. Purging it now would delete the \
             new team",
            self.org, self.team
        )
    }
}

impl std::error::Error for MadeAgain {}

/// [`crate::offboard::finish_team_purge`] of a name whose last purge isn't what ended it: the team is there, or was
/// made since and deleted keeping its memory, or was never purged. Nothing was deleted.
#[derive(Debug)]
pub struct NotPurged {
    pub org: String,
    pub team: String,
}

impl std::fmt::Display for NotPurged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "nothing was deleted: team {}/{} has been made since its last purge, or was never purged",
            self.org, self.team
        )
    }
}

impl std::error::Error for NotPurged {}

pub(crate) fn still_purging(org: &str, team: &str) -> anyhow::Error {
    StillPurging {
        org: org.into(),
        team: team.into(),
        by_hand: false,
    }
    .into()
}

/// Whether a purge that stopped has to be run again by whoever asked for it: no lease can be kept on this catalog, so
/// neither the nightly retry nor making the team again takes it over.
pub async fn by_hand(store: &Store) -> bool {
    matches!(crate::writer::beside(store, "_writer").await, Ok(None))
}

/// `e`, and where it is a [`StillPurging`], what ends the wait here ([`by_hand`]).
pub async fn explained(store: &Store, e: anyhow::Error) -> anyhow::Error {
    match e.downcast_ref::<StillPurging>() {
        Some(p) if by_hand(store).await => StillPurging {
            org: p.org.clone(),
            team: p.team.clone(),
            by_hand: true,
        }
        .into(),
        _ => e,
    }
}

/// Why an import left a team out, as its answer says it.
pub async fn left_out_why(store: &Store) -> &'static str {
    match by_hand(store).await {
        false => "its memory is still being deleted: the next import makes it and adds its members",
        true => {
            "the purge of its memory isn't finished, and no server here finishes a stopped one by itself: unless it \
             is running now, run purge_team for it again, then import again"
        }
    }
}

/// The teams this process purges with no lease ([`Alone`]).
static ALONE: LazyLock<Mutex<BTreeSet<String>>> = LazyLock::new(Default::default);

/// One purge of a team at a time in this process, where no lease can be kept.
struct Alone(String);

impl Alone {
    async fn wait(key: &str, wait: Duration) -> Option<Alone> {
        let until = tokio::time::Instant::now() + wait;
        loop {
            if ALONE.lock().unwrap().insert(key.into()) {
                return Some(Alone(key.into()));
            }
            if tokio::time::Instant::now() >= until {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

impl Drop for Alone {
    fn drop(&mut self) {
        ALONE.lock().unwrap().remove(&self.0);
    }
}

/// Who begins a purge, which says what it does without a lease and how long it waits for another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum For {
    /// `purge_team`: goes ahead by its claim alone.
    Asked,
    /// Making the team again: not over an open claim no lease says has stopped.
    Remake,
    /// As [`For::Remake`], by an import, which goes on without the team.
    Import,
    /// The nightly retry: never without a lease.
    Retry,
}

/// A purge of a team's memory under way: its claim and its lease.
pub struct TeamPurge {
    org: String,
    team: String,
    id: String,
    store: Store,
    turn: Option<Turn>,
    _alone: Option<Alone>,
}

impl TeamPurge {
    /// The team's purge, held: the lease, then the claim. `first` is asked of the directory the claim commits on, and
    /// answers the changes that go before it in the same commit (the team's delete); its refusal is this one's.
    pub async fn begin(
        store: &Store,
        by: &str,
        org: &str,
        team: &str,
        why: For,
        first: impl Fn(&Directory) -> Result<Vec<Event>>,
    ) -> Result<TeamPurge> {
        let wait = match why {
            For::Asked => ASKED_WAIT,
            For::Remake => REMAKE_WAIT,
            For::Import | For::Retry => RETRY_WAIT,
        };
        let key = format!("purge:{}", Scope::team(org, team)?);
        let deadline = chrono::Utc::now() + wait;
        let (turn, alone) = match Turn::acquire(store, &key, deadline).await {
            Ok(t) => (Some(t), None),
            Err(e) if e.is::<Unavailable>() && why != For::Retry => {
                match Alone::wait(&key, wait).await {
                    Some(a) => (None, Some(a)),
                    None => return Err(still_purging(org, team)),
                }
            }
            Err(e) if e.is::<Unavailable>() || e.is::<Fenced>() => return Err(e),
            Err(e) => {
                return Err(e.context(StillPurging {
                    org: org.into(),
                    team: team.into(),
                    by_hand: false,
                }));
            }
        };
        let held = TeamPurge {
            org: org.into(),
            team: team.into(),
            id: uuid::Uuid::new_v4().simple().to_string(),
            store: match &turn {
                Some(t) => t.store(store),
                None => store.clone(),
            },
            turn,
            _alone: alone,
        };
        let leased = held.turn.is_some();
        let claimed = held
            .store
            .append_directory_with(|dir| {
                let open = dir
                    .orgs
                    .get(org)
                    .is_some_and(|o| o.purge_of(team).is_some());
                if open && !leased && why != For::Asked {
                    return Err(still_purging(org, team));
                }
                let mut rows = first(dir)?;
                let there = dir
                    .orgs
                    .get(org)
                    .is_some_and(|o| o.teams.contains_key(team));
                let goes = rows
                    .iter()
                    .any(|e| e.op == "team.delete" && e.team.as_deref() == Some(team));
                // Never a claim on a team that is there.
                if there && !goes {
                    return Err(still_purging(org, team));
                }
                held.store.check_fence()?;
                rows.push(Step::Claim(held.id.clone()).row(by, org, team)?);
                Ok(rows)
            })
            .await;
        match claimed {
            Ok(_) => Ok(held),
            Err(e) => {
                held.release().await;
                Err(e)
            }
        }
    }

    /// Delete the team's memory ([`crate::offboard::purge_team_memory`]). How many tables went, and the index left to
    /// the next index round, if one is: the tables are gone then, and the index's own mark finishes it. And why the
    /// team's folder wasn't looked in, if it wasn't.
    ///
    /// And the files in the team's folder ([`Store::clear_folder`]): only under the lease, and while the directory says
    /// the claim on the name is this one's.
    pub async fn delete(&self) -> Result<(usize, Option<anyhow::Error>, Option<&'static str>)> {
        let (tables, index) =
            match crate::offboard::purge_team_memory(&self.store, &self.org, &self.team).await {
                Ok(n) => (n, None),
                Err(e) if e.is::<Unfinished>() => (0, Some(e)),
                Err(e) => return Err(e),
            };
        if self.turn.is_none() {
            return Ok((tables, index, Some("this catalog keeps no lease")));
        }
        let ns = Scope::team(&self.org, &self.team)?.namespace();
        let still = |dir: &Directory| self.is_ours(dir);
        still(&Directory::fresh(&self.store).await?)?;
        let unread = while_held(&self.store, self.store.clear_folder(&ns, &still)).await?;
        Ok((tables, index, unread))
    }

    /// An error unless `dir` holds this purge's claim open.
    fn is_ours(&self, dir: &Directory) -> Result<()> {
        let open = dir.orgs.get(&self.org).and_then(|o| o.purge_of(&self.team));
        match open == Some(self.id.as_str()) {
            true => Ok(()),
            false => Err(still_purging(&self.org, &self.team)),
        }
    }

    /// The row that ends the claim, for a commit on `dir`: only while it is this one's.
    pub fn done(&self, dir: &Directory, by: &str) -> Result<Event> {
        self.is_ours(dir)?;
        Step::Done(self.id.clone()).row(by, &self.org, &self.team)
    }

    pub fn org(&self) -> &str {
        &self.org
    }

    pub fn team(&self) -> &str {
        &self.team
    }

    /// Ends the claim, then lets the lease go.
    pub async fn finish(self, by: &str) -> Result<()> {
        let ended = self
            .store
            .append_directory_with(|dir| Ok(vec![self.done(dir, by)?]))
            .await;
        self.release().await;
        ended.map(|_| ())
    }

    /// Lets the lease go. A claim still open is a purge that stopped: the next one takes it over.
    pub async fn release(self) {
        if let Some(t) = self.turn {
            t.finish(&self.store).await;
        }
    }
}

/// `work`, dropped as `store` may no longer write ([`Store::check_fence`]): a delete never goes on under a lease that
/// is lost.
pub(crate) async fn while_held<T, E: Into<anyhow::Error>>(
    store: &Store,
    work: impl Future<Output = std::result::Result<T, E>>,
) -> Result<T> {
    store.check_fence()?;
    let lost = async {
        while store.check_fence().is_ok() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::select! {
        biased;
        r = work => r.map_err(Into::into),
        () = lost => Err(Fenced.into()),
    }
}

/// Logs that the purge of `team` failed: the org, and why without the team's name, which can say what people work on.
pub(crate) fn failed(when: &str, org: &str, team: &str, e: &anyhow::Error) {
    let name = Scope::team(org, team).map_or(team.to_string(), |s| s.namespace());
    let why = crate::writer::redacted(e).replace(&name, "<team>");
    eprintln!("ALERT the purge of a team of org {org} failed {when}: {why}");
}

/// What the nightly retry did.
#[derive(Debug, Default)]
pub struct Retried {
    /// The teams whose memory is deleted now.
    pub finished: Vec<Scope>,
    /// Purges that failed again: tried the next night.
    pub failed: usize,
    /// Purges another server is running.
    pub running: usize,
    /// Purges past the night's [`RETRIES_PER_NIGHT`].
    pub left: usize,
    /// Purged teams with something under their name and no claim open: a purge from before claims that stopped, or what
    /// a server that lagged wrote after one. Counted, and deleted only where asked for.
    pub leftovers: Vec<Scope>,
}

/// Finishes the purges that stopped: a team a purge ended last ([`crate::people::directory::Org::team_is_purged`]),
/// by the directory read now and again as the claim commits, whose claim is open and whose lease no one holds. And,
/// with `leftovers`, what is under a purged name with no claim. An unreadable directory deletes nothing.
pub async fn retry(
    store: &Store,
    leftovers: bool,
    until: chrono::DateTime<chrono::Utc>,
) -> Result<Retried> {
    let dir = Directory::fresh(store).await?;
    let mut out = Retried::default();
    let mut due = vec![];
    let mut old = vec![];
    for (org, o) in &dir.orgs {
        if crate::cell::check_org(org).is_err() {
            continue;
        }
        for team in o.team_purged.keys().filter(|t| o.team_is_purged(t)) {
            match o.purge_of(team) {
                Some(id) => due.push((org.clone(), team.clone(), Some(id.to_string()))),
                None => old.push((org.clone(), team.clone())),
            }
        }
    }
    if !old.is_empty() {
        let there: BTreeSet<String> = store
            .catalog()
            .list_namespaces(None)
            .await?
            .iter()
            .map(|n| n.to_url_string())
            .collect();
        for (org, team) in old {
            let scope = Scope::team(&org, &team)?;
            if there.contains(&scope.namespace()) {
                out.leftovers.push(scope);
                if leftovers {
                    due.push((org, team, None));
                }
            }
        }
    }
    out.left = due.len().saturating_sub(RETRIES_PER_NIGHT);
    due.truncate(RETRIES_PER_NIGHT);
    let tonight = due.len();
    for (n, (org, team, claim)) in due.into_iter().enumerate() {
        if chrono::Utc::now() >= until {
            out.left += tonight - n;
            break;
        }
        match again(store, &org, &team, claim.as_deref()).await {
            Ok(()) => out.finished.push(Scope::team(&org, &team)?),
            Err(e) if e.is::<Unavailable>() => return Err(e),
            Err(e) if e.is::<StillPurging>() => out.running += 1,
            Err(e) => {
                out.failed += 1;
                crate::metrics::TEAM_PURGE_RETRY_FAILURES.inc();
                failed("again, in the nightly window", &org, &team, &e);
            }
        }
    }
    Ok(out)
}

/// One purge of [`retry`]'s: of the claim it read (`None`: of a purged name without one), or of none.
async fn again(store: &Store, org: &str, team: &str, claim: Option<&str>) -> Result<()> {
    const BY: &str = "server";
    let purge = TeamPurge::begin(store, BY, org, team, For::Retry, |dir| {
        let as_read = dir
            .orgs
            .get(org)
            .is_some_and(|o| o.team_is_purged(team) && o.purge_of(team) == claim);
        match as_read {
            true => Ok(vec![]),
            false => Err(still_purging(org, team)),
        }
    })
    .await?;
    let why = match claim {
        Some(_) => "a purge that stopped",
        None => "what was left under a purged name",
    };
    let audit = async |said: &str| {
        let detail = format!("purge team {org}/{team}, retried ({why}): {said}");
        crate::offboard::audit_team_purge(store, BY, org, detail).await
    };
    // A retry that failed is in the audit too; that it couldn't be is only logged, without the team's name.
    let unfinished = async |said: &str| {
        if let Err(e) = audit(&format!("unfinished ({said}, the next night tries again)")).await {
            failed("and is not in the audit", org, team, &e);
        }
    };
    let said = match purge.delete().await {
        Ok((tables, None, _)) => format!("{tables} tables purged"),
        Ok((_, Some(_), _)) => {
            "its tables purged, its search index goes at the next index round".into()
        }
        Err(e) => {
            purge.release().await;
            unfinished("stopped partway").await;
            return Err(e);
        }
    };
    if let Err(e) = purge.finish(BY).await {
        unfinished(&format!("{said}, but its end isn't recorded")).await;
        return Err(e);
    }
    audit(&said).await
}

/// A [`Retried`] as the night's line carries it: counts, the leftovers' by org, and no team's name.
impl Retried {
    pub fn line(&self) -> serde_json::Value {
        let mut leftovers = std::collections::BTreeMap::<&str, usize>::new();
        for s in &self.leftovers {
            *leftovers
                .entry(s.org_name().unwrap_or_default())
                .or_default() += 1;
        }
        json!({"finished": self.finished.len(), "failed": self.failed, "running": self.running, "left": self.left,
               "leftovers": leftovers})
    }
}
