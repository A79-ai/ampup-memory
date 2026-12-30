//! Facts in conflict, as their owners settle them (`/admin` ops, beside owner review in [`super::governance`]):
//!
//! - `add_fact` (an org admin): a fact as the admin states it, from a source of its own, with no model: what an
//!   admin knows that the sources don't say, or a second account of a value to set beside the first;
//! - `check_conflicts` (an org admin): reconcile's conflict check over the scope as it is now, without waiting for
//!   the next write (it answers how many it recorded, and the first page of them): two open facts of one thing and attribute that holds one value at a time, with different
//!   values from different sources, are recorded in conflict ([`crate::conflicts`]), as write-time reconcile records
//!   them. Only facts the admin may read are compared, and a read marks a conflict only for readers of both facts;
//! - `list_conflicts` (a member): the conflicts between facts the caller may read, one per thing and attribute
//!   (every value of it in dispute, and the pairs of them recorded in conflict), with the owner of each thing and
//!   whether the caller may settle it, a page at a time (`limit`, at most 200; `after`, the last page's `next`)
//!   with the `total`, and `total_groups` and `total_pairs` beside it; `by: "pair"` lists one per pair instead;
//!   `view: "rows"` lists each as a list's row shows it (its first two values, shortened, and how many values
//!   disagree), `view: "count"` answers only the `total`, and `predicate` (with `entity`) one attribute's. Where no
//!   model reads the scope for facts any more ([`crate::extract::model_reads_in`]), one whose every value a model read
//!   is left out ([`model_read`]), unless asked for by its `entity`;
//! - `resolve_conflict` (the thing's owner, or an org admin): keep one fact, or state the value, which ends both.
//!   What loses is ended, not deleted: history keeps it. The ending cites the engine's record of the resolution (ids
//!   only), and where the thing is owned it goes through owner review, approved by the one resolving it. Where the
//!   org's `member_decisions` is on, a person whose own note is one of the values settles it too, alone ([`party`]);
//! - `list_resolutions` (a member): what was settled in the last [`REOPEN_DAYS`] days on things nobody owns, that the
//!   caller may open again: all of it for an org admin, and with `member_decisions` on, for a person, where their own
//!   note was one of the values and one of the people in it settled it (never what an admin did). Who settled it and when, the values that ended, and what holds now;
//! - `reopen_conflict` (the same callers): takes a resolution back. Its record is read by no one from then on, so what
//!   it ended is open again, what it stated is gone, and the two facts are in conflict as they were. Settled alone
//!   once and opened again, it is an admin's to settle: two people never end each other's value in turns.

use super::*;
use crate::conflicts;
use crate::{Episode, Fact, FactId};
use std::collections::BTreeSet;
use std::slice::from_ref;

/// The source of a resolution's record ([`crate::episode_types::ENGINE_SOURCES`]: one of reconcile's).
const RESOLUTION_SOURCE: &str = "reconcile:resolution";
/// Where resolutions are recorded, `resolutions/<fact>/<fact>`.
const RESOLUTIONS: &str = "resolutions/";

/// How long after a conflict was settled it may be opened again.
const REOPEN_DAYS: i64 = 30;
/// Most resolutions one list answers, the newest first.
const MAX_RESOLUTIONS: usize = 50;

/// Most facts one check compares, newest first.
const MAX_CHECKED: usize = 200_000;

pub(super) async fn handle(
    store: &Store,
    who: &Principal,
    admin: bool,
    members: bool,
    scope: &Scope,
    req: &Value,
) -> Result<Value> {
    use crate::people::directory::Invalid;
    let field = |k: &str| req[k].as_str().unwrap_or_default().trim();
    let only_admins = |what: &str| -> Result<()> {
        anyhow::ensure!(admin, "only an org admin may {what}");
        Ok(())
    };
    match field("op") {
        "add_fact" => {
            only_admins("add a fact")?;
            let (entity, predicate, value) = (field("entity"), field("predicate"), field("value"));
            if entity.is_empty() || predicate.is_empty() || value.is_empty() {
                return Err(Invalid("entity, predicate and value are required".into()).into());
            }
            add_fact(store, who, scope, entity, predicate, value, req).await
        }
        "check_conflicts" => {
            only_admins("check for conflicts")?;
            check(store, who, scope).await
        }
        "list_conflicts" => list(store, who, admin, members, scope, req).await,
        "list_resolutions" => resolutions(store, who, admin, members, scope).await,
        "reopen_conflict" => reopen(store, who, admin, members, scope, field("resolution")).await,
        "resolve_conflict" => {
            let facts: Vec<&str> = req["facts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let [a, b] = facts[..] else {
                return Err(Invalid("facts names the two facts in conflict".into()).into());
            };
            let keep = req["keep"].as_str().filter(|k| !k.is_empty());
            let value = req["value"]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty());
            let choice = match (keep, value) {
                (Some(k), None) if k == a || k == b => Choice::Keep(k),
                (None, Some(v)) => Choice::Value(v),
                _ => {
                    return Err(Invalid(
                        "resolve keeps one of the two facts (keep) or states the value (value)"
                            .into(),
                    )
                    .into());
                }
            };
            let expires_at = expiry(req)?;
            resolve(
                store,
                who,
                admin,
                members,
                scope,
                (a, b),
                choice,
                expires_at,
            )
            .await
        }
        _ => unreachable!(),
    }
}

/// When an approval made now ends: `expires_days` from now, or the default lifetime when it isn't given.
pub(super) fn expiry(req: &Value) -> Result<i64> {
    use crate::people::directory::Invalid;
    let days = match &req["expires_days"] {
        Value::Null => None,
        v => Some(
            v.as_i64()
                .ok_or_else(|| Invalid("expires_days is a whole number of days".into()))?,
        ),
    };
    crate::governance::approval_expiry(crate::now_micros(), days)
        .map_err(|e| Invalid(format!("{e:#}")).into())
}

/// Records an admin's statement as a decision ([`Store::record_stated`]) once its facts are on main. The facts stand
/// whether or not the record is made, so a failure is said (a warning) rather than refused: a refusal would have the
/// admin state it again, and a second account of the same fact would conflict with the first.
#[allow(clippy::too_many_arguments)]
async fn stated(
    store: &Store,
    who: &Principal,
    scope: &Scope,
    added: &[FactId],
    kept: Option<&FactId>,
    ended: &[FactId],
    expires_at: i64,
) -> Option<String> {
    match store
        .record_stated(scope, who, added, kept, ended, expires_at)
        .await
    {
        Ok(()) => None,
        Err(e) => {
            eprintln!("decision not recorded in {scope}: {e:#}");
            Some("published, but the decision wasn't recorded".into())
        }
    }
}

