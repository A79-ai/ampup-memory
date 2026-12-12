//! `/admin` `adopt_lens_reads`: a one-off for team lenses that read before a lens's key named its team. Those
//! recorded their decisions under `lens:<id>@v<n>`; since the team is in the key (`lens:<team>/<id>@v<n>`,
//! [`crate::extract::goals::lens::key`]) such a lens finds none of them and reads its whole backlog again. This copies
//! one lens's decisions from the old key to the new one without a model's read, so it reads only what came in since.
//!
//! Body: `{"op": "adopt_lens_reads", "org", "team", "lens", "version", "dry_run"?}`. The operator alone. A dry run
//! unless `dry_run` is false. Refused unless `team` reads at schema version `version` and its lens list holds `lens`
//! (or is empty: lenses paused), and refused where another team of the org holds a lens with that id: the old key
//! was every team's at once, so only a lens id one team alone holds can be given to it.
//!
//! Every row under the old key and its skip and route keys (`<key>~skip:…`, `<key>~route:…`) is copied under the
//! new key's, failed tries with their count, by actor `lens:<team>/<id>@v<n>/adopted`. An episode with any row
//! under the new key's already is left as it is. Run again, it copies nothing. No fact is copied: the facts the
//! old key's reads wrote stay as they are, tagged for the team.
//!
//! Any of the org's servers answers it, as `purge_team` is answered: where a cell's writer lease is a worker's, the
//! request reaches a server that serves and commits there. The lens loop runs only on the lease's holder, so a real
//! run elsewhere is taken only while the team's lenses are paused (an empty lens list): no round of the loop can
//! then read an episode whose decision is being copied. On the holder, the org's turn keeps the loop out instead.

use super::*;
use crate::Extraction;

/// Rows one commit carries.
const CHUNK: usize = 2000;

/// The old key's and the new key's extractors, each with what follows the key (`""`, `~skip:<judge>`,
/// `~route:<router>`): exactly the key, or the key and a `~` suffix, so `@v7` never takes `@v70`'s.
fn suffix<'a>(extractor: &'a str, key: &str) -> Option<&'a str> {
    let rest = extractor.strip_prefix(key)?;
    (rest.is_empty() || rest.starts_with('~')).then_some(rest)
}

/// A lens id a key can be built from: what the console saves.
fn lens_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

