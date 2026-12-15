//! Alerts on applications' traces: rules a scope's admins set (`POST /traces/monitors`, [`crate::trace_monitors`])
//! over the figures of [`crate::trace_metrics`], checked every `AMPUP_MEMORY_TRACE_ALERTS_SECS` (300 by default, 30
//! at least) by the server that holds the writer lease, and on asking (`{op: "evaluate"}`).
//!
//! A rule is `{name, metric, over, window_hours?, service?, kind?, model?, prompt?}`: it fires when `metric`, over the
//! last `window_hours` (1 to 720, 1 by default), of the traces `service`, `kind` and `model` narrow to, is above
//! `over`. `metric` is one of `traces`, `errors`, `error_rate` (errors over traces, 0 to 1), `calls`, `call_errors`,
//! `p50_ms`, `p95_ms`, `tokens`, `cost` (dollars), `auto_scores`, `bad_feedback`, or `prompt_bad_rate`: with
//! `prompt` (a prompt's name, [`crate::trace_prompts`]), how far the share of bad feedback on its newest version
//! stands above its previous version's, both seen in the window, the newest with feedback.
//!
//! A rule counts what its author reads, as they would read it now: the admin who set it last, while they are still
//! one of the org's admins (on a server on this machine, its one caller). A rule whose author is no longer an admin
//! is not checked. A rule fires at most once a window: once fired, it is not checked again until its window has
//! passed since. A firing is recorded (`otel_monitors`, read by its rule's author alone: `{op: "firings"}`) and
//! sent to the webhook that author set, if they set one, as JSON: the rule, the figure, the threshold, when, and links. It carries no
//! words of any trace: counts, figures, names of services, kinds, models and prompts, and links.

use anyhow::Result;
use serde_json::{Value, json};

use crate::{Principal, Scope, Store};

/// The figures a rule may watch.
pub const METRICS: [&str; 12] = [
    "traces",
    "errors",
    "error_rate",
    "calls",
    "call_errors",
    "p50_ms",
    "p95_ms",
    "tokens",
    "cost",
    "auto_scores",
    "bad_feedback",
    "prompt_bad_rate",
];
/// Seconds between checks by default, and the least they may be set to.
pub const EVAL_SECS: u64 = 300;
pub const MIN_EVAL_SECS: u64 = 30;

/// One alert rule.
#[derive(Clone, Debug)]
pub struct Rule {
    pub name: String,
    pub metric: String,
    pub over: f64,
    pub window_hours: u64,
    pub ask: crate::trace_metrics::Ask,
    pub prompt: Option<String>,
}