/// The source a fact an admin states is from: its own, unless they name it (`source`), so two facts they add
/// read as two accounts, and two under one name as one source revising itself. Filed under
/// [`crate::origin::ADDED`], which no note may take, so it reads as the admin's own statement (`stated`), not an
/// agent's note: a correction made in Studio ranks as what a person said, beside what it corrects.
fn admin_source(who: &Principal, label: &str) -> String {
    let label = match label {
        "" => uuid::Uuid::new_v4().to_string(),
        l => l
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || "-_.".contains(c) {
                    c
                } else {
                    '-'
                }
            })
            .take(64)
            .collect(),
    };
    format!(
        "{REMEMBER_SOURCE}:{}:{}:{label}",
        who.user(),
        crate::origin::ADDED
    )
}

#[allow(clippy::too_many_arguments)]
async fn add_fact(
    store: &Store,
    who: &Principal,
    scope: &Scope,
    entity: &str,
    predicate: &str,
    value: &str,
    req: &Value,
) -> Result<Value> {
    use crate::people::directory::Invalid;
    let note = req["note"].as_str().unwrap_or_default().trim();
    let expires_at = expiry(req)?;
    let mut body = format!("{entity} {predicate}: {value}");
    if !note.is_empty() {
        body.push_str(&format!("\n{note}"));
    }
    let ep = Episode::sourced(
        &admin_source(who, req["source"].as_str().unwrap_or_default().trim()),
        body.as_bytes(),
        &["*"],
    );
    crate::episode_types::check(&ep).map_err(|e| Invalid(format!("{e:#}")))?;
    let mut f = Fact::new(entity, predicate, value).from_episodes(&[&ep]);
    f.quote = Some(value.chars().take(300).collect::<String>().into());
    if let Some(at) = req["valid_from"].as_str() {
        let at =
            query::schema::parse_instant(at).map_err(|e| Invalid(format!("valid_from: {e}")))?;
        anyhow::ensure!(
            at <= crate::now_micros() + SKEW,
            "valid_from can't be in the future"
        );
        f.valid_from = at;
    }
    if let Some(s) = store.schema(scope, MAIN).await? {
        s.normalize(&mut f.clone())
            .map_err(|e| Invalid(format!("{e:#}")))?;
    }
    let branch = format!(
        "fact-{}-{}",
        &f.fact_id.text()[..8],
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let review = store
        .commit_reviewed(
            scope,
            who,
            true,
            &branch,
            from_ref(&ep),
            from_ref(&f),
            &[],
            Some(expires_at),
        )
        .await?;
    // Published on main with no proposal (nobody owns it): the admin's statement is the decision.
    let warning = match review {
        Some(_) => None,
        None => {
            stated(
                store,
                who,
                scope,
                from_ref(&f.fact_id),
                None,
                &[],
                expires_at,
            )
            .await
        }
    };
    Ok(
        json!({"fact_id": f.fact_id, "episode_id": ep.episode_id, "expires_at": expires_at,
        "review": review, "warning": warning}),
    )
}

async fn check(store: &Store, who: &Principal, scope: &Scope) -> Result<Value> {
    let session = store.pin(scope, MAIN).await?;
    let schema = session.schema();
    let extracting = crate::extract::model_reads_in(store, scope).await;
    // Every fact the admin may read, valid now: a read of every fact as the Explorer's listings are, so it waits its
    // turn as they do ([`crate::browse::whole_listing_turn`]), and holds each fact shared with the store's decoded
    // rows rather than a copy of every one ([`crate::Session::read_decoded`]).
    // Beside them, where no model reads the scope any more, those a model read: two of them are not set in conflict.
    let (facts, read_by_model): (Vec<Arc<Fact>>, HashSet<FactId>) = {
        // An admin's check is not shed while memory is short (`crate::running::shed`): it runs without a turn then.
        let _turn = crate::browse::whole_listing_turn().await.ok();
        let rows = store.fact_rows(&scope.namespace()).await?;
        crate::running::cpu(rows.len() >= crate::running::CPU_ROWS, || {
            let mut facts = session.read_decoded(&rows, who, Some(i64::MAX));
            facts.retain(|f| f.valid_to.is_none() && conflicts::one_value(schema.as_deref(), f));
            facts.sort_by(|a, b| (b.valid_from, &b.fact_id).cmp(&(a.valid_from, &a.fact_id)));
            facts.truncate(MAX_CHECKED);
            let read_by_model = match extracting {
                true => HashSet::new(),
                false => {
                    // As the admin reads them: a quote added since is on the fact read, not on its row.
                    let quoted: HashSet<&FactId> = facts
                        .iter()
                        .filter(|f| f.quote.is_some())
                        .map(|f| &f.fact_id)
                        .collect();
                    rows.iter()
                        .filter(|(c, f)| {
                            quoted.contains(&f.fact_id) && by_extraction(session.vis(), c)
                        })
                        .map(|(_, f)| f.fact_id.clone())
                        .collect()
                }
            };
            (facts, read_by_model)
        })
    };
    let ids: Vec<String> = facts
        .iter()
        .filter_map(|f| f.source_episodes.first().map(String::from))
        .collect();
    let sources = session.episode_sources(store, who, &ids).await?;
    let source_of = |f: &Fact| {
        f.source_episodes
            .first()
            .and_then(|e| sources.get(e.as_str()))
            .map(|s| s.0.clone())
    };
    // Oldest first, one fact per value: the first account of each value stands for it.
    let mut by_key: BTreeMap<(String, String), Vec<&Fact>> = BTreeMap::new();
    for f in facts.iter().rev() {
        let at = by_key
            .entry((f.entity.to_string(), f.predicate.to_string()))
            .or_default();
        if !at
            .iter()
            .any(|o| crate::extract::squash(&o.value) == crate::extract::squash(&f.value))
        {
            at.push(f);
        }
    }
    let vis = session.vis();
    let mut records = vec![];
    let mut pairs = vec![];
    for ((entity, predicate), fs) in &by_key {
        for (i, new) in fs.iter().enumerate() {
            for old in &fs[..i] {
                let (Some(s1), Some(s2)) = (source_of(old), source_of(new)) else {
                    continue;
                };
                if s1 == s2 || vis.conflicts_of(&old.fact_id).contains(&new.fact_id) {
                    continue;
                }
                if read_by_model.contains(&old.fact_id) && read_by_model.contains(&new.fact_id) {
                    continue;
                }
                let key = format!("{}{}/{}", conflicts::PREFIX, old.fact_id, new.fact_id);
                let body = json!({"conflict": [old.fact_id, new.fact_id]}).to_string();
                let mut e = Episode::sourced(
                    &format!("{}check", conflicts::SOURCE),
                    body.as_bytes(),
                    &[conflicts::ACL],
                )
                .without_text_index()
                .version_of(&key);
                e.occurred_at = new.valid_from;
                records.push(e);
                pairs.push(json!({"entity": entity, "predicate": predicate,
                    "facts": [old.fact_id, new.fact_id], "values": [old.value, new.value]}));
            }
        }
    }
    if !records.is_empty() {
        store
            .commit_derived(scope, who.user(), &records, &[], &[], &[])
            .await?;
        // The admin who asked reads the thing next: its facts show in dispute on that read, not on the next build.
        store.content_written(scope);
    }
    let recorded = pairs.len();
    // The first page of what it recorded: `list_conflicts` pages through them all.
    pairs.truncate(PAGE);
    Ok(json!({
        "checked": facts.len(),
        "recorded": recorded,
        "conflicts": pairs,
        // Off, reads don't mark them (the org's or team's `conflicts` setting): owners still list and settle them.
        "marked_in_reads": conflicts::on(store, scope).await,
    }))
}

/// The conflicts between open facts `who` may read, one per thing and attribute (or per pair), with the owner of
/// its thing.
/// Most conflicts one page lists, and how many when the caller doesn't say.
const MAX_PAGE: usize = 200;
const PAGE: usize = 50;

async fn list(
    store: &Store,
    who: &Principal,
    admin: bool,
    members: bool,
    scope: &Scope,
    req: &Value,
) -> Result<Value> {
    use crate::people::directory::Invalid;
    let limit = match &req["limit"] {
        Value::Null => PAGE,
        v => v
            .as_u64()
            .filter(|n| (1..=MAX_PAGE as u64).contains(n))
            .ok_or_else(|| Invalid(format!("limit is a whole number from 1 to {MAX_PAGE}")))?
            as usize,
    };
    let after = req["after"].as_str().filter(|a| !a.is_empty());
    let view = match req["view"].as_str().unwrap_or_default() {
        "" | "full" => View::Full,
        "rows" => View::Rows,
        "count" => View::Count,
        _ => return Err(Invalid("view is full (the default), rows or count".into()).into()),
    };
    // Shown and filtered by, not acted on: as this server holds them.
    let owners: HashMap<String, String> = store
        .entity_owners_held(scope)
        .await?
        .into_iter()
        .map(|o| (o.entity, o.user))
        .collect();
    crate::phases::mark("conflicts owners");
    let me = auth::norm_id(who.user());
    let mine = req["mine"] == true;
    // Only the conflicts the caller settles themselves (on what they own, and with `member_decisions` on, those their
    // own note is a side of), and they own nothing: none, without reading a fact. Home asks
    // so; the Review page it leads to counts every conflict the caller may read, so those are worked out now in
    // the background and kept for it ([`CONFLICTED`]).
    if mine && !members && !owners.values().any(|u| *u == me) {
        let (store, who, scope) = (store.clone(), who.clone(), scope.clone());
        tokio::spawn(async move {
            if let Err(e) = conflicted(&store, &who, &scope).await {
                eprintln!("conflicts in {scope} not worked out ahead: {e:#}");
            }
        });
        return Ok(match view {
            View::Count => json!({"total": 0}),
            _ => json!({"conflicts": [], "total": 0, "next": null}),
        });
    }
    let (session, facts) = conflicted(store, who, scope).await?;
    let vis = session.vis();
    crate::phases::mark("conflicts read");
    let open: HashMap<&FactId, &Fact> = facts.facts.iter().map(|f| (&f.fact_id, &**f)).collect();
    // The attributes nobody owns whose dispute the caller is a party to ([`party`]).
    let mut theirs: HashSet<(&str, &str)> = HashSet::new();
    if members {
        let mut disputes: HashMap<(&str, &str), Vec<&Fact>> = HashMap::new();
        for f in open.values() {
            if !owners.contains_key(f.entity.as_str())
                && vis
                    .conflicts_of(&f.fact_id)
                    .iter()
                    .any(|o| open.contains_key(o))
            {
                disputes
                    .entry((f.entity.as_str(), f.predicate.as_str()))
                    .or_default()
                    .push(f);
            }
        }
        let sources = session
            .episode_sources(store, who, &cited(disputes.values().flatten().copied()))
            .await?;
        let reopened = reopened(vis);
        theirs = disputes
            .into_iter()
            .filter(|(_, fs)| party(vis, &sources, &reopened, fs, &me))
            .map(|(k, _)| k)
            .collect();
        crate::phases::mark("conflicts parties");
    }
    let entity = req["entity"].as_str().filter(|e| !e.is_empty());
    let predicate = req["predicate"].as_str().filter(|p| !p.is_empty());
    let mut pairs: Vec<(String, &Fact, &Fact)> = vec![];
    for a in open.values() {
        if entity.is_some_and(|e| e != a.entity) || predicate.is_some_and(|p| p != a.predicate) {
            continue;
        }
        if mine
            && owners.get(a.entity.as_str()) != Some(&me)
            && !theirs.contains(&(a.entity.as_str(), a.predicate.as_str()))
        {
            continue;
        }
        for b in vis.conflicts_of(&a.fact_id) {
            let Some(b) = open.get(b) else {
                continue;
            };
            // Each pair once: the older side first.
            if (a.valid_from, &a.fact_id) > (b.valid_from, &b.fact_id) {
                continue;
            }
            // The page's order and its cursor: by thing, attribute, then the pair.
            let key = [
                a.entity.as_str(),
                a.predicate.as_str(),
                &a.fact_id.text(),
                &b.fact_id.text(),
            ]
            .join("\u{1f}");
            pairs.push((key, a, b));
        }
    }
    // Where no model reads the scope for facts any more, a dispute among what one read is no one's to settle: only
    // those with a value from elsewhere (a record's field, a person's or an admin's word) are listed. A thing's own
    // page asks by `entity`, and shows every dispute over it, as reads mark them.
    let extracting = crate::extract::model_reads_in(store, scope).await;
    if !extracting && entity.is_none() {
        let from_elsewhere: HashSet<(&str, &str)> = pairs
            .iter()
            .flat_map(|(_, a, b)| [*a, *b])
            .filter(|f| !facts.read_by_model.contains(&f.fact_id))
            .map(|f| (f.entity.as_str(), f.predicate.as_str()))
            .collect();
        pairs.retain(|(_, a, _)| {
            from_elsewhere.contains(&(a.entity.as_str(), a.predicate.as_str()))
        });
    }
    pairs.sort_by(|x, y| x.0.cmp(&y.0));
    // One conflict per thing and attribute, whatever how many values disagree on it: an attribute nine sources
    // give nine values of is one dispute to settle, not the 36 pairs among them (`by: "pair"` lists the pairs).
    // Each group is what the caller may read of it: only the pairs whose both sides they read.
    let mut groups: Vec<(String, Vec<(&Fact, &Fact)>)> = vec![];
    for &(_, a, b) in &pairs {
        let key = [a.entity.as_str(), a.predicate.as_str()].join("\u{1f}");
        if let Some((_, g)) = groups.last_mut().filter(|(k, _)| *k == key) {
            g.push((a, b));
        } else {
            groups.push((key, vec![(a, b)]));
        }
    }
    let (total_pairs, total_groups) = (pairs.len(), groups.len());
    let by_pair = match req["by"].as_str().unwrap_or_default() {
        "" | "group" => false,
        "pair" => true,
        _ => return Err(Invalid("by is group (the default) or pair".into()).into()),
    };
    // Each listed conflict: its sides, the older first, and the pairs among them recorded in conflict. A group's
    // first two sides are its first recorded pair, so a reader that settles the first two settles it all
    // (`resolve_conflict` ends every other open value of the attribute).
    let mut listed: Vec<Listed> = match by_pair {
        true => pairs
            .iter()
            .map(|(k, a, b)| (k.clone(), vec![*a, *b], vec![(*a, *b)]))
            .collect(),
        false => groups
            .into_iter()
            .map(|(k, g)| {
                let mut sides: Vec<&Fact> = vec![g[0].0, g[0].1];
                let mut rest: Vec<&Fact> = g
                    .iter()
                    .flat_map(|(a, b)| [*a, *b])
                    .filter(|f| !sides.iter().any(|s| s.fact_id == f.fact_id))
                    .collect();
                rest.sort_by(|x, y| (x.valid_from, &x.fact_id).cmp(&(y.valid_from, &y.fact_id)));
                rest.dedup_by(|x, y| x.fact_id == y.fact_id);
                sides.extend(rest);
                (k, sides, g)
            })
            .collect(),
    };
    let total = listed.len();
    // The Review page's count, and Home's: the number, without a page.
    if view == View::Count {
        return Ok(json!({"total": total, "extracting": extracting}));
    }
    let from = after.map_or(0, |a| listed.partition_point(|p| p.0.as_str() <= a));
    let to = (from + limit).min(total);
    let next = (to < total).then(|| listed[to - 1].0.clone());
    let page: Vec<_> = listed.drain(from..to).collect();
    // A list's rows: what each shows, with no source read. Opening one reads it in full (`entity` and `predicate`).
    if view == View::Rows {
        let rows: Vec<Value> = page
            .iter()
            .map(|(_, sides, _)| {
                json!({"entity": sides[0].entity, "predicate": sides[0].predicate,
                    "values": sides.iter().take(2).map(|f| short(&f.value)).collect::<Vec<_>>(),
                    "count": sides.len()})
            })
            .collect();
        return Ok(
            json!({"conflicts": rows, "total": total, "next": next, "extracting": extracting}),
        );
    }
    // Where each side was said, for the page's facts only.
    let eps: Vec<String> = page
        .iter()
        .flat_map(|(_, sides, _)| sides.iter())
        .filter_map(|f| f.source_episodes.first().map(String::from))
        .collect();
    let sources = session.episode_sources(store, who, &eps).await?;
    crate::phases::mark("conflicts sources");
    let side = |f: &Fact| {
        let ep = f.source_episodes.first();
        json!({"fact_id": f.fact_id, "value": f.value, "since": f.valid_from,
            "since_day": crate::freshness::day(f.valid_from), "quote": f.quote,
            "episode_id": ep, "source": ep.and_then(|e| sources.get(e.as_str())).map(|s| &s.0)})
    };
    let out: Vec<Value> = page
        .iter()
        .map(|(_, sides, recorded)| {
            let a = sides[0];
            let owner = owners.get(a.entity.as_str());
            json!({
                "entity": a.entity, "predicate": a.predicate, "owner": owner,
                "can_resolve": admin || owner == Some(&me)
                    || theirs.contains(&(a.entity.as_str(), a.predicate.as_str())),
                "facts": sides.iter().map(|f| side(f)).collect::<Vec<_>>(),
                "pairs": recorded.iter().map(|(a, b)| [&a.fact_id, &b.fact_id]).collect::<Vec<_>>(),
            })
        })
        .collect();
    Ok(
        json!({"conflicts": out, "total": total, "next": next, "extracting": extracting,
        "total_groups": total_groups, "total_pairs": total_pairs}),
    )
}

/// Each reader's open facts recorded in conflict, by memory state: the Review page's list and count, answered at
/// once on a return visit within the hour while the next is worked out, never past a loss. A resolution made here
/// drops them ([`crate::kept_answers::changed`]); one listed after it was settled elsewhere is refused on
/// `resolve_conflict`, which reads both facts again.
///
/// Each fact is the store's decoded row where this server holds the facts table's rows decoded ([`from_rows`]),
/// shared with them and with every other reader's list, unless this reader's view of it differs
/// ([`crate::Vis::annotate_shared`]): every reader kept a copy of each fact of their own, about 2 MB a reader.
/// Worked out from the facts table's rows of the snapshot its state names or a later one, and kept only then
/// ([`Conflicted::caught_up`]).
static CONFLICTED: std::sync::LazyLock<crate::kept_answers::Kept<Conflicted>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::summary(500)
            .keeping_only(|c: &Conflicted| c.caught_up)
            .sized("conflicts", |c| {
                // Each fact's pointer, and its share of the fact among those holding it.
                c.facts.capacity() * std::mem::size_of::<Arc<Fact>>()
                    + c.facts
                        .iter()
                        .map(|f| {
                            crate::fact_rows::fact_heap_bytes(f).div_ceil(Arc::strong_count(f))
                        })
                        .sum::<usize>()
                    + c.read_by_model.capacity() * std::mem::size_of::<FactId>()
            })
    });

