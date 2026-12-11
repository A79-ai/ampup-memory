//! What visibility states hold in memory: an estimate of each part's heap bytes, counted once however many states
//! share the part ([`Counted`], [`vis_bytes`]), and the maps successive states share rather than each copying
//! them whole ([`Layered`]).

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::Hash;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The estimated heap bytes of every part of a visibility state alive now, held by a cached state or not.
static VIS_BYTES: AtomicUsize = AtomicUsize::new(0);

/// The estimated heap bytes visibility states hold now, each shared part counted once.
pub fn vis_bytes() -> usize {
    VIS_BYTES.load(Ordering::Relaxed)
}

/// An estimate of the heap bytes a value holds, beyond its own size. What an `Arc` points at is counted where it
/// is made ([`Counted`]), not by each holder.
pub trait HeapSize {
    fn heap(&self) -> usize;
}

macro_rules! no_heap {
    ($($t:ty),*) => {
        $(impl HeapSize for $t {
            fn heap(&self) -> usize {
                0
            }
        })*
    };
}
no_heap!(
    (),
    bool,
    u32,
    u64,
    i64,
    usize,
    &'static str,
    crate::origin::Origin
);

impl HeapSize for String {
    fn heap(&self) -> usize {
        self.capacity()
    }
}

/// A UUID's bytes are inline; any other id's text counts at its share ([`crate::FactId::heap_share`]).
impl HeapSize for crate::FactId {
    fn heap(&self) -> usize {
        self.heap_share()
    }
}

impl<T: ?Sized> HeapSize for Arc<T> {
    fn heap(&self) -> usize {
        0
    }
}

impl<T: HeapSize> HeapSize for Option<T> {
    fn heap(&self) -> usize {
        self.as_ref().map_or(0, T::heap)
    }
}

impl<A: HeapSize, B: HeapSize> HeapSize for (A, B) {
    fn heap(&self) -> usize {
        self.0.heap() + self.1.heap()
    }
}

impl<A: HeapSize, B: HeapSize, C: HeapSize> HeapSize for (A, B, C) {
    fn heap(&self) -> usize {
        self.0.heap() + self.1.heap() + self.2.heap()
    }
}

impl<T: HeapSize> HeapSize for Vec<T> {
    fn heap(&self) -> usize {
        self.capacity() * size_of::<T>() + self.iter().map(T::heap).sum::<usize>()
    }
}

impl<K: HeapSize, V: HeapSize, S> HeapSize for HashMap<K, V, S> {
    fn heap(&self) -> usize {
        // A table of buckets with a control byte each, at most 7/8 full.
        self.capacity() * (size_of::<(K, V)>() + 1) * 8 / 7
            + self.iter().map(|(k, v)| k.heap() + v.heap()).sum::<usize>()
    }
}

impl<K: HeapSize, S> HeapSize for HashSet<K, S> {
    fn heap(&self) -> usize {
        self.capacity() * (size_of::<K>() + 1) * 8 / 7 + self.iter().map(K::heap).sum::<usize>()
    }
}

impl<K: HeapSize, V: HeapSize> HeapSize for BTreeMap<K, V> {
    fn heap(&self) -> usize {
        // Nodes of up to 11 entries, about two thirds full.
        self.len() * size_of::<(K, V)>() * 3 / 2
            + self.iter().map(|(k, v)| k.heap() + v.heap()).sum::<usize>()
    }
}

impl<K: HeapSize> HeapSize for BTreeSet<K> {
    fn heap(&self) -> usize {
        self.len() * size_of::<K>() * 3 / 2 + self.iter().map(K::heap).sum::<usize>()
    }
}

impl HeapSize for roaring::RoaringBitmap {
    fn heap(&self) -> usize {
        self.serialized_size()
    }
}

/// A part of a visibility state with its heap bytes counted in [`vis_bytes`] while it lives: made once, and shared
/// (in an `Arc`) by every state that holds it as it is.
pub struct Counted<T: HeapSize> {
    value: T,
    bytes: usize,
}

impl<T: HeapSize> Counted<T> {
    pub fn new(value: T) -> Self {
        let bytes = value.heap();
        VIS_BYTES.fetch_add(bytes, Ordering::Relaxed);
        Counted { value, bytes }
    }

