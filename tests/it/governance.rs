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

struct Env {
    _dir: tempfile::TempDir,
    store: Store,
    scope: Scope,
    url: String,
    alice: String,
    bob: String,
    carol: String,
    foreign: String,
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
        let keys = json!([{"id":"platform","sha256":auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),"user":"svc:platform","admin":true}]);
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

    async fn reads(&self, wanted: &str, forbidden: &str) {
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
    for token in [&e.alice, &e.carol, &e.foreign] {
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
    let close = [(old_fact.fact_id.as_str(), memstore::now_micros(), &old)];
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
    let note = Episode::new("advice:learn", b"refund advice", &["group:acme.all"])
        .version_of("advice/refunds");
    assert!(
        e.store
            .commit(&e.scope, "advice:learn", &[note], &[])
            .await
            .is_err()
    );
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
async fn changed_bases_and_private_evidence_require_a_new_review() {
    let e = Env::start().await;
    let entity = "policy:refund-window";
    let (before, _) = e.seed(entity, "thirty").await;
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
    let fact = Fact::new(entity, "refund_days", "xprivate-value").from_episodes(&[&private]);
    e.store
        .commit_on(&e.scope, "private", "agent", &[private], &[fact])
        .await
        .unwrap();
    let (status, body) = e
        .call(&e.bob, json!({"op":"propose_branch","branch":"private"}))
        .await;
    assert_eq!(status, 403, "{body}");
    assert!(!body.to_string().contains("xprivate-value"), "{body}");
    // Carol, who may read the private note, proposes it; the inbox and the graph show it to her alone.
    let private_review = e
        .ok(&e.carol, json!({"op":"propose_branch","branch":"private"}))
        .await;
    let mine = e.ok(&e.carol, json!({"op":"list_proposals"})).await;
    assert!(
        mine["proposals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == private_review["proposal"]["id"]),
        "{mine}"
    );
    let theirs = e.ok(&e.bob, json!({"op":"list_proposals"})).await;
    assert!(!theirs.to_string().contains("xprivate-value"), "{theirs}");
    assert!(
        !theirs["proposals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == private_review["proposal"]["id"]),
        "{theirs}"
    );
    let graph = e.ok(&e.bob, json!({"op":"entity_graph"})).await;
    assert!(
        !graph
            .to_string()
            .contains(private_review["proposal"]["id"].as_str().unwrap())
    );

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
        if !body.contains(&fact.fact_id) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "{body}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(e.decide(&e.bob, &proposal, "approve").await.0, 403);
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
            .map(|v| v.as_str().unwrap().to_string())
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
