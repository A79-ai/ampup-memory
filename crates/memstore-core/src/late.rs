//! What a commit wrote of someone, or in an org or a team, that was gone by the time it landed: taken back by that
//! commit. A delete, a clear or a forget takes what is there as it runs, and a commit under way then lands after it.
//! Whoever commits keeps the commit's [`Landing`] until it has ended, asks the directory as it is then, and takes back
//! what was late, and nothing else ([`Store::take_late`]): what was written since is someone's who may write it.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use iceberg::{NamespaceIdent, TableIdent};

use crate::directory::Directory;
use crate::offboard::Erasure;
use crate::writer::{Turn, Unavailable};
use crate::{EPISODES, QA_LOG, Scope, Store, strings, timestamps};

/// The commits made for one write, and whether one is still under way. A write goes on after whoever asked for it
/// stopped waiting, so it is over once each [`Writing`] of it is dropped, not when an answer or an error is heard.
#[derive(Clone, Default)]
pub struct Landing(Arc<Mutex<Commits>>);

#[derive(Default)]
struct Commits {
    ids: Vec<String>,
    writing: usize,
}

/// One that writes for a [`Landing`], until it is dropped.
pub struct Writing(Landing);

impl Landing {
    /// Someone writes for it from now on.
    pub fn writing(&self) -> Writing {
        self.0.lock().unwrap().writing += 1;
        Writing(self.clone())
    }

    /// Names a commit before anything is written under its id.
    pub fn name(&self, commit: &str) {
        self.0.lock().unwrap().ids.push(commit.to_string());
    }

    /// Its commits, once no one writes for it. None: someone does.
    pub fn ended(&self) -> Option<Vec<String>> {
        let c = self.0.lock().unwrap();
        (c.writing == 0).then(|| c.ids.clone())
    }
}

impl Writing {
    pub(crate) fn name(&self, commit: &str) {
        self.0.name(commit);
    }
}

impl Drop for Writing {
    fn drop(&mut self) {
        self.0.0.lock().unwrap().writing -= 1;
    }
}

/// Where a table stood when a commit wasn't in it: the table, and its snapshot.
pub type Stood = (uuid::Uuid, Option<i64>);

/// Whether the rows of commits that have ended are in their table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InTable {
    /// Of all that will be.
    Yes,
    /// Of none, nor will be: a commit is on the snapshot it read, and the table has another since.
    Never,
    /// Not of each so far. One sent and never answered may still land.
    NotYet,
}

/// One session's entry in the log, whichever commit wrote a row of it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Entry {
    pub answer_id: String,
    pub asker: String,
    pub asked_at: i64,
}

/// What late commits wrote in one scope.
#[derive(Default)]
pub struct WrittenLate {
    /// The entries that go, every row of each: a row says all of its session, so one written since says it again.
    pub entries: HashSet<Entry>,
    /// The records, by id.
    pub records: BTreeSet<String>,
    /// The late commits.
    pub commits: HashSet<String>,
}

/// What [`Store::take_late`] took.
#[derive(Debug, Default)]
pub struct Took {
    /// Rows of the log.
    pub rows: usize,
    /// Records, with what was drawn from them.
    pub records: usize,
    /// Records another commit has too, which stay: only the late commits' rows of them went.
    pub shared: usize,
    /// Whether to look again: a record is there by a commit that is not on the ledger (yet).
    pub again: bool,
}

/// Why a take wasn't begun ([`Store::take_late`]): whether a delete is at work couldn't be asked.
#[derive(Debug)]
pub struct NotAsked;

impl std::fmt::Display for NotAsked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "whether a delete is at work couldn't be asked")
    }
}

/// Times it goes over records written again as it runs.
const PASSES: usize = 3;

