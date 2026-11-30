//! What dreaming prunes (`memstore::prune`) leaves memory for good: a version a newer one holds whole, retired, is
//! out of the passage index at once and out of its files once they are tidied, and comes back when written again.

use std::path::{Path, PathBuf};

use memstore::search::passages::{self, PassageFilter};
use memstore::{AclTarget, Episode, MAIN, Principal, Scope, Store};

/// Every file under `root` whose bytes hold `tag` (a data file's rows uncompressed: [`crate::stored_bytes`]).
fn files_with(root: &Path, tag: &str) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Some(bytes) = crate::stored_bytes(&p)
                && bytes.windows(tag.len()).any(|w| w == tag.as_bytes())
            {
                out.push(p);
            }
        }
    }
    out
}

/// The episodes whose passages a search for `text` finds for `who`.
async fn found(store: &Store, scope: &Scope, who: &Principal, text: &str) -> Vec<String> {
    let vis = store.visibility(scope, MAIN).await.unwrap();
    passages::search(
        store,
        scope,
        &vis,
        None,
        who,
        Some(text),
        &[],
        &PassageFilter::default(),
        10,
        memstore::search::Rank::now(),
    )
    .await
    .unwrap()
    .into_iter()
    .map(|h| h.passage.episode_id)
    .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retired_versions_passages_leave_the_index_and_its_files() {
    if !crate::own_process("dream_prune::a_retired_versions_passages_leave_the_index_and_its_files")
    {
        return;
    }
    retired_versions_leave_the_index().await;
}

/// As above, read from the passage layout that holds each text once: the version's occurrences go, and its text
/// with them once no other occurrence names it.
#[tokio::test(flavor = "multi_thread")]
async fn a_retired_versions_passages_leave_the_deduplicated_index_and_its_files() {
    if !crate::own_process(
        "dream_prune::a_retired_versions_passages_leave_the_deduplicated_index_and_its_files",
    ) {
        return;
    }
    // SAFETY: alone in its process.
    unsafe { std::env::set_var("AMPUP_MEMORY_PASSAGE_DEDUPE", "on") };
    retired_versions_leave_the_index().await;
}

async fn retired_versions_leave_the_index() {
    // Old versions of the index go as soon as no reader may be on them. SAFETY: alone in its process.
    unsafe { std::env::set_var("AMPUP_MEMORY_INDEX_KEEP_VERSIONS_SECS", "0") };
    let dir = tempfile::tempdir().unwrap();
    let index = dir.path().join("index");
    let store = crate::local_store(dir.path()).await;
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();
    let who = Principal::new("alice", &["all"]);
    let old = Episode::new(
        "note:session",
        b"xqretired the release slipped a week",
        &["*"],
    );
    let new = Episode::new(
        "note:session",
        b"xqkeptnote the release slipped a week and shipped",
        &["*"],
    );
    let old_id = old.episode_id.clone();
    // Two index files, one an update wrote for each.
    store
        .commit(&scope, "test", std::slice::from_ref(&old), &[])
        .await
        .unwrap();
    passages::update(&store, &scope).await.unwrap();
    store
        .commit(&scope, "test", std::slice::from_ref(&new), &[])
        .await
        .unwrap();
    passages::update(&store, &scope).await.unwrap();
    assert!(
        found(&store, &scope, &who, "xqretired")
            .await
            .contains(&old_id)
    );
    assert!(!files_with(&index, "xqretired").is_empty());

    // Retired and dropped: no search finds it, and dropping it again finds nothing left.
    store
        .supersede(&scope, "test", &[AclTarget::Episode(old_id.clone())])
        .await
        .unwrap();
    let dropped = passages::drop_episodes(&store, &scope, std::slice::from_ref(&old_id))
        .await
        .unwrap();
    assert!(dropped > 0, "nothing dropped");
    assert_eq!(
        passages::drop_episodes(&store, &scope, std::slice::from_ref(&old_id))
            .await
            .unwrap(),
        0
    );
    // An update writing the scope's files again doesn't index it again.
    passages::update(&store, &scope).await.unwrap();
    assert!(
        !found(&store, &scope, &who, "xqretired")
            .await
            .contains(&old_id)
    );

    // The nightly tidy rewrites the files without it, and the versions before go: no file holds its words.
    passages::tidy_night(&store, &scope).await.unwrap();
    passages::update(&store, &scope).await.unwrap();
    assert_eq!(files_with(&index, "xqretired"), Vec::<PathBuf>::new());
    assert!(!files_with(&index, "xqkeptnote").is_empty());
    assert!(
        found(&store, &scope, &who, "xqkeptnote")
            .await
            .contains(&new.episode_id)
    );
    assert!(
        !found(&store, &scope, &who, "xqretired")
            .await
            .contains(&old_id)
    );

    // One retired before any update read its file is never indexed: the update leaves it out.
    let early = Episode::new("note:session", b"xqearlyretired an early draft", &["*"]);
    store
        .commit(&scope, "test", std::slice::from_ref(&early), &[])
        .await
        .unwrap();
    store
        .supersede(
            &scope,
            "test",
            &[AclTarget::Episode(early.episode_id.clone())],
        )
        .await
        .unwrap();
    passages::update(&store, &scope).await.unwrap();
    assert_eq!(
        passages::drop_episodes(&store, &scope, std::slice::from_ref(&early.episode_id))
            .await
            .unwrap(),
        0,
        "an update indexed a retired version"
    );

    // Written again, it is current and indexed again.
    store.commit(&scope, "test", &[old], &[]).await.unwrap();
    passages::update(&store, &scope).await.unwrap();
    assert!(
        found(&store, &scope, &who, "xqretired")
            .await
            .contains(&old_id)
    );
}
