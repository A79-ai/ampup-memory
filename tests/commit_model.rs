use memstore::{Episode, Fact, Principal, Scope, Store, platform, smoke};

#[tokio::test]
async fn ledger_gates_visibility_on_local_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store = Store::new(catalog);
    smoke(&store, &Scope::User("u1".into())).await.unwrap();

    // Scopes are separate namespaces: nothing written to user:u1 shows up in org.
    store.ensure_scope(&Scope::Org).await.unwrap();
    assert!(
        store
            .read(&Scope::Org, &Principal::new("u1", &[]), None)
            .await
            .unwrap()
            .is_empty()
    );
}

/// A permission revoked at the source stops granting access once the episode is ingested again.
#[tokio::test]
async fn reingest_with_a_new_acl_revokes_the_old_one() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store = Store::new(catalog);
    let scope = Scope::User("u1".into());
    store.ensure_scope(&scope).await.unwrap();
    let (alice, bob) = (Principal::new("alice", &[]), Principal::new("bob", &[]));

    let shared = Episode::new("slack", b"renewal moved to june", &["user:alice", "user:bob"]);
    let fact = Fact::new("acme", "renewal", "june").from_episodes(&[&shared]);
    store
        .commit(&scope, "test", std::slice::from_ref(&shared), &[fact])
        .await
        .unwrap();
    assert_eq!(store.read(&scope, &alice, None).await.unwrap().len(), 1);
    assert_eq!(store.read(&scope, &bob, None).await.unwrap().len(), 1);

    // The source revokes bob: the same text arrives again, readable by alice only.
    let revoked = Episode::new("slack", b"renewal moved to june", &["user:alice"]);
    assert_eq!(revoked.episode_id, shared.episode_id);
    store.commit(&scope, "test", &[revoked], &[]).await.unwrap();
    assert_eq!(store.read(&scope, &alice, None).await.unwrap().len(), 1);
    assert!(
        store.read(&scope, &bob, None).await.unwrap().is_empty(),
        "revoked reader still sees the fact"
    );
}
