//! A forget and the writes under way: none begun in a person's name before their forget lands after it, on whichever
//! server, and one begun after they were invited again does.
//!
//! **The mark.** Once the person is out of the org (`offboard::forget_user`), and before anything of theirs is read to be
//! deleted, the forget appends one row to the ledger table: the place in the directory's log of the removal it began
//! with. It names no one. Its scope is a name no memory has ([`mark_scope`]), so it is no commit of any scope: it moves
//! no heads, and an org's clear, a team's purge and every compaction keep it. The org's delete takes it.
//!
//! **The check.** Every write says where the directory's log stood when it began ([`Begun`]). At each try of its ledger
//! row ([`Store::refused_for_forgotten`]) the marks are read from the very snapshot the row goes on. When there is one
//! newer than the directory this server holds, the directory is read first. The write is refused if it is in the name of
//! someone whose forget wasn't over when it began, or in no known order to it.
//!
//! **Why nothing slips between.** The ledger takes a row only on the snapshot it was checked against. A mark that lands
//! after the check moves the ledger, so the row is refused there and checked again. A row that lands first is in the
//! ledger before the mark, so the forget, which reads only after its mark, finds what it wrote.

use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use anyhow::Result;
use arrow_array::{Array, ArrayRef, BooleanArray, RecordBatch, StringArray};

use crate::people::directory::{Directory, Folded, Org, forgets};
use crate::{
    EPISODES, Episode, Fact, Scope, Store, is_commit_conflict, retry, strings, timestamps, ts,
};

/// When a piece of work began, as a forget is told from it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Begun {
    /// A request's: the last change of the directory it was let in by ([`Folded::last_at`]).
    At(i64),
    /// The engine's own round, on its own clock: the last change this server had read by then ([`Store::stood_at`]).
    Round(Instant),
}

/// What a commit holds of people.
#[derive(Clone, Copy, Default)]
pub(crate) struct Names<'a> {
    /// The ledger's actor.
    pub(crate) actor: &'a str,
    /// Others it writes for, or drew what it writes from: a log row's askers, those whose sessions a lesson is learned from.
    pub(crate) people: &'a [String],
    pub(crate) episodes: &'a [Episode],
    pub(crate) facts: &'a [Fact],
    /// The episodes it rests on besides those its facts cite ([`Store::commit_compiled`]).
    pub(crate) rests_on: &'a [String],
}

/// The marks of each batch of the ledger table as last read: (org, place).
pub(crate) type Marks = Mutex<Vec<(Weak<dyn Array>, Vec<(String, i64)>)>>;

const MARK: &str = "forgets_";

/// The scope a forget's mark is under in the ledger table. No memory's: a namespace begins with `memory_`.
pub(crate) fn mark_scope(org: &str) -> String {
    format!("{MARK}{org}")
}

/// Whether [`Store::refused_for_forgotten`] is why a commit failed, by the error's text.
pub(crate) fn is_refusal(why: &str) -> bool {
    [retry::FORGOTTEN, retry::NAMES_FORGOTTEN, retry::NOT_CHECKED]
        .iter()
        .any(|m| why.contains(m))
}

/// The people of `org` whose forget was not over at `began`, a place in the directory's log: until it is, or they are
/// invited again, what is read or sent of them may land behind it. None: nothing says when, so everyone forgotten.
fn since(org: &Org, began: Option<i64>) -> Vec<&str> {
    org.forgot
        .iter()
        .filter(|(_, f)| began.is_none_or(|p| f.done.is_none_or(|done| p < done)))
        .map(|(u, _)| u.as_str())
        .collect()
}