/// Whether a model read `f`, which `commit` wrote, out of a text: extraction's write, with the words it was read
/// from. Extraction keeps no fact a model gives without them, and what it writes from a record's own fields (a CRM
/// change, a meeting's title) has none, though the same writer commits it.
fn model_read(vis: &crate::Vis, commit: &str, f: &Fact) -> bool {
    f.quote.is_some() && by_extraction(vis, commit)
}

/// Whether extraction wrote `commit`.
fn by_extraction(vis: &crate::Vis, commit: &str) -> bool {
    vis.actor(commit)
        .is_some_and(|a| a.starts_with("extract:") || a.starts_with("backfill:"))
}

/// An answer worked out for [`CONFLICTED`].
struct Conflicted {
    /// The caller's open facts in conflict.
    facts: Vec<Arc<Fact>>,
    /// Of those, the ones a model read ([`model_read`]).
    read_by_model: HashSet<FactId>,
    /// Whether the facts table's rows it read are of the snapshot the state it was asked at names
    /// ([`crate::kept_answers::Mark`]) or a later one; true when it read no rows (none in conflict, or through the
    /// index). The state names the snapshot of the table's plan, and the rows held are refreshed apart from it, only
    /// by the reads that read them: rows that lag it hold none of the facts written since, though the state may hold
    /// the record of their conflict. Kept as the state's, such an answer would leave the conflict out until main moved
    /// on again (the next write, however long after). So the list waits for rows of that snapshot
    /// ([`crate::Store::rows_at_least`]), and an answer that still read earlier ones is answered to the asks that
    /// waited for it, never kept.
    caught_up: bool,
}

