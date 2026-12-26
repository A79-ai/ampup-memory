//! The turns of people's own sessions, by keyword: one small index per person and scope.
//!
//! A session's transcript is kept in parts, each an episode of its author's own (`memstore::transcripts`), which no
//! search of the memory reads: they are left out of the passage index. This index holds their turns, for their author
//! alone (`memstore::turns`), under `<index base>/<namespace>/turns/<hash of the author>/turns.lance`. A person's is a
//! dataset of its own: a search opens the caller's and no other, so no word statistic is shared between people, and
//! what the memory's own searches read never holds a turn.
//!
//! It is derived data, as the other indexes are: a part's turns are written in one commit with a row saying the part is
//! held ([`PART`]), so what is held is always whole parts, and `memstore::turns::sync` builds a missing one again from
//! the parts. It decides nothing: who may read a turn, and whether its part is still kept, is checked against the
//! memory's visibility for every row it answers.
//!
//! What stays in memory of a person's index is held apart from the other indexes' ([`Open`]): in a Lance session of
//! its own, dropped whole when they have searched nothing for [`IDLE`], or when others need the room. All of them share
//! a sixteenth of the shared session's budgets, taken out of it ([`budget`]), so no turn pushes out what
//! `search_memory` reads.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use arrow_array::{ArrayRef, Int64Array, RecordBatch, StringArray, cast::AsArray};
use arrow_schema::{DataType, Field, Schema};
use futures::TryStreamExt;
use lance::Dataset;
use lance::dataset::{InsertBuilder, WriteMode, WriteParams};
use lance::session::Session;
use lance_index::IndexType;
use lance_index::scalar::{
    BuiltinIndexType, FullTextSearchQuery, InvertedIndexParams, ScalarIndexParams,
};
use sha2::Digest;

use super::dropping;
use crate::{Scope, Store};

/// The directory of a namespace's turn indexes, beside its other indexes.
pub const DIR: &str = "turns";
/// The role of the row that says a part is held: it holds no turn, and its text is null, so no search finds it.
const PART: &str = "part";
const INDEX: &str = "turns_text";

/// The turn indexes' part of the shared session's index and metadata budgets: one in this many bytes.
const SHARE: usize = 16;
/// What one person's index may fill of that part: one in this many bytes.
const EACH: usize = 8;
/// Searches of turn indexes at once in a process: with [`EACH`], what the part never goes over ([`Open::get`]).
const AT_ONCE: usize = 2;
/// How long a person's index stays in memory once they search nothing.
const IDLE: Duration = Duration::from_secs(600);
/// How long a handle answers before the index is opened again for what was added since. What it lacks is read from the
/// parts meanwhile, and what it shouldn't have is checked for each hit, so an old one costs time and says nothing wrong.
const FRESH: Duration = Duration::from_secs(60);
/// How soon it is opened again where it lacks a part.
const LACKING: Duration = Duration::from_secs(5);

/// The bytes of index cache and of metadata the turn indexes hold at most, all together: taken out of
/// [`super::session_budget`], which counts them.
pub fn budget() -> (usize, usize) {
    let (index, metadata) = super::session_budget();
    (index / SHARE, metadata / SHARE)
}

/// One person's index as a process holds it: its session, whose caches it alone fills, the handle, and the parts it
/// holds (as [`part_key`]s).
#[derive(Clone)]
struct Own {
    session: Arc<Session>,
    index: Arc<super::cache::IndexCache>,
    ds: Dataset,
    parts: Arc<HashSet<u64>>,
    opened: Instant,
    used: Instant,
    /// Its caches' bytes, as of its last search.
    bytes: (usize, usize),
}

static OWN: LazyLock<Mutex<HashMap<String, Own>>> = LazyLock::new(Default::default);
static TURNS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(AT_ONCE);

tokio::task_local! {
    /// The session what runs in it opens datasets with, in place of the shared one.
    static IN: Arc<Session>;
}

/// The session a turn index is being read or written in here, if one is.
pub(crate) fn own_session() -> Option<Arc<Session>> {
    IN.try_with(Arc::clone).ok()
}

fn new_session() -> (Arc<Session>, Arc<super::cache::IndexCache>) {
    let (index, metadata) = budget();
    let cache = Arc::new(super::cache::IndexCache::new(
        index / EACH,
        super::CACHE_HOT,
    ));
    let session = Session::with_index_cache_backend(
        cache.clone(),
        metadata / EACH,
        super::session().store_registry(),
    );
    (Arc::new(session), cache)
}

