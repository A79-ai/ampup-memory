//! Routing a question to one line of advice (`memstore::advice_route`), two ways.
//!
//! **The router's reply.** Routing models often name a line other than by its key. The forms below are the ones
//! Claude Haiku 5.5 wrote in a replay that routed webapp PRs to a library of 90 compiled skills (65 calls with
//! one question phrasing, 33 served nothing), with the skills' names made up: the readable name with spaces and
//! the audience hash, the slug without `skill:`, with or without its hash, and the key followed by a
//! paragraph that quotes a file in backticks. Each names its line; a name two lines answer to, and `none`, name
//! none.
//!
//! **The shortlist.** A real `memstore serve --local` over a skill index of 500 skills, with a fake model as
//! the router (it names a skill only when the skill's line is in the prompt it was sent). Above
//! `MEMSTORE_ADVICE_ROUTE_SHORTLIST` (60) lines, the router is shown the 60 that rank best for the question, and
//! the skill that fits makes them: one the question shares words with, and, with the local embedder, one it shares
//! only meaning with. With no embedder (it answers 401), keywords alone rank: the first is still shown, the second
//! isn't. At the threshold the prompt holds every line in order, as before, and the answer says nothing of a
//! shortlist.

use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use memstore::advice_route::named_line;
use memstore::{Episode, Scope};
use serde_json::{Value, json};

use crate::claude_code_plugin::{Server, free_port};
use crate::fake_model::{Model, fake_model};

fn line(key: &str, names: &[&str]) -> (String, Vec<String>) {
    (
        key.to_string(),
        names.iter().map(|n| n.to_string()).collect(),
    )
}

/// A library as `crate::advice::get` shows it to the router: compiled skills (named by their slug in words) and a
/// situation learned from runs (by `category: situation` and `situation`).
fn library() -> Vec<(String, Vec<String>)> {
    vec![
        line(
            "skill:escape-null-bytes-before-database-writes~a1b2c3d4",
            &["escape null bytes before database writes~a1b2c3d4"],
        ),
        line(
            "skill:verify-player-crossfade-on-staging~a1b2c3d4",
            &["verify player crossfade on staging~a1b2c3d4"],
        ),
        line(
            "skill:verify-migration-reaches-head~a1b2c3d4",
            &["verify migration reaches head~a1b2c3d4"],
        ),
        line(
            "skill:memoize-model-calls-in-workflow-steps~a1b2c3d4",
            &["memoize model calls in workflow steps~a1b2c3d4"],
        ),
        line(
            "skill:verify-media-token-proxy-on-staging~a1b2c3d4",
            &["verify media token proxy on staging~a1b2c3d4"],
        ),
        // One skill, compiled for two audiences.
        line(
            "skill:rotate-api-keys~a1b2c3d4",
            &["rotate api keys~a1b2c3d4"],
        ),
        line(
            "skill:rotate-api-keys~e5f6a7b8",
            &["rotate api keys~e5f6a7b8"],
        ),
        line(
            "billing/refund-a-charge",
            &["Billing: Refund a charge", "Refund a charge"],
        ),
    ]
}