/// Main's last visibility state while the next is built (a list never waits for a build of what another
/// conversation just wrote, and never holds what was taken away, a resolution's ending of a fact included), and the
/// caller's open facts in conflict there, kept by memory state ([`CONFLICTED`]).
async fn conflicted(
    store: &Store,
    who: &Principal,
    scope: &Scope,
) -> Result<(Session, Arc<Conflicted>)> {
    let mark = crate::kept_answers::Mark::read(store, scope).await?;
    let named = mark.facts_sequence();
    let session = store.pin_lagging(scope, MAIN).await?;
    crate::phases::mark("conflicts pinned");
    let facts = CONFLICTED
        .get(
            &scope.namespace(),
            &crate::kept_answers::reader_key(who),
            crate::kept_answers::At::of(mark, session.vis()),
            true,
            || {
                let (store, session, who) = (store.clone(), session.clone(), who.clone());
                async move { open_conflicted(&store, &session, &who, named).await }
            },
        )
        .await?;
    Ok((session, facts))
}

/// Fact ids one read of the facts looks up.
const CHUNK: usize = 500;

/// The facts recorded in conflict that `who` may read and that are open, of an attribute that holds one value.
///
/// From the facts table's rows where this server holds them (Home's warm-up loads them and keeps them fresh): only
/// the rows of the facts recorded in conflict are decoded, each read as [`Session::read`] reads it. Otherwise from
/// the search index, a chunk of ids a lookup, which on object storage loads the index's id lookup first (seconds on
/// a server that just started), and never the whole table here. The rows of the facts table's snapshot `named` or a
/// later one ([`from_rows`]).
async fn open_conflicted(
    store: &Store,
    session: &Session,
    who: &Principal,
    named: i64,
) -> Result<Conflicted> {
    let ns = session.scope().namespace();
    let (mut read, caught_up) = match store.holds(&ns, crate::FACTS) {
        true => from_rows(store, session, who, named).await?,
        false => (from_index(store, session, who).await?, true),
    };
    if conflicts_oracle() {
        let from_index = from_index(store, session, who).await?;
        let key = |f: &(bool, Arc<Fact>)| format!("{f:?}");
        let (mut a, mut b): (Vec<String>, Vec<String>) = (
            read.iter().map(key).collect(),
            from_index.iter().map(key).collect(),
        );
        a.sort_unstable();
        b.sort_unstable();
        if a != b {
            eprintln!(
                "conflicts oracle: {ns}: {} facts in conflict from the rows, {} from the index; the index's served",
                a.len(),
                b.len()
            );
            read = from_index;
        }
    }
    let schema = session.schema();
    read.retain(|(_, f)| f.valid_to.is_none() && conflicts::one_value(schema.as_deref(), f));
    Ok(Conflicted {
        read_by_model: read
            .iter()
            .filter(|(by_model, _)| *by_model)
            .map(|(_, f)| f.fact_id.clone())
            .collect(),
        facts: read.into_iter().map(|(_, f)| f).collect(),
        caught_up,
    })
}

