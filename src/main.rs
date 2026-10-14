use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use memstore::{Episode, Fact, Principal, Scope, Store, corpus, platform, smoke};

/// Adaptive Memory Store: facts in the customer's Iceberg catalog, read and written through a
/// ledger.
///
/// The catalog comes from MEMSTORE_PLATFORM (local | rest | gcp | snowflake | databricks; see the
/// README). A scope is `org`, `team:<id>` or `user:<id>`. A reader is `user` or `user:group,...`.
#[derive(Parser)]
#[command(name = "memstore", version, propagate_version = true)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum TeamCmd {
    /// Parse the csv and print each person's closure (what `group:` entries they can read)
    Check { csv: PathBuf },
    /// Issue one API key per person into the keys file (`MEMSTORE_API_KEYS`), printing each once
    Keys {
        csv: PathBuf,
        /// JSON rows; created if missing
        keys_file: PathBuf,
        /// Only these people (comma-separated emails); otherwise everyone without a key
        #[arg(long)]
        only: Option<String>,
        /// Re-issue for everyone (old keys stop working)
        #[arg(long)]
        rotate: bool,
    },
    /// Replace a running server's team: POST the csv to its `/team` with an admin key
    Load {
        csv: PathBuf,
        /// The server, e.g. http://127.0.0.1:8080
        url: String,
        /// An admin API key (or MEMSTORE_ADMIN_KEY)
        #[arg(long, env = "MEMSTORE_ADMIN_KEY")]
        key: String,
    },
}

#[derive(Subcommand)]
enum Cmd {
    /// Write and read back a small fixture, checking visibility, as-of reads and branches
    Smoke { scope: String },
    /// Record one fact as its own episode
    Put {
        scope: String,
        /// Who may read it: `*`, `user:<id>`, `group:<id>`, comma-separated
        acl: String,
        entity: String,
        predicate: String,
        value: String,
    },
    /// Record one episode (no facts)
    Ingest {
        scope: String,
        source: String,
        acl: String,
        body: String,
    },
    /// End a fact at a time; the reason is the closure's evidence, its own episode readable by `acl`
    /// (readers who can't see it still see the fact as it was)
    Close {
        scope: String,
        fact_id: String,
        /// When the fact stopped being true (RFC 3339 or YYYY-MM-DD)
        when: String,
        acl: String,
        #[arg(required = true, num_args = 1..)]
        reason: Vec<String>,
    },
    /// Every fact a reader can see, tab-separated: entity, predicate, value, fact id
    Get {
        scope: String,
        user: String,
        /// The reader's groups (each may be a comma-separated list)
        groups: Vec<String>,
    },
    /// Read latency, then how soon a write is visible to another warm reader
    Bench {
        scope: String,
        #[arg(default_value_t = 10)]
        reads: usize,
        #[arg(default_value_t = 0)]
        gap_ms: u64,
    },
    /// Generate a synthetic corpus with gold questions (`-` only counts and hashes)
    Gen {
        seed: u64,
        episodes: usize,
        dir: String,
    },
    /// Every fact and gold answer in a corpus cites an existing episode
    VerifyCorpus { dir: PathBuf },
    /// Load a corpus directory (episodes.jsonl, facts.jsonl)
    Load {
        dir: PathBuf,
        #[arg(default_value_t = 5000)]
        episodes_per_commit: usize,
        /// Load only this scope, or `questions` for the scopes the gold questions use
        only: Option<String>,
    },
    /// Answer a corpus's gold questions through the fact-key API
    Eval {
        dir: PathBuf,
        /// Only this scope, `questions`, or `all`
        scope: Option<String>,
        /// Answer everything once untimed first, so latency is measured warm
        #[arg(long)]
        warm: bool,
    },
    /// Bring a scope's fact and passage indexes up to date
    Index { scope: String },
    /// Schemas: list the built-in ones, read or set a scope's
    #[command(subcommand)]
    Schema(SchemaCmd),
    /// Run a typed query (JSON, or @file)
    Query {
        scope: String,
        user: String,
        query: String,
    },
    /// Text search over facts
    Search {
        scope: String,
        user: String,
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
    },
    /// Many searches in one warm process (benchmarks): JSON lines in, JSON lines out
    SearchBatch { input: PathBuf, output: PathBuf },
    /// Read service: POST /query, /search, /episode and /mcp
    Serve {
        scope: String,
        #[arg(default_value_t = 8080)]
        port: u16,
        /// Groups every caller reads as when the service does not identify callers
        groups: Option<String>,
    },
    /// Expire all but the last `keep` Iceberg snapshots of a scope's tables
    Maintain {
        scope: String,
        #[arg(default_value_t = 10)]
        keep: usize,
    },
    /// Fill missing fact quotes from their source episodes
    BackfillQuotes {
        scope: String,
        /// Recompute quotes that are already there
        #[arg(long, env = "MEMSTORE_BACKFILL_REDO")]
        redo: bool,
    },
    /// A team pilot from a csv (`email,name,manager,role,team`): check it, issue keys, load it
    Team {
        #[command(subcommand)]
        cmd: TeamCmd,
    },
    /// Load the embedding model and embed some text (checks an image's baked-in model)
    Embed {
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
    },
    /// Datasets in GCS (MEMSTORE_DATASETS): list, fetch on demand, publish
    #[command(subcommand)]
    Dataset(DatasetCmd),
    /// Engine checks (spec M7)
    #[command(subcommand)]
    Check(CheckCmd),
}

