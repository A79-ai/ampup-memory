//! A team lead pilots AmpUp Memory with their team from a csv and no IdP: `memstore team check` shows
//! what each person will hold, `memstore team keys` gives each a key to paste into their client, the
//! server reads the csv, a manager sees their reports' chain and a sibling team sees nothing of it, a
//! stranger's key is refused, a reorg is one `memstore team load`, and a rotated key retires the old one.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use memstore::auth::TokenAuth;
use memstore::server::{Options, serve_with};
use memstore::{Episode, Fact, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const OPS_KEY: &str = "msk_ops_admin_key_for_the_pilot";

const TEAM: &str = "\
email,name,manager,role,team
Lead@Acme.com,Lee Lead,,Lead,Sales
amy@acme.com,Amy Ae,lead@acme.com,AE,Sales
bob@acme.com,\"Bob, Jr\",LEAD@acme.com,AE,Sales
eve@acme.com,Eve Eng,,Eng,Eng
";

/// Bob moves to Eng under Eve.
const REORG: &str = "\
email,name,manager,role,team
lead@acme.com,Lee Lead,,Lead,Sales
amy@acme.com,Amy Ae,lead@acme.com,AE,Sales
bob@acme.com,Bob,eve@acme.com,Eng,Eng
eve@acme.com,Eve Eng,,Eng,Eng
";

fn memstore(args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_memstore"))
        .args(args)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// `email key` lines from `memstore team keys`.
fn issued(stdout: &str) -> Vec<(String, String)> {
    stdout
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(e, k)| (e.to_string(), k.to_string()))
        .collect()
}

fn key_of<'a>(keys: &'a [(String, String)], email: &str) -> &'a str {
    &keys.iter().find(|(e, _)| e == email).unwrap().1
}

struct Server {
    port: u16,
    http: reqwest::Client,
}

/// Serve `catalog` with the keys file (plus the ops admin key) and the team csv, as the pilot would.
async fn start(
    catalog: std::sync::Arc<dyn iceberg::Catalog>,
    keys_file: &Path,
    team_csv: &Path,
) -> Server {
    let mut rows: Vec<Value> =
        serde_json::from_str(&std::fs::read_to_string(keys_file).unwrap()).unwrap();
    rows.push(json!({"id": "ops", "sha256": memstore::auth::hex(&sha2::Sha256::digest(OPS_KEY.as_bytes())),
                     "user": "svc:ops", "groups": [], "admin": true}));
    let auth = TokenAuth::new(Some(&Value::Array(rows).to_string()), None).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            catalog: Some(catalog),
            token_auth: Some(auth),
            team_csv: Some(team_csv.to_path_buf()),
            ..Default::default()
        },
    ));
    let http = reqwest::Client::new();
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
    Server { port, http }
}

