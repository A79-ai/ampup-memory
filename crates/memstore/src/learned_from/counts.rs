//! What each source taught, counted once for every reader of a state ([`Counts`]), and made from the last state's
//! counts by counting only what was written since.
//!
//! A reader sees an episode exactly when one of their ACL entries grants it ([`crate::Vis::entry_places`]), so the
//! episodes granted by the same entries (a *class*) are read by the same readers, and a fact by whoever reads every
//! class its episodes are in (its *audience*), and a fact read under a lens only by a reader with its lenses. The
//! counts are kept by audience, lenses and the groups of sources the fact's episodes are in ([`Cell`]): how many
//! facts, how many current, the newest, and how many about each entity.
//! A reader's answer adds up the cells whose audience they are in, and each episode they read; a fact the index
//! can't vouch for ([`super::index::Stated::exact`]) is read row by row as before.
//!
//! - **Made from the last state's**: a state made from the last with only new writes ([`super::index`]'s gate holds,
//!   no episodes file let go of, no episode written again) counts only the batches and files added. Anything else
//!   (an ACL widened, a pending commit landed, a row of an episode counted before) counts every row again.
//! - **No name kept**: an entity, a source, an ACL entry and a lens are each told by a hash of their name, and named
//!   (a lens read) from the table's rows when an answer is made; every loss drops the counts with the scope's index
//!   ([`crate::on_loss`]). Two lenses whose names hash alike are told apart by name, or the counts answer nothing.
//! - **Answered alike or not at all**: an ask by a prefix narrower than a group of sources ([`super::group`]) is
//!   answered as before.

use std::collections::{HashMap, HashSet};
use std::hash::Hasher;
use std::sync::{Arc, Weak};

use arrow_array::cast::AsArray;
use arrow_array::{Array, RecordBatch};
use serde_json::Value;

use super::index::{self, NEVER, NO_PLACE};
use super::{Ask, Micros, Read, Tally, group, text};

/// No class, group or cell.
const NONE: u32 = u32::MAX;

/// The episodes table's files as the table cache holds them, by key.
pub type Files = HashMap<String, Arc<Vec<RecordBatch>>>;

/// A name's hash: what the counts know it by.
fn hash64(s: &str) -> u64 {
    // FNV-1a, then SplitMix64's finalizer.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h = (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// A map keyed by numbers the counts make (hashes, numbers, lists of them): hashed by a multiply, as no caller
/// chooses them.
type Fast<K, V> = HashMap<K, V, std::hash::BuildHasherDefault<Mix>>;

/// [`Fast`]'s hasher.
#[derive(Default)]
struct Mix(u64);

impl Hasher for Mix {
    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 29)
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.write_u64(*b as u64);
        }
    }
    fn write_u32(&mut self, n: u32) {
        self.write_u64(n as u64);
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
}

/// A state's counts: of its episodes, its classes and its facts.
pub struct Counts {
    /// The state they were counted at ([`crate::Vis::build`]) and the index's state of the facts snapshot.
    build: u64,
    stated: Weak<index::Stated>,
    eps: Arc<Episodes>,
    classes: Arc<Classes>,
    cells: Arc<Cells>,
}

impl Counts {
    pub fn bytes(&self) -> usize {
        self.eps.bytes() + self.classes.bytes() + self.cells.bytes()
    }

    /// Whether these name `name` (hold its hash) as a group of sources or an entity: for a test.
    pub fn names(&self, name: &str) -> bool {
        let h = hash64(name);
        self.eps.groups.contains_key(&h) || self.cells.entity_ix.contains_key(&h)
    }

