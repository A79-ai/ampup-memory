//! Deleting a namespace's indexes for good, beside index updates on this server and others.
//!
//! What deletes memory from storage deletes the indexes drawn from it too ([`Dropping`]): it leaves a mark beside the
//! indexes (`<index location>/_deleting/<namespace>`), takes the scope's index turn, the lease every index update of
//! it holds on every server ([`crate::writer::Turn`]), rewrites the tables, deletes the indexes until a listing of
//! them is empty, and only then removes the mark. While the mark is there:
//!
//! - an update of the scope stops before its next write ([`may_write`]), so it lets go of the turn soon;
//! - a search reads the tables, not the index ([`pending`]).
//!
//! The records of table rewrites the indexes go by ([`super::passages`]) go first, before the tables are rewritten.
//!
//! So a delete stopped anywhere (a crash, a file that can't be deleted) leaves the mark, and a server's next index
//! round, whoever uses the org, finishes it ([`finish_pending`]) once the turn is free: held by a delete still
//! running, kept from one that died until its lease lapses. An update that doesn't stop in time ([`turn_wait`]) keeps no
//! text in the tables: they are rewritten all the same, and only the index is left to that round. The mark names the namespace, and says whether the vectors kept for
//! the next update stay.

use std::time::Duration;

use anyhow::{Context, Result};
use futures::{StreamExt, TryStreamExt};

use crate::writer::{Turn, Unavailable};
use crate::{Scope, Store};

/// How long a delete waits in all for an index update under way to stop, before the tables are rewritten and after,
/// in every pass over them: longer than a holder that died keeps the turn, and no longer with more passes.
pub(crate) fn turn_wait() -> chrono::Duration {
    chrono::Duration::milliseconds(crate::settings::fixed("index_turn_wait_ms", 75_000))
}
/// How long it still tries for the turn once that is spent: enough to take one that is free.
const TURN_TRY: chrono::Duration = chrono::Duration::seconds(3);
/// How long an index round waits for the turn of a delete to finish. Short, as a delete still running holds it and
/// the round has other scopes: what a round saw of a holder that died counts at the next ([`Turn::acquire`]).
const ROUND_WAIT: chrono::Duration = chrono::Duration::seconds(15);
/// Times the files are listed and deleted before a delete is left to the next index round.
const TRIES: u32 = 6;

/// The indexes of a namespace are still being deleted, and all else a delete takes is gone: a server's next index round
/// finishes it. Its text is what the caller of the delete is told.
#[derive(Debug)]
pub struct Unfinished {
    pub ns: String,
    /// The records whose text a purge left for a later one.
    pub left_for_later: usize,
}

impl Unfinished {
    fn of(ns: &str) -> Unfinished {
        Unfinished {
            ns: ns.into(),
            left_for_later: 0,
        }
    }

    /// `e`, and where it is one of these, that `left` more records wait for a later purge.
    pub(crate) fn and_left(mut e: anyhow::Error, left: usize) -> anyhow::Error {
        if let Some(u) = e.downcast_mut::<Unfinished>() {
            u.left_for_later += left;
        }
        e
    }
}

impl std::fmt::Display for Unfinished {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let but = match self.left_for_later {
            0 => String::new(),
            n => format!(", but for {n} record(s) that wait for a later purge"),
        };
        write!(
            f,
            "The text is erased from the tables{but}. The old search index of {} is not deleted yet and may still hold some \
             of it; no search shows erased text from it. A running server deletes it within a few minutes, and searches may be partial \
             until it is built again. It is safe to run this again",
            self.ns
        )
    }
}

impl std::error::Error for Unfinished {}

fn marks(store: &Store) -> String {
    format!("{}/_deleting", store.index_base().trim_end_matches('/'))
}

fn local(uri: &str) -> Option<&str> {
    let path = uri.strip_prefix("file://").unwrap_or(uri);
    (!path.contains("://")).then_some(path)
}

/// Whether the indexes of namespace `ns` are being deleted, or a delete of them stopped partway.
pub async fn pending(store: &Store, ns: &str) -> Result<bool> {
    marked(store.index_base(), ns).await
}

/// [`pending`], for the indexes under `base`.
pub(crate) async fn marked(base: &str, ns: &str) -> Result<bool> {
    let uri = format!("{}/_deleting/{ns}", base.trim_end_matches('/'));
    if let Some(path) = local(&uri) {
        return std::fs::exists(path).with_context(|| format!("look for {path}"));
    }
    let (os, path) = lance::io::ObjectStore::from_uri(&uri).await?;
    os.exists(&path)
        .await
        .with_context(|| format!("look for {uri}"))
}

/// What a mark holds where the vectors [`super::keep_fact_vectors`] kept stay.
const KEEPS_VECTORS: &str = "keep-vectors";

