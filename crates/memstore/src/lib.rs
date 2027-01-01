//! Adaptive memory store engine: facts live in Iceberg tables in the customer's catalog,
//! and one ledger table is the commit point (spec v1.1, "Storage and commit model").
//! A row is visible only once the ledger row for its commit has landed, and a fact is
//! visible to a principal only if they can see every episode it was derived from.

// The request handler's future holds DataFusion plans, and proving it Send/Sync went past the default limit
// (128) on CI once two changes each grew it a little (E0275 on the hyper service in server/mod.rs).
#![recursion_limit = "256"]

// The store, its storage and its read paths are memstore-core (crates/memstore-core); this crate is what runs on
// them: the server, the agent loop, extraction and the CLI's commands. Every core item is here at the same path.
pub use memstore_core::*;

// The `dylib` feature links every dependency from crates/memstore-deps, a dynamic library (dev builds only).
#[cfg(feature = "dylib")]
extern crate memstore_deps;
#[cfg(all(feature = "dylib", not(debug_assertions)))]
compile_error!(
    "the dylib feature is for dev builds: a release binary built with it needs target/'s dylib to run"
);

/// A log line, naming the org it is about when one is known (`log_org`): `org=<org> ` first. Defined before
/// the modules, so it is every module's `eprintln!`.
macro_rules! eprintln {
    () => { ::std::eprintln!() };
    ($($t:tt)+) => {{
        let line = $crate::log_user::scrub(&::std::format!($($t)+)).into_owned();
        match $crate::log_org::current() {
            Some(org) => ::std::eprintln!("org={org} {line}"),
            None => ::std::eprintln!("{line}"),
        }
    }};
}

pub mod absence;
pub mod activity;
pub mod advice;
pub mod advice_curate;
pub mod advice_files;
pub(crate) mod advice_generic;
pub mod advice_lookups;
pub mod advice_loop;
pub mod advice_merge;
pub mod advice_recur;
pub mod advice_requests;
pub mod advice_route;
mod advice_timing;
pub mod advice_traces;
pub mod agent;
pub mod aggregate;
pub mod alerts;
pub mod answer;
pub mod arrivals;
pub mod audit_sink;
pub mod auto_review;
#[cfg(feature = "cloud")]
pub mod aws;
pub mod browse;
#[cfg(feature = "control-plane")]
#[rustfmt::skip] // its files aren't in the public repository, where rustfmt would look for them and fail
pub mod cloud;
#[cfg(not(feature = "cloud"))]
pub mod cloud_build;
pub mod compile;
pub mod context;
pub mod context_review;
pub mod cosign;
pub mod decide;
pub mod deployment;
pub mod digest;
pub mod doc_text;
pub mod dream;
pub mod dream_jobs;
pub mod dream_notes;
pub mod dream_rules;
pub mod echo;
pub mod entity_page;
pub mod error_leads;
pub mod extract;
pub mod facts_share;
pub mod feedback;
pub mod harness;
pub mod held_cli;
pub mod held_titles;
pub mod import;
pub mod landing;
pub mod learned_from;
pub mod lessons;
pub mod listing;
pub use memstore_client::hook;
pub use memstore_client::hook_install;
pub mod keep;
pub mod kept_answers;
pub mod mail;
pub mod names;
pub mod note_facts;
pub mod notes_dream;
#[cfg(feature = "control-plane")]
#[rustfmt::skip] // its files aren't in the public repository, where rustfmt would look for them and fail
pub mod onboard;
pub mod about;
pub mod agent_sessions;
pub mod connector_answers;
pub mod contributors;
pub mod fact_reuse;
pub mod local_usage;
pub mod otel;
pub mod otel_logs;
pub mod otlp;
pub mod people;
pub mod pii;
pub mod preflight;
pub mod pricing;
pub mod profile;
pub mod provision;
pub mod prune;
pub mod public_capabilities;
pub mod qa_log;
pub mod repeat_rules;
pub mod report;
pub mod retract_cli;
pub mod runs;
pub mod same_work;
pub mod savings;
pub mod schema_change;
pub mod schema_growth;
pub mod served_checks;
pub mod server;
pub mod service;
pub mod session_prs;
pub mod session_topics;
pub mod session_usage;
pub mod sessions;
pub mod skill_dream;
pub mod skill_review;
pub mod sources;
pub mod support_bundle;
pub mod task_turns;
pub mod team_usage;
pub mod telemetry;
pub mod trace_alerts;
pub mod trace_feedback;
pub mod trace_metrics;
pub mod trace_monitors;
pub mod trace_prompts;
pub mod trace_queues;
pub mod trace_replay;
pub mod trace_scores;
pub mod trace_sets;
mod traced_usage;
pub mod train_data;
pub mod transcribe;
pub mod transcripts;
pub mod turns;
pub mod turns_append;
