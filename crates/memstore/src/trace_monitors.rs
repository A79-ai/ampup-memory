//! `POST /traces/monitors`: a scope's trace monitoring, its admins' alone to read and change
//! ([`memstore_core::otel_scores`]'s `otel_monitors`): the scoring rules checked as spans are stored
//! ([`crate::trace_scores`]), the alert rules checked on a schedule ([`crate::trace_alerts`]), the webhook alerts
//! are sent to, and the alerts that fired.
//!
//! - `{op: "list"}`: the rules, the caller's webhook and the alerts their rules fired in the last 7 days.
//! - `{op: "set_score_rule", name, check, value?, service?}`, `{op: "set_alert_rule", name, metric, over,
//!   window_hours?, service?, kind?, model?, prompt?}`: a rule, made or replaced by name.
//! - `{op: "delete_rule", kind: "score" | "alert", name}`.
//! - `{op: "set_webhook", url}`, `{op: "delete_webhook"}`: where the caller's rules' firings are sent (https, to a
//!   public address; on a server on this machine alone, http to this machine too). Each admin names their own.
//! - `{op: "firings", days?}`: the alerts the caller's rules fired in the last `days` (1 to 30, 7 by default).
//! - `{op: "evaluate"}`: checks the caller's alert rules now, as the schedule does.
//!
//! A firing's figures count what its rule's author reads, so only that author reads them, and they go only to the
//! webhook that author set.
//!
//! Who: the org's admins (an operator too), signed in as themselves, never a key; on a server on this machine, its
//! one caller. Nobody else reads a rule or the webhook: both are refused as any admin route is.

use std::collections::BTreeMap;

use anyhow::Result;
use serde_json::{Value, json};

use memstore_core::otel_scores::MonitorRow;

use crate::trace_feedback::{Refused, bad};
use crate::{Scope, Store};

/// Most rules of each kind a scope keeps.
const MAX_RULES: usize = 100;

/// The newest row of each name of `kind` in `scope` that isn't a deletion, by name.
pub async fn standing(store: &Store, scope: &Scope, kind: &str) -> Result<Vec<MonitorRow>> {
    let mut newest: BTreeMap<String, MonitorRow> = BTreeMap::new();
    for r in store.otel_monitors(scope).await? {
        if r.kind == kind {
            newest.insert(r.name.clone(), r);
        }
    }
    Ok(newest.into_values().filter(|r| !r.deleted).collect())
}

fn row(kind: &str, name: &str, body: Value, author: &str, deleted: bool) -> MonitorRow {
    MonitorRow {
        kind: kind.into(),
        name: name.into(),
        body: body.to_string(),
        author: author.into(),
        deleted,
        recorded_at: 0,
    }
}

/// The webhook `author`'s alerts in a scope go to, if they set one: each admin names their own, and a rule's firings
/// go only to its author's, so no admin's figures reach a URL another admin chose.
pub async fn webhook(store: &Store, scope: &Scope, author: &str) -> Result<Option<String>> {
    Ok(standing(store, scope, "webhook")
        .await?
        .into_iter()
        .find(|r| r.name == author)
        .and_then(|r| {
            serde_json::from_str::<Value>(&r.body).ok()?["url"]
                .as_str()
                .map(str::to_string)
        }))
}

/// Whether `url` may be a webhook: https (or, where `local`, http to this machine), with a host and no credentials
/// in its authority. Where it resolves to is checked again on each send ([`memstore_core::auth::fetch::post_vetted`]).
fn webhook_url(v: &Value, local: bool) -> Result<String> {
    let url = v
        .as_str()
        .filter(|u| u.len() <= 2048)
        .ok_or_else(|| bad("url is the webhook's URL"))?;
    let parsed = reqwest::Url::parse(url).map_err(|_| bad("url is not a URL"))?;
    let loopback = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    let ok = parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.host_str().is_some()
        && match parsed.scheme() {
            "https" => true,
            "http" => local && loopback,
            _ => false,
        };
    if !ok {
        return Err(bad(match local {
            true => "url is https, or http to this machine, with no user or password in it",
            false => "url is https, with no user or password in it",
        }));
    }
    Ok(url.to_string())
}

/// The alerts fired in `scope` since `since` (µs), newest first: of the rules `author` set alone, where given. A
/// firing's figures are what its rule's author reads, so they are shown to that author alone.
pub async fn firings(
    store: &Store,
    scope: &Scope,
    since: i64,
    author: Option<&str>,
) -> Result<Vec<Value>> {
    let mut out: Vec<(i64, Value)> = store
        .otel_monitors(scope)
        .await?
        .into_iter()
        .filter(|r| r.kind == "firing" && r.recorded_at >= since)
        .filter(|r| author.is_none_or(|a| r.author == a))
        .map(|r| {
            let mut v: Value = serde_json::from_str(&r.body).unwrap_or(Value::Null);
            v["recorded_at"] = json!(crate::trace_feedback::when(r.recorded_at));
            (r.recorded_at, v)
        })
        .collect();
    out.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    Ok(out.into_iter().map(|(_, v)| v).collect())
}