async fn mark(store: &Store, ns: &str, keep_vectors: bool) -> Result<()> {
    let what = if keep_vectors { KEEPS_VECTORS } else { "all" };
    let uri = format!("{}/{ns}", marks(store));
    if let Some(path) = local(&uri) {
        std::fs::create_dir_all(marks(store).trim_start_matches("file://"))?;
        return std::fs::write(path, what).with_context(|| format!("write {path}"));
    }
    let (os, path) = lance::io::ObjectStore::from_uri(&uri).await?;
    os.put(&path, what.as_bytes())
        .await
        .with_context(|| format!("write {uri}"))?;
    Ok(())
}

/// Whether the mark of `ns` leaves the vectors kept; everything goes where it can't be told.
async fn keeps_vectors(store: &Store, ns: &str) -> Result<bool> {
    let uri = format!("{}/{ns}", marks(store));
    let what = match local(&uri) {
        Some(path) => std::fs::read(path).with_context(|| format!("read {path}"))?,
        None => {
            let (os, path) = lance::io::ObjectStore::from_uri(&uri).await?;
            os.read_one_all(&path).await?.to_vec()
        }
    };
    Ok(what == KEEPS_VECTORS.as_bytes())
}

/// Before a write to an index of `scope`: this store may still write ([`Store::check_fence`]), and the index isn't
/// being deleted.
pub(crate) async fn may_write(store: &Store, scope: &Scope) -> Result<()> {
    store.check_fence()?;
    let ns = scope.namespace();
    anyhow::ensure!(
        !pending(store, &ns).await?,
        "the search index of {ns} is being deleted: the update after that builds it again"
    );
    Ok(())
}

/// The scope a namespace is of; none for a system one.
pub(crate) fn scope_of(ns: &str) -> Option<Scope> {
    let scope = match ns.strip_prefix("memory_org_") {
        Some(org) => match org.split_once("__team_") {
            Some((org, team)) => Scope::Team(format!("{org}/{team}")),
            None => Scope::NamedOrg(org.into()),
        },
        None if ns == Scope::Org.namespace() => Scope::Org,
        None => match ns.strip_prefix("memory_team_") {
            Some(team) => Scope::Team(team.into()),
            None => Scope::User(ns.strip_prefix("memory_user_")?.into()),
        },
    };
    (scope.namespace() == ns).then_some(scope)
}

/// A delete of a namespace's indexes under way: marked, and holding the scope's index turn once the update it found
/// has stopped.
pub(crate) struct Dropping {
    ns: String,
    /// All but the vectors kept for the update that builds the indexes again go.
    keep_vectors: bool,
    /// Whether no update writes beside it: it holds the turn, or no lease can be kept (`turn` is None then: no server
    /// updates an index on such a catalog either).
    held: bool,
    turn: Option<Turn>,
    store: Store,
    /// What is left of [`turn_wait`].
    wait: chrono::Duration,
}

impl Dropping {
    /// `wait`: how long it may wait for the turn in all, [`turn_wait`] or what a pass before it left of that.
    pub(crate) async fn begin(
        store: &Store,
        ns: &str,
        keep_vectors: bool,
        wait: chrono::Duration,
    ) -> Result<Dropping> {
        super::check_ns(ns)?;
        let mut dropping = Dropping {
            ns: ns.into(),
            keep_vectors,
            held: false,
            turn: None,
            store: store.clone(),
            wait,
        };
        match dropping.hold().await {
            Ok(()) => Ok(dropping),
            Err(e) => {
                dropping.release().await;
                Err(e)
            }
        }
    }

    /// Marks the indexes and waits for the turn; without it once the wait is over, so that no update keeps text in
    /// the tables.
    async fn hold(&mut self) -> Result<()> {
        // Before the turn, so that an update holding it stops; and again once the wait is over, as the delete that
        // held it meanwhile took the mark away.
        mark(&self.store, &self.ns, self.keep_vectors).await?;
        let from = std::time::Instant::now();
        let turn = Self::turn(&self.store, &self.ns, self.wait.max(TURN_TRY)).await;
        let waited = chrono::Duration::from_std(from.elapsed()).unwrap_or(self.wait);
        self.wait = (self.wait - waited).max(chrono::Duration::zero());
        match turn {
            Ok(turn) => {
                if let Some(t) = &turn {
                    self.store = t.store(&self.store);
                }
                (self.held, self.turn) = (true, turn);
            }
            Err(e) => eprintln!(
                "memstore: index of {}: not deleted yet, an update of it is still running: {e:#}",
                self.ns
            ),
        }
        mark(&self.store, &self.ns, self.keep_vectors).await?;
        // Before a table is rewritten, not with the indexes: a delete stopped between the two leaves none that names
        // a row it erased. No update writes one past the mark.
        super::passages::rewritten::remove_all(&self.store, &self.ns).await
    }

    async fn turn(store: &Store, ns: &str, wait: chrono::Duration) -> Result<Option<Turn>> {
        let Some(scope) = scope_of(ns) else {
            if ns != crate::SYSTEM_NS {
                eprintln!(
                    "memstore: {ns} is no scope's: its indexes are deleted without an index turn"
                );
            }
            return Ok(None);
        };
        let deadline = chrono::Utc::now() + wait;
        match Turn::acquire(store, &format!("index:{scope}"), deadline).await {
            Ok(t) => Ok(Some(t)),
            Err(e) if e.is::<Unavailable>() => Ok(None),
            Err(e) => Err(e).with_context(|| format!("wait for the index update of {scope}")),
        }
    }