    /// The counts of `held` (the index of the facts snapshot `rows` at `vis`) with the episodes table's `files`:
    /// `last`, if they are of the same, else made from `last` where they may be (in place, when no ask holds them),
    /// else counted anew. Also says how, when they were made.
    pub fn of(
        last: Option<Arc<Counts>>,
        held: &index::Held,
        rows: &[RecordBatch],
        files: &Files,
        vis: &crate::Vis,
    ) -> (Arc<Counts>, Option<&'static str>) {
        if let Some(c) = &last
            && c.build == vis.build()
            && c.stated
                .upgrade()
                .is_some_and(|s| Arc::ptr_eq(&s, &held.state))
            && c.eps.same_files(files)
        {
            return (last.expect("last"), None);
        }
        let (eps, classes, cells) = match last.map(Arc::try_unwrap) {
            Some(Ok(c)) => (Some(c.eps), Some(c.classes), Some(c.cells)),
            Some(Err(c)) => (
                Some(c.eps.clone()),
                Some(c.classes.clone()),
                Some(c.cells.clone()),
            ),
            None => (None, None, None),
        };
        let mut anew = vec![];
        let eps = match eps.filter(|e| e.holds(files, vis)) {
            Some(e) if e.same_files(files) => e,
            Some(e) => {
                let mut e = Arc::unwrap_or_clone(e);
                match e.tell(files, vis, true) {
                    true => Arc::new(e),
                    false => {
                        anew.push("episodes");
                        Arc::new(Episodes::told(files, vis))
                    }
                }
            }
            None => {
                anew.push("episodes");
                Arc::new(Episodes::told(files, vis))
            }
        };
        let now = Arc::new(Classes::of(vis));
        let cells = match cells.filter(|c| {
            classes.as_ref().is_some_and(|k| k.held_by(&now)) && c.extends(&held.state, &eps)
        }) {
            Some(c) if c.told == rows.len() => c,
            Some(c) => {
                let mut c = Arc::unwrap_or_clone(c);
                c.tell(rows, held, &eps, &now);
                Arc::new(c)
            }
            None => {
                anew.push("facts");
                let mut c = Cells {
                    lineage: held.state.lineage,
                    ..Default::default()
                };
                c.tell(rows, held, &eps, &now);
                Arc::new(c)
            }
        };
        let how = match anew.as_slice() {
            [] => "added",
            ["episodes"] => "episodes anew",
            [_] => "facts anew",
            _ => "anew",
        };
        let counts = Counts {
            build: vis.build(),
            stated: Arc::downgrade(&held.state),
            eps,
            classes: now,
            cells,
        };
        (Arc::new(counts), Some(how))
    }
}

/// Where an episode's row is and what the tally reads of it.
#[derive(Clone, Copy)]
struct EpAt {
    file: u32,
    batch: u32,
    row: u32,
    group: u32,
    occurred: i64,
    recorded: i64,
}

/// Each place's episode as [`super::episodes_in_place`] reads it: the first row of a committed commit met in the
/// table of an episode the state places.
#[derive(Clone)]
struct Episodes {
    /// The files told, each by its key, held weakly as the table cache holds them.
    files: Vec<(String, Weak<Vec<RecordBatch>>)>,
    known: HashMap<String, u32>,
    /// By place.
    at: Vec<Option<EpAt>>,
    /// Each group by its name's hash, and of each, a place whose source names it.
    groups: Fast<u64, u32>,
    group_at: Vec<u32>,
    /// The state's removals and full build, and how many commits it held ([`crate::Vis::removals`]).
    removals: u64,
    full_at: std::time::Instant,
    committed: usize,
    /// The commits of rows read by no one for their commit not committed, and the episodes of committed rows the
    /// state had no place for: either one now makes those rows read.
    pending: HashSet<String>,
    unplaced: HashSet<String>,
}

impl Episodes {
    fn told(files: &Files, vis: &crate::Vis) -> Episodes {
        let mut e = Episodes {
            files: vec![],
            known: HashMap::new(),
            at: vec![],
            groups: Fast::default(),
            group_at: vec![],
            removals: vis.removals,
            full_at: vis.full_build_at(),
            committed: vis.committed.len(),
            pending: HashSet::new(),
            unplaced: HashSet::new(),
        };
        e.tell(files, vis, false);
        e
    }

