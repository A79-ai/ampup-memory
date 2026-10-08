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
       memstore index <scope>   (bring the scope's Lance search index up to date)
       memstore search <scope> <user> <query...>
       memstore verify-corpus <dir>   (every fact and gold answer cites an existing episode)
scope = org | team:<id> | user:<id>; platform from MEMSTORE_PLATFORM (see README)";

#[tokio::main]
async fn main() -> Result<()> {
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
    let store = Store::new(platform::catalog_from_env().await?);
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
        ["index", scope] => {
            let t = std::time::Instant::now();
            let (rows, files) = memstore::search::update(&store, &Scope::parse(scope)?).await?;
            println!(
                "indexed {rows} rows from {files} new data files in {:.1}s",
                t.elapsed().as_secs_f64()
            );
        }
        ["search", scope, user, query @ ..] => {
            let who = Principal::new(user, &[]);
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
                    "{:>2} {:>7.3} {}{} {} {}",
                    h.terms_matched,
                    h.bm25,
                    if h.from_tail { "(tail) " } else { "" },
                    h.fact.entity,
                    h.fact.predicate,
                    h.fact.value
                );
            }
            println!("{} hits in {} ms", hits.len(), t.elapsed().as_millis());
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
        _ => bail!("{USAGE}"),
    }
    Ok(())
}

fn uuid_body() -> String {
    format!("bench probe {:?}", std::time::SystemTime::now())
}