/// Whether [`open_conflicted`] checks what it read from the facts table's rows against the search index, and serves
/// the index's when they differ (debug builds alone).
fn conflicts_oracle() -> bool {
    cfg!(debug_assertions)
}

/// The facts recorded in conflict, open now, that `who` may read, through the search index, each with whether a
/// model read it ([`model_read`]).
async fn from_index(
    store: &Store,
    session: &Session,
    who: &Principal,
) -> Result<Vec<(bool, Arc<Fact>)>> {
    let vis = session.vis();
    let ids: Vec<String> = session.vis().conflicted().map(String::from).collect();
    let reads = ids.chunks(CHUNK).map(|chunk| async move {
        let ids = chunk.iter().map(|v| search::Lit::Str(v.clone())).collect();
        let only = search::Filter::In(search::Col::FactId, ids);
        search::scan(store, session.scope(), &only, false).await
    });
    Ok(futures::future::try_join_all(reads)
        .await?
        .into_iter()
        .flatten()
        .filter(|(commit, f)| vis.allows(commit, f, who, Some(i64::MAX)))
        .map(|(commit, f)| {
            let f = vis.annotate(f, who);
            (model_read(vis, &commit, &f), Arc::new(f))
        })
        .collect())
}

/// The facts recorded in conflict, open now, that `who` may read, from the facts table's rows this server holds: each
/// the rows' decoded fact where it holds them ([`crate::fact_rows::shed_rows`]), as [`Session::read_decoded`] reads
/// them, with whether a model read it ([`model_read`]). The rows of the table's snapshot `at_least` or a later one
/// ([`crate::Store::rows_at_least`]); also whether those it read are (true when none in conflict, and none read).
async fn from_rows(
    store: &Store,
    session: &Session,
    who: &Principal,
    at_least: i64,
) -> Result<(Vec<(bool, Arc<Fact>)>, bool)> {
    use arrow_array::{Array, cast::AsArray};
    // As text: matched against each row's stored id where it is read in place, below.
    let ids: HashSet<String> = session.vis().conflicted().map(String::from).collect();
    if ids.is_empty() {
        return Ok((vec![], true));
    }
    let snap = store
        .rows_at_least(&session.scope().namespace(), crate::FACTS, at_least)
        .await?;
    let caught_up = snap.sequence_number() >= at_least;
    let rows = snap.rows;
    // Every row's id is looked at, off the request threads: a large org holds hundreds of thousands.
    let found: Vec<(Arc<str>, Arc<Fact>)> = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut out = vec![];
        let owned = |(c, f): (String, Fact)| (Arc::<str>::from(c), Arc::new(f));
        for b in rows.iter() {
            let Some(fid) = b
                .column_by_name("fact_id")
                .and_then(|c| c.as_string_opt::<i32>())
            else {
                // Stored some other way: every row is decoded, and only those in conflict kept.
                out.extend(
                    crate::decode_facts(b, "source_episodes")
                        .into_iter()
                        .filter(|(_, f)| ids.contains(&*f.fact_id.text()))
                        .map(owned),
                );
                continue;
            };
            let mask: arrow_array::BooleanArray = (0..b.num_rows())
                .map(|i| Some(fid.is_valid(i) && ids.contains(fid.value(i))))
                .collect();
            if mask.true_count() == 0 {
                continue;
            }
            match crate::fact_rows::shed_rows(b) {
                // The rows as decoded ([`crate::decode_facts_where`] reads a copy of the same).
                Some(decoded) => out.extend(
                    decoded
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| mask.is_valid(*i) && mask.value(*i))
                        .map(|(_, row)| row.clone()),
                ),
                None => out.extend(
                    crate::decode_facts_where(b, "source_episodes", &mask)?
                        .into_iter()
                        .map(owned),
                ),
            }
        }
        Ok(out)
    })
    .await
    .map_err(crate::crash::stopped)??;
    let vis = session.vis();
    let facts = found
        .into_iter()
        .filter(|(commit, f)| f.valid_to.is_none() && vis.allows(commit, f, who, Some(i64::MAX)))
        .map(|(commit, f)| {
            let f = vis.annotate_shared(&f, who);
            (model_read(vis, &commit, &f), f)
        })
        .collect();
    Ok((facts, caught_up))
}

