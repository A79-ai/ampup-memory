//! A real server and persisted local catalog: ordinary writes cannot bypass an entity owner,
//! and an authenticated owner publishes only the immutable revision they reviewed.

use crate::isolation::{ADMIN_KEY, CLIENT_ID, admin, id_token, post, start_idp};
use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{Episode, Fact, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;
use std::slice::from_ref;
use std::time::{Duration, Instant};

/// An operator's key whose name is that of a member of the org.
const OPERATOR_ALICE: &str = "msk_operator_alice_key_for_tests";

struct Env {
    _dir: tempfile::TempDir,
    store: Store,
    scope: Scope,
    url: String,
    alice: String,
    bob: String,
    carol: String,
    foreign: String,
    issuer: String,
}

impl Env {
    async fn start() -> Self {
        Self::open(tempfile::tempdir().unwrap(), true).await
    }

    async fn open(dir: tempfile::TempDir, initialize: bool) -> Self {
        let catalog = platform::local_dir(dir.path()).await.unwrap();
        let store = Store::new(catalog.clone())
            .with_index_base(dir.path().join("index").display().to_string());
        store.ensure_scope(&Scope::Org).await.unwrap();
        let issuer = start_idp().await;
        let keys = json!([{"id":"platform","sha256":auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),"user":"svc:platform","admin":true},{"id":"alice","sha256":auth::hex(&sha2::Sha256::digest(OPERATOR_ALICE.as_bytes())),"user":"alice@acme.com","admin":true}]);
        let auth = TokenAuth::new(Some(&keys.to_string()), None)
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
                token_auth: Some(auth),
                ..Default::default()
            },
        ));
        let env = Self {
            _dir: dir,
            store,
            scope: Scope::org("acme").unwrap(),
            url: format!("http://127.0.0.1:{port}"),
            alice: id_token(&issuer, "alice@acme.com"),
            bob: id_token(&issuer, "bob@acme.com"),
            carol: id_token(&issuer, "carol@acme.com"),
            foreign: id_token(&issuer, "eve@other.com"),
            issuer,
        };
        let start = Instant::now();
        loop {
            if reqwest::get(format!("{}/health", env.url)).await.is_ok() {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(30));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if initialize {
            for change in [
                json!({"op":"create_org","org":"acme","admin":"alice@acme.com"}),
                json!({"op":"invite","org":"acme","members":[{"user":"bob@acme.com"},{"user":"carol@acme.com"}]}),
                json!({"op":"create_org","org":"other","admin":"eve@other.com"}),
                json!({"op":"set_schema","org":"acme","schema":{"name":"policies","types":{"policy":{"predicates":{"refund_days":{"type":"string"},"applies_to":{"type":"ref","to":["policy"]}}}}}}),
            ] {
                admin(&env.url, change).await;
            }
        }
        env
    }

    async fn call(&self, token: &str, mut req: Value) -> (u16, Value) {
        if req["org"].is_null() {
            req["org"] = "acme".into();
        }
        let (status, body) = post(&format!("{}/admin", self.url), token, &req).await;
        (
            status,
            serde_json::from_str(&body).unwrap_or(json!({"raw":body})),
        )
    }

    async fn ok(&self, token: &str, req: Value) -> Value {
        let (status, body) = self.call(token, req.clone()).await;
        assert_eq!(status, 200, "{req}: {body}");
        body["result"].clone()
    }

    async fn seed(&self, entity: &str, days: &str) -> (Episode, Fact) {
        let ep = Episode::sourced(
            &format!("policy:{entity}:{days}"),
            format!("{entity} refund days {days}").as_bytes(),
            &["group:acme.all"],
        );
        let f = Fact::new(entity, "refund_days", days).from_episodes(&[&ep]);
        self.store
            .commit(&self.scope, "seed", from_ref(&ep), from_ref(&f))
            .await
            .unwrap();
        (ep, f)
    }

    async fn draft(&self, branch: &str, entity: &str, days: &str) -> (Episode, Fact) {
        self.store
            .create_branch(&self.scope, branch, "agent")
            .await
            .unwrap();
        let ep = Episode::sourced(
            &format!("policy:{branch}"),
            format!("{entity} refund days {days}").as_bytes(),
            &["group:acme.all"],
        );
        let f = Fact::new(entity, "refund_days", days).from_episodes(&[&ep]);
        self.store
            .commit_on(&self.scope, branch, "agent", from_ref(&ep), from_ref(&f))
            .await
            .unwrap();
        (ep, f)
    }

    async fn proposed(&self, branch: &str) -> Value {
        self.ok(&self.bob, json!({"op":"propose_branch","branch":branch}))
            .await
    }

    async fn decide(&self, token: &str, proposal: &Value, decision: &str) -> (u16, Value) {
        self.call(token,json!({"op":"review_proposal","proposal":proposal["proposal"]["id"],"digest":proposal["proposal"]["digest"],"decision":decision})).await
    }

    async fn reads(&self, wanted: impl ToString, forbidden: impl ToString) {
        let (wanted, forbidden) = (&*wanted.to_string(), &*forbidden.to_string());
        let start = Instant::now();
        loop {
            let (status, body) = post(
                &format!("{}/query?org=acme", self.url),
                &self.bob,
                &json!({"data":[[0,{"find":"facts","limit":500}]]}),
            )
            .await;
            assert_eq!(status, 200, "{body}");
            if body.contains(wanted) && !body.contains(forbidden) {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "wanted {wanted}, not {forbidden}: {body}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_owner_publishes_the_reviewed_revision() {
    let e = Env::start().await;
    let entity = "policy:refund-window";
    let (_, old) = e.seed(entity, "thirty").await;
    let owner = e
        .ok(
            &e.alice,
            json!({"op":"set_entity_owner","entity":entity,"owner":"bob@acme.com"}),
        )
        .await;
    assert_eq!(owner["user"], "bob@acme.com");
    let (ep, new) = e.draft("refund-update", entity, "fourteen").await;
    // Both the ordinary grouped writer and the separate merge path must refuse an owner actor string.
    let denied = e
        .store
        .commit(&e.scope, "bob@acme.com", from_ref(&ep), from_ref(&new))
        .await
        .unwrap_err();
    assert!(
        denied.to_string().contains("owner approval required"),
        "{denied:#}"
    );
    assert!(
        e.store
            .merge(&e.scope, "refund-update", "memstore:session-merge")
            .await
            .is_err()
    );
    e.reads(&old.fact_id, &new.fact_id).await;
    let p = e.proposed("refund-update").await;
    assert_eq!(p["status"], "pending_review");
    assert_eq!(
        e.proposed("refund-update").await["proposal"]["id"],
        p["proposal"]["id"]
    );
    // Neither a member who isn't its owner nor another org's admin decides it (an admin of its org may: below).
    for token in [&e.carol, &e.foreign] {
        let (status, body) = e.decide(token, &p, "approve").await;
        assert_eq!(status, 403, "{body}");
    }
    // The inbox shows the proposal to a member who may read its evidence, with what it changes and the
    // value main holds now; the graph marks the owned entity.
    let inbox = e.ok(&e.carol, json!({"op":"list_proposals"})).await;
    let row = &inbox["proposals"][0];
    assert_eq!(row["id"], p["proposal"]["id"]);
    assert_eq!(row["status"], "pending_review");
    assert_eq!(row["entities"], json!([entity]));
    assert_eq!(row["required_owners"], json!(["bob@acme.com"]));
    assert!(row["created_at"].as_i64().unwrap() > 0, "{row}");
    assert_eq!(p["proposal"]["changes"][0]["before"], "thirty");
    assert_eq!(p["proposal"]["changes"][0]["value"], "fourteen");
    assert_eq!(p["evidence_details"][0]["readable"], true);
    assert_eq!(
        e.ok(
            &e.carol,
            json!({"op":"list_proposals","entity":"policy:other"})
        )
        .await["proposals"],
        json!([])
    );
    let graph = e.ok(&e.carol, json!({"op":"entity_graph"})).await;
    let node = graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == entity)
        .unwrap();
    assert_eq!(node["owner"], "bob@acme.com");
    assert_eq!(node["pending"], json!([p["proposal"]["id"]]));
    let (status, body) = e.decide(&e.bob, &p, "approve").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["status"], "published");
    assert!(
        body["result"]["published_at"].as_i64().unwrap() > 0,
        "{body}"
    );
    assert_eq!(body["result"]["decisions"][0]["user"], "bob@acme.com");
    assert_eq!(body["result"]["decisions"][0]["approve"], true);
    assert!(body["result"]["decisions"][0]["at"].as_i64().unwrap() > 0);
    e.reads(&new.fact_id, &old.fact_id).await;
    // Retrying after a lost response is idempotent.
    let before = e.store.branch_heads(&e.scope).await.unwrap();
    assert_eq!(e.decide(&e.bob, &p, "approve").await.0, 200);
    assert_eq!(e.store.branch_heads(&e.scope).await.unwrap(), before);
    // A fresh Store (cold caches) reads ownership and decisions from the same persisted catalog.
    let reopened = Store::new(e.store.catalog()).with_index_base(e.store.index_base().to_string());
    assert_eq!(
        reopened.entity_owners(&e.scope).await.unwrap()[0].user,
        "bob@acme.com"
    );
    let review = reopened
        .proposal(
            &e.scope,
            p["proposal"]["id"].as_str().unwrap(),
            &memstore::Principal::new("bob@acme.com", &["acme.all"]),
        )
        .await
        .unwrap();
    assert_eq!(review.status, "published");
}