    /// Change the value, counting what it holds after.
    pub fn edit<R>(&mut self, f: impl FnOnce(&mut T) -> R) -> R {
        let out = f(&mut self.value);
        let bytes = self.value.heap();
        VIS_BYTES.fetch_add(bytes, Ordering::Relaxed);
        VIS_BYTES.fetch_sub(self.bytes, Ordering::Relaxed);
        self.bytes = bytes;
        out
    }
}

impl<T: HeapSize + Default> Default for Counted<T> {
    fn default() -> Self {
        Counted::new(T::default())
    }
}

impl<T: HeapSize + Clone> Clone for Counted<T> {
    fn clone(&self) -> Self {
        VIS_BYTES.fetch_add(self.bytes, Ordering::Relaxed);
        Counted {
            value: self.value.clone(),
            bytes: self.bytes,
        }
    }
}

impl<T: HeapSize> Drop for Counted<T> {
    fn drop(&mut self) {
        VIS_BYTES.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

impl<T: HeapSize> Deref for Counted<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T: HeapSize + PartialEq> PartialEq for Counted<T> {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

/// [`Counted`], shared.
pub type Shared<T> = Arc<Counted<T>>;

/// `value`, counted and shared.
pub fn shared<T: HeapSize>(value: T) -> Shared<T> {
    Arc::new(Counted::new(value))
}

/// Change a shared part: copied first when another state holds it too.
pub fn edit<T: HeapSize + Clone, R>(part: &mut Shared<T>, f: impl FnOnce(&mut T) -> R) -> R {
    Arc::make_mut(part).edit(f)
}

/// A number of bytes held, counted as a part ([`Counted`]): what a state holds of its own, outside its shared parts.
#[derive(Clone, Default)]
pub struct Bytes(pub usize);

impl HeapSize for Bytes {
    fn heap(&self) -> usize {
        self.0
    }
}

/// The fewest entries a [`Layered`] part's delta holds before it is merged into a new base, whatever the base's size.
const MERGE_AT_LEAST: usize = 4096;

/// Whether a delta of `delta` entries over a base of `base` is merged into a new base: past an eighth of the base,
/// so a delta each state copies stays small next to the base they share.
fn merge_due(delta: usize, base: usize) -> bool {
    delta > MERGE_AT_LEAST.max(base / 8)
}

/// A map successive visibility states share: a base every state made from it holds, the entries added since in a
/// delta of each state's own, and the base's keys taken out since ([`Layered::without`]). A state made from the last
/// one copies the delta and what was taken out, not the whole map, and both are merged into a new base once they grow
/// past an eighth of it. Two are equal when they hold the same entries, however they are layered.
pub struct Layered<K: HeapSize, V: HeapSize> {
    base: Shared<HashMap<K, V>>,
    delta: Shared<HashMap<K, V>>,
    /// Keys of the base taken out since: none of them is in the delta, and the base's entry is passed over.
    removed: Shared<HashSet<K>>,
    /// Whether a key of the delta is in the base too (written again): the base's entry is passed over.
    shadows: bool,
    len: usize,
}

impl<K: HeapSize, V: HeapSize> Clone for Layered<K, V> {
    fn clone(&self) -> Self {
        Layered {
            base: self.base.clone(),
            delta: self.delta.clone(),
            removed: self.removed.clone(),
            shadows: self.shadows,
            len: self.len,
        }
    }
}

impl<K: HeapSize + Hash + Eq, V: HeapSize> Default for Layered<K, V> {
    fn default() -> Self {
        Layered::new(HashMap::new())
    }
}

impl<K: HeapSize + Hash + Eq, V: HeapSize> From<HashMap<K, V>> for Layered<K, V> {
    fn from(map: HashMap<K, V>) -> Self {
        Layered::new(map)
    }
}

impl<K: HeapSize + Hash + Eq, V: HeapSize> Layered<K, V> {
    pub fn new(map: HashMap<K, V>) -> Self {
        Layered {
            len: map.len(),
            base: shared(map),
            delta: shared(HashMap::new()),
            removed: shared(HashSet::new()),
            shadows: false,
        }
    }

    pub fn get<Q: Hash + Eq + ?Sized>(&self, k: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        match self.delta.is_empty() && self.removed.is_empty() {
            true => self.base.get(k),
            false => self
                .delta
                .get(k)
                .or_else(|| match self.removed.contains(k) {
                    true => None,
                    false => self.base.get(k),
                }),
        }
    }

    pub fn contains_key<Q: Hash + Eq + ?Sized>(&self, k: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.get(k).is_some()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        let (delta, removed) = (&self.delta, &self.removed);
        let shadows = self.shadows;
        self.base
            .iter()
            .filter(move |(k, _)| {
                (!shadows || !delta.contains_key(*k))
                    && (removed.is_empty() || !removed.contains(*k))
            })
            .chain(self.delta.iter())
    }

    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.iter().map(|(k, _)| k)
    }

    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, v)| v)
    }
}