/// How `list_conflicts` answers: each conflict in full (its sides with their sources and quotes, the pairs, the owner
/// and whether the caller may settle it), each as a list's row shows it, or only how many there are.
#[derive(PartialEq)]
enum View {
    Full,
    Rows,
    Count,
}

/// Most characters of a value a list's row shows.
const ROW_VALUE: usize = 80;

/// `v` as a list's row shows it: its first [`ROW_VALUE`] characters, and an ellipsis where it goes on.
fn short(v: &str) -> String {
    match v.char_indices().nth(ROW_VALUE) {
        Some((at, _)) => format!("{}…", v[..at].trim_end()),
        None => v.to_string(),
    }
}

/// A listed conflict: its cursor key, its sides (the first two a recorded pair) and the pairs recorded among them.
type Listed<'a> = (String, Vec<&'a Fact>, Vec<(&'a Fact, &'a Fact)>);

enum Choice<'a> {
    /// Keep this fact: the other ends.
    Keep(&'a str),
    /// The value stated anew: both end, and a fact of it begins.
    Value(&'a str),
}

/// Every episode `facts` cite.
fn cited<'a>(facts: impl Iterator<Item = &'a Fact>) -> Vec<String> {
    let ids: BTreeSet<String> = facts
        .flat_map(|f| f.source_episodes.iter().map(|e| e.to_string()))
        .collect();
    ids.into_iter().collect()
}

/// The person whose own word `source` is: their note ([`crate::profile::is_note`]), or what a coding session of theirs
/// said (its record, or the note its hooks keep). Only what is listed here: none for a connector's record, a service
/// key's or an import's, what an org admin stated ([`admin_source`]: the org's word, not one person's side), what the
/// server wrote as the org's ([`crate::keep::SHARER`]: a fact shared because several people said it), a recording
/// (its speakers' words, whoever added it), nor any other record the server files under a person.
pub(super) fn person_of(source: &str) -> Option<String> {
    let (author, rest) = crate::profile::author_of(source)?;
    let person = author != crate::keep::SHARER
        && !author.starts_with("key:")
        && !author.starts_with(crate::runs::IMPORT)
        && (crate::profile::is_note(rest)
            || rest.starts_with(crate::SESSION_SOURCE)
            || rest.starts_with("session:")
            || (crate::keep::session_note(rest) && !rest.starts_with("memstore:")));
    person.then(|| auth::norm_id(author))
}

/// Who reads the value stated over `facts` in conflict: those who read every one of them, so stating it tells no one
/// about a thing they couldn't read. None where no one entry of their ACLs is on them all.
fn readers_of(vis: &crate::Vis, facts: &[&Fact]) -> Option<Vec<String>> {
    let mut all: Option<BTreeSet<&str>> = None;
    for e in facts.iter().flat_map(|f| f.source_episodes.iter()) {
        let acl: BTreeSet<&str> = vis
            .acls
            .get(e.as_str())?
            .iter()
            .map(String::as_str)
            .collect();
        if acl.contains("*") {
            continue;
        }
        all = Some(match all {
            None => acl,
            Some(a) => a.intersection(&acl).copied().collect(),
        });
    }
    match all {
        None => Some(vec!["*".into()]),
        Some(a) => (!a.is_empty()).then(|| a.into_iter().map(String::from).collect()),
    }
}

