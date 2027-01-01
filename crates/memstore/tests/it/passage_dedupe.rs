//! The passage index holding each text once (`AMPUP_MEMORY_PASSAGE_DEDUPE=on`), end to end: a real `memstore serve`
//! over HTTP on a local catalog, its passage index built by the update servers run.
//!
//! Three episodes of org `acme` hold the same text: two of alice's own notes and one of bob's Slack messages. The
//! index holds the text once, with its three occurrences. Who reads it is decided per occurrence:
//! - each person reads it only through an occurrence they may read, and the hit cites that occurrence (its episode
//!   opens for them); carol, who may read none, never reads it;
//! - a filter keeps it only when one occurrence the reader may read passes the filter alone: alice's copy never
//!   lets her read it as bob's Slack message, nor as about bob's deal;
//! - a date window does the same whether the index is told which texts its occurrences name or it is applied after
//!   ranking: bob's copy inside it never lets alice, whose copies are outside it, read the text;
//! - forgetting one of alice's copies leaves her the other; forgetting both takes it from her, never from bob;
//! - erasing alice's copies leaves the text held for bob's alone; erasing his takes the text, its vector and its
//!   occurrences out of the index;
//! - a search answered from the index open here while a newer one lands behind it returns nothing deleted or un-shared
//!   since the older one was built, nor anything to a member removed since, and finds what was written since;
//! - deleting the org leaves nothing of the index behind.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::search::passages::{self, v2 as dedupe};
use memstore::server::{Options, serve_with};
use memstore::{Episode, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

use crate::isolation::{ADMIN_KEY, CLIENT_ID, admin, id_token, mcp_call, start_idp, tool_text};

const TAG: &str = "xdedupsharedtext";

static CLIENT: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(reqwest::Client::new);

/// The passages `bearer` finds in acme for the tag with `extra` (the query's filters), as (passage id, source).
async fn found(s: &str, bearer: &str, extra: Value) -> Vec<(String, String)> {
    let mut q =
        json!({"find": "passages", "text": format!("{TAG} release checklist"), "limit": 20});
    for (k, v) in extra.as_object().unwrap() {
        q[k] = v.clone();
    }
    let (status, raw) = mcp_call(s, "?org=acme", bearer, "query_memory", json!({"query": q})).await;
    assert_eq!(status, 200, "{raw}");
    let (text, err) = tool_text(&raw);
    assert!(!err, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap_or_else(|_| panic!("{text}"));
    fn walk(v: &Value, out: &mut Vec<(String, String)>) {
        match v {
            Value::Object(o) => {
                if let (Some(id), Some(snippet)) = (o.get("id"), o.get("snippet"))
                    && snippet.as_str().is_some_and(|t| t.contains(TAG))
                {
                    out.push((
                        id.as_str().unwrap_or_default().into(),
                        o["source"].as_str().unwrap_or_default().into(),
                    ));
                }
                o.values().for_each(|v| walk(v, out));
            }
            Value::Array(a) => a.iter().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    let mut out = vec![];
    walk(&v, &mut out);
    out
}

/// Wait until what `bearer` finds (with `extra`) is the occurrences of `want` (sources), within the servers'
/// staleness window.
async fn finds(s: &str, who: &str, bearer: &str, extra: Value, want: &[&str]) {
    let t = Instant::now();
    loop {
        let got = found(s, bearer, extra.clone()).await;
        let sources: Vec<&str> = got.iter().map(|(_, src)| src.as_str()).collect();
        if sources == want {
            return;
        }
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "{who} with {extra} found {got:?}, not {want:?}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// Whether `bearer` can open episode `id` and read the tag in it.
async fn opens(s: &str, bearer: &str, id: &str) -> bool {
    let (status, raw) = mcp_call(
        s,
        "?org=acme",
        bearer,
        "get_episode",
        json!({"episode_id": id}),
    )
    .await;
    assert_eq!(status, 200, "{raw}");
    let (text, err) = tool_text(&raw);
    !err && text.contains(TAG)
}

/// Every file under `root` whose bytes hold `tag` (Parquet rows read uncompressed: [`crate::stored_bytes`]).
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
            } else if crate::stored_bytes(&p)
                .is_some_and(|b| b.windows(tag.len()).any(|w| w == tag.as_bytes()))
            {
                out.push(p);
            }
        }
    }
    out
}

/// Bring acme's fact and passage indexes up to date, as a server's update does.
async fn index(store: &Store, scope: &Scope) {
    crate::offboarding::index(store, std::slice::from_ref(scope)).await;
}

fn episode(source: &str, acl: &str, about: &str, at: i64) -> Episode {
    let body = format!(
        "{TAG}: the release checklist. Tag the build, run the migration dry run against a copy of production, \
         and post the change log in the release channel before anyone deploys."
    );
    let mut e = Episode::sourced(source, body.as_bytes(), &[acl]);
    e.about = vec![about.to_string()];
    e.occurred_at = at;
    e
}

#[tokio::test(flavor = "multi_thread")]
async fn a_text_several_people_hold_reaches_each_only_through_their_own_copy() {
    // The layout is chosen in the environment, which no other test may see.
    if !crate::own_process(
        "passage_dedupe::a_text_several_people_hold_reaches_each_only_through_their_own_copy",
    ) {
        return;
    }
    unsafe {
        std::env::set_var("AMPUP_MEMORY_PASSAGE_DEDUPE", "on");
        std::env::set_var("AMPUP_MEMORY_TEST", "index_retries=0");
        // The server's own index update stays out of the way of the test's.
        std::env::set_var("AMPUP_MEMORY_CATALOG_REFRESH_SECS", "3600");
    }
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let index_root = dir.path().join("index");
    let store = Store::new(catalog.clone()).with_index_base(index_root.display().to_string());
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
    let s = s.as_str();
    let up = Instant::now();
    while CLIENT.get(s).send().await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "invite", "org": "acme", "members": [
            {"user": "bob@acme.com"}, {"user": "carol@acme.com"}, {"user": "dave@acme.com"}]}),
    ] {
        admin(s, change).await;
    }
    let [alice, bob, carol, dave] = [
        "alice@acme.com",
        "bob@acme.com",
        "carol@acme.com",
        "dave@acme.com",
    ]
    .map(|u| id_token(&issuer, u));

    // The same text, three times: alice's older and newer notes (only the older about her deal), bob's Slack message.
    let scope = Scope::org("acme").unwrap();
    store.ensure_scope(&scope).await.unwrap();
    let day = 86_400_000_000;
    let now = memstore::now_micros();
    let a_old = episode(
        "note:alice-old",
        "user:alice@acme.com",
        "deal:xdupone",
        now - 3 * day,
    );
    let a_new = episode(
        "note:alice-new",
        "user:alice@acme.com",
        "deal:xdupnone",
        now - 2 * day,
    );
    let b = episode("slack:bob", "user:bob@acme.com", "deal:xduptwo", now - day);
    let ids = [&a_old, &a_new, &b].map(|e| e.episode_id.clone());
    assert_eq!(ids.iter().collect::<HashSet<_>>().len(), 3);
    store
        .commit(&scope, "test", &[a_old, a_new], &[])
        .await
        .unwrap();
    store.commit(&scope, "test", &[b], &[]).await.unwrap();
    let [a_old, a_new, b] = ids;
    index(&store, &scope).await;
    let v2 = memstore::search::passages::v2::holding;
    assert_eq!(
        v2(&store, &scope, TAG).await.unwrap(),
        (1, 3),
        "the text is held once, with its three occurrences"
    );
    let ns_index = index_root.join(scope.namespace());
    assert!(
        !files_with(&ns_index, TAG).is_empty(),
        "the index's files hold the text (so its absence later means something)"
    );

    // Each reads it through their own copy, their newest; the hit opens for them and not for the other.
    finds(s, "alice", &alice, json!({}), &["note:alice-new"]).await;
    finds(s, "bob", &bob, json!({}), &["slack:bob"]).await;
    finds(s, "carol", &carol, json!({}), &[]).await;
    assert!(opens(s, &alice, &a_new).await);
    assert!(!opens(s, &alice, &b).await, "alice opened bob's message");
    assert!(opens(s, &bob, &b).await);
    assert!(!opens(s, &bob, &a_new).await, "bob opened alice's note");
    assert!(!opens(s, &carol, &a_new).await && !opens(s, &carol, &b).await);
    let hit = found(s, &alice, json!({})).await;
    assert!(
        hit[0].0.starts_with(&a_new[..8]),
        "alice's hit cites her own newest copy: {hit:?}"
    );

    // A filter keeps the text only through an occurrence the reader may read that passes it alone.
    finds(
        s,
        "alice",
        &alice,
        json!({"evidence": {"source": ["slack"]}}),
        &[],
    )
    .await;
    finds(s, "alice", &alice, json!({"about": ["deal:xduptwo"]}), &[]).await;
    finds(
        s,
        "alice",
        &alice,
        json!({"about": ["deal:xdupone"]}),
        &["note:alice-old"],
    )
    .await;
    finds(
        s,
        "bob",
        &bob,
        json!({"evidence": {"source": ["note"]}}),
        &[],
    )
    .await;
    finds(s, "bob", &bob, json!({"about": ["deal:xdupone"]}), &[]).await;
    finds(
        s,
        "bob",
        &bob,
        json!({"evidence": {"source": ["slack"]}}),
        &["slack:bob"],
    )
    .await;
    finds(
        s,
        "carol",
        &carol,
        json!({"evidence": {"source": ["slack"]}}),
        &[],
    )
    .await;

    // A date window, given to the index as the texts its occurrences name (when they are few enough), else applied
    // after ranking: either way the text reaches a reader only through a copy of their own inside the window. The
    // window around bob's copy puts the text among those searched for alice too, and she still reads nothing.
    let window = |from: i64, to: i64| json!({"evidence": {"occurred": {"gte": from, "lte": to}}});
    let around_bob = window(now - 3 * day / 2, now);
    let around_alice_old = window(now - 7 * day / 2, now - 5 * day / 2);
    let since_alice_new = window(now - 5 * day / 2, now);
    for after_ranking in [false, true] {
        if after_ranking {
            // No filter is few enough to hand the index.
            unsafe {
                std::env::set_var(
                    "AMPUP_MEMORY_TEST",
                    "index_retries=0;passage_prefilter_rows=0",
                );
            }
        }
        let (pre, post) = memstore::search::passages::filter_paths();
        // Each refused reader searches with no text held in memory, so their search reads the text from the index
        // (after ranking: its places first, and its text only if one of them passes) and must not show it.
        memstore::search::passages::forget_open("");
        finds(s, "alice", &alice, around_bob.clone(), &[]).await;
        finds(s, "bob", &bob, around_bob.clone(), &["slack:bob"]).await;
        finds(s, "carol", &carol, around_bob.clone(), &[]).await;
        memstore::search::passages::forget_open("");
        finds(s, "bob", &bob, around_alice_old.clone(), &[]).await;
        finds(
            s,
            "alice",
            &alice,
            around_alice_old.clone(),
            &["note:alice-old"],
        )
        .await;
        finds(s, "carol", &carol, around_alice_old.clone(), &[]).await;
        finds(
            s,
            "alice",
            &alice,
            since_alice_new.clone(),
            &["note:alice-new"],
        )
        .await;
        finds(s, "bob", &bob, since_alice_new.clone(), &["slack:bob"]).await;
        let (pre_now, post_now) = memstore::search::passages::filter_paths();
        if after_ranking {
            assert!(
                post_now > post && pre_now == pre,
                "the windows were applied after ranking"
            );
        } else {
            assert!(
                pre_now > pre && post_now == post,
                "the windows went to the index"
            );
        }
    }
    unsafe { std::env::set_var("AMPUP_MEMORY_TEST", "index_retries=0") };

    // Alice forgets her newer copy: she reads the older; bob his own.
    assert!(
        store
            .forget(&scope, "alice@acme.com", &a_new, |_| true)
            .await
            .unwrap()
    );
    finds(s, "alice", &alice, json!({}), &["note:alice-old"]).await;
    finds(s, "bob", &bob, json!({}), &["slack:bob"]).await;
    // Her last: the text is gone for her, never for bob.
    assert!(
        store
            .forget(&scope, "alice@acme.com", &a_old, |_| true)
            .await
            .unwrap()
    );
    finds(s, "alice", &alice, json!({}), &[]).await;
    finds(s, "bob", &bob, json!({}), &["slack:bob"]).await;
    assert!(!opens(s, &alice, &a_old).await);

    // One turn from the compaction to the last update below, so that the server's own update can't go on with what
    // this one left.
    let turn = memstore::writer::Turn::acquire(
        &store,
        &format!("index:{scope}"),
        chrono::Utc::now() + chrono::Duration::seconds(120),
    )
    .await
    .unwrap();
    let held = turn.store(&store);
    // Compact while Alice's forgotten copies are still stored. Interrupt the carry after its
    // commit by making the progress dataset readable but unable to write a new data file.
    store
        .rewrite_in(
            Some(&scope),
            memstore::EPISODES,
            true,
            None,
            &memstore::offboard::quiet,
        )
        .await
        .unwrap()
        .expect("episodes compacted");
    let interrupt = |dir: String| {
        let data = PathBuf::from(dir).join("staged.lance/data");
        let saved = data.with_file_name("saved");
        std::fs::rename(&data, &saved).unwrap();
        std::fs::write(&data, []).unwrap();
        move || {
            std::fs::remove_file(&data).unwrap();
            std::fs::rename(&saved, &data).unwrap();
        }
    };
    let restore = interrupt(passages::dir_uri(&store, &scope));
    passages::update(&held, &scope).await.unwrap_err();
    restore();
    let restore = interrupt(dedupe::dir_uri(&store, &scope));
    dedupe::update(&held, &scope).await.unwrap_err();
    restore();
    // Bob's unchanged row was carried in place (its file key written again), not copied beside
    // the original three. Forgetting each of Alice's notes wrote a new ACL commit, so neither
    // old row is a carry target.
    assert_eq!(v2(&store, &scope, TAG).await.unwrap(), (1, 3));
    finds(s, "alice", &alice, json!({}), &[]).await;
    finds(s, "carol", &carol, json!({}), &[]).await;
    // Stop again with a recorded carry and one changed row written. The next update
    // must finish the other row without duplicating the carry.
    unsafe {
        std::env::set_var(
            "AMPUP_MEMORY_TEST",
            "index_retries=0;index_chunk_rows=4;passage_dedupe_budget_secs=0",
        );
    }
    assert_eq!(dedupe::update(&held, &scope).await.unwrap(), (1, 0, 0));
    unsafe { std::env::set_var("AMPUP_MEMORY_TEST", "index_retries=0") };
    let (written, marked, _) = dedupe::update(&held, &scope).await.unwrap();
    assert!(marked > 0);
    assert_eq!(written, 1, "only the last changed row needs its body");
    let (written, marked, _) = passages::update(&held, &scope).await.unwrap();
    assert!(marked > 0);
    assert_eq!(written, 2, "the first layout also reuses Bob's row");
    assert_eq!(v2(&store, &scope, TAG).await.unwrap(), (1, 3));
    finds(s, "alice", &alice, json!({}), &[]).await;
    finds(s, "bob", &bob, json!({}), &["slack:bob"]).await;
    turn.finish().await;

    // Alice's copies erased: the text stays, held for bob's alone.
    store
        .erase_episodes(&scope, HashSet::from([a_old.clone(), a_new.clone()]))
        .await
        .unwrap();
    index(&store, &scope).await;
    assert_eq!(v2(&store, &scope, TAG).await.unwrap(), (1, 1));
    finds(s, "bob", &bob, json!({}), &["slack:bob"]).await;
    finds(s, "alice", &alice, json!({}), &[]).await;

    // Bob's erased too: no text, vector or occurrence of it is left in the index.
    store
        .erase_episodes(&scope, HashSet::from([b.clone()]))
        .await
        .unwrap();
    index(&store, &scope).await;
    assert_eq!(v2(&store, &scope, TAG).await.unwrap(), (0, 0));
    assert_eq!(files_with(&ns_index, TAG), Vec::<PathBuf>::new());
    finds(s, "bob", &bob, json!({}), &[]).await;

    // An index update lands while the version before it is open: the next search is answered from the older one,
    // which still holds the note carol deleted and the message bob stopped sharing. She reads neither, and does read
    // the note written after it was built; dave, taken out of the org since, reads nothing. Bob shares enough more that
    // she reads over a quarter of the org's episodes: the index isn't told which are hers, so only the check of each
    // hit keeps the two from her.
    let one = |source: &str, acl: &str, n: u32| {
        let body = format!("{TAG} number {n}: the release checklist of week {n}, in {n} steps.");
        let mut e = Episode::sourced(source, body.as_bytes(), &[acl]);
        e.occurred_at = now - i64::from(n) * day;
        e
    };
    let deleted = one("note:carol-deleted", "user:carol@acme.com", 3);
    let unshared = one("slack:bob-unshared", "*", 2);
    let kept: Vec<Episode> = (10..18)
        .map(|n| one(&format!("slack:bob-kept-{n}"), "*", n))
        .collect();
    let kept_sources: Vec<String> = kept.iter().map(|e| e.source.clone()).collect();
    let (deleted_id, unshared_id) = (deleted.episode_id.clone(), unshared.episode_id.clone());
    let episodes = [vec![deleted, unshared], kept].concat();
    let mut written: HashSet<String> = episodes.iter().map(|e| e.episode_id.clone()).collect();
    store.commit(&scope, "test", &episodes, &[]).await.unwrap();
    index(&store, &scope).await;
    assert_eq!(v2(&store, &scope, TAG).await.unwrap(), (10, 10));
    let with_kept = |more: &[&str]| -> HashSet<String> {
        let more = more.iter().map(|s| s.to_string());
        kept_sources.iter().cloned().chain(more).collect()
    };
    let reads_only = async |more: &[&str]| {
        let want = with_kept(more);
        let t = Instant::now();
        loop {
            let got: HashSet<String> = found(s, &carol, json!({}))
                .await
                .into_iter()
                .map(|(_, source)| source)
                .collect();
            if got == want {
                return;
            }
            assert!(
                t.elapsed() < Duration::from_secs(30),
                "carol found {got:?}, not {want:?}"
            );
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    };
    reads_only(&["note:carol-deleted", "slack:bob-unshared"]).await;
    let sources = found(s, &dave, json!({})).await;
    assert_eq!(sources.len(), 9, "dave reads what bob shared: {sources:?}");
    assert!(
        store
            .forget(&scope, "carol@acme.com", &deleted_id, |_| true)
            .await
            .unwrap()
    );
    store
        .change_acl(
            &scope,
            "bob@acme.com",
            &memstore::AclTarget::Episode(unshared_id),
            &["user:bob@acme.com".to_string()],
        )
        .await
        .unwrap();
    let new = one("note:carol-new", "user:carol@acme.com", 1);
    written.insert(new.episode_id.clone());
    store.commit(&scope, "test", &[new], &[]).await.unwrap();
    // The server has read the three changes; its open index is still the one from before them.
    reads_only(&["note:carol-new"]).await;
    let older = || memstore::stage_timing::SEARCHES_OF_OLDER_INDEX.get();
    let before = older();
    index(&store, &scope).await;
    admin(
        s,
        json!({"op": "remove_member", "org": "acme", "user": "dave@acme.com"}),
    )
    .await;
    let q = json!({"query": {"find": "passages", "text": format!("{TAG} release checklist")}});
    let (got, (status, raw)) = tokio::join!(
        found(s, &carol, json!({})),
        mcp_call(s, "?org=acme", &dave, "query_memory", q)
    );
    assert!(
        !raw.contains(TAG) && !raw.contains("slack:bob"),
        "dave reads after he was removed: {status} {raw}"
    );
    let got: HashSet<String> = got.into_iter().map(|(_, source)| source).collect();
    assert!(
        older() > before,
        "the search was answered from the older index"
    );
    assert_eq!(
        got,
        with_kept(&["note:carol-new"]),
        "the older index returned something deleted or no longer shared, or hid what is new"
    );
    // The same once the new version has taken its place.
    tokio::time::sleep(Duration::from_secs(2)).await;
    reads_only(&["note:carol-new"]).await;
    store.erase_episodes(&scope, written).await.unwrap();
    index(&store, &scope).await;
    assert_eq!(v2(&store, &scope, TAG).await.unwrap(), (0, 0));

    // The org deleted: nothing of its index is left.
    let again = episode("note:shared", "*", "deal:xdupone", now);
    store.commit(&scope, "test", &[again], &[]).await.unwrap();
    index(&store, &scope).await;
    assert_eq!(v2(&store, &scope, TAG).await.unwrap(), (1, 1));
    memstore::offboard::purge_org(&store, "svc:platform", "acme")
        .await
        .unwrap();
    assert_eq!(files_with(&index_root, TAG), Vec::<PathBuf>::new());
    assert_eq!(v2(&store, &scope, TAG).await.unwrap(), (0, 0));
}