impl Store {
    /// Whether rows of `commits`, which have ended, are in `ns.name` now. `stood`: where the table was when they weren't,
    /// kept by the caller from one look to the next.
    pub async fn in_table(
        &self,
        ns: &str,
        name: &str,
        commits: &[String],
        stood: &mut Option<Stood>,
    ) -> Result<InTable> {
        let ident = TableIdent::new(NamespaceIdent::new(ns.into()), name.into());
        if commits.is_empty() || !self.has_table(&ident).await? {
            return Ok(InTable::Never);
        }
        let table = self.load_fresh(&ident).await?;
        let now = (
            table.metadata().uuid(),
            table.metadata().current_snapshot_id(),
        );
        // Read before the rows: a commit that lands between the two is found, or moves the table on again.
        if *stood == Some(now) {
            return Ok(InTable::NotYet);
        }
        let there = (self.rows_now(ns, name, Some(&["commit_id"])).await?.iter())
            .flat_map(|b| strings(b, "commit_id"))
            .collect::<HashSet<String>>();
        let there = commits.iter().filter(|c| there.contains(*c)).count();
        Ok(match stood.replace(now) {
            _ if there == commits.len() => InTable::Yes,
            None => InTable::NotYet,
            Some(_) if there > 0 => InTable::Yes,
            Some(_) => InTable::Never,
        })
    }

    /// Takes `late` out of `scope`: every row of its entries, and its records with what was drawn from them. A record
    /// that a commit which stays has too stays, with its text; the late commits' own rows of it go. One under way is
    /// not on the ledger, so it doesn't count as staying, nor is its record taken: it is looked at again.
    ///
    /// Never beside a delete of the same memory, which would leave files it can't name: None while one is at work. That
    /// is asked once and never waited for, as the saves of every org are held behind whoever asks ([`Turn::at_once`]).
    /// [`NotAsked`]: it couldn't be.
    pub async fn take_late(
        &self,
        scope: &Scope,
        dir: &Directory,
        late: &WrittenLate,
    ) -> Result<Option<Took>> {
        let mut turns = vec![];
        let mut store = self.clone();
        // A delete of the org takes its teams' memory too, under the org's key; a team's purge has its own.
        let org = scope.org_name().map(Scope::org).transpose()?;
        let team = matches!(scope, Scope::Team(_)).then(|| scope.clone());
        for of in org.iter().chain(&team) {
            let refused = match Turn::at_once(&store, &format!("purge:{of}")).await {
                Ok(Some(t)) => {
                    store = t.store(&store);
                    turns.push(t);
                    continue;
                }
                Ok(None) => Ok(None),
                // No lease to ask: one the directory says has begun may be at work.
                Err(e) if e.is::<Unavailable>() && !deleting(dir, scope) => continue,
                Err(e) if e.is::<Unavailable>() => Ok(None),
                Err(e) => Err(e.context(NotAsked)),
            };
            // The org's, when it is the team's that is taken.
            for t in turns.into_iter().rev() {
                t.finish().await;
            }
            return refused;
        }
        // Caught, so the turn is let go whatever becomes of it: a delete, or the next try, would wait for it to lapse.
        let took = store.take_late_now(scope, late);
        let took = crate::rounds::tried("session_flush", scope, took).await;
        for t in turns.into_iter().rev() {
            t.finish().await;
        }
        took.map(Some)
    }