/// Runs `write`, a write to a turn index, in a session dropped after it: what an update loads isn't what a search needs.
pub async fn writing<T>(write: impl Future<Output = T>) -> T {
    IN.scope(new_session().0, write).await
}

/// Drops what is held of the indexes whose uri `gone` says.
pub(crate) fn let_go(gone: impl Fn(&str) -> bool) {
    OWN.lock().unwrap().retain(|uri, _| !gone(uri));
}

/// People whose indexes are held, and the bytes of them.
pub fn held() -> (usize, usize) {
    let own = OWN.lock().unwrap();
    (own.len(), own.values().map(|o| o.bytes.0 + o.bytes.1).sum())
}

/// Drops the indexes nobody has searched for [`IDLE`], looking once a minute while any is held.
fn sweep() {
    static SWEEPING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    use std::sync::atomic::Ordering::SeqCst;
    if SWEEPING.swap(true, SeqCst) {
        return;
    }
    tokio::spawn(async {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let mut own = OWN.lock().unwrap();
            own.retain(|_, o| o.used.elapsed() < IDLE);
            if own.is_empty() {
                SWEEPING.store(false, SeqCst);
                return;
            }
        }
    });
}

/// How [`Open::has`] and [`Own`] know a part.
fn part_key(id: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut h);
    h.finish()
}

/// A person's index, held for one search.
pub struct Open {
    uri: String,
    own: Own,
    _turn: tokio::sync::SemaphorePermit<'static>,
}

impl Open {
    /// The index of the author `key` in `scope`, None where they have none. `now`, the parts a search is about: the
    /// handle held is opened again sooner where it lacks one. `again`: it is opened again whatever its age (a sync
    /// deleted the version it reads).
    pub async fn get(
        store: &Store,
        scope: &Scope,
        key: &str,
        now: impl IntoIterator<Item = &str>,
        again: bool,
    ) -> Result<Option<Open>> {
        let turn = TURNS.acquire().await?;
        let uri = uri(store, scope, key);
        let own = {
            let mut all = OWN.lock().unwrap();
            // Room first, the longest unused first out: this one, those searched beside it and one being written
            // may each grow to their most, and with the others all of them stay inside the budget.
            let (index, metadata) = budget();
            let rest = |b: usize| b / EACH * (EACH - AT_ONCE - 1);
            loop {
                let others = || all.iter().filter(|(k, _)| **k != uri);
                let sum = others().fold((0, 0), |s, (_, o)| (s.0 + o.bytes.0, s.1 + o.bytes.1));
                if sum.0 <= rest(index) && sum.1 <= rest(metadata) {
                    break;
                }
                let oldest = others().min_by_key(|(_, o)| o.used).map(|(k, _)| k.clone());
                let Some(oldest) = oldest else { break };
                all.remove(&oldest);
            }
            all.get(&uri).cloned()
        };
        let lacks = |o: &Own| now.into_iter().any(|id| !o.parts.contains(&part_key(id)));
        let own = match own {
            Some(o)
                if !again
                    && o.opened.elapsed() < FRESH
                    && (o.opened.elapsed() < LACKING || !lacks(&o)) =>
            {
                o
            }
            old => {
                let (mut session, mut index) = match &old {
                    Some(o) => (o.session.clone(), o.index.clone()),
                    None => new_session(),
                };
                // Being deleted, or a delete of it stopped partway: the turns are read from the transcripts.
                let ds = match dropping::pending(store, &scope.namespace()).await? {
                    true => None,
                    false => IN.scope(session.clone(), open(store, scope, key)).await?,
                };
                let mut old = old;
                let ds = match &old {
                    // Another index written since that one was deleted: read with none of its caches.
                    Some(o) if ds.is_some() && super::deleted_since(&o.ds, &ds).await? => {
                        old = None;
                        (session, index) = new_session();
                        IN.scope(session.clone(), open(store, scope, key)).await?
                    }
                    _ => ds,
                };
                let Some(ds) = ds else {
                    let_go(|u| u == uri);
                    return Ok(None);
                };
                let same = old.filter(|o| super::written(&o.ds) == super::written(&ds) && !again);
                let parts = match same {
                    Some(o) => o.parts,
                    None => Arc::new(parts(&ds).await?.keys().map(|id| part_key(id)).collect()),
                };
                Own {
                    session,
                    index,
                    ds,
                    parts,
                    opened: Instant::now(),
                    used: Instant::now(),
                    bytes: (0, 0),
                }
            }
        };
        Ok(Some(Open {
            uri,
            own,
            _turn: turn,
        }))
    }

