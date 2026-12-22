//! Where searches and writes spend their time, as histograms (`/metrics`). Stages run beside one another and inside
//! one another (a search's keyword and vector lists run at once; the graph walk is a fact search with stages of its
//! own), so their times don't add up to a request's. Every label is one of the fixed names below: never an org, a
//! person or a query.

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use prometheus::{Histogram, HistogramOpts, HistogramTimer, HistogramVec, IntCounterVec, Opts};

const BUCKETS: [f64; 15] = [
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.2, 0.4, 0.75, 1.5, 3.0, 6.0, 15.0, 60.0,
];

/// The stages of a search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Search {
    /// A search waiting while its index is opened: none was open in this process, or not the versions its page or
    /// snapshot is pinned to.
    IndexOpen,
    /// A search waiting while an index opened before is checked, and opened again if a newer one landed.
    IndexReopen,
    /// The same check and reopen in the background, no search waiting on it.
    IndexReopenBackground,
    /// Text newer than the index, read from the tables and the episodes' bodies.
    Tail,
    /// The query's embedding.
    Embed,
    /// One keyword list: the ids and scores the index answers.
    Keyword,
    /// One vector list: the ids and distances the index answers, reranked.
    Vector,
    /// The rows of ranked ids, taken from the index's files or from memory.
    RowReads,
    /// What the caller may read, before the search: the directory and the memory's visibility state.
    AccessChecks,
    /// The decisions model rating what was found.
    Judge,
    /// The graph walk: facts of, and one link from, what was named or found.
    Graph,
}

impl Search {
    const ALL: [Search; 11] = [
        Search::IndexOpen,
        Search::IndexReopen,
        Search::IndexReopenBackground,
        Search::Tail,
        Search::Embed,
        Search::Keyword,
        Search::Vector,
        Search::RowReads,
        Search::AccessChecks,
        Search::Judge,
        Search::Graph,
    ];

    fn name(self) -> &'static str {
        match self {
            Search::IndexOpen => "index_open",
            Search::IndexReopen => "index_reopen",
            Search::IndexReopenBackground => "index_reopen_background",
            Search::Tail => "tail",
            Search::Embed => "embed",
            Search::Keyword => "keyword",
            Search::Vector => "vector",
            Search::RowReads => "row_reads",
            Search::AccessChecks => "access_checks",
            Search::Judge => "judge",
            Search::Graph => "graph",
        }
    }

    /// Times this stage until the guard is dropped: an early return, an error and a cancelled search are counted too.
    pub fn start(self) -> HistogramTimer {
        SEARCH_STAGE_SECONDS
            .with_label_values(&[self.name()])
            .start_timer()
    }
}

/// Seconds in one stage of a search.
pub static SEARCH_STAGE_SECONDS: LazyLock<HistogramVec> = LazyLock::new(|| {
    let h = HistogramVec::new(
        HistogramOpts::new(
            "memstore_search_stage_seconds",
            "Seconds in one stage of a search, waits included. Stages overlap and nest, so they don't sum to a search's time",
        )
        .buckets(BUCKETS.to_vec()),
        &["stage"],
    )
    .expect("valid search histogram");
    // Every stage is there from the start, so a dashboard tells one that never ran from one not measured.
    for s in Search::ALL {
        h.with_label_values(&[s.name()]);
    }
    h
});

/// Rows searches took from the source text index's files (not from memory), by part: `keys`, `texts` or
/// `occurrences`.
pub static SEARCH_ROWS_READ: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        Opts::new(
            "memstore_search_rows_read_total",
            "Rows source text searches took from the index's files rather than from memory, by part (keys, texts, occurrences)",
        ),
        &["part"],
    )
    .expect("valid search counter")
});

/// Source text searches answered from the index open here while a newer version was looked for or opened behind them,
/// past the point where a search used to wait for it.
pub static SEARCHES_OF_OLDER_INDEX: LazyLock<prometheus::IntCounter> = LazyLock::new(|| {
    prometheus::IntCounter::new(
        "memstore_search_older_index_total",
        "Source text searches answered from the index already open, with what is newer read beside it, while a newer version was opened in the background",
    )
    .expect("valid search counter")
});

/// Seconds in one stage of a write: `queued` (for its group commit to begin), `rows_committed` (the data tables'
/// appends) and `ledger_committed` (the ledger's append, which makes the rows memory). The last two once a group.
pub static WRITE_STAGE_SECONDS: LazyLock<HistogramVec> = LazyLock::new(|| {
    HistogramVec::new(
        HistogramOpts::new(
            "memstore_write_stage_seconds",
            "Seconds in one stage of a write: queued (per commit), rows_committed and ledger_committed (per group commit)",
        )
        .buckets(BUCKETS.to_vec()),
        &["stage"],
    )
    .expect("valid write histogram")
});

/// Seconds from a commit's landing to the first state of main holding it that reads are served from, on the server
/// that wrote it. Searches read what the index doesn't hold yet straight from the tables, so a commit is searchable
/// from that state on, indexed or not. A state is made when something reads the memory, so a memory nobody reads
/// counts its idle time too.
pub static SEARCHABLE_SECONDS: LazyLock<Histogram> = LazyLock::new(|| {
    Histogram::with_opts(
        HistogramOpts::new(
            "memstore_write_searchable_seconds",
            "Seconds from a commit to the first state reads are served from that holds it, on the server that wrote it (made on a read, so idle time counts)",
        )
        .buckets(vec![
            0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 300.0, 1800.0,
        ]),
    )
    .expect("valid searchable histogram")
});

/// Commits landed here that no state of main holds yet, by namespace: when each landed. The newest
/// [`PENDING_MAX`] of a namespace.
static PENDING: LazyLock<Mutex<HashMap<String, VecDeque<Instant>>>> =
    LazyLock::new(Default::default);
const PENDING_MAX: usize = 256;

/// A commit to main of `ns` landed now.
pub(crate) fn landed(ns: &str) {
    let mut all = PENDING.lock().unwrap();
    let q = all.entry(ns.to_string()).or_default();
    if q.len() == PENDING_MAX {
        q.pop_front();
    }
    q.push_back(Instant::now());
}

/// Reads of main of `ns` are served from here on from a state made from tables read at `read_at`: every commit landed
/// here before then is in it.
pub(crate) fn served(ns: &str, read_at: Instant) {
    let mut all = PENDING.lock().unwrap();
    let Some(q) = all.get_mut(ns) else {
        return;
    };
    while q.front().is_some_and(|at| *at <= read_at) {
        if let Some(at) = q.pop_front() {
            SEARCHABLE_SECONDS.observe(at.elapsed().as_secs_f64());
        }
    }
    if q.is_empty() {
        all.remove(ns);
    }
}