/// Who wrote `f`: every person whose note it cites. None where it cites anything else (a resolution's record aside),
/// or an episode the caller can't read (`sources` holds only what they may).
fn writers(sources: &HashMap<String, (String, i64)>, f: &Fact) -> Option<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    for e in f.source_episodes.iter() {
        let (source, _) = sources.get(e.as_str())?;
        if source != RESOLUTION_SOURCE {
            out.insert(person_of(source)?);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The pairs of facts whose resolution was taken back ([`reopen`]), as its record's key names them.
fn reopened(vis: &crate::Vis) -> HashSet<String> {
    vis.document_versions(RESOLUTIONS)
        .into_iter()
        .filter(|(_, ids)| {
            ids.iter().any(|id| {
                vis.acls
                    .get(*id)
                    .is_some_and(|acl| acl.iter().any(|a| a == crate::FORGOTTEN))
            })
        })
        .map(|(k, _)| k.to_string())
        .collect()
}

/// Whether `me` may settle the dispute over `facts` (every open value of one attribute of a thing nobody owns) as one
/// of the people in it, where the org lets them (`member_decisions`):
///
/// - one of the values is from their own note;
/// - every value is from people's own notes: a note written to disagree never ends what a connector brought, a key
///   wrote or an admin stated;
/// - the same readers read them all: no one is left without a value because the one kept isn't theirs to read;
/// - none of it was settled before and opened again: that one is an admin's.
fn party(
    vis: &crate::Vis,
    sources: &HashMap<String, (String, i64)>,
    reopened: &HashSet<String>,
    facts: &[&Fact],
    me: &str,
) -> bool {
    let mut mine = false;
    let mut readers: Option<BTreeSet<&str>> = None;
    for f in facts {
        let Some(by) = writers(sources, f) else {
            return false;
        };
        mine |= by.contains(me);
        for e in f.source_episodes.iter() {
            if sources
                .get(e.as_str())
                .is_some_and(|s| s.0 == RESOLUTION_SOURCE)
            {
                continue;
            }
            let Some(acl) = vis.acls.get(e.as_str()) else {
                return false;
            };
            let acl: BTreeSet<&str> = acl.iter().map(String::as_str).collect();
            if readers.get_or_insert_with(|| acl.clone()) != &acl {
                return false;
            }
        }
    }
    mine && !facts.iter().any(|a| {
        facts
            .iter()
            .any(|b| reopened.contains(&format!("{RESOLUTIONS}{}/{}", a.fact_id, b.fact_id)))
    })
}

/// A resolution that stands, and what the caller reads of it.
struct Resolved {
    id: String,
    at: i64,
    /// The facts it ended.
    ended: Vec<Fact>,
}

/// The resolutions of the last [`REOPEN_DAYS`] days the caller may open again, newest first: on things nobody owns
/// (an owner's goes through review), any for an admin, else those one of the people in it settled ([`party`]) and a
/// value of which was the caller's own note. An admin's stands, and so nothing is opened again by them twice: once
/// opened, only an admin settles it.
async fn may_reopen(
    store: &Store,
    who: &Principal,
    admin: bool,
    members: bool,
    scope: &Scope,
    session: &Session,
) -> Result<Vec<Resolved>> {
    if !admin && !members {
        return Ok(vec![]);
    }
    let since = crate::now_micros() - REOPEN_DAYS * 86_400_000_000;
    let mut records: Vec<Episode> = store
        .current_episodes_seen_where(scope, session.vis(), |source, _| {
            source == RESOLUTION_SOURCE
        })
        .await?
        .into_values()
        .filter(|e| e.occurred_at >= since && e.acl.iter().all(|a| a != crate::FORGOTTEN))
        .collect();
    records.sort_by(|a, b| (b.occurred_at, &b.episode_id).cmp(&(a.occurred_at, &a.episode_id)));
    let bodies = store
        .episode_bodies(
            scope,
            records.iter().map(|e| e.episode_id.clone()).collect(),
        )
        .await?;
    let body_of = |id: &str| -> Value {
        bodies
            .get(id)
            .and_then(|b| serde_json::from_slice::<Value>(b).ok())
            .unwrap_or_default()
    };
    // One that doesn't say (written before it was kept) was an admin's or an owner's.
    if !admin {
        records.retain(|e| body_of(&e.episode_id)["party"] == true);
    }
    let ended_of = |id: &str| -> Vec<String> {
        serde_json::from_value(body_of(id)["ended"].clone()).unwrap_or_default()
    };
    let ids: Vec<String> = records
        .iter()
        .flat_map(|e| ended_of(&e.episode_id))
        .collect();
    let facts: HashMap<String, Fact> = session
        .read_in(store, who, search::Col::FactId, &ids, None)
        .await?
        .into_iter()
        .map(|f| (f.fact_id.to_string(), f))
        .collect();
    let sources = match admin {
        true => HashMap::new(),
        false => {
            session
                .episode_sources(store, who, &cited(facts.values()))
                .await?
        }
    };
    let owned: HashSet<String> = store
        .entity_owners(scope)
        .await?
        .into_iter()
        .map(|o| o.entity)
        .collect();
    let me = auth::norm_id(who.user());
    Ok(records
        .into_iter()
        .filter_map(|e| {
            let ids = ended_of(&e.episode_id);
            let ended: Vec<Fact> = ids.iter().filter_map(|i| facts.get(i).cloned()).collect();
            let first = ended.first()?;
            let theirs = ended
                .iter()
                .any(|f| writers(&sources, f).is_some_and(|w| w.contains(&me)));
            (!owned.contains(first.entity.as_str())
                && ended.len() == ids.len()
                && (admin || theirs))
                .then_some(Resolved {
                    id: e.episode_id,
                    at: e.occurred_at,
                    ended,
                })
        })
        .collect())
}

async fn resolutions(
    store: &Store,
    who: &Principal,
    admin: bool,
    members: bool,
    scope: &Scope,
) -> Result<Value> {
    let session = store.pin_lagging(scope, MAIN).await?;
    let mut all = may_reopen(store, who, admin, members, scope, &session).await?;
    let total = all.len();
    all.truncate(MAX_RESOLUTIONS);
    let by = store
        .episode_changers(scope, &all.iter().map(|r| r.id.clone()).collect())
        .await?;
    let mut out = vec![];
    for r in &all {
        let f = &r.ended[0];
        let now: Vec<Fact> = session
            .lookup(store, who, &f.entity, &f.predicate, Some(i64::MAX))
            .await?
            .into_iter()
            .filter(|f| f.valid_to.is_none())
            .collect();
        // A value kept is ended and stated again where it is older than another: it holds, so it isn't among those lost.
        let lost: BTreeSet<&str> = r
            .ended
            .iter()
            .map(|f| f.value.as_str())
            .filter(|v| !now.iter().any(|n| n.value.as_str() == *v))
            .collect();
        out.push(json!({
            "id": r.id, "entity": f.entity, "predicate": f.predicate, "at": r.at, "by": by.get(&r.id),
            "now": now.iter().map(|f| f.value.as_str()).collect::<Vec<_>>(),
            "ended": lost,
        }));
    }
    Ok(json!({"resolutions": out, "total": total}))
}

async fn reopen(
    store: &Store,
    who: &Principal,
    admin: bool,
    members: bool,
    scope: &Scope,
    id: &str,
) -> Result<Value> {
    use crate::people::directory::{Invalid, Refused};
    if id.is_empty() {
        return Err(Invalid("resolution names what to open again".into()).into());
    }
    let session = store.pin(scope, MAIN).await?;
    let all = may_reopen(store, who, admin, members, scope, &session).await?;
    // The same answer for one that isn't there as for one the caller may not open.
    let Some(r) = all.iter().find(|r| r.id == id) else {
        return Err(Refused(format!("no resolution {id:?} you may open again")).into());
    };
    let target = crate::AclTarget::Episode(r.id.clone());
    store
        .change_acl(scope, who.user(), &target, &[crate::FORGOTTEN.to_string()])
        .await?;
    eprintln!("conflict reopened in {scope} by {}", who.user());
    Ok(json!({"reopened": r.id, "entity": r.ended[0].entity, "predicate": r.ended[0].predicate}))
}

#[allow(clippy::too_many_arguments)]
async fn resolve(
    store: &Store,
    who: &Principal,
    admin: bool,
    members: bool,
    scope: &Scope,
    (a, b): (&str, &str),
    choice: Choice<'_>,
    expires_at: i64,
) -> Result<Value> {
    use crate::people::directory::Invalid;
    let session = store.pin(scope, MAIN).await?;
    let facts = session
        .read_in(
            store,
            who,
            search::Col::FactId,
            &[a.to_string(), b.to_string()],
            Some(i64::MAX),
        )
        .await?;
    // The same answer for a fact that isn't there as for one the caller can't read.
    let (Some(fa), Some(fb)) = (
        facts
            .iter()
            .find(|f| f.fact_id == a && f.valid_to.is_none()),
        facts
            .iter()
            .find(|f| f.fact_id == b && f.valid_to.is_none()),
    ) else {
        return Err(Invalid("no two open facts by those ids you can read".into()).into());
    };
    if !session
        .vis()
        .conflicts_of(&FactId::from(a))
        .iter()
        .any(|o| *o == b)
    {
        return Err(Invalid("those two facts aren't recorded in conflict".into()).into());
    }
    let owner = store
        .entity_owners(scope)
        .await?
        .into_iter()
        .find(|o| o.entity == fa.entity)
        .map(|o| o.user);
    let me = auth::norm_id(who.user());
    let others = session
        .lookup(store, who, &fa.entity, &fa.predicate, Some(i64::MAX))
        .await?;
    let mut allowed = admin || owner.as_deref() == Some(me.as_str());
    let mut as_party = false;
    // One of the people in it, over every value the resolution would end, not only the two named.
    if !allowed && members && owner.is_none() {
        let mut facts = vec![fa, fb];
        facts.extend(others.iter().filter(|f| {
            f.valid_to.is_none() && f.fact_id != fa.fact_id && f.fact_id != fb.fact_id
        }));
        let sources = session
            .episode_sources(store, who, &cited(facts.iter().copied()))
            .await?;
        let vis = session.vis();
        as_party = party(vis, &sources, &reopened(vis), &facts, &me);
        allowed = as_party;
    }
    anyhow::ensure!(
        allowed,
        "only the owner of {} or an org admin may resolve its conflicts{}",
        fa.entity,
        match members {
            true =>
                ", or a person whose own note is one of its values, while every value is a person's note with \
                     the same readers and it wasn't settled and opened again before",
            false => "",
        }
    );
    let now = crate::now_micros();
    let (kept, said): (Option<&Fact>, String) = match choice {
        Choice::Keep(k) => {
            let keep = if k == a { fa } else { fb };
            (Some(keep), keep.value.clone())
        }
        Choice::Value(v) => (None, v.to_string()),
    };
    // It settles the attribute: every other open value of it the resolver reads ends with the losing side (the
    // attribute holds one value at a time), so no older account is left to conflict with what was settled.
    let mut ended: Vec<&Fact> = vec![];
    for f in [fa, fb].into_iter().chain(others.iter()) {
        if f.valid_to.is_none()
            && kept.is_none_or(|k| k.fact_id != f.fact_id)
            && !ended.iter().any(|e| e.fact_id == f.fact_id)
        {
            ended.push(f);
        }
    }
    // A read serves the newest value of an attribute that holds one: a kept value older than one that ends is
    // stated again from now, citing what it came from and the resolution, and its first statement ends with the
    // rest, so it is what reads serve.
    let restated = kept.filter(|k| ended.iter().any(|e| e.valid_from >= k.valid_from));
    if let Some(k) = restated {
        ended.push(k);
    }
    // The record of the resolution, cited by every ending and by the fact it states: the engine's, of ids only.
    // No value is in it, so the closures that cite it (read by everyone in the scope, so they apply to every reader
    // of what they end) say nothing of a fact to anyone who can't read the fact, and no person's words, so it
    // outlives whoever resolved it: forgetting them doesn't reopen what they settled. Who decided is kept by the
    // review it goes through on an owned entity. It says when, so that settling the same again after it was opened is a
    // record of its own, and whether one of the people in it settled it (`party`), as things were then: only such a one
    // may another of them open again ([`may_reopen`]).
    let key = format!("{RESOLUTIONS}{a}/{b}");
    let body =
        json!({"resolved": [a, b], "ended": ended.iter().map(|f| &f.fact_id).collect::<Vec<_>>(),
               "party": as_party, "at": now})
        .to_string();
    let mut ep = Episode::sourced(RESOLUTION_SOURCE, body.as_bytes(), &["*"])
        .without_text_index()
        .version_of(&key);
    ep.occurred_at = now;
    let mut new = vec![];
    // A value the resolver states is their statement, as a fact they add is ([`admin_source`]): the fact cites
    // their words first, then the record. Forgetting them takes their words, not the resolution (the endings cite
    // only the record).
    let mut episodes = vec![];
    if kept.is_none() {
        // Read by those who read both facts it settles, and no one else.
        let Some(acl) = readers_of(session.vis(), &[fa, fb]) else {
            return Err(Invalid(
                "the two facts have different readers, so a value stated over them would reach people who can't \
                 read both: keep one of them instead"
                    .into(),
            )
            .into());
        };
        let acl: Vec<&str> = acl.iter().map(String::as_str).collect();
        let body = format!("{} {}: {said}", fa.entity, fa.predicate);
        let mut theirs = Episode::sourced(&admin_source(who, "resolution"), body.as_bytes(), &acl);
        theirs.occurred_at = now;
        crate::episode_types::check(&theirs).map_err(|e| Invalid(format!("{e:#}")))?;
        episodes.push(theirs);
    }
    episodes.push(ep.clone());
    if kept.is_none() || restated.is_some() {
        let cited: Vec<&Episode> = episodes.iter().collect();
        let mut f = Fact::new(&fa.entity, &fa.predicate, &said).from_episodes(&cited);
        f.quote = Some(said.chars().take(300).collect::<String>().into());
        if let Some(k) = restated {
            f.source_episodes = k
                .source_episodes
                .iter()
                .cloned()
                .chain([ep.episode_id.as_str().into()])
                .collect();
            f.quote = k.quote.clone();
        }
        f.valid_from = now;
        if let Some(s) = session.schema() {
            s.normalize(&mut f.clone())
                .map_err(|e| Invalid(format!("{e:#}")))?;
        }
        new.push(f);
    }
    let closures: Vec<crate::Closure> = ended
        .iter()
        .map(|f| crate::Closure {
            fact_id: f.fact_id.clone(),
            valid_to: now.max(f.valid_from + 1),
            episode_id: ep.episode_id.clone(),
        })
        .collect();
    let branch = format!(
        "resolve-{}-{}",
        &ep.episode_id[..12],
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let review = store
        .commit_reviewed(
            scope,
            who,
            admin,
            &branch,
            &episodes,
            &new,
            &closures,
            Some(expires_at),
        )
        .await?;
    let mut warning = None;
    if review.is_none() && admin {
        // Settled on main with no proposal: nobody owns the thing, so only an admin could resolve it, and their
        // resolution is the decision. (An owner's resolution of what they own always goes through review.)
        let added: Vec<FactId> = new.iter().map(|f| f.fact_id.clone()).collect();
        let ended: Vec<FactId> = ended.iter().map(|f| f.fact_id.clone()).collect();
        let kept = kept.filter(|_| restated.is_none()).map(|f| &f.fact_id);
        warning = stated(store, who, scope, &added, kept, &ended, expires_at).await;
    }
    Ok(json!({
        "kept": kept.map(|f| &f.fact_id),
        "added": new.first().map(|f| &f.fact_id),
        "ended": ended.iter().map(|f| &f.fact_id).collect::<Vec<_>>(),
        "episode_id": ep.episode_id,
        "status": review.as_ref().map_or("published", |r| r.status.as_str()),
        "expires_at": expires_at,
        "warning": warning,
        "review": review,
    }))
}