pub(super) async fn handle(
    state: &Arc<State>,
    who: &Principal,
    superuser: bool,
    req: &Value,
) -> Result<Value> {
    use crate::people::directory::{Directory, Invalid, Refused};
    if !superuser {
        return Err(Refused(format!(
            "{} may not adopt lens reads (only the operator may)",
            who.user()
        ))
        .into());
    }
    let org = req["org"].as_str().unwrap_or_default();
    crate::check_name("org", org).map_err(|e| Invalid(e.to_string()))?;
    let team = req["team"].as_str().unwrap_or_default();
    crate::check_name("team", team).map_err(|e| Invalid(e.to_string()))?;
    let id = req["lens"].as_str().unwrap_or_default();
    if !lens_id(id) {
        return Err(Invalid(format!("lens: {id:?} is no lens id")).into());
    }
    let version = req["version"]
        .as_u64()
        .filter(|v| *v > 0 && *v <= u32::MAX as u64)
        .ok_or_else(|| Invalid("version: the team's schema version, a number".into()))?
        as u32;
    let dry_run = req["dry_run"].as_bool() != Some(false);
    let scope = Scope::org(org).map_err(|e| Invalid(e.to_string()))?;
    if !cell::mine(&scope) {
        return Err(Refused(format!("org {org} is another cell's")).into());
    }
    // The org's extraction and its lenses take this turn: no lens round reads the lens while its reads are copied.
    let Some(_turn) = crate::extract::try_turn(&scope) else {
        return Err(Refused(format!(
            "org {org}'s extraction or lenses are reading: ask again in a minute"
        ))
        .into());
    };
    // The holder's commits go through its fence, as its background writing does; any other server's through its
    // store, as a request's writes do.
    let writer = state.writer.holds();
    let store = if writer {
        state.writing_store()
    } else {
        state.store.read().unwrap().clone()
    };
    let dir = Directory::fresh(&store).await?;
    let o = dir
        .orgs
        .get(org)
        .ok_or_else(|| Invalid(format!("no org {org}")))?;
    if !o.teams.contains_key(team) {
        return Err(Invalid(format!("{org} has no team {team}")).into());
    }
    let set = o
        .team_settings
        .get(team)
        .and_then(|s| s.lenses.as_ref())
        .ok_or_else(|| Refused(format!("team {org}/{team} has no lens settings")))?;
    if set.version != version {
        return Err(Refused(format!(
            "team {org}/{team} reads at schema version {}, not {version}",
            set.version
        ))
        .into());
    }
    let paused = set.lenses.is_empty();
    if !dry_run && !writer && !paused {
        return Err(Refused(format!(
            "team {org}/{team}'s lenses are running, and they run on the server holding the writer lease, not this \
             one: pause them (an empty lens list), adopt, then set them back"
        ))
        .into());
    }
    let Some(lens) = set.lenses.iter().find(|l| l.id == id).cloned().or_else(|| {
        paused.then(|| crate::people::directory::Lens {
            id: id.to_string(),
            name: String::new(),
            connector: String::new(),
            goals: String::new(),
            fact_types: vec![],
            filter: String::new(),
        })
    }) else {
        return Err(Refused(format!("team {org}/{team} has no lens {id}")).into());
    };
    let others: Vec<&String> = o
        .team_settings
        .iter()
        .filter(|(t, s)| {
            *t != team
                && s.lenses
                    .as_ref()
                    .is_some_and(|l| l.lenses.iter().any(|l| l.id == id))
        })
        .map(|(t, _)| t)
        .collect();
    if !others.is_empty() {
        return Err(Refused(format!(
            "lens {id} is also team {others:?}'s: lens:{id}@v{version} was every team's, so it is none's alone"
        ))
        .into());
    }
    let old = format!("{}{id}@v{version}", crate::LENS_ACTOR);
    let new = crate::extract::goals::lens::key(team, &lens, version);

    // Every row under both keys, read as `Store::extracted` reads them: on main, committed. Read as the tables are
    // now, not as this server last held them: the lens loop's decisions are the lease holder's, written elsewhere.
    let ns = scope.namespace();
    store.reload(&ns, crate::EXTRACTIONS).await?;
    let vis = store.fresh_visibility(&scope, crate::MAIN).await?;
    let rows = store.side_rows(&ns, crate::EXTRACTIONS).await?;
    let mut have: HashSet<String> = HashSet::new();
    let mut from: Vec<(String, String, i64)> = vec![];
    for b in rows.iter() {
        let (commit, ep, by) = (
            crate::string_column(b, "commit_id"),
            crate::string_column(b, "episode_id"),
            crate::string_column(b, "extractor"),
        );
        let facts = crate::longs(b, "facts");
        for (i, f) in facts.iter().enumerate() {
            let by = by.value(i);
            if !vis.committed.contains(commit.value(i)) {
                continue;
            }
            if suffix(by, &new).is_some() {
                have.insert(ep.value(i).to_string());
            } else if let Some(s) = suffix(by, &old) {
                from.push((ep.value(i).to_string(), s.to_string(), f.unwrap_or(0)));
            }
        }
    }
    let episodes: HashSet<&str> = from.iter().map(|(e, _, _)| e.as_str()).collect();
    let already = episodes.iter().filter(|e| have.contains(**e)).count();
    let copies: Vec<Extraction> = from
        .iter()
        .filter(|(e, _, _)| !have.contains(e))
        .map(|(e, s, f)| Extraction {
            episode_id: e.clone(),
            extractor: format!("{new}{s}"),
            facts: *f,
            tokens: None,
            usd: None,
        })
        .collect();
    let mut by_key: BTreeMap<String, usize> = BTreeMap::new();
    for c in &copies {
        *by_key.entry(c.extractor.clone()).or_default() += 1;
    }
    let copied_episodes = episodes.len() - already;
    if !dry_run {
        let lens_part = new.strip_prefix(crate::LENS_ACTOR).unwrap_or(&new);
        for chunk in copies.chunks(CHUNK) {
            store
                .commit_lens_extracted(&scope, lens_part, "adopted", &[], chunk, None)
                .await?;
        }
    }
    eprintln!(
        "adopt_lens_reads: {} on {org}/{team} {old} -> {new} (dry run: {dry_run}{}): {} episodes under the old key, {already} decided under the new already, {copied_episodes} adopted in {} rows",
        who.user(),
        if paused { ", lenses paused" } else { "" },
        episodes.len(),
        copies.len()
    );
    Ok(json!({
        "org": org, "team": team, "lens": id, "version": version, "dry_run": dry_run,
        "from": old, "to": new, "paused": paused,
        "episodes": episodes.len(), "already": already,
        "adopted": copied_episodes, "rows": copies.len(), "by_key": by_key,
    }))
}
