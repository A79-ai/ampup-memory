use anyhow::{Result, bail};
use memstore::{Episode, Fact, Principal, Scope, Store, corpus, platform, smoke};

const USAGE: &str = "usage: memstore smoke <scope>
       memstore put <scope> <acl,...> <entity> <predicate> <value>
       memstore ingest <scope> <source> <acl,...> <body>   (acl entries: *, user:<id>, group:<id>)
       memstore get <scope> <user> [group,...]
       memstore bench <scope> [reads] [gap_ms]   (read latency, then write-to-visible freshness)
       memstore gen <seed> <episodes> <dir|->   (corpus + gold questions; `-` only counts and hashes)
       memstore load <dir> [episodes-per-commit] [only-scope|questions]
       memstore eval <dir> [only-scope|questions|all] [warm]
       memstore index <scope>   (bring the scope's Lance fact and passage indexes up to date)
       memstore schema list   (built-in schemas: sales, engineering, corpus)
       memstore schema get <scope> [branch]
       memstore schema set <scope> <built-in name|file.json> [branch] [breaking]   (commit the scope's schema; on main a breaking change needs a higher version and `breaking`)
       memstore query <scope> <user[:group,...]> <json|@file>   (typed query; see src/query.rs)
       memstore search <scope> <user[:group,...]> <query...>
       memstore search-batch <in.jsonl> <out.jsonl>   (many searches in one warm process, for benchmarks)
       memstore serve <scope> [port] [group,...]   (read service: POST /query, /search, /episode, /mcp; Snowflake or BigQuery row protocol)
       memstore maintain <scope> [keep]   (expire all but the last `keep` Iceberg snapshots)
       memstore check <name> ...   (M7 checks: concurrent, pinning, crash, model, skew, freshness, index-equivalence, source-acl, throughput)
       memstore verify-corpus <dir>   (every fact and gold answer cites an existing episode)
       memstore dataset list | get <name>[@version] [dir] | put <name> <dir> [version] [description]
                (datasets in GCS under MEMSTORE_DATASETS; get fetches what is missing and checks hashes)
scope = org | team:<id> | user:<id>; platform from MEMSTORE_PLATFORM (see README)";

fn main() -> Result<()> {
    // Debug builds poll deep futures (nested query sub-queries over Lance scans) with large
    // frames; tokio's default 2 MiB worker stacks are too small for them.
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(8 << 20)
        .build()?
        .block_on(Box::pin(cli()))
}

async fn cli() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // Generating a corpus needs no catalog.
    if let ["verify-corpus", dir] = args.as_slice() {
        println!("{}", corpus::verify(std::path::Path::new(dir))?);
        return Ok(());
    }
    if let ["gen", seed, n, dir] = args.as_slice() {
        let dir = (*dir != "-").then(|| std::path::Path::new(dir));
        let m = corpus::write(seed.parse()?, n.parse()?, dir)?;
        println!("{}", serde_json::to_string_pretty(&m)?);
        return Ok(());
    }
    // Loads the embedding model and embeds the text: checks an image's baked-in model works
    // offline, and fetches the model into MEMSTORE_MODEL_DIR when building one.
    if let ["embed", text @ ..] = args.as_slice() {
        let v = memstore::search::embed_text(&text.join(" ")).await?;
        println!("{} dims, first {:?}", v.len(), &v[..3.min(v.len())]);
        return Ok(());
    }
    // Datasets live in GCS and need no catalog either.
    match args.as_slice() {
        ["dataset", "list"] => {
            for (name, latest) in memstore::dataset::list().await? {
                println!("{name}\t{latest}");
            }
            return Ok(());
        }
        ["dataset", "get", spec, rest @ ..] => {
            let name = spec.split('@').next().unwrap_or(spec);
            let default = format!("claude_corpora/{name}");
            let dir = rest.first().copied().unwrap_or(&default);
            let (fetched, kept) = memstore::dataset::get(spec, std::path::Path::new(dir)).await?;
            println!("{spec} -> {dir}: {fetched} fetched, {kept} already there");
            return Ok(());
        }
        ["dataset", "put", name, dir, rest @ ..] => {
            let version = rest.first().map_or_else(
                || chrono::Utc::now().format("%Y%m%d-%H%M").to_string(),
                |v| v.to_string(),
            );
            let n = memstore::dataset::put(name, std::path::Path::new(dir), &version, rest.get(1).copied().unwrap_or("")).await?;
            println!("{name}@{version}: {n} files");
            return Ok(());
        }
        _ => {}
    }
    let catalog = platform::catalog_from_env().await?;
    let store = Store::new(catalog.clone());
    match args.as_slice() {
        ["smoke", scope] => println!("{}", smoke(&store, &Scope::parse(scope)?).await?),
        ["put", scope, acl, entity, predicate, value] => {
            // A claim is recorded as its own episode, so the fact has an access set (D-6, D-8).
            let scope = Scope::parse(scope)?;
            store.ensure_scope(&scope).await?;
            let acl: Vec<&str> = acl.split(',').collect();
            let claim = format!("cli claim: {entity} {predicate} {value}");
            let ep = Episode::new("cli", claim.as_bytes(), &acl);
            let fact = Fact::new(entity, predicate, value).from_episodes(&[&ep]);
            let id = store.commit(&scope, "cli", &[ep], &[fact]).await?;
            println!("committed {id}");
        }
        ["ingest", scope, source, acl, body] => {
            let scope = Scope::parse(scope)?;
            store.ensure_scope(&scope).await?;
            let acl: Vec<&str> = acl.split(',').collect();
            let ep = Episode::new(source, body.as_bytes(), &acl);
            store
                .commit(&scope, "cli", std::slice::from_ref(&ep), &[])
                .await?;
            println!("episode {}", ep.episode_id);
        }
        ["get", scope, user, groups @ ..] => {
            let groups: Vec<&str> = groups.iter().flat_map(|g| g.split(',')).collect();
            let who = Principal::new(user, &groups);
            for f in store.read(&Scope::parse(scope)?, &who, None).await? {
                println!("{}\t{}\t{}\t{}", f.entity, f.predicate, f.value, f.fact_id);
            }
        }
        ["bench", scope, rest @ ..] => {
            let scope = Scope::parse(scope)?;
            let n: usize = rest.first().map_or(Ok(10), |r| r.parse())?;
            let gap: u64 = rest.get(1).map_or(Ok(0), |r| r.parse())?;
            let who = Principal::new("bench", &[]);
            let mut ms = vec![];
            let mut facts = 0;
            for _ in 0..n {
                let t = std::time::Instant::now();
                facts = store.read(&scope, &who, None).await?.len();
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
                let ep = Episode::new("bench", uuid_body().as_bytes(), &["*"]);
                let f = Fact::new("bench", "probe", "x").from_episodes(&[&ep]);
                let t = std::time::Instant::now();
                writer
                    .commit(&scope, "bench", &[ep], std::slice::from_ref(&f))
                    .await?;
                wrote.push(t.elapsed().as_millis());
                fact = Some(f);
            }
            let fact = fact.unwrap();
            let t = std::time::Instant::now();
            while !store
                .read(&scope, &who, None)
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
        }
        ["maintain", scope, rest @ ..] => {
            let keep = rest.first().map_or(Ok(10), |k| k.parse())?;
            for (table, before, after) in store.maintain(&Scope::parse(scope)?, keep).await? {
                println!("{table}: {before} -> {after} snapshots");
            }
        }
        ["schema", "list"] => {
            for name in memstore::schema::BUILTIN {
                let s = memstore::schema::Schema::load(name)?;
                println!("{}\n", s.summary());
            }
        }
        ["schema", "get", scope, rest @ ..] => {
            let branch = rest.first().copied().unwrap_or(memstore::MAIN);
            match store.schema(&Scope::parse(scope)?, branch).await? {
                Some(s) => println!("{}", serde_json::to_string_pretty(&*s)?),
                None => println!("{scope} has no schema (untyped)"),
            }
        }
        ["schema", "set", scope, schema, rest @ ..] => {
            let breaking = rest.contains(&"breaking");
            let branch = rest
                .iter()
                .copied()
                .find(|a| *a != "breaking")
                .unwrap_or(memstore::MAIN);
            let s = memstore::schema::Schema::load(schema)?;
            let id = store
                .set_schema(&Scope::parse(scope)?, branch, "cli", &s, breaking)
                .await?;
            println!(
                "{scope} on {branch} now uses schema {} v{} (commit {id})",
                s.name, s.version
            );
        }
        ["query", scope, user, ir] => {
            let (user, groups) = user.split_once(':').unwrap_or((user, ""));
            let groups: Vec<&str> = groups.split(',').filter(|g| !g.is_empty()).collect();
            let text = match ir.strip_prefix('@') {
                Some(path) => std::fs::read_to_string(path)?,
                None => ir.to_string(),
            };
            let ir: serde_json::Value = serde_json::from_str(&text)?;
            let scope = Scope::parse(scope)?;
            let session = store.pin(&scope, memstore::MAIN).await?;
            let t = std::time::Instant::now();
            let answer =
                memstore::query::run_json(&store, &session, &Principal::new(user, &groups), &ir)
                    .await?;
            println!("{}", serde_json::to_string_pretty(&answer)?);
            eprintln!("{} ms", t.elapsed().as_millis());
        }
        ["index", scope] => {
            let t = std::time::Instant::now();
            let scope = Scope::parse(scope)?;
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
        ["serve", scope, rest @ ..] => {
            let port = rest.first().map_or(Ok(8080), |p| p.parse())?;
            let groups = rest.get(1).map_or(vec![], |g| memstore::split_list(g));
            memstore::serve::serve(port, Scope::parse(scope)?, groups).await?;
        }
        ["search-batch", input, output] => {
            // One warm process for many searches (benchmarks): each input line is
            // {"id", "scope", "query", "k", "snippet_chars"?, "snippet_episodes"?}; each output line has
            // the hits, the best-matching passage of the top distinct source episodes, and the time.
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
                    &store,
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
                            let text = memstore::serve::best_window(
                                &String::from_utf8_lossy(&b),
                                query,
                                chars,
                            );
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
        }
        ["search", scope, user, query @ ..] => {
            // `user` or `user:group1,group2`
            let (user, groups) = user.split_once(':').unwrap_or((user, ""));
            let groups: Vec<&str> = groups.split(',').filter(|g| !g.is_empty()).collect();
            let who = Principal::new(user, &groups);
            let t = std::time::Instant::now();
            let hits = memstore::search::search(
                &store,
                &Scope::parse(scope)?,
                memstore::MAIN,
                &who,
                &query.join(" "),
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
        ["backfill-quotes", scope, rest @ ..] => {
            let scope = Scope::parse(scope)?;
            let redo = rest.first() == Some(&"redo")
                || std::env::var("MEMSTORE_BACKFILL_REDO").is_ok_and(|v| v == "true");
            println!("{}", store.backfill_quotes(&scope, "backfill", redo).await?);
        }
        ["load", dir, rest @ ..] => {
            let batch = rest.first().map_or(Ok(5000), |b| b.parse())?;
            println!(
                "{}",
                corpus::load(
                    &store,
                    std::path::Path::new(dir),
                    batch,
                    rest.get(1).copied()
                )
                .await?
            );
        }
        ["eval", dir, rest @ ..] => {
            let scope = rest.first().copied().filter(|s| *s != "all");
            // `warm`: answer everything once untimed first, so latency is measured warm (NFR-1).
            if rest.contains(&"warm") {
                corpus::eval(&store, std::path::Path::new(dir), scope).await?;
            }
            let r = corpus::eval(&store, std::path::Path::new(dir), scope).await?;
            println!("{}", serde_json::to_string_pretty(&r)?);
            let wrong: usize = r.by_category.values().map(|(ok, n)| n - ok).sum();
            anyhow::ensure!(wrong == 0, "{wrong} gold questions answered wrong");
        }
        ["check", rest @ ..] => {
            use memstore::checks;
            let n =
                |i: usize| -> Result<usize> { Ok(rest.get(i).copied().unwrap_or("0").parse()?) };
            let report = match rest {
                ["concurrent", scope, ..] => {
                    checks::concurrent_commits(
                        catalog,
                        &Scope::parse(scope)?,
                        n(2)?,
                        n(3)?,
                        rest.contains(&"shared"),
                    )
                    .await?
                }
                ["pinning", scope, ..] => {
                    checks::snapshot_pinning(&store, &Scope::parse(scope)?, n(2)?).await?
                }
                ["crash", scope, ..] => {
                    checks::crash_atomicity(&store, &Scope::parse(scope)?, n(2)?, n(3)? as u64)
                        .await?
                }
                ["model", ..] => checks::branch_model(&store, n(1)?, n(2)?, n(3)? as u64).await?,
                ["skew", scope, ..] => {
                    let skew = std::time::Duration::from_secs(n(4)? as u64);
                    checks::clock_skew(catalog, &Scope::parse(scope)?, n(2)?, n(3)?, skew).await?
                }
                ["freshness", scope, ..] => {
                    let (p50, p95) =
                        checks::freshness(catalog, &Scope::parse(scope)?, n(2)?).await?;
                    anyhow::ensure!(
                        p95 < 300_000.0,
                        "freshness p95 {p95:.0} ms over NFR-3 (5 min)"
                    );
                    format!(
                        "ok: write visible to another warm reader p50 {p50:.0} ms, p95 {p95:.0} ms (NFR-3: 5 min)"
                    )
                }
                ["throughput", scope, ..] => {
                    checks::throughput(
                        catalog,
                        &Scope::parse(scope)?,
                        n(2)?,
                        n(3)?,
                        n(4)?,
                        rest.contains(&"shared"),
                    )
                    .await?
                }
                ["index-equivalence", scope, ..] => {
                    checks::index_equivalence(
                        catalog,
                        &Scope::parse(scope)?,
                        n(2)?,
                        n(3)?,
                        n(4)? as u64,
                    )
                    .await?
                }
                ["source-acl", dir, ..] => {
                    let dir = std::path::Path::new(dir);
                    let only = corpus::scope_filter(dir, Some("questions"))?.unwrap_or_default();
                    checks::source_acl(&store, dir, &only, n(2)?, n(3)? as u64).await?
                }
                _ => bail!("{USAGE}"),
            };
            println!("{report}");
        }
        _ => bail!("{USAGE}"),
    }
    Ok(())
}

fn uuid_body() -> String {
    format!("bench probe {:?}", std::time::SystemTime::now())
}
