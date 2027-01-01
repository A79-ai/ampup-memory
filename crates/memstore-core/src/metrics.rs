//! A server's Prometheus metrics (`/metrics`).
//!
//! Every label takes its values from a fixed, small set the server owns, never from a caller's text:
//! a route template ([`crate::audit::route`]), an HTTP status, a refusal reason code
//! ([`crate::audit::Reason`]), a key role, and an org name only when the directory holds that org
//! (else `-`). No user, key name, token, raw path or query ever becomes a label or a value, so a scrape
//! leaks nothing an operator's dashboard shouldn't hold and the series count stays bounded (by the
//! routes times the statuses, the reasons, and the directory's orgs times four roles).
//!
//! `/metrics` is served on its own port (`AMPUP_MEMORY_METRICS_PORT`, bound like the public port), or on
//! the public port to the operator's admin key only: never to anyone else.

use prometheus::{
    Encoder, Histogram, HistogramOpts, IntCounter, IntCounterVec, IntGauge, IntGaugeVec, Opts,
    Registry, TextEncoder,
};

/// The directory's own metrics: kept with the directory a server holds (so they outlive a store
/// rebuilt on refresh), and registered with the server's metrics.
pub struct DirMetrics {
    /// Seconds a directory load from the catalog took (reading the log's new rows and folding them).
    pub refresh_seconds: Histogram,
    /// Directory commits that lost a compare-and-set to another server and were re-planned.
    pub commit_retries: IntCounter,
    /// 1 while the directory log holds a change this engine can't read, of a newer version or an op it
    /// doesn't know (the fold stops before it, and no one is signed in); 0 otherwise.
    pub blocked: IntGauge,
    /// The version of that change (0: none).
    pub blocked_version: IntGauge,
    /// Loads that met a change this engine can't read.
    pub unsupported_events: IntCounter,
    /// First loads whose newest snapshot was not what the log folds to (so not loaded: the log was
    /// replayed). Someone who can write the catalog wrote it, or a bug did.
    pub snapshot_refused: IntCounter,
}

impl Default for DirMetrics {
    fn default() -> Self {
        DirMetrics {
            refresh_seconds: Histogram::with_opts(
                HistogramOpts::new(
                    "memstore_directory_refresh_seconds",
                    "Time to load the directory's new changes from the catalog and fold them",
                )
                .buckets(vec![0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0]),
            )
            .unwrap(),
            commit_retries: IntCounter::new(
                "memstore_directory_commit_retries_total",
                "Directory commits re-planned after another server committed first",
            )
            .unwrap(),
            blocked: IntGauge::new(
                "memstore_directory_blocked",
                "1 while the directory log holds a change this server can't read (a newer version, or an op it doesn't know): it signs no one in and refuses directory writes",
            )
            .unwrap(),
            blocked_version: IntGauge::new(
                "memstore_directory_blocked_event_version",
                "The version of the change this server can't read (0: none)",
            )
            .unwrap(),
            unsupported_events: IntCounter::new(
                "memstore_directory_unsupported_events_total",
                "Directory loads that met a change this server can't read",
            )
            .unwrap(),
            snapshot_refused: IntCounter::new(
                "memstore_directory_snapshot_refused_total",
                "First directory loads whose snapshot was not what the log folds to: it was ignored and the log replayed",
            )
            .unwrap(),
        }
    }
}

impl DirMetrics {
    /// A fold was loaded: whether it stopped before a change it can't read.
    pub fn loaded(&self, blocked: Option<(i64, i64)>) {
        match blocked {
            Some((version, at)) => {
                self.unsupported_events.inc();
                if self.blocked.get() == 0 || self.blocked_version.get() != version {
                    eprintln!(
                        "ALERT directory: the log has {} at {at}: this server signs no one in, refuses directory writes and reports not ready until it is upgraded",
                        crate::people::directory::blocked_why(version)
                    );
                }
                self.blocked.set(1);
                self.blocked_version.set(version);
            }
            None => {
                if self.blocked.get() == 1 {
                    eprintln!("directory: every change folds again");
                }
                self.blocked.set(0);
                self.blocked_version.set(0);
            }
        }
    }
}

/// The server's metrics.
pub struct Metrics {
    registry: Registry,
    /// Requests by route template and status.
    pub requests: IntCounterVec,
    /// Seconds from a request's headers being read to its response, by route template.
    pub request_seconds: prometheus::HistogramVec,
    /// Seconds the Studio's reads (`/browse` and its lists) took, by op and org: `/browse` alone lumps every page.
    pub studio_read_seconds: prometheus::HistogramVec,
    /// Seconds an MCP `tools/call` took to answer, by tool (one the server knows, else `other`) and outcome
    /// (`ok`, `error`, `tool-error`): the route histogram lumps every tool under `/mcp`.
    pub mcp_tool_seconds: prometheus::HistogramVec,
    /// 401s, 403s and 429s by reason code.
    pub refusals: IntCounterVec,
    /// Service keys' authenticated uses by their org (`-` unless the directory holds it) and role.
    pub key_uses: IntCounterVec,
    /// 429s by which limit (`default` or `ingest`).
    pub rate_limited: IntCounterVec,
    /// Seconds since the start of the last index update that brought every served scope's index up to
    /// date (since the server started, until one has). Set when scraped.
    pub index_lag: prometheus::Gauge,
    /// Index updates that failed (search keeps the previous index).
    pub index_failures: IntCounter,
}