    /// The store to rewrite the tables with: refused once the turn is lost.
    pub(crate) fn store(&self) -> &Store {
        &self.store
    }

    /// What is left of the time to wait for the turn.
    pub(crate) fn wait(&self) -> chrono::Duration {
        self.wait
    }

    /// Whether no index update writes beside it.
    pub(crate) fn held(&self) -> bool {
        self.held
    }

    /// Delete the indexes until none of their files is listed.
    pub(crate) async fn delete(&mut self) -> Result<()> {
        if !self.held {
            // What was built meanwhile, from the tables as they were, goes with the rest: marked again now that they
            // are rewritten.
            self.hold().await?;
        }
        if !self.held {
            return Err(Unfinished::of(&self.ns).into());
        }
        let mut last = Ok(());
        for n in 0..TRIES {
            if n > 0 {
                tokio::time::sleep(Duration::from_millis(100 << n)).await;
            }
            self.store.check_fence()?;
            last = super::drop_files(&self.store, &self.ns, self.keep_vectors).await;
            if last.is_ok() {
                return Ok(());
            }
        }
        last.context(Unfinished::of(&self.ns))
    }

    /// The indexes are deleted: the mark goes, then the turn.
    pub(crate) async fn finish(self) -> Result<()> {
        let uri = format!("{}/{}", marks(&self.store), self.ns);
        let gone = match self.store.check_fence() {
            Ok(()) => super::delete_file(&uri).await,
            Err(e) => Err(e),
        };
        let ns = self.ns.clone();
        self.release().await;
        gone.context(Unfinished::of(&ns))
    }

    /// Let the turn go and leave the mark: the next index round finishes the delete.
    pub(crate) async fn release(self) {
        if let Some(t) = self.turn {
            t.finish().await;
        }
    }
}

/// Finish every delete that stopped partway: the namespaces whose indexes were deleted now, for their next update to
/// build again. One still running holds its turn and is left alone; one that fails again is logged and tried at the
/// next round.
pub async fn finish_pending(store: &Store) -> Result<Vec<Scope>> {
    let names = all_pending(store).await?;
    let done = futures::stream::iter(names.into_iter().map(|ns| async move {
        match finish(store, &ns, ROUND_WAIT).await {
            Ok(done) => done.then(|| scope_of(&ns)).flatten(),
            Err(e) => {
                eprintln!("memstore: index of {ns}: its delete is not finished: {e:#}");
                None
            }
        }
    }))
    .buffer_unordered(4)
    .collect::<Vec<_>>()
    .await;
    Ok(done.into_iter().flatten().collect())
}

/// The namespaces of this cell whose indexes are being deleted, or whose delete stopped partway.
pub(crate) async fn all_pending(store: &Store) -> Result<Vec<String>> {
    Ok(super::entries(&marks(store))
        .await?
        .into_iter()
        .filter(|(ns, file)| *file && crate::cell::check_namespace(ns).is_ok())
        .map(|(ns, _)| ns)
        .collect())
}

/// Finish the delete of the indexes of `ns` if one stopped partway; false when there is none.
pub(crate) async fn finish_one(store: &Store, ns: &str) -> Result<bool> {
    finish(store, ns, turn_wait()).await
}

async fn finish(store: &Store, ns: &str, wait: chrono::Duration) -> Result<bool> {
    if !pending(store, ns).await? {
        return Ok(false);
    }
    let turn = Dropping::turn(store, ns, wait)
        .await
        .with_context(|| Unfinished::of(ns))?;
    let mut held = Dropping {
        ns: ns.into(),
        keep_vectors: false,
        held: true,
        store: match &turn {
            Some(t) => t.store(store),
            None => store.clone(),
        },
        turn,
        wait: chrono::Duration::zero(),
    };
    let deleted = async {
        // Finished by the one that held the turn meanwhile.
        if !pending(&held.store, ns).await? {
            return Ok(false);
        }
        held.keep_vectors = keeps_vectors(&held.store, ns).await?;
        held.delete().await.map(|()| true)
    }
    .await;
    match deleted {
        Ok(true) => held.finish().await.map(|()| true),
        other => {
            held.release().await;
            other
        }
    }
}

/// Every file under `dir`, deleted as they are listed; one already gone is fine.
pub(super) async fn delete_objects(dir: &str) -> Result<()> {
    let (os, path) = lance::io::ObjectStore::from_uri(dir).await?;
    let files = os.read_dir_all(&path, None).map_ok(|f| f.location).boxed();
    os.remove_stream(files)
        .try_for_each(|_| async {
            crate::silence::moved();
            Ok(())
        })
        .await
        .with_context(|| format!("delete index {dir}"))
}