/// Refuses `author` a change to rule `name` while another admin's rule of that name stands: a rule is its author's
/// to replace or delete, so no admin can take over, or learn from, another's.
fn own(now: &[MonitorRow], name: &str, author: &str) -> Result<()> {
    if now.iter().any(|r| r.name == name && r.author != author) {
        return Err(Refused::Forbidden(format!(
            "{name} is another admin's rule: only they change or delete it; name yours otherwise"
        ))
        .into());
    }
    Ok(())
}

/// Answers one `POST /traces/monitors` request by `author`, an admin of `scope` (the server checked). `local`: a
/// server on this machine, whose webhook may be on it. `evaluate`: what `{op: "evaluate"}` runs (the caller's own
/// rules alone).
pub async fn handle<F, Fut>(
    store: &Store,
    scope: &Scope,
    author: &str,
    local: bool,
    req: &Value,
    evaluate: F,
) -> Result<Value>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<Value>>,
{
    let name = || -> Result<String> {
        req["name"]
            .as_str()
            .filter(|n| {
                (1..=64).contains(&n.len())
                    && n.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
            .map(str::to_string)
            .ok_or_else(|| bad("name is up to 64 letters, digits, '.', '_' and '-'"))
    };
    let count = |rows: &[MonitorRow], name: &str| rows.iter().filter(|r| r.name != name).count();
    match req["op"].as_str() {
        Some("list") => {
            let shown = |rows: Vec<MonitorRow>| -> Vec<Value> {
                rows.into_iter()
                    .map(|r| {
                        let mut v: Value = serde_json::from_str(&r.body).unwrap_or(Value::Null);
                        v["author"] = json!(r.author);
                        v["at"] = json!(crate::trace_feedback::when(r.recorded_at));
                        v
                    })
                    .collect()
            };
            let since = crate::now_micros() - 7 * 86_400_000_000;
            Ok(json!({
                "score_rules": shown(standing(store, scope, "score_rule").await?),
                "alert_rules": shown(standing(store, scope, "alert_rule").await?),
                "webhook": webhook(store, scope, author).await?,
                "firings": firings(store, scope, since, Some(author)).await?,
            }))
        }
        Some("set_score_rule") => {
            let rule = crate::trace_scores::Rule::of(req).map_err(bad)?;
            let now = standing(store, scope, "score_rule").await?;
            own(&now, &rule.name, author)?;
            if count(&now, &rule.name) >= MAX_RULES {
                return Err(bad(format!(
                    "{scope} has {MAX_RULES} scoring rules, the most"
                )));
            }
            store
                .write_otel_monitors(
                    scope,
                    &[row("score_rule", &rule.name, rule.shown(), author, false)],
                )
                .await?;
            Ok(json!({"score_rule": rule.shown()}))
        }
        Some("set_alert_rule") => {
            let rule = crate::trace_alerts::Rule::of(req).map_err(bad)?;
            let now = standing(store, scope, "alert_rule").await?;
            own(&now, &rule.name, author)?;
            if count(&now, &rule.name) >= MAX_RULES {
                return Err(bad(format!(
                    "{scope} has {MAX_RULES} alert rules, the most"
                )));
            }
            store
                .write_otel_monitors(
                    scope,
                    &[row("alert_rule", &rule.name, rule.shown(), author, false)],
                )
                .await?;
            Ok(json!({"alert_rule": rule.shown()}))
        }
        Some("delete_rule") => {
            let kind = match req["kind"].as_str() {
                Some("score") => "score_rule",
                Some("alert") => "alert_rule",
                _ => return Err(bad("kind is score or alert")),
            };
            let name = name()?;
            let now = standing(store, scope, kind).await?;
            own(&now, &name, author)?;
            if !now.iter().any(|r| r.name == name) {
                return Err(Refused::NotFound(format!("no {kind} {name} in {scope}")).into());
            }
            store
                .write_otel_monitors(
                    scope,
                    &[row(kind, &name, json!({"name": name}), author, true)],
                )
                .await?;
            Ok(json!({"deleted": name}))
        }
        Some("set_webhook") => {
            let url = webhook_url(&req["url"], local)?;
            store
                .write_otel_monitors(
                    scope,
                    &[row("webhook", author, json!({"url": url}), author, false)],
                )
                .await?;
            Ok(json!({"webhook": url}))
        }
        Some("delete_webhook") => {
            store
                .write_otel_monitors(scope, &[row("webhook", author, json!({}), author, true)])
                .await?;
            Ok(json!({"webhook": null}))
        }
        Some("firings") => {
            let days = match &req["days"] {
                Value::Null => 7,
                v => v
                    .as_u64()
                    .filter(|d| (1..=30).contains(d))
                    .ok_or_else(|| bad("days is a whole number of days, 1 to 30"))?,
            };
            let since = crate::now_micros() - days as i64 * 86_400_000_000;
            Ok(json!({"days": days, "firings": firings(store, scope, since, Some(author)).await?}))
        }
        Some("evaluate") => evaluate().await,
        _ => Err(bad(
            "op is list, set_score_rule, set_alert_rule, delete_rule, set_webhook, delete_webhook, firings or evaluate",
        )),
    }
}
