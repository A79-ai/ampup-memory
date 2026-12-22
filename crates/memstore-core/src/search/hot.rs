//! The hot vectors: vectors just computed for a scope's text that its index doesn't hold yet, shared by every process
//! of a deployment, so new text is embedded once and not once per server and again by the worker that indexes it.
//!
//! A search embeds the unindexed text it ranks ([`super::embed_tail`]), and an index update the text it adds. Each looks
//! here before it asks the model, and leaves here what the model gave it.
//!
//! - **A namespace's own, in its index directory** (`<index>/<ns>/hot-<layout>/`). Nothing is shared between orgs,
//!   and what drops a namespace's index for an erasure or a purge ([`super::drop_namespace_index`]) drops these too.
//!   A file holds hashes of texts and their vectors, never a text, and is only looked up by a caller that already
//!   holds the text.
//! - **Short-lived.** [`sweep`] deletes files older than [`KEEP`], in every namespace directory, one of a purged org
//!   among them: a server a moment behind a deletion can write a vector just after the directory went, and that is
//!   how long it can stay.
//! - **Never in the way.** A failed or slow read is a miss, a failed write is skipped. Two processes that embed the same
//!   text at the same moment both pay for it; nothing waits on another process.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::{StreamExt, TryStreamExt};
use sha2::{Digest, Sha256};

use crate::{Scope, Store};

/// How long a file is kept: a few index rounds (`AMPUP_MEMORY_CATALOG_REFRESH_SECS`, five minutes), after which the
/// index has its texts.
const KEEP: Duration = Duration::from_secs(1_200);
/// A sweep at most this often.
const SWEEP_EVERY: Duration = Duration::from_secs(300);
/// The most texts one call leaves here. More is a backfill, whose vectors are in the index before a search needs them.
const MOST: usize = 4 * super::TAIL_EMBED_MAX;
/// The longest a search's lookup may take before it counts as a miss: a part of the time the search gives its
/// unindexed text ([`super::embed_tail_for_search`]), so the model can still answer in the rest.
const SEARCH_LOOKUP: Duration = Duration::from_millis(500);
/// The same for an index update, which nobody waits for, and for a write.
const INDEX_LOOKUP: Duration = Duration::from_secs(10);
/// How long after a search its scope's new text is still embedded ahead of the next one ([`searched_lately`]).
const SEARCHED: Duration = Duration::from_secs(1_800);
/// Hashes of the files read held in memory, all namespaces together (32 MB).
const MOST_HASHES: usize = 1_000_000;
const MAGIC: &[u8; 8] = b"MSHOT001";
/// Magic, width (u32) and count (u32).
const HEADER: usize = 16;

type Hash = [u8; 32];

fn hash(text: &str) -> Hash {
    Sha256::digest(text.as_bytes()).into()
}

fn name() -> String {
    format!("hot-{}", super::dir_name())
}

fn dir(store: &Store, ns: &str) -> String {
    format!(
        "{}/{ns}/{}",
        store.index_base().trim_end_matches('/'),
        name()
    )
}

/// The hashes each file holds, by its directory and name, and how many they are. A file is never rewritten with other
/// content.
type Held = (HashMap<String, Arc<Vec<Hash>>>, usize);
static HELD: LazyLock<Mutex<Held>> = LazyLock::new(Default::default);

/// When each namespace was last searched here.
static SEARCHED_AT: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Default::default);

/// A search ranks `scope`'s memory by meaning.
pub(super) fn searched(scope: &Scope) {
    let mut at = SEARCHED_AT.lock().unwrap();
    at.retain(|_, t| t.elapsed() < SEARCHED);
    at.insert(scope.namespace(), Instant::now());
}

/// Whether this process searched `scope` in the last half hour. Only then does a keep-warm round embed its new text
/// ahead of the next search: a scope that is only written to is embedded by its index update alone.
pub(super) fn searched_lately(scope: &Scope) -> bool {
    SEARCHED_AT
        .lock()
        .unwrap()
        .get(&scope.namespace())
        .is_some_and(|t| t.elapsed() < SEARCHED)
}

fn warn(what: &str, e: &anyhow::Error) {
    static SAID: Mutex<Option<Instant>> = Mutex::new(None);
    let mut said = SAID.lock().unwrap();
    if said.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
        *said = Some(Instant::now());
        eprintln!("memstore: hot vectors: can't {what} ({e:#}); embedding without them");
    }
}