impl Metrics {
    pub fn new() -> Self {
        let registry = Registry::new();
        let vec = |name: &str, help: &str, labels: &[&str]| {
            let c = IntCounterVec::new(Opts::new(name, help), labels).unwrap();
            registry.register(Box::new(c.clone())).unwrap();
            c
        };
        let requests = vec(
            "memstore_http_requests_total",
            "Requests by route template and HTTP status",
            &["route", "status"],
        );
        let request_seconds = prometheus::HistogramVec::new(
            HistogramOpts::new(
                "memstore_http_request_seconds",
                "Seconds from a request's headers being read to its response, by route template",
            )
            .buckets(vec![
                0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
            ]),
            &["route"],
        )
        .unwrap();
        registry
            .register(Box::new(request_seconds.clone()))
            .unwrap();
        let studio_read_seconds = prometheus::HistogramVec::new(
            HistogramOpts::new(
                "memstore_studio_read_seconds",
                "Seconds from a Studio read's headers being read to its response, by op and org",
            )
            .buckets(vec![
                0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
            ]),
            &["op", "org"],
        )
        .unwrap();
        registry
            .register(Box::new(studio_read_seconds.clone()))
            .unwrap();
        let mcp_tool_seconds = prometheus::HistogramVec::new(
            HistogramOpts::new(
                "memstore_mcp_tool_seconds",
                "Seconds an MCP tools/call took to answer, by tool and outcome",
            )
            .buckets(vec![
                0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
            ]),
            &["tool", "outcome"],
        )
        .unwrap();
        registry
            .register(Box::new(mcp_tool_seconds.clone()))
            .unwrap();
        let refusals = vec(
            "memstore_auth_refusals_total",
            "Refused requests (401, 403, 429) by reason code",
            &["reason"],
        );
        let key_uses = vec(
            "memstore_key_uses_total",
            "Service key uses by org (- unless the directory holds it) and role",
            &["org", "role"],
        );
        let rate_limited = vec(
            "memstore_rate_limited_total",
            "Requests answered 429 by which limit (default, ingest)",
            &["limit"],
        );
        let index_lag = prometheus::Gauge::new(
            "memstore_index_freshness_lag_seconds",
            "Seconds since the start of the last index update that brought every served scope up to date",
        )
        .unwrap();
        registry.register(Box::new(index_lag.clone())).unwrap();
        let index_failures = IntCounter::new(
            "memstore_index_update_failures_total",
            "Index updates that failed (search keeps the previous index)",
        )
        .unwrap();
        registry.register(Box::new(index_failures.clone())).unwrap();
        Metrics {
            registry,
            requests,
            request_seconds,
            studio_read_seconds,
            mcp_tool_seconds,
            refusals,
            key_uses,
            rate_limited,
            index_lag,
            index_failures,
        }
    }

    /// Add a collector kept elsewhere (the directory's, the audit recorder's).
    pub fn register(&self, c: Box<dyn prometheus::core::Collector>) {
        if let Err(e) = self.registry.register(c) {
            eprintln!("metrics: {e}");
        }
    }

    /// Register the directory's metrics.
    pub fn register_dir(&self, d: &DirMetrics) {
        self.register(Box::new(d.refresh_seconds.clone()));
        self.register(Box::new(d.commit_retries.clone()));
        self.register(Box::new(d.blocked.clone()));
        self.register(Box::new(d.blocked_version.clone()));
        self.register(Box::new(d.unsupported_events.clone()));
        self.register(Box::new(d.snapshot_refused.clone()));
    }

