//! The brief: one read that tells an agent where a subject (a deal) stands. It puts together what aggregation
//! derived (each element's score and the items' statuses) with the facts behind them and the subject's current
//! facts, every line citing the moment it comes from, so an agent prepping a call reads a page instead of every
//! episode.
//!
//! Everything in it is what the caller may read: aggregate rows whose every episode they may read, and facts
//! whose every episode they may read. Facts aggregation marked superseded are left out; stale facts and passed
//! plans keep their flag. A goal's `budget.read` (tokens, about four characters each; 4000 when no goal sets
//! one) caps the brief: the subject's facts are cut first, then closed items, and the brief says how much was
//! left out. Each fact is one compact line (its statement, where it was said, a short quote); its id leads
//! back to the rest.

use std::collections::{BTreeMap, HashMap};

use anyhow::Result;
use serde_json::{Value, json};

use crate::aggregate::Row;
use crate::{Fact, Principal, Session, Store};

/// The brief's size when no goal sets `budget.read`, in tokens.
const DEFAULT_BUDGET: usize = 4000;
/// Facts shown behind each score or item; the rest are counted.
const EVIDENCE: usize = 3;
/// Words of a quote the brief keeps.
const QUOTE_WORDS: usize = 24;

/// One fact as the brief shows it, compactly: the statement with its unit, where it was said, a short quote, and
/// how its time is known when it isn't simply as of the episode. The fact id leads back to all of it.
fn fact_json(f: &Fact, flag: Option<&String>) -> Value {
    let value = match &f.unit {
        Some(u) => format!("{} {u}", f.value),
        None => f.value.clone(),
    };
    let mut v = json!({"fact_id": f.fact_id, "says": format!("{} = {value}", f.predicate)});
    if let Some(c) = f
        .cite
        .as_deref()
        .and_then(|c| serde_json::from_str::<crate::episode_types::Cite>(c).ok())
    {
        v["at"] = json!(c.describe());
    }
    if let Some(q) = &f.quote {
        let words: Vec<&str> = q.split_whitespace().collect();
        v["quote"] = json!(if words.len() > QUOTE_WORDS {
            format!("{} …", words[..QUOTE_WORDS].join(" "))
        } else {
            q.clone()
        });
    }
    if let Some(b) = f.time_basis.as_deref().filter(|b| *b != "as_of_source") {
        v["time"] = json!(b);
    }
    if let Some(fl) = flag {
        v["flag"] = json!(fl);
    }
    v
}

