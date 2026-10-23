//! Every integration test, in one test binary: each file here is a module. A binary per file linked the crate
//! and all of its dependencies (Lance, DataFusion, ONNX Runtime) once per file, so a change to `src/` relinked
//! two dozen binaries of over 300 MB each; one binary links once.
//!
//! A new flow goes in a file here, with a `mod` line below (CI fails a file in `tests/` itself, which would
//! build a binary of its own, and a file here without its `mod` line, which would never run).

mod access_flow;
mod admin_cli;
mod advice_compiled;
mod advice_evidence;
mod advice_routing;
mod alerts;
mod audit_log;
mod auth0_cli_login;
mod auth0_orgs;
mod backends;
mod browse_flow;
mod browse_skills;
mod claude_code_plugin;
mod clean_indexes;
mod deployment_agent;
mod directory_keys;
mod doctor;
mod documents;
mod episode_cap;
mod extraction;
mod fake_model;
mod gateway_and_keys;
mod gofe_flow;
mod harness_hooks;
mod iap_flow;
mod ingest_keys;
mod installations;
mod isolation;
mod key_sources;
mod latency;
mod learned_skills;
mod load;
mod local_serve;
mod memstore_setup;
mod model_cache;
mod offboarding;
mod operations;
mod org_retract;
mod org_team_flow;
mod org_wide_reads;
mod passages;
mod recorder_keys;
mod rest_catalog;
mod retention;
mod schema_extraction;
mod security_review;
mod session_facts;
mod session_lifecycle;
mod signed_in_clients;
mod starter_memory;
mod supersession;
mod support_session;
mod table_refresh;
mod team_pilot;
mod typed_episodes;
mod typed_query;
mod workspaces;

/// Whether the calling test goes on in this process. `cargo test` runs every test of this binary in one
/// process, so a test that sets process-wide settings (environment variables the server reads, such as
/// `MEMSTORE_INDEX_URI` or `MEMSTORE_IAP_AUDIENCE`) would hand them to every other test. Such a test calls
/// this first: it runs again in a process of its own (this binary, that test only), and here this returns
/// false once that process passed. In that process, and under nextest (a process per test already), it
/// returns true.
///
/// `test` is the test's path in this binary: `file::name`.
pub fn own_process(test: &str) -> bool {
    const OWN: &str = "MEMSTORE_TEST_OWN_PROCESS";
    if std::env::var(OWN).as_deref() == Ok(test)
        || std::env::var("NEXTEST_EXECUTION_MODE").as_deref() == Ok("process-per-test")
    {
        return true;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            test,
            "--exact",
            "--include-ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(OWN, test)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    // Captured like this test's own output: shown if it fails, or with --nocapture.
    print!("{stdout}");
    eprint!("{}", String::from_utf8_lossy(&out.stderr));
    // "1 passed" too: a misspelled path runs no test at all, and that process passes.
    assert!(
        out.status.success() && stdout.contains("test result: ok. 1 passed"),
        "{test}, in a process of its own, did not pass"
    );
    false
}

/// The store `memstore serve --local dir` serves, read in-process: its catalog, and its index (`dir/index`)
/// rather than the default location (`~/.cache/memstore/index`), which every test here without one of its
/// own would share, mid-write, with this one.
pub async fn local_store(dir: &std::path::Path) -> memstore::Store {
    memstore::Store::new(memstore::platform::local_dir(dir).await.unwrap())
        .with_index_base(dir.join("index").display().to_string())
}