impl Store {
    /// Appends the mark of a forget in `org` that began with the directory's change `at` ([`crate::forgets`]).
    pub(crate) async fn mark_forget(&self, org: &str, at: i64) -> Result<()> {
        self.ensure_system().await?;
        let id = uuid::Uuid::new_v4().to_string();
        for attempt in 0u32.. {
            let snap = self.ledger_now().await?;
            let s = |v: &str| -> ArrayRef { Arc::new(StringArray::from(vec![v])) };
            let columns = vec![
                ("commit_id", s(&id)),
                ("branch", s("forgets")),
                ("actor", s("memstore")),
                ("scope", s(&mark_scope(org))),
                ("recorded_at", ts([Some(at)])),
                ("parents", s("")),
            ];
            match self.append_to_ledger(&snap, columns).await {
                Ok(()) => return Ok(()),
                Err(e)
                    if attempt < 200
                        && (is_commit_conflict(&e)
                            || !retry::may_be_saved(&e) && self.ledger_aside().await) =>
                {
                    let ms = 5
                        + (uuid::Uuid::new_v4().as_u128() % 50) as u64
                            * (attempt.min(8) as u64 + 1);
                    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    }

    /// The newest mark of `org` in `ledger`, a read of the ledger table. Each batch is looked through once.
    fn newest_mark(&self, org: &str, ledger: &[RecordBatch]) -> Option<i64> {
        let mut held = self.dir.marks.lock().unwrap();
        let mut next = Vec::with_capacity(ledger.len());
        for b in ledger {
            let column = b.column(0);
            let was = held.iter().position(|(c, _)| {
                std::ptr::addr_eq(Weak::as_ptr(c), Arc::as_ptr(column)) && c.strong_count() > 0
            });
            next.push(match was {
                Some(i) => held.swap_remove(i),
                None => {
                    let at = timestamps(b, "recorded_at");
                    let scopes = crate::string_column(b, "scope");
                    let found = (0..b.num_rows()).filter_map(|i| {
                        let org = scopes.value(i).strip_prefix(MARK)?;
                        Some((org.to_string(), at[i].unwrap_or_default()))
                    });
                    (Arc::downgrade(column), found.collect())
                }
            });
        }
        *held = next;
        let marks = held.iter().flat_map(|(_, m)| m);
        marks.filter(|(o, _)| o == org).map(|(_, at)| *at).max()
    }

    /// The directory this server holds, if the change `at` is in it.
    fn directory_holding(&self, at: i64) -> Option<Arc<Folded>> {
        let held = self.dir.latest.lock().unwrap().clone();
        held.map(|(_, _, f)| f).filter(|f| f.last_at >= at)
    }

    /// The directory with the change `at` in it, read now. Whoever needs it meanwhile waits for that one read.
    async fn directory_reaching(&self, at: i64) -> Result<Arc<Folded>> {
        let _one = self.dir.reaching.lock().await;
        if let Some(f) = self.directory_holding(at) {
            return Ok(f);
        }
        let read = self.directory_loaded_after(Some(Instant::now())).await;
        match read {
            Ok(f) if f.last_at >= at => Ok(f),
            Ok(_) => anyhow::bail!(retry::NOT_CHECKED),
            Err(e) => Err(e.context(retry::NOT_CHECKED)),
        }
    }

    /// Where the directory's log stood, as this server had read it, at `t`. None: it had read none of it.
    fn stood_at(&self, t: Instant) -> Option<i64> {
        let stood = self.dir.stood.lock().unwrap();
        stood
            .iter()
            .rev()
            .find(|(read, _)| *read <= t)
            .map(|(_, at)| *at)
    }

    /// The place in the directory's log this task's work began at ([`crate::log_org::begun`]). None: nothing says.
    pub(crate) fn place(&self) -> Option<i64> {
        self.place_of(crate::log_org::begun()?)
    }

    /// The place in the directory's log `began` stands for. None: too long ago for this server to say.
    pub fn place_of(&self, began: Begun) -> Option<i64> {
        match began {
            Begun::At(at) => Some(at),
            Begun::Round(t) => self.stood_at(t),
        }
    }

    /// `pass`, which starts here and saves in `scope` what it draws from what people said
    /// ([`Store::commit_drawn_from`]): refused once one of them is forgotten after this. What it reads may be as old as
    /// a read here may be ([`Store::hard_staleness`]), so it began that long ago. Someone whose forget was over before
    /// that and who is back since is read as anyone is. A directory that can't be read stops it, to be tried again.
    pub async fn drawing<T>(
        &self,
        scope: &Scope,
        pass: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let mut began = crate::log_org::begun();
        if scope.org_name().is_some() {
            let stands = self.directory().await?.last_at;
            let asked = match began {
                Some(Begun::At(at)) => at,
                _ => stands,
            };
            let read = self.now() - self.hard_staleness().as_micros() as i64;
            began = Some(Begun::At(asked.min(read)));
        }
        crate::log_org::since(began, pass).await
    }

    /// Whether `user`'s forget in `org` was not over at `began`, or nothing says when that was.
    pub fn begun_before_forget(&self, org: &Org, user: &str, began: Option<Begun>) -> bool {
        let place = began.and_then(|b| self.place_of(b));
        since(org, place).iter().any(|u| forgets(user, u))
    }

    /// Why a write to `scope`, begun at `began`, may not go on the ledger read as `ledger` ([`crate::forgets`]): it is
    /// in the name of someone forgotten since, or cites what they wrote, or that can't be told now. None: it may.
    /// `unread`: whether the directory couldn't be read for one checked beside it, and then it isn't asked again.
    pub(crate) async fn refused_for_forgotten(
        &self,
        scope: &Scope,
        ledger: &[RecordBatch],
        began: Option<i64>,
        names: Names<'_>,
        unread: &mut bool,
    ) -> Option<&'static str> {
        let mark = self.newest_mark(scope.org_name()?, ledger)?;
        let dir = match self.directory_holding(mark) {
            Some(f) => Ok(f),
            None if *unread => return Some(retry::NOT_CHECKED),
            None => self.directory_reaching(mark).await,
        };
        *unread |= dir.is_err();
        let refused = async { self.forgotten_since(scope, &dir?.dir, began, names).await };
        refused.await.unwrap_or_else(|e| {
            eprintln!("a write to {scope} not checked against its org's forgets: {e:#}");
            Some(retry::NOT_CHECKED)
        })
    }

    async fn forgotten_since(
        &self,
        scope: &Scope,
        dir: &Directory,
        began: Option<i64>,
        names: Names<'_>,
    ) -> Result<Option<&'static str>> {
        let Some((name, org)) = scope.org_name().and_then(|n| Some((n, dir.orgs.get(n)?))) else {
            return Ok(None);
        };
        let gone = since(org, began);
        if gone.is_empty() {
            return Ok(None);
        }
        let sole = org.platform().is_some();
        // `log_answer:<them>`, `feedback:<them>`, `forget:<them>`, or they themselves.
        let writer = names.actor.rsplit(':').next().unwrap_or_default();
        if gone.iter().any(|u| forgets(writer, u)) {
            return Ok(Some(retry::FORGOTTEN));
        }
        if names
            .people
            .iter()
            .any(|p| gone.iter().any(|u| forgets(p, u)))
            || self
                .theirs(name, sole, &gone, names.episodes.iter())
                .await?
        {
            return Ok(Some(retry::NAMES_FORGOTTEN));
        }
        let own = |id: &str| names.episodes.iter().any(|e| e.episode_id == id);
        let cited: std::collections::HashSet<&str> = names
            .facts
            .iter()
            .flat_map(|f| f.source_episodes.iter())
            .map(|e| &**e)
            .chain(names.rests_on.iter().map(String::as_str))
            .filter(|e| !own(e))
            .collect();
        if cited.is_empty() {
            return Ok(None);
        }
        let columns = ["episode_id", "source", "acl"];
        let rows = self
            .rows_now(&scope.namespace(), EPISODES, Some(&columns))
            .await?;
        let mut there = std::collections::HashSet::new();
        let mut read = vec![];
        for b in &rows {
            let (ids, sources, acls) = (
                strings(b, "episode_id"),
                strings(b, "source"),
                strings(b, "acl"),
            );
            for ((id, source), acl) in ids.iter().zip(sources).zip(acls) {
                if let Some(id) = cited.get(id.as_str()) {
                    there.insert(*id);
                    let acl = crate::split_list(&acl);
                    let acl: Vec<&str> = acl.iter().map(|a| &**a).collect();
                    read.push(Episode::new(&source, b"", &acl));
                }
            }
        }
        let lost = there.len() < cited.len() || self.theirs(name, sole, &gone, read.iter()).await?;
        Ok(lost.then_some(retry::NAMES_FORGOTTEN))
    }

    /// Whether any of `episodes` is what a forget of one of `users` of `org` takes (`Store::forget_in_with`). `sole`: also
    /// one they alone may read.
    async fn theirs(
        &self,
        org: &str,
        sole: bool,
        users: &[&str],
        episodes: impl Iterator<Item = &Episode> + Clone,
    ) -> Result<bool> {
        for user in users {
            let id = crate::auth::acl::norm_id(user.trim());
            let mine = format!("{}{id}", crate::PERSONAL_ADVICE_SOURCE);
            let reader = format!("user:{id}");
            if episodes.clone().any(|e| {
                crate::remembered_by(&e.source, user)
                    || e.source == mine
                    || sole && !e.acl.is_empty() && e.acl.iter().all(|a| **a == *reader)
            }) {
                return Ok(true);
            }
        }
        // What their own keys sent names the key alone: which were theirs is in the directory's log.
        if episodes.clone().any(|e| e.source.starts_with("otel:")) {
            let log = self.directory_events().await?;
            for user in users {
                let copies = crate::otel_spans::own_copies(&log, org, user);
                if episodes
                    .clone()
                    .any(|e| crate::otel_spans::is_copy(&e.source, &copies))
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Takes commits refused so out of storage: their rows in `tables`, and the texts no other commit has. No ledger row
    /// names them, so no reader saw them.
    ///
    /// The rows of the episodes go last, and only once all else has: a forget finds what is left of a person by them, so
    /// one run again finishes what a server that stopped, or a step that failed, left.
    pub(crate) async fn take_back_commits(
        &self,
        ns: &str,
        commits: &[(String, Arc<[Episode]>)],
        tables: &[&str],
    ) {
        let ids: Vec<&str> = commits.iter().map(|(id, _)| id.as_str()).collect();
        self.appends_ended(&ids).await;
        let rows_of = async |table: &str| {
            let mut others = |b: &RecordBatch| -> Result<BooleanArray> {
                let ids = strings(b, "commit_id").into_iter();
                Ok(ids
                    .map(|c| Some(!commits.iter().any(|(id, _)| *id == c)))
                    .collect())
            };
            match self.rewrite_table(ns, table, &mut others).await {
                Ok(_) => true,
                Err(e) => {
                    eprintln!(
                        "what refused commits to {ns} wrote to {table} stays in storage: {e:#}"
                    );
                    false
                }
            }
        };
        let mut all = true;
        for table in tables.iter().filter(|t| **t != EPISODES) {
            all &= rows_of(table).await;
        }
        for (id, episodes) in commits.iter().filter(|(_, e)| !e.is_empty()) {
            all &= self.take_back_texts(ns, id, episodes).await;
        }
        if all && tables.contains(&EPISODES) {
            rows_of(EPISODES).await;
        }
    }
}

/// A person's forget in an org, as its directory's log has it.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Forgot {
    /// The change it began with ([`crate::people::directory::FORGET`]).
    pub at: i64,
    /// Its last one, or, where it stopped before that, the one that let them in again. None: neither yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<i64>,
    /// Whether a forget of theirs came to its end since (`member.forget`): all it was to delete is deleted.
    #[serde(default)]
    pub ended: bool,
}
