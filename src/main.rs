use anyhow::{Result, bail};
use memstore::{Episode, Fact, Principal, Scope, Store, platform, smoke};

const USAGE: &str = "usage: memstore smoke <scope>
       memstore put <scope> <acl,...> <entity> <predicate> <value>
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
        _ => bail!("{USAGE}"),
    }
    Ok(())
}