    /// Whether what these told holds at `vis` with `files`, so the files added since may be told on: no file told
    /// gone or rewritten, nothing lost, no row read by no one read now. (An added row of an episode told before can't
    /// be told on: its first row met may be another, [`Episodes::tell`].)
    fn holds(&self, files: &Files, vis: &crate::Vis) -> bool {
        vis.removals == self.removals
            && vis.full_build_at() == self.full_at
            && vis.committed.len() >= self.committed
            && self.files_held(files)
            && !self.pending.iter().any(|c| vis.committed.contains(c))
            && !self.unplaced.iter().any(|e| vis.episode_place(e).is_some())
    }

    /// Whether `files` are the files told.
    fn same_files(&self, files: &Files) -> bool {
        self.files.len() == files.len() && self.files_held(files)
    }

    /// Whether every file told is in `files` as told.
    fn files_held(&self, files: &Files) -> bool {
        self.files.iter().all(|(key, w)| {
            files
                .get(key)
                .is_some_and(|f| w.strong_count() > 0 && std::ptr::eq(w.as_ptr(), Arc::as_ptr(f)))
        })
    }

    /// Tells the rows of each file of `files` not told yet, in the order [`super::episodes_in_place`] meets them.
    /// `added`: of files added since, when a row of an episode told before can't be told (false).
    fn tell(&mut self, files: &Files, vis: &crate::Vis, added: bool) -> bool {
        for (key, bs) in files {
            if self.known.contains_key(key) {
                continue;
            }
            let f = self.files.len() as u32;
            self.files.push((key.clone(), Arc::downgrade(bs)));
            self.known.insert(key.clone(), f);
            for (bi, b) in bs.iter().enumerate() {
                let (commit, id, source) = (
                    text(b, "commit_id"),
                    text(b, "episode_id"),
                    text(b, "source"),
                );
                let (at, recorded) = (Micros::of(b, "occurred_at"), Micros::of(b, "recorded_at"));
                for i in 0..b.num_rows() {
                    let c = commit.value(i);
                    if !vis.committed.contains(c) {
                        if !self.pending.contains(c) {
                            self.pending.insert(c.to_string());
                        }
                        continue;
                    }
                    let Some(p) = vis.episode_place(id.value(i)) else {
                        if !self.unplaced.contains(id.value(i)) {
                            self.unplaced.insert(id.value(i).to_string());
                        }
                        continue;
                    };
                    let p = p as usize;
                    if self.at.len() <= p {
                        self.at.resize(p + 1, None);
                    }
                    if self.at[p].is_some() {
                        if added {
                            return false;
                        }
                        continue;
                    }
                    let g = self.groups.len() as u32;
                    let g = *self
                        .groups
                        .entry(hash64(&group(source.value(i))))
                        .or_insert_with(|| {
                            self.group_at.push(p as u32);
                            g
                        });
                    self.at[p] = Some(EpAt {
                        file: f,
                        batch: bi as u32,
                        row: i as u32,
                        group: g,
                        occurred: at.at(i).unwrap_or_default(),
                        recorded: recorded.at(i).unwrap_or_default(),
                    });
                }
            }
        }
        true
    }

    /// The source of the episode at `at`, from `files` (None if `files` doesn't hold its file as told).
    fn source<'a>(&self, files: &'a Files, at: &EpAt) -> Option<&'a str> {
        let (key, w) = &self.files[at.file as usize];
        let f = files
            .get(key)
            .filter(|f| std::ptr::eq(w.as_ptr(), Arc::as_ptr(f)))?;
        Some(text(&f[at.batch as usize], "source").value(at.row as usize))
    }

    fn bytes(&self) -> usize {
        self.files.len() * 96
            + self.at.capacity() * std::mem::size_of::<Option<EpAt>>()
            + self.groups.len() * 24
            + self.group_at.capacity() * 4
            + self
                .pending
                .iter()
                .chain(&self.unplaced)
                .map(|s| s.capacity() + 40)
                .sum::<usize>()
    }
}

/// Each place's class: the ACL entries granting it, each by its hash.
struct Classes {
    of: Vec<u32>,
    entries: Vec<Box<[u64]>>,
    /// Of each class, a place in it: a reader reads the class if they read it.
    rep: Vec<u32>,
}

