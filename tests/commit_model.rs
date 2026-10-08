use memstore::{Principal, Scope, Store, platform, smoke};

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
