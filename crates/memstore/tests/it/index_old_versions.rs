//! An index update with nothing new to write still drops the old versions of the index's parts (and the
//! files only they used): an index no longer written to otherwise kept every version made before that.

use memstore::{Episode, Fact, Principal, Scope};

fn versions(dir: &std::path::Path, part: &str) -> usize {
    fn walk(d: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            }
            out.push(p);
        }
    }
    let mut all = vec![];
    walk(dir, &mut all);
    let v = all
        .iter()
        .find(|p| p.ends_with(format!("{part}/_versions")))
        .unwrap_or_else(|| panic!("no {part}/_versions under {}", dir.display()));
    std::fs::read_dir(v).unwrap().count()
}

#[tokio::test]
async fn an_idle_index_update_drops_old_versions() {
    if !crate::own_process("index_old_versions::an_idle_index_update_drops_old_versions") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    let scope = Scope::Team("t".into());
    store.ensure_scope(&scope).await.unwrap();
    for v in ["shipped", "blocked", "renewed", "lost"] {
        let ep = Episode::new("note:x", v.as_bytes(), &["group:all"]);
        let f = Fact::new(&format!("deal:{v}"), "status", v).from_episodes(&[&ep]);
        store.commit(&scope, "test", &[ep], &[f]).await.unwrap();
        // Each update a new version of the facts index, kept for the hour readers may still be on it.
        memstore::search::update(&store, &scope).await.unwrap();
    }
    let index = dir.path().join("index");
    let before = versions(&index, "open.lance");
    assert!(before > 4, "{before} versions");

    // SAFETY: this test runs alone in its process (`own_process`).
    unsafe { std::env::set_var("AMPUP_MEMORY_TEST", "index_keep_versions_secs=0") };
    // Nothing new: the update writes nothing, and the versions no reader is on go.
    assert_eq!(
        memstore::search::update(&store, &scope).await.unwrap(),
        (0, 0)
    );
    let after = versions(&index, "open.lance");
    assert!(after < before, "{before} -> {after} versions");

    // The index still answers.
    let who = Principal::new("alice", &["all"]);
    let hits = memstore::search::search(&store, &scope, memstore::MAIN, &who, "blocked", 5, None)
        .await
        .unwrap();
    assert!(hits.iter().any(|h| h.fact.value == "blocked"));
}

/// An update given up for its silence keeps its turn while what it sent to storage may still land: a delete of the
/// index, which waits for that turn, is not done before a file of the deleted memory could come after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_given_up_keeps_deletes_waiting_for_what_it_sent() {
    const NAME: &str =
        "index_old_versions::an_update_given_up_keeps_deletes_waiting_for_what_it_sent";
    if !crate::own_process(NAME) {
        return;
    }
    // SAFETY: this test runs alone in its process (`own_process`).
    unsafe { std::env::set_var("AMPUP_MEMORY_TEST", "index_silent_secs=1") };
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    let scope = Scope::Team("t".into());
    store.ensure_scope(&scope).await.unwrap();
    let key = format!("index:{scope}");
    let soon = || chrono::Utc::now() + chrono::Duration::seconds(5);

    let update = async {
        let _turn = memstore::writer::Turn::acquire(&store, &key, soon())
            .await
            .unwrap();
        std::future::pending::<()>().await
    };
    let given_up = memstore::silence::watched("update", update).await;
    assert!(given_up.is_err());

    // Its holder goes on saying that it has the turn: every 10 s, and it lapses a minute after the last.
    let said = || {
        let mut files = vec![dir.path().to_path_buf()];
        let mut said = vec![];
        while let Some(p) = files.pop() {
            match std::fs::read_dir(&p) {
                Ok(inside) => files.extend(inside.flatten().map(|e| e.path())),
                Err(_) if p.to_string_lossy().contains("_task-") => {
                    said.push(std::fs::read(p).ok())
                }
                Err(_) => {}
            }
        }
        said
    };
    let first = said();
    assert!(!first.is_empty());
    let since = std::time::Instant::now();
    while said() == first {
        assert!(since.elapsed().as_secs() < 30, "the turn was let go");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    let taken = memstore::writer::Turn::at_once(&store, &key).await.unwrap();
    assert!(taken.is_none(), "a delete would have begun");
}