    /// The Prometheus text format.
    pub fn render(&self) -> String {
        let mut out = vec![];
        TextEncoder::new()
            .encode(&self.registry.gather(), &mut out)
            .unwrap_or_default();
        String::from_utf8(out).unwrap_or_default()
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

/// The audit recorder's metrics.
pub struct AuditMetrics {
    /// Buffered audit writes that failed (their rows are kept and retried).
    pub flush_failures: IntCounter,
    /// Audit events dropped because the buffer was full.
    pub dropped: IntCounter,
}

impl Default for AuditMetrics {
    fn default() -> Self {
        AuditMetrics {
            flush_failures: IntCounter::new(
                "memstore_audit_flush_failures_total",
                "Writes of buffered audit events that failed (kept and retried)",
            )
            .unwrap(),
            dropped: IntCounter::new(
                "memstore_audit_dropped_events_total",
                "Audit events dropped because the buffer was full",
            )
            .unwrap(),
        }
    }
}

impl Metrics {
    /// Register the audit recorder's metrics.
    pub fn register_audit(&self, a: &AuditMetrics) {
        self.register(Box::new(a.flush_failures.clone()));
        self.register(Box::new(a.dropped.clone()));
    }
}

/// Team purges the nightly retry tried again and that failed ([`crate::team_purge::retry`]).
pub static TEAM_PURGE_RETRY_FAILURES: std::sync::LazyLock<IntCounter> =
    std::sync::LazyLock::new(|| {
        IntCounter::new(
            "memstore_team_purge_retry_failures_total",
            "Purges of a team's memory that stopped and that the nightly retry failed to finish",
        )
        .unwrap()
    });

/// Ended sessions whose messages a sweep read for preferences, as they weren't when they came.
pub static SESSIONS_READ_LATER: std::sync::LazyLock<IntCounter> = std::sync::LazyLock::new(|| {
    IntCounter::new(
        "memstore_sessions_read_later_total",
        "Ended sessions a sweep read for preferences because their messages weren't read as they came",
    )
    .unwrap()
});

/// What people typed or set as a rule that wasn't read into notes of theirs and won't be, by kind.
pub static NOTES_LEFT_OUT: std::sync::LazyLock<IntCounterVec> = std::sync::LazyLock::new(|| {
    IntCounterVec::new(
        Opts::new(
            "memstore_notes_left_out_total",
            "Sessions whose standing rules or preferences weren't kept as notes and won't be, by kind",
        ),
        &["kind"],
    )
    .unwrap()
});

/// Orgs a table of which, or of a team of theirs, has no metadata file ([`crate::missing`]), by the table: what needs it
/// is refused meanwhile.
pub static ORGS_MISSING_A_TABLE: std::sync::LazyLock<IntGaugeVec> = std::sync::LazyLock::new(
    || {
        IntGaugeVec::new(
            Opts::new(
                "memstore_orgs_missing_a_table",
                "Orgs one of whose tables, or of a team's of theirs, has no metadata file, by table: what needs it is answered 503",
            ),
            &["table"],
        )
        .unwrap()
    },
);

/// Tables a purge dropped whose metadata files it then couldn't delete (`Store::purge_tables`).
pub static PURGED_TABLE_METADATA_LEFT: std::sync::LazyLock<IntCounter> = std::sync::LazyLock::new(
    || {
        IntCounter::new(
            "memstore_purged_table_metadata_left_total",
            "Tables a purge dropped whose last metadata files, which hold no row's values, it failed to delete",
        )
        .unwrap()
    },
);

/// Store commits that failed to land (each caller's commit in a failed group commit counts once): the
/// data or ledger append gave up. Served as `memstore_store_commit_failures_total`; the
/// `store_commit_failures` alert reads it.
pub static STORE_COMMIT_FAILURES: std::sync::LazyLock<IntCounter> =
    std::sync::LazyLock::new(|| {
        IntCounter::new(
            "memstore_store_commit_failures_total",
            "Store commits (episodes, facts, extractions) that failed to land",
        )
        .unwrap()
    });

/// Session records a write-out kept for the next one because they could not be checked. Served
/// as `memstore_session_records_kept_back_total`.
pub static RECORDS_KEPT_BACK: std::sync::LazyLock<IntCounter> = std::sync::LazyLock::new(|| {
    IntCounter::new(
        "memstore_session_records_kept_back_total",
        "Session records kept for the next write-out, not checked",
    )
    .unwrap()
});

/// Session records a stopping server hadn't written. Served as `memstore_session_records_unwritten_at_stop_total`.
pub static RECORDS_UNWRITTEN: std::sync::LazyLock<IntCounter> = std::sync::LazyLock::new(|| {
    IntCounter::new(
        "memstore_session_records_unwritten_at_stop_total",
        "Session records a stopping server had not written",
    )
    .unwrap()
});

/// Requests whose API key matched one past its expiry. A person's expired sign-in isn't one: it refreshes,
/// where a service still sending an expired key is failing every request. Served as
/// `memstore_expired_key_refusals_total`; the `key_expiry` alert reads it.
pub static EXPIRED_KEY_REFUSALS: std::sync::LazyLock<IntCounter> = std::sync::LazyLock::new(|| {
    IntCounter::new(
        "memstore_expired_key_refusals_total",
        "Requests refused because their API key had expired",
    )
    .unwrap()
});

/// A server's keys file metrics (`AMPUP_MEMORY_API_KEYS`), its own: kept with the keys it read
/// (`TokenAuth::keys_file_metrics`), so each server says how its own file reads, whatever other servers share its
/// process.
#[derive(Clone)]
pub struct KeysFileMetrics {
    /// 1 while the keys file as it is now can't be read or doesn't parse: the server keeps the keys it last read,
    /// so a key removed from the file since still works here. 0 once the file reads again.
    pub failing: IntGauge,
    /// Times the keys file was read again because it changed, and its new keys took effect.
    pub reloads: IntCounter,
}

impl Default for KeysFileMetrics {
    fn default() -> Self {
        KeysFileMetrics {
            failing: IntGauge::new(
                "memstore_keys_file_failing",
                "1 while the keys file can't be read or parsed (the keys last read are kept)",
            )
            .unwrap(),
            reloads: IntCounter::new(
                "memstore_keys_file_reloads_total",
                "Times a changed keys file was read and its keys took effect",
            )
            .unwrap(),
        }
    }
}

impl Metrics {
    /// Register a server's keys file metrics.
    pub fn register_keys_file(&self, k: &KeysFileMetrics) {
        self.register(Box::new(k.failing.clone()));
        self.register(Box::new(k.reloads.clone()));
    }
}

/// 1 while this server holds the writer lease (does the background writing: extraction, sharing, index
/// updates), else 0; 1 too with `AMPUP_MEMORY_WRITER_LEASE=off`. Summed over a catalog's servers it is 1: 0 for
/// longer than a minute means nothing is extracted or indexed anywhere.
pub static WRITER_LEASE_HELD: std::sync::LazyLock<IntGauge> = std::sync::LazyLock::new(|| {
    IntGauge::new(
        "memstore_writer_lease_held",
        "1 while this server holds the writer lease and does the background writing",
    )
    .unwrap()
});

/// 1 while the writer lease can't be kept from this server: its location takes no lease (`/ready` says why
/// and answers 503), or its last attempt to beat or take it failed.
pub static WRITER_LEASE_FAILING: std::sync::LazyLock<IntGauge> = std::sync::LazyLock::new(|| {
    IntGauge::new(
        "memstore_writer_lease_failing",
        "1 while the writer lease can't be placed, taken or kept from this server",
    )
    .unwrap()
});

/// Episodes the last extraction round found waiting to be read, summed over the scopes it visited (each
/// scope's round reads at most 200, so this is at most 200 per scope). 0 without an extraction model.
/// The `extraction_backlog` alert reads it.
pub static EXTRACTION_BACKLOG: std::sync::LazyLock<IntGauge> = std::sync::LazyLock::new(|| {
    IntGauge::new(
        "memstore_extraction_backlog_episodes",
        "Episodes the last extraction round found waiting to be read (at most 200 per scope)",
    )
    .unwrap()
});

/// Live data files of the system ledger (`memory_system.ledger`): one per ledger commit since its last compaction,
/// and what a cold read (each server's first, at start) reads. Set on every maintenance round, by every server.
pub static LEDGER_DATA_FILES: std::sync::LazyLock<IntGauge> = std::sync::LazyLock::new(|| {
    IntGauge::new(
        "memstore_ledger_data_files",
        "Live data files of the system ledger (one per commit since its last compaction)",
    )
    .unwrap()
});

/// When the ledger's last compaction committed (unix seconds; 0 while unknown), as the ledger records it: the same
/// on every server, whichever ran it (`serve`'s timer or `memstore compact-ledger`).
pub static LEDGER_COMPACTED_AT: std::sync::LazyLock<IntGauge> = std::sync::LazyLock::new(|| {
    IntGauge::new(
        "memstore_ledger_compaction_last_success_timestamp_seconds",
        "Unix time the system ledger's last compaction committed (0: unknown)",
    )
    .unwrap()
});

/// Seconds a ledger compaction run by this server's timer took, read to sweep.
pub static LEDGER_COMPACTION_SECONDS: std::sync::LazyLock<Histogram> =
    std::sync::LazyLock::new(|| {
        Histogram::with_opts(
            HistogramOpts::new(
                "memstore_ledger_compaction_duration_seconds",
                "Seconds a ledger compaction run by this server's timer took, read to sweep",
            )
            .buckets(vec![
                0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0,
            ]),
        )
        .unwrap()
    });

/// Ledger compactions (or sweeps of an interrupted one) by this server's timer that failed.
pub static LEDGER_COMPACTION_FAILURES: std::sync::LazyLock<IntCounter> = std::sync::LazyLock::new(
    || {
        IntCounter::new(
            "memstore_ledger_compaction_failures_total",
            "Ledger compactions (or sweeps of an interrupted one) by this server's timer that failed",
        )
        .unwrap()
    },
);

/// 1 while the ledger holds more data files than the timer compacts in one run: an operator runs `memstore
/// compact-ledger` once.
pub static LEDGER_COMPACTION_CLI_NEEDED: std::sync::LazyLock<IntGauge> = std::sync::LazyLock::new(
    || {
        IntGauge::new(
            "memstore_ledger_compaction_cli_needed",
            "1 while the ledger holds more data files than the timer compacts (run ampup-memory compact-ledger once)",
        )
        .unwrap()
    },
);

/// Reads of a scope's visibility state, by how each was served: `current` (the state of the tables read),
/// `lagged` (main's last state while the next is built, [`crate::Store::pin_lagging`]) or `built` (built, or waited for,
/// before it was served).
pub static VIS_READS: std::sync::LazyLock<prometheus::IntCounterVec> = std::sync::LazyLock::new(
    || {
        prometheus::IntCounterVec::new(
            Opts::new(
                "memstore_visibility_reads_total",
                "Reads of a scope's visibility state, by how each was served (current, lagged, built)",
            ),
            &["served"],
        )
        .unwrap()
    },
);

/// Reads that may have been served main's last state but were built for first, by why (a fixed set of reasons the
/// store names).
pub static VIS_LAG_REFUSED: std::sync::LazyLock<prometheus::IntCounterVec> =
    std::sync::LazyLock::new(|| {
        prometheus::IntCounterVec::new(
            Opts::new(
                "memstore_visibility_lag_refused_total",
                "Reads that could have lagged but waited for a visibility build, by why",
            ),
            &["why"],
        )
        .unwrap()
    });

/// Seconds a visibility state took to build, by whether a read waited for it (`read`) or not (`background`).
pub static VIS_BUILD_SECONDS: std::sync::LazyLock<prometheus::HistogramVec> =
    std::sync::LazyLock::new(|| {
        prometheus::HistogramVec::new(
            HistogramOpts::new(
                "memstore_visibility_build_seconds",
                "Seconds a scope's visibility state took to build, by whether a read waited (read) or not (background)",
            )
            .buckets(vec![0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 4.0, 8.0, 16.0]),
            &["trigger"],
        )
        .unwrap()
    });

/// Visibility states built, by how: `incremental` (main's last state with what was appended since), `kept` (a
/// branch's last state, which a build would give again) or `full`.
pub static VIS_BUILDS: std::sync::LazyLock<prometheus::IntCounterVec> = std::sync::LazyLock::new(
    || {
        prometheus::IntCounterVec::new(
        Opts::new(
            "memstore_visibility_builds_total",
            "Visibility states built, by how: incremental (main's last state with what was appended since), kept (a branch's last state, which a build would give again) or full",
        ),
        &["how"],
    )
    .unwrap()
    },
);

/// Checks, before a forget or an org's delete, of whether the catalog can end a rewrite that stopped
/// (`Store::check_rewrites`), by outcome: `ok`, `failed`, or `unknown` (the catalog was busy).
pub static ENDING_CHECKS: std::sync::LazyLock<prometheus::IntCounterVec> = std::sync::LazyLock::new(
    || {
        prometheus::IntCounterVec::new(
            prometheus::Opts::new(
                "memstore_rewrite_ending_checks_total",
                "Checks of whether the catalog takes a snapshot with nothing new in it and refuses a commit on the one before, by outcome",
            ),
            &["outcome"],
        )
        .unwrap()
    },
);

/// Sweeps that ended rewrites which had stopped, before deleting their files (`Store::end_passes`), by outcome:
/// `ended`, or `failed` (the snapshot that ends them didn't land, and their files were kept).
pub static REWRITES_ENDED: std::sync::LazyLock<prometheus::IntCounterVec> =
    std::sync::LazyLock::new(|| {
        prometheus::IntCounterVec::new(
            prometheus::Opts::new(
                "memstore_stopped_rewrites_ended_total",
                "Sweeps that ended stopped rewrites of a table before deleting their files, by outcome",
            ),
            &["outcome"],
        )
        .unwrap()
    });

/// Files in tables' `data/` and `metadata/` that nothing names, as the nightly window counted them
/// (`crate::offboard::unnamed`), by kind: `data`, `manifest`, `manifest_list`, `metadata` or `other`. A file still there
/// is counted again each night its scope has a turn.
pub static UNNAMED_FILES: std::sync::LazyLock<prometheus::IntCounterVec> = std::sync::LazyLock::new(
    || {
        prometheus::IntCounterVec::new(
            prometheus::Opts::new(
                "memstore_unnamed_files_counted_total",
                "Files older than 7 days that no table names, counted by the nightly window, by kind",
            ),
            &["kind"],
        )
        .unwrap()
    },
);

/// Those of them the nightly window deleted (`crate::offboard::unnamed`), by table (its name, never whose) and kind.
pub static UNNAMED_DELETED: std::sync::LazyLock<prometheus::IntCounterVec> =
    std::sync::LazyLock::new(|| {
        prometheus::IntCounterVec::new(
            prometheus::Opts::new(
                "memstore_unnamed_files_deleted_total",
                "Files older than 7 days that no table names, deleted by the nightly window, by table and kind",
            ),
            &["table", "kind"],
        )
        .unwrap()
    });

/// Stored texts that don't match a scope's records, as the nightly window counted them (`crate::offboard::texts`), by
/// kind: `lost` (a current record's, not there), `unnamed` (no record's, older than 7 days) or `empty`. Counted again
/// each night its scope has a turn.
pub static STORED_TEXTS: std::sync::LazyLock<prometheus::IntCounterVec> =
    std::sync::LazyLock::new(|| {
        prometheus::IntCounterVec::new(
            prometheus::Opts::new(
                "memstore_stored_texts_counted_total",
                "Stored texts that don't match the records, counted by the nightly window, by kind",
            ),
            &["kind"],
        )
        .unwrap()
    });

/// Scopes of a night by what became of the count of their stored texts: `counted`, `not_counted` (its line says why),
/// `unchanged_skipped` (nothing changed there, so it had no turn) or `done_earlier` (before a restart that night).
pub static STORED_TEXTS_SCOPES: std::sync::LazyLock<prometheus::IntCounterVec> =
    std::sync::LazyLock::new(|| {
        prometheus::IntCounterVec::new(
            prometheus::Opts::new(
                "memstore_stored_texts_scopes_total",
                "Scopes of the nightly window, by what became of the count of their stored texts",
            ),
            &["outcome"],
        )
        .unwrap()
    });

/// Tables the nightly window looked for unnamed files in, by outcome: `counted`, or `not_counted` (the night's log line
/// says why).
pub static UNNAMED_TABLES: std::sync::LazyLock<prometheus::IntCounterVec> =
    std::sync::LazyLock::new(|| {
        prometheus::IntCounterVec::new(
            prometheus::Opts::new(
                "memstore_unnamed_files_tables_total",
                "Tables the nightly window looked for unnamed files in, by outcome",
            ),
            &["outcome"],
        )
        .unwrap()
    });

/// Plans of a scope's facts table (the data files a key lookup, a search's tail and a kept answer's mark read), by how
/// each was made: `full` (every manifest the snapshot names), `incremental` (the last plan with the manifests appended
/// since) or `moved` (an own write's: the last plan with what the write appended, from the table it committed, with
/// no catalog load); and by what made it: a read that waited for it, as none was cached (`cold`), an own write had made
/// it stale (`written`) or it was past the hard staleness limit (`hard`); a refresh in the background (`background`);
/// or an own write (`write`).
pub static FACTS_PLANS: std::sync::LazyLock<prometheus::IntCounterVec> = std::sync::LazyLock::new(
    || {
        prometheus::IntCounterVec::new(
            Opts::new(
                "memstore_facts_plans_total",
                "Plans of a scope's facts table, by how (full, incremental, moved) and what made it (cold, written, hard, background, write)",
            ),
            &["how", "trigger"],
        )
        .unwrap()
    },
);

/// Looks made at whether only memory was added since a state was built (`Store::looked`): the reads that need the same
/// one at once share it, so this grows with the changes read, not with the reads.
pub static VIS_LOOKS: std::sync::LazyLock<IntCounter> = std::sync::LazyLock::new(|| {
    IntCounter::new(
        "memstore_visibility_looks_total",
        "Looks made at whether only memory was added since a visibility state was built",
    )
    .unwrap()
});

/// Lagged reads a fresh build showed held something it took away (debug builds check): never more than 0.
pub static VIS_ORACLE_DIVERGENCE: std::sync::LazyLock<IntCounter> = std::sync::LazyLock::new(
    || {
        IntCounter::new(
            "memstore_visibility_oracle_divergence_total",
            "Lagged visibility reads a fresh build showed held memory it took away (checked in debug builds)",
        )
        .unwrap()
    },
);

/// Reads answered from an answer kept for their reader (`kept_answers`), rather than worked out while they waited: as
/// it is now, or main's last while the next is worked out.
pub static KEPT_ANSWERS_SERVED: std::sync::LazyLock<IntCounter> = std::sync::LazyLock::new(|| {
    IntCounter::new(
        "memstore_kept_answers_served_total",
        "Reads answered from an answer kept for their reader, rather than worked out while they waited",
    )
    .unwrap()
});

/// Studio reads of the readers a scope's file lists made again on a server once memory lost something there, ahead of
/// their next visits (`home_readers`' round after a loss): what a visit right after a loss is answered from.
pub static READS_MADE_AFTER_LOSS: std::sync::LazyLock<IntCounter> = std::sync::LazyLock::new(
    || {
        IntCounter::new(
        "memstore_reads_made_after_loss_total",
        "Studio reads of a scope's recent readers made again ahead of their visits once memory lost something",
    )
    .unwrap()
    },
);

/// Proposals whose readability a list worked out, by from what: `main` (main's visibility state and the rows their
/// branches wrote) or `branch` (their branch's own state, built for it).
pub static PROPOSAL_READS: std::sync::LazyLock<prometheus::IntCounterVec> =
    std::sync::LazyLock::new(|| {
        prometheus::IntCounterVec::new(
            Opts::new(
                "memstore_proposal_reads_total",
                "Proposals a list checked a reader may see, by from what: main (main's state) or branch (the branch's state, built)",
            ),
            &["from"],
        )
        .unwrap()
    });

/// Proposals whose readability from main's state differed from their branch's (checked in debug builds):
/// never more than 0.
pub static PROPOSAL_READ_DIVERGENCE: std::sync::LazyLock<IntCounter> = std::sync::LazyLock::new(
    || {
        IntCounter::new(
            "memstore_proposal_read_divergence_total",
            "Proposals a reader may see by main's state but not by their branch's, or the other way (checked in debug builds)",
        )
        .unwrap()
    },
);

/// Seconds working out what main sees in a scope's held ledger for a fold of its governance table, by how: `full` (a
/// walk of main's whole graph) or `incremental` (what main saw in the last ledger, with the rows appended since).
pub static MAIN_VISIBLE_SECONDS: std::sync::LazyLock<prometheus::HistogramVec> =
    std::sync::LazyLock::new(|| {
        prometheus::HistogramVec::new(
            HistogramOpts::new(
                "memstore_main_visible_seconds",
                "Seconds working out what main sees in a held ledger for a governance fold, by how: full (a walk of main's graph) or incremental (the last ledger's, with the rows appended since)",
            )
            .buckets(vec![0.0001, 0.001, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.0]),
            &["how"],
        )
        .unwrap()
    });

/// What main sees in a held ledger, carried from the last one, that a full walk showed differ
/// (debug builds check): never more than 0.
pub static MAIN_VISIBLE_ORACLE_DIVERGENCE: std::sync::LazyLock<IntCounter> =
    std::sync::LazyLock::new(|| {
        IntCounter::new(
            "memstore_main_visible_oracle_divergence_total",
            "Held ledgers whose main commits, carried from the last ledger, differed from a full walk (checked in debug builds)",
        )
        .unwrap()
    });

/// Bytes of decoded table rows the store's cache holds, the system tables aside: what
/// [`crate::cache_budget`] caps. Set after each cold load of a table.
pub static CACHE_BYTES: std::sync::LazyLock<IntGauge> = std::sync::LazyLock::new(|| {
    IntGauge::new(
        "memstore_cache_bytes",
        "Bytes of decoded table rows the cache holds",
    )
    .unwrap()
});

/// The memory in use now (`memory_in_use`): jemalloc's bytes allocated where the server's allocator says it, else
/// the process's resident memory. Set when scraped.
pub static ALLOCATED_BYTES: std::sync::LazyLock<IntGauge> = std::sync::LazyLock::new(|| {
    IntGauge::new(
        "memstore_allocated_bytes",
        "Bytes the allocator has handed out (jemalloc's allocated; the process's resident memory where it can't say)",
    )
    .unwrap()
});

/// The memory this process may use ([`memory_limit`]; 0 where none is set). Set when scraped.
pub static MEMORY_LIMIT_BYTES: std::sync::LazyLock<IntGauge> = std::sync::LazyLock::new(|| {
    IntGauge::new(
        "memstore_memory_limit_bytes",
        "The memory this process may use: AMPUP_MEMORY_MEMORY_BYTES, else its container's limit (0: none)",
    )
    .unwrap()
});

/// What the memory log sized at its last pass, summed ([`sized_part`]): the bytes it names; the rest of
/// [`ALLOCATED_BYTES`] is what no holder accounts for.
pub static SIZED_BYTES: std::sync::LazyLock<IntGauge> = std::sync::LazyLock::new(|| {
    IntGauge::new(
        "memstore_sized_bytes",
        "Bytes the memory log's last pass sized, summed over every holder it names",
    )
    .unwrap()
});

/// The shared Lance session's caches (index and metadata), as the memory log's last pass measured them.
pub static LANCE_CACHE_BYTES: std::sync::LazyLock<IntGauge> = std::sync::LazyLock::new(|| {
    IntGauge::new(
        "memstore_lance_cache_bytes",
        "Bytes the shared Lance session's index and metadata caches hold (at the memory log's last pass)",
    )
    .unwrap()
});

/// Lookups of the shared index cache, by the kind of entry (`vector`, `fts`, `scalar`, `other`) and whether it was
/// held (`hit`) or loaded (`miss`).
pub static LANCE_CACHE_LOOKUPS: std::sync::LazyLock<prometheus::IntCounterVec> =
    std::sync::LazyLock::new(|| {
        prometheus::IntCounterVec::new(
            Opts::new(
                "memstore_lance_index_cache_lookups_total",
                "Lookups of the shared Lance index cache, by entry kind (vector, vector_state, fts, scalar, other) and result (hit, miss)",
            ),
            &["kind", "result"],
        )
        .unwrap()
    });

/// Entries the shared index cache evicted (to make room for others, or too large to keep), by kind: rising with misses,
/// a working set larger than the cache, read and evicted again and again.
pub static LANCE_CACHE_EVICTIONS: std::sync::LazyLock<prometheus::IntCounterVec> =
    std::sync::LazyLock::new(|| {
        prometheus::IntCounterVec::new(
            Opts::new(
                "memstore_lance_index_cache_evictions_total",
                "Entries the shared Lance index cache evicted, by entry kind (vector, vector_state, fts, scalar, other)",
            ),
            &["kind"],
        )
        .unwrap()
    });

/// The bytes of [`LANCE_CACHE_EVICTIONS`]' entries, as the cache weighed them.
pub static LANCE_CACHE_EVICTED_BYTES: std::sync::LazyLock<prometheus::IntCounterVec> =
    std::sync::LazyLock::new(|| {
        prometheus::IntCounterVec::new(
            Opts::new(
                "memstore_lance_index_cache_evicted_bytes_total",
                "Bytes of the entries the shared Lance index cache evicted, by entry kind",
            ),
            &["kind"],
        )
        .unwrap()
    });

/// 1 while the server sheds optional work for memory ([`crate::running::shed`]), else 0.
pub static MEMORY_PRESSURE: std::sync::LazyLock<IntGauge> = std::sync::LazyLock::new(|| {
    IntGauge::new(
        "memstore_memory_pressure",
        "1 while memory in use is past the high-water mark and optional work is shed, until it is back under the low-water mark",
    )
    .unwrap()
});

/// Optional work not started for memory, by what ([`crate::running::shed`]): a fixed set the server names.
pub static MEMORY_SHED: std::sync::LazyLock<prometheus::IntCounterVec> =
    std::sync::LazyLock::new(|| {
        prometheus::IntCounterVec::new(
            Opts::new(
                "memstore_memory_shed_total",
                "Optional work not started while memory was short, by what",
            ),
            &["what"],
        )
        .unwrap()
    });

impl Metrics {
    /// Register the memory gauges and counters.
    pub fn register_memory(&self) {
        self.register(Box::new(ALLOCATED_BYTES.clone()));
        self.register(Box::new(MEMORY_LIMIT_BYTES.clone()));
        self.register(Box::new(SIZED_BYTES.clone()));
        self.register(Box::new(LANCE_CACHE_BYTES.clone()));
        self.register(Box::new(LANCE_CACHE_LOOKUPS.clone()));
        self.register(Box::new(LANCE_CACHE_EVICTIONS.clone()));
        self.register(Box::new(LANCE_CACHE_EVICTED_BYTES.clone()));
        self.register(Box::new(MEMORY_PRESSURE.clone()));
        self.register(Box::new(MEMORY_SHED.clone()));
        self.register(Box::new(crate::silence::SILENT.clone()));
        self.register(Box::new(crate::loops::SILENT.clone()));
        self.register(Box::new(crate::loops::STUCK.clone()));
        self.register(Box::new(crate::silence::GIVEN_UP.clone()));
        self.register(Box::new(crate::own_rows::GIVEN_UP.clone()));
    }

    /// Set what is read when scraped: the memory in use and the limit.
    pub fn scraped_memory(&self) {
        if let Some(n) = memory_in_use() {
            ALLOCATED_BYTES.set(n as i64);
        }
        MEMORY_LIMIT_BYTES.set(memory_limit().unwrap_or(0) as i64);
    }
}

/// What each holder the memory log sizes held at its last pass, by name ([`sized_part`]).
static SIZED: std::sync::Mutex<std::collections::BTreeMap<&'static str, usize>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Notes that `holder` (a fixed name) holds `bytes`, as the memory log's pass sized it: [`sized_total`] sums them.
pub fn sized_part(holder: &'static str, bytes: usize) {
    SIZED.lock().unwrap().insert(holder, bytes);
}

/// Every holder's bytes as last sized ([`sized_part`]), summed; set as [`SIZED_BYTES`].
pub fn sized_total() -> usize {
    let n = SIZED.lock().unwrap().values().sum();
    SIZED_BYTES.set(n as i64);
    n
}

/// The memory pressure is judged by ([`crate::running::watch_pressure`]): the larger of the allocator's bytes handed
/// out and the process's resident memory. A memory limit kills on resident memory, which runs above what the
/// allocator has handed out by what it keeps free and by what isn't allocated through it.
pub fn memory_for_pressure() -> Option<usize> {
    let allocated = ALLOCATED.get().and_then(|f| f());
    match (allocated, resident_bytes()) {
        (Some(a), Some(r)) => Some(a.max(r)),
        (a, r) => a.or(r),
    }
}

/// The memory in use now: the bytes the allocator has handed out ([`ALLOCATED`], jemalloc's in the server), else the
/// process's resident memory (Linux, macOS); none where neither can be read.
pub fn memory_in_use() -> Option<usize> {
    if let Some(f) = ALLOCATED.get() {
        return f();
    }
    resident_bytes()
}

#[cfg(target_os = "linux")]
fn resident_bytes() -> Option<usize> {
    // statm's second field: resident pages.
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: usize = statm.split_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: sysconf only reads a system setting.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    Some(pages * page.max(4096) as usize)
}

#[cfg(target_os = "macos")]
fn resident_bytes() -> Option<usize> {
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: proc_pidinfo writes at most `size` bytes into the struct it is given.
    let n = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            &mut info as *mut libc::proc_taskinfo as *mut libc::c_void,
            size,
        )
    };
    (n == size).then_some(info.pti_resident_size as usize)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn resident_bytes() -> Option<usize> {
    None
}

/// The memory this process may use, in bytes: `AMPUP_MEMORY_MEMORY_BYTES`, else its container's limit (cgroup v2
/// `memory.max`, v1 `memory.limit_in_bytes`); none where neither sets one.
pub fn memory_limit() -> Option<u64> {
    static LIMIT: std::sync::LazyLock<Option<u64>> = std::sync::LazyLock::new(|| {
        if let Some(n) = crate::settings::MEMORY_BYTES.given() {
            return Some(n);
        }
        [
            "/sys/fs/cgroup/memory.max",
            "/sys/fs/cgroup/memory/memory.limit_in_bytes",
        ]
        .iter()
        .find_map(|p| std::fs::read_to_string(p).ok()?.trim().parse::<u64>().ok())
        // cgroup v1 writes "no limit" as a number near 2^63.
        .filter(|n| *n < 1 << 50)
    });
    *LIMIT
}

/// A memory budget's default: `default`, or `share` of [`memory_limit`] where that is less. The defaults were
/// set for a large host; on an 8 GiB pod the table cache (3 GiB), the index caches (1.25 GiB) and an
/// update's known vectors (1 GiB) together left too little for the server's own working memory and an
/// index update, and it was OOM-killed.
pub fn sized(default: usize, share: f64) -> usize {
    match memory_limit() {
        Some(limit) => default.min((limit as f64 * share) as usize),
        None => default,
    }
}

/// Hand the memory glibc's allocator (or macOS's) holds free back to the system. A no-op elsewhere.
pub fn trim_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only returns the allocator's free memory to the system.
    unsafe {
        libc::malloc_trim(0);
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut libc::c_void, goal: usize) -> usize;
        }
        // SAFETY: with no zone, every malloc zone returns what it holds free; a goal of 0 is all of it.
        unsafe {
            malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
        }
    }
}

