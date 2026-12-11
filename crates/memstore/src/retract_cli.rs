//! `ampup-memory retract-facts <scope> --fact <id>` against a running local server: `/admin` `retract_facts` on its
//! own port, so the server keeps serving and its readers stop seeing the fact at once. `--local DIR` still retracts
//! with the server stopped.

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
        "facts are retracted on a local server's own port, as http://127.0.0.1:<port>, not {url}"
    );
    Ok(url)
}

/// Retract `fact` in `scope` (the org the local server serves) through the server at `local_server`.
pub async fn run(
    local_server: Option<&str>,
    scope: &str,
    fact: Option<&str>,
    extractor: Option<&str>,
) -> Result<()> {
    anyhow::ensure!(
        extractor.is_none(),
        "a running server retracts facts by id (--fact): to withdraw an extractor, stop the server and run \
         `ampup-memory retract-facts {scope} --extractor ... --local <DIR>`"
    );
    let fact = fact.context("which fact? (--fact <id>)")?;
    let org = match crate::Scope::parse(scope)? {
        s @ (crate::Scope::Org | crate::Scope::NamedOrg(_)) => {
            s.org_name().unwrap_or_default().to_string()
        }
        s => anyhow::bail!("a local server serves an org's memory, not {s}"),
    };
    let url = server(local_server)?;
    let r = reqwest::Client::builder()
        .no_proxy()
        .build()?
        .post(format!("{url}/admin"))
        .json(&json!({"op": "retract_facts", "org": org, "fact_ids": [fact]}))
        .send()
        .await
        .with_context(|| {
            format!(
                "POST {url}/admin (is `ampup-memory serve --local` running? With it stopped, add --local <DIR>)"
            )
        })?;
    let status = r.status();
    let v: Value = r.json().await.unwrap_or(Value::Null);
    anyhow::ensure!(
        status.is_success(),
        "{url}/admin: {status} {}",
        v["error"].as_str().unwrap_or_default()
    );
    let ids = |k: &str| -> Vec<String> {
        v[k].as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(String::from))
            .collect()
    };
    let (retracted, gone, unknown) = (ids("retracted"), ids("already_gone"), ids("unknown"));
    println!("{scope}: {} facts no reader sees any more", retracted.len());
    for id in &gone {
        println!("{id}: already retracted");
    }
    anyhow::ensure!(
        unknown.is_empty(),
        "no fact {} on main in {scope}",
        unknown.join(", ")
    );
    Ok(())
}
