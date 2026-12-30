//! The spans of applications' traces (`/v1/traces`), every one whole: one row per span as sent, stored per scope in
//! `<namespace>.otel_spans`. A row keeps the span as OTLP JSON (`span`: its ids, parent, kind, flags, trace state,
//! times, every attribute, event and link, its status and dropped counts), its resource and instrumentation scope
//! (`resource`, `scope`, each with its schema URL), and, beside them for reading, its trace, span and parent ids, the
//! service, name, kind, status, start and duration. Its texts are as sent but for secrets, masked as tracing
//! platforms mask a trace's (credentials known by their form or by what names them; personal identifiers where the
//! org asks): ids are never masked for looking random.
//!
//! A row cites the episode its span is read through (`episodes`): the `agent_trace` episode of the conversation it
//! belongs to, or, for a span of no conversation, the one listing what that export carried. A reader reads a span
//! only where they read that episode, and an erasure of the episode, or of an episode no longer stored at all,
//! deletes the row ([`crate::offboard::ERASED_TABLES`]). A row names who sent it and to which readers (`writer`), and whether its
//! episode lists spans of no conversation (`listed`): a span of a trace arriving after the trace's conversation is
//! read through that conversation's episode where the same sender sent it to the same readers. An exporter's retry writes its rows again; reads
//! keep one per span (trace and span id), episode and writer, the newest.
//!
//! Beside them too, what a list of traces says of a trace without reading its spans' bodies (`listed_attrs`, JSON,
//! empty for most spans): the kind of trace its root names and the figures it says of itself (`ampup.*`
//! attributes), and whether it is an agent's run. A column added after the first spans were stored: a row from
//! before has none, and a table no span was written to since is read without it.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use anyhow::{Context, Result};
use arrow_array::{ArrayRef, Int64Array, RecordBatch, StringArray};
use futures::TryStreamExt;
use iceberg::spec::PrimitiveType;

use crate::{Scope, SharedStr, Store, longs, now_micros, strings, timestamps};

/// The table of a scope's spans.
pub const OTEL_SPANS: &str = "otel_spans";

/// The [`SpanRow::writer`] of what `sender` sent to `readers`: sorted, so a late span joins only a conversation the
/// same sender sent to the same readers.
pub fn writer(sender: &str, readers: &[String]) -> String {
    let mut readers = readers.to_vec();
    readers.sort();
    readers.dedup();
    format!("{sender} to {}", readers.join(","))
}

/// The [`writer`] of what key `name` of `org` sent to `readers`.
pub fn key_writer(org: &str, name: &str, readers: &[String]) -> String {
    writer(&format!("key:{org}/{name}"), readers)
}

/// The [`writer`] of what `owner`'s own trace keys send to an org that opens its members' traces: the person, to
/// them alone, whichever of their keys sent it. Only the server writes it, by the key's owner, so it says whose a
/// session is where its spans may not (`user.email` is their agent's account, not who they are here).
pub fn own_writer(org: &str, owner: &str) -> String {
    let user = crate::people::directory::user_id(owner);
    format!("own:{org}/{user} to user:{user}")
}

/// Which copy of what it sent an episode is: its sender's and readers' (`writer`), as a short digest, the last part of
/// the episode's source (`otel:<service>:<conversation>:<copy>`). Two sets of readers sent the same spans each get an
/// episode of their own, its id another's, so neither takes over the other's readers; the same sender's retry to the
/// same readers is the same episode again.
pub fn copy_of(writer: &str) -> String {
    use sha2::Digest;
    crate::auth::hex(&sha2::Sha256::digest(writer.as_bytes()))[..16].to_string()
}

