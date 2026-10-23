//! Browsing a goal's compiled skills (`/browse` at `skills/…`), as the memory UI does it. A real `memstore
//! serve` over HTTP on a local catalog; goal `deals` compiled on its own branch `deals`, as `goal compile` leaves
//! it: a skill everyone may read with its AIP graph and the index naming it, and one compiled from a source only
//! bob may read, with its own index (`index~<hash>`) and no graph yet.
//!
//! On main there are no skills, so alice's root has no `skills/`, and `branches` tells her where they are. On
//! the branch she walks `skills/deals`: the index and the skill with when it applies, then the skill's markdown
//! (the compiler's own first line dropped) with its AIP graph. Bob's skill and index are nowhere in what she
//! gets, and reading them by path is 404; bob finds both, and his skill shows it has no graph.

use std::time::{Duration, Instant};

use memstore::auth::{self, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{Episode, MAIN, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const ALICE_KEY: &str = "msk_alice_for_browse_skills";
const BOB_KEY: &str = "msk_bob_for_browse_skills";

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn key_row(id: &str, key: &str, user: &str) -> Value {
    json!({"id": id, "sha256": auth::hex(&sha2::Sha256::digest(key.as_bytes())), "user": user,
           "admin": false})
}

/// One version of a compiled document, as `crate::compile` writes it.
fn doc(key: &str, body: &str, acl: &[&str]) -> Episode {
    Episode::sourced("compile:deals", body.as_bytes(), acl).version_of(key)
}

/// A `/browse` request on `branch` as `bearer`: the HTTP status and the answer.
async fn browse(server: &str, bearer: &str, branch: &str, req: Value) -> (u16, Value) {
    let r = reqwest::Client::new()
        .post(format!("{server}/browse?branch={branch}"))
        .bearer_auth(bearer)
        .body(req.to_string())
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

async fn ls(server: &str, bearer: &str, branch: &str, path: &[&str]) -> Value {
    let (status, v) = browse(server, bearer, branch, json!({"op": "ls", "path": path})).await;
    assert_eq!(status, 200, "{path:?} on {branch}: {v}");
    v
}

fn names(v: &Value) -> Vec<String> {
    v["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect()
}

fn child<'a>(v: &'a Value, name: &str) -> &'a Value {
    v["children"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("no {name} in {v}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reader_browses_a_goals_compiled_skills_on_its_branch_and_sees_only_what_they_may_read() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();

    let email = Episode::sourced("email:hubspot:m1", b"Thursday works better.", &["*"]);
    store
        .commit(&scope, "connector", &[email], &[])
        .await
        .unwrap();
    store.create_branch(&scope, "deals", "admin").await.unwrap();
    let skill = "<!-- memstore skill {\"slug\":\"finalize-meeting-time\"} -->\n\
        # Finalize meeting time\n\n**When:** a prospect pushes back on a proposed time\n\n**Steps:**\n\
        1. Offer two new times.\n\n**Sources:** email:hubspot:m1\n";
    let graph = json!({"aip": "0.3", "name": "finalize-meeting-time", "steps": [{"description": "Offer two new times."}]});
    let index = "# Skills for goal `deals`\n\nOne line per skill: when to use it, then its AIP graph.\n\n\
        - `finalize-meeting-time`: a prospect pushes back on a proposed time (`goals/deals/aip/finalize-meeting-time`)\n";
    let bobs = "<!-- memstore skill {\"slug\":\"xsecret-escalation~ab12\"} -->\n# Escalate\n\n**When:** xsecretwhen\n";
    let bobs_index = "# Skills for goal `deals`\n\n- `xsecret-escalation~ab12`: xsecretwhen (`goals/deals/aip/xsecret-escalation~ab12`)\n";
    let bob = ["user:bob@acme.com"];
    let docs = vec![
        doc("goals/deals/skills/finalize-meeting-time", skill, &["*"]),
        doc(
            "goals/deals/aip/finalize-meeting-time",
            &graph.to_string(),
            &["*"],
        ),
        doc("goals/deals/skills/index", index, &["*"]),
        doc("goals/deals/skills/xsecret-escalation~ab12", bobs, &bob),
        doc("goals/deals/skills/index~ab12", bobs_index, &bob),
    ];
    store
        .commit_on(&scope, "deals", "compile:deals", &docs, &[])
        .await
        .unwrap();

    let keys = json!([
        key_row("alice", ALICE_KEY, "alice@acme.com"),
        key_row("bob", BOB_KEY, "bob@acme.com"),
    ]);
    let port = free_port();
    tokio::spawn(serve_with(
        port,
        scope.clone(),
        vec![],
        Options {
            catalog: Some(catalog),
            token_auth: Some(TokenAuth::new(Some(&keys.to_string()), None).unwrap()),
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
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The server reads a snapshot up to ~1 s old: wait until the skills reach alice.
    let t = Instant::now();
    let root = loop {
        let root = ls(s, ALICE_KEY, "deals", &[]).await;
        if names(&root).contains(&"skills".to_string()) {
            break root;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "skills never showed: {root}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let mut seen_by_alice = vec![root.to_string()];

    // Main has no skills: no skills/ there, and `branches` says which branch has them.
    assert_eq!(
        names(&ls(s, ALICE_KEY, MAIN, &[]).await),
        ["entities", "sources"]
    );
    let (status, branches) = browse(s, ALICE_KEY, MAIN, json!({"op": "branches"})).await;
    assert_eq!(status, 200, "{branches}");
    assert_eq!(
        branches["branches"],
        json!([{"name": "main", "skills": 0}, {"name": "deals", "skills": 1}])
    );

    // On the branch: skills/, counted from what alice may read, one folder per goal.
    assert_eq!(names(&root), ["entities", "skills", "sources"]);
    assert_eq!(child(&root, "skills")["count"], 1, "{root}");
    let goals = ls(s, ALICE_KEY, "deals", &["skills"]).await;
    assert_eq!(names(&goals), ["deals"]);
    assert_eq!(child(&goals, "deals")["path"], json!(["skills", "deals"]));

    // The goal: its index and each skill with when it applies.
    let deals = ls(s, ALICE_KEY, "deals", &["skills", "deals"]).await;
    assert_eq!(names(&deals), ["finalize-meeting-time", "index"]);
    let idx = child(&deals, "index");
    assert_eq!(idx["kind"], "skill_index");
    assert_eq!(idx["count"], 1);
    let sk = child(&deals, "finalize-meeting-time");
    assert_eq!(sk["kind"], "skill");
    assert_eq!(sk["when"], "a prospect pushes back on a proposed time");
    assert_eq!(
        sk["path"],
        json!(["skills", "deals", "finalize-meeting-time"])
    );
    seen_by_alice.extend([goals.to_string(), deals.to_string()]);

    // A skill: its markdown, without the compiler's first line, and its AIP graph.
    let one = ls(
        s,
        ALICE_KEY,
        "deals",
        &["skills", "deals", "finalize-meeting-time"],
    )
    .await;
    assert_eq!(one["kind"], "skill");
    assert_eq!(one["goal"], "deals");
    assert!(
        one["markdown"]
            .as_str()
            .unwrap()
            .starts_with("# Finalize meeting time\n"),
        "{one}"
    );
    assert_eq!(one["aip"], graph);
    let read = ls(s, ALICE_KEY, "deals", &["skills", "deals", "index"]).await;
    assert_eq!(read["kind"], "skill_index");
    assert_eq!(read["markdown"], index);
    assert!(read.get("aip").is_none(), "{read}");
    seen_by_alice.extend([one.to_string(), read.to_string()]);

    // Bob's skill and index are nowhere in what alice got, and reading them is 404, as for nothing there.
    for v in &seen_by_alice {
        assert!(!v.contains("xsecret"), "bob's skill reached alice: {v}");
    }
    for name in ["xsecret-escalation~ab12", "index~ab12"] {
        let (status, v) = browse(
            s,
            ALICE_KEY,
            "deals",
            json!({"op": "ls", "path": ["skills", "deals", name]}),
        )
        .await;
        assert_eq!(status, 404, "{name}: {v}");
    }
    // Nor on main, where the skills aren't.
    let (status, _) = browse(
        s,
        ALICE_KEY,
        MAIN,
        json!({"op": "ls", "path": ["skills", "deals"]}),
    )
    .await;
    assert_eq!(status, 404);

    // Bob, who may read it, finds it with its own index, and it has no graph yet.
    let (_, branches) = browse(s, BOB_KEY, MAIN, json!({"op": "branches"})).await;
    assert_eq!(
        branches["branches"][1],
        json!({"name": "deals", "skills": 2})
    );
    let deals = ls(s, BOB_KEY, "deals", &["skills", "deals"]).await;
    assert_eq!(
        names(&deals),
        [
            "finalize-meeting-time",
            "index",
            "index~ab12",
            "xsecret-escalation~ab12"
        ]
    );
    assert_eq!(
        child(&deals, "xsecret-escalation~ab12")["when"],
        "xsecretwhen"
    );
    let his = ls(
        s,
        BOB_KEY,
        "deals",
        &["skills", "deals", "xsecret-escalation~ab12"],
    )
    .await;
    assert_eq!(his["markdown"], "# Escalate\n\n**When:** xsecretwhen\n");
    assert_eq!(his["aip"], Value::Null);

    // A page at a time, by name.
    let (_, first) = browse(
        s,
        BOB_KEY,
        "deals",
        json!({"op": "ls", "path": ["skills", "deals"], "limit": 2}),
    )
    .await;
    assert_eq!(names(&first), ["finalize-meeting-time", "index"]);
    assert_eq!(first["next"], "index");
    let (_, rest) = browse(
        s,
        BOB_KEY,
        "deals",
        json!({"op": "ls", "path": ["skills", "deals"], "after": "index"}),
    )
    .await;
    assert_eq!(names(&rest), ["index~ab12", "xsecret-escalation~ab12"]);
}