#[test]
fn every_form_of_a_name_the_router_wrote_finds_its_line() {
    let lines = library();
    let at = |key: &str| lines.iter().position(|(k, _)| k == key);
    let cases: &[(&str, Option<&str>)] = &[
        // The key, as asked.
        (
            "`skill:escape-null-bytes-before-database-writes~a1b2c3d4`",
            Some("skill:escape-null-bytes-before-database-writes~a1b2c3d4"),
        ),
        (
            "skill:verify-player-crossfade-on-staging~a1b2c3d4",
            Some("skill:verify-player-crossfade-on-staging~a1b2c3d4"),
        ),
        // The slug with its hash, no `skill:` (86 of 385 replies).
        (
            "`memoize-model-calls-in-workflow-steps~a1b2c3d4`",
            Some("skill:memoize-model-calls-in-workflow-steps~a1b2c3d4"),
        ),
        // The readable name with the hash, in backticks (15) and bare (1): #229 found neither.
        (
            "`escape null bytes before database writes~a1b2c3d4`",
            Some("skill:escape-null-bytes-before-database-writes~a1b2c3d4"),
        ),
        (
            "escape null bytes before database writes~a1b2c3d4",
            Some("skill:escape-null-bytes-before-database-writes~a1b2c3d4"),
        ),
        // The slug without its hash.
        (
            "`verify-player-crossfade-on-staging`",
            Some("skill:verify-player-crossfade-on-staging~a1b2c3d4"),
        ),
        // The name in words, capitalised, no hash.
        (
            "Escape Null Bytes Before Database Writes",
            Some("skill:escape-null-bytes-before-database-writes~a1b2c3d4"),
        ),
        // The key, then a paragraph quoting the question's files in backticks: the last span was taken as the name.
        (
            "`verify-media-token-proxy-on-staging~a1b2c3d4`\n\nThis is the closest match, though a weak one. The PR \
             touches `media_signing_test.py`, which concerns signed media, and the token proxy line covers that \
             area. No line covers reverting a PR.",
            Some("skill:verify-media-token-proxy-on-staging~a1b2c3d4"),
        ),
        (
            "`skill:verify-migration-reaches-head~a1b2c3d4`\n\nThis is the closest match because the PR adds a \
             new migration (`0f3a9c_add_view_table.py`) and edits `migrations/env.py`.",
            Some("skill:verify-migration-reaches-head~a1b2c3d4"),
        ),
        // Prose, then the key (#229's case).
        (
            "The customer wants one charge back, which is this line:\n\n`billing/refund-a-charge`",
            Some("billing/refund-a-charge"),
        ),
        // A situation by its last part, and by its words.
        ("`refund-a-charge`", Some("billing/refund-a-charge")),
        ("Refund a charge.", Some("billing/refund-a-charge")),
        ("Billing: Refund a charge", Some("billing/refund-a-charge")),
        // Quoted, fenced, or the index line copied whole.
        (
            "\"skill:memoize-model-calls-in-workflow-steps~a1b2c3d4\"",
            Some("skill:memoize-model-calls-in-workflow-steps~a1b2c3d4"),
        ),
        (
            "```\nskill:memoize-model-calls-in-workflow-steps~a1b2c3d4\n```",
            Some("skill:memoize-model-calls-in-workflow-steps~a1b2c3d4"),
        ),
        (
            "- `skill:memoize-model-calls-in-workflow-steps~a1b2c3d4`: memoize model calls in workflow \
             steps~a1b2c3d4: a step calls a model and the workflow retries",
            Some("skill:memoize-model-calls-in-workflow-steps~a1b2c3d4"),
        ),
        // One audience's skill by its hash; both audiences' by the slug alone name neither.
        (
            "`rotate api keys~e5f6a7b8`",
            Some("skill:rotate-api-keys~e5f6a7b8"),
        ),
        ("`rotate-api-keys`", None),
        ("rotate api keys", None),
        // None, and names of nothing.
        ("none", None),
        ("`none`", None),
        ("None", None),
        ("`refund-an-order`", None),
        ("`migrations/env.py`", None),
        ("", None),
    ];
    for (reply, want) in cases {
        let got = named_line(&lines, reply).map(|i| lines[i].0.as_str());
        assert_eq!(got, want.and_then(|w| at(w).map(|_| w)), "{reply:?}");
    }
}

/// The question that shares words with its skill, and the skill.
const WORDS_Q: &str = "Changing the MailerSend webhook receiver: MailerSend rotated our webhook signing secret and \
                       signature verification now fails.";
const WORDS_SLUG: &str = "rotate-webhook-signing-secret~a1b2c3d4";
const WORDS_WHEN: &str =
    "A webhook provider rotated its signing secret and incoming signature verification fails.";
/// The question that shares only meaning with its skill: no word of one, stemmed, is a word of the other.
const MEANING_Q: &str = "Customers can't log on since we swapped identity providers last week.";
const MEANING_SLUG: &str = "repair-sso-after-vendor-migration~a1b2c3d4";
const MEANING_WHEN: &str =
    "Users fail to authenticate after moving to a different single sign-on vendor.";

/// 500 skills as the routing index lists them: 498 made up from a few words, and the two above, late in
/// the list (so a library shown in its own order up to 60 lines never holds them).
fn skills() -> Vec<(String, String)> {
    let verbs = [
        "cache",
        "paginate",
        "retry",
        "throttle",
        "archive",
        "backfill",
        "batch",
        "compress",
        "dedupe",
        "export",
        "import",
        "index",
        "rename",
        "resize",
        "schedule",
        "translate",
        "monitor",
        "normalize",
        "partition",
        "snapshot",
    ];
    let things = [
        "invoice pdfs",
        "dashboard tiles",
        "course thumbnails",
        "deal notes",
        "call transcripts",
        "practice scripts",
        "audit rows",
        "chart exports",
        "calendar events",
        "contact lists",
        "product images",
        "sales forecasts",
        "support tickets",
        "survey answers",
        "team rosters",
        "usage reports",
        "video captions",
        "warehouse tables",
        "quote templates",
        "pricing tiers",
        "lead scores",
        "meeting recaps",
        "onboarding tasks",
        "billing plans",
        "territory maps",
    ];
    let places = [
        "admin console",
        "mobile app",
        "nightly job",
        "public API",
        "reporting service",
        "sales workspace",
        "partner portal",
    ];
    let mut out = vec![];
    for (i, (v, t)) in verbs
        .iter()
        .flat_map(|v| things.iter().map(move |t| (v, t)))
        .take(498)
        .enumerate()
    {
        let slug = format!("{v}-{}~a1b2c3d4", t.replace(' ', "-"));
        let when = format!(
            "You need to {v} the {t} for the {} without breaking what reads them.",
            places[i % places.len()]
        );
        out.push((slug, when));
        if i == 300 {
            out.push((WORDS_SLUG.into(), WORDS_WHEN.into()));
        }
        if i == 450 {
            out.push((MEANING_SLUG.into(), MEANING_WHEN.into()));
        }
    }
    assert_eq!(out.len(), 500);
    out
}