impl Server {
    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// The caller's view of `ids`: None when refused, else which they may read.
    async fn readable(&self, token: &str, ids: &[&str]) -> Option<Vec<bool>> {
        let rows: Vec<Value> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| json!([i, id]))
            .collect();
        let res = self
            .http
            .post(format!("{}/episode", self.url()))
            .bearer_auth(token)
            .body(json!({"data": rows}).to_string())
            .send()
            .await
            .unwrap();
        if res.status() == 401 {
            return None;
        }
        assert_eq!(res.status(), 200);
        let body: Value = res.json().await.unwrap();
        Some(
            body["data"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| !r[1].is_null())
                .collect(),
        )
    }

    /// Waits for the server's view (snapshot and closure) to show `want` for the caller.
    async fn eventually(&self, token: &str, ids: &[&str], want: &[bool]) {
        let t = Instant::now();
        loop {
            let got = self.readable(token, ids).await;
            if got.as_deref() == Some(want) {
                return;
            }
            assert!(
                t.elapsed() < Duration::from_secs(15),
                "{ids:?}: got {got:?}, want {want:?}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

async fn write(store: &Store, text: &str, acl: &str) -> String {
    let ep = Episode::new("note:notes", text.as_bytes(), &[acl]);
    let fact = Fact::new("acme", "note", text).from_episodes(&[&ep]);
    store
        .commit(&Scope::Org, "writer", std::slice::from_ref(&ep), &[fact])
        .await
        .unwrap();
    ep.episode_id.to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_team_lead_pilots_with_a_csv_and_no_idp() {
    let dir = tempfile::tempdir().unwrap();
    let csv: PathBuf = dir.path().join("team.csv");
    let keys: PathBuf = dir.path().join("keys.json");
    std::fs::write(&csv, TEAM).unwrap();

    // What each person will hold, before anything runs. Emails fold; "Bob, Jr" survives the comma.
    let (ok, out, _) = memstore(&["team", "check", csv.to_str().unwrap()]);
    assert!(ok, "{out}");
    assert!(out.contains("lead@acme.com (Lee Lead; manager -): chain.amy@acme.com chain.bob@acme.com chain.lead@acme.com role.lead team.sales"), "{out}");
    assert!(
        out.contains(
            "bob@acme.com (Bob, Jr; manager lead@acme.com): chain.bob@acme.com role.ae team.sales"
        ),
        "{out}"
    );
    assert!(out.contains("4 people, ok"), "{out}");

    // A csv whose manager isn't a listed person is refused with a reason.
    let bad = dir.path().join("bad.csv");
    std::fs::write(&bad, "email,manager\namy@acme.com,ghost@acme.com\n").unwrap();
    let (ok, _, err) = memstore(&["team", "check", bad.to_str().unwrap()]);
    assert!(
        !ok && err.contains("ghost@acme.com is not in the csv"),
        "{err}"
    );

    // One key per person, shown once; running it again issues none.
    let (ok, out, _) = memstore(&[
        "team",
        "keys",
        csv.to_str().unwrap(),
        keys.to_str().unwrap(),
    ]);
    assert!(ok, "{out}");
    let people = issued(&out);
    assert_eq!(people.len(), 4, "{out}");
    assert!(people.iter().all(|(_, k)| k.starts_with("msk_")));
    let (ok, out, _) = memstore(&[
        "team",
        "keys",
        csv.to_str().unwrap(),
        keys.to_str().unwrap(),
    ]);
    assert!(ok && issued(&out).is_empty(), "{out}");
    let (lead, amy, bob, eve) = (
        key_of(&people, "lead@acme.com"),
        key_of(&people, "amy@acme.com"),
        key_of(&people, "bob@acme.com"),
        key_of(&people, "eve@acme.com"),
    );

    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let server = start(catalog.clone(), &keys, &csv).await;

    let plan = write(&store, "sales plan", "group:team.sales").await;
    let amy_1on1 = write(&store, "amy 1:1", "group:chain.amy@acme.com").await;
    let bob_1on1 = write(&store, "bob 1:1", "group:chain.bob@acme.com").await;
    let playbook = write(&store, "ae playbook", "group:role.ae").await;
    let eng = write(&store, "eng notes", "group:team.eng").await;
    let all = [
        plan.as_str(),
        amy_1on1.as_str(),
        bob_1on1.as_str(),
        playbook.as_str(),
        eng.as_str(),
    ];

    // The lead sees the team and both reports' chains, not the AE playbook nor Eng.
    server
        .eventually(lead, &all, &[true, true, true, false, false])
        .await;
    // Amy sees the team, her own chain and her role; not Bob's 1:1.
    server
        .eventually(amy, &all, &[true, true, false, true, false])
        .await;
    server
        .eventually(bob, &all, &[true, false, true, true, false])
        .await;
    // Eve, a sibling team, sees only Eng.
    server
        .eventually(eve, &all, &[false, false, false, false, true])
        .await;
    // A stranger with a made-up key is refused.
    assert_eq!(
        server.readable("msk_not_a_key_anyone_issued", &all).await,
        None
    );

    // A reorg: Bob moves to Eng under Eve, loaded into the running server. Only an admin may.
    let reorg = dir.path().join("reorg.csv");
    std::fs::write(&reorg, REORG).unwrap();
    let (ok, _, err) = memstore(&[
        "team",
        "load",
        reorg.to_str().unwrap(),
        &server.url(),
        "--key",
        amy,
    ]);
    assert!(!ok && err.contains("401"), "{err}");
    let (ok, out, _) = memstore(&[
        "team",
        "load",
        reorg.to_str().unwrap(),
        &server.url(),
        "--key",
        OPS_KEY,
    ]);
    assert!(ok && out.contains("\"people\":4"), "{out}");
    server
        .eventually(bob, &all, &[false, false, true, false, true])
        .await;
    server
        .eventually(eve, &all, &[false, false, true, false, true])
        .await;
    server
        .eventually(lead, &all, &[true, true, false, false, false])
        .await;

    // A broken csv changes nothing.
    let res = server
        .http
        .post(format!("{}/team", server.url()))
        .bearer_auth(OPS_KEY)
        .body("email,manager\namy@acme.com,amy@acme.com\n")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 400);
    assert!(res.text().await.unwrap().contains("own manager"));
    assert_eq!(
        server.readable(bob, &all).await,
        Some(vec![false, false, true, false, true])
    );

    // Bob's key leaked: rotate his alone. The new keys file retires the old key at the next start.
    let (ok, out, _) = memstore(&[
        "team",
        "keys",
        csv.to_str().unwrap(),
        keys.to_str().unwrap(),
        "--only",
        "bob@acme.com",
    ]);
    assert!(ok, "{out}");
    let rotated = issued(&out);
    assert_eq!(rotated.len(), 1);
    let bob2 = key_of(&rotated, "bob@acme.com");
    assert_ne!(bob2, bob);
    let server2 = start(catalog, &keys, &reorg).await;
    assert_eq!(server2.readable(bob, &all).await, None);
    server2
        .eventually(bob2, &all, &[false, false, true, false, true])
        .await;
    server2
        .eventually(amy, &all, &[true, true, false, true, false])
        .await;
}
