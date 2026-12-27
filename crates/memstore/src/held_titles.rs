//! What a server keeps of records' text to list them by, so a page reads a body once: what a record is called
//! ([`crate::arrivals::titled`]) and what a trace first asked ([`crate::transcripts`]), by scope and episode.
//!
//! A title follows the memory it was read from:
//!
//! - it is held only while main's state on this server has its episode ([`Vis::is_gone`]), checked as it is put in, so
//!   a read begun before a forget, a delete or a purge doesn't put it back;
//! - it goes when main's state first shows its episode gone, whichever server took it ([`crate::on_state`]);
//! - a scope's all go with the rest of what this server holds of it, or once nobody listed the scope for [`IDLE`]: a
//!   server that no longer reads a scope isn't told what it lost.
//!
//! Who may read a title is asked by its reader each time, never here.

use std::collections::HashMap;
use std::hash::BuildHasher;
use std::sync::{LazyLock, Mutex, Once};
use std::time::{Duration, Instant};

use crate::{Scope, Store, Vis};

/// How long a scope's titles are held with nobody listing it.
const IDLE: Duration = Duration::from_secs(1800);

/// What records are called.
pub(crate) static RECORDS: LazyLock<Held<crate::arrivals::Titled>> =
    LazyLock::new(|| Held::new(30_000));
/// What traces first asked; none where a trace asks nothing.
pub(crate) static TRACES: LazyLock<Held<Option<String>>> = LazyLock::new(|| Held::new(20_000));

/// One scope's: when it was last listed, and its titles by episode id (a trace of several episodes by all of theirs,
/// between commas).
struct Listed<T> {
    at: Instant,
    of: HashMap<String, T>,
}

/// Titles by scope namespace, `most` at most: past it, some are let go at random and read again when next asked for.
pub(crate) struct Held<T> {
    most: usize,
    scopes: Mutex<HashMap<String, Listed<T>>>,
}

impl<T: Clone> Held<T> {
    fn new(most: usize) -> Self {
        Held {
            most,
            scopes: Default::default(),
        }
    }

    /// Those of `ids` held of `scope`.
    pub(crate) fn of<'a>(
        &self,
        scope: &Scope,
        ids: impl Iterator<Item = &'a str>,
    ) -> HashMap<String, T> {
        let mut scopes = self.scopes.lock().unwrap();
        let Some(s) = scopes.get_mut(&scope.namespace()) else {
            return HashMap::new();
        };
        s.at = Instant::now();
        ids.filter_map(|id| Some((id.to_string(), s.of.get(id)?.clone())))
            .collect()
    }

    /// Hold what was `read` of `scope`, but for what main's state no longer has. Any are let go past the most held,
    /// not the oldest: a scope with more records than are held asks for all of them each time, and would find each
    /// one just gone.
    pub(crate) fn hold(&self, store: &Store, scope: &Scope, read: Vec<(String, T)>) {
        static TOLD: Once = Once::new();
        TOLD.call_once(|| crate::on_state(follow));
        let mut scopes = self.scopes.lock().unwrap();
        // Read under the lock [`follow`] takes: a state put in after this is followed after this.
        let Some(vis) = store.main_held(scope) else {
            return;
        };
        let s = scopes.entry(scope.namespace()).or_insert_with(|| Listed {
            at: Instant::now(),
            of: HashMap::new(),
        });
        s.of.extend(read.into_iter().filter(|(ids, _)| !any_gone(ids, &vis)));
        let n: usize = scopes.values().map(|s| s.of.len()).sum();
        if n > self.most {
            // A tenth more than is over, so the next few don't each pass over them all.
            let over = (n - self.most / 10 * 9) as u64;
            let salt = std::hash::RandomState::new();
            for s in scopes.values_mut() {
                s.of.retain(|id, _| salt.hash_one(id) % n as u64 >= over);
                s.of.shrink_to_fit();
            }
        }
    }

    fn follow(&self, ns: &str, vis: Option<&Vis>) {
        let mut scopes = self.scopes.lock().unwrap();
        match vis {
            Some(vis) => {
                if let Some(s) = scopes.get_mut(ns) {
                    s.of.retain(|ids, _| !any_gone(ids, vis));
                }
            }
            None => {
                let team = format!("{ns}__");
                scopes.retain(|n, _| n != ns && !n.starts_with(&team));
            }
        }
    }

    fn let_idle_go(&self) {
        self.scopes
            .lock()
            .unwrap()
            .retain(|_, s| s.at.elapsed() < IDLE);
    }
}

/// Whether `vis` lacks any of the episodes `ids` names.
fn any_gone(ids: &str, vis: &Vis) -> bool {
    ids.split(',').any(|id| vis.is_gone(id))
}

/// Told by [`crate::on_state`].
fn follow(ns: &str, vis: Option<&Vis>) {
    RECORDS.follow(ns, vis);
    TRACES.follow(ns, vis);
}

/// Lets go of the titles of scopes nobody listed for [`IDLE`], a look each minute.
pub(crate) async fn let_idle_go() {
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        RECORDS.let_idle_go();
        TRACES.let_idle_go();
    }
}

/// Whether this server holds what the episode `id` of `scope` is called, or what a trace that starts with it asked.
pub fn holds(scope: &Scope, id: &str) -> bool {
    let one = || std::iter::once(id);
    !RECORDS.of(scope, one()).is_empty() || !TRACES.of(scope, one()).is_empty()
}