fn encode(rows: &[(Hash, &Vec<f32>)], dims: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + rows.len() * (32 + 4 * dims));
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(dims as u32).to_le_bytes());
    out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    for (h, _) in rows {
        out.extend_from_slice(h);
    }
    for (_, v) in rows {
        for x in v.iter() {
            out.extend_from_slice(&x.to_le_bytes());
        }
    }
    out
}

/// A file's hashes and vectors; an error for one cut short or of another width.
fn decode(b: &[u8], dims: usize) -> Result<Vec<(Hash, Vec<f32>)>> {
    anyhow::ensure!(
        b.len() >= HEADER && &b[..8] == MAGIC,
        "not a file of hot vectors"
    );
    let word = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize;
    let (width, n) = (word(8), word(12));
    anyhow::ensure!(
        width == dims && b.len() == HEADER + n * (32 + 4 * dims),
        "a file of hot vectors of the wrong size"
    );
    let (hashes, vectors) = b[HEADER..].split_at(n * 32);
    Ok(hashes
        .as_chunks::<32>()
        .0
        .iter()
        .zip(vectors.chunks_exact(4 * dims))
        .map(|(h, v)| {
            let v = v.as_chunks::<4>().0;
            (*h, v.iter().map(|x| f32::from_le_bytes(*x)).collect())
        })
        .collect())
}

/// The vectors held here of `texts`, by text.
async fn find(
    store: &Store,
    scope: &Scope,
    texts: &[String],
    wait: Duration,
) -> HashMap<String, Vec<f32>> {
    if texts.is_empty() {
        return HashMap::new();
    }
    let dir = dir(store, &scope.namespace());
    match tokio::time::timeout(wait, find_in(&dir, texts)).await {
        Ok(Ok(found)) => found,
        Ok(Err(e)) => {
            warn("read", &e);
            HashMap::new()
        }
        Err(_) => {
            warn("read", &anyhow::anyhow!("no answer in {wait:?}"));
            HashMap::new()
        }
    }
}

async fn find_in(dir: &str, texts: &[String]) -> Result<HashMap<String, Vec<f32>>> {
    let dims = super::dims() as usize;
    let wanted: HashMap<Hash, &String> = texts.iter().map(|t| (hash(t), t)).collect();
    let (os, path) = lance::io::ObjectStore::from_uri(dir).await?;
    let mut files = vec![];
    for (name, file) in super::entries(dir).await? {
        let held = HELD
            .lock()
            .unwrap()
            .0
            .get(&format!("{dir}/{name}"))
            .cloned();
        // One not read yet may hold anything.
        if file && held.is_none_or(|h| h.iter().any(|h| wanted.contains_key(h))) {
            files.push(name);
        }
    }
    let read: Vec<Vec<(Hash, Vec<f32>)>> = futures::stream::iter(files)
        .map(|name| {
            let (os, at) = (os.clone(), path.clone().join(name.as_str()));
            async move {
                // One swept meanwhile, or still being written, holds nothing for this lookup.
                let rows = match os.read_one_all(&at).await {
                    Ok(b) => decode(&b, dims).unwrap_or_default(),
                    Err(_) => return vec![],
                };
                if !rows.is_empty() {
                    let mut held = HELD.lock().unwrap();
                    if held.1 + rows.len() > MOST_HASHES {
                        *held = Default::default();
                    }
                    let hashes = Arc::new(rows.iter().map(|r| r.0).collect());
                    if held.0.insert(format!("{dir}/{name}"), hashes).is_none() {
                        held.1 += rows.len();
                    }
                }
                rows
            }
        })
        .buffer_unordered(16)
        .collect()
        .await;
    Ok(read
        .into_iter()
        .flatten()
        .filter_map(|(h, v)| Some(((*wanted.get(&h)?).clone(), v)))
        .collect())
}

/// Leave the vectors of `fresh` for the deployment's other processes.
async fn keep(store: &Store, scope: &Scope, fresh: &HashMap<String, Vec<f32>>) {
    if fresh.is_empty() || fresh.len() > MOST {
        return;
    }
    let mut rows: Vec<(Hash, &Vec<f32>)> = fresh.iter().map(|(t, v)| (hash(t), v)).collect();
    rows.sort_unstable_by_key(|r| r.0);
    let mut id = Sha256::new();
    for (h, _) in &rows {
        id.update(h);
    }
    let id = Hash::from(id.finalize());
    let file: String = id[..16].iter().map(|b| format!("{b:02x}")).collect();
    let body = encode(&rows, super::dims() as usize);
    let dir = dir(store, &scope.namespace());
    let put = async {
        let (os, path) = lance::io::ObjectStore::from_uri(&dir).await?;
        os.put(&path.join(format!("{file}.vec").as_str()), &body)
            .await?;
        anyhow::Ok(())
    };
    match tokio::time::timeout(INDEX_LOOKUP, put).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => warn("write", &e),
        Err(_) => warn("write", &anyhow::anyhow!("not done in {INDEX_LOOKUP:?}")),
    }
}

