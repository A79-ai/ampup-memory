//! A record of the engine's queue taken off it once done (an admin's advice request marked applied,
//! `Store::settle_queued`) is no loss: no reader could read it, so what was kept past new writes is still answered.
//! But a record a reader may read is never taken from them that way, though its key is under the queue's, and taking
//! it from them through an ACL change still counts as the loss it is, for this server and for a build of the state.

use memstore::{AclTarget, Episode, FORGOTTEN, MAIN, Principal, Scope, Store};

/// The queue's records' ACL: an entry no reader holds.
const QUEUE_ACL: &str = "user:advice-requests@memstore.invalid";

/// Main's state of `scope` as a build of the tables as they are now has it: its loss record and the scope's loss
/// count after the build.
async fn built(store: &Store, scope: &Scope) -> (u64, u64) {
    store.invalidate(memstore::SYSTEM_NS, memstore::LEDGER);
    store.invalidate(&scope.namespace(), memstore::EPISODES);
    let vis = store.visibility(scope, MAIN).await.unwrap();
    (vis.removals, memstore::losses(&scope.namespace()))
}

#[tokio::test]
async fn a_queued_record_settled_is_no_loss_and_a_readable_one_is_never_settled() {
    let dir = tempfile::tempdir().unwrap();
    let scope = Scope::Team("queued-records".into());
    let store = crate::local_store(dir.path()).await;
    store.ensure_scope(&scope).await.unwrap();
    let queue = memstore::ENGINE_QUEUES[0];
    // A request queued for the writer, and a record a reader may read written under the queue's key.
    let request = Episode::sourced("advice:request:r1", b"{\"op\":\"learn\"}", &[QUEUE_ACL])
        .version_of(&format!("{queue}r1"));
    let readable = Episode::sourced("advice:request:r2", b"bob's words", &["group:all"])
        .version_of(&format!("{queue}r2"));
    let (request_id, readable_id) = (request.episode_id.clone(), readable.episode_id.clone());
    store
        .commit(&scope, "test", &[request, readable], &[])
        .await
        .unwrap();
    let bob = Principal::new("bob", &["all"]);
    let before = built(&store, &scope).await;
    let session = store.pin(&scope, MAIN).await.unwrap();
    assert_eq!(
        session.engine_documents(queue),
        vec![format!("{queue}r1"), format!("{queue}r2")]
    );

    // Both named: only the request is taken off the queue, with no loss here or in a build.
    let settled = store
        .settle_queued(
            &scope,
            "advice:applied",
            &[
                AclTarget::Source("advice:request:r1".into()),
                AclTarget::Source("advice:request:r2".into()),
            ],
        )
        .await
        .unwrap();
    assert_eq!(settled, 1, "only the queued record is taken off");
    let after = built(&store, &scope).await;
    assert_eq!(
        after, before,
        "a queued record taken off its queue is no loss"
    );
    let vis = store.visibility(&scope, MAIN).await.unwrap();
    assert!(vis.is_gone(&request_id));
    assert!(
        vis.can_see_episode(&readable_id, &bob),
        "a record a reader may read is never taken from them as a queued one"
    );
    let session = store.pin(&scope, MAIN).await.unwrap();
    assert_eq!(session.engine_documents(queue), vec![format!("{queue}r2")]);

    // Taken from its reader through an ACL change, the readable one is a loss: counted here as it is made, and by
    // a build of the state.
    store
        .change_acl(
            &scope,
            "test",
            &AclTarget::Source("advice:request:r2".into()),
            &[FORGOTTEN.to_string()],
        )
        .await
        .unwrap();
    let losses_made = memstore::losses(&scope.namespace());
    assert!(
        losses_made > after.1,
        "a forget under the queue's key counts its loss"
    );
    let (removals, _) = built(&store, &scope).await;
    assert_ne!(removals, after.0, "a build of the state finds the loss");
    let vis = store.visibility(&scope, MAIN).await.unwrap();
    assert!(!vis.can_see_episode(&readable_id, &bob));
}