/// The copies ([`copy_of`]) that `user`'s own keys sent to `org`, whichever they ever had there (`events`, the
/// directory's: a key revoked since is in them alone), whether the org opened its members' traces then or not.
/// Memory a personal key sent names no one in its source, and its reader isn't its author: this is what says it is
/// theirs. An org's own key is never among them, though it sent to them alone; one made under the name of a personal
/// key they revoked, sending to them alone, can't be told from it.
pub fn own_copies(
    events: &[crate::people::directory::Event],
    org: &str,
    user: &str,
) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::from([copy_of(&own_writer(org, user))]);
    for e in events
        .iter()
        .filter(|e| e.op == "key.create" && e.org == org)
    {
        let key = e
            .detail
            .as_deref()
            .and_then(|d| serde_json::from_str::<crate::people::directory::KeyDetail>(d).ok());
        if let Some(k) = key
            && let Some(owner) = &k.owner
            && crate::people::directory::forgets(owner, user)
        {
            out.insert(copy_of(&own_writer(org, owner)));
            out.insert(copy_of(&key_writer(org, &k.name, &k.readers)));
        }
    }
    out
}

/// Whether the episode of `source` is one of `copies` ([`own_copies`]).
pub fn is_copy(source: &str, copies: &std::collections::HashSet<String>) -> bool {
    source
        .strip_prefix("otel:")
        .and_then(|s| s.rsplit(':').next())
        .is_some_and(|copy| copies.contains(copy))
}

/// The columns read to list spans without their bodies.
const HEADS: [&str; 14] = [
    "trace_id",
    "span_id",
    "parent_span_id",
    "episodes",
    "writer",
    "listed",
    "service",
    "name",
    "kind",
    "status_code",
    "started_at",
    "duration_ns",
    "recorded_at",
    LISTED_ATTRS,
];

/// The column of what a list of traces says of a span's trace ([`SpanRow::listed_attrs`]).
const LISTED_ATTRS: &str = "listed_attrs";

pub(crate) fn otel_spans_schema() -> Result<iceberg::spec::Schema> {
    crate::schema(&[
        // Lowercase hex, as OTLP JSON writes them; the parent's is empty for a trace's root.
        ("trace_id", true, PrimitiveType::String),
        ("span_id", true, PrimitiveType::String),
        ("parent_span_id", true, PrimitiveType::String),
        // The episode it is read through: erasing it erases the row.
        ("episodes", true, PrimitiveType::String),
        // Who sent it, to which readers, and 1 where its episode lists spans of no conversation.
        ("writer", true, PrimitiveType::String),
        ("listed", true, PrimitiveType::Long),
        // The resource's `service.name`.
        ("service", true, PrimitiveType::String),
        ("name", true, PrimitiveType::String),
        // OTLP's numbers: kind 1 internal … 5 consumer; status 0 unset, 1 ok, 2 error.
        ("kind", true, PrimitiveType::Long),
        ("status_code", true, PrimitiveType::Long),
        ("started_at", true, PrimitiveType::Timestamptz),
        ("duration_ns", true, PrimitiveType::Long),
        // The span, its resource and its scope, as OTLP JSON: all the span was sent with.
        ("span", true, PrimitiveType::String),
        ("resource", true, PrimitiveType::String),
        ("scope", true, PrimitiveType::String),
        ("recorded_at", true, PrimitiveType::Timestamptz),
        // What a list of traces says of the span's trace, as JSON; empty where it says nothing.
        (LISTED_ATTRS, false, PrimitiveType::String),
    ])
}

/// One span.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SpanRow {
    pub trace_id: SharedStr,
    pub span_id: SharedStr,
    pub parent_span_id: SharedStr,
    pub episode: SharedStr,
    pub writer: SharedStr,
    pub listed: bool,
    pub service: SharedStr,
    pub name: SharedStr,
    pub kind: i64,
    pub status_code: i64,
    /// µs since the epoch.
    pub started_at: i64,
    pub duration_ns: i64,
    /// OTLP JSON; empty where the rows were read without them ([`Store::otel_span_heads`]).
    pub span: SharedStr,
    pub resource: SharedStr,
    pub scope: SharedStr,
    /// What a list of traces says of its trace, as a JSON object (the span's `ampup.*` attributes, and `agent` where
    /// it is an agent's run); empty where it says nothing, and for a row stored before the column was.
    pub listed_attrs: SharedStr,
}