/// Unit-length embeddings of a search's unindexed `texts` (no two the same), by text. What the model gave is left here
/// on a task of its own: the search doesn't wait for it.
pub(super) async fn for_search(
    store: &Store,
    scope: &Scope,
    texts: Vec<String>,
) -> Result<HashMap<String, Vec<f32>>> {
    let mut have = find(store, scope, &texts, SEARCH_LOOKUP).await;
    let missing = lacking(texts, &have);
    if !missing.is_empty() {
        let vectors = super::embed(missing.clone()).await?;
        let fresh: HashMap<String, Vec<f32>> = missing.into_iter().zip(vectors).collect();
        have.extend(fresh.clone());
        let (store, scope) = (store.clone(), scope.clone());
        crate::log_org::spawn(async move { keep(&store, &scope, &fresh).await });
    }
    Ok(have)
}

/// Unit-length embeddings of the `texts` an index update adds, by text (the embedding cache is asked for what isn't
/// held here, [`super::embed_cache`]).
pub(super) async fn for_index(
    store: &Store,
    scope: &Scope,
    texts: Vec<String>,
) -> Result<HashMap<String, Vec<f32>>> {
    let mut have = find(store, scope, &texts, INDEX_LOOKUP).await;
    let missing = lacking(texts, &have);
    if !missing.is_empty() {
        let vectors = super::embed_cache::embed_cached(missing.clone()).await?;
        let fresh: HashMap<String, Vec<f32>> = missing.into_iter().zip(vectors).collect();
        // Until this update is done, the other processes still see these texts unindexed.
        keep(store, scope, &fresh).await;
        have.extend(fresh);
    }
    Ok(have)
}

/// The `texts` that `have` lacks, each once.
fn lacking(texts: Vec<String>, have: &HashMap<String, Vec<f32>>) -> Vec<String> {
    texts
        .into_iter()
        .filter(|t| !have.contains_key(t))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect()
}

/// Delete the files older than [`KEEP`] under every namespace of the store's index location, at most every
/// [`SWEEP_EVERY`]: by the server that updates the indexes.
pub async fn sweep(store: &Store) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap();
        if last.is_some_and(|t| t.elapsed() < SWEEP_EVERY) {
            return;
        }
        *last = Some(Instant::now());
    }
    match sweep_older(store, KEEP).await {
        Ok(0) => {}
        Ok(n) => eprintln!("memstore: hot vectors: dropped {n} files past {KEEP:?}"),
        Err(e) => eprintln!("memstore: hot vectors not swept (tried again later): {e:#}"),
    }
}

/// [`sweep`] now, of files older than `age`: how many went. A directory that can't be swept doesn't keep the others
/// from it; the first such failure is the answer.
pub async fn sweep_older(store: &Store, age: Duration) -> Result<usize> {
    let base = store.index_base().trim_end_matches('/').to_string();
    let before = chrono::Utc::now() - chrono::Duration::from_std(age)?;
    let (mut n, mut failed) = (0, None);
    for ns in super::subdirs(&base).await? {
        match sweep_namespace(&format!("{base}/{ns}"), before).await {
            Ok(gone) => n += gone,
            Err(e) => failed = failed.or(Some(e.context(format!("sweep {ns}")))),
        }
    }
    // Names of files that are gone.
    *HELD.lock().unwrap() = Default::default();
    failed.map_or(Ok(n), Err)
}

async fn sweep_namespace(root: &str, before: chrono::DateTime<chrono::Utc>) -> Result<usize> {
    let mut n = 0;
    // Another embedding model's too: its layout's name differs.
    for layout in super::subdirs(root).await? {
        if !layout.starts_with("hot-") {
            continue;
        }
        let dir = format!("{root}/{layout}");
        let (os, path) = lance::io::ObjectStore::from_uri(&dir).await?;
        let old: Vec<_> = os
            .read_dir_all(&path, Some(before))
            .try_collect()
            .await
            .with_context(|| format!("list {dir}"))?;
        for f in old {
            os.delete(&f.location)
                .await
                .with_context(|| format!("delete {}", f.location))?;
            n += 1;
        }
    }
    Ok(n)
}