    pub fn ds(&self) -> &Dataset {
        &self.own.ds
    }

    /// Whether it holds the part `id`.
    pub fn has(&self, id: &str) -> bool {
        self.own.parts.contains(&part_key(id))
    }

    /// After a search that read it whole: kept for the next one.
    pub async fn keep(mut self) {
        let metadata = self.own.session.file_metadata_cache().size_bytes().await;
        self.own.bytes = (self.own.index.churn().0, metadata);
        self.own.used = Instant::now();
        OWN.lock().unwrap().insert(self.uri, self.own);
        sweep();
    }
}

/// One turn of a part, or ([`Turn::part`]) the row that says the part is held.
#[derive(Clone, Debug, Default)]
pub struct Turn {
    /// The part it is in.
    pub episode_id: String,
    pub app: String,
    pub session: String,
    pub repo: String,
    pub seq: i64,
    pub role: String,
    /// When its part was sent, in µs since the epoch.
    pub at: i64,
    /// The turn's text; of a part's row, the part's title (its first prompt).
    pub text: String,
}

impl Turn {
    /// The row that says `self`'s part is held, titled `title`.
    pub fn part(self, title: String) -> Turn {
        Turn {
            role: PART.into(),
            text: title,
            ..self
        }
    }
}

/// What a search is narrowed to.
#[derive(Clone, Debug, Default)]
pub struct Filter {
    pub app: Option<String>,
    pub session: Option<String>,
    pub role: Option<String>,
    pub since: Option<i64>,
    pub until: Option<i64>,
}

impl Filter {
    fn sql(&self) -> Option<String> {
        let mut all = vec![];
        for (col, v) in [
            ("app", &self.app),
            ("session", &self.session),
            ("role", &self.role),
        ] {
            if let Some(v) = v {
                all.push(format!("{col} = {}", lit(v)));
            }
        }
        all.extend(self.since.map(|t| format!("at >= {t}")));
        all.extend(self.until.map(|t| format!("at <= {t}")));
        (!all.is_empty()).then(|| all.join(" AND "))
    }
}

fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Where `scope`'s turn indexes are, a directory per author.
pub fn root(store: &Store, scope: &Scope) -> String {
    format!(
        "{}/{}/{DIR}",
        store.index_base().trim_end_matches('/'),
        scope.namespace()
    )
}

/// The name of `author`'s directory: a hash of their user id, so no path names a person.
pub fn author_key(author: &str) -> String {
    crate::auth::hex(&sha2::Sha256::digest(
        crate::people::directory::user_id(author).as_bytes(),
    ))
}

fn dir(store: &Store, scope: &Scope, key: &str) -> String {
    format!("{}/{key}", root(store, scope))
}

fn uri(store: &Store, scope: &Scope, key: &str) -> String {
    format!("{}/turns.lance", dir(store, scope, key))
}

fn schema() -> Arc<Schema> {
    let text = |name: &str, null| Field::new(name, DataType::Utf8, null);
    Arc::new(Schema::new(vec![
        text("episode_id", false),
        text("app", false),
        text("session", false),
        text("repo", false),
        Field::new("seq", DataType::Int64, false),
        text("role", false),
        Field::new("at", DataType::Int64, false),
        text("title", true),
        text("text", true),
    ]))
}

fn batch(rows: &[Turn]) -> Result<RecordBatch> {
    let col = |f: fn(&Turn) -> &str| -> ArrayRef {
        Arc::new(StringArray::from_iter_values(rows.iter().map(f)))
    };
    let of = |part: bool| -> ArrayRef {
        Arc::new(StringArray::from_iter(
            rows.iter()
                .map(|r| ((r.role == PART) == part).then_some(r.text.as_str())),
        ))
    };
    Ok(RecordBatch::try_new(
        schema(),
        vec![
            col(|r| &r.episode_id),
            col(|r| &r.app),
            col(|r| &r.session),
            col(|r| &r.repo),
            Arc::new(Int64Array::from_iter_values(rows.iter().map(|r| r.seq))),
            col(|r| &r.role),
            Arc::new(Int64Array::from_iter_values(rows.iter().map(|r| r.at))),
            of(true),
            of(false),
        ],
    )?)
}