/// The rows of one file's `batches` read through an episode `reads` allows, each with when it was recorded: a value
/// the file repeats (its spans' trace, episode, service, ...) is held once.
fn rows_of(
    batches: &[RecordBatch],
    bodies: bool,
    reads: impl Fn(&str) -> bool,
) -> Vec<(i64, SpanRow)> {
    let mut held = crate::Interner::default();
    let mut rows = vec![];
    for b in batches {
        let col = |c: &str| crate::string_column(b, c);
        let (writer, listed) = (col("writer"), longs(b, "listed"));
        let (trace, span, parent) = (col("trace_id"), col("span_id"), col("parent_span_id"));
        let (eps, service, name) = (col("episodes"), col("service"), col("name"));
        let (kind, status, duration) = (
            longs(b, "kind"),
            longs(b, "status_code"),
            longs(b, "duration_ns"),
        );
        let (started, recorded) = (timestamps(b, "started_at"), timestamps(b, "recorded_at"));
        // Missing from a table no span was written to since the column came, null in a row from before.
        let listed_attrs = crate::text(b, LISTED_ATTRS);
        let body = |c: &str| bodies.then(|| col(c));
        let (json, resource, scope) = (body("span"), body("resource"), body("scope"));
        for i in (0..b.num_rows()).filter(|&i| reads(eps.value(i))) {
            let row = SpanRow {
                trace_id: held.at(trace, i),
                span_id: span.value(i).into(),
                parent_span_id: held.at(parent, i),
                episode: held.at(eps, i),
                writer: held.at(writer, i),
                listed: listed[i].unwrap_or_default() == 1,
                service: held.at(service, i),
                name: held.at(name, i),
                kind: kind[i].unwrap_or_default(),
                status_code: status[i].unwrap_or_default(),
                started_at: started[i].unwrap_or_default(),
                duration_ns: duration[i].unwrap_or_default(),
                span: json.map(|c| c.value(i).into()).unwrap_or_default(),
                resource: resource.map(|c| held.at(c, i)).unwrap_or_default(),
                scope: scope.map(|c| held.at(c, i)).unwrap_or_default(),
                listed_attrs: listed_attrs.map(|c| held.at(c, i)).unwrap_or_default(),
            };
            rows.push((recorded[i].unwrap_or_default(), row));
        }
    }
    rows
}

/// One row per span, episode and writer of `rows`, the newest (of those recorded at once, the last), oldest span
/// first.
fn newest(mut rows: Vec<(i64, SpanRow)>) -> Vec<SpanRow> {
    fn key(r: &SpanRow) -> [&str; 4] {
        [&r.trace_id, &r.span_id, &r.episode, &r.writer]
    }
    rows.sort_by(|(a_at, a), (b_at, b)| (key(a), a_at).cmp(&(key(b), b_at)));
    rows.dedup_by(|later, kept| {
        let same = key(&later.1) == key(&kept.1);
        if same {
            std::mem::swap(later, kept);
        }
        same
    });
    let mut all: Vec<SpanRow> = rows.into_iter().map(|(_, r)| r).collect();
    all.sort_by(|a, b| (a.started_at, &a.span_id).cmp(&(b.started_at, &b.span_id)));
    all
}

/// How long before a late span of a trace its conversation may have started to be found
/// ([`Store::otel_trace_conversations`]): traces last minutes. The spans of one that lasts longer are kept, listed as
/// spans of no conversation.
const LATE_SPANS: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

