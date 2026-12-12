//! Team lenses, live: each team's lenses (`Settings::lenses`) read the org's episodes they haven't decided, a few at a
//! time, into facts in the org's scope tagged for the team (`crate::extract::goals::lens::run`), so an episode that
//! arrives is read by every lens within a round or two of its org extraction. The lenses' keys are those a backfill
//! (`ampup-memory lens-run`) decides under, so a backfilled lens reads only what came in since.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{State, cell};
use crate::Scope;
use crate::extract::Extractor;
use crate::extract::goals::lens;
use crate::people::directory::{Directory, TeamLenses};

/// How often the lenses look for undecided episodes (`AMPUP_MEMORY_LENS_SECS`, 120 s by default). A round that
/// finds nothing still loads the org's episode heads and each lens's decisions, so it isn't run every few seconds.
fn every() -> Duration {
    std::env::var("AMPUP_MEMORY_LENS_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(Duration::from_secs(120), Duration::from_secs)
}

/// How many episodes each lens decides per round at most (`AMPUP_MEMORY_LENS_EPISODES`, 50 by default): a lens with
/// a backlog takes it a round at a time, holding its org's extraction turn for one lens's batch at a time.
fn per_round() -> usize {
    std::env::var("AMPUP_MEMORY_LENS_EPISODES")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(50)
}

/// The teams of `org` with lenses to run, in name order.
fn teams_with_lenses(dir: &Directory, org: &str) -> Vec<(String, TeamLenses)> {
    let Some(o) = dir.orgs.get(org) else {
        return vec![];
    };
    o.team_settings
        .iter()
        .filter(|(t, _)| o.teams.contains_key(*t))
        .filter_map(|(t, s)| s.lenses.clone().map(|l| (t.clone(), l)))
        .filter(|(_, l)| !l.lenses.is_empty())
        .collect()
}

/// Whether the server said once that an org has no note router.
static NO_ROUTER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(super) async fn run_every(st: Arc<State>, ex: Extractor) {
    let (every, per_round) = (every(), per_round());
    loop {
        tokio::time::sleep(every).await;
        if !st.writer.holds() {
            continue;
        }
        // Named in a memory jump's line while it runs ([`crate::running`]).
        let _round = crate::running::running("lenses round");
        let store = st.writing_store();
        let dir = match Directory::load(&store).await {
            Ok(d) => d,
            Err(e) => {
                eprintln!("lenses: the directory didn't load: {e:#}");
                continue;
            }
        };
        let now = crate::now_micros();
        let orgs: Vec<String> = dir.orgs.keys().cloned().collect();
        'orgs: for org_name in orgs {
            let teams = teams_with_lenses(&dir, &org_name);
            // The orgs the extraction walk reads (`ScopeWalk`): not one being deleted or an expired workspace.
            let ws = crate::workspace::spec_of(&dir, &org_name);
            if teams.is_empty()
                || dir.purging.contains(&org_name)
                || ws.as_ref().is_some_and(|w| w.expired(now))
                || (st.fixed() && ws.is_none())
            {
                continue;
            }
            let Ok(org) = Scope::org(&org_name) else {
                continue;
            };
            if !cell::mine(&org) {
                continue;
            }
            // Notes pinned to no team go to the lenses of the team the router names ([`lens::Router`]); with no
            // router (no decisions model on extraction's route), every notes lens reads every note, as before.
            let router = match lens::Router::for_org(&dir, &org_name) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("ERROR lenses of org:{org_name}: the note router: {e:#}");
                    None
                }
            };
            if router.is_none() && !NO_ROUTER.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!(
                    "lenses: no note router for org:{org_name} (no decisions model on extraction's route): every \
                     notes lens reads every note"
                );
            }
            for (team, set) in teams {
                let schema = match lens::pinned(&set.schema, set.version) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("ERROR lenses of team:{org_name}/{team} don't run: {e:#}");
                        continue;
                    }
                };
                // The team's extraction model, else its org's, where the operator chose one.
                let ex = match Scope::team(&org_name, &team)
                    .ok()
                    .and_then(|t| dir.model(&t, |s| s.extract_model.as_ref()))
                {
                    Some(m) => ex.with_model(&m),
                    None => ex.clone(),
                };
                let opts = lens::RunOpts {
                    max_episodes: per_round,
                    ..Default::default()
                };
                let mut earlier: Vec<String> = vec![];
                for l in &set.lenses {
                    // Asked before each lens: the lease lost (another server writes now), or the org past its model
                    // allowance or expiry (`crate::limits`), and its lenses wait as its extraction does.
                    if !st.writer.holds() {
                        break 'orgs;
                    }
                    if crate::limits::paused(Some(&org_name)) {
                        continue 'orgs;
                    }
                    // The org's own extraction is reading it: this lens comes back next round. Held for one
                    // lens's batch only, so the org's new episodes wait no longer than that.
                    let Some(_turn) = crate::extract::try_turn(&org) else {
                        continue 'orgs;
                    };
                    let ready =
                        match lens::Ready::new(&team, l.clone(), schema.clone(), set.version) {
                            Ok(r) => r,
                            Err(e) => {
                                eprintln!(
                                    "ERROR lens {} of team:{org_name}/{team} doesn't run: {e:#}",
                                    l.id
                                );
                                continue;
                            }
                        };
                    let t0 = Instant::now();
                    // No relevance judge: every episode a lens selects is read (its bar wasn't met, so none is judged).
                    let run = lens::run(
                        &store,
                        &org,
                        &team,
                        &ready,
                        &earlier,
                        &ex,
                        None,
                        router.as_ref(),
                        &opts,
                    );
                    match crate::log_org::with(Some(&org_name), run).await {
                        Ok(r) => {
                            if r.read
                                + r.failed
                                + r.read_by_earlier_lens
                                + r.routed_away
                                + r.unrouted
                                > 0
                                || r.stopped.is_some()
                            {
                                eprintln!(
                                    "lens {} of team:{org_name}/{team}: {} read, {} facts, {} failed, {} read by an earlier lens, notes {} routed here, {} away, {} unanswered{}, context: {}, in {:.1} s",
                                    ready.key,
                                    r.read,
                                    r.facts,
                                    r.failed,
                                    r.read_by_earlier_lens,
                                    r.routed_here,
                                    r.routed_away,
                                    r.unrouted,
                                    r.stopped
                                        .as_deref()
                                        .map(|s| format!(", stopped: {s}"))
                                        .unwrap_or_default(),
                                    r.context,
                                    t0.elapsed().as_secs_f64()
                                );
                            }
                        }
                        Err(e) => eprintln!(
                            "ERROR lens {} of team:{org_name}/{team} failed: {e:#}",
                            ready.key
                        ),
                    }
                    earlier.push(ready.key.clone());
                }
            }
        }
    }
}
