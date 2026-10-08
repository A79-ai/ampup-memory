use anyhow::{Result, bail};
use memstore::{Episode, Fact, Principal, Scope, Store, platform, smoke};

const USAGE: &str = "usage: memstore smoke <scope>
       memstore put <scope> <entity> <predicate> <value>
       memstore ingest <scope> <source> <acl,...> <body>   (acl entries: *, user:<id>, group:<id>)
       memstore get <scope> <user> [group,...]
scope = org | team:<id> | user:<id>; platform from MEMSTORE_PLATFORM (see README)";

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let store = Store::new(platform::catalog_from_env().await?);
    match args.as_slice() {
        ["smoke", scope] => println!("{}", smoke(&store, &Scope::parse(scope)?).await?),
        ["put", scope, entity, predicate, value] => {
            let scope = Scope::parse(scope)?;
            store.ensure_scope(&scope).await?;
            let id = store
                .commit(&scope, "cli", &[], &[Fact::new(entity, predicate, value)])
                .await?;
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
        _ => bail!("{USAGE}"),
    }
    Ok(())
}