impl Store {
    /// The table, loaded in one round trip to the catalog: whether it exists is asked (two more) only when the load
    /// fails.
    async fn trace_table(
        &self,
        scope: &Scope,
        name: &str,
    ) -> Result<Option<iceberg::table::Table>> {
        let ns = scope.namespace();
        let ident = iceberg::TableIdent::new(iceberg::NamespaceIdent::new(ns.clone()), name.into());
        match self.table(&ns, name).await {
            Ok(t) => Ok(Some(t)),
            Err(_) if !self.has_table(&ident).await? => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// `read` over the table as loaded now (`T`'s default when there is none), loaded and read again when one of its
    /// files is gone: its small files are merged during the day too, on the writer lease's holder, whose swap deletes
    /// the files it replaced at once, so a read on another server that loaded the table just before finds them gone
    /// ([`crate::retry::is_swept`]). Loaded again, it names the merged ones.
    async fn spans_read<T, F, Fut>(&self, scope: &Scope, read: F) -> Result<T>
    where
        T: Default,
        F: Fn(iceberg::table::Table) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        self.trace_table_read(scope, OTEL_SPANS, read).await
    }

    /// [`Store::spans_read`], of the trace table `name`.
    async fn trace_table_read<T, F, Fut>(&self, scope: &Scope, name: &str, read: F) -> Result<T>
    where
        T: Default,
        F: Fn(iceberg::table::Table) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let mut tries = 0u64;
        loop {
            let Some(table) = self.trace_table(scope, name).await? else {
                return Ok(T::default());
            };
            match read(table).await {
                Err(e) if crate::retry::is_swept(&e) && tries < 5 => {
                    tries += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(20 * tries)).await;
                }
                r => return r,
            }
        }
    }

    /// The spans of `scope` that started at or after `since` (µs) and are read through an episode `reads` allows, by
    /// trace, without their bodies: one per span and episode it is read through (the newest row of each), oldest
    /// first. Read a few files at a time, each dropped once its rows are taken: a large org's window is over a
    /// million spans in hundreds of files, and held all at once they took several GB.
    pub async fn otel_span_heads(
        &self,
        scope: &Scope,
        since: i64,
        reads: impl Fn(&str) -> bool,
    ) -> Result<BTreeMap<SharedStr, Vec<SpanRow>>> {
        let reads = &reads;
        self.spans_read(scope, |table| async move {
            let after = iceberg::expr::Reference::new("started_at")
                .greater_than_or_equal_to(iceberg::spec::Datum::timestamptz_micros(since));
            // A table from before `listed_attrs` has no such column to select until a span is written to it.
            let schema = table.metadata().current_schema();
            let heads: Vec<&str> = HEADS
                .into_iter()
                .filter(|c| schema.field_by_name(c).is_some())
                .collect();
            let mut by_trace: BTreeMap<SharedStr, Vec<(i64, SpanRow)>> = BTreeMap::new();
            let mut files = crate::scan_files(&table, Some(&heads), Some(after)).await?;
            while let Some(batches) = files.try_next().await? {
                for row in rows_of(&batches, false, reads) {
                    by_trace
                        .entry(row.1.trace_id.clone())
                        .or_default()
                        .push(row);
                }
            }
            Ok(by_trace
                .into_iter()
                .map(|(trace, rows)| {
                    let mut spans = newest(rows);
                    spans.retain(|s| s.started_at >= since);
                    (trace, spans)
                })
                .filter(|(_, spans)| !spans.is_empty())
                .collect())
        })
        .await
    }

    /// Those of `ids` a row of `scope`'s trace table `name` (its calls or its spans) is read through, as the catalog
    /// holds it now. Only that column is read, a few files at a time, and only what is found is held: these tables
    /// grow with every call, and none of it is wanted in the cache. A file that can't be read fails the whole
    /// answer, never leaves its rows out of it.
    pub async fn trace_cites(
        &self,
        scope: &Scope,
        name: &str,
        ids: &std::collections::HashSet<String>,
    ) -> Result<std::collections::HashSet<String>> {
        if ids.is_empty() {
            return Ok(Default::default());
        }
        self.trace_table_read(scope, name, |table| async move {
            let mut found = std::collections::HashSet::new();
            if (table.metadata().current_schema())
                .field_by_name("episodes")
                .is_none()
            {
                return Ok(found);
            }
            let mut files = crate::scan_files(&table, Some(&["episodes"]), None).await?;
            while let Some(batches) = files.try_next().await? {
                for b in &batches {
                    let episodes = crate::string_column(b, "episodes");
                    for i in 0..episodes.len() {
                        for e in episodes.value(i).split(',').map(str::trim) {
                            if ids.contains(e) && !found.contains(e) {
                                found.insert(e.to_string());
                            }
                        }
                    }
                }
            }
            Ok(found)
        })
        .await
    }

    /// Every span of the trace `trace_id` in `scope`, whole: one per span and episode it is read through.
    pub async fn otel_trace_spans(&self, scope: &Scope, trace_id: &str) -> Result<Vec<SpanRow>> {
        self.spans_read(scope, |table| async move {
            let is = iceberg::expr::Reference::new("trace_id")
                .equal_to(iceberg::spec::Datum::string(trace_id));
            let batches = crate::scan_rows(&table, None, Some(is)).await?;
            Ok(newest(rows_of(&batches, true, |_| true))
                .into_iter()
                .filter(|s| s.trace_id == trace_id)
                .collect())
        })
        .await
    }

    /// Every span of the traces `traces` in `scope`, whole, in one read: one per span and episode it is read
    /// through.
    pub async fn otel_traces_spans(
        &self,
        scope: &Scope,
        traces: &[String],
    ) -> Result<Vec<SpanRow>> {
        if traces.is_empty() {
            return Ok(vec![]);
        }
        let wanted: std::collections::HashSet<&str> = traces.iter().map(String::as_str).collect();
        let wanted = &wanted;
        self.spans_read(scope, |table| async move {
            let is = iceberg::expr::Reference::new("trace_id")
                .is_in(traces.iter().map(iceberg::spec::Datum::string));
            let batches = crate::scan_rows(&table, None, Some(is)).await?;
            Ok(newest(rows_of(&batches, true, |_| true))
                .into_iter()
                .filter(|s| wanted.contains(s.trace_id.as_str()))
                .collect())
        })
        .await
    }

    /// The episode of each trace of `traces` (its id, and when the earliest of its spans at hand started, in µs) whose
    /// conversation `writer` sent before (none for a trace it sent only spans of no conversation of, or nothing): the
    /// newest. Looked for among the spans that started at most [`LATE_SPANS`] before: trace ids are random, and no
    /// file's bounds rule one out, so without that bound every export with a trace of no conversation read every file
    /// of the table.
    pub async fn otel_trace_conversations(
        &self,
        scope: &Scope,
        writer: &str,
        traces: &[(String, i64)],
    ) -> Result<HashMap<String, String>> {
        let Some(first) = traces.iter().map(|(_, at)| *at).min() else {
            return Ok(HashMap::new());
        };
        let since = first.saturating_sub(LATE_SPANS.as_micros() as i64);
        let wanted: std::collections::HashSet<&str> =
            traces.iter().map(|(t, _)| t.as_str()).collect();
        let wanted = &wanted;
        self.spans_read(scope, |table| async move {
            let is = iceberg::expr::Reference::new("trace_id")
                .is_in(traces.iter().map(|(t, _)| iceberg::spec::Datum::string(t)))
                .and(
                    iceberg::expr::Reference::new("started_at")
                        .greater_than_or_equal_to(iceberg::spec::Datum::timestamptz_micros(since)),
                );
            let cols = ["trace_id", "episodes", "writer", "listed", "recorded_at"];
            let mut newest: HashMap<String, (i64, String)> = HashMap::new();
            for b in crate::scan_rows(&table, Some(&cols), Some(is)).await? {
                let (trace, eps, w, listed, at) = (
                    strings(&b, "trace_id"),
                    strings(&b, "episodes"),
                    strings(&b, "writer"),
                    longs(&b, "listed"),
                    timestamps(&b, "recorded_at"),
                );
                for i in 0..b.num_rows() {
                    if w[i] != writer || listed[i] == Some(1) || !wanted.contains(trace[i].as_str())
                    {
                        continue;
                    }
                    let at = at[i].unwrap_or_default();
                    if newest.get(&trace[i]).is_none_or(|(t, _)| *t < at) {
                        newest.insert(trace[i].clone(), (at, eps[i].clone()));
                    }
                }
            }
            Ok(newest.into_iter().map(|(t, (_, e))| (t, e)).collect())
        })
        .await
    }

    /// Which of `episodes` the spans `writer` stored cite: episodes `/v1/traces` filed for that sender, which no
    /// other caller can make so (`/ingest` writes no span rows).
    pub async fn otel_episodes_of_writer(
        &self,
        scope: &Scope,
        writer: &str,
        episodes: &[String],
    ) -> Result<std::collections::HashSet<String>> {
        if episodes.is_empty() {
            return Ok(Default::default());
        }
        let wanted: std::collections::HashSet<&str> = episodes.iter().map(String::as_str).collect();
        let wanted = &wanted;
        self.spans_read(scope, |table| async move {
            let is = iceberg::expr::Reference::new("episodes")
                .is_in(episodes.iter().map(iceberg::spec::Datum::string));
            let mut found = std::collections::HashSet::new();
            for b in crate::scan_rows(&table, Some(&["episodes", "writer"]), Some(is)).await? {
                let (eps, w) = (strings(&b, "episodes"), strings(&b, "writer"));
                for i in 0..b.num_rows() {
                    if w[i] == writer && wanted.contains(eps[i].as_str()) {
                        found.insert(eps[i].clone());
                    }
                }
            }
            Ok(found)
        })
        .await
    }

    /// Every span row that cites one of `episodes`, as (episode, the span as it was stored): what an episode's
    /// spans say of whose they are. Rows of superseded sends too: each was stored under that episode.
    pub async fn otel_spans_citing(
        &self,
        scope: &Scope,
        episodes: &[String],
    ) -> Result<Vec<(String, String)>> {
        if episodes.is_empty() {
            return Ok(vec![]);
        }
        let wanted: std::collections::HashSet<&str> = episodes.iter().map(String::as_str).collect();
        let wanted = &wanted;
        self.spans_read(scope, |table| async move {
            let is = iceberg::expr::Reference::new("episodes")
                .is_in(episodes.iter().map(iceberg::spec::Datum::string));
            let mut found = vec![];
            for b in crate::scan_rows(&table, Some(&["episodes", "span"]), Some(is)).await? {
                let (eps, span) = (strings(&b, "episodes"), strings(&b, "span"));
                for i in 0..b.num_rows() {
                    if wanted.contains(eps[i].as_str()) {
                        found.push((eps[i].clone(), span[i].clone()));
                    }
                }
            }
            Ok(found)
        })
        .await
    }

    /// Which of `spans` (trace id, span id, start in µs) `writer` stored before, in any export: a span is one span
    /// however many times, and in however many batches, its exporter sends it. A span sent again starts when it
    /// started, so only files holding a start within the batch's are read: trace ids are random, and no file's bounds
    /// rule one out, so that bound is what keeps this from reading every file of the table on every export.
    pub async fn otel_spans_stored(
        &self,
        scope: &Scope,
        writer: &str,
        spans: &[(String, String, i64)],
    ) -> Result<std::collections::HashSet<(String, String)>> {
        if spans.is_empty() {
            return Ok(Default::default());
        }
        let wanted: std::collections::HashSet<(&str, &str)> = spans
            .iter()
            .map(|(t, s, _)| (t.as_str(), s.as_str()))
            .collect();
        let traces: std::collections::BTreeSet<&str> =
            spans.iter().map(|(t, _, _)| t.as_str()).collect();
        let first = spans.iter().map(|(_, _, at)| *at).min().unwrap_or_default();
        let last = spans.iter().map(|(_, _, at)| *at).max().unwrap_or_default();
        let (wanted, traces) = (&wanted, &traces);
        self.spans_read(scope, |table| async move {
            let started = iceberg::expr::Reference::new("started_at");
            let is = iceberg::expr::Reference::new("trace_id")
                .is_in(traces.iter().map(|t| iceberg::spec::Datum::string(*t)))
                .and(
                    started
                        .clone()
                        .greater_than_or_equal_to(iceberg::spec::Datum::timestamptz_micros(first)),
                )
                .and(started.less_than_or_equal_to(iceberg::spec::Datum::timestamptz_micros(last)));
            let cols = ["trace_id", "span_id", "writer"];
            let mut stored = std::collections::HashSet::new();
            for b in crate::scan_rows(&table, Some(&cols), Some(is)).await? {
                let (trace, span, w) = (
                    strings(&b, "trace_id"),
                    strings(&b, "span_id"),
                    strings(&b, "writer"),
                );
                for i in 0..b.num_rows() {
                    if w[i] == writer && wanted.contains(&(trace[i].as_str(), span[i].as_str())) {
                        stored.insert((trace[i].clone(), span[i].clone()));
                    }
                }
            }
            Ok(stored)
        })
        .await
    }

    /// Record `rows` in `scope`: each span read through an episode written before it.
    pub async fn write_otel_spans(&self, scope: &Scope, rows: &[SpanRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let ns = scope.namespace();
        self.ensure_table(&ns, OTEL_SPANS, otel_spans_schema()?)
            .await?;
        let table = self.write_target(&ns, OTEL_SPANS).await?;
        let now = now_micros();
        let text = |f: &dyn Fn(&SpanRow) -> &str| -> ArrayRef {
            Arc::new(StringArray::from(rows.iter().map(f).collect::<Vec<_>>()))
        };
        let long = |f: &dyn Fn(&SpanRow) -> i64| -> ArrayRef {
            Arc::new(Int64Array::from(rows.iter().map(f).collect::<Vec<_>>()))
        };
        crate::append_together(
            self.catalog(),
            &table,
            vec![
                ("trace_id", text(&|r| &r.trace_id)),
                ("span_id", text(&|r| &r.span_id)),
                ("parent_span_id", text(&|r| &r.parent_span_id)),
                ("episodes", text(&|r| &r.episode)),
                ("writer", text(&|r| &r.writer)),
                ("listed", long(&|r| r.listed as i64)),
                ("service", text(&|r| &r.service)),
                ("name", text(&|r| &r.name)),
                ("kind", long(&|r| r.kind)),
                ("status_code", long(&|r| r.status_code)),
                (
                    "started_at",
                    crate::ts(rows.iter().map(|r| Some(r.started_at))),
                ),
                ("duration_ns", long(&|r| r.duration_ns)),
                ("span", text(&|r| &r.span)),
                ("resource", text(&|r| &r.resource)),
                ("scope", text(&|r| &r.scope)),
                ("recorded_at", crate::ts(rows.iter().map(|_| Some(now)))),
                (LISTED_ATTRS, text(&|r| &r.listed_attrs)),
            ],
        )
        .await
        .with_context(|| format!("record the spans of {scope}"))?;
        self.forget_missing(&ns, OTEL_SPANS);
        self.invalidate(&ns, OTEL_SPANS);
        *WRITES.lock().unwrap().entry(ns).or_default() += 1;
        Ok(())
    }
}

/// How many times this server wrote spans into each scope namespace ([`writes`]).
static WRITES: std::sync::LazyLock<std::sync::Mutex<HashMap<String, u64>>> =
    std::sync::LazyLock::new(Default::default);

/// How many times this server wrote spans into scope namespace `ns`: a list of traces kept from before the last
/// write is not answered again, so a trace shows in the list as soon as it is stored.
// ponytail: counted per server; with several serving replicas, a write on another one shows once its window ages.
pub fn writes(ns: &str) -> u64 {
    WRITES.lock().unwrap().get(ns).copied().unwrap_or(0)
}
