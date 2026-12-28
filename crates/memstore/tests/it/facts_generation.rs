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

/// Another server's compaction of the ledger moves every row to other files, in another order, coded otherwise. A reader's
/// state is made up to it, not built whole, while every row it was built from is still there; what was taken away since
/// is gone all the same, and a ledger that lost a row or says one otherwise is built from in full.
#[tokio::test(flavor = "multi_thread")]
async fn a_compacted_ledger_takes_nothing_away_and_hides_nothing_that_was() {
    use memstore::{AclTarget, LEDGER, MAIN, Principal, SYSTEM_NS};
    let dir = tempfile::tempdir().unwrap();
    let scope = Scope::Team("compacted-ledger".into());
    let writer = crate::local_store(dir.path()).await;
    writer.ensure_scope(&scope).await.unwrap();
    let write = async |name: &str, acl: &[&str]| {
        let e = Episode::new(&format!("note:{name}"), name.as_bytes(), acl);
        writer
            .commit(&scope, "test", std::slice::from_ref(&e), &[])
            .await
            .unwrap();
        e.episode_id
    };
    let everyone = &["group:all"][..];
    let kept = write("kept", everyone).await;
    let retracted = write("retracted", everyone).await;
    let narrowed = write("narrowed", everyone).await;
    let forgotten = write("forgotten", everyone).await;
    let bob = Principal::new("bob@acme.com", &["all"]);

    let reader = Store::new(writer.catalog());
    let looked = async || {
        reader.invalidate(SYSTEM_NS, LEDGER);
        for t in [memstore::EPISODES, "episode_retractions"] {
            reader.invalidate(&scope.namespace(), t);
        }
        reader.fresh_visibility(&scope, MAIN).await.unwrap()
    };
    let compact = async || {
        writer
            .compact_tail_in(None, LEDGER, u64::MAX, 2)
            .await
            .unwrap()
            .expect("the ledger's files are merged");
    };
    let before = looked().await;
    for e in [&kept, &retracted, &narrowed, &forgotten] {
        assert!(before.can_see_episode(e, &bob));
    }

    // Nothing but a compaction, then one with a new commit before it and one after.
    compact().await;
    let same = looked().await;
    assert_eq!(same.full_build_at(), before.full_build_at());
    let early = write("early", everyone).await;
    compact().await;
    let late = write("late", &["user:ann@acme.com"]).await;
    let grown = looked().await;
    assert_eq!(grown.full_build_at(), before.full_build_at());
    assert!(grown.can_see_episode(&early, &bob) && grown.can_see_episode(&kept, &bob));
    assert!(!grown.can_see_episode(&late, &bob));

    // Taken away before a compaction this reader sees only afterwards.
    writer
        .retract_episodes(&scope, "test", &AclTarget::Episode(retracted.clone()))
        .await
        .unwrap();
    writer
        .change_acl(
            &scope,
            "test",
            &AclTarget::Episode(narrowed.clone()),
            &["user:ann@acme.com".to_string()],
        )
        .await
        .unwrap();
    assert!(
        writer
            .forget(&scope, "test", &forgotten, |_| true)
            .await
            .unwrap()
    );
    compact().await;
    let after = looked().await;
    for (what, e) in [
        ("retracted", &retracted),
        ("narrowed", &narrowed),
        ("forgotten", &forgotten),
    ] {
        assert!(
            !after.can_see_episode(e, &bob),
            "{what}: read after a compaction"
        );
    }
    assert!(after.can_see_episode(&kept, &bob) && after.can_see_episode(&early, &bob));

    // A row taken out of the ledger with the rewrite: built in full, and its episode is no one's to read.
    let mut first = true;
    writer
        .rewrite_table(SYSTEM_NS, LEDGER, &mut |b| {
            let scopes = memstore::strings(b, "scope");
            let ns = scope.namespace();
            let last = scopes.iter().rposition(|s| *s == ns);
            Ok((0..b.num_rows())
                .map(|i| Some(!(Some(i) == last && std::mem::take(&mut first))))
                .collect::<BooleanArray>())
        })
        .await
        .unwrap();
    let cut = looked().await;
    assert!(
        cut.full_build_at() > after.full_build_at(),
        "a ledger that lost a row is built from in full"
    );
}