impl Rule {
    /// The rule a request (or a stored row's body) says; why not, if it says none.
    pub fn of(v: &Value) -> std::result::Result<Rule, String> {
        let name = v["name"]
            .as_str()
            .filter(|n| {
                (1..=64).contains(&n.len())
                    && n.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
            .ok_or("name is up to 64 letters, digits, '.', '_' and '-'")?
            .to_string();
        let metric = v["metric"]
            .as_str()
            .filter(|m| METRICS.contains(m))
            .ok_or_else(|| format!("metric is one of {}", METRICS.join(", ")))?
            .to_string();
        let over = v["over"]
            .as_f64()
            .filter(|x| x.is_finite() && *x >= 0.0)
            .ok_or("over is the threshold: a number, 0 or more")?;
        let window_hours = match &v["window_hours"] {
            Value::Null => 1,
            w => w
                .as_u64()
                .filter(|h| (1..=720).contains(h))
                .ok_or("window_hours is a whole number of hours, 1 to 720")?,
        };
        let mut ask = crate::trace_metrics::Ask::of(v)?;
        ask.by = None;
        let prompt = match (&v["prompt"], metric == "prompt_bad_rate") {
            (Value::Null, false) => None,
            (p, true) => Some(
                p.as_str()
                    .filter(|p| !p.is_empty() && p.len() <= 256)
                    .ok_or("prompt_bad_rate names its prompt: prompt")?
                    .to_string(),
            ),
            (_, false) => return Err("prompt goes with prompt_bad_rate alone".into()),
        };
        Ok(Rule {
            name,
            metric,
            over,
            window_hours,
            ask,
            prompt,
        })
    }

    pub fn shown(&self) -> Value {
        let mut v = json!({
            "name": self.name,
            "metric": self.metric,
            "over": self.over,
            "window_hours": self.window_hours,
        });
        for (k, x) in [
            ("service", &self.ask.service),
            ("kind", &self.ask.kind),
            ("model", &self.ask.model),
            ("key", &self.ask.key),
            ("prompt", &self.prompt),
        ] {
            if let Some(x) = x {
                v[k] = json!(x);
            }
        }
        v
    }

    fn window(&self) -> i64 {
        self.window_hours as i64 * 3_600_000_000
    }
}

/// The figure `rule` watches, as `who` reads the traces of its window ending `now`, with what it was worked out
/// from (a prompt's two versions).
async fn figure(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    rule: &Rule,
    now: i64,
) -> Result<(f64, Value)> {
    if let Some(prompt) = &rule.prompt {
        let days = rule.window_hours.div_ceil(24).clamp(1, 30);
        let listed =
            crate::trace_prompts::list(store, scope, who, &json!({"days": days, "name": prompt}))
                .await?;
        // Of one prompt, newest version first.
        let versions: Vec<&Value> = listed["versions"]
            .as_array()
            .into_iter()
            .flatten()
            .collect();
        let rate = |v: &Value| v["bad_rate"].as_f64();
        let (Some(new), Some(old)) = (versions.first(), versions.get(1)) else {
            return Ok((0.0, json!({"versions": versions.len()})));
        };
        let Some(new_rate) = rate(new) else {
            return Ok((0.0, json!({"versions": versions.len()})));
        };
        let old_rate = rate(old).unwrap_or(0.0);
        let shown = |v: &Value| json!({"version": v["version"], "bad_rate": v["bad_rate"], "feedback": v["feedback"], "calls": v["calls"]});
        return Ok((
            new_rate - old_rate,
            json!({"newest": shown(new), "previous": shown(old)}),
        ));
    }
    let window = rule.window();
    let groups = crate::trace_metrics::points(
        store,
        scope,
        who,
        now - window,
        now + 1,
        window + 1,
        &rule.ask,
    )
    .await?;
    let total = crate::trace_metrics::total(&groups);
    Ok((
        total.figure(&rule.metric).unwrap_or(0.0),
        json!({"traces": total.traces}),
    ))
}

/// Checks `scope`'s alert rules now (`only`: those one admin set): each as its author reads (`reader`: None for an
/// author no longer an admin, checked again on every round), recording each that fires for its author alone and
/// sending it to the webhook its author set. `base`: this server's public URL, for a firing's links. `local`: a
/// server on this machine, whose webhook may be on it. Answers what each rule came to.
pub async fn evaluate(
    store: &Store,
    scope: &Scope,
    reader: &(dyn Fn(&str) -> Option<Principal> + Sync),
    base: &str,
    local: bool,
    only: Option<&str>,
) -> Result<Value> {
    let now = crate::now_micros();
    let rules: Vec<_> = crate::trace_monitors::standing(store, scope, "alert_rule")
        .await?
        .into_iter()
        .filter(|r| only.is_none_or(|a| r.author == a))
        .collect();
    if rules.is_empty() {
        return Ok(json!({"alerts": []}));
    }
    let mut out = Vec::new();
    for row in rules {
        let Ok(rule) = Rule::of(&serde_json::from_str(&row.body).unwrap_or(Value::Null)) else {
            continue;
        };
        let Some(who) = reader(&row.author) else {
            out.push(json!({"alert": rule.name, "state": "not checked: its author is no admin here now"}));
            continue;
        };
        // Once a window: a rule that fired within its window is held until it has passed. Only its own author's
        // firings count: another admin's rule of the same name, now or before, holds nothing here.
        let since = now - 720 * 3_600_000_000;
        let fired = crate::trace_monitors::firings(store, scope, since, Some(&row.author)).await?;
        let last = fired
            .iter()
            .filter(|f| f["alert"] == rule.name.as_str())
            .filter_map(|f| f["fired_at_us"].as_i64())
            .max();
        if last.is_some_and(|t| now - t < rule.window()) {
            out.push(json!({"alert": rule.name, "state": "held: fired within its window"}));
            continue;
        }
        let (value, from) = figure(store, scope, &who, &rule, now).await?;
        let value = (value * 1e6).round() / 1e6;
        if value <= rule.over {
            out.push(json!({"alert": rule.name, "state": "ok", "value": value, "over": rule.over}));
            continue;
        }
        let mut query =
            json!({"op": "otel_metrics", "days": rule.window_hours.div_ceil(24).clamp(1, 30)});
        for (k, x) in [
            ("service", &rule.ask.service),
            ("kind", &rule.ask.kind),
            ("model", &rule.ask.model),
            ("key", &rule.ask.key),
        ] {
            if let Some(x) = x {
                query[k] = json!(x);
            }
        }
        if let Some(p) = &rule.prompt {
            query = json!({"op": "otel_prompts", "days": query["days"], "name": p});
        }
        let mut firing = json!({
            "alert": rule.name,
            "scope": scope.to_string(),
            "rule": rule.shown(),
            "value": value,
            "over": rule.over,
            "window_hours": rule.window_hours,
            "from": from,
            "fired_at": crate::trace_feedback::when(now),
            "fired_at_us": now,
            "links": {"studio": format!("{base}/studio/"), "browse": format!("{base}/browse"), "query": query},
        });
        // Its author's own webhook, read now: never one another admin set.
        let hook = crate::trace_monitors::webhook(store, scope, &row.author).await?;
        let sent = match &hook {
            None => "no webhook".to_string(),
            Some(url) => {
                let mut body = firing.clone();
                if let Some(m) = body.as_object_mut() {
                    m.remove("fired_at_us");
                }
                match memstore_core::auth::fetch::post_vetted(url, &body.to_string(), local).await {
                    Ok(status) => format!("sent: {status}"),
                    Err(_) => {
                        "not sent: the webhook couldn't be reached (the server's log says why)"
                            .into()
                    }
                }
            }
        };
        firing["sent"] = json!(sent);
        store
            .write_otel_monitors(
                scope,
                &[memstore_core::otel_scores::MonitorRow {
                    kind: "firing".into(),
                    name: uuid::Uuid::new_v4().to_string(),
                    body: firing.to_string(),
                    author: row.author.clone(),
                    deleted: false,
                    recorded_at: 0,
                }],
            )
            .await?;
        eprintln!(
            "trace alert {} fired in {scope}: {} {value} over {} ({sent})",
            rule.name, rule.metric, rule.over
        );
        out.push(json!({"alert": rule.name, "state": "fired", "value": value, "over": rule.over, "sent": sent}));
    }
    Ok(json!({"alerts": out}))
}

/// Seconds between scheduled checks (`AMPUP_MEMORY_TRACE_ALERTS_SECS`); 0 turns them off.
pub fn every() -> Option<std::time::Duration> {
    let secs = std::env::var("AMPUP_MEMORY_TRACE_ALERTS_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(EVAL_SECS);
    (secs > 0).then(|| std::time::Duration::from_secs(secs.max(MIN_EVAL_SECS)))
}