impl<K: HeapSize + Hash + Eq + Clone, V: HeapSize + Clone> Layered<K, V> {
    /// This map with `added` put in (a key it holds takes the added value): the base shared with it, the delta
    /// copied, or both merged into a new base when the delta grew past it.
    pub fn with(&self, added: impl IntoIterator<Item = (K, V)>) -> Self {
        let added: Vec<(K, V)> = added.into_iter().collect();
        if added.is_empty() {
            return self.clone();
        }
        if merge_due(
            self.delta.len() + self.removed.len() + added.len(),
            self.base.len(),
        ) {
            return self.merged(added);
        }
        let (mut len, mut shadows) = (self.len, self.shadows);
        let mut delta: HashMap<K, V> = HashMap::with_capacity(self.delta.len() + added.len());
        delta.extend(self.delta.iter().map(|(k, v)| (k.clone(), v.clone())));
        // A key taken out of the base and put back is the delta's: no longer taken out.
        let mut back: Vec<&K> = vec![];
        for (k, _) in &added {
            if !self.removed.is_empty() && self.removed.contains(k) && !back.contains(&k) {
                back.push(k);
            }
        }
        let removed = match back.is_empty() {
            true => self.removed.clone(),
            false => shared(
                self.removed
                    .iter()
                    .filter(|k| !back.contains(k))
                    .cloned()
                    .collect(),
            ),
        };
        for (k, v) in added {
            if !delta.contains_key(&k) {
                match self.base.contains_key(&k) {
                    true => {
                        shadows = true;
                        if self.removed.contains(&k) {
                            len += 1;
                        }
                    }
                    false => len += 1,
                }
            }
            delta.insert(k, v);
        }
        Layered {
            base: self.base.clone(),
            delta: shared(delta),
            removed,
            shadows,
            len,
        }
    }

    /// This map without the keys `gone` (those it doesn't hold aside): the base shared with it, what was taken out
    /// of it copied with these added, or all merged into a new base when they grew past it.
    pub fn without<'a>(&self, gone: impl IntoIterator<Item = &'a K>) -> Self
    where
        K: 'a,
    {
        let gone: HashSet<&K> = gone.into_iter().filter(|k| self.contains_key(*k)).collect();
        if gone.is_empty() {
            return self.clone();
        }
        let mut delta: HashMap<K, V> = self
            .delta
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut removed: HashSet<K> = self.removed.iter().cloned().collect();
        let mut len = self.len;
        for k in gone {
            // Held, so in the delta or (not taken out) in the base: once out of the delta, the base's entry under
            // it is taken out too.
            if delta.remove(k).is_some() || self.base.contains_key(k) {
                if self.base.contains_key(k) {
                    removed.insert(k.clone());
                }
                len -= 1;
            }
        }
        let out = Layered {
            base: self.base.clone(),
            delta: shared(delta),
            removed: shared(removed),
            shadows: self.shadows,
            len,
        };
        match merge_due(out.delta.len() + out.removed.len(), out.base.len()) {
            true => out.merged(vec![]),
            false => out,
        }
    }

    /// Every entry of this map with `added` put in, in one new base.
    fn merged(&self, added: Vec<(K, V)>) -> Self {
        let mut all: HashMap<K, V> = HashMap::with_capacity(self.len + added.len());
        all.extend(self.iter().map(|(k, v)| (k.clone(), v.clone())));
        all.extend(added);
        Layered::new(all)
    }
}

impl<K: HeapSize + Hash + Eq, V: HeapSize + PartialEq> PartialEq for Layered<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.iter().all(|(k, v)| other.get(k) == Some(v))
    }
}

