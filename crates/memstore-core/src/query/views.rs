//! Current values kept in memory between queries: the entities of a type a reader may see a fact of, each
//! entity's current values of one attribute, and the names of entities that have other names, as that
//! reader sees them now. They are built by the plain reads (`visible`, `current`), so they answer exactly
//! as those do, and kept while nothing they were read from changes: the same visibility state (no commit,
//! retraction, closure or retention change since), the same files in the facts table, the same reader. A
//! grouped count or a filter on a type then reads them instead of scanning and decoding every fact of the
//! type again. A value keeps what filters and grouping read (about 150 bytes), not the whole fact.
//!
//! `MEMSTORE_VIEW_FACTS` (default 200000) caps the values and entities kept; the least recently used go
//! first. 0 keeps none.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use anyhow::Result;

use crate::Vis;
use crate::search::{Col, Lit};

/// What a view holds.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum What {
    /// The entities of a type the reader may see a fact of.
    Universe(String),
    /// For a type and an attribute, each entity's current values.
    Values(String, String),
    /// Each entity with another name (an alias): all its names.
    Names,
    /// A named metric's answer, for the call (JSON) that asked for it.
    Metric(String),
}

/// An entity's current value of an attribute, as filters and grouping read it.
#[derive(Clone, Debug)]
pub(super) struct Cur {
    pub value: String,
    pub value_ref: Option<String>,
    pub value_num: Option<f64>,
    pub value_ts: Option<i64>,
    /// Typed with the view's type (not written before the scope had a schema).
    pub typed: bool,
}

impl Cur {
    /// Its value in column `c`, as `Col::of` gives a fact's; none for columns it doesn't keep.
    pub fn col(&self, c: Col) -> Option<Lit> {
        match c {
            Col::Value => Some(Lit::Str(self.value.clone())),
            Col::ValueNum => self.value_num.map(Lit::Num),
            Col::ValueTs => self.value_ts.map(Lit::Int),
            Col::ValueRef => self.value_ref.clone().map(Lit::Str),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub(super) enum View {
    Universe(Arc<BTreeSet<String>>),
    Values(Arc<HashMap<String, Vec<Cur>>>),
    Names(Arc<std::collections::BTreeMap<String, Vec<String>>>),
    Answer(Arc<serde_json::Value>),
}

impl View {
    fn size(&self) -> usize {
        match self {
            View::Universe(s) => s.len(),
            View::Values(m) => m.values().map(Vec::len).sum(),
            View::Names(m) => m.values().map(Vec::len).sum(),
            // A group or a cited fact weighs about what a kept value does.
            View::Answer(a) if a["rows"].is_array() => a["rows"].as_array().map_or(1, |r| {
                r.iter()
                    .map(|r| 1 + r["cites"].as_array().map_or(0, Vec::len))
                    .sum()
            }),
            View::Answer(a) => a["groups"].as_array().map_or(1, |g| {
                g.iter()
                    .map(|g| {
                        1 + g["members"].as_array().map_or(0, |m| {
                            m.iter()
                                .map(|m| m["facts"].as_array().map_or(1, Vec::len))
                                .sum()
                        })
                    })
                    .sum()
            }),
        }
    }
}

/// What a view was read from, and what it holds.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Key {
    /// The visibility state's address. The entry holds it weakly, so no other state takes the address
    /// while the entry lives.
    vis: usize,
    /// The facts table's current files (see `crate::search::files_stamp`).
    files: u64,
    /// The reader's ACL entries: all that decides what they see.
    tokens: Arc<Vec<String>>,
    what: What,
}

impl Key {
    pub(super) fn new(vis: &Arc<Vis>, files: u64, tokens: &Arc<Vec<String>>, what: What) -> Key {
        Key {
            vis: Arc::as_ptr(vis) as usize,
            files,
            tokens: tokens.clone(),
            what,
        }
    }
}

struct Entry {
    vis: Weak<Vis>,
    view: Arc<tokio::sync::OnceCell<View>>,
    size: usize,
    used: u64,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<Key, Entry>,
    size: usize,
    clock: u64,
}

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);

fn budget() -> usize {
    static BUDGET: LazyLock<usize> = LazyLock::new(|| {
        std::env::var("MEMSTORE_VIEW_FACTS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(200_000)
    });
    *BUDGET
}

/// The view `key` names: kept, or built by `build` (once, however many readers ask for it at the same
/// time) and kept within the budget.
pub(super) async fn get_or_build<F, Fut>(key: Key, vis: &Arc<Vis>, build: F) -> Result<View>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<View>>,
{
    let cell = {
        let mut c = CACHE.lock().unwrap();
        c.clock += 1;
        let clock = c.clock;
        let e = c.entries.entry(key.clone()).or_insert_with(|| Entry {
            vis: Arc::downgrade(vis),
            view: Default::default(),
            size: 0,
            used: clock,
        });
        e.used = clock;
        e.view.clone()
    };
    let view = cell.get_or_try_init(build).await?.clone();
    let mut c = CACHE.lock().unwrap();
    let c = &mut *c;
    if let Some(e) = c.entries.get_mut(&key)
        && e.size == 0
    {
        e.size = view.size().max(1);
        c.size += e.size;
    }
    // Views of states no reader holds any more can't be asked for again.
    c.entries.retain(|_, e| {
        let live = e.vis.strong_count() > 0;
        if !live {
            c.size -= e.size;
        }
        live
    });
    while c.size > budget() {
        let Some(oldest) = c
            .entries
            .iter()
            .filter(|(_, e)| e.size > 0)
            .min_by_key(|(_, e)| e.used)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        if let Some(e) = c.entries.remove(&oldest) {
            c.size -= e.size;
        }
    }
    Ok(view)
}