/// The brief on `subject`, as `who` may read it in `session`.
pub async fn brief(
    session: &Session,
    store: &Store,
    who: &Principal,
    subject: &str,
) -> Result<Value> {
    let scope = session.scope().clone();
    let rows = crate::aggregate::current(store, &scope, who, subject).await?;
    let facts = session.read(store, who, None).await?;
    let by_id: HashMap<&str, &Fact> = facts.iter().map(|f| (f.fact_id.as_str(), f)).collect();
    let flags: HashMap<&str, &String> = rows
        .iter()
        .filter(|r| r.kind == "flag")
        .map(|r| (r.key.as_str(), &r.value))
        .collect();
    // At most EVIDENCE facts behind a row, leaving out those about `skip` (an item's own facts, which the item
    // already states), and how many more it cites.
    let evidence = |r: &Row, skip: &[&str]| -> (Vec<Value>, usize) {
        let all: Vec<&&Fact> = r
            .cites
            .iter()
            .filter_map(|id| by_id.get(id.as_str()))
            .filter(|f| !skip.contains(&f.entity.as_str()))
            .collect();
        let shown = all
            .iter()
            .take(EVIDENCE)
            .map(|f| fact_json(f, flags.get(f.fact_id.as_str()).copied()))
            .collect();
        (shown, all.len().saturating_sub(EVIDENCE))
    };
    // The goals behind the rows, for their scales and budgets.
    let goals: BTreeMap<String, crate::goal::Stored> =
        crate::goal::list(session, store, who, false)
            .await?
            .into_iter()
            .map(|g| (g.goal.id.clone(), g))
            .collect();
    let mut scorecard = vec![];
    let mut gaps = vec![];
    let (mut open, mut closed) = (vec![], vec![]);
    for r in &rows {
        match r.kind.as_str() {
            "element" => {
                let lowest = goals
                    .get(&r.goal)
                    .and_then(|g| g.goal.aggregates.as_ref())
                    .map(|a| a.scale()[0].clone())
                    .unwrap_or_else(|| "none".into());
                if r.value == lowest {
                    gaps.push(json!({"element": r.key, "note": r.note}));
                }
                let (ev, more) = evidence(r, &[]);
                let mut e =
                    json!({"element": r.key, "status": r.value, "note": r.note, "evidence": ev});
                if more > 0 {
                    e["more_evidence"] = json!(more);
                }
                scorecard.push(e);
            }
            "item_status" => {
                let ids: Vec<&str> = r.key.split(',').collect();
                // The item's own facts (action, owner, due ...), from each of its ids, the newest last.
                let mut said: BTreeMap<String, Value> = BTreeMap::new();
                let mut item_facts: Vec<&Fact> = facts
                    .iter()
                    .filter(|f| ids.contains(&f.entity.as_str()))
                    .collect();
                item_facts.sort_by_key(|f| f.valid_from);
                for f in item_facts {
                    said.insert(f.predicate.clone(), json!(f.value));
                }
                let first = goals
                    .get(&r.goal)
                    .and_then(|g| g.goal.aggregates.as_ref())
                    .and_then(|a| {
                        ids.first()
                            .and_then(|i| i.split_once(':'))
                            .and_then(|(t, _)| a.items.get(t))
                    })
                    .and_then(|s| s.first().cloned());
                let (ev, more) = evidence(r, &ids);
                let mut item =
                    json!({"items": ids, "status": r.value, "note": r.note, "said": said});
                if !ev.is_empty() {
                    item["evidence"] = json!(ev);
                }
                if more > 0 {
                    item["more_evidence"] = json!(more);
                }
                if first.as_deref() == Some(r.value.as_str()) {
                    open.push(item);
                } else {
                    closed.push(item);
                }
            }
            _ => {}
        }
    }
    // The subject's own facts, newest first, without those superseded.
    let mut own: Vec<&Fact> = facts
        .iter()
        .filter(|f| {
            f.entity == subject
                && flags
                    .get(f.fact_id.as_str())
                    .is_none_or(|fl| fl.as_str() != "superseded")
        })
        .collect();
    own.sort_by_key(|f| std::cmp::Reverse(f.valid_from));
    let mut own: Vec<Value> = own
        .iter()
        .map(|f| fact_json(f, flags.get(f.fact_id.as_str()).copied()))
        .collect();
    let summarised = !rows.is_empty();
    let mut out = json!({
        "subject": subject,
        "summarised": summarised,
        "aggregator": rows.first().map(|r| r.aggregator.clone()),
        "as_of": rows.first().map(|r| r.as_of),
        "scorecard": scorecard,
        "gaps": gaps,
        "open_items": open,
        "closed_items": closed,
        "facts": [],
    });
    if !summarised {
        out["note"] = json!(
            "No summary you may read: the subject isn't aggregated yet, or its summary draws on an episode you can't read."
        );
    }
    // Within the tightest read budget of the goals behind it.
    let budget = Some(
        rows.iter()
            .filter_map(|r| goals.get(&r.goal)?.goal.budget.read)
            .min()
            .map_or(DEFAULT_BUDGET, |t| t as usize)
            * 4,
    );
    let size = |v: &Value| v.to_string().len();
    let mut omitted = 0;
    if let Some(cap) = budget {
        while !own.is_empty() && size(&out) + own.iter().map(size).sum::<usize>() > cap {
            own.pop();
            omitted += 1;
        }
        while size(&out) + own.iter().map(size).sum::<usize>() > cap
            && out["closed_items"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
        {
            out["closed_items"].as_array_mut().unwrap().pop();
            omitted += 1;
        }
    }
    out["facts"] = json!(own);
    if omitted > 0 {
        out["omitted"] = json!(omitted);
    }
    Ok(out)
}
