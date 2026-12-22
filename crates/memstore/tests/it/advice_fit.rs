//! Advice is served only for the very task asked, on a real `memstore serve` over HTTP with no decisions model, so
//! the chat router routes (a stand-in).
//!
//! A question of a kind of task the map knows but has no advice for is routed to it and served nothing, not a
//! neighbouring kind's note. A note the chat router picks is served only once the chat router, reading it whole,
//! finds it is for the very task asked: one it finds is for another task is served to no one.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

use crate::advice_versions::{doc, model};
use crate::isolation::{ADMIN_KEY, CLIENT_ID, admin, id_token, post, start_idp};

/// What `/advice` answers `bearer` for `question`.
async fn ask(s: &str, bearer: &str, question: &str) -> Value {
    let (status, body) = post(
        &format!("{s}/advice"),
        bearer,
        &json!({"question": question}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    serde_json::from_str(&body).unwrap()
}

#[tokio::test]
async fn advice_is_served_only_for_the_very_task_asked() {
    if !crate::own_process("advice_fit::advice_is_served_only_for_the_very_task_asked") {
        return;
    }
    let seen = Arc::new(Mutex::new(vec![]));
    let url = model(seen.clone()).await;
    // SAFETY: this test runs alone in its process (`own_process`).
    unsafe {
        std::env::set_var("AMPUP_MEMORY_DECIDE", "off");
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_EXTRACT", "openai");
        std::env::set_var("AMPUP_MEMORY_EXTRACT_URL", &url);
        std::env::set_var("AMPUP_MEMORY_EXTRACT_MODEL", "stand-in");
        std::env::set_var("AMPUP_MEMORY_ADVICE_ROUTE", "openrouter");
        std::env::set_var("AMPUP_MEMORY_ADVICE_ROUTE_URL", &url);
        std::env::set_var("AMPUP_MEMORY_ADVICE_ROUTE_KEY", "stand-in");
    }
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
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while reqwest::Client::new().get(s).send().await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    admin(
        s,
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
    )
    .await;
    admin(
        s,
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}]}),
    )
    .await;
    admin(
        s,
        json!({"op": "set_settings", "org": "acme", "settings": {"advice_evidence": 0}}),
    )
    .await;
    let bob = id_token(&issuer, "bob@acme.com");
    let acme = Scope::org("acme").unwrap();
    store.ensure_scope(&acme).await.unwrap();

    // Two kinds of task: ranking accounts, with a note, and deploying the service, with none.
    let map = json!({"categories": {"work": {"description": "d", "situations": {
            "do-it": {"when": "rank accounts by churn", "skills": []},
            "deploy": {"when": "deploy the billing service", "skills": []}}}},
        "assign": {}, "notes": {"work/do-it": "h"}, "acl": ["*"], "linked": "",
        "written": {"work/do-it": {"runs": 4, "wrong": 0, "context": "", "format": "kinds-4-general"}}});
    store
        .commit(
            &acme,
            "test",
            &[
                doc("advice/map", &map.to_string()),
                doc(
                    "advice/work/do-it",
                    "# Advice: rank\n\n## When\nrank accounts by churn\n\n## Steps\n1. [how-to] RANK-NOTE query the table\n",
                ),
            ],
            &[],
        )
        .await
        .unwrap();
    let up = Instant::now();
    loop {
        let got = ask(s, &bob, "rank accounts by churn").await;
        if got["situation"] == "work/do-it" {
            assert!(
                got["advice"].as_str().unwrap().contains("RANK-NOTE"),
                "{got}"
            );
            break;
        }
        assert!(up.elapsed() < Duration::from_secs(30), "{got}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // The note was served once the chat router found it fits.
    let fit_asked = |seen: &Arc<Mutex<Vec<String>>>| {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|p| p.starts_with("An AI agent was given the request below"))
            .count()
    };
    assert!(
        fit_asked(&seen) >= 1,
        "the routed note was served unchecked"
    );

    // A known kind of task with no advice: routed to it (its line is offered), and served nothing.
    let got = ask(s, &bob, "deploy the billing service to staging").await;
    assert_eq!(got["situation"], Value::Null, "{got}");
    assert!(!got.to_string().contains("RANK-NOTE"), "{got}");
    let routed = seen
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|p| p.contains("Which one line is the kind of task"))
        .cloned()
        .unwrap();
    assert!(
        routed.contains("`work/deploy`"),
        "a kind of task with no advice was left off the router's list: {routed}"
    );

    // The note the chat router picks, found by it not to be for the very task asked: served to no one.
    let before = fit_asked(&seen);
    let got = ask(s, &bob, "rank accounts by churn WRONG").await;
    assert_eq!(got["situation"], Value::Null, "{got}");
    assert!(!got.to_string().contains("RANK-NOTE"), "{got}");
    assert_eq!(fit_asked(&seen), before + 1, "the fit wasn't asked");
}

