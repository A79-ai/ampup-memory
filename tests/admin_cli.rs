//! An admin sets up token auth from the command line and debugs it: `identity check` says what is wrong
//! before anyone is refused, `keys new` mints a key, `whoami` shows who the server takes a key for,
//! `users disable` locks someone out at once, and `acl set` changes who may read a source's episodes.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use memstore::auth::TokenAuth;
use memstore::server::{Options, serve_with};
use memstore::{Episode, Fact, Scope, Store, platform};
use serde_json::{Value, json};

/// Runs the binary with its own config dir (sign-ins live there), without the test's own identity env.
fn memstore(home: &Path, args: &[&str], env: &[(&str, &str)]) -> (bool, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_memstore"));
    cmd.args(args)
        .env_remove("MEMSTORE_CALLER_IDENTITY")
        .env("MEMSTORE_CONFIG_DIR", home);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

struct Server {
    port: u16,
    http: reqwest::Client,
    store: Store,
}

async fn start(dir: &Path, keys_file: &Path) -> Server {
    let catalog = platform::local(&format!("file://{}", dir.display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let rows = std::fs::read_to_string(keys_file).unwrap();
    let auth = TokenAuth::new(Some(&rows), None).unwrap();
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
            disabled_file: Some(dir.join("disabled.json")),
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
    Server { port, http, store }
}

impl Server {
    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// None when refused, else whether the caller may read `id`.
    async fn can_read(&self, token: &str, id: &str) -> Option<bool> {
        let res = self
            .http
            .post(format!("{}/episode", self.url()))
            .bearer_auth(token)
            .body(json!({"data": [[0, id]]}).to_string())
            .send()
            .await
            .unwrap();
        if res.status() == 401 {
            return None;
        }
        let body: Value = res.json().await.unwrap();
        Some(!body["data"][0][1].is_null())
    }

    async fn eventually(&self, token: &str, id: &str, want: Option<bool>) {
        let t = Instant::now();
        loop {
            let got = self.can_read(token, id).await;
            if got == want {
                return;
            }
            assert!(
                t.elapsed() < Duration::from_secs(15),
                "{id}: got {got:?}, want {want:?}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn write(&self, source: &str, text: &str, acl: &str) -> String {
        let ep = Episode::new(source, text.as_bytes(), &[acl]);
        let fact = Fact::new("acme", "note", text).from_episodes(&[&ep]);
        self.store
            .commit(&Scope::Org, "writer", std::slice::from_ref(&ep), &[fact])
            .await
            .unwrap();
        ep.episode_id.to_string()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_admin_sets_up_token_auth_from_the_cli_and_debugs_a_users_access() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let keys = dir.path().join("keys.json");
    let keys_s = keys.to_str().unwrap();
    let token_env = [
        ("MEMSTORE_CALLER_IDENTITY", "token"),
        ("MEMSTORE_API_KEYS", keys_s),
    ];

    // Nothing configured: the check says so; a keys file that isn't there fails it.
    let (ok, out, _) = memstore(&home, &["identity", "check"], &[]);
    assert!(
        ok && out.contains("fixed: MEMSTORE_CALLER_IDENTITY is unset"),
        "{out}"
    );
    let (ok, out, err) = memstore(&home, &["identity", "check"], &token_env);
    assert!(!ok, "{out}");
    assert!(
        out.contains("FAIL token auth") && out.contains("keys.json"),
        "{out}\n{err}"
    );

    // Mint an admin key and a user's key; the check now passes but for the missing disabled file.
    // Keys files are deprecated but for admin keys: `keys new` says where keys go now.
    let (ok, ops, err) = memstore(
        &home,
        &["keys", "new", keys_s, "--user", "svc:ops", "--admin"],
        &[],
    );
    assert!(ok, "{ops}");
    assert!(
        err.contains("deprecated") && err.contains("memstore apikey create|revoke"),
        "{err}"
    );
    let ops = ops.trim();
    let (ok, amy, _) = memstore(
        &home,
        &[
            "keys",
            "new",
            keys_s,
            "--user",
            "Amy@Acme.com",
            "--groups",
            "team.sales",
        ],
        &[],
    );
    assert!(ok, "{amy}");
    let amy = amy.trim();
    let (ok, _, err) = memstore(
        &home,
        &["keys", "new", keys_s, "--user", "Amy@Acme.com"],
        &[],
    );
    assert!(!ok && err.contains("exists"), "{err}");
    let (ok, out, _) = memstore(&home, &["identity", "check"], &token_env);
    assert!(
        !ok && out.contains("ok   MEMSTORE_API_KEYS") && out.contains("2 keys, 1 admin"),
        "{out}"
    );
    assert!(out.contains("FAIL MEMSTORE_DISABLED_FILE"), "{out}");
    // Amy's key is a file key: the check warns that it belongs in the directory (and doesn't fail on it).
    assert!(
        out.contains("warn file keys:")
            && out.contains("1 non-admin keys")
            && out.contains(&format!(
                "memstore apikey import --org <org> --from {keys_s}"
            )),
        "{out}"
    );
    let disabled = dir.path().join("disabled.json");
    let mut full_env = token_env.to_vec();
    full_env.push(("MEMSTORE_DISABLED_FILE", disabled.to_str().unwrap()));
    let (ok, out, _) = memstore(&home, &["identity", "check"], &full_env);
    assert!(ok, "{out}");

    let server = start(dir.path(), &keys).await;
    let url = server.url();

    // Who the server takes each key for: sign in with it, then ask.
    let (ok, out, err) = memstore(
        &home,
        &["auth", "login", "--server", &url, "--api-key", amy],
        &[],
    );
    assert!(ok, "{out}\n{err}");
    let (ok, out, _) = memstore(&home, &["whoami"], &[]);
    assert!(
        ok && out.contains("\"user\": \"amy@acme.com\"")
            && out.contains("\"admin\": false")
            && out.contains("team.sales"),
        "{out}"
    );
    let (ok, _, _) = memstore(
        &home,
        &["auth", "login", "--server", &url, "--api-key", ops],
        &[],
    );
    assert!(ok);
    let (ok, out, _) = memstore(&home, &["whoami"], &[]);
    assert!(ok && out.contains("\"admin\": true"), "{out}");
    // A made-up key signs in nowhere.
    let (ok, _, err) = memstore(
        &home,
        &["auth", "login", "--server", &url, "--api-key", "msk_nobody"],
        &[],
    );
    assert!(!ok, "{err}");

    // Amy reads her team's call.
    let call = server
        .write("gong:call-1", "pricing call", "group:team.sales")
        .await;
    server.eventually(amy, &call, Some(true)).await;

    // Disabling her locks her out at once; only an admin may; enabling lets her back.
    let (ok, _, err) = memstore(
        &home,
        &["users", "disable", &url, "amy@acme.com", "--key", amy],
        &[],
    );
    assert!(!ok && err.contains("401"), "{err}");
    let (ok, out, _) = memstore(
        &home,
        &["users", "disable", &url, "amy@acme.com", "--key", ops],
        &[],
    );
    assert!(ok && out.contains("disabled"), "{out}");
    assert_eq!(server.can_read(amy, &call).await, None);
    let (ok, _, _) = memstore(
        &home,
        &["users", "enable", &url, "amy@acme.com", "--key", ops],
        &[],
    );
    assert!(ok);
    assert_eq!(server.can_read(amy, &call).await, Some(true));

    // The call is reassigned to another team: Amy loses it on her next read.
    let (ok, out, _) = memstore(
        &home,
        &[
            "acl",
            "set",
            &url,
            "group:team.cs",
            "--source-prefix",
            "gong:",
            "--key",
            ops,
        ],
        &[],
    );
    assert!(ok && out.contains("\"changed\":1"), "{out}");
    server.eventually(amy, &call, Some(false)).await;
    let (ok, _, err) = memstore(
        &home,
        &["acl", "set", &url, "group:team.cs", "--key", ops],
        &[],
    );
    assert!(!ok && err.contains("say which episodes"), "{err}");

    // Revoking her key: the next server start refuses it.
    let (ok, _, err) = memstore(&home, &["keys", "revoke", keys_s, "amy@acme.com"], &[]);
    assert!(ok && err.contains("memstore apikey create|revoke"), "{err}");
    let server2 = start(dir.path(), &keys).await;
    assert_eq!(server2.can_read(amy, &call).await, None);
    assert_eq!(server2.can_read(ops, &call).await, Some(false));
}
