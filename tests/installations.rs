//! Who owns each connector installation, end to end: real `memstore serve`s over HTTP, an admin key
//! registering and revoking installations in `memory_system.installations`, the way the connectors
//! service does when someone connects a source.

use std::sync::Arc;
use std::time::{Duration, Instant};

use memstore::auth::{self, TokenAuth};
use memstore::people::directory::{self, Actor, Change};
use memstore::server::{Options, serve_with};
use memstore::{Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const APP_KEY: &str = "msk_app_key_for_tests";
const OPS_KEY: &str = "msk_ops_admin_key_for_tests";

fn token_auth() -> TokenAuth {
    let key_row = |id: &str, key: &str, groups: &[&str], admin: bool| {
        json!({"id": id, "sha256": auth::hex(&sha2::Sha256::digest(key.as_bytes())),
               "user": format!("svc:{id}"), "groups": groups, "admin": admin})
    };
    let keys = json!([
        key_row("app", APP_KEY, &["acme"], false),
        key_row("ops", OPS_KEY, &[], true)
    ]);
    TokenAuth::new(Some(&keys.to_string()), None).unwrap()
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Env {
    ports: Vec<u16>,
    catalog: Arc<dyn iceberg::Catalog>,
    http: reqwest::Client,
    _dir: tempfile::TempDir,
}

/// `servers` servers on one local catalog, as replicas behind a load balancer would be.
async fn start(servers: usize) -> Env {
    start_on(servers, true).await
}

/// The same; `scoped`: the scope's tables (and the system namespace) exist before the servers start,
/// as they do once anything has been written. Otherwise the deployment is brand new.
async fn start_on(servers: usize, scoped: bool) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    if scoped {
        Store::new(catalog.clone())
            .ensure_scope(&Scope::Org)
            .await
            .unwrap();
    }
    let http = reqwest::Client::new();
    let mut ports = vec![];
    for _ in 0..servers {
        let port = free_port();
        tokio::spawn(serve_with(
            port,
            Scope::Org,
            vec![],
            Options {
                catalog: Some(catalog.clone()),
                token_auth: Some(token_auth()),
                ..Default::default()
            },
        ));
        let up = Instant::now();
        while http
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .is_err()
        {
            assert!(
                up.elapsed() < Duration::from_secs(30),
                "server never came up"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        ports.push(port);
    }
    Env {
        ports,
        catalog,
        http,
        _dir: dir,
    }
}

impl Env {
    /// POST `body` to `/installations` on server `n`; the status and JSON body.
    async fn on(&self, n: usize, token: Option<&str>, body: Value) -> (u16, Value) {
        let mut req = self
            .http
            .post(format!("http://127.0.0.1:{}/installations", self.ports[n]))
            .body(body.to_string());
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let res = req.send().await.unwrap();
        let status = res.status().as_u16();
        (status, res.json().await.unwrap_or(Value::Null))
    }

    async fn call(&self, body: Value) -> (u16, Value) {
        self.on(0, Some(OPS_KEY), body).await
    }

    /// How many events the table holds, read through a store of its own.
    async fn recorded(&self) -> usize {
        Store::new(self.catalog.clone())
            .installation_events()
            .await
            .unwrap()
            .len()
    }
}

fn register(id: &str, group_ref: &str) -> Value {
    json!({"op": "register", "installation_id": id, "provider": "slack", "group_ref": group_ref})
}

/// A connection's life: registered to its owner, read back, registered again harmlessly, never handed to
/// someone else, revoked for good.
#[tokio::test]
async fn an_installation_keeps_its_owner_until_it_is_revoked_for_good() {
    let env = start(1).await;
    let (s, b) = env.call(register("inst-1", "acme")).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(b["installation"]["group_ref"], "acme");
    assert_eq!(b["installation"]["provider"], "slack");
    assert_eq!(b["installation"]["registered_by"], "svc:ops");
    assert!(b["installation"]["revoked_at"].is_null());
    assert!(b["installation"]["registered_for"].is_null());
    let (s, b) = env.call(register("inst-2", "acme:amy")).await;
    assert_eq!(s, 200, "{b}");
    let (s, _) = env.call(register("inst-3", "globex")).await;
    assert_eq!(s, 200);

    // The connectors service retries a registration it isn't sure landed: nothing new is written.
    assert_eq!(env.recorded().await, 3);
    let (s, _) = env.call(register("inst-1", "acme")).await;
    assert_eq!(s, 200);
    assert_eq!(env.recorded().await, 3);

    let (s, b) = env
        .call(json!({"op": "get", "installation_id": "inst-2"}))
        .await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(b["installation"]["group_ref"], "acme:amy");
    let (s, b) = env.call(json!({"op": "list", "org": "acme"})).await;
    assert_eq!(s, 200, "{b}");
    let ids: Vec<&str> = b["installations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["installation_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["inst-1", "inst-2"]);

    // Re-pointing a connection (another owner, or another provider) would hand its data to someone else.
    for body in [
        register("inst-1", "globex"),
        register("inst-1", "acme:bob"),
        json!({"op": "register", "installation_id": "inst-1", "provider": "github", "group_ref": "acme"}),
    ] {
        let (s, b) = env.call(body.clone()).await;
        assert_eq!(s, 409, "{body}: {b}");
    }

    let (s, b) = env
        .call(json!({"op": "revoke", "installation_id": "inst-1"}))
        .await;
    assert_eq!(s, 200, "{b}");
    assert!(b["installation"]["revoked_at"].as_i64().unwrap() > 0);
    let (s, _) = env
        .call(json!({"op": "revoke", "installation_id": "inst-1"}))
        .await;
    assert_eq!(s, 200, "revoking twice is harmless");
    let (s, b) = env.call(register("inst-1", "acme")).await;
    assert_eq!(
        s, 409,
        "a revoked installation is never registered again: {b}"
    );
    assert_eq!(env.recorded().await, 4);

    for op in ["revoke", "get"] {
        let (s, b) = env
            .call(json!({"op": op, "installation_id": "never"}))
            .await;
        assert_eq!(s, 404, "{op}: {b}");
    }
}

/// Only the platform's admin key reads or writes installations, and a refused request writes nothing.
#[tokio::test]
async fn only_an_admin_key_reads_or_writes_installations() {
    let env = start(1).await;
    for token in [None, Some(APP_KEY), Some("msk_not_a_key")] {
        for body in [
            register("inst-1", "acme"),
            json!({"op": "list"}),
            json!({"op": "get", "installation_id": "inst-1"}),
        ] {
            let (s, b) = env.on(0, token, body.clone()).await;
            assert_eq!(s, 401, "{token:?} {body}: {b}");
        }
    }
    assert_eq!(env.recorded().await, 0);
}

/// An owner must be a plain org (and user), in the directory once it has orgs; anything else is refused
/// before it is written. (With no orgs in the directory, any plain org goes: see the first test's globex.)
#[tokio::test]
async fn a_registration_names_a_real_owner() {
    let env = start(1).await;
    // Created before the server first reads the directory: its copy is reused for the staleness window.
    let owner = Actor {
        user: "owner".into(),
        superuser: true,
        ..Default::default()
    };
    let create = Change::CreateOrg {
        org: "acme".into(),
        admin: Some("alice@acme.com".into()),
    };
    directory::apply(&Store::new(env.catalog.clone()), &owner, &create)
        .await
        .unwrap();
    for (body, why) in [
        (register("inst-1", "globex"), "an org not in the directory"),
        (register("inst-1", "*"), "wildcard owner"),
        (register("inst-1", "acme:*"), "wildcard user"),
        (register("inst-1", "acme:amy:x"), "three parts"),
        (register("inst-1", ""), "empty owner"),
        (register("", "acme"), "empty id"),
        (
            json!({"op": "register", "installation_id": "inst-1", "group_ref": "acme"}),
            "no provider",
        ),
        (
            json!({"op": "rename", "installation_id": "inst-1"}),
            "unknown op",
        ),
    ] {
        let (s, b) = env.call(body).await;
        assert_eq!(s, 400, "{why}: {b}");
    }
    assert_eq!(env.recorded().await, 0);
    let (s, b) = env.call(register("inst-1", "acme:amy")).await;
    assert_eq!(s, 200, "{b}");
}

/// Two servers asked at once to register the same installation to different owners: one wins, the
/// others are told so, and every server agrees on the owner.
#[tokio::test]
async fn racing_registrations_settle_on_one_owner() {
    let env = start(2).await;
    let owners = [
        "acme", "globex", "acme:amy", "initech", "acme:bob", "umbrella",
    ];
    let tries = owners.iter().enumerate().map(|(i, o)| {
        let env = &env;
        async move {
            (
                *o,
                env.on(i % 2, Some(OPS_KEY), register("inst-1", o)).await,
            )
        }
    });
    let results = futures::future::join_all(tries).await;
    let won: Vec<_> = results.iter().filter(|(_, (s, _))| *s == 200).collect();
    assert_eq!(won.len(), 1, "{results:?}");
    for (o, (s, b)) in &results {
        assert!(*s == 200 || *s == 409, "{o}: {s} {b}");
    }
    let winner = won[0].0;
    assert_eq!(env.recorded().await, 1);
    for n in 0..2 {
        let (s, b) = env
            .on(
                n,
                Some(OPS_KEY),
                json!({"op": "get", "installation_id": "inst-1"}),
            )
            .await;
        assert_eq!(s, 200, "server {n}: {b}");
        assert_eq!(b["installation"]["group_ref"], winner);
    }
}

/// Connectors register an installation on one server and check a delivery against it moments later,
/// maybe on another: every server answers from the table as it is, and records the person the
/// connectors service acted for.
#[tokio::test]
async fn every_server_sees_a_registration_at_once_with_who_asked_for_it() {
    let env = start(2).await;
    let mut body = register("inst-1", "acme:amy");
    body["on_behalf_of"] = json!("amy@acme.com");
    let (s, b) = env.on(0, Some(OPS_KEY), body).await;
    assert_eq!(s, 200, "{b}");
    let get = json!({"op": "get", "installation_id": "inst-1"});
    let (s, b) = env.on(1, Some(OPS_KEY), get.clone()).await;
    assert_eq!(s, 200, "{b}");
    // The person is recorded beside the key that acted, never in its place.
    assert_eq!(b["installation"]["registered_by"], "svc:ops");
    assert_eq!(b["installation"]["registered_for"], "amy@acme.com");
    let (s, _) = env
        .on(
            1,
            Some(OPS_KEY),
            json!({"op": "revoke", "installation_id": "inst-1"}),
        )
        .await;
    assert_eq!(s, 200);
    let (s, b) = env.on(0, Some(OPS_KEY), get).await;
    assert_eq!(s, 200, "{b}");
    assert!(b["installation"]["revoked_at"].as_i64().is_some(), "{b}");

    for bad in [json!(""), json!(42), json!("x".repeat(201))] {
        let mut body = register("inst-2", "acme");
        body["on_behalf_of"] = bad.clone();
        let (s, b) = env.call(body).await;
        assert_eq!(s, 400, "{bad}: {b}");
    }
}

/// A brand-new deployment: connectors check and register installations before anything else was
/// ever written, so there is no system namespace yet.
#[tokio::test]
async fn a_new_deployment_answers_and_records_installations() {
    let env = start_on(1, false).await;
    let (s, b) = env
        .call(json!({"op": "get", "installation_id": "inst-1"}))
        .await;
    assert_eq!(s, 404, "{b}");
    let (s, b) = env.call(json!({"op": "list"})).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(b["installations"], json!([]));
    let (s, b) = env.call(register("inst-1", "acme")).await;
    assert_eq!(s, 200, "{b}");
    let (s, b) = env
        .call(json!({"op": "get", "installation_id": "inst-1"}))
        .await;
    assert_eq!(s, 200, "{b}");
}
