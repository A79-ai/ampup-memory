//! A fresh install: `memstore serve` on a catalog nothing has written to yet, its bots' keys in a keys
//! file. No directory exists until an org is set up, and none existing means no org keys, no retired
//! keys and no org providers: the file's keys serve from the first request.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// `memstore` with only `env` set (and `MEMSTORE_CONFIG_DIR`): nothing from the caller's environment.
fn memstore(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_memstore"));
    cmd.args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("MEMSTORE_CONFIG_DIR", dir.join("home"))
        // The server's index updates write under the test's directory, not the working directory.
        .env("MEMSTORE_INDEX_URI", dir.join("index"));
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd
}

fn new_key(dir: &Path, keys: &str, user: &str, admin: bool) -> String {
    let mut args = vec!["keys", "new", keys, "--user", user];
    if admin {
        args.push("--admin");
    }
    let out = memstore(dir, &args, &[]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

struct Serve {
    child: Child,
    port: u16,
    http: reqwest::Client,
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Serve {
    fn spawn(dir: &Path, env: &[(&str, &str)]) -> Serve {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let child = memstore(dir, &["serve", "org", &port.to_string()], env)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Serve {
            child,
            port,
            http: reqwest::Client::new(),
        }
    }

    /// `/episode` for an id no one wrote, as `token`: 200 (and nothing to read) for a caller let in.
    async fn episode(&self, token: &str) -> u16 {
        let t = Instant::now();
        loop {
            let sent = self
                .http
                .post(format!("http://127.0.0.1:{}/episode", self.port))
                .header("authorization", format!("Bearer {token}"))
                .body(json!({"data": [[0, "no-such-episode"]]}).to_string())
                .send()
                .await;
            match sent {
                Ok(res) => {
                    let status = res.status().as_u16();
                    let body: Value = res.json().await.unwrap_or(Value::Null);
                    if status == 200 {
                        assert!(body["data"][0][1].is_null(), "{body}");
                    }
                    return status;
                }
                // Not listening yet.
                Err(_) if t.elapsed() < Duration::from_secs(30) => {
                    tokio::time::sleep(Duration::from_millis(100)).await
                }
                Err(e) => panic!("serve never came up: {e}"),
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_install_serves_its_keys_files_bots_before_any_org_exists() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("home")).unwrap();
    let warehouse = dir.path().join("warehouse");
    std::fs::create_dir(&warehouse).unwrap();
    let warehouse = format!("file://{}", warehouse.display());
    let keys = dir.path().join("keys.json");
    let keys_s = keys.to_str().unwrap();
    let ops = new_key(dir.path(), keys_s, "svc:ops", true);
    let bot = new_key(dir.path(), keys_s, "svc:bot", false);
    let disabled = dir.path().join("disabled.json");
    std::fs::write(&disabled, "[]").unwrap();
    let disabled_s = disabled.to_str().unwrap();

    for identity in ["token", "google,token"] {
        let env = [
            ("MEMSTORE_PLATFORM", "local"),
            ("MEMSTORE_WAREHOUSE", warehouse.as_str()),
            ("MEMSTORE_CALLER_IDENTITY", identity),
            ("MEMSTORE_API_KEYS", keys_s),
            ("MEMSTORE_DISABLED_FILE", disabled_s),
        ];
        let serve = Serve::spawn(dir.path(), &env);
        // The bot's (non-admin) file key reads, as the admin key does.
        assert_eq!(serve.episode(&bot).await, 200, "{identity}: bot refused");
        assert_eq!(serve.episode(&ops).await, 200, "{identity}: admin refused");
        // A key the file doesn't hold is still refused, and so is one with a known id but wrong secret.
        let unknown = format!("{}x", &bot[..bot.len() - 1]);
        assert_eq!(serve.episode(&unknown).await, 401, "{identity}: forged key");
        assert_eq!(
            serve.episode("msk_nobody_000000").await,
            401,
            "{identity}: unknown key"
        );
        drop(serve);

        // `identity check` says there is no directory yet; it doesn't fail on it.
        let out = memstore(dir.path(), &["identity", "check"], &env)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        // (Off Cloud Run, `google` fails its own check: not the directory's.)
        assert!(
            !stdout.lines().any(|l| l.starts_with("FAIL directory")),
            "{identity}:\n{stdout}"
        );
        assert!(
            stdout.contains("warn directory: none yet"),
            "{identity}:\n{stdout}"
        );
    }
}