impl Classes {
    fn of(vis: &crate::Vis) -> Classes {
        let mut pairs: Vec<(u32, u64)> = vec![];
        for (entry, places) in vis.entry_places() {
            let h = hash64(entry);
            pairs.extend(places.iter().map(|p| (p, h)));
        }
        pairs.sort_unstable();
        pairs.dedup();
        let mut out = Classes {
            of: vec![],
            entries: vec![],
            rep: vec![],
        };
        let mut ix: Fast<Box<[u64]>, u32> = Fast::default();
        let mut at = 0;
        while at < pairs.len() {
            let p = pairs[at].0;
            let mut end = at;
            while end < pairs.len() && pairs[end].0 == p {
                end += 1;
            }
            let set: Box<[u64]> = pairs[at..end].iter().map(|(_, h)| *h).collect();
            let n = ix.len() as u32;
            let c = *ix.entry(set.clone()).or_insert_with(|| {
                out.entries.push(set);
                out.rep.push(p);
                n
            });
            if out.of.len() <= p as usize {
                out.of.resize(p as usize + 1, NONE);
            }
            out.of[p as usize] = c;
            at = end;
        }
        out
    }

    fn class(&self, place: u32) -> u32 {
        self.of.get(place as usize).copied().unwrap_or(NONE)
    }

    /// Whether `now` grants each place these do as these do.
    fn held_by(&self, now: &Classes) -> bool {
        self.of.iter().enumerate().all(|(p, &c)| {
            let n = now.class(p as u32);
            match (c, n) {
                (NONE, NONE) => true,
                (NONE, _) | (_, NONE) => false,
                _ => self.entries[c as usize] == now.entries[n as usize],
            }
        })
    }

    fn bytes(&self) -> usize {
        self.of.capacity() * 4
            + self.rep.capacity() * 4
            + self.entries.iter().map(|e| e.len() * 8 + 16).sum::<usize>()
    }
}

/// The facts of one audience (the classes of their episodes), one set of lenses and one set of groups (of their
/// sources).
#[derive(Clone)]
struct Cell {
    audience: u32,
    /// [`NONE`]: read without a lens.
    lens: u32,
    groups: Box<[u32]>,
    facts: usize,
    current: usize,
    last_fact: Option<i64>,
    /// By entity, as [`Cells::entities`] numbers them.
    entities: Fast<u32, usize>,
}

/// Every fact the index counts as its run is, in cells.
#[derive(Clone, Default)]
struct Cells {
    audiences: Vec<Box<[u32]>>,
    audience_ix: Fast<Box<[u32]>, u32>,
    cells: Vec<Cell>,
    cell_ix: Fast<(u32, u32, Box<[u32]>), u32>,
    /// Each set of lenses by its names' hash, and of each, a row (batch, row) tagged with it.
    lens_ix: Fast<u64, u32>,
    lens_at: Vec<(u32, u32)>,
    /// Two sets of lenses whose names hash alike: the counts answer nothing.
    collided: bool,
    /// Each entity by its name's hash, and of each, the row (batch, row) that names it.
    entity_ix: Fast<u64, u32>,
    entity_at: Vec<(u32, u32)>,
    /// The batches told, of the index's state of this lineage ([`index::Stated::lineage`]).
    told: usize,
    lineage: u64,
    /// The places runs told cite that no episode row was told of: one told since changes their cells.
    missing: HashSet<u32>,
}

impl Cells {
    /// Whether these may be told on to `state`'s batches: of its lineage, and no place they found no episode for
    /// found since.
    fn extends(&self, state: &index::Stated, eps: &Episodes) -> bool {
        self.lineage == state.lineage
            && self.told <= state.runs.len()
            && !self
                .missing
                .iter()
                .any(|p| eps.at.get(*p as usize).is_some_and(Option::is_some))
    }