/// The routing index's lines for `skills`, as `crate::advice::get` writes them.
fn index_lines(skills: &[(String, String)]) -> String {
    skills
        .iter()
        .map(|(slug, when)| format!("- `skill:{slug}`: {}: {when}", slug.replace('-', " ")))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A store with a compiled library: the routing index of [`skills`], and the two skills that fit a question.
async fn store(dir: &std::path::Path) {
    let store = crate::local_store(dir).await;
    store.ensure_scope(&Scope::Org).await.unwrap();
    let doc = |key: &str, body: String| {
        Episode::sourced("compile:skills", body.as_bytes(), &["*"]).version_of(key)
    };
    let index = skills()
        .iter()
        .map(|(slug, when)| format!("- `{slug}`: {when} (`aip/{slug}`)\n"))
        .collect::<String>();
    let mut docs = vec![doc(
        "skills/index",
        format!(
            "# Skills compiled from documents\n\nOne line per skill: when to use it, then its AIP graph.\n\n{index}"
        ),
    )];
    for (slug, when, step) in [
        (
            WORDS_SLUG,
            WORDS_WHEN,
            "Accept the old and the new secret until every sender has the new one.",
        ),
        (
            MEANING_SLUG,
            MEANING_WHEN,
            "Map each user's old subject id to the new vendor's before cutting over.",
        ),
    ] {
        docs.push(doc(
            &format!("skills/{slug}"),
            format!(
                "<!-- memstore skill {{\"slug\":\"{slug}\"}} -->\n# {slug}\n\n**When:** {when}\n\n**Steps:**\n1. {step}\n\n\
                 **Sources:** nothing:1\n"
            ),
        ));
    }
    store
        .commit(&Scope::Org, "compile:skills", &docs, &[])
        .await
        .unwrap();
}

/// The fake router: for each question, it names the skill that fits (by a name in words, as Haiku often does) only
/// when the skill's line is in the prompt it was sent.
fn router() -> Arc<Mutex<Model>> {
    Arc::new(Mutex::new(Model {
        both: vec![
            (
                WORDS_Q,
                "`skill:rotate-webhook-signing-secret~a1b2c3d4`",
                "`rotate webhook signing secret~a1b2c3d4`".into(),
            ),
            (
                MEANING_Q,
                "`skill:repair-sso-after-vendor-migration~a1b2c3d4`",
                "`repair-sso-after-vendor-migration`\n\nThe closest: the question is about signing in after a \
                 vendor change (`auth/sso.py`)."
                    .into(),
            ),
        ],
        ..Default::default()
    }))
}

/// A 401 to every request: an embedder whose key is refused.
async fn refusing() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut conn, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = vec![0u8; 1 << 16];
                let _ = conn.read(&mut buf).await;
                let body = r#"{"error": {"message": "Incorrect API key provided"}}"#;
                let _ = conn
                    .write_all(
                        format!(
                            "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                             connection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            });
        }
    });
    port
}

