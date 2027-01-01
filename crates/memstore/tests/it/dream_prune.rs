//! What dreaming prunes (`memstore::prune`) leaves memory for good: a version a newer one holds whole, retired, is
//! out of the passage index at once and out of its files once they are tidied, and comes back when written again.
//! On a real `memstore serve`: a pruned version is served to no one, whoever else holds the same words keeps them,
//! an undo brings it back exactly, and forgetting its person or deleting its org takes the copy undo keeps.
//! And a version retired from main's last visibility state rather than a full build is served to no one either
//! (`retired_states`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::search::passages::{self, PassageFilter};
use memstore::server::{Options, serve_with};
use memstore::{AclTarget, Episode, Fact, MAIN, Principal, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

use crate::isolation::{
    ADMIN_KEY, CLIENT_ID, admin, id_token, mcp_call, post, start_idp, tool_text,
};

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
    unsafe { std::env::set_var("AMPUP_MEMORY_TEST", "index_keep_versions_secs=0") };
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

/// Every file under `root` named `name` (an episode's body is stored under its id).
fn files_named(root: &Path, name: &str) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().is_some_and(|n| n == name) {
                out.push(p);
            }
        }
    }
    out
}

/// A coding session's note as its hook remembers it: `versions` sends of the same source, each `occurred_at` a
/// second after the one before, each read by `acl` (or the per-version ACL given).
fn note(person: &str, session: &str, versions: &[(&str, &[&str])]) -> Vec<Episode> {
    let source = format!("mcp:remember_memory:{person}:claude-code:billing:{session}");
    versions
        .iter()
        .enumerate()
        .map(|(i, (body, acl))| {
            let mut e = Episode::new(&source, body.as_bytes(), acl);
            e.occurred_at = 1_700_000_000_000_000 + i as i64 * 1_000_000;
            e
        })
        .collect()
}

/// What `get_episode` answers `bearer` for `id` in acme.
async fn episode(s: &str, bearer: &str, id: &str) -> String {
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        bearer,
        "get_episode",
        json!({"episode_id": id}),
    )
    .await;
    tool_text(&raw).0
}

/// What `search_memory` answers `bearer` for `query` in acme.
async fn search(s: &str, bearer: &str, query: &str) -> String {
    let (status, raw) = mcp_call(
        s,
        "?org=acme",
        bearer,
        "search_memory",
        json!({"query": query, "k": 50}),
    )
    .await;
    assert_eq!(status, 200, "{raw}");
    tool_text(&raw).0
}

/// Wait (30 s at most) until `check` holds: what a commit changed reaches reads with the next build of what they see.
macro_rules! eventually {
    ($what:expr, $check:expr) => {{
        let t = Instant::now();
        loop {
            let (ok, seen): (bool, String) = $check;
            if ok {
                break;
            }
            assert!(t.elapsed() < Duration::from_secs(30), "{}: {seen}", $what);
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }};
}

/// An admin's `/admin` op as `bearer`: the answer's result.
async fn admin_op(s: &str, bearer: &str, req: Value) -> Value {
    let (status, body) = post(&format!("{s}/admin"), bearer, &req).await;
    assert_eq!(status, 200, "{req}: {body}");
    serde_json::from_str::<Value>(&body).unwrap()["result"].clone()
}

/// A real `memstore serve` on a local catalog, with org acme (alice its admin; bob, carol, dan and erin members): the
/// store's directory, the store, the server's address and the identity provider. The server's own sweep only plans
/// (`AMPUP_MEMORY_PRUNE=dry-run`): a test prunes when it means to. Call it alone in its process.
pub(crate) async fn serve_acme() -> (tempfile::TempDir, Store, String, String) {
    // SAFETY: alone in its process.
    unsafe { std::env::set_var("AMPUP_MEMORY_PRUNE", "dry-run") };
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let token_auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog),
            index_base: Some(store.index_base().to_string()),
            token_auth: Some(token_auth),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let up = Instant::now();
    while reqwest::Client::new().get(&s).send().await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    admin(
        &s,
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
    )
    .await;
    let members: Vec<Value> = ["bob", "carol", "dan", "erin"]
        .iter()
        .map(|m| json!({"user": format!("{m}@acme.com")}))
        .collect();
    admin(
        &s,
        json!({"op": "invite", "org": "acme", "members": members}),
    )
    .await;
    store
        .ensure_scope(&Scope::org("acme").unwrap())
        .await
        .unwrap();
    (dir, store, s, issuer)
}