    /// Counts each batch of `rows` from the first not told, as [`super::facts_indexed`] reads a reader who reads
    /// every run's episodes: each row counted as its run is, in its run's cell.
    fn tell(
        &mut self,
        rows: &[RecordBatch],
        held: &index::Held,
        eps: &Episodes,
        classes: &Classes,
    ) {
        let state = &held.state;
        let mut audience: Vec<u32> = vec![];
        let mut groups: Vec<u32> = vec![];
        // Each set of lenses' names, as met here.
        let mut named: HashMap<u32, String> = HashMap::new();
        for at in self.told..rows.len() {
            let (b, x) = (&rows[at], &held.batches[at]);
            let (exact, skip, lensed, runs) = (
                &state.exact[at],
                &state.skip[at],
                &state.lensed[at],
                &state.runs[at],
            );
            let entity = text(b, "entity");
            let tags = b.column_by_name("tags").map(|a| a.as_string::<i32>());
            let (from, to) = (Micros::of(b, "valid_from"), Micros::of(b, "valid_to"));
            let (mut e, mut g, mut l) = (0, 0, 0);
            // Of this batch, each `tags` value's lenses; of this run, each lens's cell.
            let mut by_tags: HashMap<&str, u32> = HashMap::new();
            let mut lens_cells: Vec<(u32, u32)> = vec![];
            for (r, &(start, len)) in runs.iter().enumerate() {
                lens_cells.clear();
                let (first, end) = (x.runs[r], x.runs.get(r + 1).copied().unwrap_or(x.rows()));
                let cell = match start {
                    NO_PLACE => None,
                    _ => {
                        let places = &state.places[start as usize..(start + len) as usize];
                        audience.clear();
                        audience.extend(places.iter().map(|p| classes.class(*p)));
                        groups.clear();
                        for p in places {
                            match eps.at.get(*p as usize).and_then(|a| a.as_ref()) {
                                Some(a) => groups.push(a.group),
                                None => {
                                    self.missing.insert(*p);
                                }
                            }
                        }
                        audience.sort_unstable();
                        audience.dedup();
                        groups.sort_unstable();
                        groups.dedup();
                        // No reader reads a class no entry grants; a fact of no group counts toward no source.
                        (!audience.contains(&NONE) && !groups.is_empty())
                            .then(|| self.cell(&audience, NONE, &groups))
                    }
                };
                let Some(plain) = cell else {
                    while e < exact.len() && exact[e] < end {
                        e += 1;
                    }
                    while g < skip.len() && skip[g] < end {
                        g += 1;
                    }
                    while l < lensed.len() && lensed[l] < end {
                        l += 1;
                    }
                    continue;
                };
                for i in first..end {
                    if e < exact.len() && exact[e] == i {
                        e += 1;
                        continue;
                    }
                    if g < skip.len() && skip[g] == i {
                        g += 1;
                        continue;
                    }
                    let i = i as usize;
                    if x.kinds[i] == NEVER {
                        continue;
                    }
                    let cell = match l < lensed.len() && lensed[l] == i as u32 {
                        false => plain,
                        true => {
                            l += 1;
                            let raw = tags.filter(|t| !t.is_null(i)).map_or("", |t| t.value(i));
                            let lens = match by_tags.get(raw) {
                                Some(lens) => *lens,
                                None => {
                                    let lens = self.lens(rows, at, i, &mut named);
                                    by_tags.insert(raw, lens);
                                    lens
                                }
                            };
                            match lens_cells.iter().find(|(k, _)| *k == lens) {
                                Some((_, c)) => *c,
                                None => {
                                    let c = self.cell(&audience, lens, &groups);
                                    lens_cells.push((lens, c));
                                    c
                                }
                            }
                        }
                    };
                    let n = self.entity_ix.len() as u32;
                    let id = *self
                        .entity_ix
                        .entry(hash64(entity.value(i)))
                        .or_insert_with(|| {
                            self.entity_at.push((at as u32, i as u32));
                            n
                        });
                    let c = &mut self.cells[cell as usize];
                    c.facts += 1;
                    c.current += usize::from(to.at(i).is_none());
                    c.last_fact = c.last_fact.max(Some(from.at(i).unwrap_or_default()));
                    *c.entities.entry(id).or_default() += 1;
                }
            }
        }
        self.told = rows.len();
    }