#[derive(Subcommand)]
enum SchemaCmd {
    /// The built-in schemas
    List,
    /// A scope's schema on a branch
    Get {
        scope: String,
        #[arg(long, default_value = memstore::MAIN)]
        branch: String,
    },
    /// Commit a scope's schema (a built-in name or a JSON file)
    Set {
        scope: String,
        schema: String,
        #[arg(long, default_value = memstore::MAIN)]
        branch: String,
        /// Allow a breaking change on main (the version must also be higher)
        #[arg(long)]
        breaking: bool,
    },
}

#[derive(Subcommand)]
enum DatasetCmd {
    /// Every dataset and its latest version
    List,
    /// Fetch `name` or `name@version`; files already present with the right hash are kept
    Get {
        spec: String,
        /// Where to put it (default claude_corpora/<name>)
        dir: Option<PathBuf>,
    },
    /// Upload a directory as a new version and make it the latest
    Put {
        name: String,
        dir: PathBuf,
        /// Default: the current UTC time, YYYYMMDD-HHMM
        #[arg(long)]
        version: Option<String>,
        #[arg(long, default_value = "")]
        description: String,
    },
}

#[derive(Subcommand)]
enum CheckCmd {
    /// Many writers commit at once: no lost or double commits, one ledger chain
    Concurrent {
        scope: String,
        writers: usize,
        commits: usize,
        /// Writers share one catalog client
        #[arg(long)]
        shared: bool,
    },
    /// A pinned session's reads don't change while writers commit
    Pinning { scope: String, writes: usize },
    /// Seeded crashes before the ledger append leave nothing visible
    Crash {
        scope: String,
        crashes: usize,
        seed: u64,
    },
    /// Random branch and merge sequences match an in-memory model
    Model {
        sequences: usize,
        ops: usize,
        seed: u64,
    },
    /// Writers with skewed clocks keep recorded time increasing along the ledger
    Skew {
        scope: String,
        writers: usize,
        commits: usize,
        skew_secs: u64,
    },
    /// A write becomes visible to another warm reader within NFR-3's 5 minutes
    Freshness { scope: String, samples: usize },
    /// Commits per second and facts per second
    Throughput {
        scope: String,
        writers: usize,
        commits: usize,
        facts: usize,
        #[arg(long)]
        shared: bool,
    },
    /// An index updated batch by batch equals a full rebuild
    IndexEquivalence {
        scope: String,
        batches: usize,
        per_batch: usize,
        seed: u64,
    },
    /// Sampled facts are visible exactly to the principals that may see their sources
    SourceAcl {
        dir: PathBuf,
        sample: usize,
        seed: u64,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    // Debug builds poll deep futures (nested query sub-queries over Lance scans) with large
    // frames; tokio's default 2 MiB worker stacks are too small for them.
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(8 << 20)
        .build()?
        .block_on(Box::pin(run(cli.command)))
}

/// `user` or `user:group1,group2`.
fn principal(user: &str) -> Principal {
    let (user, groups) = user.split_once(':').unwrap_or((user, ""));
    let groups: Vec<&str> = groups.split(',').filter(|g| !g.is_empty()).collect();
    Principal::new(user, &groups)
}

async fn run(cmd: Cmd) -> Result<()> {
    // Commands that need no catalog.
    match &cmd {
        Cmd::Team { .. } => {
            let Cmd::Team { cmd } = cmd else {
                unreachable!()
            };
            return team_cmd(cmd).await;
        }
        Cmd::VerifyCorpus { dir } => {
            println!("{}", corpus::verify(dir)?);
            return Ok(());
        }
        Cmd::Gen {
            seed,
            episodes,
            dir,
        } => {
            let dir = (dir != "-").then(|| std::path::Path::new(dir));
            let m = corpus::write(*seed, *episodes, dir)?;
            println!("{}", serde_json::to_string_pretty(&m)?);
            return Ok(());
        }
        // Fetches the model into MEMSTORE_MODEL_DIR when building an image.
        Cmd::Embed { text } => {
            let v = memstore::search::embed_text(&text.join(" ")).await?;
            println!(
                "{}: {} dims, first {:?}",
                memstore::embed::provider().describe(),
                v.len(),
                &v[..3.min(v.len())]
            );
            return Ok(());
        }
        Cmd::Schema(SchemaCmd::List) => {
            for name in memstore::schema::BUILTIN {
                println!("{}\n", memstore::schema::Schema::load(name)?.summary());
            }
            return Ok(());
        }
        Cmd::Dataset(d) => return dataset(d).await,
        _ => {}
    }
    let catalog = platform::catalog_from_env().await?;
    let store = Store::new(catalog.clone());
    match cmd {
        Cmd::Smoke { scope } => println!("{}", smoke(&store, &Scope::parse(&scope)?).await?),
        Cmd::Put {
            scope,
            acl,
            entity,
            predicate,
            value,
        } => {
            // A claim is recorded as its own episode, so the fact has an access set (D-6, D-8).
            let scope = Scope::parse(&scope)?;
            store.ensure_scope(&scope).await?;
            let acl: Vec<&str> = acl.split(',').collect();
            let claim = format!("cli claim: {entity} {predicate} {value}");
            let ep = Episode::new("cli", claim.as_bytes(), &acl);
            let fact = Fact::new(&entity, &predicate, &value).from_episodes(&[&ep]);
            let id = store.commit(&scope, "cli", &[ep], &[fact]).await?;
            println!("committed {id}");
        }
        Cmd::Ingest {
            scope,
            source,
            acl,
            body,
        } => {
            let scope = Scope::parse(&scope)?;
            store.ensure_scope(&scope).await?;
            let acl: Vec<&str> = acl.split(',').collect();
            let ep = Episode::new(&source, body.as_bytes(), &acl);
            store
                .commit(&scope, "cli", std::slice::from_ref(&ep), &[])
                .await?;
            println!("episode {}", ep.episode_id);
        }
        Cmd::Close {
            scope,
            fact_id,
            when,
            acl,
            reason,
        } => {
            let scope = Scope::parse(&scope)?;
            let end = memstore::schema::parse_instant(&when)?;
            let acl: Vec<&str> = acl.split(',').collect();
            let body = format!("cli closure of {fact_id} at {when}: {}", reason.join(" "));
            let ep = Episode::new("cli", body.as_bytes(), &acl);
            let id = store
                .close_facts(
                    &scope,
                    memstore::MAIN,
                    "cli",
                    &[(fact_id.as_str(), end, &ep)],
                )
                .await?;
            println!("committed {id} (episode {})", ep.episode_id);
        }
        Cmd::Get {
            scope,
            user,
            groups,
        } => {
            let groups: Vec<&str> = groups.iter().flat_map(|g| g.split(',')).collect();
            let who = Principal::new(&user, &groups);
            for f in store.read(&Scope::parse(&scope)?, &who, None).await? {
                println!("{}\t{}\t{}\t{}", f.entity, f.predicate, f.value, f.fact_id);
            }
        }
        Cmd::Bench {
            scope,
            reads,
            gap_ms,
        } => bench(&store, &Scope::parse(&scope)?, reads, gap_ms).await?,
        Cmd::Maintain { scope, keep } => {
            for (table, before, after) in store.maintain(&Scope::parse(&scope)?, keep).await? {
                println!("{table}: {before} -> {after} snapshots");
            }
        }
        Cmd::Schema(SchemaCmd::Get { scope, branch }) => {
            match store.schema(&Scope::parse(&scope)?, &branch).await? {
                Some(s) => println!("{}", serde_json::to_string_pretty(&*s)?),
                None => println!("{scope} has no schema (untyped)"),
            }
        }
        Cmd::Schema(SchemaCmd::Set {
            scope,
            schema,
            branch,
            breaking,
        }) => {
            let s = memstore::schema::Schema::load(&schema)?;
            let id = store
                .set_schema(&Scope::parse(&scope)?, &branch, "cli", &s, breaking)
                .await?;
            println!(
                "{scope} on {branch} now uses schema {} v{} (commit {id})",
                s.name, s.version
            );
        }
        Cmd::Query { scope, user, query } => {
            let text = match query.strip_prefix('@') {
                Some(path) => std::fs::read_to_string(path)?,
                None => query,
            };
            let ir: serde_json::Value = serde_json::from_str(&text)?;
            let session = store.pin(&Scope::parse(&scope)?, memstore::MAIN).await?;
            let t = std::time::Instant::now();
            let answer =
                memstore::query::run_json(&store, &session, &principal(&user), &ir).await?;
            println!("{}", serde_json::to_string_pretty(&answer)?);
            eprintln!("{} ms", t.elapsed().as_millis());
        }
        Cmd::Index { scope } => {
            let scope = Scope::parse(&scope)?;
            let t = std::time::Instant::now();
            let (rows, files) = memstore::search::update(&store, &scope).await?;
            println!(
                "indexed {rows} rows from {files} new data files in {:.1}s",
                t.elapsed().as_secs_f64()
            );
            let t = std::time::Instant::now();
            let (passages, files) = memstore::passages::update(&store, &scope).await?;
            println!(
                "indexed {passages} passages from {files} new episodes files in {:.1}s",
                t.elapsed().as_secs_f64()
            );
        }
        Cmd::Serve {
            scope,
            port,
            groups,
        } => {
            let groups = groups.map_or(vec![], |g| memstore::split_list(&g));
            memstore::serve::serve(port, Scope::parse(&scope)?, groups).await?;
        }
        Cmd::Team { .. } => unreachable!("handled above"),
        Cmd::SearchBatch { input, output } => search_batch(&store, &input, &output).await?,
        Cmd::Search { scope, user, text } => {
            let t = std::time::Instant::now();
            let hits = memstore::search::search(
                &store,
                &Scope::parse(&scope)?,
                memstore::MAIN,
                &principal(&user),
                &text.join(" "),
                10,
                Some(i64::MAX),
            )
            .await?;
            for h in &hits {
                println!(
                    "{:>2} {:>7.3} {:>6.4} {}{} {} {}",
                    h.terms_matched,
                    h.bm25,
                    h.score,
                    if h.from_tail { "(tail) " } else { "" },
                    h.fact.entity,
                    h.fact.predicate,
                    h.fact.value
                );
            }
            println!("{} hits in {} ms", hits.len(), t.elapsed().as_millis());
        }
        Cmd::BackfillQuotes { scope, redo } => {
            println!(
                "{}",
                store
                    .backfill_quotes(&Scope::parse(&scope)?, "backfill", redo)
                    .await?
            );
        }
        Cmd::Load {
            dir,
            episodes_per_commit,
            only,
        } => {
            println!(
                "{}",
                corpus::load(&store, &dir, episodes_per_commit, only.as_deref()).await?
            );
        }
        Cmd::Eval { dir, scope, warm } => {
            let scope = scope.as_deref().filter(|s| *s != "all");
            if warm {
                corpus::eval(&store, &dir, scope).await?;
            }
            let r = corpus::eval(&store, &dir, scope).await?;
            println!("{}", serde_json::to_string_pretty(&r)?);
            let wrong: usize = r.by_category.values().map(|(ok, n)| n - ok).sum();
            anyhow::ensure!(wrong == 0, "{wrong} gold questions answered wrong");
        }
        Cmd::Check(c) => println!("{}", check(c, catalog, &store).await?),
        Cmd::VerifyCorpus { .. }
        | Cmd::Gen { .. }
        | Cmd::Embed { .. }
        | Cmd::Dataset(_)
        | Cmd::Schema(SchemaCmd::List) => {
            unreachable!("handled before the catalog")
        }
    }
    Ok(())
}

async fn dataset(d: &DatasetCmd) -> Result<()> {
    match d {
        DatasetCmd::List => {
            for (name, latest) in memstore::dataset::list().await? {
                println!("{name}\t{latest}");
            }
        }
        DatasetCmd::Get { spec, dir } => {
            let name = spec.split('@').next().unwrap_or(spec);
            let dir = dir
                .clone()
                .unwrap_or_else(|| PathBuf::from(format!("claude_corpora/{name}")));
            let (fetched, kept) = memstore::dataset::get(spec, &dir).await?;
            println!(
                "{spec} -> {}: {fetched} fetched, {kept} already there",
                dir.display()
            );
        }
        DatasetCmd::Put {
            name,
            dir,
            version,
            description,
        } => {
            let version = version
                .clone()
                .unwrap_or_else(|| chrono::Utc::now().format("%Y%m%d-%H%M").to_string());
            let n = memstore::dataset::put(name, dir, &version, description).await?;
            println!("{name}@{version}: {n} files");
        }
    }
    Ok(())
}

async fn check(
    c: CheckCmd,
    catalog: std::sync::Arc<dyn iceberg::Catalog>,
    store: &Store,
) -> Result<String> {
    use memstore::checks;
    Ok(match c {
        CheckCmd::Concurrent {
            scope,
            writers,
            commits,
            shared,
        } => {
            checks::concurrent_commits(catalog, &Scope::parse(&scope)?, writers, commits, shared)
                .await?
        }
        CheckCmd::Pinning { scope, writes } => {
            checks::snapshot_pinning(store, &Scope::parse(&scope)?, writes).await?
        }
        CheckCmd::Crash {
            scope,
            crashes,
            seed,
        } => checks::crash_atomicity(store, &Scope::parse(&scope)?, crashes, seed).await?,
        CheckCmd::Model {
            sequences,
            ops,
            seed,
        } => checks::branch_model(store, sequences, ops, seed).await?,
        CheckCmd::Skew {
            scope,
            writers,
            commits,
            skew_secs,
        } => {
            let skew = std::time::Duration::from_secs(skew_secs);
            checks::clock_skew(catalog, &Scope::parse(&scope)?, writers, commits, skew).await?
        }
        CheckCmd::Freshness { scope, samples } => {
            let (p50, p95) = checks::freshness(catalog, &Scope::parse(&scope)?, samples).await?;
            anyhow::ensure!(
                p95 < 300_000.0,
                "freshness p95 {p95:.0} ms over NFR-3 (5 min)"
            );
            format!(
                "ok: write visible to another warm reader p50 {p50:.0} ms, p95 {p95:.0} ms (NFR-3: 5 min)"
            )
        }
        CheckCmd::Throughput {
            scope,
            writers,
            commits,
            facts,
            shared,
        } => {
            checks::throughput(
                catalog,
                &Scope::parse(&scope)?,
                writers,
                commits,
                facts,
                shared,
            )
            .await?
        }
        CheckCmd::IndexEquivalence {
            scope,
            batches,
            per_batch,
            seed,
        } => {
            checks::index_equivalence(catalog, &Scope::parse(&scope)?, batches, per_batch, seed)
                .await?
        }
        CheckCmd::SourceAcl { dir, sample, seed } => {
            let only = corpus::scope_filter(&dir, Some("questions"))?.unwrap_or_default();
            checks::source_acl(store, &dir, &only, sample, seed).await?
        }
    })
}

async fn bench(store: &Store, scope: &Scope, n: usize, gap: u64) -> Result<()> {
    let who = Principal::new("bench", &[]);
    let mut ms = vec![];
    let mut facts = 0;
    for _ in 0..n {
        let t = std::time::Instant::now();
        facts = store.read(scope, &who, None).await?.len();
        ms.push(t.elapsed().as_millis());
        tokio::time::sleep(std::time::Duration::from_millis(gap)).await;
    }
    let first = ms[0];
    ms.sort();
    println!(
        "{n} reads of {} ({facts} visible facts): first {first} ms, p50 {} ms, p95 {} ms",
        scope.namespace(),
        ms[ms.len() / 2],
        ms[(ms.len() * 95).div_ceil(100) - 1]
    );
    // Freshness: a second store writes; this (warm) store polls until it sees it.
    let writer = Store::new(platform::catalog_from_env().await?);
    let mut wrote = vec![];
    let mut fact = None;
    for _ in 0..3 {
        let ep = Episode::new(
            "bench",
            format!("bench probe {:?}", std::time::SystemTime::now()).as_bytes(),
            &["*"],
        );
        let f = Fact::new("bench", "probe", "x").from_episodes(&[&ep]);
        let t = std::time::Instant::now();
        writer
            .commit(scope, "bench", &[ep], std::slice::from_ref(&f))
            .await?;
        wrote.push(t.elapsed().as_millis());
        fact = Some(f);
    }
    let fact = fact.unwrap();
    let t = std::time::Instant::now();
    while !store
        .read(scope, &who, None)
        .await?
        .iter()
        .any(|f| f.fact_id == fact.fact_id)
    {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    println!(
        "3 commits took {wrote:?} ms (first is cold); last visible to another warm reader {} ms after commit",
        t.elapsed().as_millis()
    );
    Ok(())
}

/// One warm process for many searches (benchmarks): each input line is
/// {"id", "scope", "query", "k", "snippet_chars"?, "snippet_episodes"?}; each output line has the
/// hits, the best-matching passage of the top distinct source episodes, and the time.
async fn search_batch(
    store: &Store,
    input: &std::path::Path,
    output: &std::path::Path,
) -> Result<()> {
    use std::io::{BufRead, Write};
    let who = Principal::new("eval", &["acme"]);
    let mut out = std::io::BufWriter::new(std::fs::File::create(output)?);
    for line in std::io::BufReader::new(std::fs::File::open(input)?).lines() {
        let r: serde_json::Value = serde_json::from_str(&line?)?;
        let (scope, query) = (
            Scope::parse(r["scope"].as_str().unwrap_or_default())?,
            r["query"].as_str().unwrap_or_default(),
        );
        let t = std::time::Instant::now();
        let hits = memstore::search::search(
            store,
            &scope,
            memstore::MAIN,
            &who,
            query,
            r["k"].as_u64().unwrap_or(10) as usize,
            Some(i64::MAX),
        )
        .await?;
        let search_ms = t.elapsed().as_secs_f64() * 1e3;
        let (chars, eps) = (
            r["snippet_chars"].as_u64().unwrap_or(0) as usize,
            r["snippet_episodes"].as_u64().unwrap_or(3) as usize,
        );
        let mut snippets = serde_json::Map::new();
        if chars > 0 {
            for h in &hits {
                let Some(src) = h.fact.source_episodes.first() else {
                    continue;
                };
                if snippets.len() >= eps || snippets.contains_key(src) {
                    continue;
                }
                if let Some(b) = store.episode_body(&scope, &who, src).await? {
                    let text =
                        memstore::serve::best_window(&String::from_utf8_lossy(&b), query, chars);
                    snippets.insert(src.clone(), serde_json::json!(text));
                }
            }
        }
        let hits: Vec<_> = hits
            .iter()
            .map(|h| {
                serde_json::json!({"value": h.fact.value, "entity": h.fact.entity,
                    "valid_from": h.fact.valid_from, "source": h.fact.source_episodes.first()})
            })
            .collect();
        writeln!(
            out,
            "{}",
            serde_json::json!({"id": r["id"], "hits": hits, "snippets": snippets,
                "search_ms": search_ms, "total_ms": t.elapsed().as_secs_f64() * 1e3})
        )?;
    }
    Ok(())
}

async fn team_cmd(cmd: TeamCmd) -> Result<()> {
    use memstore::team::{Team, issue_keys};
    let read = |p: &PathBuf| {
        std::fs::read_to_string(p).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))
    };
    match cmd {
        TeamCmd::Check { csv } => {
            let team = Team::parse(&read(&csv)?)?;
            for (email, closure) in team.closures() {
                let p = team.get(&email).unwrap();
                println!(
                    "{email} ({}; manager {}): {}",
                    p.name,
                    p.manager.as_deref().unwrap_or("-"),
                    closure.join(" ")
                );
            }
            println!("{} people, ok", team.people().len());
        }
        TeamCmd::Keys {
            csv,
            keys_file,
            only,
            rotate,
        } => {
            let team = Team::parse(&read(&csv)?)?;
            let existing: Vec<serde_json::Value> = match std::fs::read_to_string(&keys_file) {
                Ok(t) => serde_json::from_str(&t)
                    .map_err(|e| anyhow::anyhow!("{}: {e}", keys_file.display()))?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
                Err(e) => anyhow::bail!("{}: {e}", keys_file.display()),
            };
            let only = only.map_or(vec![], |o| memstore::split_list(&o));
            let (issued, rows) = issue_keys(&team, &existing, &only, rotate)?;
            let tmp = keys_file.with_extension("tmp");
            std::fs::write(&tmp, serde_json::to_string_pretty(&rows)?)?;
            std::fs::rename(&tmp, &keys_file)?;
            for (email, key) in &issued {
                println!("{email} {key}");
            }
            eprintln!(
                "{} keys issued, {} rows in {} (restart the server to pick them up)",
                issued.len(),
                rows.len(),
                keys_file.display()
            );
        }
        TeamCmd::Load { csv, url, key } => {
            let text = read(&csv)?;
            Team::parse(&text)?; // say what's wrong here, not through the server
            let res = reqwest::Client::new()
                .post(format!("{}/team", url.trim_end_matches('/')))
                .bearer_auth(key)
                .body(text)
                .send()
                .await?;
            let status = res.status();
            let body = res.text().await.unwrap_or_default();
            anyhow::ensure!(status.is_success(), "{url}/team: {status} {body}");
            println!("{body}");
        }
    }
    Ok(())
}