    async fn take_late_now(&self, scope: &Scope, late: &WrittenLate) -> Result<Took> {
        let ns = scope.namespace();
        let _losing = crate::Losing::of(ns.as_str());
        let mut took = Took::default();
        let nsi = NamespaceIdent::new(ns.clone());
        if !late.entries.is_empty()
            && self
                .has_table(&TableIdent::new(nsi.clone(), QA_LOG.into()))
                .await?
        {
            took.rows = self
                .rewrite_table(&ns, QA_LOG, &mut |b| {
                    let ids = strings(b, "answer_id").into_iter();
                    let of = ids
                        .zip(strings(b, "asker"))
                        .zip(timestamps(b, "asked_at"))
                        .map(|((answer_id, asker), at)| Entry {
                            answer_id,
                            asker,
                            asked_at: at.unwrap_or_default(),
                        });
                    Ok(of.map(|e| Some(!late.entries.contains(&e))).collect())
                })
                .await?;
        }
        let episodes = TableIdent::new(nsi, EPISODES.into());
        if late.records.is_empty() || !self.has_table(&episodes).await? {
            return Ok(took);
        }
        // Those to take whole: at first, all no other commit has.
        let mut has = self.commits_of(&ns, &late.records).await?;
        let shares = |has: &HashMap<String, HashSet<String>>, id: &String| {
            has.get(id).is_some_and(|c| !c.is_subset(&late.commits))
        };
        let (mut shared, mut whole): (BTreeSet<String>, BTreeSet<String>) =
            (late.records.iter().cloned()).partition(|id| shares(&has, id));
        for _ in 0..PASSES {
            if !whole.is_empty() {
                self.take_whole(&ns, &whole, &late.commits).await?;
                took.records += whole.len();
            }
            if !shared.is_empty() {
                self.rewrite_table(&ns, EPISODES, &mut |b| {
                    let ids = strings(b, "episode_id").into_iter();
                    let of = ids.zip(strings(b, "commit_id"));
                    Ok(of
                        .map(|(id, c)| Some(!(shared.contains(&id) && late.commits.contains(&c))))
                        .collect())
                })
                .await?;
            }
            // Looked at once the late rows are gone. Two servers that each take back their own commit of a record at
            // once, on a catalog with no lease to keep them apart, each find the other's: the last finds no row left, and
            // takes the rest.
            has = self.commits_of(&ns, &late.records).await?;
            let again: BTreeSet<String> = (late.records.iter())
                .filter(|id| match has.get(*id) {
                    Some(c) => !c.is_disjoint(&late.commits),
                    None => shared.contains(*id),
                })
                .cloned()
                .collect();
            let (now_shared, now_whole) = again.into_iter().partition(|id| shares(&has, id));
            (shared, whole) = (now_shared, now_whole);
            if shared.is_empty() && whole.is_empty() {
                break;
            }
        }
        took.again = !shared.is_empty() || !whole.is_empty();
        took.shared = has.len();
        let others: HashSet<String> = has.into_values().flatten().collect();
        took.again |= self.landed(&others).await?.len() < others.len();
        Ok(took)
    }

    /// The commits with a row of each of `records`, but those this process knows landed nowhere.
    async fn commits_of(
        &self,
        ns: &str,
        records: &BTreeSet<String>,
    ) -> Result<HashMap<String, HashSet<String>>> {
        let mut out: HashMap<String, HashSet<String>> = HashMap::new();
        let columns = ["commit_id", "episode_id"];
        for b in self.rows_now(ns, EPISODES, Some(&columns)).await? {
            let of = strings(&b, "episode_id")
                .into_iter()
                .zip(strings(&b, "commit_id"));
            for (id, c) in of.filter(|(id, _)| records.contains(id)) {
                if !crate::landed_nowhere(&c) {
                    out.entry(id).or_default().insert(c);
                }
            }
        }
        Ok(out)
    }

    /// Takes the records `ids`, which only `commits` wrote, with what was drawn from them. One written again meanwhile
    /// by another commit is let go, its text put back: it is that commit's.
    async fn take_whole(
        &self,
        ns: &str,
        ids: &BTreeSet<String>,
        commits: &HashSet<String>,
    ) -> Result<()> {
        let ident = TableIdent::new(NamespaceIdent::new(ns.into()), EPISODES.into());
        let table = self.load_fresh(&ident).await?;
        let mut texts = vec![];
        for id in ids {
            let input = table.file_io().new_input(crate::body_path(&table, id))?;
            if input.exists().await? {
                texts.push((id, input.read().await?));
            }
        }
        let gone: HashSet<String> = ids.iter().cloned().collect();
        self.erase_in(ns, Erasure::of(gone).written_by(commits.clone()), &|_| {})
            .await?;
        let has = self.commits_of(ns, ids).await?;
        for (id, text) in texts {
            if has.get(id).is_some_and(|c| !c.is_subset(commits)) {
                let output = table.file_io().new_output(crate::body_path(&table, id))?;
                output.write(text).await?;
            }
        }
        Ok(())
    }
}

/// Whether the directory says a delete of `scope`'s memory began and isn't over.
fn deleting(dir: &Directory, scope: &Scope) -> bool {
    let Some(org) = scope.org_name() else {
        return false;
    };
    dir.purging.contains(org)
        || dir
            .orgs
            .get(org)
            .is_some_and(|o| scope.team_name().is_some_and(|t| o.purge_of(t).is_some()))
}
