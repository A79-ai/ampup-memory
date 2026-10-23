//! An org's `directory` key, end to end: a real `memstore serve` over HTTP on a local catalog, every caller
//! selecting an org (`MEMSTORE_DIRECTORY=required`), two orgs (`acme`, admin alice, member bob; `globex`,
//! admin gary). A SCIM bridge holds acme's directory key and manages acme's people with it, no person's token.
//!
//! The rule (README, "Service keys"): a directory key, made by an org admin, org-wide only, may through
//! `/admin` read its own org's `show` and add members (never admins, never demoting one), remove members
//! (never an admin), and create, delete and fill teams, in its own org only; a team holding what an admin set up
//! (keys, settings, group mappings, domains) is the admin's to delete. Everything else `/admin` does
//! (providers, keys, sync, invites, settings, domains, group maps, audit, offboarding, deletes) is refused, as
//! is any other org, and it reads and writes no memory. Its changes are the key's in the audit, and a member it
//! removes loses the org from their next request.

use std::time::{Duration, Instant};

use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

use crate::ingest_keys::{CLIENT_ID, batch, id_token, post, start_idp};

const ADMIN_KEY: &str = "msk_platform_admin_for_directory_keys";

#[tokio::test(flavor = "multi_thread")]
async fn a_directory_key_manages_its_orgs_members_and_nothing_else() {
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    Store::new(catalog.clone())
        .ensure_scope(&Scope::Org)
        .await
        .unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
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
            catalog: Some(catalog.clone()),
            token_auth: Some(auth),
            directory_only: true,
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let up = Instant::now();
    while reqwest::get(&s).await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let admin = format!("{s}/admin");
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}]}),
        json!({"op": "create_team", "org": "acme", "team": "eng"}),
        json!({"op": "create_org", "org": "globex", "admin": "gary@globex.com"}),
    ] {
        let (status, body) = post(&admin, ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    let alice = id_token(&issuer, "alice@acme.com");
    let bob = id_token(&issuer, "bob@acme.com");
    let new_key = |name: &str| format!("msk_{}{name}", uuid::Uuid::new_v4().simple());
    let create = |name: &str, team: Option<&str>, key: &str| json!({"op": "create_key", "org": "acme", "name": name, "team": team, "role": "directory", "key": key});

    // Made by an org admin (a person), org-wide only; not by a member, and never a team's.
    let scim = new_key("scim");
    let (status, body) = post(&admin, &bob, &[], &create("scim", None, &scim)).await;
    assert_eq!(status, 403, "a member made a directory key: {body}");
    let (status, body) = post(&admin, &alice, &[], &create("scim", Some("eng"), &scim)).await;
    assert_eq!(status, 403, "a team's directory key: {body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("leave out the team"),
        "{body}"
    );
    let (status, body) = post(&admin, &alice, &[], &create("scim", None, &scim)).await;
    assert_eq!(status, 200, "alice makes the directory key: {body}");
    // Another org's admin can't make one for acme.
    let gary = id_token(&issuer, "gary@globex.com");
    let (status, body) = post(&admin, &gary, &[], &create("scim2", None, &new_key("x"))).await;
    assert_eq!(status, 403, "globex's admin made acme a key: {body}");

    let bridge = async |change: Value| post(&admin, &scim, &[], &change).await;

    // `show`: its own org, and nothing else.
    let (status, body) = bridge(json!({"op": "show"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["view"], json!(["acme"]), "{body}");
    let (status, body) = bridge(json!({"op": "show", "org": "acme"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["view"]["members"]["bob@acme.com"], "member", "{body}");
    assert_eq!(body["view"]["keys"]["scim"]["role"], "directory", "{body}");
    let (status, body) = bridge(json!({"op": "show", "org": "globex"})).await;
    assert_eq!(status, 403, "another org's view: {body}");

    // Each allowed change, in its own org.
    for (what, change) in [
        (
            "add a member",
            json!({"op": "add_member", "org": "acme", "user": "carol@acme.com", "role": "member"}),
        ),
        (
            "add a member, role left out",
            json!({"op": "add_member", "org": "acme", "user": "dave@acme.com"}),
        ),
        (
            "create a team",
            json!({"op": "create_team", "org": "acme", "team": "sales"}),
        ),
        (
            "add to a team (erin isn't a member yet: she becomes one)",
            json!({"op": "add_to_team", "org": "acme", "team": "sales", "users": ["carol@acme.com", "erin@acme.com"]}),
        ),
        (
            "add an admin to a team",
            json!({"op": "add_to_team", "org": "acme", "team": "sales", "users": ["alice@acme.com"]}),
        ),
        (
            "remove from a team",
            json!({"op": "remove_from_team", "org": "acme", "team": "sales", "users": ["erin@acme.com"]}),
        ),
        (
            "remove a member",
            json!({"op": "remove_member", "org": "acme", "user": "dave@acme.com"}),
        ),
        (
            "a dry run",
            json!({"op": "create_team", "org": "acme", "team": "tmp", "dry_run": true}),
        ),
        (
            "create a team to delete",
            json!({"op": "create_team", "org": "acme", "team": "gone"}),
        ),
        (
            "delete a team",
            json!({"op": "delete_team", "org": "acme", "team": "gone"}),
        ),
    ] {
        let (status, body) = bridge(change.clone()).await;
        assert_eq!(status, 200, "{what}: {change}: {body}");
    }
    let (status, view) = post(&admin, &alice, &[], &json!({"op": "show", "org": "acme"})).await;
    assert_eq!(status, 200, "{view}");
    let v = &view["view"];
    assert_eq!(v["members"]["carol@acme.com"], "member", "{v}");
    assert_eq!(v["members"]["erin@acme.com"], "member", "{v}");
    assert_eq!(v["members"]["alice@acme.com"], "admin", "{v}");
    assert!(v["members"].get("dave@acme.com").is_none(), "{v}");
    assert_eq!(
        v["teams"]["sales"],
        json!(["alice@acme.com", "carol@acme.com"]),
        "{v}"
    );
    assert!(
        v["teams"].get("gone").is_none() && v["teams"].get("tmp").is_none(),
        "{v}"
    );

    // Refused: what only an admin (or the operator) does, admins themselves, another org.
    let gh = "https://idp.example.com";
    let refused = [
        (
            "add an admin",
            json!({"op": "add_member", "org": "acme", "user": "mallory@acme.com", "role": "admin"}),
            "never admins",
        ),
        (
            "promote a member",
            json!({"op": "add_member", "org": "acme", "user": "bob@acme.com", "role": "admin"}),
            "never admins",
        ),
        (
            "demote an admin",
            json!({"op": "add_member", "org": "acme", "user": "alice@acme.com", "role": "member"}),
            "is an admin of acme",
        ),
        (
            "remove an admin",
            json!({"op": "remove_member", "org": "acme", "user": "alice@acme.com"}),
            "is an admin of acme",
        ),
        (
            "add a member to another org",
            json!({"op": "add_member", "org": "globex", "user": "mallory@globex.com"}),
            "may not change org globex",
        ),
        (
            "remove another org's member",
            json!({"op": "remove_member", "org": "globex", "user": "gary@globex.com"}),
            "may not change org globex",
        ),
        (
            "create a team in another org",
            json!({"op": "create_team", "org": "globex", "team": "x"}),
            "may not change org globex",
        ),
        (
            "invite",
            json!({"op": "invite", "org": "acme", "members": [{"user": "mallory@acme.com", "role": "admin"}]}),
            "is a directory key",
        ),
        (
            "sync",
            json!({"op": "sync", "org": "acme", "members": [{"user": "mallory@acme.com", "role": "admin"}]}),
            "is a directory key",
        ),
        (
            "set a provider",
            json!({"op": "set_provider", "org": "acme", "provider": {"kind": "oidc", "issuer": gh, "client_ids": ["c"]}}),
            "is a directory key",
        ),
        (
            "remove the provider",
            json!({"op": "remove_provider", "org": "acme"}),
            "is a directory key",
        ),
        (
            "make a key",
            json!({"op": "create_key", "org": "acme", "name": "more", "role": "writer", "key": new_key("more")}),
            "is a directory key",
        ),
        (
            "make another directory key",
            json!({"op": "create_key", "org": "acme", "name": "more", "role": "directory", "key": new_key("more")}),
            "is a directory key",
        ),
        (
            "revoke its own key",
            json!({"op": "revoke_key", "org": "acme", "name": "scim"}),
            "is a directory key",
        ),
        (
            "set settings",
            json!({"op": "set_settings", "org": "acme", "settings": {"compile": true}}),
            "is a directory key",
        ),
        (
            "set the profile",
            json!({"op": "set_profile", "org": "acme", "profile": {"description": "x"}}),
            "is a directory key",
        ),
        (
            "add a domain",
            json!({"op": "add_domain", "org": "acme", "domain": "acme.com"}),
            "is a directory key",
        ),
        (
            "remove a domain",
            json!({"op": "remove_domain", "org": "acme", "domain": "acme.com"}),
            "is a directory key",
        ),
        (
            "map a group",
            json!({"op": "map_group", "org": "acme", "group": "g", "team": "eng"}),
            "is a directory key",
        ),
        (
            "unmap a group",
            json!({"op": "unmap_group", "org": "acme", "group": "g", "team": "eng"}),
            "is a directory key",
        ),
        (
            "import keys",
            json!({"op": "import_keys", "org": "acme", "role": "writer", "self": true}),
            "is a directory key",
        ),
        (
            "delete the org",
            json!({"op": "delete_org", "org": "acme", "confirm": "acme"}),
            "is a directory key",
        ),
        (
            "create an org",
            json!({"op": "create_org", "org": "initech"}),
            "is a directory key",
        ),
        (
            "create an org bound to an Auth0 Organization",
            json!({"op": "create_org", "org": "umbrella", "auth0_org": "org_umbrella123"}),
            "is a directory key",
        ),
        (
            "bind its org to an Auth0 Organization",
            json!({"op": "set_auth0_org", "org": "acme", "auth0_org": "org_acme123"}),
            "is a directory key",
        ),
        (
            "unbind its org from Auth0",
            json!({"op": "set_auth0_org", "org": "acme", "auth0_org": null}),
            "is a directory key",
        ),
        (
            "read the audit",
            json!({"op": "audit", "org": "acme"}),
            "is a directory key",
        ),
        (
            "forget a user",
            json!({"op": "forget_user", "org": "acme", "user": "bob@acme.com"}),
            "is a directory key",
        ),
        (
            "export the org",
            json!({"op": "export_org", "org": "acme"}),
            "is a directory key",
        ),
        (
            "set a schema",
            json!({"op": "set_schema", "org": "acme", "schema": "sales"}),
            "is a directory key",
        ),
        (
            "snapshot the directory",
            json!({"op": "snapshot"}),
            "is a directory key",
        ),
    ];
    for (what, change, says) in &refused {
        let (status, body) = bridge(change.clone()).await;
        assert_eq!(status, 403, "{what}: {change}: {body}");
        let error = body["error"].as_str().unwrap_or_default();
        assert!(error.contains(says), "{what}: {body}");
    }
    let (status, view) = post(&admin, &alice, &[], &json!({"op": "show", "org": "acme"})).await;
    assert_eq!(status, 200, "{view}");
    let v = &view["view"];
    assert_eq!(v["members"]["alice@acme.com"], "admin", "{v}");
    assert_eq!(v["members"]["bob@acme.com"], "member", "{v}");
    assert!(v["members"].get("mallory@acme.com").is_none(), "{v}");
    assert!(v["auth0_org"].is_null(), "the key bound acme to Auth0: {v}");
    assert_eq!(
        v["keys"].as_object().unwrap().keys().collect::<Vec<_>>(),
        vec!["scim"],
        "{v}"
    );
    assert!(
        v["provider"].is_null() && v["domains"].as_object().is_none_or(|d| d.is_empty()),
        "{v}"
    );

    // No memory: no read, no write, on any route, its org selected or not.
    let note = json!({"source": "ci:x", "body": "a note"});
    let mcp_list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let mcp_search = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                            "params": {"name": "search_memory", "arguments": {"query": "x"}}});
    let search = json!({"calls": [["record", 5]]});
    for (route, sel, body) in [
        ("/search", vec![], &search),
        ("/search", vec![("x-memstore-org", "acme")], &search),
        ("/query", vec![], &json!({"calls": [["find decisions"]]})),
        ("/episode", vec![], &json!({"calls": [["e"]]})),
        ("/remember", vec![], &note),
        ("/ingest", vec![], &batch("note:crm:1", "x", &["group:g"])),
        ("/mcp", vec![], &mcp_list),
        ("/mcp", vec![], &mcp_search),
        ("/me", vec![], &json!({})),
        ("/browse", vec![], &json!({})),
        ("/goals", vec![], &json!({})),
    ] {
        let (status, v) = post(&format!("{s}{route}"), &scim, &sel, body).await;
        assert_eq!(status, 403, "{route} {sel:?}: {v}");
        assert!(v.to_string().contains("directory key"), "{route}: {v}");
    }

    // A member the bridge removes loses the org from their next request.
    let carol = id_token(&issuer, "carol@acme.com");
    let (status, v) = post(&format!("{s}/search?org=acme"), &carol, &[], &search).await;
    assert_eq!(status, 200, "carol, a member: {v}");
    let (status, v) =
        bridge(json!({"op": "remove_member", "org": "acme", "user": "carol@acme.com"})).await;
    assert_eq!(status, 200, "{v}");
    let (status, v) = post(&format!("{s}/search?org=acme"), &carol, &[], &search).await;
    assert_eq!(status, 403, "carol, removed: {v}");
    let (status, v) = post(
        &format!("{s}/search?org=acme&team=sales"),
        &carol,
        &[],
        &search,
    )
    .await;
    assert_eq!(status, 403, "carol, removed, through her team: {v}");

    // Its changes are the key's in the org's audit, and so are its refusals.
    let (status, audit) = post(&admin, &alice, &[], &json!({"op": "audit", "org": "acme"})).await;
    assert_eq!(status, 200, "{audit}");
    let events = audit["events"].as_array().unwrap();
    let by_key = |kind: &str| -> Vec<&Value> {
        events
            .iter()
            .filter(|e| e["kind"] == kind && e["actor"] == "key:acme/scim")
            .collect()
    };
    let changes = by_key("change");
    for says in ["carol@acme.com", "dave@acme.com", "sales", "gone"] {
        assert!(
            changes
                .iter()
                .any(|e| e["detail"].as_str().unwrap().contains(says)),
            "no change of the key's names {says}: {changes:?}"
        );
    }
    let refusals = by_key("refusal");
    assert!(
        refusals.iter().any(|e| e["reason"] == "directory_key_data"),
        "{refusals:?}"
    );
    assert!(
        refusals.iter().any(|e| e["reason"] == "service_key_admin"),
        "{refusals:?}"
    );

    // A team an admin set up is the admin's to delete: one holding a service key, team settings, an IdP group
    // mapping or a domain that joins people to it is refused to the key, and left as it was; a team of members
    // only goes. (Its own org, set up by the operator, with a provider of its own for the group mapping.)
    let ini_key = new_key("iscim");
    for change in [
        json!({"op": "create_org", "org": "initech", "admin": "ivan@initech.com"}),
        json!({"op": "create_key", "org": "initech", "name": "scim", "role": "directory", "key": ini_key}),
        json!({"op": "set_provider", "org": "initech", "provider": {"kind": "oidc", "issuer": issuer,
               "client_ids": ["initech-cli"], "groups_claim": "groups"}}),
        json!({"op": "create_team", "org": "initech", "team": "keyed"}),
        json!({"op": "create_key", "org": "initech", "name": "feed", "team": "keyed", "role": "ingest",
               "key": new_key("feed")}),
        json!({"op": "create_team", "org": "initech", "team": "tuned"}),
        json!({"op": "set_settings", "org": "initech", "team": "tuned",
               "settings": {"compile": false, "compile_sources": ["kb:", "github:A79-ai/"]}}),
        json!({"op": "create_team", "org": "initech", "team": "mapped"}),
        json!({"op": "map_group", "org": "initech", "group": "okta-eng", "team": "mapped"}),
        json!({"op": "create_team", "org": "initech", "team": "joined"}),
        json!({"op": "add_domain", "org": "initech", "domain": "initech.com", "team": "joined"}),
        json!({"op": "create_team", "org": "initech", "team": "plain"}),
        json!({"op": "add_to_team", "org": "initech", "team": "plain", "users": ["ivan@initech.com", "pat@initech.com"]}),
    ] {
        let (status, body) = post(&admin, ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    // A compile source is a source prefix or *, nothing blank or padded.
    let (status, body) = post(
        &admin,
        ADMIN_KEY,
        &[],
        &json!({"op": "set_settings", "org": "initech", "settings": {"compile_sources": [" kb:"]}}),
    )
    .await;
    assert_ne!(status, 200, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("invalid compile source"),
        "{body}"
    );
    for (team, says) in [
        ("keyed", "service keys (feed)"),
        ("tuned", "team settings"),
        ("mapped", "IdP group mappings (okta-eng)"),
        ("joined", "domains that join people to it (initech.com)"),
    ] {
        let change = json!({"op": "delete_team", "org": "initech", "team": team});
        let (status, body) = post(&admin, &ini_key, &[], &change).await;
        assert_eq!(status, 403, "deleting {team}: {body}");
        let error = body["error"].as_str().unwrap_or_default();
        assert!(
            error.contains(says) && error.contains("an org admin must"),
            "deleting {team}: {body}"
        );
    }
    let (status, body) = post(
        &admin,
        &ini_key,
        &[],
        &json!({"op": "delete_team", "org": "initech", "team": "plain"}),
    )
    .await;
    assert_eq!(status, 200, "deleting a team of members only: {body}");
    let (status, view) = post(
        &admin,
        ADMIN_KEY,
        &[],
        &json!({"op": "show", "org": "initech"}),
    )
    .await;
    assert_eq!(status, 200, "{view}");
    let v = &view["view"];
    for team in ["keyed", "tuned", "mapped", "joined"] {
        assert!(v["teams"].get(team).is_some(), "{team} was deleted: {v}");
    }
    assert!(v["teams"].get("plain").is_none(), "{v}");
    assert_eq!(v["keys"]["feed"]["team"], "keyed", "{v}");
    assert_eq!(v["team_settings"]["tuned"]["compile"], false, "{v}");
    assert_eq!(
        v["team_settings"]["tuned"]["compile_sources"],
        json!(["kb:", "github:A79-ai/"]),
        "{v}"
    );
    assert_eq!(v["groups"]["okta-eng"], json!(["mapped"]), "{v}");
    assert_eq!(v["domains"]["initech.com"], "joined", "{v}");
    // The admin still can.
    let (status, body) = post(
        &admin,
        ADMIN_KEY,
        &[],
        &json!({"op": "delete_team", "org": "initech", "team": "keyed"}),
    )
    .await;
    assert_eq!(status, 200, "the operator deletes a keyed team: {body}");

    // Revoked, it does nothing.
    let (status, v) = post(
        &admin,
        &alice,
        &[],
        &json!({"op": "revoke_key", "org": "acme", "name": "scim"}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    let (status, v) =
        bridge(json!({"op": "add_member", "org": "acme", "user": "zed@acme.com"})).await;
    assert!(status == 401 || status == 403, "{status}: {v}");
    let (status, v) = post(&admin, &alice, &[], &json!({"op": "show", "org": "acme"})).await;
    assert_eq!(status, 200, "{v}");
    assert!(v["view"]["members"].get("zed@acme.com").is_none(), "{v}");
}