/// Fixed catalog replay. Check the actual ordered input to the router as well as what reached the
/// reader. The model is deterministic and the caller, not the model, determines visibility.
#[tokio::test]
async fn catalog_replay_respects_visibility_and_retractions() -> anyhow::Result<()> {
    if !crate::own_process("advice_fit::catalog_replay_respects_visibility_and_retractions") {
        return Ok(());
    }
    catalog_replay(true).await
}

#[tokio::test]
async fn uncached_catalog_replay_respects_visibility_and_retractions() -> anyhow::Result<()> {
    if !crate::own_process(
        "advice_fit::uncached_catalog_replay_respects_visibility_and_retractions",
    ) {
        return Ok(());
    }
    catalog_replay(false).await
}

async fn catalog_replay(cached: bool) -> anyhow::Result<()> {
    use memstore::{
        AclTarget, Episode, Principal,
        advice::{self, Serving, Skills, Space},
    };
    let seen = Arc::new(Mutex::new(Vec::new()));
    let url = model(seen.clone()).await;
    // SAFETY: the replay runs in its own process.
    unsafe {
        for (key, value) in [
            (
                "AMPUP_MEMORY_ADVICE_CATALOG_CACHE",
                if cached { "on" } else { "off" },
            ),
            ("AMPUP_MEMORY_DECIDE", "off"),
            ("AMPUP_MEMORY_MODEL_CACHE", "off"),
            ("AMPUP_MEMORY_ADVICE_ROUTE", "openrouter"),
            ("AMPUP_MEMORY_ADVICE_ROUTE_URL", &url),
            ("AMPUP_MEMORY_ADVICE_ROUTE_KEY", "stand-in"),
            ("AMPUP_MEMORY_EMBED", "off"),
        ] {
            std::env::set_var(key, value);
        }
    }
    let router = memstore::extract::Extractor::route_from_env()?.unwrap();
    let dir = tempfile::tempdir()?;
    let store = Store::new(platform::local_dir(dir.path()).await?);
    let scope = Scope::org("catalog")?;
    store.ensure_scope(&scope).await?;
    let team = Space::team();
    let personal = Space::mine("alice@example.com");
    let alice = Principal::new("alice@example.com", &[]);
    let bob = Principal::new("bob@example.com", &[]);
    let only_alice = &["user:alice@example.com"];
    let make = |key: &str, body: &str, acl: &[&str]| {
        Episode::sourced("advice:learn", body.as_bytes(), acl).version_of(key)
    };
    let map = |when: &str| {
        json!({"categories":{"work":{"description":"tasks","situations":{
        "do-it":{"when":when,"skills":[]},"deploy":{"when":"deploy billing","skills":[]}}}},
        "assign":{},"notes":{"work/do-it":"h"},"acl":["*"],"linked":"",
        "written":{"work/do-it":{"runs":4,"wrong":0,"context":"","format":"kinds-4-general"}}})
        .to_string()
    };
    let note = |tag: &str| {
        format!(
            "# Advice: rank\n\n## When\nrank accounts\n\n## Steps\n1. [how-to] {tag} verify the reporting period\n"
        )
    };
    let all = &["*"];
    let private = make(
        "skills/index~private",
        "- `forecast`: confidential forecast\n",
        only_alice,
    );
    let old = make("advice/map", &map("rank accounts"), all);
    let docs = [
        old.clone(),
        make("advice/work/do-it", &note("TEAM"), all),
        make(&personal.map(), &map("rank my accounts"), only_alice),
        make(&personal.note("work/do-it"), &note("MINE"), only_alice),
        make("skills/index", "- `audit`: audit exports\n", all),
        private.clone(),
        make(
            "skills/index~shared",
            "- `audit`: duplicate\n- `check`: check schema\n",
            all,
        ),
    ];
    store.commit(&scope, "seed", &docs, &[]).await?;
    let serving = Serving {
        skills: Skills::Together,
        ..Serving::default()
    };
    let run = async |label: &str,
                     who: &Principal,
                     space: &Space,
                     question: &str,
                     expected: &[&[&str]],
                     answer: Option<&str>|
           -> anyhow::Result<()> {
        let session = store.pin(&scope, "main").await?;
        seen.lock().unwrap().clear();
        let start = Instant::now();
        let (got, phases) = memstore::phases::timed(advice::get_in(
            &session, &store, who, &router, question, serving, None, space,
        ))
        .await;
        let got = got?;
        let elapsed = start.elapsed();
        let hits = phases.marks.matches("advice catalog hit").count();
        let misses = phases.marks.matches("advice catalog miss").count();
        if cached {
            match label {
                "cold" => assert_eq!((hits, misses), (0, 4)),
                "repeat" => assert_eq!((hits, misses), (4, 0)),
                "other reader" => assert_eq!((hits, misses), (3, 0)),
                "private denied" => assert_eq!((hits, misses), (0, 0)),
                _ => {}
            }
        } else {
            assert_eq!((hits, misses), (0, 0));
        }
        let prompts = seen.lock().unwrap();
        let lines: Vec<Vec<_>> = prompts
            .iter()
            .filter(|s| s.contains("Which one line is the kind of task"))
            .map(|p| p.lines().filter_map(|s| s.strip_prefix("- ")).collect())
            .collect();
        assert_eq!(lines, expected, "{label}: candidates by routing stage");
        let expected_key = answer.map(|tag| {
            if tag == "MINE" {
                "mine:work/do-it"
            } else {
                "work/do-it"
            }
        });
        assert_eq!(
            got.as_ref().map(|a| a.key.as_str()),
            expected_key,
            "{label}"
        );
        if let Some(tag) = answer {
            let served = got.unwrap();
            let intro = if tag == "MINE" {
                "Below is your own advice for this kind of task, learned from your past sessions; only you see it. Follow it unless the data contradicts it."
            } else {
                "Below are the lessons learned from this organization's past runs of this kind of task. Follow them unless the data contradicts them."
            };
            assert!(served.note && served.skills.len() == 1, "{label}");
            assert_eq!(served.text, format!("{intro}\n\n{}", note(tag)), "{label}");
        }
        eprintln!(
            "catalog cached={cached} {label}: {} us hits={hits} misses={misses}",
            elapsed.as_micros()
        );
        Ok(())
    };
    let deploy = "`work/deploy`: work: deploy: deploy billing";
    let rank = "`work/do-it`: work: do-it: rank accounts";
    let audit = "`skill:audit`: audit: audit exports";
    let forecast = "`skill:forecast`: forecast: confidential forecast";
    let check = "`skill:check`: check: check schema";
    let ask = "rank accounts by churn";
    let public: &[&[&str]] = &[&[deploy, rank, audit, check]];
    let full: &[&[&str]] = &[&[deploy, rank, audit, forecast, check]];
    run("cold", &alice, &team, ask, full, Some("TEAM")).await?;
    run("repeat", &alice, &team, ask, full, Some("TEAM")).await?;
    run("other reader", &bob, &team, ask, public, Some("TEAM")).await?;
    // A known task without a note gets a second routing pass over just the skills.
    run(
        "known without note",
        &alice,
        &team,
        "deploy billing",
        &[full[0], &[audit, forecast, check]],
        None,
    )
    .await?;
    run(
        "wrong task",
        &alice,
        &team,
        "WRONG reporting request",
        full,
        None,
    )
    .await?;
    run(
        "personal",
        &alice,
        &personal,
        ask,
        &[&[deploy, "`work/do-it`: work: do-it: rank my accounts"]],
        Some("MINE"),
    )
    .await?;
    run("private denied", &bob, &personal, ask, &[], None).await?;
    store
        .change_acl(
            &scope,
            "admin",
            &AclTarget::Episode(private.episode_id),
            &["user:bob@example.com".into()],
        )
        .await?;
    run("revoked", &alice, &team, ask, public, Some("TEAM")).await?;
    run("granted", &bob, &team, ask, full, Some("TEAM")).await?;
    let new = make("advice/map", &map("rank paid accounts"), only_alice);
    store
        .commit(&scope, "edit", std::slice::from_ref(&new), &[])
        .await?;
    run(
        "new version",
        &alice,
        &team,
        ask,
        &[&[
            deploy,
            "`work/do-it`: work: do-it: rank paid accounts",
            audit,
            check,
        ]],
        Some("TEAM"),
    )
    .await?;
    run("old visible version", &bob, &team, ask, full, Some("TEAM")).await?;
    store
        .retract_episodes(&scope, "admin", &AclTarget::Episode(new.episode_id))
        .await?;
    run(
        "retracted version",
        &alice,
        &team,
        ask,
        public,
        Some("TEAM"),
    )
    .await?;
    let mut held: Value = serde_json::from_str(&map("rank accounts"))?;
    held["held"] = json!(["work/do-it"]);
    let hold = make("advice/map", &held.to_string(), all);
    store
        .commit(&scope, "hold", std::slice::from_ref(&hold), &[])
        .await?;
    run(
        "held",
        &alice,
        &team,
        ask,
        &[public[0], &[audit, check]],
        None,
    )
    .await?;
    store
        .retract_episodes(&scope, "admin", &AclTarget::Episode(hold.episode_id))
        .await?;
    let changed = make("skills/index", "- `audit`: audit backups\n", all);
    store
        .commit(&scope, "edit", std::slice::from_ref(&changed), &[])
        .await?;
    run(
        "skill edit",
        &alice,
        &team,
        ask,
        &[&[deploy, rank, "`skill:audit`: audit: audit backups", check]],
        Some("TEAM"),
    )
    .await?;
    store
        .retract_episodes(&scope, "admin", &AclTarget::Episode(changed.episode_id))
        .await?;
    run("skill restored", &alice, &team, ask, public, Some("TEAM")).await?;
    store
        .retract_episodes(&scope, "admin", &AclTarget::Episode(old.episode_id))
        .await?;
    run("no map", &alice, &team, ask, &[&[audit, check]], None).await?;

    // Simulate an external purge after the local reader warmed the shared index.
    // The snapshot still lists this version, but its backing object has disappeared.
    fn remove_body(dir: &std::path::Path, id: &str) -> std::io::Result<bool> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                if remove_body(&entry.path(), id)? {
                    return Ok(true);
                }
            } else if dir.ends_with("bodies") && entry.file_name() == id {
                std::fs::remove_file(entry.path())?;
                return Ok(true);
            }
        }
        Ok(false)
    }
    let shared = docs.last().unwrap();
    assert!(remove_body(dir.path(), &shared.episode_id)?);
    run("purged body", &alice, &team, ask, &[&[audit]], None).await?;
    Ok(())
}
