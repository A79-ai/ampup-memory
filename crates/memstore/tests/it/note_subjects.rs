//! A note kept on what it is about (`memstore::note_facts`), driven on a local store as different callers:
//!
//! - a note that names things the memory holds is a `note` fact on each of them, citing the note alone, so who
//!   reads the note reads those facts and no one else does;
//! - a thing is named only by every word of its name, and only where every reader of the note may read a fact of
//!   it: a note never shows that a thing exists to who may not know it;
//! - a note that names nothing the memory holds is kept on an entity of its own (`note:<id>`), as before;
//! - no writer passes a fact of its own as a note's.

use memstore::{Episode, Fact, Principal, Scope};
use serde_json::{Value, json};

/// The facts `who` reads on `entity`, as `predicate: value`.
async fn on(store: &memstore::Store, who: &Principal, entity: &str) -> Vec<String> {
    let session = store.pin(&Scope::Org, memstore::MAIN).await.unwrap();
    let got: Value = memstore::listing::facts(store, &session, who, &json!({"entity": [entity]}))
        .await
        .unwrap();
    got["facts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            format!(
                "{}: {}",
                f["predicate"].as_str().unwrap(),
                f["value"].as_str().unwrap()
            )
        })
        .collect()
}

#[tokio::test]
async fn a_note_is_kept_on_every_thing_it_names_for_its_readers_alone() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(&dir.path().join("store")).await;
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();
    let (alice, bob, carol) = (
        Principal::new("alice", &[]),
        Principal::new("bob", &[]),
        Principal::new("carol", &[]),
    );
    // A meeting alice and bob attended, and a thread only carol read.
    let meeting = Episode::sourced(
        "ampup:meeting:1",
        b"we only pay by wire",
        &["user:alice", "user:bob"],
    );
    let thread = Episode::sourced("slack:acme:thread:9", b"acme is renewing", &["user:carol"]);
    let facts = [
        Fact::new("topic:ledger_lark", "note", "Initech pays by wire only")
            .from_episodes(&[&meeting]),
        Fact::new("account:initech", "stage", "pilot").from_episodes(&[&meeting]),
        Fact::new("account:acme", "stage", "renewal").from_episodes(&[&thread]),
    ];
    store
        .commit(&scope, "test", &[meeting, thread], &facts)
        .await
        .unwrap();

    // Alice's note names Ledger Lark and Initech, which she reads, and Acme, which she doesn't.
    let note = Episode::sourced(
        "mcp:remember_memory:alice:claude-code",
        b"Initech wants Ledger Lark set up before the Acme call",
        &["user:alice"],
    );
    let kept = memstore::note_facts::facts_for(&store, &scope, std::slice::from_ref(&note)).await;
    let mut entities: Vec<&str> = kept.iter().map(|f| f.entity.as_str()).collect();
    entities.sort();
    assert_eq!(
        entities,
        ["account:initech", "topic:ledger_lark"],
        "{kept:?}"
    );
    for f in &kept {
        assert!(memstore::is_note_fact(f), "{f:?}");
        assert_eq!(f.predicate, "note");
        assert_eq!(
            &f.source_episodes[..],
            std::slice::from_ref(&note.episode_id)
        );
        assert_eq!(f.fact_id, format!("note:{}@{}", note.episode_id, f.entity));
    }
    store.commit(&scope, "alice", &[note], &kept).await.unwrap();

    // Alice reads her note beside what the meeting said; bob, who was at the meeting too, reads only the meeting's.
    let said = "note: Initech wants Ledger Lark set up before the Acme call".to_string();
    let alices = on(&store, &alice, "topic:ledger_lark").await;
    assert!(alices.contains(&said), "{alices:?}");
    assert!(
        alices.contains(&"note: Initech pays by wire only".to_string()),
        "{alices:?}"
    );
    assert_eq!(
        on(&store, &bob, "topic:ledger_lark").await,
        ["note: Initech pays by wire only"]
    );
    assert!(on(&store, &alice, "account:initech").await.contains(&said));
    assert!(!on(&store, &bob, "account:initech").await.contains(&said));
    // Nothing of it reaches Acme, which only carol reads.
    assert_eq!(on(&store, &carol, "account:acme").await, ["stage: renewal"]);

    // Half a name is no name: "lark" alone is not Ledger Lark. A note naming nothing is kept on its own entity.
    let vague = Episode::sourced(
        "mcp:remember_memory:alice:claude-code",
        b"the lark integration needs a second look",
        &["user:alice"],
    );
    let kept = memstore::note_facts::facts_for(&store, &scope, std::slice::from_ref(&vague)).await;
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].entity, format!("note:{}", &vague.episode_id[..16]));
    assert_eq!(kept[0].fact_id, format!("note:{}", vague.episode_id));
    store
        .commit(&scope, "alice", &[vague], &kept)
        .await
        .unwrap();

    // A team note (everyone's) is kept only on what everyone may read: Initech's facts are alice's and bob's.
    let shared = Episode::sourced(
        "mcp:remember_memory:memstore:shared",
        b"Initech prefers invoices by email",
        &["*"],
    );
    let kept = memstore::note_facts::facts_for(&store, &scope, std::slice::from_ref(&shared)).await;
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(kept[0].entity.starts_with("note:"), "{kept:?}");
}

#[tokio::test]
async fn no_writer_passes_its_own_fact_as_a_notes() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(&dir.path().join("store")).await;
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();
    let call = Episode::sourced("ampup:meeting:2", b"ledger lark is live", &["*"]);
    let mut forged = Fact::new("topic:ledger_lark", "note", "live").from_episodes(&[&call]);
    // Under a note's id, naming an episode that isn't the one it cites.
    forged.fact_id = format!("note:{}@topic:ledger_lark", "0".repeat(64)).into();
    let err = store
        .commit(&scope, "test", std::slice::from_ref(&call), &[forged])
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("note's own fact"), "{err:#}");
}