fn turns_of(b: &RecordBatch, text: &str) -> Vec<Turn> {
    let s = |name: &str| crate::strings(b, name);
    let n = |name: &str| -> Vec<i64> {
        b.column_by_name(name)
            .map(|c| {
                c.as_primitive::<arrow_array::types::Int64Type>()
                    .values()
                    .to_vec()
            })
            .unwrap_or_default()
    };
    let (id, app, session, repo) = (s("episode_id"), s("app"), s("session"), s("repo"));
    let (role, text, seq, at) = (
        s("role"),
        crate::optional_strings(b, text),
        n("seq"),
        n("at"),
    );
    (0..b.num_rows())
        .map(|i| Turn {
            episode_id: id[i].clone(),
            app: app[i].clone(),
            session: session[i].clone(),
            repo: repo[i].clone(),
            seq: seq[i],
            role: role[i].clone(),
            at: at[i],
            text: text[i].clone().unwrap_or_default(),
        })
        .collect()
}

/// The index of the author `key` ([`author_key`]) as it is now; None where they have none. For a search, [`Open::get`].
pub async fn open(store: &Store, scope: &Scope, key: &str) -> Result<Option<Dataset>> {
    let uri = uri(store, scope, key);
    match super::open_ds(&uri).await {
        Ok(d) => Ok(Some(d)),
        Err(lance::Error::DatasetNotFound { .. }) => Ok(None),
        Err(e) => Err(anyhow::Error::from(e).context(format!("open {uri}"))),
    }
}

/// The parts `ds` holds, by episode id: each one's row, its text the part's title.
pub async fn parts(ds: &Dataset) -> Result<HashMap<String, Turn>> {
    let mut scan = ds.scan();
    scan.project(&[
        "episode_id",
        "app",
        "session",
        "repo",
        "seq",
        "role",
        "at",
        "title",
    ])?
    .filter(&format!("role = {}", lit(PART)))?;
    let batches: Vec<RecordBatch> = scan.try_into_stream().await?.try_collect().await?;
    Ok(batches
        .iter()
        .flat_map(|b| turns_of(b, "title"))
        .map(|t| (t.episode_id.clone(), t))
        .collect())
}

/// The row ids of the `n` turns of `ds` that match the words of `query` best, best first (BM25 over this one person's
/// turns). From the indexes alone: once they are in memory, nothing is read.
pub async fn rank(ds: &Dataset, query: &str, filter: &Filter, n: usize) -> Result<Vec<u64>> {
    let mut scan = ds.scan();
    scan.empty_project()?.full_text_search(
        FullTextSearchQuery::new(query.to_string())
            .with_column("text".into())?
            .limit(Some(n as i64)),
    )?;
    scan.with_row_id();
    if let Some(sql) = filter.sql() {
        scan.filter(&sql)?.prefilter(true);
    }
    let batches: Vec<RecordBatch> = scan.try_into_stream().await?.try_collect().await?;
    let mut out: Vec<(f32, u64)> = vec![];
    for b in &batches {
        let col = |name: &str| {
            b.column_by_name(name)
                .with_context(|| format!("a keyword search returned no {name}"))
        };
        let score = col("_score")?.as_primitive::<arrow_array::types::Float32Type>();
        let id = col("_rowid")?.as_primitive::<arrow_array::types::UInt64Type>();
        out.extend(
            score
                .values()
                .iter()
                .copied()
                .zip(id.values().iter().copied()),
        );
    }
    out.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    Ok(out.into_iter().map(|(_, id)| id).collect())
}

/// The turns of the rows `ids`, in their order: one read of their columns, together.
pub async fn rows(ds: &Dataset, ids: &[u64]) -> Result<Vec<Turn>> {
    let columns = [
        "episode_id",
        "app",
        "session",
        "repo",
        "seq",
        "role",
        "at",
        "text",
    ];
    let b = ds
        .take_rows(
            ids,
            lance::dataset::ProjectionRequest::from_columns(columns, ds.schema()),
        )
        .await?;
    Ok(turns_of(&b, "text"))
}

/// Whether `e` says the version of the index a read held is gone: a sync replaced it meanwhile. Opened again, the
/// index is there.
pub fn replaced(e: &anyhow::Error) -> bool {
    super::missing_file(e)
}

