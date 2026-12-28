//! Every integration test, in one test binary: each file here is a module. A binary per file linked the crate
//! and all of its dependencies (Lance, DataFusion, ONNX Runtime) once per file, so a change to `src/` relinked
//! two dozen binaries of over 300 MB each; one binary links once.
//!
//! A new flow goes in a file here, with a `mod` line below (CI fails a file in `tests/` itself, which would
//! build a binary of its own, and a file here without its `mod` line, which would never run).

// A test's async block holds the server's request handler, whose layout went past the default query depth (128)
// on CI's x86_64 build (access_flow's conflict test), as the crate's own did (src/lib.rs).
#![recursion_limit = "256"]

mod access_flow;
mod advice_files;
mod advice_fit;
mod advice_hold;
mod advice_never_blocks_agents;
mod advice_reads;
mod advice_versions;
mod agent_cells;
mod cache_budget;
mod cells;
mod compile_settings;
mod deployment_agent;
mod dream_jobs;
mod dream_prune;
mod error_leads;
mod facts_generation;
mod governance;
mod hooked_sessions;
mod hooks_never_block;
mod index_known_cap;
mod index_old_versions;
mod isolation;
mod kept_notes;
mod listing;
mod local_serve;
mod mcp_act_as;
mod merge_subjects;
mod note_subjects;
mod offboarding;
mod ontology;
mod org_retract;
mod overview_trends;
mod passage_dedupe;
mod personal_advice;
mod queued_records;
// Cloud storage (S3): the default build; the slim one (`--features slim`) has none.
#[cfg(feature = "cloud")]
mod rest_catalog;
mod retention;
mod security_review;
mod session_end_keeps_everything;
mod train_log;

/// The settings of the shell `cargo test` runs in never reach a test: before any test starts (and in each process
/// [`own_process`] starts, which runs this binary again), every `AMPUP_MEMORY_*` and `MEMSTORE_*` variable is
/// removed, and every provider's key (`*_API_KEY`: OpenAI, OpenRouter, Anthropic and the rest). With a key there the
/// server picks that provider's API over the stand-ins the tests set up (an `OPENAI_API_KEY` turns on OpenAI's
/// decisions model, say), calls it with the caller's key and answers differently from CI. Embeddings stay on the local
/// model and prices on the built-in list (`AMPUP_MEMORY_EMBED=local`, `AMPUP_MEMORY_PRICES=off`, as
/// `.cargo/config.toml` sets them), and the reads a sweep's checks share come 50 ms apart, not seconds
/// (`AMPUP_MEMORY_TEST`), and no nightly maintenance (`AMPUP_MEMORY_MAINTAIN_WINDOW`). Kept: what a test reads as its
/// own fixture (`AMPUP_MEMORY_TEST_*`, `AMPUP_MEMORY_E2E_*`) and where the local embedding model is cached
/// (`AMPUP_MEMORY_MODEL_DIR`). A test that wants a setting sets it itself (after [`own_process`]).
extern "C" fn clean_environment() {
    const KEEP: &str = "AMPUP_MEMORY_MODEL_DIR";
    const KEEP_UNDER: [&str; 2] = ["AMPUP_MEMORY_TEST_", "AMPUP_MEMORY_E2E_"];
    let gone: Vec<std::ffi::OsString> = std::env::vars_os()
        .map(|(k, _)| k)
        .filter(|k| {
            let k = k.to_string_lossy();
            (k.starts_with("AMPUP_MEMORY_")
                || k.starts_with("MEMSTORE_")
                || k.ends_with("_API_KEY"))
                && k != KEEP
                && !KEEP_UNDER.iter().any(|p| k.starts_with(p))
        })
        .collect();
    // SAFETY: this runs before `main`, while the process has a single thread.
    unsafe {
        for k in gone {
            std::env::remove_var(k);
        }
        std::env::set_var("AMPUP_MEMORY_EMBED", "local");
        std::env::set_var("AMPUP_MEMORY_PRICES", "off");
        std::env::set_var("AMPUP_MEMORY_TEST", "reads_apart_ms=50");
        // The nightly window opens by the clock: a test run at night had it take part.
        std::env::set_var("AMPUP_MEMORY_MAINTAIN_WINDOW", "off");
        std::env::set_var("AMPUP_MEMORY_APPEND_TURNS", "1");
    }
}

/// Runs [`clean_environment`] as the binary loads, before the test harness reads its arguments or starts a test.
#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(
    target_vendor = "apple",
    unsafe(link_section = "__DATA,__mod_init_func")
)]
static CLEAN_ENVIRONMENT: extern "C" fn() = clean_environment;

/// Whether the calling test goes on in this process. `cargo test` runs every test of this binary in one
/// process, so a test that sets process-wide settings (environment variables the server reads, such as
/// `AMPUP_MEMORY_INDEX_URI` or `AMPUP_MEMORY_IAP_AUDIENCE`) would hand them to every other test. Such a test calls
/// this first: it runs again in a process of its own (this binary, that test only), and here this returns
/// false once that process passed. In that process, and under nextest (a process per test already), it
/// returns true.
///
/// `test` is the test's path in this binary: `file::name`.
pub fn own_process(test: &str) -> bool {
    const OWN: &str = "AMPUP_MEMORY_TEST_OWN_PROCESS";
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

/// Every episode body under `root` was put two hours ago: what a purge takes for no write's under way.
pub fn put_long_ago(root: &std::path::Path) {
    let then = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 60 * 60);
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        // What a running server deletes meanwhile is passed over.
        for p in std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
        {
            if p.is_dir() {
                stack.push(p);
            } else if dir.ends_with("bodies")
                && let Ok(body) = std::fs::File::options().write(true).open(&p)
            {
                body.set_modified(then).unwrap();
            }
        }
    }
}

/// The bytes of the stored file `path`, as a search for a value left behind reads them ([`readable`]). None if it
/// can't be read.
pub fn stored_bytes(path: &std::path::Path) -> Option<Vec<u8>> {
    let bytes = std::fs::read(path).ok()?;
    Some(readable(bytes, &path.display().to_string()))
}

/// The bytes of a stored object (`name`) as a search for a value left behind reads them: a Parquet data file's rows
/// written out again uncompressed (data files are zstd-compressed, where a value's bytes don't appear as they
/// are), anything else as stored.
pub fn readable(bytes: Vec<u8>, name: &str) -> Vec<u8> {
    if !(bytes.starts_with(b"PAR1") && bytes.ends_with(b"PAR1")) {
        return bytes;
    }
    let reader = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(
        bytes::Bytes::from(bytes),
    )
    .unwrap_or_else(|e| panic!("{name} is not a readable Parquet file: {e}"));
    let mut out = vec![];
    let mut writer = parquet::arrow::ArrowWriter::try_new(&mut out, reader.schema().clone(), None)
        .expect("an uncompressed writer");
    for batch in reader.build().unwrap() {
        writer
            .write(&batch.unwrap_or_else(|e| panic!("{name}: {e}")))
            .unwrap();
    }
    writer.close().unwrap();
    out
}

/// The store `memstore serve --local dir` serves, read in-process: its catalog, and its index (`dir/index`)
/// rather than the default location (`~/.cache/memstore/index`), which every test here without one of its
/// own would share, mid-write, with this one.
pub async fn local_store(dir: &std::path::Path) -> memstore::Store {
    memstore::Store::new(memstore::platform::local_dir(dir).await.unwrap())
        .with_index_base(dir.join("index").display().to_string())
}