/// Turns acme's `extract` setting on or off on the server at `s`: off (the default), the dream leaves its facts alone.
pub(crate) async fn extracts(s: &str, on: bool) {
    admin(
        s,
        json!({"op": "set_settings", "org": "acme", "settings": {"extract": on}}),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pruned_version_is_served_to_no_one_undone_exactly_and_its_copy_goes_with_its_person_and_org()
 {
    if !crate::own_process(
        "dream_prune::a_pruned_version_is_served_to_no_one_undone_exactly_and_its_copy_goes_with_its_person_and_org",
    ) {
        return;
    }
    let (dir, store, s, issuer) = serve_acme().await;
    let s = s.as_str();
    let [alice, bob, carol, erin] =
        ["alice", "bob", "carol", "erin"].map(|p| id_token(&issuer, &format!("{p}@acme.com")));
    let acme = Scope::org("acme").unwrap();
    let (b, c, d, e) = (
        ["user:bob@acme.com"],
        ["user:carol@acme.com"],
        ["user:dan@acme.com"],
        ["user:dan@acme.com", "user:erin@acme.com"],
    );

    // Bob's session note, sent twice: the second holds the first whole. One of its turns carol holds too, in her own
    // note. A second note of his whose first version a fact cites; dan's, whose first version erin may read and the
    // second not.
    let first = "xqbobonly what to ship first\n\nxqsharedturn the invoice export runs nightly";
    let second = format!("{first}\n\nxqbobnext and then the retry queue");
    let bobs = note("bob@acme.com", "sess-0001", &[(first, &b), (&second, &b)]);
    let carols = note(
        "carol@acme.com",
        "sess-0002",
        &[(
            "xqsharedturn the invoice export runs nightly\n\ncarol's own turn",
            &c,
        )],
    );
    let cited = note(
        "bob@acme.com",
        "sess-0003",
        &[
            ("xqbobcited a fact came from this", &b),
            ("xqbobcited a fact came from this\n\nmore", &b),
        ],
    );
    let dans = note(
        "dan@acme.com",
        "sess-0004",
        &[
            ("xqdanshared both may read this", &e),
            ("xqdanshared both may read this\n\nmore", &d),
        ],
    );
    let fact = Fact::new("project:billing", "status", "xqbobcited").from_episodes(&[&cited[0]]);
    let all: Vec<Episode> = [&bobs, &carols, &cited, &dans]
        .into_iter()
        .flatten()
        .cloned()
        .collect();
    store.commit(&acme, "test", &all, &[fact]).await.unwrap();
    passages::update(&store, &acme).await.unwrap();
    let (old, new) = (bobs[0].episode_id.clone(), bobs[1].episode_id.clone());
    let before = store.current_episodes(&acme).await.unwrap()[&old].clone();
    eventually!("bob reads his first version", {
        let t = episode(s, &bob, &old).await;
        (t.contains("xqbobonly"), t)
    });

    // The plan prunes only bob's first version: the cited one and the one erin may read stay.
    let plan = memstore::prune::plan(&store, &acme).await.unwrap();
    let planned: Vec<&str> = plan.candidates.iter().map(|c| c.episode.as_str()).collect();
    assert_eq!(planned, [old.as_str()], "{:?}", plan.summary());
    assert_eq!(plan.kept.get("cited_facts"), Some(&1), "{:?}", plan.kept);
    assert_eq!(plan.kept.get("readers_differ"), Some(&1), "{:?}", plan.kept);
    let applied = memstore::prune::apply(&store, &acme, &plan).await.unwrap();
    assert_eq!((applied.records, applied.episodes), (1, 1));
    assert!(applied.rows > 0, "{applied:?}");
    assert_eq!(
        passages::drop_episodes(&store, &acme, std::slice::from_ref(&old))
            .await
            .unwrap(),
        0
    );

    // Served to no one: not by id, not by a search; bob finds its words in his newer version, carol in her own note,
    // erin still reads dan's first version.
    let short = |id: &str| id[..16].to_string();
    for (who, bearer) in [
        ("alice", &alice),
        ("bob", &bob),
        ("carol", &carol),
        ("erin", &erin),
    ] {
        eventually!(format!("{who} reads bob's pruned version"), {
            let t = episode(s, bearer, &old).await;
            (!t.contains("xqbobonly"), t)
        });
        let found = search(s, bearer, "xqbobonly what to ship first").await;
        assert!(
            !found.contains(&short(&old)),
            "{who} found the pruned version: {found}"
        );
    }
    let found = search(s, &bob, "xqbobonly what to ship first").await;
    assert!(found.contains(&short(&new)), "bob lost his note: {found}");
    let found = search(s, &carol, "xqsharedturn invoice export").await;
    assert!(
        found.contains(&short(&carols[0].episode_id)),
        "carol lost her turn: {found}"
    );
    assert!(
        episode(s, &erin, &dans[0].episode_id)
            .await
            .contains("xqdanshared")
    );

    // The decision, for acme's admin: a prune, applied, undoable, naming no words of the memory.
    let listed = admin_op(
        s,
        &alice,
        json!({"op": "dream_decisions", "org": "acme", "kind": "prune"}),
    )
    .await;
    let decisions = listed["decisions"].as_array().unwrap();
    assert_eq!(decisions.len(), 1, "{listed}");
    let decision = &decisions[0];
    assert_eq!(decision["status"], "applied", "{decision}");
    assert_eq!(decision["can_undo"], true, "{decision}");
    assert!(!listed.to_string().contains("xq"), "{listed}");

    // Undone: back exactly as it was, served and searched again, and never pruned again.
    let undone = admin_op(
        s,
        &alice,
        json!({"op": "undo_dream_decision", "org": "acme", "id": decision["id"]}),
    )
    .await;
    assert_eq!(undone["status"], "undone", "{undone}");
    let after = store.current_episodes(&acme).await.unwrap()[&old].clone();
    assert_eq!(
        (
            &after.source,
            &after.acl,
            after.occurred_at,
            &after.about,
            after.index_text,
            &after.document
        ),
        (
            &before.source,
            &before.acl,
            before.occurred_at,
            &before.about,
            before.index_text,
            &before.document
        )
    );
    let body = store
        .episode_bodies(&acme, vec![old.clone()])
        .await
        .unwrap();
    assert_eq!(body[&old], first.as_bytes());
    eventually!("bob reads his first version again", {
        let t = episode(s, &bob, &old).await;
        (t.contains("xqbobonly"), t)
    });
    // (Before a search cites it: what an answer cites is never pruned.)
    let plan = memstore::prune::plan(&store, &acme).await.unwrap();
    assert!(
        plan.candidates.iter().any(|c| c.episode == old),
        "{:?}",
        plan.summary()
    );
    let again = memstore::prune::apply(&store, &acme, &plan).await.unwrap();
    assert_eq!(again.episodes, 0, "an undone prune pruned again");
    passages::update(&store, &acme).await.unwrap();
    let found = search(s, &bob, "xqbobonly what to ship first").await;
    assert!(
        found.contains(&short(&old)),
        "bob doesn't find it again: {found}"
    );

    // The copy undo keeps goes with its person, and with its org.
    let bob2 = note(
        "bob@acme.com",
        "sess-0005",
        &[("xqbobpurge one", &b), ("xqbobpurge one\n\ntwo", &b)],
    );
    let carol2 = note(
        "carol@acme.com",
        "sess-0006",
        &[("xqcarolpurge one", &c), ("xqcarolpurge one\n\ntwo", &c)],
    );
    let both: Vec<Episode> = bob2.iter().chain(&carol2).cloned().collect();
    store.commit(&acme, "test", &both, &[]).await.unwrap();
    let plan = memstore::prune::plan(&store, &acme).await.unwrap();
    let applied = memstore::prune::apply(&store, &acme, &plan).await.unwrap();
    assert_eq!(applied.episodes, 2, "{:?}", plan.summary());
    let (bob_copy, carol_copy) = (bob2[0].episode_id.clone(), carol2[0].episode_id.clone());
    assert_eq!(files_named(dir.path(), &bob_copy).len(), 1);
    assert_eq!(files_named(dir.path(), &carol_copy).len(), 1);
    admin_op(
        s,
        ADMIN_KEY,
        json!({"op": "forget_user", "user": "bob@acme.com", "org": "acme"}),
    )
    .await;
    assert_eq!(files_named(dir.path(), &bob_copy), Vec::<PathBuf>::new());
    assert_eq!(files_with(dir.path(), "xqbobpurge"), Vec::<PathBuf>::new());
    assert_eq!(files_named(dir.path(), &carol_copy).len(), 1);
    admin_op(
        s,
        ADMIN_KEY,
        json!({"op": "delete_org", "org": "acme", "confirm": "acme"}),
    )
    .await;
    assert_eq!(files_named(dir.path(), &carol_copy), Vec::<PathBuf>::new());
    assert_eq!(
        files_with(dir.path(), "xqcarolpurge"),
        Vec::<PathBuf>::new()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prunes_retired_text_stays_after_its_undo_window_closes() {
    if !crate::own_process("dream_prune::a_prunes_retired_text_stays_after_its_undo_window_closes")
    {
        return;
    }
    // No window: a prune can't be undone, and the next sweep closes it; the version stays retired with its text, so a
    // read of an earlier time finds it. SAFETY: alone in its process.
    unsafe { std::env::set_var("AMPUP_MEMORY_TEST", "prune_undo_secs=0") };
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();
    let b = ["user:bob@acme.com"];
    let versions = note(
        "bob@acme.com",
        "sess-0007",
        &[("xqexpired one", &b), ("xqexpired one\n\ntwo", &b)],
    );
    store.commit(&scope, "test", &versions, &[]).await.unwrap();
    let old = versions[0].episode_id.clone();
    let plan = memstore::prune::plan(&store, &scope).await.unwrap();
    let applied = memstore::prune::apply(&store, &scope, &plan).await.unwrap();
    assert_eq!(applied.episodes, 1, "{:?}", plan.summary());
    assert_eq!(files_named(dir.path(), &old).len(), 1);

    assert_eq!(memstore::prune::expire(&store, &scope).await.unwrap(), 1);
    assert_eq!(
        files_named(dir.path(), &old).len(),
        1,
        "its text was deleted"
    );
    // Still served to no one, and nothing left to close.
    let vis = store.visibility(&scope, MAIN).await.unwrap();
    assert!(!vis.can_see_episode(&old, &Principal::new("bob@acme.com", &[])));
    assert_eq!(memstore::prune::expire(&store, &scope).await.unwrap(), 0);
}

/// The rows of `id` the passage index holds (its chunks), whoever may read them.
async fn indexed(store: &Store, scope: &Scope, id: &str) -> Vec<i32> {
    let t = passages::text_rows(store, scope).await.unwrap();
    t.rows
        .iter()
        .filter(|r| t.episodes[r.episode as usize].id == id)
        .map(|r| r.chunk)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_kept_copy_stands_in_only_for_its_own_readers_and_goes_with_its_source() {
    if !crate::own_process(
        "dream_prune::a_kept_copy_stands_in_only_for_its_own_readers_and_goes_with_its_source",
    ) {
        return;
    }
    let (dir, store, s, issuer) = serve_acme().await;
    let s = s.as_str();
    let [alice, bob, carol] =
        ["alice", "bob", "carol"].map(|p| id_token(&issuer, &format!("{p}@acme.com")));
    let acme = Scope::org("acme").unwrap();
    let (b, c) = (["user:bob@acme.com"], ["user:carol@acme.com"]);

    // One skill's text copied whole into two of bob's sessions and one of carol's; another copied into two of bob's.
    let skill = "xqcopiedskill when a checkout fails, trace it to the flag change that caused it";
    let other = "xqcopiedother convert the reported time to UTC before reading any metric";
    // Each its own episode, as a source's write is (the same words from two sources are two episodes).
    let one = |person: &str, session: &str, body: &str, acl: &[&str], at: i64| {
        let source = format!("mcp:remember_memory:{person}:claude-code:billing:{session}");
        let mut e = Episode::sourced(&source, body.as_bytes(), acl);
        e.occurred_at = at;
        e
    };
    let t0 = 1_700_000_000_000_000;
    let copy = one("bob@acme.com", "sess-0201", skill, &b, t0);
    let kept = one("bob@acme.com", "sess-0202", skill, &b, t0 + 1_000_000);
    let carols = one("carol@acme.com", "sess-0203", skill, &c, t0 + 2_000_000);
    let doomed = one("bob@acme.com", "sess-0204", other, &b, t0);
    let other_kept = one("bob@acme.com", "sess-0205", other, &b, t0 + 1_000_000);
    let all = [&copy, &kept, &carols, &doomed, &other_kept].map(|e| (*e).clone());
    store.commit(&acme, "test", &all, &[]).await.unwrap();
    passages::update(&store, &acme).await.unwrap();
    let short = |id: &str| id[..16].to_string();

    // Bob's older copies go, each held by his newer one; carol's copy is read by someone else, so it stands for no
    // one but her and stays.
    let plan = memstore::prune::plan(&store, &acme).await.unwrap();
    let mut planned: Vec<(&str, &str)> = plan
        .copies
        .iter()
        .map(|c| (c.episode.as_str(), c.held_by.as_str()))
        .collect();
    planned.sort();
    let mut want = vec![
        (copy.episode_id.as_str(), kept.episode_id.as_str()),
        (doomed.episode_id.as_str(), other_kept.episode_id.as_str()),
    ];
    want.sort();
    assert_eq!(planned, want, "{}", plan.summary());
    let applied = memstore::prune::apply(&store, &acme, &plan).await.unwrap();
    assert_eq!(
        (applied.copy_records, applied.copies),
        (1, 2),
        "{applied:?}"
    );
    assert_eq!(
        indexed(&store, &acme, &copy.episode_id).await,
        Vec::<i32>::new()
    );

    // No one finds through the kept copy what they couldn't read: carol finds her own, alice none, bob his kept one.
    eventually!("carol finds her copy", {
        let found = search(s, &carol, "xqcopiedskill checkout flag change").await;
        (found.contains(&short(&carols.episode_id)), found)
    });
    let found = search(s, &carol, "xqcopiedskill checkout flag change").await;
    for id in [&copy.episode_id, &kept.episode_id] {
        assert!(
            !found.contains(&short(id)),
            "carol found bob's copy: {found}"
        );
    }
    let found = search(s, &alice, "xqcopiedskill checkout flag change").await;
    for id in [&copy.episode_id, &kept.episode_id, &carols.episode_id] {
        assert!(
            !found.contains(&short(id)),
            "alice found a copy she can't read: {found}"
        );
    }
    let found = search(s, &bob, "xqcopiedskill checkout flag change").await;
    assert!(
        found.contains(&short(&kept.episode_id)),
        "bob lost the skill: {found}"
    );
    assert!(
        !found.contains(&short(&carols.episode_id)),
        "bob found carol's copy: {found}"
    );
    // The pruned copy is whole for its reader: only search stopped serving it twice.
    assert!(
        episode(s, &bob, &copy.episode_id)
            .await
            .contains("xqcopiedskill")
    );

    // Bob forgets the copy kept: no one finds it any more, and the next pass gives his other copy its row back, from
    // its own text, for him alone.
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &bob,
        "forget_memory",
        json!({"episode_id": kept.episode_id}),
    )
    .await;
    assert!(!tool_text(&raw).1, "{raw}");
    eventually!("the forgotten copy leaves bob's search", {
        let found = search(s, &bob, "xqcopiedskill checkout flag change").await;
        (!found.contains(&short(&kept.episode_id)), found)
    });
    let plan = memstore::prune::plan(&store, &acme).await.unwrap();
    assert_eq!(plan.restore.len(), 1, "{}", plan.summary());
    assert!(plan.copies.is_empty(), "{}", plan.summary());
    let applied = memstore::prune::apply(&store, &acme, &plan).await.unwrap();
    assert_eq!(applied.restored, 1, "{applied:?}");
    assert_eq!(indexed(&store, &acme, &copy.episode_id).await, vec![0]);
    // Written again whole, it stays: an update writing its file again keeps it.
    passages::update(&store, &acme).await.unwrap();
    eventually!("bob finds the skill through his other copy", {
        let found = search(s, &bob, "xqcopiedskill checkout flag change").await;
        (
            found.contains(&short(&copy.episode_id)) && !found.contains(&short(&kept.episode_id)),
            found,
        )
    });
    for (who, bearer) in [("carol", &carol), ("alice", &alice)] {
        let found = search(s, bearer, "xqcopiedskill checkout flag change").await;
        for id in [&copy.episode_id, &kept.episode_id] {
            assert!(
                !found.contains(&short(id)),
                "{who} found bob's copy: {found}"
            );
        }
    }

    // Bob forgets a copy the prune took out; undoing the prune then brings none of it back.
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &bob,
        "forget_memory",
        json!({"episode_id": doomed.episode_id}),
    )
    .await;
    assert!(!tool_text(&raw).1, "{raw}");
    let listed = admin_op(
        s,
        &alice,
        json!({"op": "dream_decisions", "org": "acme", "kind": "prune"}),
    )
    .await;
    let decisions = listed["decisions"].as_array().unwrap();
    assert_eq!(decisions.len(), 1, "{listed}");
    assert!(!listed.to_string().contains("xqcopied"), "{listed}");
    let undone = admin_op(
        s,
        &alice,
        json!({"op": "undo_dream_decision", "org": "acme", "id": decisions[0]["id"]}),
    )
    .await;
    assert_eq!(undone["status"], "undone", "{undone}");
    assert_eq!(
        indexed(&store, &acme, &doomed.episode_id).await,
        Vec::<i32>::new()
    );
    passages::update(&store, &acme).await.unwrap();
    let plan = memstore::prune::plan(&store, &acme).await.unwrap();
    assert!(
        plan.restore.is_empty() && plan.copies.is_empty(),
        "{}",
        plan.summary()
    );
    assert_eq!(
        indexed(&store, &acme, &doomed.episode_id).await,
        Vec::<i32>::new()
    );
    let found = search(s, &bob, "xqcopiedother reported time UTC metric").await;
    assert!(
        !found.contains(&short(&doomed.episode_id)),
        "a forgotten copy came back: {found}"
    );
    assert!(
        found.contains(&short(&other_kept.episode_id)),
        "bob lost the other text: {found}"
    );

    // Forgetting bob deletes his copies' text, the rows written back among them, from every file.
    assert!(!files_with(dir.path(), "xqcopiedother").is_empty());
    admin_op(
        s,
        ADMIN_KEY,
        json!({"op": "forget_user", "user": "bob@acme.com", "org": "acme"}),
    )
    .await;
    assert_eq!(
        files_with(dir.path(), "xqcopiedother"),
        Vec::<PathBuf>::new()
    );
    for id in [
        &copy.episode_id,
        &kept.episode_id,
        &doomed.episode_id,
        &other_kept.episode_id,
    ] {
        assert!(
            indexed(&store, &acme, id).await.is_empty(),
            "a row of bob's outlived him"
        );
    }
    let found = search(s, &carol, "xqcopiedskill checkout flag change").await;
    assert!(
        found.contains(&short(&carols.episode_id)),
        "carol lost her copy: {found}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_kept_repeat_stands_in_only_for_its_own_readers_and_goes_with_its_episode() {
    if !crate::own_process(
        "dream_prune::a_kept_repeat_stands_in_only_for_its_own_readers_and_goes_with_its_episode",
    ) {
        return;
    }
    // The repeat is a chunk each send shares: indexed whole, no two sends hold the same text. Chunking is
    // deprecated but still what a deployment pinned to `AMPUP_MEMORY_CHUNKING=on` prunes. SAFETY: alone in its process.
    unsafe { std::env::set_var("AMPUP_MEMORY_CHUNKING", "on") };
    let (dir, store, s, issuer) = serve_acme().await;
    let s = s.as_str();
    let [alice, bob, carol] =
        ["alice", "bob", "carol"].map(|p| id_token(&issuer, &format!("{p}@acme.com")));
    let acme = Scope::org("acme").unwrap();
    let (b, bc) = (
        ["user:bob@acme.com"],
        ["user:bob@acme.com", "user:carol@acme.com"],
    );

    // Bob's runbook note re-sent whole as it grows: each send its own episode of one source, its first passage (the
    // part that didn't change) the same words each time. One send he shared with carol too. A second runbook of his,
    // sent twice.
    let shared = format!(
        "xqrepeatrunbook {}",
        "the invoice export runs nightly and retries the failed rows ".repeat(23)
    );
    let other = format!(
        "xqrepeatother {}",
        "convert the reported time to UTC before reading any metric ".repeat(23)
    );
    let send = |source: &str, head: &str, tail: &str, acl: &[&str], at: i64| {
        let body = format!("{head}\n\n{tail} {}", "and then some more steps ".repeat(8));
        let mut e = Episode::sourced(source, body.as_bytes(), acl);
        e.occurred_at = at;
        e
    };
    let (runbook, runbook2) = (
        "mcp:remember_memory:bob@acme.com:notes:billing-runbook",
        "mcp:remember_memory:bob@acme.com:notes:metrics-runbook",
    );
    let t0 = 1_700_000_000_000_000;
    let first = send(runbook, &shared, "xqrepbobfirst", &b, t0);
    let kept = send(runbook, &shared, "xqrepbobsecond", &b, t0 + 1_000_000);
    let carols = send(runbook, &shared, "xqrepcarols", &bc, t0 + 2_000_000);
    let doomed = send(runbook2, &other, "xqrepdoomed", &b, t0);
    let other_kept = send(runbook2, &other, "xqrepotherkept", &b, t0 + 1_000_000);
    let all = [&first, &kept, &carols, &doomed, &other_kept].map(|e| (*e).clone());
    store.commit(&acme, "test", &all, &[]).await.unwrap();
    passages::update(&store, &acme).await.unwrap();
    let short = |id: &str| id[..16].to_string();
    let chunks = async |id: &str| {
        let mut c = indexed(&store, &acme, id).await;
        c.sort();
        c
    };
    assert_eq!(chunks(&first.episode_id).await, vec![0, 1]);

    // Bob's older sends lose their repeated passage, held by his newer one; the send carol reads too is read by
    // other people, so it stands for no one but them and keeps its own.
    let plan = memstore::prune::plan(&store, &acme).await.unwrap();
    let mut planned: Vec<(&str, i32, &str, &str)> = plan
        .copies
        .iter()
        .map(|c| (c.episode.as_str(), c.chunk, c.held_by.as_str(), c.class))
        .collect();
    planned.sort();
    let mut want = vec![
        (
            first.episode_id.as_str(),
            0,
            kept.episode_id.as_str(),
            memstore::prune::REPEATED,
        ),
        (
            doomed.episode_id.as_str(),
            0,
            other_kept.episode_id.as_str(),
            memstore::prune::REPEATED,
        ),
    ];
    want.sort();
    assert_eq!(planned, want, "{}", plan.summary());
    let applied = memstore::prune::apply(&store, &acme, &plan).await.unwrap();
    assert_eq!(
        applied.by_class.get(memstore::prune::REPEATED),
        Some(&(1, 2, 2)),
        "{applied:?}"
    );
    assert_eq!(chunks(&first.episode_id).await, vec![1]);
    // An update writing the scope's files leaves it out.
    passages::update(&store, &acme).await.unwrap();
    assert_eq!(chunks(&first.episode_id).await, vec![1]);

    // No one finds through the kept repeat what they couldn't read.
    eventually!("carol finds her send", {
        let found = search(s, &carol, "xqrepeatrunbook invoice export nightly").await;
        (found.contains(&short(&carols.episode_id)), found)
    });
    let found = search(s, &carol, "xqrepeatrunbook invoice export nightly").await;
    for id in [&first.episode_id, &kept.episode_id] {
        assert!(
            !found.contains(&short(id)),
            "carol found bob's send: {found}"
        );
    }
    let found = search(s, &alice, "xqrepeatrunbook invoice export nightly").await;
    for id in [&first.episode_id, &kept.episode_id, &carols.episode_id] {
        assert!(
            !found.contains(&short(id)),
            "alice found a send she can't read: {found}"
        );
    }
    let found = search(s, &bob, "xqrepeatrunbook invoice export nightly").await;
    assert!(
        found.contains(&short(&kept.episode_id)),
        "bob lost the runbook: {found}"
    );
    // The decision, for acme's admin: counts only, no words of the memory.
    let listed = admin_op(
        s,
        &alice,
        json!({"op": "dream_decisions", "org": "acme", "kind": "prune"}),
    )
    .await;
    assert!(!listed.to_string().contains("xqrep"), "{listed}");

    // The kept send deleted at its source: no one finds it, and the next pass gives bob's older send its passage
    // back, from its own text, for him alone.
    let retract = |id: String| async move {
        let (status, body) = post(
            &format!("{s}/retract?org=acme"),
            ADMIN_KEY,
            &json!({"episode_id": id}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
    };
    retract(kept.episode_id.clone()).await;
    eventually!("the deleted send leaves bob's search", {
        let found = search(s, &bob, "xqrepeatrunbook invoice export nightly").await;
        (!found.contains(&short(&kept.episode_id)), found)
    });
    let plan = memstore::prune::plan(&store, &acme).await.unwrap();
    assert_eq!(plan.restore.len(), 1, "{}", plan.summary());
    assert!(plan.copies.is_empty(), "{}", plan.summary());
    let applied = memstore::prune::apply(&store, &acme, &plan).await.unwrap();
    assert_eq!(applied.restored, 1, "{applied:?}");
    assert_eq!(chunks(&first.episode_id).await, vec![0, 1]);
    eventually!("bob finds the runbook through his older send", {
        let found = search(s, &bob, "xqrepeatrunbook invoice export nightly").await;
        (
            found.contains(&short(&first.episode_id)) && !found.contains(&short(&kept.episode_id)),
            found,
        )
    });
    for (who, bearer) in [("carol", &carol), ("alice", &alice)] {
        let found = search(s, bearer, "xqrepeatrunbook invoice export nightly").await;
        assert!(
            !found.contains(&short(&first.episode_id)),
            "{who} found bob's send: {found}"
        );
    }

    // A pruned send deleted at its source, then the prune undone: none of it comes back.
    retract(doomed.episode_id.clone()).await;
    let listed = admin_op(
        s,
        &alice,
        json!({"op": "dream_decisions", "org": "acme", "kind": "prune"}),
    )
    .await;
    let decisions = listed["decisions"].as_array().unwrap();
    assert_eq!(decisions.len(), 1, "{listed}");
    let undone = admin_op(
        s,
        &alice,
        json!({"op": "undo_dream_decision", "org": "acme", "id": decisions[0]["id"]}),
    )
    .await;
    assert_eq!(undone["status"], "undone", "{undone}");
    // (Its own passage stays where a delete leaves it, served to no one; the one the prune took out stays out.)
    assert!(
        !chunks(&doomed.episode_id).await.contains(&0),
        "an undo wrote a deleted send's passage back"
    );
    passages::update(&store, &acme).await.unwrap();
    let plan = memstore::prune::plan(&store, &acme).await.unwrap();
    assert!(
        plan.restore.is_empty() && plan.copies.is_empty(),
        "{}",
        plan.summary()
    );
    let found = search(s, &bob, "xqrepeatother reported time UTC metric").await;
    assert!(
        !found.contains(&short(&doomed.episode_id)),
        "a deleted send came back: {found}"
    );
    assert!(
        found.contains(&short(&other_kept.episode_id)),
        "bob lost the other runbook: {found}"
    );

    // Forgetting bob deletes his sends' text, the passage written back among it, from every file.
    admin_op(
        s,
        ADMIN_KEY,
        json!({"op": "forget_user", "user": "bob@acme.com", "org": "acme"}),
    )
    .await;
    for tag in [
        "xqrepeatrunbook",
        "xqrepeatother",
        "xqrepbobfirst",
        "xqrepbobsecond",
    ] {
        assert_eq!(files_with(dir.path(), tag), Vec::<PathBuf>::new(), "{tag}");
    }
    for id in [
        &first.episode_id,
        &kept.episode_id,
        &carols.episode_id,
        &doomed.episode_id,
        &other_kept.episode_id,
    ] {
        assert!(
            indexed(&store, &acme, id).await.is_empty(),
            "a row of bob's outlived him"
        );
    }
    let found = search(s, &carol, "xqrepeatrunbook invoice export nightly").await;
    assert!(
        !found.contains(&short(&carols.episode_id)),
        "carol still finds bob's forgotten send: {found}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_older_versions_pruned_passage_stays_hidden_from_everyone_and_goes_with_its_version() {
    if !crate::own_process(
        "dream_prune::an_older_versions_pruned_passage_stays_hidden_from_everyone_and_goes_with_its_version",
    ) {
        return;
    }
    // The passage an older version loses is a chunk its newer version shares: indexed whole, the versions hold no
    // text in common. Chunking is deprecated but still what a deployment pinned to `AMPUP_MEMORY_CHUNKING=on`
    // prunes. SAFETY: alone in its process.
    unsafe { std::env::set_var("AMPUP_MEMORY_CHUNKING", "on") };
    let (dir, store, s, issuer) = serve_acme().await;
    let s = s.as_str();
    let [alice, bob, carol] =
        ["alice", "bob", "carol"].map(|p| id_token(&issuer, &format!("{p}@acme.com")));
    let acme = Scope::org("acme").unwrap();
    let (b, bc) = (
        ["user:bob@acme.com"],
        ["user:bob@acme.com", "user:carol@acme.com"],
    );

    // Three of bob's documents, each kept in two versions whose first passage (the part that didn't change) is the
    // same words. The handbook's and the checklist's versions are read by bob alone; the playbook's first version
    // carol reads too, the second bob alone, so carol is still shown the first.
    let head = |tag: &str| {
        format!(
            "{tag} {}",
            "the invoice export runs nightly and retries the failed rows ".repeat(23)
        )
    };
    let version = |doc: &str, head: &str, tail: &str, acl: &[&str], at: i64| {
        let body = format!("{head}\n\n{tail} {}", "and then some more steps ".repeat(8));
        let source = format!("mcp:remember_memory:bob@acme.com:notes:{doc}");
        let mut e = Episode::sourced(&source, body.as_bytes(), acl).version_of(doc);
        e.occurred_at = at;
        e
    };
    let t0 = 1_700_000_000_000_000;
    let (hb, pb, cl) = (
        head("xqolderhandbook"),
        head("xqolderplaybook"),
        head("xqolderchecklist"),
    );
    let old = version("handbook", &hb, "xqhandbookfirst", &b, t0);
    let new = version("handbook", &hb, "xqhandbooksecond", &b, t0 + 1_000_000);
    let shared = version("playbook", &pb, "xqplaybookshared", &bc, t0);
    let narrowed = version("playbook", &pb, "xqplaybookbobs", &b, t0 + 1_000_000);
    let doomed = version("checklist", &cl, "xqchecklistfirst", &b, t0);
    let checklist = version("checklist", &cl, "xqchecklistsecond", &b, t0 + 1_000_000);
    let all = [&old, &new, &shared, &narrowed, &doomed, &checklist].map(|e| (*e).clone());
    store.commit(&acme, "test", &all, &[]).await.unwrap();
    passages::update(&store, &acme).await.unwrap();
    let short = |id: &str| id[..16].to_string();
    let chunks = async |id: &str| {
        let mut c = indexed(&store, &acme, id).await;
        c.sort();
        c
    };

    // The handbook's and the checklist's older versions lose the passage their newer versions hold; the playbook's
    // first version is still shown to carol, so it keeps its own.
    let plan = memstore::prune::plan(&store, &acme).await.unwrap();
    let mut planned: Vec<(&str, i32, &str, &str)> = plan
        .copies
        .iter()
        .map(|c| (c.episode.as_str(), c.chunk, c.held_by.as_str(), c.class))
        .collect();
    planned.sort();
    let mut want = vec![
        (
            old.episode_id.as_str(),
            0,
            new.episode_id.as_str(),
            memstore::prune::OLDER,
        ),
        (
            doomed.episode_id.as_str(),
            0,
            checklist.episode_id.as_str(),
            memstore::prune::OLDER,
        ),
    ];
    want.sort();
    assert_eq!(planned, want, "{}", plan.summary());
    let applied = memstore::prune::apply(&store, &acme, &plan).await.unwrap();
    assert_eq!(
        applied.by_class.get(memstore::prune::OLDER),
        Some(&(1, 2, 2)),
        "{applied:?}"
    );
    assert_eq!(chunks(&old.episode_id).await, vec![1]);
    passages::update(&store, &acme).await.unwrap();
    assert_eq!(chunks(&old.episode_id).await, vec![1]);

    // No one is shown what they couldn't read: carol the playbook's first version only, alice nothing, bob the newest
    // versions.
    eventually!("carol finds the playbook she reads", {
        let found = search(s, &carol, "xqolderplaybook invoice export nightly").await;
        (found.contains(&short(&shared.episode_id)), found)
    });
    for q in [
        "xqolderhandbook invoice export nightly",
        "xqolderplaybook invoice export nightly",
    ] {
        let found = search(s, &carol, q).await;
        for id in [&old.episode_id, &new.episode_id, &narrowed.episode_id] {
            assert!(!found.contains(&short(id)), "carol found {id}: {found}");
        }
        let found = search(s, &alice, q).await;
        for id in [&old, &new, &shared, &narrowed].map(|e| &e.episode_id) {
            assert!(!found.contains(&short(id)), "alice found {id}: {found}");
        }
    }
    let found = search(s, &bob, "xqolderhandbook invoice export nightly").await;
    assert!(
        found.contains(&short(&new.episode_id)) && !found.contains(&short(&old.episode_id)),
        "bob: {found}"
    );
    let listed = admin_op(
        s,
        &alice,
        json!({"op": "dream_decisions", "org": "acme", "kind": "prune"}),
    )
    .await;
    assert!(!listed.to_string().contains("xqolder"), "{listed}");

    // The newer handbook deleted at its source: the older one is bob's newest again, and the next pass gives it its
    // passage back, for him alone.
    let (status, body) = post(
        &format!("{s}/retract?org=acme"),
        ADMIN_KEY,
        &json!({"episode_id": new.episode_id}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let plan = memstore::prune::plan(&store, &acme).await.unwrap();
    let back: Vec<(&str, i32)> = plan
        .restore
        .iter()
        .map(|r| (r.episode.as_str(), r.chunk))
        .collect();
    assert_eq!(back, [(old.episode_id.as_str(), 0)], "{}", plan.summary());
    assert!(plan.copies.is_empty(), "{}", plan.summary());
    let applied = memstore::prune::apply(&store, &acme, &plan).await.unwrap();
    assert_eq!(applied.restored, 1, "{applied:?}");
    assert_eq!(chunks(&old.episode_id).await, vec![0, 1]);
    eventually!("bob finds the handbook's older version", {
        let found = search(s, &bob, "xqolderhandbook invoice export nightly").await;
        (found.contains(&short(&old.episode_id)), found)
    });
    for bearer in [&carol, &alice] {
        let found = search(s, bearer, "xqolderhandbook invoice export nightly").await;
        assert!(!found.contains(&short(&old.episode_id)), "{found}");
    }

    // Bob forgets the checklist's pruned version, then the prune is undone: none of it comes back.
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &bob,
        "forget_memory",
        json!({"episode_id": doomed.episode_id}),
    )
    .await;
    assert!(!tool_text(&raw).1, "{raw}");
    let listed = admin_op(
        s,
        &alice,
        json!({"op": "dream_decisions", "org": "acme", "kind": "prune"}),
    )
    .await;
    let decisions = listed["decisions"].as_array().unwrap();
    assert_eq!(decisions.len(), 1, "{listed}");
    let undone = admin_op(
        s,
        &alice,
        json!({"op": "undo_dream_decision", "org": "acme", "id": decisions[0]["id"]}),
    )
    .await;
    assert_eq!(undone["status"], "undone", "{undone}");
    // (Its own passage stays where a forget leaves it, served to no one; the one the prune took out stays out.)
    assert!(
        !chunks(&doomed.episode_id).await.contains(&0),
        "an undo wrote a forgotten version's passage back"
    );
    passages::update(&store, &acme).await.unwrap();
    let plan = memstore::prune::plan(&store, &acme).await.unwrap();
    assert!(
        plan.restore.is_empty() && plan.copies.is_empty(),
        "{}",
        plan.summary()
    );
    assert!(!chunks(&doomed.episode_id).await.contains(&0));
    let found = search(s, &bob, "xqolderchecklist invoice export nightly").await;
    assert!(
        !found.contains(&short(&doomed.episode_id)),
        "a forgotten version came back: {found}"
    );
    assert!(
        found.contains(&short(&checklist.episode_id)),
        "bob lost the checklist: {found}"
    );

    // Forgetting bob deletes every version's text, the passage written back among it, from every file.
    admin_op(
        s,
        ADMIN_KEY,
        json!({"op": "forget_user", "user": "bob@acme.com", "org": "acme"}),
    )
    .await;
    for tag in ["xqolderhandbook", "xqolderplaybook", "xqolderchecklist"] {
        assert_eq!(files_with(dir.path(), tag), Vec::<PathBuf>::new(), "{tag}");
    }
    for e in &all {
        assert!(
            indexed(&store, &acme, &e.episode_id).await.is_empty(),
            "a row of bob's outlived him"
        );
    }
}

/// A newer version retiring its older ones (`Store::supersede`: a connector sending a thread or a pull request
/// again) is made from main's last state rather than built in full. Whatever it makes, no reader may be served a
/// retired version afterwards: not its body, a fact only it supports, a passage of it, nor a count of it. Random
/// rounds of versions written by this store or by another on the same catalog (whose new version and retirement
/// land in one step here), retirements that leave a reader without a newer version, versions written again,
/// deletes, releases, unrelated notes and readers changed (some read once their rows are written and before their
/// commit lands), each checked against a model of what every reader may read. The debug
/// build's visibility oracle compares every state made from the last one with a full build of the same tables and
/// fails the read on any difference; the rounds that must be made so are checked to be, and those that must be
/// built in full to be. `AMPUP_MEMORY_TEST_SEED` replays a seed the failure printed.
/// A team purged by another server and made again under its name is a new, empty team to this one: nothing of the
/// old team's memory is read from the state this server held of it. The ledger keeps the old team's rows until its
/// next compaction, so the tables read hold nothing the state held but those rows, and no batch it didn't.
#[tokio::test(flavor = "multi_thread")]
async fn a_purged_teams_memory_is_not_read_once_the_team_is_made_again() {
    use memstore::{Episode, MAIN, Principal, Scope, Store};
    let dir = tempfile::tempdir().unwrap();
    let catalog = memstore::platform::local_dir(dir.path()).await.unwrap();
    let store = Store::new(catalog.clone());
    let other = Store::new(catalog);
    let team = Scope::team("xqshrink", "xqteam").unwrap();
    store.ensure_scope(&team).await.unwrap();
    let alice = Principal::new("alice", &[]);
    let gone = Episode::new("note:xqgone", b"xqgone goes with its team", &["user:alice"]);
    store
        .commit(&team, "agent", std::slice::from_ref(&gone), &[])
        .await
        .unwrap();
    store.fresh_visibility(&team, MAIN).await.unwrap();
    let session = store.pin(&team, MAIN).await.unwrap();
    assert!(session.can_read_episode(&gone.episode_id, &alice));
    memstore::offboard::purge_team_memory(&other, "xqshrink", "xqteam")
        .await
        .unwrap();
    other.ensure_scope(&team).await.unwrap();
    store.fresh_visibility(&team, MAIN).await.unwrap();
    let session = store.pin(&team, MAIN).await.unwrap();
    assert!(
        !session.can_read_episode(&gone.episode_id, &alice),
        "a purged team's episode is still read"
    );
    assert_eq!(
        session
            .vis()
            .episode_type_counts(&alice)
            .values()
            .sum::<usize>(),
        0
    );
}

mod retired_states {
    use std::collections::{BTreeMap, BTreeSet};

    use memstore::search::passages::{self, PassageFilter};
    use memstore::{AclTarget, Episode, Fact, MAIN, Principal, Scope, Store};
    use rand::rngs::StdRng;
    use rand::seq::SliceRandom;
    use rand::{Rng, SeedableRng};

    enum Expect {
        Made,
        Lost,
        /// Made from the last state, and counting a loss.
        MadeLost,
    }

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Held {
        Current,
        Retired,
        Released,
        Deleted,
    }

    struct Version {
        source: String,
        tag: String,
        predicate: String,
        acl: Vec<String>,
        held: Held,
        episode: Episode,
        fact: Fact,
    }

    /// The ACLs a version is written under, widest last.
    const ACLS: [&[&str]; 4] = [
        &["user:alice"],
        &["group:team"],
        &["group:team", "user:bob"],
        &["group:team", "user:alice", "user:bob"],
    ];

    fn grants(acl: &[String], who: &str) -> bool {
        acl.iter().any(|a| match who {
            "alice" => a == "user:alice" || a == "group:team",
            "bob" => a == "user:bob",
            _ => a == "group:team",
        })
    }

    /// A new version of thread `k`, the `n`th written, with a fact only it supports.
    fn new_version(n: &mut usize, k: usize, acl: &[&str], versions: &mut Vec<Version>) -> usize {
        *n += 1;
        let n = *n;
        let source = format!("slack:thread:xq{k}");
        let tag = format!("xqtag{k}v{n}");
        let episode = Episode::new(
            &source,
            format!("{tag} the thread as of version {n}").as_bytes(),
            acl,
        );
        let predicate = format!("said{n}");
        let fact =
            Fact::new(&format!("thread:xq{k}"), &predicate, "yes").from_episodes(&[&episode]);
        versions.push(Version {
            source,
            tag,
            predicate,
            acl: acl.iter().map(|a| a.to_string()).collect(),
            held: Held::Current,
            episode,
            fact,
        });
        versions.len() - 1
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_retired_version_is_served_to_no_one_whether_its_state_was_made_or_built() {
        // Fixed seeds, so a run is the same everywhere; `AMPUP_MEMORY_TEST_SEED` runs another. Of every op, and then
        // of those on notes and readers.
        let seeds: Vec<(u64, usize)> = match std::env::var("AMPUP_MEMORY_TEST_SEED") {
            Ok(s) => {
                let seed = s.parse().expect("AMPUP_MEMORY_TEST_SEED: a number");
                vec![(seed, 0), (seed, NOTES)]
            }
            Err(_) => vec![(1, 0), (2, 0), (6, 0), (4, NOTES), (5, NOTES)],
        };
        for (seed, from) in seeds {
            rounds(seed, from).await;
        }
    }

    /// Changes the readers of `target` from `from` to `to` on `late`, and reads on `store` once the rows are written and
    /// before their commit lands: no reader sees them yet, and they are no reason to build in full. The state read then,
    /// and what the change answered.
    #[allow(clippy::too_many_arguments)]
    async fn read_ahead(
        store: &Store,
        (late, hold): (&Store, &impl Fn() -> crate::offboarding::Pause),
        scope: &Scope,
        target: AclTarget,
        from: &[String],
        to: &[String],
        readers: &[(&str, Principal)],
        at: &str,
    ) -> (std::sync::Arc<memstore::Vis>, anyhow::Result<usize>) {
        let AclTarget::Episode(id) = target.clone() else {
            panic!("{at}: one episode")
        };
        // Whatever the last round left unread is read first.
        store.fresh_visibility(scope, MAIN).await.unwrap();
        let before = store.fresh_visibility(scope, MAIN).await.unwrap();
        let (there, land) = hold();
        let mut sent = tokio::spawn({
            let (late, scope, to) = (late.clone(), scope.clone(), to.to_vec());
            async move { late.change_acl(&scope, "connector", &target, &to).await }
        });
        // One refused for its facts' owners leaves its rows with no commit.
        let refused = tokio::select! {
            _ = there => None,
            r = &mut sent => Some(r.unwrap()),
        };
        store.invalidate(&scope.namespace(), memstore::EPISODES);
        let vis = store.fresh_visibility(scope, MAIN).await.unwrap();
        assert!(
            vis.full_build_at() == before.full_build_at() && vis.removals == before.removals,
            "{at}: built in full for a row whose commit hasn't landed"
        );
        let session = store.pin(scope, MAIN).await.unwrap();
        for (name, who) in readers {
            assert_eq!(
                session.can_read_episode(&id, who),
                grants(from, name),
                "{at}: {name} reads a row whose commit hasn't landed"
            );
        }
        let answered = match refused {
            Some(r) => r,
            None => {
                land.send(()).unwrap();
                sent.await.unwrap()
            }
        };
        (vis, answered)
    }

    /// The first of the ops on notes and on readers alone: the others before it write, retire and delete versions.
    const NOTES: usize = 9;

    /// Forty random rounds from `seed`, of the ops from `from` on.
    async fn rounds(seed: u64, from: usize) {
        eprintln!("retired versions seed {seed} (AMPUP_MEMORY_TEST_SEED replays it)");
        let mut rng = StdRng::seed_from_u64(seed);
        let dir = tempfile::tempdir().unwrap();
        let catalog = memstore::platform::local_dir(dir.path()).await.unwrap();
        let store = Store::new(catalog.clone())
            .with_index_base(dir.path().join("index").display().to_string());
        // Another server on the same catalog: what it writes reaches this store's state in one step.
        let other = Store::new(catalog.clone());
        // A third, whose commits wait between their rows and their ledger row.
        let (late, hold) = crate::offboarding::commits_late(&catalog);
        let scope = Scope::org("xqretire").unwrap();
        store.ensure_scope(&scope).await.unwrap();
        let readers: Vec<(&str, Principal)> = vec![
            ("alice", Principal::new("alice", &["team"])),
            ("bob", Principal::new("bob", &[])),
            ("carol", Principal::new("carol", &["team"])),
        ];
        let mut versions: Vec<Version> = vec![];
        let mut notes: Vec<(String, Vec<String>, Episode)> = vec![];
        let mut n = 0usize;
        // Three threads, each with a first version.
        for k in 0..3 {
            let acl = ACLS[rng.gen_range(1..ACLS.len())];
            let v = new_version(&mut n, k, acl, &mut versions);
            store
                .commit(
                    &scope,
                    "connector",
                    std::slice::from_ref(&versions[v].episode),
                    std::slice::from_ref(&versions[v].fact),
                )
                .await
                .unwrap();
        }
        passages::update(&store, &scope).await.unwrap();
        let first = store.fresh_visibility(&scope, MAIN).await.unwrap();
        let (mut full_at, mut removals) = (first.full_build_at(), first.removals);
        // The losses told of the scope (by either store: they share this process), and whether the last round's
        // op went unread: the state read next is made over it and the next op at once.
        let mut told = memstore::losses_told(&scope.namespace());
        let mut unread = false;
        let (mut made, mut lost, mut reacled, mut ahead) = (0, 0, 0, 0);
        for round in 0..40 {
            let k = rng.gen_range(0..3);
            let source = format!("slack:thread:xq{k}");
            let writer = match rng.gen_bool(0.5) {
                true => &store,
                false => &other,
            };
            let op = rng.gen_range(from..14);
            // What this round's state must be: made from the last one with no full build since (`Made`), or built
            // in full and counting a loss (`Lost`); `None`: either.
            let expect: Option<Expect>;
            let what: String;
            match op {
                // A newer version every reader of the current ones reads, retiring them.
                0..=5 => {
                    let narrower = op == 5;
                    let readers_now: BTreeSet<String> = versions
                        .iter()
                        .filter(|v| v.source == source && v.held == Held::Current)
                        .flat_map(|v| v.acl.clone())
                        .collect();
                    let acl: Vec<&str> = match narrower {
                        // Narrower than some current version: that version's readers lose it, a loss a build counts.
                        true => vec!["user:carol-only"],
                        false => {
                            let mut a: BTreeSet<&str> =
                                readers_now.iter().map(String::as_str).collect();
                            a.extend(ACLS[rng.gen_range(0..ACLS.len())]);
                            a.into_iter().collect()
                        }
                    };
                    let v = new_version(&mut n, k, &acl, &mut versions);
                    writer
                        .commit(
                            &scope,
                            "connector",
                            std::slice::from_ref(&versions[v].episode),
                            std::slice::from_ref(&versions[v].fact),
                        )
                        .await
                        .unwrap();
                    let keep = vec![versions[v].episode.episode_id.clone()];
                    let retired = writer
                        .supersede(
                            &scope,
                            "connector",
                            &[AclTarget::SourceExcept {
                                source: source.clone(),
                                keep,
                            }],
                        )
                        .await
                        .unwrap();
                    let mut expected: Vec<String> = vec![];
                    // Whether a version retired had a reader the new one hasn't: a loss.
                    let mut loses = false;
                    let new_acl = versions[v].acl.clone();
                    for (i, x) in versions.iter_mut().enumerate() {
                        if i != v && x.source == source && x.held == Held::Current {
                            x.held = Held::Retired;
                            expected.push(x.episode.episode_id.clone());
                            loses |= !x.acl.iter().all(|a| new_acl.contains(a));
                        }
                    }
                    let mut got = retired.clone();
                    got.sort();
                    expected.sort();
                    assert_eq!(got, expected, "round {round}: retired");
                    expect = match (loses, expected.is_empty()) {
                        (_, true) => None,
                        (true, false) => Some(Expect::Lost),
                        // Retired by this store, its states were made as it wrote; by the other, this store's next
                        // state takes the new version and its retirement in one step. Either is made from the last.
                        (false, false) => Some(Expect::Made),
                    };
                    what = format!(
                        "{} version of {source} by {}, retiring {}",
                        if narrower { "a narrower" } else { "a" },
                        if std::ptr::eq(writer, &store) {
                            "this store"
                        } else {
                            "the other"
                        },
                        expected.len()
                    );
                }
                // A retired or released version written again: current again, until a newer one retires it.
                6 => {
                    let back: Vec<usize> = (0..versions.len())
                        .filter(|&i| matches!(versions[i].held, Held::Retired | Held::Released))
                        .collect();
                    let Some(&i) = back.choose(&mut rng) else {
                        continue;
                    };
                    writer
                        .commit(
                            &scope,
                            "connector",
                            std::slice::from_ref(&versions[i].episode),
                            std::slice::from_ref(&versions[i].fact),
                        )
                        .await
                        .unwrap();
                    versions[i].held = Held::Current;
                    expect = None;
                    what = format!("{} written again", versions[i].tag);
                }
                // A delete, for good.
                7 => {
                    let live: Vec<usize> = (0..versions.len())
                        .filter(|&i| versions[i].held != Held::Deleted)
                        .collect();
                    let &i = live.choose(&mut rng).unwrap();
                    writer
                        .retract_episodes(
                            &scope,
                            "connector",
                            &AclTarget::Episode(versions[i].episode.episode_id.clone()),
                        )
                        .await
                        .unwrap();
                    // A version readers see or a replaced one deleted is a loss; a released one is gone already.
                    expect = matches!(versions[i].held, Held::Current | Held::Retired)
                        .then_some(Expect::Lost);
                    versions[i].held = Held::Deleted;
                    what = format!("{} deleted", versions[i].tag);
                }
                // A release of the thread: every version of it gone until written again.
                8 => {
                    writer
                        .retract_released(&scope, "connector", &source)
                        .await
                        .unwrap();
                    for x in versions.iter_mut().filter(|x| x.source == source) {
                        if matches!(x.held, Held::Current | Held::Retired) {
                            x.held = Held::Released;
                        }
                    }
                    expect = None;
                    what = format!("{source} released");
                }
                // A note written again with other readers (a channel gone private, a dream's release, which grants no
                // one): read under its new ACL in a state made from the last, which counts a loss when its readers
                // changed. Nothing else of it changed, so nothing else is built for.
                10 | 11 => {
                    if notes.is_empty() {
                        continue;
                    }
                    let i = rng.gen_range(0..notes.len());
                    let acl: Vec<String> = match rng.gen_range(0..ACLS.len() + 1) {
                        k if k == ACLS.len() => vec![memstore::FORGOTTEN.to_string()],
                        k => ACLS[k].iter().map(|a| a.to_string()).collect(),
                    };
                    let was: BTreeSet<&String> = notes[i].1.iter().collect();
                    let differs = was != acl.iter().collect();
                    let target = AclTarget::Episode(notes[i].0.clone());
                    let changed = match differs && rng.gen_bool(0.5) {
                        true => {
                            ahead += 1;
                            let at = format!("seed {seed} round {round}");
                            let late = (&late, &hold);
                            let (vis, changed) = read_ahead(
                                &store,
                                late,
                                &scope,
                                target,
                                &notes[i].1,
                                &acl,
                                &readers,
                                &at,
                            )
                            .await;
                            (full_at, removals) = (vis.full_build_at(), vis.removals);
                            told = memstore::losses_told(&scope.namespace());
                            unread = false;
                            changed
                        }
                        false => writer.change_acl(&scope, "connector", &target, &acl).await,
                    }
                    .unwrap();
                    assert_eq!(changed > 0, differs, "round {round}: a note's ACL changed");
                    expect = differs.then_some(Expect::MadeLost);
                    what = format!("{} from {:?} to {acl:?}", notes[i].0, notes[i].1);
                    notes[i].1 = acl;
                }
                // A current version of a thread written again with other readers: one of a replaced source, built
                // for as before, its facts read under the new ACL. (One retired or released is current again once
                // written again, as above.)
                12 => {
                    let i = rng.gen_range(0..versions.len());
                    if versions[i].held != Held::Current {
                        continue;
                    }
                    let acl: Vec<String> = ACLS[rng.gen_range(0..ACLS.len())]
                        .iter()
                        .map(|a| a.to_string())
                        .collect();
                    let target = AclTarget::Episode(versions[i].episode.episode_id.clone());
                    let differs =
                        versions[i].acl.iter().collect::<BTreeSet<_>>() != acl.iter().collect();
                    let changed = match differs && rng.gen_bool(0.5) {
                        true => {
                            ahead += 1;
                            let at = format!("seed {seed} round {round}");
                            let late = (&late, &hold);
                            let (vis, changed) = read_ahead(
                                &store,
                                late,
                                &scope,
                                target,
                                &versions[i].acl,
                                &acl,
                                &readers,
                                &at,
                            )
                            .await;
                            (full_at, removals) = (vis.full_build_at(), vis.removals);
                            told = memstore::losses_told(&scope.namespace());
                            unread = false;
                            changed
                        }
                        false => writer.change_acl(&scope, "connector", &target, &acl).await,
                    };
                    match changed {
                        Ok(_) => {
                            versions[i].episode.acl = acl.clone();
                            versions[i].acl = acl;
                        }
                        // Held for its facts' owners: nothing of it changed.
                        Err(_) => continue,
                    }
                    expect = None;
                    what = format!(
                        "{} ({:?}) under {:?}",
                        versions[i].tag, versions[i].held, versions[i].acl
                    );
                }
                // A note sent again with a later time, under the readers it was first sent with: another place among its
                // document's versions, and maybe other readers than it has now.
                13 => {
                    let there: Vec<usize> = (0..notes.len())
                        .filter(|&i| notes[i].1 != [memstore::FORGOTTEN])
                        .collect();
                    let Some(&i) = there.choose(&mut rng) else {
                        continue;
                    };
                    let (id, acl, e) = &mut notes[i];
                    e.occurred_at += rng.gen_range(1..60_000_000);
                    writer
                        .commit(&scope, "agent", std::slice::from_ref(e), &[])
                        .await
                        .unwrap();
                    expect = (*acl == e.acl).then_some(Expect::Made);
                    acl.clone_from(&e.acl);
                    what = format!("{id} sent again");
                }
                // A note, sometimes a version of a document: only adds.
                _ => {
                    n += 1;
                    let acl = ACLS[rng.gen_range(0..ACLS.len())];
                    let mut e = Episode::new(
                        &format!("note:xq{n}"),
                        format!("xqnote{n} unrelated").as_bytes(),
                        acl,
                    );
                    e.document = rng
                        .gen_bool(0.6)
                        .then(|| format!("doc:xq{}", rng.gen_range(0..2)));
                    writer
                        .commit(&scope, "agent", std::slice::from_ref(&e), &[])
                        .await
                        .unwrap();
                    notes.push((
                        e.episode_id.clone(),
                        acl.iter().map(|a| a.to_string()).collect(),
                        e,
                    ));
                    expect = None;
                    what = format!("note {n}");
                }
            }
            // Sometimes the next op lands before this store reads: its next state is made over both at once, so
            // what either alone would make of it isn't asked.
            if round < 39 && rng.gen_bool(0.3) {
                unread = true;
                continue;
            }
            let expect = match std::mem::take(&mut unread) {
                true => None,
                false => expect,
            };
            // The other store's facts as this store reads them now (its state's tables are read fresh below).
            store.invalidate(&scope.namespace(), memstore::FACTS);
            // The oracle fails this read when the state made differs from a build of the same tables.
            let vis = store
                .fresh_visibility(&scope, MAIN)
                .await
                .unwrap_or_else(|e| panic!("seed {seed} round {round} ({what}): {e:#}"));
            let (was_full_at, was_removals, was_told) = (full_at, removals, told);
            (full_at, removals) = (vis.full_build_at(), vis.removals);
            told = memstore::losses_told(&scope.namespace());
            match expect {
                Some(Expect::Made) => {
                    made += 1;
                    assert!(
                        full_at == was_full_at && removals == was_removals,
                        "seed {seed} round {round} ({what}): built in full ({}) or counted a loss ({was_removals} -> {removals})",
                        full_at != was_full_at
                    );
                }
                Some(Expect::MadeLost) => {
                    reacled += 1;
                    assert!(
                        full_at == was_full_at && removals != was_removals,
                        "seed {seed} round {round} ({what}): built in full ({}) or no loss counted ({was_removals} -> {removals})",
                        full_at != was_full_at
                    );
                    assert!(
                        told > was_told,
                        "seed {seed} round {round} ({what}): the loss not told"
                    );
                }
                Some(Expect::Lost) => {
                    lost += 1;
                    assert!(
                        full_at != was_full_at && removals != was_removals,
                        "seed {seed} round {round} ({what}): no loss counted (built in full: {}, removals {was_removals} -> {removals})",
                        full_at != was_full_at
                    );
                }
                None => {}
            }
            if round % 10 == 9 {
                passages::update(&store, &scope).await.unwrap();
            }
            let session = store.pin(&scope, MAIN).await.unwrap();
            for (name, who) in &readers {
                let facts: BTreeSet<String> = session
                    .read(&store, who, None)
                    .await
                    .unwrap()
                    .into_iter()
                    .filter(|f| f.entity.starts_with("thread:xq"))
                    .map(|f| f.predicate.to_string())
                    .collect();
                let expected: BTreeSet<String> = versions
                    .iter()
                    .filter(|v| v.held == Held::Current && grants(&v.acl, name))
                    .map(|v| v.predicate.clone())
                    .collect();
                assert_eq!(
                    facts, expected,
                    "seed {seed} round {round} ({what}): {name}'s facts"
                );
                for v in &versions {
                    let may = v.held == Held::Current && grants(&v.acl, name);
                    assert_eq!(
                        session.can_read_episode(&v.episode.episode_id, who),
                        may,
                        "seed {seed} round {round} ({what}): {name} reads {} ({:?})",
                        v.tag,
                        v.held
                    );
                    if !may {
                        let found = passages::search(
                            &store,
                            &scope,
                            session.vis_arc(),
                            None,
                            who,
                            Some(&v.tag),
                            &[],
                            &PassageFilter::default(),
                            10,
                            memstore::search::Rank::now(),
                        )
                        .await
                        .unwrap();
                        assert!(
                            found
                                .iter()
                                .all(|h| h.passage.episode_id != v.episode.episode_id),
                            "seed {seed} round {round} ({what}): {name} finds a passage of {} ({:?})",
                            v.tag,
                            v.held
                        );
                    }
                }
                let counted: usize = session.vis().episode_type_counts(who).values().sum();
                let readable = versions
                    .iter()
                    .filter(|v| v.held == Held::Current && grants(&v.acl, name))
                    .count()
                    + notes.iter().filter(|(_, acl, _)| grants(acl, name)).count();
                assert_eq!(
                    counted, readable,
                    "seed {seed} round {round} ({what}): {name}'s episode counts"
                );
            }
        }
        let by_state: BTreeMap<String, usize> =
            versions.iter().fold(BTreeMap::new(), |mut m, v| {
                *m.entry(format!("{:?}", v.held)).or_default() += 1;
                m
            });
        eprintln!(
            "retired versions seed {seed}: {made} retirements made from the last state, {lost} losses built in full, \
             {reacled} ACL changes made from the last state, {ahead} of them read ahead of their commit; versions {by_state:?}"
        );
    }
}

/// A delete by source takes what was written under it until then, and what is written under it later stays. Main's next
/// state is made from the last one when the ledger's times say that a new record surely stays, and is built in full when
/// they don't. Rows are laid down as another server's would be found: before their commit lands, with a time before the
/// delete, on another branch. The debug build's visibility oracle compares every state made from the last one with a full
/// build of the same tables and fails the read on any difference.
mod deleted_sources {
    use std::sync::Arc;

    use memstore::{AclTarget, Episode, MAIN, OnConflict, Principal, SYSTEM_NS, Scope, Store};

    const EXTRACTOR: &str = "extract:xq@v1";

    /// How main's next state must come about.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Next {
        Made,
        Built,
    }

    struct At {
        store: Store,
        scope: Scope,
        n: std::cell::Cell<usize>,
        /// When the state last read goes back to a full build.
        full_at: std::cell::Cell<Option<std::time::Instant>>,
    }

    fn text(t: &str) -> arrow_array::ArrayRef {
        Arc::new(arrow_array::StringArray::from(vec![t.to_string()]))
    }

    impl At {
        async fn append(&self, ns: &str, table: &str, columns: Vec<(&str, arrow_array::ArrayRef)>) {
            let to = self.store.write_target(ns, table).await.unwrap();
            memstore::append(&*self.store.catalog(), &to, columns, OnConflict::Recommit)
                .await
                .unwrap();
        }

        /// A name no other row has, in either scope: they share one ledger, where a commit's id is its alone.
        fn name(&self, of: &str) -> String {
            self.n.set(self.n.get() + 1);
            format!("{of}{}-{}", self.n.get(), self.scope.namespace())
        }

        /// A row of `episode` by `commit`, whatever the ledger says of it.
        async fn row(&self, commit: &str, episode: &str, source: &str, arrived: i64, about: &str) {
            let columns = vec![
                ("commit_id", text(commit)),
                ("episode_id", text(episode)),
                ("source", text(source)),
                ("occurred_at", memstore::ts([Some(arrived)])),
                ("recorded_at", memstore::ts([Some(arrived)])),
                ("acl", text("user:alice")),
                ("about", text(about)),
            ];
            self.append(&self.scope.namespace(), memstore::EPISODES, columns)
                .await;
        }

        /// Main's rows in the ledger: commit, time, parents.
        async fn ledger(&self) -> Vec<(String, i64, String)> {
            use arrow_array::cast::AsArray;
            let table = self.store.write_target(SYSTEM_NS, memstore::LEDGER).await;
            let rows = memstore::scan_rows(&table.unwrap(), None, None).await;
            let mut out = vec![];
            for b in rows.unwrap() {
                let col = |c: &str| b.column_by_name(c).unwrap().as_string::<i32>().clone();
                let (scope, branch) = (col("scope"), col("branch"));
                let (id, parents) = (col("commit_id"), col("parents"));
                let at = b.column_by_name("recorded_at").unwrap();
                let at = at
                    .as_primitive::<arrow_array::types::TimestampMicrosecondType>()
                    .clone();
                for i in 0..b.num_rows() {
                    if scope.value(i) == self.scope.namespace() && branch.value(i) == MAIN {
                        let (id, parents) = (id.value(i), parents.value(i));
                        out.push((id.to_string(), at.value(i), parents.to_string()));
                    }
                }
            }
            out.sort_by_key(|r| r.1);
            out
        }

        /// The time after main's last commit.
        async fn after(&self) -> i64 {
            self.ledger().await.last().map_or(1, |r| r.1 + 1)
        }

        /// `commit` lands on main at `at`, made on `parents`, or on main as it is.
        async fn land(&self, commit: &str, at: i64, parents: Option<&str>) {
            self.land_by("agent", commit, at, parents).await
        }

        async fn land_by(&self, actor: &str, commit: &str, at: i64, parents: Option<&str>) {
            let on = match parents {
                Some(p) => p.to_string(),
                None => {
                    let rows = self.ledger().await;
                    let named: Vec<&str> = rows.iter().flat_map(|r| r.2.split(',')).collect();
                    let heads = rows.iter().map(|r| r.0.as_str());
                    heads
                        .filter(|c| !named.contains(c))
                        .collect::<Vec<_>>()
                        .join(",")
                }
            };
            let columns = vec![
                ("commit_id", text(commit)),
                ("branch", text(MAIN)),
                ("actor", text(actor)),
                ("scope", text(&self.scope.namespace())),
                ("recorded_at", memstore::ts([Some(at)])),
                ("parents", text(&on)),
            ];
            self.append(SYSTEM_NS, memstore::LEDGER, columns).await;
        }

        async fn deletes(&self, source: &str) {
            let source = AclTarget::Source(source.to_string());
            let gone = self
                .store
                .retract_episodes(&self.scope, "connector", &source);
            gone.await.unwrap();
        }

        /// A source with a record written under it and deleted: its name, the commit before the delete, and the
        /// delete's time.
        async fn deleted(&self, source: String) -> (String, String, i64) {
            let old = Episode::new(&source, self.name("old").as_bytes(), &["user:alice"]);
            let before = self
                .store
                .commit(&self.scope, "agent", &[old], &[])
                .await
                .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            self.deletes(&source).await;
            let at = self.ledger().await.last().unwrap().1;
            self.settle().await;
            (source, before, at)
        }

        async fn settle(&self) {
            for _ in 0..2 {
                let vis = self.store.fresh_visibility(&self.scope, MAIN).await;
                self.full_at.set(Some(vis.unwrap().full_build_at()));
            }
        }

        /// Reads main's next state: how it came about, and whether alice reads `episode` then.
        async fn next(&self, what: &str, how: Next, episode: &str, read: bool) {
            let what = format!("{}: {what}", self.scope.namespace());
            // The state held before, as `settle` or the last step left it.
            let was = self.full_at.get().expect("settled");
            let vis = self.store.fresh_visibility(&self.scope, MAIN).await;
            let vis = vis.unwrap_or_else(|e| panic!("{what}: {e:#}"));
            let came = match vis.full_build_at() == was {
                true => Next::Made,
                false => Next::Built,
            };
            assert_eq!(came, how, "{what}");
            self.full_at.set(Some(vis.full_build_at()));
            let session = self.store.pin(&self.scope, MAIN).await.unwrap();
            let alice = Principal::new("alice", &[]);
            assert_eq!(session.can_read_episode(episode, &alice), read, "{what}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_record_under_a_deleted_source_is_read_only_if_it_came_after_the_delete() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = memstore::platform::local_dir(dir.path()).await.unwrap();
        for scope in [
            Scope::org("xqdeleted").unwrap(),
            Scope::team("xqdeleted", "xqteam").unwrap(),
        ] {
            let at = At {
                store: Store::new(catalog.clone()),
                scope,
                n: Default::default(),
                full_at: Default::default(),
            };
            at.store.ensure_scope(&at.scope).await.unwrap();
            steps(&at).await;
        }
    }

    async fn steps(at: &At) {
        let note = |k: &str| format!("slack:thread:{k}");
        let conversation =
            |k: &str| format!("mcp:remember_memory:alice:memstore:session:{k}:conversation");
        use Next::{Built, Made};

        // A row whose commit hasn't landed takes no build, and none when it lands after the delete.
        let (s, _, gone) = at.deleted(note("ahead")).await;
        let (c, e) = (at.name("c"), at.name("e"));
        at.row(&c, &e, &s, gone - 1, "").await;
        at.next("a row ahead of its commit", Made, &e, false).await;
        at.land(&c, gone + 10, None).await;
        at.next("its commit lands", Made, &e, true).await;
        // A row of that commit found later is a build's.
        let late = at.name("e");
        at.row(&c, &late, &s, gone + 10, "").await;
        at.next("a late row of a commit held", Built, &late, true)
            .await;

        // Its commit's time says, not what it was made on.
        for (what, by, how, read) in [
            ("an older parent, before the delete", -1, Built, false),
            ("an older parent, as the delete", 0, Built, false),
            ("an older parent, after the delete", 1, Made, true),
        ] {
            let (s, before, gone) = at.deleted(note(&at.name("parent"))).await;
            let (c, e) = (at.name("c"), at.name("e"));
            at.row(&c, &e, &s, gone + 10, "").await;
            at.land(&c, gone + by, Some(&before)).await;
            at.next(what, how, &e, read).await;
        }

        // A conversation goes by when it arrived.
        for (what, by, how, read) in [
            ("a conversation from before the delete", -1, Built, false),
            ("a conversation as the delete", 0, Built, false),
            ("a conversation since the delete", 1, Made, true),
        ] {
            let (s, _, gone) = at.deleted(conversation(&at.name("s"))).await;
            let (c, e) = (at.name("c"), at.name("e"));
            at.row(&c, &e, &s, gone + by, "").await;
            at.next(what, Made, &e, false).await;
            at.land(&c, gone + 10, None).await;
            // A read served the last state meanwhile never shows it before a state holds it.
            let lagging = at.store.pin_lagging(&at.scope, MAIN).await.unwrap();
            let alice = Principal::new("alice", &[]);
            assert!(read || !lagging.can_read_episode(&e, &alice), "{what}");
            at.next(what, how, &e, read).await;
        }

        // One held, sent again with another arrival: the same record, so any arrival by the delete takes it.
        for (what, by, how, read) in [
            ("sent again from before the delete", -1, Built, false),
            ("sent again as the delete", 0, Built, false),
            ("sent again since the delete", 2, Made, true),
        ] {
            let (s, _, gone) = at.deleted(conversation(&at.name("s"))).await;
            let e = at.name("e");
            let (first, again) = (at.name("c"), at.name("c"));
            at.row(&first, &e, &s, gone + 1, "").await;
            at.land(&first, gone + 10, None).await;
            at.next("a conversation held", Made, &e, true).await;
            at.row(&again, &e, &s, gone + by, "").await;
            at.land(&again, gone + 20, None).await;
            at.next(what, how, &e, read).await;
        }

        // Any row of a record counts: one that stays doesn't keep one the delete took.
        for first in [-1, 1] {
            let (s, _, gone) = at.deleted(conversation(&at.name("s"))).await;
            let (c, e) = (at.name("c"), at.name("e"));
            at.row(&c, &e, &s, gone + first, "").await;
            at.row(&c, &e, &s, gone - first, "").await;
            at.land(&c, gone + 10, None).await;
            at.next("two rows, one taken", Built, &e, false).await;
        }

        // Written by another server before the delete, landed after it; then a delete among what is new.
        let s = note("across");
        let (c, e) = (at.name("c"), at.name("e"));
        at.row(&c, &e, &s, 1, "").await;
        let (s, _, gone) = at.deleted(s).await;
        at.land(&c, gone + 10, None).await;
        at.next("written before the delete, landed after it", Made, &e, true)
            .await;
        at.deletes(&s).await;
        at.next("a delete since", Built, &e, false).await;

        // An extractor's commit, withdrawn: main holds it no more, and a delete still takes its rows.
        let (c, e) = (at.name("c"), at.name("e"));
        at.land_by(EXTRACTOR, &c, at.after().await, None).await;
        let (s, _, gone) = at.deleted(note("withdrawn")).await;
        at.store
            .retract_facts(&at.scope, "ops", None, Some(EXTRACTOR))
            .await
            .unwrap();
        at.settle().await;
        at.row(&c, &e, &s, gone + 10, "").await;
        at.next("a late row of a withdrawn commit", Built, &e, false)
            .await;
        // The same record written again after the delete stays gone, though only that row says so.
        let c = at.name("c");
        at.row(&c, &e, &s, gone + 20, "").await;
        at.land(&c, gone + 20, None).await;
        at.next("and written again since", Built, &e, false).await;

        // A branch's commit, made after main's state was last extended.
        let (s, _, gone) = at.deleted(note("branch")).await;
        let (c, e) = (at.name("c"), at.name("e"));
        let branch = at.name("draft");
        at.store
            .create_branch(&at.scope, &branch, "agent")
            .await
            .unwrap();
        let on = Episode::new(&note("elsewhere"), branch.as_bytes(), &["user:alice"]);
        let drafted = at
            .store
            .commit_on(&at.scope, &branch, "agent", &[on], &[])
            .await
            .unwrap();
        at.row(&c, &e, &s, gone + 10, "").await;
        at.land(&c, gone + 10, None).await;
        at.next("beside a branch", Made, &e, true).await;
        let e = at.name("e");
        at.row(&drafted, &e, &s, gone + 10, "").await;
        at.next("a row of the branch's commit", Built, &e, false)
            .await;

        // A record whose text a purge took before the delete, written again since under the deleted source.
        let (s, e) = (note("emptied"), at.name("e"));
        let first = at.name("c");
        at.row(&first, &e, "", 1, &format!("memstore:erased:{first}"))
            .await;
        at.land(&first, at.after().await, None).await;
        let (s, _, gone) = at.deleted(s).await;
        let c = at.name("c");
        at.row(&c, &e, &s, gone + 10, "").await;
        at.land(&c, gone + 10, None).await;
        at.next("an emptied record written again", Built, &e, false)
            .await;
    }
}

/// Org acme on a server, as a person of it uses it, with what the dream suggested about their notes.
struct Reviewed {
    dir: tempfile::TempDir,
    store: Store,
    s: String,
    issuer: String,
    acme: Scope,
}

impl Reviewed {
    fn key(&self, person: &str) -> String {
        id_token(&self.issuer, &format!("{person}@acme.com"))
    }

    /// `person`'s notes, kept as the server keeps them, one of each of `texts`.
    async fn keep<const N: usize>(&self, person: &str, texts: [&str; N]) -> [Episode; N] {
        let notes = texts.map(|t| self.own(person, t));
        self.store
            .commit(&self.acme, "server", &notes, &[])
            .await
            .unwrap();
        notes
    }

    fn own(&self, person: &str, text: &str) -> Episode {
        Episode::sourced(
            &format!("mcp:remember_memory:{person}@acme.com:keep:style:work"),
            text.as_bytes(),
            &[&format!("user:{person}@acme.com")],
        )
    }

    /// Records a suggestion about `notes` as the dream's step does: to write `text` in place of them, or that `by`
    /// replaced them.
    async fn suggest(
        &self,
        person: &str,
        notes: &[&Episode],
        write: Result<&str, &Episode>,
    ) -> String {
        let words = |e: &Episode| String::from_utf8(e.body.clone()).unwrap();
        let by = write.err();
        let body = json!({
            "kind": "own", "audience": format!("user:{person}@acme.com"), "at": memstore::now_micros(),
            "change": if by.is_some() { "end" } else { "merge" },
            "notes": notes.iter().map(|n| &n.episode_id).collect::<Vec<_>>(),
            "texts": notes.iter().map(|n| words(n)).collect::<Vec<_>>(),
            "source": notes[0].source, "text": write.ok(),
            "by": by.map(|b| &b.episode_id), "by_text": by.map(words), "why": "",
        });
        let e = Episode::sourced(
            memstore::NOTE_REVIEW_SOURCE,
            body.to_string().as_bytes(),
            &[memstore::dream::WAITING_ACL],
        )
        .without_text_index()
        .version_of(&format!(
            "{}{}",
            memstore::NOTE_SUGGESTIONS,
            notes[0].episode_id
        ));
        let made = std::slice::from_ref(&e);
        self.store
            .commit(&self.acme, "server", made, &[])
            .await
            .unwrap();
        e.episode_id
    }

    /// [`Reviewed::suggest`], applied by its person: the note it wrote, which they read, as they no longer do the others.
    async fn applied(&self, person: &str, notes: &[&Episode], text: &str) -> (String, Episode) {
        let id = self.suggest(person, notes, Ok(text)).await;
        assert_eq!(self.act(person, "apply", &id).await, 200);
        let written = self.own(person, text);
        self.reads(person, &[&written], notes).await;
        (id, written)
    }

    /// Keeps the team's task note `key`, one version of each of `texts`: their ids.
    async fn task_note<const N: usize>(&self, key: &str, texts: [&str; N]) -> [String; N] {
        let doc = format!("advice/team/{key}");
        let versions = texts.map(|t| crate::advice_versions::doc(&doc, t));
        for v in &versions {
            let v = std::slice::from_ref(v);
            self.store.commit(&self.acme, "test", v, &[]).await.unwrap();
        }
        versions.map(|v| v.episode_id)
    }

    /// A rule of the team's.
    async fn rule(&self, text: &str) -> String {
        let e = Episode::sourced(
            "mcp:remember_memory:memstore:shared",
            text.as_bytes(),
            &["*"],
        );
        let made = std::slice::from_ref(&e);
        self.store
            .commit(&self.acme, "server", made, &[])
            .await
            .unwrap();
        e.episode_id
    }

    /// Records a change to a task note as the dream's step does: made from version `from`, whose words are `before`, and
    /// where it is applied, `to` the one it wrote. `named`: what its item is against, as the record says it.
    async fn change(&self, from: &str, to: Option<&str>, before: &str, named: Value) -> String {
        let key = format!("dream/notes/task/team/x/{from}/clash");
        let mut item = json!({"item": "two", "kind": "rule", "text": before, "why": ""});
        let fields = named.as_object().unwrap().clone();
        item.as_object_mut().unwrap().extend(fields);
        let body = json!({
            "kind": "task", "audience": "*", "at": memstore::now_micros(), "key": "team/x", "from": from, "to": to,
            "before": before, "after": "", "items": [item], "doc": key,
        });
        let acl = if to.is_some() {
            "*"
        } else {
            memstore::dream::WAITING_ACL
        };
        let source = memstore::NOTE_REVIEW_SOURCE;
        let e = Episode::sourced(source, body.to_string().as_bytes(), &[acl])
            .without_text_index()
            .version_of(&key);
        let made = std::slice::from_ref(&e);
        self.store
            .commit(&self.acme, "server", made, &[])
            .await
            .unwrap();
        e.episode_id
    }

    async fn act(&self, person: &str, op: &str, id: &str) -> u16 {
        let req = json!({"op": format!("{op}_dream_decision"), "org": "acme", "id": id});
        post(&format!("{}/admin", self.s), &self.key(person), &req)
            .await
            .0
    }

    async fn forget(&self, person: &str, note: &Episode) -> String {
        let id = json!({"episode_id": note.episode_id});
        let (_, raw) = mcp_call(&self.s, "?org=acme", &self.key(person), "forget_memory", id).await;
        tool_text(&raw).0
    }

    /// Whether `person`'s Review lists suggestion `id`.
    async fn lists(&self, person: &str, id: &str) -> bool {
        let req = json!({"op": "dream_decisions", "org": "acme", "limit": 200});
        let (status, body) = post(&format!("{}/admin", self.s), &self.key(person), &req).await;
        assert_eq!(status, 200, "{body}");
        body.contains(id)
    }

    async fn gone_from_review(&self, person: &str, id: &str) {
        eventually!("in Review still", {
            (!self.lists(person, id).await, id.to_string())
        });
    }

    /// Waits until `person` reads each of `these`, then sees that they read none of `not`.
    async fn reads(&self, person: &str, these: &[&Episode], not: &[&Episode]) {
        let key = self.key(person);
        for e in these {
            let words = String::from_utf8(e.body.clone()).unwrap();
            eventually!("not read", {
                let got = episode(&self.s, &key, &e.episode_id).await;
                (got.contains(&words), format!("{words}: {got}"))
            });
        }
        for e in not {
            let words = String::from_utf8(e.body.clone()).unwrap();
            let got = episode(&self.s, &key, &e.episode_id).await;
            assert!(!got.contains(&words), "read still: {got}");
        }
    }

    async fn night(&self) {
        let step = memstore::server::maintenance::dream_step;
        step(&self.store, &self.acme, Duration::from_secs(60))
            .await
            .unwrap();
    }

    /// Forgets `note` while `op` on suggestion `id` has read how everything stands and written nothing yet.
    async fn forget_during(&self, op: &str, id: &str, note: &Episode) -> String {
        let held = self.dir.path().join("held");
        std::fs::create_dir_all(&held).unwrap();
        std::fs::write(held.join("together"), "").unwrap();
        tests_ask(&format!("hold_changes={}", held.display()));
        let forgot = async {
            while !held.join("together.at").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let ids = std::collections::HashSet::from([note.episode_id.clone()]);
            let recorded = async {
                loop {
                    let vis = self.store.fresh_visibility(&self.acme, MAIN).await.unwrap();
                    let now = self.store.standing(&self.acme, &vis, &ids).await.unwrap();
                    if now.now[&note.episode_id].forgot {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                std::fs::remove_file(held.join("together")).unwrap();
            };
            tokio::join!(self.forget("bob", note), recorded).0
        };
        let both = async { tokio::join!(self.act("bob", op, id), forgot) };
        let (status, said) = tokio::time::timeout(Duration::from_secs(60), both)
            .await
            .unwrap();
        assert_ne!(status, 200, "{op} landed over a forget");
        assert!(said.starts_with("forgot"), "{said}");
        std::fs::remove_file(held.join("together.at")).unwrap();
        tests_ask("");
        said
    }
}

/// What the test asks of the server's debug build.
fn tests_ask(more: &str) {
    // SAFETY: alone in its process.
    unsafe { std::env::set_var("AMPUP_MEMORY_TEST", more) };
}

/// The dream suggests changes to a person's notes, quoting them, and one they apply writes their words into another note.
/// A note they forget is in none of that any more, whatever became of the suggestion, however far the forget came, and
/// whatever they do in Review meanwhile. One that only aged out takes the suggestions with it and nothing they kept. So
/// with a team task note, or a rule, and the changes to task notes that quote it. And forgetting a person takes the
/// suggestions made to them.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_note_is_not_kept_or_given_back_by_a_suggestion_about_it() {
    if !crate::own_process(
        "dream_prune::a_forgotten_note_is_not_kept_or_given_back_by_a_suggestion_about_it",
    ) {
        return;
    }
    let (dir, store, s, issuer) = serve_acme().await;
    let acme = Scope::org("acme").unwrap();
    let r = Reviewed {
        dir,
        store,
        s,
        issuer,
        acme,
    };

    // Waiting: gone from Review with the note, and neither applied nor dismissed. Another about other notes stays.
    let [a, b, c, d] = r
        .keep(
            "bob",
            ["waits zqaa", "waits zqab", "stays zqac", "stays zqad"],
        )
        .await;
    let waits = r.suggest("bob", &[&a, &b], Ok("waits zqam")).await;
    let other = r.suggest("bob", &[&c, &d], Ok("stays zqan")).await;
    r.reads("bob", &[&a, &b, &c, &d], &[]).await;
    assert!(r.lists("bob", &waits).await && r.lists("bob", &other).await);
    r.forget("bob", &a).await;
    assert!(!r.lists("bob", &waits).await, "it quotes a forgotten note");
    assert_ne!(r.act("bob", "apply", &waits).await, 200);
    r.reads("bob", &[&b], &[&a, &r.own("bob", "waits zqam")])
        .await;

    // Undone by a person who forgot nothing: every note back. One forgotten since is not.
    assert_eq!(r.act("bob", "apply", &other).await, 200);
    assert_eq!(r.act("bob", "undo", &other).await, 200);
    r.reads("bob", &[&c, &d], &[&r.own("bob", "stays zqan")])
        .await;

    // Applied: the note it wrote goes, and the other is theirs again. Also what a later suggestion made of that note.
    let [a, b, c] = r.keep("bob", ["done zqba", "done zqbb", "done zqbc"]).await;
    let (first, one) = r.applied("bob", &[&a, &b], "done zqbm").await;
    let (second, two) = r.applied("bob", &[&one, &c], "done zqbn").await;
    // Stopped before they are deleted, which forgetting it again does.
    tests_ask("stop_settle=last");
    let said = r.forget("bob", &a).await;
    assert!(said.contains("isn't finished"), "{said}");
    tests_ask("");
    r.reads("bob", &[], &[&a, &one, &two]).await;
    r.reads("bob", &[&b, &c], &[]).await;
    r.forget("bob", &a).await;
    assert_ne!(r.act("bob", "undo", &first).await, 200);
    assert_ne!(r.act("bob", "undo", &second).await, 200);
    r.reads("bob", &[], &[&a, &one, &two]).await;

    // Its person saved the written note again since: that is theirs, and the answer names it.
    let [a, b] = r.keep("bob", ["again zqca", "again zqcb"]).await;
    let (id, wrote) = r.applied("bob", &[&a, &b], "again zqcm").await;
    r.keep("bob", ["again zqcm"]).await;
    let said = r.forget("bob", &a).await;
    r.reads("bob", &[&wrote], &[&a, &b]).await;
    assert!(said.contains(&wrote.episode_id), "{said}");
    assert!(!r.lists("bob", &id).await);

    // Its person forgot the written note, which said what the others did: none of them comes back.
    let [a, b] = r.keep("bob", ["whole zqja", "whole zqjb"]).await;
    let (id, wrote) = r.applied("bob", &[&a, &b], "whole zqjm").await;
    r.forget("bob", &wrote).await;
    assert_ne!(r.act("bob", "undo", &id).await, 200);
    r.reads("bob", &[], &[&a, &b, &wrote]).await;

    // An ending writes no note: the one it ended stays forgotten, and comes back only where it was the newer that went.
    let [a, b, c, d] = r
        .keep("bob", ["ends zqda", "ends zqdb", "ends zqdc", "ends zqdd"])
        .await;
    let ended = r.suggest("bob", &[&a], Err(&b)).await;
    let newer = r.suggest("bob", &[&c], Err(&d)).await;
    assert_eq!(r.act("bob", "apply", &ended).await, 200);
    assert_eq!(r.act("bob", "apply", &newer).await, 200);
    r.reads("bob", &[&b, &d], &[&a, &c]).await;
    r.forget("bob", &a).await;
    assert_ne!(r.act("bob", "undo", &ended).await, 200);
    r.forget("bob", &d).await;
    r.reads("bob", &[&b, &c], &[&a, &d]).await;

    // Stopped right after the forget is recorded, twice: hidden from then on, and the night finishes both.
    let [a, b, c] = r
        .keep("bob", ["stops zqea", "stops zqeb", "stops zqec"])
        .await;
    let (id, wrote) = r.applied("bob", &[&a, &b, &c], "stops zqem").await;
    tests_ask("stop_settle=first");
    for n in [&a, &c] {
        let said = r.forget("bob", n).await;
        assert!(said.contains("isn't finished"), "{said}");
    }
    tests_ask("");
    assert!(!r.lists("bob", &id).await);
    assert_ne!(r.act("bob", "undo", &id).await, 200);
    r.reads("bob", &[&wrote], &[&a, &b, &c]).await;
    r.night().await;
    r.reads("bob", &[&b], &[&a, &c]).await;
    r.reads("bob", &[], &[&wrote]).await;

    // Forgotten while an Apply, and an Undo, is about to be written: neither lands.
    let [a, b] = r.keep("bob", ["races zqfa", "races zqfb"]).await;
    let id = r.suggest("bob", &[&a, &b], Ok("races zqfm")).await;
    r.reads("bob", &[&a, &b], &[]).await;
    r.forget_during("apply", &id, &a).await;
    r.reads("bob", &[&b], &[&a, &r.own("bob", "races zqfm")])
        .await;
    let [a, b] = r.keep("bob", ["races zqga", "races zqgb"]).await;
    let (id, wrote) = r.applied("bob", &[&a, &b], "races zqgm").await;
    let said = r.forget_during("undo", &id, &a).await;
    r.reads("bob", &[&b], &[&a, &wrote]).await;
    assert!(said.contains("is gone too"), "{said}");

    // Deleted by an admin, the written note: as where its person forgot it.
    let [a, b] = r.keep("bob", ["taken zqla", "taken zqlb"]).await;
    let (id, wrote) = r.applied("bob", &[&a, &b], "taken zqlm").await;
    let target = AclTarget::Episode(wrote.episode_id.clone());
    let deleted = r.store.retract_all(&r.acme, "admin", &[target]).await;
    assert_eq!(deleted.unwrap(), [wrote.episode_id.as_str()]);
    r.gone_from_review("bob", &id).await;
    r.night().await;
    r.reads("bob", &[], &[&a, &b, &wrote]).await;

    // Past the org's retention, a note was taken away by no one: every suggestion about it goes, and what one did stays,
    // but for the one that another of its notes, forgotten, takes back.
    let mut old = ["ages zqka", "ages zqkb"].map(|t| r.own("bob", t));
    for e in &mut old {
        e.occurred_at = memstore::now_micros() - 100 * 86_400_000_000;
    }
    r.store.commit(&r.acme, "server", &old, &[]).await.unwrap();
    let [c, d, e, f] = r
        .keep("bob", ["ages zqkc", "ages zqkd", "ages zqke", "ages zqkf"])
        .await;
    let (did, stays) = r.applied("bob", &[&old[0], &c], "ages zqkm").await;
    let (both, goes) = r.applied("bob", &[&old[1], &d, &e], "ages zqkn").await;
    let waits = r.suggest("bob", &[&f, &old[0]], Ok("ages zqko")).await;
    let policy = memstore::retention::Retention::parse(&["mcp:=30d".into()]).unwrap();
    r.store
        .set_retention(&r.acme, "admin", &policy)
        .await
        .unwrap();
    for id in [&did, &both, &waits] {
        r.gone_from_review("bob", id).await;
    }
    assert_ne!(r.act("bob", "undo", &did).await, 200);
    assert_ne!(r.act("bob", "apply", &waits).await, 200);
    r.forget("bob", &d).await;
    r.night().await;
    r.reads("bob", &[&stays, &e, &f], &[&old[0], &old[1], &c, &d, &goes])
        .await;
    let now = r.store.current_episodes(&r.acme).await.unwrap();
    assert!(
        [&did, &both, &waits]
            .iter()
            .all(|id| !now.contains_key(*id))
    );

    // A change to a team task note quotes it, and the rule it names: gone with either, whoever deleted it. Not with a rule
    // the dream replaced, nor where the note has a newer version.
    let gone_rule = r.rule("rules zqpa").await;
    let back_rule = r.rule("rules zqpb").await;
    let replaced = r.rule("rules zqpc").await;
    r.rule("rules zqpd").await;
    let named = |id: &str| json!({"with": "a rule", "rule": id});
    let own = json!({"with": "of the note", "rule": null});
    let (mut lost, mut kept) = (vec![], vec![]);
    let [v] = r.task_note("na", ["task zqna"]).await;
    lost.push(r.change(&v, None, "task zqna", own.clone()).await);
    let [w, wrote] = r.task_note("nb", ["task zqnb", "less zqnb"]).await;
    lost.push(r.change(&w, Some(&wrote), "task zqnb", own.clone()).await);
    for (key, words, by) in [
        ("nc", "task zqnc", named(&gone_rule)),
        ("nd", "task zqnd", named(&back_rule)),
        // As one recorded before it named the rule's id.
        ("ne", "task zqne", json!({"with": "rules zqgone"})),
    ] {
        let [v] = r.task_note(key, [words]).await;
        lost.push(r.change(&v, None, words, by).await);
    }
    for (key, words, by) in [
        ("nf", "task zqnf", named(&replaced)),
        ("ng", "task zqng", json!({"with": "rules  zqpd"})),
        (
            "nh",
            "task zqnh of  the note",
            json!({"with": "of the note"}),
        ),
    ] {
        let [v, _] = r.task_note(key, [words, "newer"]).await;
        kept.push(r.change(&v, None, words, by).await);
    }
    for id in lost.iter().chain(&kept) {
        eventually!("not in Review", {
            (r.lists("alice", id).await || *id == lost[4], id.clone())
        });
    }
    let targets = [v, wrote, gone_rule].map(AclTarget::Episode);
    let deleted = r.store.retract_all(&r.acme, "admin", &targets).await;
    assert_eq!(deleted.unwrap().len(), 3);
    for (id, by) in [
        (back_rule, "alice@acme.com"),
        (replaced, memstore::dream_rules::ACTOR),
    ] {
        let no_one = [memstore::FORGOTTEN.to_string()];
        let rule = AclTarget::Episode(id);
        let hid = r.store.change_acl(&r.acme, by, &rule, &no_one).await;
        hid.unwrap();
    }
    for id in &lost {
        r.gone_from_review("alice", id).await;
        assert_ne!(r.act("alice", "apply", id).await, 200);
    }
    r.night().await;
    let now = r.store.current_episodes(&r.acme).await.unwrap();
    assert!(!lost.iter().any(|id| now.contains_key(id)));
    for id in &kept {
        assert!(now.contains_key(id) && r.lists("alice", id).await);
    }

    // A purge deletes every suggestion about a forgotten note, and what each wrote (its last letter an m or an n). Not what
    // a refused commit put, which no reader sees.
    let operator = |op: &str| json!({"op": op, "org": "acme", "user": "bob@acme.com"});
    crate::put_long_ago(r.dir.path());
    admin(&r.s, json!({"op": "purge_retracted", "org": "acme"})).await;
    for t in [
        "zqam", "zqbm", "zqbn", "zqem", "zqka", "zqkn", "zqko", "zqna",
    ] {
        assert_eq!(files_with(r.dir.path(), t), Vec::<PathBuf>::new(), "{t}");
    }
    assert!(
        !files_with(r.dir.path(), "zqan").is_empty(),
        "about notes that stand"
    );

    // A person forgotten: the suggestions made to them too, no one else's; and the night takes one that was left.
    let [a, b] = r.keep("carol", ["hers zqha", "hers zqhb"]).await;
    let hers = r.suggest("carol", &[&a, &b], Ok("hers zqhm")).await;
    admin(&r.s, operator("forget_user")).await;
    assert_eq!(files_with(r.dir.path(), "zqan"), Vec::<PathBuf>::new());
    let gone = [r.own("bob", "left zqia"), r.own("bob", "left zqib")];
    let left = r
        .suggest("bob", &[&gone[0], &gone[1]], Ok("left zqim"))
        .await;
    r.night().await;
    let now = r.store.current_episodes(&r.acme).await.unwrap();
    assert!(!now.contains_key(&left) && now.contains_key(&hers));
    assert!(r.lists("carol", &hers).await);
}

/// Several servers may keep their files on one disk. What one of them left of a write when it stopped holds a note's text:
/// it goes with the note's purge, whichever server runs it.
#[tokio::test(flavor = "multi_thread")]
async fn a_text_left_beside_a_shared_table_goes_with_its_notes_purge() {
    if !crate::own_process(
        "dream_prune::a_text_left_beside_a_shared_table_goes_with_its_notes_purge",
    ) {
        return;
    }
    use iceberg::CatalogBuilder;
    use iceberg::memory::{MEMORY_CATALOG_WAREHOUSE, MemoryCatalogBuilder};
    let dir = tempfile::tempdir().unwrap();
    let files = dir.path().join("files");
    let at = std::collections::HashMap::from([(
        MEMORY_CATALOG_WAREHOUSE.to_string(),
        format!("file://{}", files.display()),
    )]);
    let catalog = MemoryCatalogBuilder::default()
        .with_storage_factory(platform::by_location())
        .load("shared", at);
    let store = Store::new(std::sync::Arc::new(catalog.await.unwrap()));
    let acme = Scope::org("acme").unwrap();
    store.ensure_scope(&acme).await.unwrap();
    let note = Episode::new("note", b"beside zqsa", &["*"]);
    let made = std::slice::from_ref(&note);

    // Held once its text is written and not yet in place: what a server that stops there leaves.
    let hold = dir.path().join("hold");
    std::fs::write(&hold, "").unwrap();
    tests_ask(&format!("pause_before_rename={}", hold.display()));
    let left = async {
        while files_with(&files, "zqsa").is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let [text] = &files_with(&files, "zqsa")[..] else {
            panic!("one write is held");
        };
        std::fs::copy(text, text.with_file_name(uuid::Uuid::new_v4().to_string())).unwrap();
        tests_ask("");
        std::fs::remove_file(&hold).unwrap();
    };
    let (saved, ()) = tokio::join!(store.commit(&acme, "bob", made, &[]), left);
    saved.unwrap();
    assert_eq!(
        files_with(&files, "zqsa").len(),
        2,
        "the note's and what was left"
    );

    let target = AclTarget::Episode(note.episode_id.clone());
    store.retract_all(&acme, "bob", &[target]).await.unwrap();
    crate::put_long_ago(&files);
    store.purge_retracted_in(&acme.namespace()).await.unwrap();
    assert_eq!(files_with(&files, "zqsa"), Vec::<PathBuf>::new());
}

/// The passages a prune took out are named by number. When the index is cut another way a number is another text, so the
/// notes named by it are written again: each for those who read it now, and never one forgotten, deleted or retired,
/// whether before the prune planned it or between its plan and its write.
#[tokio::test(flavor = "multi_thread")]
async fn a_note_left_out_by_an_old_cut_comes_back_only_to_its_readers() {
    let dir = tempfile::tempdir().unwrap();
    let base = crate::local_store(dir.path()).await;
    let acme = Scope::org("acme").unwrap();
    base.ensure_scope(&acme).await.unwrap();
    let (chunked, whole) = (
        base.clone().with_chunking(1500, 150),
        base.clone().with_chunking(0, 0),
    );
    // Long notes that open with the same words and end with their own.
    let opening = "the same opening words in every one of them ".repeat(60);
    let notes: Vec<Episode> = (0..7)
        .map(|i| {
            let mut e = Episode::new(
                &format!("doc:{i}"),
                format!(
                    "{opening}{} xqtail{i}",
                    format!("note {i} goes on ").repeat(150)
                )
                .as_bytes(),
                &["user:alice@acme.com", "user:bob@acme.com"],
            );
            e.occurred_at -= i as i64 * 1_000_000;
            e
        })
        .collect();
    let id = |i: usize| notes[i].episode_id.clone();
    base.commit(&acme, "test", &notes, &[]).await.unwrap();
    passages::update(&chunked, &acme).await.unwrap();
    let plan = memstore::prune::plan(&chunked, &acme).await.unwrap();
    let pruned: HashSet<String> = plan.copies.iter().map(|c| c.episode.clone()).collect();
    assert!((1..7).all(|i| pruned.contains(&id(i))), "{pruned:?}");
    memstore::prune::apply(&chunked, &acme, &plan)
        .await
        .unwrap();

    // 6 is forgotten before anything is cut whole.
    let forget = async |i: usize| {
        let gone = whole.forget(&acme, "alice@acme.com", &notes[i].episode_id, |_| true);
        assert!(gone.await.unwrap());
    };
    forget(6).await;
    passages::update(&whole, &acme).await.unwrap();
    for i in 0..6 {
        assert_eq!(indexed(&whole, &acme, &id(i)).await, [0], "note {i}");
    }
    assert!(indexed(&whole, &acme, &id(6)).await.is_empty());

    // An index that lacks them all, as one written by the number alone does.
    let lacking: Vec<(String, i32)> = (1..6).map(|i| (id(i), 0)).collect();
    passages::drop_rows(&whole, &acme, &lacking).await.unwrap();
    let plan = memstore::prune::plan(&whole, &acme).await.unwrap();
    assert_eq!(plan.left_out.len(), 5);
    // Between the plan and its write: 1 forgotten, 2 deleted, 3 read by bob alone, 4 retired.
    forget(1).await;
    whole
        .retract_episodes(&acme, "test", &AclTarget::Episode(id(2)))
        .await
        .unwrap();
    let bob_only = ["user:bob@acme.com".to_string()];
    whole
        .change_acl(&acme, "test", &AclTarget::Episode(id(3)), &bob_only)
        .await
        .unwrap();
    whole
        .supersede(&acme, "test", &[AclTarget::Episode(id(4))])
        .await
        .unwrap();
    let done = memstore::prune::apply(&whole, &acme, &plan).await.unwrap();
    assert_eq!(done.left_out, 2, "{done:?}");

    let (alice, bob) = (
        Principal::new("alice@acme.com", &[]),
        Principal::new("bob@acme.com", &[]),
    );
    // And so it stays, whatever files are written again since.
    for pass in 0..3 {
        for i in [1, 2, 4, 6] {
            let rows = indexed(&whole, &acme, &id(i)).await;
            assert!(rows.is_empty(), "pass {pass}: note {i} is indexed again");
        }
        for i in 0..7 {
            let text = format!("xqtail{i}");
            for (who, reads) in [
                (&alice, [0, 5].contains(&i)),
                (&bob, [0, 3, 5].contains(&i)),
            ] {
                let found = found(&whole, &acme, who, &text).await.contains(&id(i));
                assert_eq!(found, reads, "pass {pass}: note {i}, {}", who.user());
            }
        }
        whole
            .rewrite_in(
                Some(&acme),
                "episodes",
                true,
                None,
                &memstore::offboard::quiet,
            )
            .await
            .unwrap();
        passages::update(&whole, &acme).await.unwrap();
        let plan = memstore::prune::plan(&whole, &acme).await.unwrap();
        memstore::prune::apply(&whole, &acme, &plan).await.unwrap();
    }
}
