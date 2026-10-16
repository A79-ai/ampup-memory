//! The commit model on a real catalog: whatever `MEMSTORE_PLATFORM` names (`rest` for the Polaris +
//! S3 harness stack, `gcp`, `snowflake`, `databricks`) and its credentials. Ignored by default; CI runs
//! it with `--ignored` where a backend is configured. Each run writes to its own team scope and
//! drops it afterwards, so runs against a shared catalog don't see each other.

use std::collections::HashSet;
use std::sync::Arc;

use iceberg::{Catalog, NamespaceIdent};
use memstore::{AclTarget, Episode, Fact, Principal, Scope, Store, platform, smoke};

/// A store on the configured catalog and a scope no other run uses.
async fn backend() -> (Arc<dyn Catalog>, Store, Scope) {
    let catalog = platform::catalog_from_env()
        .await
        .expect("MEMSTORE_PLATFORM and its credentials");
    let run = uuid::Uuid::new_v4().simple().to_string();
    let scope = Scope::Team(format!("ci{}", &run[..12]));
    (catalog.clone(), Store::new(catalog), scope)
}

/// Drop every table in the scope's namespace, then the namespace.
async fn drop_scope(catalog: &dyn Catalog, scope: &Scope) {
    let ns = NamespaceIdent::new(scope.namespace());
    if let Ok(tables) = catalog.list_tables(&ns).await {
        for t in tables {
            if let Err(e) = catalog.drop_table(&t).await {
                eprintln!("cleanup: drop {t}: {e}");
            }
        }
    }
    if let Err(e) = catalog.drop_namespace(&ns).await {
        eprintln!("cleanup: drop namespace {}: {e}", scope.namespace());
    }
}

#[tokio::test]
#[ignore = "needs a configured backend: MEMSTORE_PLATFORM and its credentials"]
async fn the_commit_model_holds_on_the_configured_backend() {
    let (catalog, store, scope) = backend().await;
    let result = async {
        // Atomic commits, ACL-gated facts and bodies, as-of reads, branches and merge conflicts.
        println!("{}", smoke(&store, &scope).await?);
        concurrent_commits_all_land(&store, &scope).await?;
        an_acl_change_narrows_readers(&store, &scope).await
    }
    .await;
    drop_scope(catalog.as_ref(), &scope).await;
    result.unwrap();
}

/// Writers racing on one scope: the catalog's compare-and-set rejects all but one ledger append each
/// round and the rest retry, so every commit lands and none is lost.
async fn concurrent_commits_all_land(store: &Store, scope: &Scope) -> anyhow::Result<()> {
    const WRITERS: usize = 6;
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let episodes: Vec<Episode> = (0..WRITERS)
        .map(|i| {
            Episode::new(
                "note:ci",
                format!("[{tag}] writer {i}").as_bytes(),
                &["group:ci"],
            )
        })
        .collect();
    let facts: Vec<Fact> = episodes
        .iter()
        .enumerate()
        .map(|(i, e)| Fact::new(&format!("w{tag}"), &format!("p{i}"), "v").from_episodes(&[e]))
        .collect();
    let commits = episodes.iter().zip(&facts).map(|(e, f)| {
        store.commit(
            scope,
            "ci",
            std::slice::from_ref(e),
            std::slice::from_ref(f),
        )
    });
    let ids: HashSet<String> = futures::future::try_join_all(commits)
        .await?
        .into_iter()
        .collect();
    anyhow::ensure!(ids.len() == WRITERS, "commits shared an id: {ids:?}");
    let seen: HashSet<String> = store
        .read(scope, &Principal::new("ci-reader", &["ci"]), None)
        .await?
        .into_iter()
        .map(|f| f.fact_id)
        .collect();
    for f in &facts {
        anyhow::ensure!(seen.contains(&f.fact_id), "a concurrent commit was lost");
    }
    println!("ok: {WRITERS} concurrent commits all landed");
    Ok(())
}

/// The source's change feed narrows an episode: the reader it drops loses the body and its facts.
async fn an_acl_change_narrows_readers(store: &Store, scope: &Scope) -> anyhow::Result<()> {
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let ep = Episode::new(
        "slack:C09:1",
        format!("[{tag}] deal room").as_bytes(),
        &["group:all"],
    );
    let fact = Fact::new(&format!("d{tag}"), "status", "legal").from_episodes(&[&ep]);
    store
        .commit(
            scope,
            "ci",
            std::slice::from_ref(&ep),
            std::slice::from_ref(&fact),
        )
        .await?;
    let (amy, ben) = (
        Principal::new("amy", &["all", "deal"]),
        Principal::new("ben", &["all"]),
    );
    anyhow::ensure!(
        store
            .episode_body(scope, &ben, &ep.episode_id)
            .await?
            .is_some()
    );
    let changed = store
        .change_acl(
            scope,
            "ci",
            &AclTarget::Episode(ep.episode_id.clone()),
            &["group:deal".to_string()],
        )
        .await?;
    anyhow::ensure!(changed == 1, "changed {changed} episodes, expected 1");
    anyhow::ensure!(
        store
            .episode_body(scope, &amy, &ep.episode_id)
            .await?
            .is_some(),
        "the remaining reader lost the episode"
    );
    anyhow::ensure!(
        store
            .episode_body(scope, &ben, &ep.episode_id)
            .await?
            .is_none(),
        "a dropped reader still reads the episode"
    );
    let ben_facts = store.read(scope, &ben, None).await?;
    anyhow::ensure!(
        !ben_facts.iter().any(|f| f.fact_id == fact.fact_id),
        "a dropped reader still sees the episode's fact"
    );
    println!("ok: an ACL change narrowed readers");
    Ok(())
}