    /// The lenses of row `i` of batch `at`, numbered: by their names' hash, told apart by name from the set first
    /// met with that hash (`named` holds the names of those met in this telling).
    fn lens(
        &mut self,
        rows: &[RecordBatch],
        at: usize,
        i: usize,
        named: &mut HashMap<u32, String>,
    ) -> u32 {
        let name = lens_names(&rows[at], i);
        let n = self.lens_ix.len() as u32;
        let id = *self.lens_ix.entry(hash64(&name)).or_insert_with(|| {
            self.lens_at.push((at as u32, i as u32));
            n
        });
        let first = named.entry(id).or_insert_with(|| {
            let (b, r) = self.lens_at[id as usize];
            lens_names(&rows[b as usize], r as usize)
        });
        if *first != name {
            self.collided = true;
        }
        id
    }

    fn cell(&mut self, audience: &[u32], lens: u32, groups: &[u32]) -> u32 {
        let n = self.audience_ix.len() as u32;
        let a = *self.audience_ix.entry(audience.into()).or_insert_with(|| {
            self.audiences.push(audience.into());
            n
        });
        let n = self.cell_ix.len() as u32;
        *self
            .cell_ix
            .entry((a, lens, groups.into()))
            .or_insert_with(|| {
                self.cells.push(Cell {
                    audience: a,
                    lens,
                    groups: groups.into(),
                    facts: 0,
                    current: 0,
                    last_fact: None,
                    entities: Fast::default(),
                });
                n
            })
    }

    fn bytes(&self) -> usize {
        self.audiences
            .iter()
            .map(|a| a.len() * 4 + 40)
            .sum::<usize>()
            * 2
            + self
                .cells
                .iter()
                .map(|c| c.groups.len() * 8 + 120 + c.entities.capacity() * 24)
                .sum::<usize>()
            + self.entity_ix.capacity() * 16
            + self.entity_at.capacity() * 8
            + self.lens_ix.capacity() * 16
            + self.lens_at.capacity() * 8
            + self.missing.capacity() * 8
    }
}

/// The lens tags of row `i` of `b`, sorted, joined.
fn lens_names(b: &RecordBatch, i: usize) -> String {
    let tags = b.column_by_name("tags").map(|a| a.as_string::<i32>());
    let mut names: Vec<&str> = tags
        .filter(|t| !t.is_null(i))
        .map(|t| t.value(i))
        .unwrap_or_default()
        .split(',')
        .filter(|t| crate::is_lens_tag(t))
        .collect();
    names.sort_unstable();
    names.dedup();
    names.join(",")
}

/// The tags of row `i` of `b`, as the `tags` column holds them.
fn tags_of(b: &RecordBatch, i: usize) -> Option<&str> {
    b.column_by_name("tags")
        .map(|a| a.as_string::<i32>())
        .filter(|t| !t.is_null(i))
        .map(|t| t.value(i))
}