/// The process's memory, for the server's memory log: resident and peak resident (Linux), and what glibc's
/// allocator holds against what is in use, so memory freed but kept by the allocator shows apart from
/// memory still live.
pub fn process_memory() -> String {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1))
            .map_or("?".to_string(), str::to_string)
    };
    let mb = |kb: String| kb.parse::<u64>().map_or(kb, |k| (k >> 10).to_string());
    format!(
        "rss {} MB, peak {} MB, threads {}{}",
        mb(field("VmRSS:")),
        mb(field("VmHWM:")),
        field("Threads:"),
        ALLOCATOR_STATS
            .get()
            .map_or_else(malloc_held, |stats| stats())
    )
}

/// What the binary's global allocator holds, for [`process_memory`], when it isn't glibc's malloc (the server
/// sets it for jemalloc). Unset, the log reads glibc's counters.
pub static ALLOCATOR_STATS: std::sync::OnceLock<fn() -> String> = std::sync::OnceLock::new();

/// The bytes the binary's global allocator has handed out now, when it can say (the server sets it for jemalloc):
/// what [`crate::running::watch_jumps`] watches.
pub static ALLOCATED: std::sync::OnceLock<fn() -> Option<usize>> = std::sync::OnceLock::new();

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn malloc_held() -> String {
    // SAFETY: mallinfo2 only reads the allocator's own counters.
    let m = unsafe { libc::mallinfo2() };
    format!(
        ", malloc in use {} MB, free but held {} MB, mmapped {} MB, arenas {} MB",
        m.uordblks >> 20,
        m.fordblks >> 20,
        m.hblkhd >> 20,
        m.arena >> 20
    )
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn malloc_held() -> String {
    String::new()
}