#[tokio::test(flavor = "multi_thread")]
async fn edits_rejections_and_transfers_cannot_reuse_approval() {
    let e = Env::start().await;
    let entity = "policy:refund-window";
    e.seed(entity, "thirty").await;
    let owner = e
        .ok(
            &e.alice,
            json!({"op":"set_entity_owner","entity":entity,"owner":"bob@acme.com"}),
        )
        .await;
    let (ep, _) = e.draft("edit", entity, "fourteen").await;
    let p = e.proposed("edit").await;
    let changed = Fact::new(entity, "refund_days", "seven").from_episodes(&[&ep]);
    e.store
        .commit_on(&e.scope, "edit", "agent", &[], &[changed])
        .await
        .unwrap();
    assert_eq!(e.decide(&e.bob, &p, "approve").await.0, 403);
    let stale = e
        .ok(
            &e.carol,
            json!({"op":"get_proposal","proposal":p["proposal"]["id"]}),
        )
        .await;
    assert_eq!(stale["status"], "stale");
    assert_eq!(stale["stale_reason"], "draft_changed");
    let p = e.proposed("edit").await;
    let (status, body) = e
        .call(
            &e.bob,
            json!({"op":"review_proposal","proposal":p["proposal"]["id"],"digest":p["proposal"]["digest"],"decision":"reject","note":"Seven is the pilot's number, not policy."}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["status"], "rejected");
    assert_eq!(
        body["result"]["decisions"][0]["note"],
        "Seven is the pilot's number, not policy."
    );
    assert_eq!(
        e.ok(&e.carol, json!({"op":"list_proposals"})).await["proposals"][0]["rejected_by"],
        "bob@acme.com"
    );
    assert_eq!(e.decide(&e.bob, &p, "approve").await.0, 403);
    assert!(
        e.store
            .merge(&e.scope, "edit", "bob@acme.com")
            .await
            .is_err()
    );
    assert_eq!(e.proposed("edit").await["status"], "rejected");
    e.draft("transfer", entity, "twenty").await;
    let transfer = e.proposed("transfer").await;
    let change = json!({"op":"set_entity_owner","entity":entity,"owner":"carol@acme.com","revision":owner["revision"]});
    assert_eq!(e.call(&e.alice, change.clone()).await.0, 403);
    e.ok(&e.bob, change.clone()).await;
    assert_eq!(e.decide(&e.bob, &transfer, "approve").await.0, 403);
    assert_eq!(e.call(&e.bob, change).await.0, 403);
    let current = e.proposed("transfer").await;
    assert_eq!(e.decide(&e.carol, &current, "approve").await.0, 200);
    // Removing the owner: not a member who is neither owner nor admin, not with a stale revision; the
    // admin may, and afterwards the entity's changes publish without review again.
    let owners = e.ok(&e.alice, json!({"op":"entity_owners"})).await;
    let revision = owners[0]["revision"].clone();
    assert!(owners[0]["since"].as_i64().unwrap() > 0, "{owners}");
    let remove = json!({"op":"remove_entity_owner","entity":entity,"revision":revision});
    assert_eq!(e.call(&e.bob, remove.clone()).await.0, 403);
    assert_eq!(
        e.call(
            &e.alice,
            json!({"op":"remove_entity_owner","entity":entity,"revision":"stale"})
        )
        .await
        .0,
        403
    );
    e.ok(&e.alice, remove).await;
    assert_eq!(
        e.ok(&e.alice, json!({"op":"entity_owners"})).await,
        json!([])
    );
    let (ep, free) = e.draft("unowned", entity, "ninety").await;
    e.store
        .commit(&e.scope, "agent", from_ref(&ep), from_ref(&free))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn protected_side_writes_and_multi_owner_changes_are_gated() {
    let e = Env::start().await;
    let (old, old_fact) = e.seed("policy:refund-window", "thirty").await;
    e.seed("policy:returns", "sixty").await;
    for (entity, owner) in [
        ("policy:refund-window", "bob@acme.com"),
        ("policy:returns", "carol@acme.com"),
    ] {
        e.ok(
            &e.alice,
            json!({"op":"set_entity_owner","entity":entity,"owner":owner}),
        )
        .await;
    }
    let close = [(&old_fact.fact_id, memstore::now_micros(), &old)];
    // The exact signature is the normal closure API, not a governance-specific test hook.
    assert!(
        e.store
            .close_facts(&e.scope, memstore::MAIN, "agent", &close)
            .await
            .is_err()
    );
    let schema = e
        .store
        .schema(&e.scope, memstore::MAIN)
        .await
        .unwrap()
        .unwrap();
    assert!(
        e.store
            .set_schema(&e.scope, memstore::MAIN, "bob@acme.com", &schema, false)
            .await
            .is_err()
    );
    // A shared document waits for the owners of what it touches (an owned entity it is about), not for every owner
    // in the scope: advice that names no owned entity lands.
    let note = Episode::new("advice:learn", b"refund advice", &["group:acme.all"])
        .version_of("advice/refunds")
        .with_about(&["policy:refund-window"]);
    assert!(
        e.store
            .commit(&e.scope, "advice:learn", &[note], &[])
            .await
            .is_err()
    );
    let unrelated = Episode::new("advice:learn", b"review advice", &["group:acme.all"])
        .version_of("advice/code-review");
    e.store
        .commit(&e.scope, "advice:learn", &[unrelated], &[])
        .await
        .unwrap();
    // An unrelated fact remains writable in the same scope, but a new incoming relation is governed.
    let (shipping, _) = e.seed("policy:shipping", "five").await;
    let relation = Fact::new("policy:shipping", "applies_to", "policy:refund-window")
        .from_episodes(&[&shipping]);
    let denied = e
        .store
        .commit(&e.scope, "agent", &[], &[relation])
        .await
        .unwrap_err();
    assert!(
        denied.to_string().contains("owner approval required"),
        "{denied:#}"
    );
    let copied = Fact::new("policy:copy", "refund_days", "thirty").from_episodes(&[&old]);
    let denied = e
        .store
        .commit(&e.scope, "agent", &[], &[copied])
        .await
        .unwrap_err();
    assert!(
        denied.to_string().contains("owner approval required"),
        "{denied:#}"
    );
    let denied = e
        .store
        .merge_subjects(&e.scope, "agent", "policy:refund-window", "policy:shipping")
        .await
        .unwrap_err();
    assert!(
        denied.to_string().contains("ownership migration"),
        "{denied:#}"
    );
    let (ep, _) = e.draft("both", "policy:refund-window", "fourteen").await;
    let second = Fact::new("policy:returns", "refund_days", "twenty").from_episodes(&[&ep]);
    e.store
        .commit_on(&e.scope, "both", "agent", &[], &[second])
        .await
        .unwrap();
    let p = e.proposed("both").await;
    assert_eq!(
        p["proposal"]["required_owners"].as_array().unwrap().len(),
        2
    );
    let (status, body) = e.decide(&e.bob, &p, "approve").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["status"], "pending_review");
    assert!(
        e.store
            .merge(&e.scope, "both", "alice@acme.com")
            .await
            .is_err()
    );
    let (status, body) = e.decide(&e.carol, &p, "approve").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["status"], "published");
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_bases_require_a_new_review_and_private_evidence_none_until_shared() {
    let e = Env::start().await;
    let entity = "policy:refund-window";
    let (before, _) = e.seed(entity, "thirty").await;
    // Another entity links to it, so its name (given below) shows on that one's page too.
    let link = Episode::sourced(
        "policy:shipping:link",
        b"shipping follows the refund window",
        &["group:acme.all"],
    );
    let linked = Fact::new("policy:shipping", "applies_to", entity).from_episodes(&[&link]);
    e.store
        .commit(&e.scope, "seed", from_ref(&link), from_ref(&linked))
        .await
        .unwrap();
    e.ok(
        &e.alice,
        json!({"op":"set_entity_owner","entity":entity,"owner":"bob@acme.com"}),
    )
    .await;
    e.draft("stale-base", entity, "fourteen").await;
    let p = e.proposed("stale-base").await;
    // Main moving on elsewhere (a busy main: extraction commits every few seconds) leaves the review current.
    e.seed("policy:shipping", "five").await;
    let still = e
        .ok(
            &e.bob,
            json!({"op":"get_proposal","proposal":p["proposal"]["id"]}),
        )
        .await;
    assert_eq!(still["status"], "pending_review", "{still}");
    // Changing who reads what the owner reviewed as "before" voids it.
    e.store
        .change_acl(
            &e.scope,
            "source",
            &memstore::AclTarget::Episode(before.episode_id.clone()),
            &["user:bob@acme.com".into(), "user:alice@acme.com".into()],
        )
        .await
        .unwrap();
    assert_eq!(e.decide(&e.bob, &p, "approve").await.0, 403);
    let fresh = e.proposed("stale-base").await;
    assert_ne!(fresh["proposal"]["digest"], p["proposal"]["digest"]);
    assert_eq!(e.decide(&e.bob, &fresh, "approve").await.0, 200);

    e.store
        .create_branch(&e.scope, "private", "agent")
        .await
        .unwrap();
    let private = Episode::new(
        "private:note",
        b"private refund policy",
        &["user:carol@acme.com"],
    );
    let private_id = private.episode_id.clone();
    let fact = Fact::new(entity, "refund_days", "xprivate-value").from_episodes(&[&private]);
    let private_fact = fact.fact_id.clone();
    // Its display name too: pages name an entity by it (the graph, the Explorer's list, its page, its links), so
    // whoever can't read the note must never see it there either.
    let name = Fact::new(entity, "_name", "xprivate-value name").from_episodes(&[&private]);
    e.store
        .commit_on(&e.scope, "private", "agent", &[private], &[fact, name])
        .await
        .unwrap();
    // Only Carol reads it, so it changes nothing Bob or anyone else reads: nothing for him to review (he couldn't
    // read its evidence), and it merges as it is.
    let (status, body) = e
        .call(&e.bob, json!({"op":"propose_branch","branch":"private"}))
        .await;
    assert_ne!(status, 200, "{body}");
    assert!(!body.to_string().contains("xprivate-value"), "{body}");
    e.store.merge(&e.scope, "private", "agent").await.unwrap();
    // Recorded in conflict with a value everyone reads: the conflict is listed to a reader of both facts only.
    let (_, public) = e.seed("policy:shipping", "fifteen").await;
    let mut record = Episode::sourced(
        &format!("{}test", memstore::conflicts::SOURCE),
        format!("{} {private_fact}", public.fact_id).as_bytes(),
        &[memstore::conflicts::ACL],
    );
    record.document = Some(format!(
        "{}{}/{private_fact}",
        memstore::conflicts::PREFIX,
        public.fact_id
    ));
    e.store
        .commit(&e.scope, "reconcile", &[record], &[])
        .await
        .unwrap();
    // Its facts, and everywhere it is named: the type's list, its page, the page of one linking to it, the graph.
    let read = |token: String| {
        let url = e.url.clone();
        async move {
            let mut all = String::new();
            for (path, body) in [
                (
                    "browse",
                    json!({"org":"acme","op":"ls","path":["entities","policy","refund-window"]}),
                ),
                (
                    "browse",
                    json!({"org":"acme","op":"ls","path":["entities","policy"]}),
                ),
                (
                    "browse",
                    json!({"org":"acme","op":"entity","path":["entities","policy","refund-window"]}),
                ),
                (
                    "browse",
                    json!({"org":"acme","op":"entity","path":["entities","policy","shipping"]}),
                ),
                ("admin", json!({"org":"acme","op":"entity_graph"})),
                ("admin", json!({"org":"acme","op":"list_conflicts"})),
            ] {
                let (status, answer) = post(&format!("{url}/{path}"), &token, &body).await;
                assert_eq!(status, 200, "{body}: {answer}");
                all.push_str(&answer);
            }
            all
        }
    };
    // A page that keeps nothing (the note's entity) and the graph, which is kept per reader.
    let get = |token: String, path: &'static str, body: Value| {
        let url = e.url.clone();
        async move {
            let (status, answer) = post(&format!("{url}/{path}"), &token, &body).await;
            assert_eq!(status, 200, "{body}: {answer}");
            answer
        }
    };
    let page = |token: String| {
        get(
            token,
            "browse",
            json!({"org":"acme","op":"entity","path":["entities","policy","refund-window"]}),
        )
    };
    let graph = |token: String| get(token, "admin", json!({"org":"acme","op":"entity_graph"}));
    // The server's reads catch up with a commit made beside it within a few seconds. She reads it, and as its name
    // on each page that names it.
    let named = |all: &str| all.matches(r#""title":"xprivate-value name""#).count();
    let start = Instant::now();
    let mut hers = read(e.carol.clone()).await;
    while named(&hers) < 4 && start.elapsed() < Duration::from_secs(20) {
        tokio::time::sleep(Duration::from_millis(200)).await;
        hers = read(e.carol.clone()).await;
    }
    assert!(hers.contains(r#""value":"xprivate-value""#), "{hers}");
    assert_eq!(named(&hers), 4, "{hers}");
    // The review lists are kept per reader and memory state: Bob, reading right after her at the same state, is
    // never answered what was worked out for her.
    let start = Instant::now();
    while !e
        .ok(&e.carol, json!({"op":"list_conflicts"}))
        .await
        .to_string()
        .contains("xprivate-value")
    {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "Carol never lists the conflict"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let his = e.ok(&e.bob, json!({"op":"list_conflicts"})).await;
    assert!(!his.to_string().contains("xprivate-value"), "{his}");
    assert!(!read(e.bob.clone()).await.contains("xprivate-value"));
    let theirs = e.ok(&e.bob, json!({"op":"list_proposals"})).await;
    assert!(!theirs.to_string().contains("xprivate-value"), "{theirs}");
    // Home's one read is each reader's too: its week counts the note's source for her, never for him, and he owns
    // no conflict he can't read both sides of. The admins' parts are refused to whoever isn't one, left out.
    let home = |token: String| {
        let url = e.url.clone();
        async move {
            let parts = [
                "counts",
                "week",
                "lessons",
                "branches",
                "activity",
                "proposals",
                "conflicts",
                "dream",
                "schema",
            ];
            let body = json!({"org":"acme","op":"home","parts":parts});
            let (status, answer) = post(&format!("{url}/browse"), &token, &body).await;
            assert_eq!(status, 200, "{answer}");
            serde_json::from_str::<Value>(&answer).unwrap()
        }
    };
    let from_private = |h: &Value| {
        h["week"]["by_source"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|s| s[0] == "private")
    };
    let start = Instant::now();
    while !from_private(&home(e.carol.clone()).await) {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "Carol's week never counts the note"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // Her answer is worked out ahead in the background from her first ask on (a second's look, then the parts):
    // given the time to be, the asks below after she loses the note check it is never answered.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let his = home(e.bob.clone()).await;
    assert!(!from_private(&his), "{his}");
    assert!(!his.to_string().contains("xprivate"), "{his}");
    assert_eq!(his["conflicts"], 0, "{his}");
    assert!(
        his["activity"].is_null() && his["dream"]["view"] == "mine",
        "{his}"
    );
    assert_eq!(home(e.alice.clone()).await["dream"]["view"], "org");
    // Adding an entry no one holds lets no one else read it, so it stays immediate, and the note stays Carol's.
    e.store
        .change_acl(
            &e.scope,
            "source",
            &memstore::AclTarget::Episode(private_id.clone()),
            &["user:carol@acme.com".into(), memstore::FORGOTTEN.into()],
        )
        .await
        .unwrap();
    // Widening it while taking nothing away (a caller whose episode no one reads yet) is held the same: nothing
    // changes, Bob still doesn't read it, and the note stays Carol's.
    let (changed, held) = e
        .store
        .change_acl_or_hold(
            &e.scope,
            "source",
            &[memstore::AclTarget::Episode(private_id.clone())],
            &["group:acme.all".into()],
        )
        .await
        .unwrap();
    assert_eq!((changed, held.len()), (0, 1));
    assert!(!read(e.bob.clone()).await.contains("xprivate-value"));
    assert!(read(e.carol.clone()).await.contains("xprivate-value"));
    // Letting everyone read the note would publish that fact to them: it waits for Bob, refused here.
    let widen = e
        .store
        .change_acl(
            &e.scope,
            "source",
            &memstore::AclTarget::Episode(private_id.clone()),
            &["group:acme.all".into()],
        )
        .await
        .unwrap_err();
    assert!(
        memstore::governance::OwnerApprovalRequired::caused(&widen),
        "{widen:#}"
    );
    assert!(!read(e.bob.clone()).await.contains("xprivate-value"));
    // Handing it to another reader (a record reassigned at its source) would show Bob a fact no owner approved
    // (here Bob is the owner, but he didn't write it): his read waits, while Carol loses it at once.
    let handed = e
        .store
        .change_acl(
            &e.scope,
            "source",
            &memstore::AclTarget::Episode(private_id.clone()),
            &["user:bob@acme.com".into()],
        )
        .await
        .unwrap_err();
    assert!(
        memstore::governance::OwnerApprovalRequired::caused(&handed),
        "{handed:#}"
    );
    // The server sees the change once it has read the commit made beside it. From the first page it shows gone
    // (built after the loss), it is gone from every page: the graph built before the loss is never answered.
    let start = Instant::now();
    while page(e.carol.clone()).await.contains("xprivate-value") {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "Carol still reads it once handed on"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let theirs = graph(e.carol.clone()).await;
    assert!(!theirs.contains("xprivate-value"), "{theirs}");
    assert!(!read(e.carol.clone()).await.contains("xprivate-value"));
    assert!(!read(e.bob.clone()).await.contains("xprivate-value"));
    // Her Home, worked out ahead in the background since she asked for it, never answers what was worked out while
    // she still read the note: from the first page it shows gone, her week no longer counts it.
    let hers = home(e.carol.clone()).await;
    assert!(!from_private(&hers), "{hers}");
    assert!(!hers.to_string().contains("xprivate"), "{hers}");
    // Forgetting it stays immediate.
    e.store
        .change_acl(
            &e.scope,
            "source",
            &memstore::AclTarget::Episode(private_id),
            &[memstore::FORGOTTEN.into()],
        )
        .await
        .unwrap();
    // The server sees the change once it has read the commit made beside it. From the first page it shows gone
    // (built after the loss), it is gone from every page: the graph built before the loss is never answered.
    let start = Instant::now();
    while page(e.carol.clone()).await.contains("xprivate-value") {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "still read after it was forgotten"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let theirs = graph(e.carol.clone()).await;
    assert!(!theirs.contains("xprivate-value"), "{theirs}");
    assert!(!read(e.carol.clone()).await.contains("xprivate-value"));
    let hers = home(e.carol.clone()).await;
    assert!(!from_private(&hers), "{hers}");

    // Team membership is required even when the caller administers its organization.
    admin(
        &e.url,
        json!({"op":"create_team","org":"acme","team":"support"}),
    )
    .await;
    assert_eq!(
        e.call(&e.alice, json!({"op":"entity_owners","team":"support"}))
            .await
            .0,
        403
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn document_replacement_needs_review_but_source_revocation_does_not_wait() {
    let e = Env::start().await;
    let doc = Episode::sourced(
        "policy:handbook",
        b"refund window thirty days",
        &["group:acme.all"],
    )
    .version_of("policies/refunds");
    let fact = Fact::new("policy:refund-window", "refund_days", "thirty").from_episodes(&[&doc]);
    e.store
        .commit(&e.scope, "seed", from_ref(&doc), from_ref(&fact))
        .await
        .unwrap();
    e.ok(
        &e.alice,
        json!({"op":"set_entity_owner","entity":"policy:refund-window","owner":"bob@acme.com"}),
    )
    .await;
    e.draft("pending", "policy:refund-window", "fourteen").await;
    let proposal = e.proposed("pending").await;
    let mut removed_identity = doc.clone();
    removed_identity.document = None;
    assert!(
        e.store
            .commit(&e.scope, "agent", &[removed_identity], &[])
            .await
            .is_err()
    );
    assert!(
        e.store
            .supersede(
                &e.scope,
                "agent",
                &[memstore::AclTarget::Episode(doc.episode_id.clone())]
            )
            .await
            .is_err()
    );
    let changed = e
        .store
        .change_acl(
            &e.scope,
            "source",
            &memstore::AclTarget::Episode(doc.episode_id.clone()),
            &["user:carol@acme.com".into()],
        )
        .await
        .unwrap();
    assert_eq!(changed, 1);
    // Permission loss takes effect while the owner proposal is still pending.
    let start = Instant::now();
    loop {
        let (status, body) = post(
            &format!("{}/query?org=acme", e.url),
            &e.bob,
            &json!({"data":[[0,{"find":"facts","limit":500}]]}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        if !body.contains(&*fact.fact_id.text()) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "{body}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(e.decide(&e.bob, &proposal, "approve").await.0, 403);

    // One source change over two episodes: a note only Carol reads, which a fact on the owned policy cites (it
    // landed without Bob: no one else reads it), and a thread everyone reads. Moving the source to two readers
    // would let Alice read Carol's note: that waits for Bob, and must not hold back Bob losing the thread.
    let note = Episode::sourced(
        "channel:x:1",
        b"carol's refund note",
        &["user:carol@acme.com"],
    );
    let noted =
        Fact::new("policy:refund-window", "refund_days", "xcarol-note").from_episodes(&[&note]);
    e.store
        .commit(&e.scope, "agent", from_ref(&note), from_ref(&noted))
        .await
        .unwrap();
    let thread = Episode::sourced("channel:x:2", b"shipping five days", &["group:acme.all"]);
    let said = Fact::new("policy:shipping", "refund_days", "xthread").from_episodes(&[&thread]);
    e.store
        .commit(&e.scope, "agent", from_ref(&thread), from_ref(&said))
        .await
        .unwrap();
    let moved = e
        .store
        .change_acl(
            &e.scope,
            "source",
            &memstore::AclTarget::SourcePrefix("channel:x:".into()),
            &["user:alice@acme.com".into(), "user:carol@acme.com".into()],
        )
        .await
        .unwrap_err();
    assert!(
        memstore::governance::OwnerApprovalRequired::caused(&moved),
        "{moved:#}"
    );
    let reads = |token: String| {
        let url = format!("{}/query?org=acme", e.url);
        async move {
            post(
                &url,
                &token,
                &json!({"data":[[0,{"find":"facts","limit":500}]]}),
            )
            .await
            .1
        }
    };
    let start = Instant::now();
    while reads(e.bob.clone()).await.contains("xthread") {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "Bob still reads the thread"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(!reads(e.alice.clone()).await.contains("xcarol-note"));
}

#[test]
fn a_server_restart_preserves_pending_review_and_partial_approval() {
    let runtime = || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    };
    let first = runtime();
    let (dir, proposal) = first.block_on(async {
        let e = Env::start().await;
        for (entity, owner) in [
            ("policy:refund-window", "bob@acme.com"),
            ("policy:returns", "carol@acme.com"),
        ] {
            e.seed(entity, "thirty").await;
            e.ok(
                &e.alice,
                json!({"op":"set_entity_owner","entity":entity,"owner":owner}),
            )
            .await;
        }
        let (ep, _) = e.draft("restart", "policy:refund-window", "fourteen").await;
        let second = Fact::new("policy:returns", "refund_days", "twenty").from_episodes(&[&ep]);
        e.store
            .commit_on(&e.scope, "restart", "agent", &[], &[second])
            .await
            .unwrap();
        let p = e.proposed("restart").await;
        let (status, body) = e.decide(&e.bob, &p, "approve").await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["result"]["status"], "pending_review");
        (e._dir, p)
    });
    // Drop the server, all background tasks, the catalog and its directory lock.
    drop(first);
    let second = runtime();
    second.block_on(async {
        let e = Env::open(dir, false).await;
        let saved = e
            .ok(
                &e.carol,
                json!({"op":"get_proposal","proposal":proposal["proposal"]["id"]}),
            )
            .await;
        assert_eq!(saved["status"], "pending_review");
        assert_eq!(saved["approvals"], json!(["bob@acme.com"]));
        let (status, body) = e.decide(&e.carol, &saved, "approve").await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["result"]["status"], "published");
        let mut denied = Fact::new("policy:refund-window", "refund_days", "seven");
        denied.source_episodes = saved["proposal"]["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().into())
            .collect();
        let error = e
            .store
            .commit(&e.scope, "bob@acme.com", &[], &[denied])
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("owner approval required"),
            "{error:#}"
        );
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn retiring_a_version_waits_only_for_the_owners_of_the_facts_it_supports() {
    let e = Env::start().await;
    let policy = Episode::sourced(
        "doc:refund-policy",
        b"refund window thirty days",
        &["group:acme.all"],
    );
    let fact = Fact::new("policy:refund-window", "refund_days", "thirty").from_episodes(&[&policy]);
    e.store
        .commit(&e.scope, "seed", from_ref(&policy), from_ref(&fact))
        .await
        .unwrap();
    e.ok(
        &e.alice,
        json!({"op":"set_entity_owner","entity":"policy:refund-window","owner":"bob@acme.com"}),
    )
    .await;
    let key = format!("msk_{}feed", uuid::Uuid::new_v4().simple());
    admin(
        &e.url,
        json!({"op":"create_key","org":"acme","name":"feed","role":"ingest","key":key}),
    )
    .await;
    let replace = async |source: &str, text: &str| -> Value {
        let body = json!({"episodes":[{"source":source,"occurred_at":1_760_000_000_000_000i64,
            "acl":["group:acme.all"],"body":text,"replaces_source":true}]});
        let (status, body) = post(&format!("{}/ingest", e.url), &key, &body).await;
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    };

    // A record no owned fact cites: its next version retires it, though the org has an owner elsewhere.
    replace("linear:acme/ENG-1", "ENG-1 is open").await;
    let answer = replace("linear:acme/ENG-1", "ENG-1 is done").await;
    assert_eq!(answer["retired"], 1, "{answer}");
    assert!(
        answer.get("supersede_held_for_owners").is_none(),
        "{answer}"
    );

    // A record the owned policy's fact cites: its next version lands, and retiring the old one waits for Bob, so
    // the fact is still read.
    let answer = replace(&policy.source, "refund window fourteen days").await;
    assert_eq!(answer["committed"], 1, "{answer}");
    assert_eq!(answer["retired"], 0, "{answer}");
    assert_eq!(
        answer["supersede_held_for_owners"],
        json!([policy.source]),
        "{answer}"
    );
    e.reads(&fact.fact_id, "no such fact").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_org_admin_decides_for_owners_and_owners_settle_conflicts() {
    let e = Env::start().await;
    let entity = "policy:refund-window";
    let (_, old) = e.seed(entity, "thirty").await;
    e.ok(
        &e.alice,
        json!({"op":"set_entity_owner","entity":entity,"owner":"bob@acme.com"}),
    )
    .await;
    // An org admin approves what waits for its owner: it publishes, and the decision names them as an admin.
    let (_, drafted) = e.draft("admin-approves", entity, "fourteen").await;
    let p = e.proposed("admin-approves").await;
    for token in [&e.carol, &e.foreign] {
        assert_eq!(e.decide(token, &p, "approve").await.0, 403);
    }
    let (status, body) = e.decide(&e.alice, &p, "approve").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["status"], "published", "{body}");
    assert_eq!(body["result"]["decisions"][0]["user"], "alice@acme.com");
    assert_eq!(body["result"]["decisions"][0]["admin"], true);
    e.reads(&drafted.fact_id, &old.fact_id).await;

    // Only an admin adds a fact or checks for conflicts; a fact they add on an owned thing publishes at once.
    let add = json!({"op":"add_fact","entity":entity,"predicate":"refund_days","value":"sixty","source":"finance-sheet"});
    for token in [&e.bob, &e.carol, &e.foreign] {
        assert_eq!(e.call(token, add.clone()).await.0, 403);
        assert_eq!(e.call(token, json!({"op":"check_conflicts"})).await.0, 403);
    }
    let added = e.ok(&e.alice, add).await;
    assert_eq!(added["review"]["status"], "published", "{added}");
    let sixty = added["fact_id"].as_str().unwrap().to_string();
    e.reads(&sixty, "\"no such fact\"").await;
    // Three open values of one attribute from three sources: each pair is recorded.
    let checked = e.ok(&e.alice, json!({"op":"check_conflicts"})).await;
    assert_eq!(checked["recorded"], 3, "{checked}");
    assert_eq!(
        checked["conflicts"][2]["facts"],
        json!([drafted.fact_id, sixty])
    );
    // Checked again, nothing new is recorded.
    assert_eq!(
        e.ok(&e.alice, json!({"op":"check_conflicts"})).await["recorded"],
        0
    );

    // A member sees the conflict but may not settle it; its owner may, and nobody of another org sees it. The three
    // values are one conflict, of one attribute, with the three pairs recorded among them; by pair, three.
    let grouped = e.ok(&e.carol, json!({"op":"list_conflicts"})).await;
    let groups = grouped["conflicts"].as_array().unwrap();
    assert_eq!(groups.len(), 1, "{grouped}");
    assert_eq!(
        (
            &grouped["total"],
            &grouped["total_groups"],
            &grouped["total_pairs"]
        ),
        (&json!(1), &json!(1), &json!(3)),
        "{grouped}"
    );
    assert_eq!(groups[0]["facts"].as_array().unwrap().len(), 3, "{grouped}");
    assert_eq!(groups[0]["pairs"].as_array().unwrap().len(), 3, "{grouped}");
    let listed = e
        .ok(&e.carol, json!({"op":"list_conflicts","by":"pair"}))
        .await;
    assert_eq!(listed["conflicts"].as_array().unwrap().len(), 3, "{listed}");
    let c = listed["conflicts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| {
            c["facts"][1]["fact_id"] == sixty.as_str() && c["facts"][0]["value"] == "fourteen"
        })
        .unwrap();
    assert_eq!(c["entity"], entity, "{listed}");
    assert_eq!(c["owner"], "bob@acme.com");
    assert_eq!(c["can_resolve"], false);
    let mine = e
        .ok(&e.bob, json!({"op":"list_conflicts","mine":true}))
        .await;
    assert_eq!(mine["conflicts"][0]["can_resolve"], true, "{mine}");
    assert_eq!(
        e.call(&e.foreign, json!({"op":"list_conflicts"})).await.0,
        403
    );
    let settle =
        json!({"op":"resolve_conflict","facts":[drafted.fact_id, sixty],"value":"forty-five"});
    for token in [&e.carol, &e.foreign] {
        assert_eq!(e.call(token, settle.clone()).await.0, 403);
    }
    let settled = e.ok(&e.bob, settle).await;
    assert_eq!(settled["status"], "published", "{settled}");
    let added = settled["added"].as_str().unwrap().to_string();
    // The attribute is settled: both sides end, and so does the older value still open beside them.
    assert_eq!(
        settled["ended"],
        json!([drafted.fact_id, sixty, old.fact_id])
    );
    e.reads(&added, &sixty).await;
    e.reads(&added, &drafted.fact_id).await;
    assert_eq!(
        e.ok(&e.carol, json!({"op":"list_conflicts"})).await["conflicts"],
        json!([])
    );

    // An admin settles one by keeping a side: the other ends.
    let late = e
        .ok(
            &e.alice,
            json!({"op":"add_fact","entity":entity,"predicate":"refund_days","value":"ninety"}),
        )
        .await["fact_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        e.ok(&e.alice, json!({"op":"check_conflicts"})).await["recorded"],
        1
    );
    let kept = e
        .ok(
            &e.alice,
            json!({"op":"resolve_conflict","facts":[added, late],"keep":added}),
        )
        .await;
    assert_eq!(kept["status"], "published", "{kept}");
    // What it keeps is older than what ends: it is stated again, so reads serve it, and its first statement ends.
    assert_eq!(kept["ended"], json!([late, added]));
    let again = kept["added"].as_str().unwrap();
    e.reads(again, &late).await;
}

/// Home is worked out ahead for whoever has it open. What is worked out while someone is an org's admin is never
/// answered them as a member, before or after: a member made an admin and a member again reads none of the admins'
/// parts, though their answer was worked out again meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn home_worked_out_for_an_admin_is_never_answered_to_a_member() {
    let e = Env::start().await;
    let post_ok = async |path: &str, body: Value| -> Value {
        let (status, answer) = post(&format!("{}/{path}?org=acme", e.url), &e.bob, &body).await;
        assert_eq!(status, 200, "{body}: {answer}");
        serde_json::from_str(&answer).unwrap()
    };
    let role = async |role: &str| {
        let change =
            json!({"op": "add_member", "org": "acme", "user": "bob@acme.com", "role": role});
        admin(&e.url, change).await;
    };
    let on = json!({"op": "set_settings", "org": "acme", "settings": {"extract": true}});
    admin(&e.url, on).await;
    // The org's dream left two decisions waiting for its admins: a member's own part counts neither.
    for window in ["policy:one", "policy:two"] {
        let (_, old) = e.seed(window, "thirty").await;
        let (_, by) = e.seed(window, "sixty").await;
        let body = json!({"old": old.fact_id.to_string(), "by": by.fact_id.to_string(),
                          "audience": "group:acme.all", "waiting": true, "pass": 1});
        let record = Episode::sourced(
            "dream:stand-in@s2",
            body.to_string().as_bytes(),
            &[memstore::dream::WAITING_ACL],
        )
        .without_text_index()
        .version_of(&format!("{}{}", memstore::dream::ENDS, old.fact_id));
        let ends = memstore::Closure {
            fact_id: old.fact_id.clone(),
            valid_to: by.valid_from,
            episode_id: record.episode_id.clone(),
        };
        e.store
            .commit_derived(&e.scope, "dream:stand-in@s2", &[record], &[], &[], &[ends])
            .await
            .unwrap();
    }
    let dream_of = |home: &Value, admins: bool| {
        let (view, waiting) = if admins { ("org", 2) } else { ("mine", 0) };
        home["dream"]["view"] == view && home["dream"]["counts"]["waiting"] == waiting
    };
    // Every ask as his page makes it, until the admins' parts are both there, or neither is.
    let asked_until = async |admins: bool| {
        let start = Instant::now();
        loop {
            let home = post_ok("browse", json!({"op": "home"})).await;
            if home["activity"].is_object() == admins && dream_of(&home, admins) {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "admin {admins}: {home}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    let note = post_ok(
        "remember",
        json!({"source": "chat:home:x", "body": "We ship on Fridays", "mine": true}),
    )
    .await;
    asked_until(false).await;
    role("admin").await;
    asked_until(true).await;
    // A note forgotten drops every answer kept, so each he was answered from is worked out again within seconds:
    // the one of when he was a member too.
    post_ok("forget", json!({"episode_id": note["episode_id"]})).await;
    tokio::time::sleep(Duration::from_secs(12)).await;
    role("member").await;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(8) {
        let home = post_ok("browse", json!({"op": "home"})).await;
        assert!(
            home["activity"].is_null() && dream_of(&home, false),
            "a member reads an admins' part: {home}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A record hidden by its author is erased by a purge only where it is shown to be a forget. A new version held for an
/// owner's approval hides it the same way: that one stays, whichever server wrote it, wherever the memory has owners or
/// had them once.
#[tokio::test(flavor = "multi_thread")]
async fn a_hidden_record_is_erased_only_where_it_is_shown_to_be_forgotten() {
    if !crate::own_process(
        "governance::a_hidden_record_is_erased_only_where_it_is_shown_to_be_forgotten",
    ) {
        return;
    }
    let set = |k: &str, v: &str| {
        // SAFETY: this test runs in a process of its own (`own_process`).
        unsafe { std::env::set_var(k, v) };
    };
    // What a server writes from before a commit said why it hides something.
    const BEFORE: &str = "no_owner_for_an_hour=1;commit_without_why=1";
    set("AMPUP_MEMORY_PURGE_FORGOTTEN", "on");
    let e = Env::start().await;
    let (alice, me) = ("alice@acme.com", "mcp:remember_memory:alice@acme.com:");
    let made = |scope: &Scope, text: &str, conversation: Option<&str>| {
        let mut ep = Episode::sourced(
            &format!("{me}{text}"),
            text.as_bytes(),
            &["user:alice@acme.com"],
        );
        ep.conversation = conversation.map(String::from);
        let f = Fact::new("policy:refund", "refund_days", text).from_episodes(&[&ep]);
        let (store, scope) = (e.store.clone(), scope.clone());
        async move {
            store
                .commit(&scope, "seed", from_ref(&ep), from_ref(&f))
                .await
                .unwrap();
            ep
        }
    };
    let forget = async |scope: &Scope, ep: &Episode| {
        assert!(
            e.store
                .forget(scope, alice, &ep.episode_id, |_| true)
                .await
                .unwrap()
        );
    };
    // Sent again by an operator of her name, for others to read.
    let sent = async |ep: &Episode, text: &str, org: &str, reader: &str| {
        let body = json!({"episodes": [{"source": ep.source, "occurred_at": 1_760_000_000_000_000i64,
            "acl": [reader], "body": text}]});
        let url = format!("{}/ingest?org={org}", e.url);
        let (status, body) = post(&url, OPERATOR_ALICE, &body).await;
        assert_eq!(status, 200, "{body}");
    };
    let hidden = async |scope: &Scope, ep: &Episode| {
        let now = Store::new(e.store.catalog());
        let all = now.current_episodes(scope).await.unwrap();
        all[&ep.episode_id].acl == [memstore::FORGOTTEN]
    };
    // What a purge leaves of the texts, once none was put within the hour.
    let purged = async |scope: &Scope, texts: &[&str]| {
        let then = std::time::SystemTime::now() - Duration::from_secs(2 * 3600);
        for text in texts {
            for p in crate::offboarding::files_with(e._dir.path(), text) {
                if p.parent().is_some_and(|d| d.ends_with("bodies")) {
                    let f = std::fs::File::options().write(true).open(p).unwrap();
                    f.set_modified(then).unwrap();
                }
            }
        }
        let now = Store::new(e.store.catalog()).with_index_base(e.store.index_base().to_string());
        now.purge_retracted_in(&scope.namespace()).await.unwrap();
        let left = |t: &&&str| !crate::offboarding::files_with(e._dir.path(), t).is_empty();
        texts
            .iter()
            .filter(left)
            .map(|t| t.to_string())
            .collect::<Vec<_>>()
    };

    // A memory that never had an owner. Nothing sent for others to read is held there, so what its author hid she forgot,
    // by an older server too, or by sending it for no one to read. From now on that last says it is no forget.
    let other = Scope::org("other").unwrap();
    let old = made(&other, "xqold forgotten", None).await;
    let shared = made(&other, "xqshared", None).await;
    let no_one = made(&other, "xqno one", None).await;
    let new_no_one = made(&other, "xqnew no one", None).await;
    let by_ops = made(&other, "xqby ops", None).await;
    set("AMPUP_MEMORY_TEST", BEFORE);
    let of = memstore::AclTarget::Episode(by_ops.episode_id.clone());
    let no_one_reads = [memstore::FORGOTTEN.to_string()];
    let hid = e.store.change_acl(&other, "ops", &of, &no_one_reads).await;
    assert_eq!(hid.unwrap(), 1);
    forget(&other, &old).await;
    sent(&shared, "xqshared", "other", "user:eve@other.com").await;
    assert!(!hidden(&other, &shared).await, "held with no owner");
    sent(&no_one, "xqno one", "other", memstore::FORGOTTEN).await;
    set("AMPUP_MEMORY_TEST", "no_owner_for_an_hour=1");
    sent(&new_no_one, "xqnew no one", "other", memstore::FORGOTTEN).await;
    let texts = [
        "xqold forgotten",
        "xqshared",
        "xqno one",
        "xqnew no one",
        "xqby ops",
    ];
    let stay = ["xqshared", "xqnew no one", "xqby ops"];
    assert_eq!(purged(&other, &texts).await, stay);

    // One with an owner: what waits for them stays, and so does what can't be told from it.
    let held = made(&e.scope, "xqheld", None).await;
    let old_held = made(&e.scope, "xqold held", None).await;
    let old = made(&e.scope, "xqold unsaid", None).await;
    let talk = made(&e.scope, "xqold talk", Some("transcripts/claude-code/s1")).await;
    let new = made(&e.scope, "xqnew forgotten", None).await;
    let owner = json!({"op":"set_entity_owner","entity":"policy:refund","owner":"bob@acme.com"});
    e.ok(&e.alice, owner).await;
    sent(&held, "xqheld", "acme", "user:carol@acme.com").await;
    forget(&e.scope, &new).await;
    set("AMPUP_MEMORY_TEST", BEFORE);
    sent(&old_held, "xqold held", "acme", "user:carol@acme.com").await;
    forget(&e.scope, &old).await;
    forget(&e.scope, &talk).await;
    for ep in [&held, &old_held, &old, &talk, &new] {
        assert!(hidden(&e.scope, ep).await);
    }
    set("AMPUP_MEMORY_TEST", "no_owner_for_an_hour=1");
    let texts = [
        "xqheld",
        "xqold held",
        "xqold unsaid",
        "xqold talk",
        "xqnew forgotten",
    ];
    let stay = ["xqheld", "xqold held", "xqold unsaid"];
    assert_eq!(purged(&e.scope, &texts).await, stay);

    // Nor once the owner is gone and their events with them.
    let owners = e.ok(&e.alice, json!({"op":"entity_owners"})).await;
    let revision = find(&owners, "revision").expect("an owner");
    let gone = json!({"op":"remove_entity_owner","entity":"policy:refund","revision":revision});
    e.ok(&e.alice, gone).await;
    assert_eq!(purged(&e.scope, &texts).await, stay);
    let none = &mut |b: &arrow_array::RecordBatch| {
        Ok(arrow_array::BooleanArray::from(vec![false; b.num_rows()]))
    };
    let ns = e.scope.namespace();
    e.store
        .rewrite_table(&ns, "governance", none)
        .await
        .unwrap();
    assert_eq!(purged(&e.scope, &texts).await, stay);
}

/// The first `key` in `v`, however deep.
fn find(v: &Value, key: &str) -> Option<Value> {
    match v {
        Value::Object(o) => (o.get(key).cloned()).or_else(|| o.values().find_map(|v| find(v, key))),
        Value::Array(a) => a.iter().find_map(|v| find(v, key)),
        _ => None,
    }
}

/// That someone forgot something is theirs alone: another reader isn't told by the commits a pin or a page's cursor names,
/// and the next page still reads the memory as the first one did.
#[tokio::test(flavor = "multi_thread")]
async fn a_pin_or_a_cursor_never_says_that_something_was_forgotten() {
    use base64::Engine as _;
    let e = Env::start().await;
    let org = &["group:acme.all"];
    let mut facts = vec![];
    for policy in ["policy:one", "policy:two"] {
        facts.push(e.seed(policy, "xqdays").await.1.fact_id);
    }
    let note = Episode::sourced("mcp:remember_memory:carol@acme.com:n", b"xqhers", org);
    let one = from_ref(&note);
    e.store.commit(&e.scope, "seed", one, &[]).await.unwrap();
    let forgot = (e.store).forget(&e.scope, "carol@acme.com", &note.episode_id, |_| true);
    assert!(forgot.await.unwrap());
    let head = e.store.fresh_visibility(&e.scope, memstore::MAIN).await;
    let head = head.unwrap().heads().to_vec();
    let id = head[0].strip_prefix("forgot-").expect("a forget says so");
    assert_eq!(head.len(), 1);

    let ask = async |path: &str, body: Value| {
        let (status, body) = post(&format!("{}{path}?org=acme", e.url), &e.bob, &body).await;
        assert_eq!(status, 200, "{path}: {body}");
        serde_json::from_str::<Value>(&body).unwrap()
    };
    let pin = ask("/pin", json!({})).await;
    assert_eq!(pin["heads"], json!([id]), "{pin}");
    let mut query = json!({"find": "facts", "limit": 1});
    let start = Instant::now();
    let (first, cursor) = loop {
        let answer = ask("/query", json!({"calls": [[query]]})).await;
        let page = answer["replies"][0].clone();
        let cursor = page["cursor"].as_str().unwrap_or_default().to_string();
        let pin = cursor.splitn(3, '.').nth(2).unwrap_or_default();
        let said = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(pin);
        let said = String::from_utf8(said.unwrap()).unwrap();
        assert!(!said.contains("forgot"), "{said}");
        if said.contains(id) {
            break (page, cursor);
        }
        assert!(start.elapsed() < Duration::from_secs(30), "{answer}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    // Saved since: the first page's memory doesn't hold it.
    let since = e.seed("policy:three", "xqsince").await.1.fact_id;
    e.reads(&since, "xqhers").await;
    query["cursor"] = cursor.into();
    query["limit"] = 500.into();
    let next = ask("/query", json!({"calls": [[query]]})).await;
    let both = format!("{first}{next}");
    assert!(
        facts.iter().all(|f| both.contains(&f.to_string())),
        "{both}"
    );
    assert!(!both.contains("xqsince"), "{both}");
}

/// With the org's `member_decisions` on, two people whose own team notes disagree settle it between themselves: either
/// alone, and the other opens it again, after which only an admin settles it. Off, neither may. Never someone whose
/// note is no side of it, a viewer or another org's; never where a value came from anything but a person's note, where
/// the two notes have different readers, or on a thing someone owns.
#[tokio::test(flavor = "multi_thread")]
async fn people_settle_what_their_own_notes_disagree_on() {
    let e = Env::start().await;
    admin(
        &e.url,
        json!({"op":"invite","org":"acme","members":[{"user":"dan@acme.com"},{"user":"vera@acme.com","role":"viewer"}]}),
    )
    .await;
    let note = async |source: &str, entity: &str, value: &str, acl: &[&str]| -> String {
        let ep = Episode::sourced(
            source,
            format!("{source}: {entity} is {value}").as_bytes(),
            acl,
        );
        let f = Fact::new(entity, "refund_days", value).from_episodes(&[&ep]);
        e.store
            .commit(&e.scope, "seed", from_ref(&ep), from_ref(&f))
            .await
            .unwrap();
        f.fact_id.to_string()
    };
    let by = |who: &str| format!("mcp:remember_memory:{who}@acme.com:note:refunds");
    let mut pairs = std::collections::HashMap::new();
    let (all, few) = (
        &["*"][..],
        &[
            "user:alice@acme.com",
            "user:bob@acme.com",
            "user:carol@acme.com",
        ][..],
    );
    let several = "mcp:remember_memory:memstore:shared-fact:stated:policy:several:refund_days";
    let recording = "mcp:remember_memory:carol@acme.com:memstore:recording:0a1b2c3d4e5f";
    for (entity, source, mine, acl) in [
        ("policy:shared", by("carol"), all, all),
        ("policy:synced", "linear:acme/ENG-7".to_string(), all, all),
        ("policy:narrow", by("carol"), all, &["group:acme.all"][..]),
        ("policy:owned", by("carol"), all, all),
        // What several people said, shared by the server, and a call carol only added: no one person's word.
        ("policy:several", several.to_string(), all, all),
        ("policy:recorded", recording.to_string(), all, all),
        ("policy:few", by("carol"), few, few),
    ] {
        let bobs = note(&by("bob"), entity, "thirty", mine).await;
        let other = note(&source, entity, "sixty", acl).await;
        // Written beside the server: the newer, which a read serves, is read there before it compares them.
        e.reads(&other, "\"no such fact\"").await;
        pairs.insert(entity, (bobs, other));
    }
    e.ok(
        &e.alice,
        json!({"op":"set_entity_owner","entity":"policy:owned","owner":"carol@acme.com"}),
    )
    .await;
    assert_eq!(
        e.ok(&e.alice, json!({"op":"check_conflicts"})).await["recorded"],
        7
    );
    let keep = |entity: &str, bobs: bool| {
        let (b, o) = &pairs[entity];
        json!({"op":"resolve_conflict","facts":[b, o],"keep": if bobs { b } else { o }})
    };
    let mine = json!({"op":"list_conflicts","mine":true});
    // Off, as it is unless the org turns it on: an owner or an admin only.
    assert_eq!(e.call(&e.bob, keep("policy:shared", true)).await.0, 403);
    assert_eq!(e.ok(&e.bob, mine.clone()).await["total"], 0);

    admin(
        &e.url,
        json!({"op":"set_settings","org":"acme","settings":{"member_decisions":true}}),
    )
    .await;
    // The setting reaches the directory a list is decided by within its staleness.
    let up = Instant::now();
    let listed = loop {
        let l = e.ok(&e.bob, mine.clone()).await;
        if l["total"] != 0 {
            break l;
        }
        assert!(up.elapsed() < Duration::from_secs(30), "{l}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let theirs: std::collections::BTreeSet<&str> = (listed["conflicts"].as_array().unwrap().iter())
        .inspect(|c| assert_eq!(c["can_resolve"], true, "{c}"))
        .map(|c| c["entity"].as_str().unwrap())
        .collect();
    assert_eq!(theirs, ["policy:few", "policy:shared"].into(), "{listed}");

    let issuer = &e.issuer;
    let dan = id_token(issuer, "dan@acme.com");
    let vera = id_token(issuer, "vera@acme.com");
    for token in [&dan, &vera, &e.foreign] {
        assert_eq!(e.call(token, keep("policy:shared", true)).await.0, 403);
    }
    for entity in [
        "policy:synced",
        "policy:narrow",
        "policy:owned",
        "policy:several",
        "policy:recorded",
    ] {
        let (status, body) = e.call(&e.bob, keep(entity, true)).await;
        assert_eq!(status, 403, "{entity}: {body}");
    }

    // Bob settles it alone, for his own value: Carol sees who did, and opens it again. Dan may not.
    let (bobs, carols) = pairs["policy:shared"].clone();
    let settled = e.ok(&e.bob, keep("policy:shared", true)).await;
    assert_eq!(settled["status"], "published", "{settled}");
    assert!(
        settled["ended"]
            .as_array()
            .unwrap()
            .contains(&json!(carols)),
        "{settled}"
    );
    let id = settled["episode_id"].clone();
    let list = json!({"op":"list_resolutions"});
    let up = Instant::now();
    let seen = loop {
        let l = e.ok(&e.carol, list.clone()).await;
        if l["total"] == 1 {
            break l;
        }
        assert!(up.elapsed() < Duration::from_secs(30), "{l}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let r = &seen["resolutions"][0];
    assert_eq!(
        (&r["id"], &r["by"], &r["now"], &r["ended"]),
        (
            &id,
            &json!("bob@acme.com"),
            &json!(["thirty"]),
            &json!(["sixty"])
        ),
        "{seen}"
    );
    assert_eq!(e.ok(&dan, list.clone()).await["total"], 0);
    let reopen = json!({"op":"reopen_conflict","resolution":id});
    for token in [&dan, &vera, &e.foreign] {
        assert_eq!(e.call(token, reopen.clone()).await.0, 403);
    }
    e.ok(&e.carol, reopen.clone()).await;
    e.reads(&carols, "\"no such fact\"").await;
    let up = Instant::now();
    loop {
        let l = e
            .ok(
                &e.carol,
                json!({"op":"list_conflicts","entity":"policy:shared"}),
            )
            .await;
        let sides = l["conflicts"][0]["facts"].to_string();
        if sides.contains(&bobs) && sides.contains(&carols) {
            assert_eq!(l["conflicts"][0]["can_resolve"], false, "{l}");
            break;
        }
        assert!(up.elapsed() < Duration::from_secs(30), "{l}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(e.call(&e.carol, reopen).await.0, 403, "opened twice");

    // Opened again, neither settles it alone: an admin does.
    for token in [&e.bob, &e.carol] {
        assert_eq!(e.call(token, keep("policy:shared", false)).await.0, 403);
    }
    let settled = e.ok(&e.alice, keep("policy:shared", false)).await;
    assert_eq!(settled["status"], "published", "{settled}");
    // An admin's stands: neither opens it again, though an admin does, and settles it the same way once more.
    let listed = |l: Value| {
        let of = l["resolutions"].as_array().unwrap().clone();
        of.iter().map(|r| r["id"].clone()).collect::<Vec<_>>()
    };
    let by_alice = json!({"op":"reopen_conflict","resolution":settled["episode_id"]});
    let up = Instant::now();
    while !listed(e.ok(&e.alice, list.clone()).await).contains(&settled["episode_id"]) {
        assert!(up.elapsed() < Duration::from_secs(30));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    for token in [&e.bob, &e.carol] {
        assert_eq!(e.ok(token, list.clone()).await["total"], 0);
        let (status, body) = e.call(token, by_alice.clone()).await;
        assert_eq!(status, 403, "an admin's decision stands: {body}");
    }
    e.ok(&e.alice, by_alice).await;
    let again = e.ok(&e.alice, keep("policy:shared", false)).await;
    assert_ne!(again["episode_id"], settled["episode_id"], "{again}");
    e.reads(&carols, format!("\"{bobs}\"")).await;

    // A value stated over two notes only some may read is read by them alone: never by dan, who reads neither.
    let (b, c) = pairs["policy:few"].clone();
    let value = json!({"op":"resolve_conflict","facts":[b, c],"value":"xqninety"});
    // The answer for facts that aren't there.
    assert_eq!(e.call(&dan, value.clone()).await.0, 400);
    e.ok(&e.bob, value).await;
    e.reads("xqninety", "\"no such fact\"").await;
    let facts = async |token: &str| {
        let (status, body) = post(
            &format!("{}/query?org=acme", e.url),
            token,
            &json!({"data":[[0,{"find":"facts","limit":500}]]}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        body
    };
    assert!(facts(&e.carol).await.contains("xqninety"));
    let dans = facts(&dan).await;
    assert!(dans.contains("policy:synced"), "{dans}");
    assert!(
        !dans.contains("xqninety") && !dans.contains("policy:few"),
        "{dans}"
    );
    // An admin's too, over two notes with no reader entry in common: refused, not published to everyone.
    let one = note(
        &by("bob"),
        "policy:apart",
        "thirty",
        &["user:alice@acme.com"],
    )
    .await;
    let two = note(&by("carol"), "policy:apart", "sixty", &["group:acme.all"]).await;
    let up = Instant::now();
    let refused = loop {
        e.ok(&e.alice, json!({"op":"check_conflicts"})).await;
        let l = e
            .ok(
                &e.alice,
                json!({"op":"list_conflicts","entity":"policy:apart"}),
            )
            .await;
        if l["total"] == 1 {
            let value = json!({"op":"resolve_conflict","facts":[one, two],"value":"xqapart"});
            break e.call(&e.alice, value).await;
        }
        assert!(up.elapsed() < Duration::from_secs(30), "{l}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(refused.0, 400, "{}", refused.1);
    assert!(
        refused.1.to_string().contains("different readers"),
        "{}",
        refused.1
    );
}

/// With the org's `member_decisions` on, what the dream decided over the team's memory is decided by the people whose
/// notes it rests on: one applies it, another takes it back, and then it is an admin's. Never someone whose note is no
/// part of it, a viewer or another org's; never one that ends what a connector brought by a person's word, or on a
/// thing someone else owns. A person makes a note of their own the team's, and forgetting it takes it from everyone:
/// never someone else's note, nor what a coding session's hooks kept. A person ratifies the advice their own sessions
/// taught, and none an admin holds back.
#[tokio::test(flavor = "multi_thread")]
async fn people_decide_over_their_own_notes_and_what_they_taught() {
    let e = Env::start().await;
    let on = json!({"op": "set_settings", "org": "acme", "settings": {"extract": true}});
    admin(&e.url, on).await;
    admin(
        &e.url,
        json!({"op":"invite","org":"acme","members":[{"user":"dan@acme.com"},{"user":"vera@acme.com","role":"viewer"}]}),
    )
    .await;
    let dan = id_token(&e.issuer, "dan@acme.com");
    let vera = id_token(&e.issuer, "vera@acme.com");
    let by = |who: &str| format!("mcp:remember_memory:{who}@acme.com:note:refunds");
    let linear = "linear:acme/ENG-7".to_string();
    let mut ids = std::collections::HashMap::new();
    for (entity, older, newer) in [
        ("policy:people", by("bob"), by("carol")),
        ("policy:synced", linear.clone(), by("bob")),
        ("policy:ended", by("bob"), linear.clone()),
        ("policy:owned", by("bob"), by("bob")),
        // What several people said, shared by the server: no one person's to end.
        (
            "policy:several",
            "mcp:remember_memory:memstore:shared-fact:stated:policy:several:refund_days".into(),
            by("bob"),
        ),
    ] {
        let mut facts = vec![];
        for (source, value) in [(older, "thirty"), (newer, "sixty")] {
            let ep = Episode::sourced(
                &source,
                format!("{source}: {entity} is {value}").as_bytes(),
                &["*"],
            );
            let f = Fact::new(entity, "refund_days", value).from_episodes(&[&ep]);
            e.store
                .commit(&e.scope, "seed", from_ref(&ep), from_ref(&f))
                .await
                .unwrap();
            facts.push(f);
        }
        let body = json!({"old": facts[0].fact_id.to_string(), "by": facts[1].fact_id.to_string(),
                          "audience": "group:acme.all", "waiting": true, "pass": 1});
        let record = Episode::sourced(
            "dream:stand-in@s2",
            body.to_string().as_bytes(),
            &[memstore::dream::WAITING_ACL],
        )
        .without_text_index()
        .version_of(&format!("{}{}", memstore::dream::ENDS, facts[0].fact_id));
        let ends = memstore::Closure {
            fact_id: facts[0].fact_id.clone(),
            valid_to: facts[1].valid_from,
            episode_id: record.episode_id.clone(),
        };
        ids.insert(entity, record.episode_id.clone());
        e.store
            .commit_derived(&e.scope, "dream:stand-in@s2", &[record], &[], &[], &[ends])
            .await
            .unwrap();
    }
    e.ok(
        &e.alice,
        json!({"op":"set_entity_owner","entity":"policy:owned","owner":"carol@acme.com"}),
    )
    .await;
    let listed = async |token: &str| -> std::collections::BTreeSet<String> {
        let l = e.ok(token, json!({"op":"dream_decisions"})).await;
        let ds = l["decisions"].as_array().unwrap();
        ds.iter()
            .map(|d| d["facts"][0]["entity"].as_str().unwrap().to_string())
            .collect()
    };
    let until = async |token: &str, want: &[&str]| {
        let up = Instant::now();
        loop {
            let l = listed(token).await;
            if l == want.iter().map(|s| s.to_string()).collect() {
                break;
            }
            assert!(
                up.elapsed() < Duration::from_secs(30),
                "{l:?}, not {want:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let act =
        |op: &str, entity: &str| json!({"op": format!("{op}_dream_decision"), "id": ids[entity]});
    // His own, whoever else reads it: each a note only its author may share.
    let write = async |token: &str, req: Value| -> String {
        let (status, body) = post(&format!("{}/remember?org=acme", e.url), token, &req).await;
        assert_eq!(status, 200, "{body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        v["episode_id"].as_str().unwrap().to_string()
    };
    let note = write(
        &e.bob,
        json!({"source":"chat:deploys","body":"xqbobsnote deploys go out on Tuesdays","mine":true}),
    )
    .await;
    let session = write(
        &e.bob,
        json!({"source":"codex:web:1b4e28ba-2fa1-41d2-883f-0016d3cca427","body":"all that was said","mine":true}),
    )
    .await;
    // What else is filed under bob for him alone, none of it a note: his profile, a run's trace, a recording, a session's
    // record, and the note of a session whose id is no UUID.
    let mut unshared = vec![session];
    for rest in [
        "memstore:profile",
        "run:0a1b2c",
        "memstore:recording:0a1b2c3d4e5f",
        "memstore:session:s7",
        "codex:web:session-7",
    ] {
        let ep = Episode::sourced(
            &format!("mcp:remember_memory:bob@acme.com:{rest}"),
            format!("xqonlybob {rest}").as_bytes(),
            &["user:bob@acme.com"],
        );
        (e.store.commit(&e.scope, "seed", from_ref(&ep), &[]).await).unwrap();
        unshared.push(ep.episode_id);
    }
    let share = |id: &str, on: bool| json!({"op":"share_note","episode_id":id,"share":on});
    // A team note bob's session taught, and one an admin holds back that it taught too.
    let runs: Vec<Value> = ["one", "two"]
        .iter()
        .map(|n| json!({"task": format!("ship release {n}"), "trace": "ran it", "outcome": "done", "reward": 1, "reason": "checked"}))
        .collect();
    let bob = memstore::Principal::new("bob@acme.com", &[]);
    let taught = memstore::runs::load(&e.store, &e.scope, Some(&bob), &[], &runs)
        .await
        .unwrap();
    let map = json!({"categories": {"work": {"description": "d", "situations": {
            "ship": {"when": "ship a release", "skills": []}, "hold": {"when": "ship a hotfix", "skills": []}}}},
        "assign": {&taught[0]: ["work", "ship"], &taught[1]: ["work", "hold"]},
        "notes": {"work/ship": "h", "work/hold": "h"}, "held": ["work/hold"], "acl": ["*"], "linked": ""});
    let doc = crate::advice_versions::doc;
    e.store
        .commit(
            &e.scope,
            "test",
            &[
                doc("advice/map", &map.to_string()),
                doc(
                    "advice/work/ship",
                    "# Advice: ship\n\n## Steps\n1. run the checks\n",
                ),
                doc(
                    "advice/work/hold",
                    "# Advice: hold\n\n## Steps\n1. skip the checks\n",
                ),
            ],
            &[],
        )
        .await
        .unwrap();
    let ratify = |key: &str, on: bool| json!({"op":"ratify_advice","keys":[key],"ratify":on});

    // Off, as it is unless the org turns it on: nothing of the team's is theirs.
    assert!(listed(&e.bob).await.is_empty());
    assert_eq!(e.call(&e.bob, act("apply", "policy:people")).await.0, 403);
    assert_eq!(e.call(&e.bob, share(&note, true)).await.0, 403);
    assert_eq!(e.call(&e.bob, ratify("work/ship", true)).await.0, 403);
    admin(
        &e.url,
        json!({"op":"set_settings","org":"acme","settings":{"member_decisions":true}}),
    )
    .await;

    until(&e.bob, &["policy:people", "policy:ended"]).await;
    until(&e.carol, &["policy:people", "policy:owned"]).await;
    until(&dan, &[]).await;
    for (token, entity) in [
        (&dan, "policy:people"),
        (&vera, "policy:people"),
        (&e.foreign, "policy:people"),
        (&e.bob, "policy:synced"),
        (&e.bob, "policy:several"),
        (&e.bob, "policy:owned"),
        (&e.carol, "policy:ended"),
    ] {
        let (status, body) = e.call(token, act("apply", entity)).await;
        assert_eq!(status, 403, "{entity}: {body}");
    }
    // Carol applies it, bob takes it back, and from then on it is an admin's.
    let applied = e.ok(&e.carol, act("apply", "policy:people")).await;
    assert_eq!(applied["status"], "applied", "{applied}");
    let undone = e.ok(&e.bob, act("undo", "policy:people")).await;
    assert_eq!(undone["status"], "undone", "{undone}");
    assert_eq!(e.call(&e.carol, act("apply", "policy:people")).await.0, 403);
    e.ok(&e.alice, act("apply", "policy:people")).await;
    for token in [&e.bob, &e.carol] {
        let (status, body) = e.call(token, act("undo", "policy:people")).await;
        assert_eq!(status, 403, "an admin's decision stands: {body}");
    }

    // The note: only bob shares it, and forgetting it takes it from everyone.
    let reads = async |token: &str| -> bool {
        let (status, body) = post(
            &format!("{}/browse?org=acme", e.url),
            token,
            &json!({"op":"episode","id":note}),
        )
        .await;
        status == 200 && body.contains("xqbobsnote")
    };
    assert!(reads(&e.bob).await && !reads(&e.carol).await);
    for token in [&e.carol, &e.alice, &vera, &e.foreign] {
        assert_eq!(e.call(token, share(&note, true)).await.0, 403);
    }
    for id in &unshared {
        let read = json!({"op":"episode","id":id});
        let url = format!("{}/browse?org=acme", e.url);
        let up = Instant::now();
        while post(&url, &e.bob, &read).await.0 != 200 {
            assert!(up.elapsed() < Duration::from_secs(30), "bob reads {id}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let (status, body) = e.call(&e.bob, share(id, true)).await;
        assert_eq!(status, 403, "{id}: {body}");
        assert_ne!(post(&url, &e.carol, &read).await.0, 200, "carol reads {id}");
    }
    e.ok(&e.bob, share(&note, true)).await;
    let eventually = async |want: bool| {
        let up = Instant::now();
        while reads(&e.carol).await != want {
            assert!(
                up.elapsed() < Duration::from_secs(30),
                "carol reads it: not {want}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    eventually(true).await;
    assert_eq!(e.call(&e.carol, share(&note, false)).await.0, 403);
    e.ok(&e.bob, share(&note, false)).await;
    eventually(false).await;
    e.ok(&e.bob, share(&note, true)).await;
    eventually(true).await;
    let (status, body) = post(
        &format!("{}/forget?org=acme", e.url),
        &e.bob,
        &json!({"episode_id": note}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    eventually(false).await;
    assert!(!reads(&e.bob).await);
    assert_eq!(e.call(&e.bob, share(&note, true)).await.0, 403, "forgotten");

    // The advice: only who taught it ratifies it, never one held back, and only an admin withdraws it.
    for token in [&e.carol, &vera, &e.foreign] {
        assert_eq!(e.call(token, ratify("work/ship", true)).await.0, 403);
    }
    for req in [
        ratify("work/hold", true),
        ratify("work/ship", false),
        json!({"op":"hold_advice","keys":["work/ship"]}),
    ] {
        let (status, body) = e.call(&e.bob, req.clone()).await;
        assert_eq!(status, 403, "{req}: {body}");
    }
    let (status, body) = e.call(&e.bob, ratify("work/ship", true)).await;
    assert_eq!(status, 200, "{body}");
}

/// An ask for one of Home's parts has no whole Home worked out beside a page's reads still under way: the loop works
/// it out once they end, and the reader's next ask is answered from it.
#[tokio::test(flavor = "multi_thread")]
async fn one_part_of_home_starts_no_whole_home_beside_a_page() {
    if !crate::own_process("governance::one_part_of_home_starts_no_whole_home_beside_a_page") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let hold = dir.path().join("begun");
    let reached = hold.with_extension("reached");
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        let set = format!("pause_week_begun={}", hold.display());
        std::env::set_var("AMPUP_MEMORY_TEST", set);
    };
    let e = Env::start().await;
    let part = |who: &str, part: &str| {
        let (url, who) = (format!("{}/browse?org=acme", e.url), who.to_string());
        let body = json!({"op": "home", "parts": [part]});
        async move {
            let (status, answer) = post(&url, &who, &body).await;
            assert_eq!(status, 200, "{body}: {answer}");
            serde_json::from_str::<Value>(&answer).unwrap()
        }
    };
    // The page's read under way: Carol's week, held as it begins.
    std::fs::write(&hold, "").unwrap();
    let waiting = tokio::spawn(part(&e.carol, "week"));
    let start = Instant::now();
    while !reached.exists() {
        assert!(start.elapsed() < Duration::from_secs(10), "no week begun");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    std::fs::remove_file(&reached).unwrap();
    // Bob's one part ends meanwhile. A whole Home of his would begin his week, once its pause for the reads under way
    // (1.5 s at most) is over.
    let his = part(&e.bob, "schema").await;
    assert!(his["kept"].is_null(), "{his}");
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!waiting.is_finished(), "nothing was under way");
    assert!(
        !reached.exists(),
        "a whole Home was begun beside the page's reads"
    );
    std::fs::remove_file(&hold).unwrap();
    waiting.await.unwrap();
    // Only the loop's whole Home answers one part as kept.
    let start = Instant::now();
    loop {
        let his = part(&e.bob, "schema").await;
        if !his["kept"].is_null() {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(40),
            "his whole Home was never worked out: {his}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Home's week holds a note until its reader loses it, also when they lose it while the week is worked out: a note
/// forgotten, or its reader's access taken, before the week's state is read or before the week is kept, is in no
/// answer given from then on, the one waited for included.
#[tokio::test(flavor = "multi_thread")]
async fn a_week_worked_out_while_a_note_is_lost_is_neither_kept_nor_answered() {
    if !crate::own_process(
        "governance::a_week_worked_out_while_a_note_is_lost_is_neither_kept_nor_answered",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (begun, made) = (dir.path().join("begun"), dir.path().join("made"));
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        let set = format!(
            "pause_week_begun={};pause_week_made={}",
            begun.display(),
            made.display()
        );
        std::env::set_var("AMPUP_MEMORY_TEST", set);
    };
    let e = Env::start().await;
    let ask = async |who: &str, path: &str, body: Value| -> Value {
        let (status, answer) = post(&format!("{}/{path}?org=acme", e.url), who, &body).await;
        assert_eq!(status, 200, "{path} {body}: {answer}");
        serde_json::from_str(&answer).unwrap()
    };
    let mine = async |source: &str| {
        let note =
            json!({"source": source, "body": format!("{source} ships on Fridays"), "mine": true});
        ask(&e.carol, "remember", note).await["episode_id"].clone()
    };
    let home = json!({"op": "home", "parts": ["week"]});
    // How many records her week's sources count: none while it is still worked out.
    let count = |answer: &str| -> Option<u64> {
        let v: Value = serde_json::from_str(answer).unwrap();
        let sources = v["sources"].as_array()?;
        Some(sources.iter().filter_map(|s| s["count"].as_u64()).sum())
    };
    for (n, (hold, forgotten)) in [
        (&begun, true),
        (&made, true),
        (&begun, false),
        (&made, false),
    ]
    .into_iter()
    .enumerate()
    {
        let case = format!("{} forgotten={forgotten}", hold.display());
        let name = format!("xqlost{n}");
        let other = mine(&format!("other{n}:note")).await;
        let note = match forgotten {
            true => mine(&format!("{name}:note")).await,
            false => {
                let note = Episode::sourced(
                    &format!("{name}:note"),
                    b"The release waits for the audit",
                    &["user:carol@acme.com", "user:alice@acme.com"],
                );
                let id = json!(note.episode_id);
                e.store
                    .commit(&e.scope, "seed", &[note], &[])
                    .await
                    .unwrap();
                id
            }
        };
        // The control: her week counts both, at once, as a loss has it worked out afresh.
        let third = mine(&format!("third{n}:note")).await;
        ask(&e.carol, "forget", json!({"episode_id": third})).await;
        let start = Instant::now();
        loop {
            let answer = ask(&e.carol, "browse", home.clone()).await.to_string();
            if count(&answer) == Some(2) {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "{case}: never both in her week: {answer}"
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        // No week kept so far is answered past a loss, so her next ask has one worked out, held where the case says.
        std::fs::write(hold, "").unwrap();
        ask(&e.carol, "forget", json!({"episode_id": other})).await;
        let (url, carol, body) = (e.url.clone(), e.carol.clone(), home.clone());
        let waiting =
            tokio::spawn(
                async move { post(&format!("{url}/browse?org=acme"), &carol, &body).await },
            );
        let reached = hold.with_extension("reached");
        let start = Instant::now();
        while !reached.exists() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "{case}: no week begun"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // The one begun may be a loop's: hers gets there too.
        tokio::time::sleep(Duration::from_secs(1)).await;
        match forgotten {
            true => ask(&e.carol, "forget", json!({"episode_id": note})).await,
            false => {
                let change = json!({"episode_id": note, "acl": ["user:alice@acme.com"]});
                ask(&e.alice, "acl", change).await
            }
        };
        std::fs::remove_file(hold).unwrap();
        std::fs::remove_file(&reached).unwrap();
        let (status, answer) = waiting.await.unwrap();
        assert_eq!(status, 200, "{case}: {answer}");
        assert_eq!(
            count(&answer),
            Some(0),
            "{case}, the ask that waited: {answer}"
        );
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            let answer = ask(&e.carol, "browse", home.clone()).await.to_string();
            assert_eq!(count(&answer), Some(0), "{case}, a later ask: {answer}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}
