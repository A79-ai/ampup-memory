//! Adaptive memory store engine: facts live in Iceberg tables in the customer's catalog,
//! and one ledger table is the commit point (spec v1.1, "Storage and commit model").
//! A row is visible only once the ledger row for its commit has landed, and a fact is
//! visible to a principal only if they can see every episode it was derived from.

// The store, its storage and its read paths are memstore-core (crates/memstore-core); this crate is what runs on
// them: the server, the agent loop, extraction and the CLI's commands. Every core item is here at the same path.
pub use memstore_core::*;

pub mod advice;
pub mod advice_loop;
pub mod agent;
pub mod aggregate;
pub mod alerts;
pub mod brief;
pub mod browse;
pub mod compile;
pub mod cosign;
pub mod deployment;
pub mod extract;
pub mod feedback;
pub mod goal_stats;
pub mod harness;
pub mod hook;
pub mod hook_install;
pub mod people;
pub mod provision;
pub mod qa_log;
pub mod runs;
pub mod server;
pub mod sessions;
pub mod telemetry;
