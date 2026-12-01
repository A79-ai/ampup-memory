//! A scope's facts generation (`Store::facts_mark`), which kept answers are served under: a compaction that drops
//! no row keeps it, so a merge of small files doesn't make every kept answer be worked out again; but a reader that
//! last looked before an erasure gets a new one, even when merges before and after it hide the erasure's snapshot.

use arrow_array::cast::AsArray;
use arrow_array::{BooleanArray, RecordBatch};
use memstore::{Episode, Fact, Scope, Store};

async fn note(store: &Store, scope: &Scope, v: &str) {
    let ep = Episode::new("note:x", v.as_bytes(), &["group:all"]);
    let f = Fact::new(&format!("deal:{v}"), "status", v).from_episodes(&[&ep]);
    store.commit(scope, "test", &[ep], &[f]).await.unwrap();
}

/// Merge every facts file: no file is large enough to be kept as the base.
async fn merge(store: &Store, scope: &Scope) {
    let merged = store
        .compact_tail(scope, "facts", u64::MAX, 2)
        .await
        .unwrap()
        .expect("the small files are merged");
    assert_eq!(merged.removed, 0);
}

#[tokio::test]
async fn a_merge_keeps_the_facts_generation_and_an_erasure_between_merges_moves_it() {
    let dir = tempfile::tempdir().unwrap();
    let scope = Scope::Team("facts-generation".into());
    let store = crate::local_store(dir.path()).await;
    store.ensure_scope(&scope).await.unwrap();
    for v in ["shipped", "blocked", "renewed"] {
        note(&store, &scope, v).await;
    }
    let (_, before) = store.facts_mark(&scope).await.unwrap();

    // A merge: every file it read is gone, but no row is. Read from a store opened since, as another server would.
    merge(&store, &scope).await;
    drop(store);
    let store = crate::local_store(dir.path()).await;
    let (_, after_merge) = store.facts_mark(&scope).await.unwrap();
    assert_eq!(
        after_merge, before,
        "a merge that dropped nothing keeps the generation"
    );

    // A reader looks, then a merge, an erasure and another merge land before it looks again: the last merge's
    // snapshot is all that is left of the erasure's, and it must not hide it.
    for v in ["lost", "won"] {
        note(&store, &scope, v).await;
    }
    let (_, pinned) = store.facts_mark(&scope).await.unwrap();
    merge(&store, &scope).await;
    let mut erase = |b: &RecordBatch| {
        let v = b.column_by_name("value").unwrap().as_string::<i32>();
        Ok((0..b.num_rows())
            .map(|i| Some(v.value(i) != "blocked"))
            .collect::<BooleanArray>())
    };
    store
        .rewrite_table(&scope.namespace(), "facts", &mut erase)
        .await
        .unwrap();
    for v in ["paused", "signed"] {
        note(&store, &scope, v).await;
    }
    merge(&store, &scope).await;
    drop(store);
    let store = crate::local_store(dir.path()).await;
    let (_, after_erasure) = store.facts_mark(&scope).await.unwrap();
    assert_ne!(
        after_erasure, pinned,
        "an erasure between two merges moves the generation"
    );
}