/// The answer to `ask` for `reading` from `counts`, with the facts the index reads row by row in `exact`
/// ([`super::facts_in_place`] of [`index::Stated::exact`]): None when an asked prefix is narrower than a group of
/// sources the reader reads (the counts are by group), or a file the counts name isn't in `files`.
pub fn answer<'a>(
    counts: &Counts,
    files: &'a Files,
    rows: &'a [RecordBatch],
    reading: &crate::Reading,
    ask: &Ask,
    exact: &Read<'a>,
) -> Option<Value> {
    let (eps, classes, cells) = (&counts.eps, &counts.classes, &counts.cells);
    if cells.collided {
        return None;
    }
    let read_class: Vec<bool> = classes.rep.iter().map(|p| reading.sees_place(*p)).collect();
    let reads = |p: usize| {
        let c = classes.class(p as u32);
        c != NONE && read_class[c as usize]
    };
    // Each group's episodes the reader reads.
    let mut sums: Vec<Tally> = (0..eps.group_at.len()).map(|_| Tally::default()).collect();
    for (p, a) in eps.at.iter().enumerate() {
        let Some(a) = a else { continue };
        if !reads(p) {
            continue;
        }
        let t = &mut sums[a.group as usize];
        t.episodes += 1;
        t.last_written = t.last_written.max(Some(a.recorded));
        t.last_occurred = t.last_occurred.max(Some(a.occurred));
        t.first_occurred = Some(t.first_occurred.map_or(a.occurred, |f| f.min(a.occurred)));
        t.since += usize::from(ask.since.is_some_and(|s| a.occurred >= s));
    }
    // Each group read's name, and the sources it counts toward.
    let mut keys: Vec<String> = ask.prefixes.clone().unwrap_or_default();
    let mut of_group: Vec<Vec<usize>> = vec![vec![]; sums.len()];
    for (g, t) in sums.iter().enumerate() {
        if t.episodes == 0 {
            continue;
        }
        let at = eps.at[eps.group_at[g] as usize].as_ref()?;
        let name = group(eps.source(files, at)?);
        of_group[g] = match &ask.prefixes {
            None => {
                keys.push(name);
                vec![keys.len() - 1]
            }
            Some(prefixes) => {
                if prefixes
                    .iter()
                    .any(|p| p.len() > name.len() && p.starts_with(&name))
                {
                    return None;
                }
                prefixes
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| name.starts_with(p.as_str()))
                    .map(|(i, _)| i)
                    .collect()
            }
        };
    }
    let mut tallies: Vec<Tally<'a>> = keys.iter().map(|_| Tally::default()).collect();
    for (g, sum) in sums.iter().enumerate() {
        for &k in &of_group[g] {
            let t = &mut tallies[k];
            t.episodes += sum.episodes;
            t.last_written = t.last_written.max(sum.last_written);
            t.last_occurred = t.last_occurred.max(sum.last_occurred);
            t.first_occurred = match (t.first_occurred, sum.first_occurred) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            t.since += sum.since;
        }
    }
    // The cells of every audience the reader is in.
    let mut names: Vec<Option<&'a str>> = vec![None; cells.entity_at.len()];
    let mut texts: HashMap<u32, crate::Text<'a>> = HashMap::new();
    let mut name = |id: u32| -> &'a str {
        if let Some(n) = names[id as usize] {
            return n;
        }
        let (b, r) = cells.entity_at[id as usize];
        let n = texts
            .entry(b)
            .or_insert_with(|| text(&rows[b as usize], "entity"))
            .value(r as usize);
        names[id as usize] = Some(n);
        n
    };
    let read_audience: Vec<bool> = cells
        .audiences
        .iter()
        .map(|a| a.iter().all(|c| read_class[*c as usize]))
        .collect();
    let read_lens: Vec<bool> = cells
        .lens_at
        .iter()
        .map(|(b, r)| reading.reads_tags(tags_of(&rows[*b as usize], *r as usize)))
        .collect();
    let mut at: Vec<usize> = vec![];
    for c in &cells.cells {
        if !read_audience[c.audience as usize] || (c.lens != NONE && !read_lens[c.lens as usize]) {
            continue;
        }
        at.clear();
        for g in c.groups.iter() {
            at.extend(&of_group[*g as usize]);
        }
        at.sort_unstable();
        at.dedup();
        if at.is_empty() {
            continue;
        }
        let named: Vec<(&'a str, usize)> = c.entities.iter().map(|(e, n)| (name(*e), *n)).collect();
        for &k in &at {
            let t = &mut tallies[k];
            t.facts += c.facts;
            t.current += c.current;
            t.last_fact = t.last_fact.max(c.last_fact);
            for (e, n) in &named {
                *t.entities.entry(e).or_default() += n;
            }
        }
    }
    // The facts read row by row.
    for f in &exact.facts {
        at.clear();
        for &p in &exact.places[f.cited.clone()] {
            if let Some(Some(a)) = eps.at.get(p as usize) {
                at.extend(&of_group[a.group as usize]);
            }
        }
        at.sort_unstable();
        at.dedup();
        for &k in &at {
            let t = &mut tallies[k];
            t.facts += 1;
            t.current += usize::from(f.current);
            t.last_fact = t.last_fact.max(Some(f.valid_from));
            *t.entities.entry(f.entity).or_default() += 1;
        }
    }
    Some(super::output(keys, tallies, ask))
}
