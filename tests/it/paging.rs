//! Pages read the memory their first page read, end to end on a real `memstore serve` over HTTP:
//! typed-query cursors and `/search` pages (`k` up to 500, an offset or a cursor) neither repeat nor skip
//! rows when a commit lands between them, or an index update, while a fresh query sees the commit.

use std::time::{Duration, Instant};

use memstore::server::{Options, serve_with};
use memstore::{Episode, Fact, MAIN, Scope, Store, platform};
use serde_json::{Value, json};

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A memory committed straight to `scope` on `branch`: an episode and a fact carrying `tag`.
async fn seed(store: &Store, scope: &Scope, branch: &str, tag: &str) -> String {
    let ep = Episode::new(
        "pagerduty",
        format!("incident note: {tag} checkout latency").as_bytes(),
        &["*"],
    );
    let f = Fact::new(
        &format!("service:{tag}"),
        "symptom",
        &format!("{tag} checkout latency"),
    )
    .from_episodes(&[&ep]);
    store
        .commit_on(scope, branch, "test", std::slice::from_ref(&ep), &[f])
        .await
        .unwrap();
    ep.episode_id
}

/// A POST with these headers: the status and the answer.
async fn post(url: &str, headers: &[(&str, &str)], body: Value) -> (u16, String) {
    let mut r = reqwest::Client::new().post(url).body(body.to_string());
    for (k, v) in headers {
        r = r.header(*k, *v);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

/// Page 1 of a typed query and of a search, then a
/// commit that would land in the results, then the later pages by cursor: together they are exactly the
/// answer as it was before the commit, with nothing repeated or skipped, while a fresh query sees the new
/// fact. `/search` takes `k` up to 500 and an offset as well as a cursor.
#[tokio::test(flavor = "multi_thread")]
async fn pages_read_the_memory_their_first_page_read() {
    // Its index location is set in the environment (below), which no other test may see.
    if !crate::own_process("paging::pages_read_the_memory_their_first_page_read") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let warehouse = dir.path().join("warehouse");
    std::fs::create_dir_all(&warehouse).unwrap();
    unsafe {
        std::env::set_var("MEMSTORE_INDEX_URI", dir.path().join("index"));
        std::env::remove_var("MEMSTORE_CALLER_IDENTITY");
    }
    let catalog = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    for i in 0..8 {
        seed(&store, &Scope::Org, MAIN, &format!("svc{i}")).await;
    }
    // Indexed, so pages search the index; it is updated again between pages below.
    memstore::search::update(&store, &Scope::Org).await.unwrap();
    let port = free_port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec!["acme".into()],
        Options {
            catalog: Some(catalog.clone()),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while reqwest::get(s).await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let query = |q: Value| async move {
        let (status, body) = post(&format!("{s}/query"), &[], json!({"data": [[0, q]]})).await;
        assert_eq!(status, 200, "{body}");
        serde_json::from_str::<Value>(&body).unwrap()["data"][0][1].clone()
    };
    let ids = |v: &Value| -> Vec<String> {
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.to_string())
            .collect()
    };
    let search = |page: Value, k: u64| async move {
        let (status, body) = post(
            &format!("{s}/search"),
            &[],
            json!({"data": [[0, "checkout latency", k, -1, 0, page]]}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        serde_json::from_str::<Value>(&body).unwrap()["data"][0][1].clone()
    };
    let hit_ids = |v: &Value| -> Vec<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|h| h["fact_id"].as_str().unwrap().to_string())
            .collect()
    };

    // The whole answers before the commit, and the first pages.
    let facts_q = json!({"find": "facts", "time": "all", "limit": 100});
    let all_before = ids(&query(facts_q.clone()).await);
    assert_eq!(all_before.len(), 8);
    let page1 = query(json!({"find": "facts", "time": "all", "limit": 3})).await;
    let mut cursor = page1["cursor"].clone();
    assert!(cursor.is_string(), "{page1}");
    let mut paged = ids(&page1);
    assert_eq!(
        hit_ids(&search(Value::Null, 500).await).len(),
        8,
        "k up to 500"
    );
    let s1 = search(json!(0), 3).await;
    let mut s_cursor = s1["cursor"].clone();
    let mut s_paged = hit_ids(&s1["hits"]);
    // The whole search as page 1 read it: its cursor from the top. (Recency ranks as of page 1's moment; a
    // search issued at another moment may order near-ties otherwise.)
    let c = s_cursor.as_str().unwrap();
    let from_top = json!(format!("0.{}", c.split_once('.').unwrap().1));

    // A commit that would land in both answers; the server sees it before the next pages are asked for.
    seed(&store, &Scope::Org, MAIN, "aardvark").await;
    memstore::search::update(&store, &Scope::Org).await.unwrap();
    let waited = Instant::now();
    loop {
        let now = query(facts_q.clone()).await;
        if ids(&now).len() == 9 {
            break;
        }
        assert!(
            waited.elapsed() < Duration::from_secs(15),
            "never saw the new fact: {now}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    while let Some(c) = cursor.as_str().map(String::from) {
        let page = query(json!({"find": "facts", "time": "all", "limit": 3, "cursor": c})).await;
        paged.extend(ids(&page));
        cursor = page["cursor"].clone();
    }
    assert_eq!(paged, all_before, "query pages repeated or skipped a row");
    let search_before = hit_ids(&search(from_top, 500).await["hits"]);
    assert_eq!(
        search_before.len(),
        8,
        "a cursor reads without the later commit"
    );
    assert_eq!(
        s_paged,
        search_before[..3],
        "the first page is the first three"
    );
    while let Some(c) = s_cursor.as_str().map(String::from) {
        let page = search(json!(c), 3).await;
        s_paged.extend(hit_ids(&page["hits"]));
        s_cursor = page["cursor"].clone();
    }
    assert_eq!(
        s_paged, search_before,
        "search pages repeated or skipped a hit"
    );
    assert_eq!(
        hit_ids(&search(Value::Null, 500).await).len(),
        9,
        "a fresh search sees the new fact"
    );

    // An offset pages too; a cursor of another search is refused.
    let off = search(json!(6), 3).await;
    assert_eq!(hit_ids(&off["hits"]).len(), 3, "{off}");
    let (status, _) = post(
        &format!("{s}/search"),
        &[],
        json!({"data": [[0, "another query", 3, -1, 0, s1["cursor"]]]}),
    )
    .await;
    assert_eq!(status, 400, "a cursor of another search");

    // An index update between pages: a search's later pages rank with the index its first page searched.
    // "quokka" is rarer than "wombat" now, so the quokka note ranks first by keyword; thirty more indexed
    // quokkas would make it the commoner word.
    let note = |entity: &str, value: &str| {
        let ep = Episode::new("notes", format!("{entity}: {value}").as_bytes(), &["*"]);
        let f = Fact::new(entity, "says", value).from_episodes(&[&ep]);
        (ep, f)
    };
    let (eps, facts): (Vec<Episode>, Vec<Fact>) = [
        note("note:x", "quokka"),
        note("note:y", "wombat"),
        note("note:z", "wombat"),
    ]
    .into_iter()
    .unzip();
    store
        .commit(&Scope::Org, "test", &eps, &facts)
        .await
        .unwrap();
    memstore::search::update(&store, &Scope::Org).await.unwrap();
    let words = |page: Value, k: u64| async move {
        let (status, body) = post(
            &format!("{s}/search"),
            &[],
            json!({"data": [[0, "quokka wombat", k, -1, 0, page]]}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        serde_json::from_str::<Value>(&body).unwrap()["data"][0][1].clone()
    };
    let waited = Instant::now();
    let w1 = loop {
        let w1 = words(json!(0), 1).await;
        if w1["hits"][0]["entity"] == "note:x" {
            break w1;
        }
        assert!(waited.elapsed() < Duration::from_secs(15), "{w1}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let mut w_paged = hit_ids(&w1["hits"]);
    let mut w_cursor = w1["cursor"].clone();
    let (eps, facts): (Vec<Episode>, Vec<Fact>) = (0..30)
        .map(|i| note(&format!("note:q{i}"), "quokka"))
        .unzip();
    store
        .commit(&Scope::Org, "test", &eps, &facts)
        .await
        .unwrap();
    memstore::search::update(&store, &Scope::Org).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await; // past the server's staleness window
    let c = w_cursor.as_str().unwrap();
    let w_before =
        hit_ids(&words(json!(format!("0.{}", c.split_once('.').unwrap().1)), 500).await["hits"]);
    assert_eq!(w_paged, w_before[..1], "the first page is the first hit");
    while let Some(c) = w_cursor.as_str().map(String::from) {
        let page = words(json!(c), 2).await;
        w_paged.extend(hit_ids(&page["hits"]));
        w_cursor = page["cursor"].clone();
    }
    assert_eq!(
        w_paged, w_before,
        "pages after an index update repeated or skipped a hit"
    );
}