/// The directories (author keys) `scope` has turn indexes in.
pub async fn authors(store: &Store, scope: &Scope) -> Result<Vec<String>> {
    super::subdirs(&root(store, scope)).await
}

/// Deletes the turn index of the author `key`, its files and every version of it.
pub async fn remove(store: &Store, scope: &Scope, key: &str) -> Result<()> {
    dropping::may_write(store, scope).await?;
    let uri = uri(store, scope, key);
    let_go(|u| u == uri);
    super::delete_tree(&dir(store, scope, key)).await
}

/// Writes `rows` (whole parts: their turns and the row that says each is held) in one commit.
pub async fn append(store: &Store, scope: &Scope, key: &str, rows: &[Turn]) -> Result<()> {
    dropping::may_write(store, scope).await?;
    super::append_rows(&uri(store, scope, key), vec![batch(rows)?], schema()).await?;
    Ok(())
}

/// Takes the turns of the parts `gone` out of the author's index, and out of its files: what stays is written as a
/// new version with an index of its own, and every version before it is deleted ([`finish`], which must follow). A Lance
/// delete alone would keep the rows in the data files and their words in the keyword index.
pub async fn drop_parts(
    store: &Store,
    scope: &Scope,
    key: &str,
    ds: Dataset,
    gone: &HashSet<String>,
) -> Result<()> {
    dropping::may_write(store, scope).await?;
    let uri = uri(store, scope, key);
    let sql = format!(
        "episode_id NOT IN ({})",
        gone.iter().map(|g| lit(g)).collect::<Vec<_>>().join(", ")
    );
    super::retrying(&format!("drop parts from {uri}"), || {
        let (ds, sql) = (ds.clone(), sql.clone());
        async move {
            let ds = super::at_newest(ds).await?;
            let mut scan = ds.scan();
            scan.filter(&sql)?.batch_size(1024).io_buffer_size(64 << 20);
            let rows: datafusion::physical_plan::SendableRecordBatchStream =
                scan.try_into_stream().await?.into();
            let params = WriteParams {
                mode: WriteMode::Overwrite,
                session: Some(super::session()),
                ..Default::default()
            };
            InsertBuilder::new(Arc::new(ds))
                .with_params(&params)
                .execute_stream(rows)
                .await?;
            Ok(())
        }
    })
    .await?;
    // What a search here holds of them goes too.
    let_go(|u| u == uri);
    Ok(())
}

/// Indexes the rows of `ds` no index covers: their text, and what a search is narrowed by, so a filter reads no row.
async fn index_rows(ds: &mut Dataset) -> Result<()> {
    let text = super::fts_build(InvertedIndexParams::default());
    super::build_index(ds, &["text"], IndexType::Inverted, INDEX, &text).await?;
    for (col, kind, builtin) in [
        ("session", IndexType::BTree, BuiltinIndexType::BTree),
        ("role", IndexType::Bitmap, BuiltinIndexType::Bitmap),
        ("at", IndexType::BTree, BuiltinIndexType::BTree),
    ] {
        let params = ScalarIndexParams::for_builtin(builtin);
        super::build_index(ds, &[col], kind, col, &params).await?;
    }
    Ok(())
}

/// After [`append`] and [`drop_parts`]: indexes the new rows, merges the index's small files (all of them at
/// `night`), and deletes every version before the newest, so nothing dropped stays in a file. A search reading a
/// version as it goes opens the newest instead ([`replaced`]).
pub async fn finish(store: &Store, scope: &Scope, key: &str, night: bool) -> Result<()> {
    let Some(mut ds) = open(store, scope, key).await? else {
        return Ok(());
    };
    dropping::may_write(store, scope).await?;
    index_rows(&mut ds).await?;
    let how = match night {
        true => super::Tidy::Night,
        false => super::Tidy::Update,
    };
    super::tidy(&mut ds, how).await?;
    // The tidy may have joined files no index covers yet.
    index_rows(&mut ds).await?;
    dropping::may_write(store, scope).await?;
    let policy = lance::dataset::cleanup::CleanupPolicy {
        before_version: Some(ds.version().version),
        // Files an interrupted write left too: this writer holds the scope's index turn, so no other is writing.
        delete_unverified: true,
        error_if_tagged_old_versions: false,
        ..Default::default()
    };
    ds.cleanup_with_policy(policy).await?;
    Ok(())
}
