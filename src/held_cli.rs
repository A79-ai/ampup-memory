//! `ampup-memory held`: what a local server's held keys (apps paired to it from elsewhere) wrote, waiting for its
//! person's approval (`/admin` `held_list`, `held_approve`, `held_reject`, on the server's local port).

use anyhow::{Context, Result};
use serde_json::{Value, json};

/// The local server `--local-server` names (else this machine's: `AMPUP_MEMORY_LOCAL_PORT`, the personal file, 8080).
fn server(local_server: Option<&str>) -> Result<String> {
    let url = match local_server {
        Some(u) => u.trim_end_matches('/').to_string(),
        None => memstore_client::local::url(),
    };
    let parsed = reqwest::Url::parse(&url).with_context(|| format!("--local-server {url}"))?;
    anyhow::ensure!(
        parsed.scheme() == "http"
            && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")),
        "held writes are approved on the local server's own port, as http://127.0.0.1:<port>, not {url}"
    );
    Ok(url)
}

async fn admin(url: &str, body: Value) -> Result<Value> {
    let r = reqwest::Client::builder()
        .no_proxy()
        .build()?
        .post(format!("{url}/admin"))
        .json(&body)
        .send()
        .await
        .with_context(|| format!("POST {url}/admin (is `ampup-memory serve --local` running?)"))?;
    let status = r.status();
    let v: Value = r.json().await.unwrap_or(Value::Null);
    anyhow::ensure!(
        status.is_success(),
        "{url}/admin: {status} {}",
        v["error"].as_str().unwrap_or_default()
    );
    Ok(v)
}

/// `s` on one line, without control or direction-changing characters (an app wrote it: it must not redraw the
/// terminal or hide part of itself), cut at `n` characters with how many more it has.
fn line(s: &str, n: usize) -> String {
    let hidden = |c: char| {
        c.is_whitespace()
            || c.is_control()
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
    };
    let one = s
        .split(hidden)
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let total = one.chars().count();
    match total > n {
        true => format!(
            "{}... ({} more characters; `--json` shows all)",
            one.chars().take(n).collect::<String>(),
            total - n
        ),
        false => one,
    }
}

/// `held list`: what waits, oldest first.
pub async fn list(local_server: Option<&str>, as_json: bool) -> Result<()> {
    let url = server(local_server)?;
    let v = admin(&url, json!({"op": "held_list"})).await?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    let items = v["held"].as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        println!("Nothing is waiting for approval.");
        return Ok(());
    }
    for i in &items {
        let s = |k: &str| i[k].as_str().unwrap_or_default().to_string();
        let what = match s("kind").as_str() {
            "session" => format!("session ({})", s("state")),
            k => k.to_string(),
        };
        println!(
            "{}  {what} from {}, {} (expires {})",
            s("id"),
            s("app"),
            s("at"),
            s("expires_at")
        );
        match s("kind").as_str() {
            "note" => {
                println!("    source: {}", line(&s("source"), 200));
                println!("    {}", line(&s("body"), 300));
            }
            _ => {
                for k in ["context", "transcript", "outcome"] {
                    if !s(k).is_empty() {
                        println!("    {k}: {}", line(&s(k), 300));
                    }
                }
            }
        }
    }
    println!(
        "\n{} waiting. Approve with `ampup-memory held approve ID`, reject with `ampup-memory held reject ID`; \
         unapproved, each is dropped after {} days.",
        items.len(),
        v["expire_after_days"].as_str().unwrap_or("14")
    );
    Ok(())
}

/// `held approve ID` / `held reject ID`.
pub async fn decide(local_server: Option<&str>, id: &str, approve: bool) -> Result<()> {
    let url = server(local_server)?;
    let op = if approve {
        "held_approve"
    } else {
        "held_reject"
    };
    let v = admin(&url, json!({"op": op, "id": id})).await?;
    match approve {
        true => match v["episode_id"].as_str() {
            Some(ep) => println!(
                "Approved {id}: {}'s note is in the memory as episode {ep}.",
                v["app"].as_str().unwrap_or_default()
            ),
            None => println!(
                "Approved {id}: {}'s session is in the memory.",
                v["app"].as_str().unwrap_or_default()
            ),
        },
        false => println!("Rejected {id}: it is gone."),
    }
    Ok(())
}