/// `memstore serve --local` on `dir`, routing with the fake model, with `env` set.
async fn serve(dir: &std::path::Path, model_port: u16, env: &[(&str, String)]) -> (Server, u16) {
    let port = free_port();
    let models = format!("{}/.cache/memstore/models", std::env::var("HOME").unwrap());
    let mut c = Command::new(env!("CARGO_BIN_EXE_memstore"));
    c.args(["serve", "--local"])
        .arg(dir)
        .args(["org", &port.to_string()])
        .env("HOME", dir.with_extension("home"))
        .env(
            "MEMSTORE_MODEL_DIR",
            std::env::var("MEMSTORE_MODEL_DIR").unwrap_or(models),
        )
        .env("MEMSTORE_METRICS_PORT", free_port().to_string())
        .env("MEMSTORE_COMPILE_SECS", "3600")
        .env_remove("MEMSTORE_ADVICE_ROUTE_SHORTLIST")
        .env_remove("MEMSTORE_CALLER_IDENTITY")
        .env_remove("MEMSTORE_SERVE_BIND");
    crate::session_lifecycle::model_env(&mut c, model_port);
    for (k, v) in env {
        c.env(k, v);
    }
    let server = Server(
        c.stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let up = Instant::now();
    while reqwest::get(format!("http://127.0.0.1:{port}/"))
        .await
        .is_err()
    {
        assert!(up.elapsed() < Duration::from_secs(60), "never came up");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    (server, port)
}

async fn ask(port: u16, question: &str) -> Value {
    let r = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/advice"))
        .body(json!({"question": question, "format": "notes"}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    r.json().await.unwrap()
}

/// The last routing prompt the model was sent for `question`, and the lines it showed.
fn routed(model: &Mutex<Model>, question: &str) -> (String, usize) {
    let m = model.lock().unwrap();
    let p = m
        .prompts
        .iter()
        .rev()
        .find(|p| p.contains(question) && p.contains("Which one line is"))
        .unwrap_or_else(|| panic!("no routing prompt for {question:?}"))
        .clone();
    let n = p.lines().filter(|l| l.starts_with("- `")).count();
    (p, n)
}

#[tokio::test(flavor = "multi_thread")]
async fn above_the_threshold_the_router_sees_the_lines_that_rank_best_and_the_skill_that_fits_is_among_them()
 {
    let dir = tempfile::tempdir().unwrap();
    store(dir.path()).await;
    let model = router();
    let (_server, port) = serve(dir.path(), fake_model(model.clone()).await, &[]).await;
    for (question, slug) in [(WORDS_Q, WORDS_SLUG), (MEANING_Q, MEANING_SLUG)] {
        // The library's 500 lines are embedded on the first call; one that waits longer than the routing call does
        // (a loaded machine) is ranked by keyword alone, and its vectors are there for the next.
        let up = Instant::now();
        let v = loop {
            let v = ask(port, question).await;
            if v["shortlist"]["by"] == "keyword+embedding" {
                break v;
            }
            assert!(up.elapsed() < Duration::from_secs(120), "{v:#}");
            tokio::time::sleep(Duration::from_secs(1)).await;
        };
        assert_eq!(v["situation"], format!("skill:{slug}"), "{question}: {v:#}");
        assert_eq!(
            v["shortlist"],
            json!({"lines": 500, "shown": 60, "by": "keyword+embedding"}),
            "{v:#}"
        );
        let (_, shown) = routed(&model, question);
        assert_eq!(shown, 60);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn with_no_embedder_the_shortlist_ranks_by_keyword_alone() {
    let dir = tempfile::tempdir().unwrap();
    store(dir.path()).await;
    let model = router();
    let embedder = refusing().await;
    let env = [
        ("MEMSTORE_EMBED", "openai".to_string()),
        (
            "MEMSTORE_EMBED_URL",
            format!("http://127.0.0.1:{embedder}/v1"),
        ),
        ("MEMSTORE_EMBED_KEY", "sk-refused".to_string()),
    ];
    let (_server, port) = serve(dir.path(), fake_model(model.clone()).await, &env).await;
    let v = ask(port, WORDS_Q).await;
    assert_eq!(v["situation"], format!("skill:{WORDS_SLUG}"), "{v:#}");
    assert_eq!(
        v["shortlist"],
        json!({"lines": 500, "shown": 60, "by": "keyword"}),
        "{v:#}"
    );
    // A skill the question shares no word with isn't shown: only meaning would have found it.
    let v = ask(port, MEANING_Q).await;
    assert_eq!(v, json!({"situation": null, "advice": null}));
    let (prompt, shown) = routed(&model, MEANING_Q);
    assert_eq!(shown, 60);
    assert!(!prompt.contains(MEANING_SLUG));
}

#[tokio::test(flavor = "multi_thread")]
async fn at_the_threshold_the_router_sees_every_line_in_order_as_before() {
    let dir = tempfile::tempdir().unwrap();
    store(dir.path()).await;
    let model = router();
    let env = [("MEMSTORE_ADVICE_ROUTE_SHORTLIST", "500".to_string())];
    let (_server, port) = serve(dir.path(), fake_model(model.clone()).await, &env).await;
    let v = ask(port, WORDS_Q).await;
    assert_eq!(v["situation"], format!("skill:{WORDS_SLUG}"), "{v:#}");
    assert!(v.get("shortlist").is_none(), "{v:#}");
    let (prompt, shown) = routed(&model, WORDS_Q);
    assert_eq!(shown, 500);
    assert!(prompt.contains(&format!("\n\n{}\n\n", index_lines(&skills()))));
}