impl<K: HeapSize + Hash + Eq + Borrow<Q>, V: HeapSize, Q: Hash + Eq + ?Sized> std::ops::Index<&Q>
    for Layered<K, V>
{
    type Output = V;
    fn index(&self, k: &Q) -> &V {
        self.get(k).expect("no entry for the key")
    }
}

impl<K: HeapSize + Hash + Eq + std::fmt::Debug, V: HeapSize + std::fmt::Debug> std::fmt::Debug
    for Layered<K, V>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

/// A set successive visibility states share, as [`Layered`] shares a map.
#[derive(Clone, Default, PartialEq)]
pub struct LayeredSet<K: HeapSize + Hash + Eq>(Layered<K, ()>);

impl<K: HeapSize + Hash + Eq> From<HashSet<K>> for LayeredSet<K> {
    fn from(set: HashSet<K>) -> Self {
        LayeredSet(Layered::new(set.into_iter().map(|k| (k, ())).collect()))
    }
}

impl<K: HeapSize + Hash + Eq> LayeredSet<K> {
    pub fn contains<Q: Hash + Eq + ?Sized>(&self, k: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.0.contains_key(k)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &K> {
        self.0.keys()
    }
}

impl<K: HeapSize + Hash + Eq + Clone> LayeredSet<K> {
    /// This set with `added` put in ([`Layered::with`]).
    pub fn with(&self, added: impl IntoIterator<Item = K>) -> Self {
        LayeredSet(self.0.with(added.into_iter().map(|k| (k, ()))))
    }
    /// This set without `gone` ([`Layered::without`]).
    pub fn without<'a>(&self, gone: impl IntoIterator<Item = &'a K>) -> Self
    where
        K: 'a,
    {
        LayeredSet(self.0.without(gone))
    }
}

impl<K: HeapSize + Hash + Eq + std::fmt::Debug> std::fmt::Debug for LayeredSet<K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

/// A list successive visibility states share, as [`Layered`] shares a map: only appended to.
pub struct LayeredVec<T: HeapSize> {
    base: Shared<Vec<T>>,
    tail: Shared<Vec<T>>,
}

impl<T: HeapSize> Clone for LayeredVec<T> {
    fn clone(&self) -> Self {
        LayeredVec {
            base: self.base.clone(),
            tail: self.tail.clone(),
        }
    }
}

impl<T: HeapSize> From<Vec<T>> for LayeredVec<T> {
    fn from(v: Vec<T>) -> Self {
        LayeredVec {
            base: shared(v),
            tail: shared(vec![]),
        }
    }
}

impl<T: HeapSize> LayeredVec<T> {
    pub fn len(&self) -> usize {
        self.base.len() + self.tail.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, i: usize) -> Option<&T> {
        match i.checked_sub(self.base.len()) {
            None => self.base.get(i),
            Some(j) => self.tail.get(j),
        }
    }
}

impl<T: HeapSize + Clone> LayeredVec<T> {
    /// This list with `added` appended: the base shared with it, the tail copied, or both made one new base.
    pub fn with(&self, added: impl IntoIterator<Item = T>) -> Self {
        let added: Vec<T> = added.into_iter().collect();
        if added.is_empty() {
            return self.clone();
        }
        let base_only = merge_due(self.tail.len() + added.len(), self.base.len());
        let mut out = Vec::with_capacity(
            match base_only {
                true => self.len(),
                false => self.tail.len(),
            } + added.len(),
        );
        if base_only {
            out.extend(self.base.iter().cloned());
        }
        out.extend(self.tail.iter().cloned());
        out.extend(added);
        match base_only {
            true => LayeredVec::from(out),
            false => LayeredVec {
                base: self.base.clone(),
                tail: shared(out),
            },
        }
    }
}

impl<T: HeapSize> std::ops::Index<usize> for LayeredVec<T> {
    type Output = T;
    fn index(&self, i: usize) -> &T {
        self.get(i).expect("an index in the list")
    }
}

/// A set of names asked whether it holds one: a set of commits as a build makes it, or as a state shares it.
pub trait Holds {
    fn contains(&self, k: &str) -> bool;
}

impl<S: std::hash::BuildHasher> Holds for HashSet<String, S> {
    fn contains(&self, k: &str) -> bool {
        HashSet::contains(self, k)
    }
}

impl Holds for LayeredSet<String> {
    fn contains(&self, k: &str) -> bool {
        LayeredSet::contains(self, k)
    }
}
