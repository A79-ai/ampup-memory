//! A team lens: a standing extraction from the org's episodes into one team. A lens names a connector and the team's
//! goals; it reads the org episodes its connector selects with the team's schema, and its facts live in the org scope
//! tagged `lens-<team>` ([`crate::lens_tag`]). The fact types and filter saved with it are kept in the directory;
//! nothing here reads them.
//!
//! This holds what selects a lens's episodes, the contract it reads them under, and the run that reads them
//! ([`run`]).

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, bail};

use std::collections::HashMap;
use std::sync::Arc;

use futures::StreamExt;
use memstore_core::genai_trace::{Prompt, with_prompt};

use super::{Contract, Listing, Offer, OfferKey, PARALLEL, schema_contract, statements};
use crate::episode_types;
use crate::extract::Extractor;
use crate::people::directory::Directory;
use crate::query::schema::{self, Schema};
use crate::{Episode, Extraction, FAILED_TRY, Fact, MAIN, Scope, Store};

pub use crate::people::directory::Lens;

pub use crate::people::directory::lens_prefixes as prefixes;

/// The key a lens's reads are recorded under in the org's `extractions`: the lens and the version of the team's
/// schema it reads with, so a new schema version is a new key (read again only through a backfill, as the schema's
/// own versions are). The team is in it: two teams' lenses with one id each decide for themselves. Decisions
/// recorded before the team was in it (`lens:<id>@v<n>`) are every team's at once, so they count for none: a lens
/// that ran then reads its backlog once more.
pub fn key(team: &str, lens: &Lens, schema_version: u32) -> String {
    format!("lens:{team}/{}@v{schema_version}", lens.id)
}

/// A lens made ready to read: what selects its episodes and the contract it reads them under.
pub struct Ready {
    pub lens: Lens,
    pub key: String,
    pub prefixes: &'static [&'static str],
    /// The team schema's contract, its statement carrying the lens's goals.
    pub contract: Contract,
    pub schema: Schema,
}

impl Ready {
    /// `team`'s `lens` with the team's schema (`schema`, the `version`-th set on the team): refused when the schema extracts
    /// nothing or the connector is one no source prefix is known for.
    pub fn new(team: &str, lens: Lens, schema: Schema, version: u32) -> Result<Self> {
        let prefixes = prefixes(&lens.connector).with_context(|| {
            format!(
                "lens {} ({}): no source prefixes are known for connector {:?}",
                lens.id, lens.name, lens.connector
            )
        })?;
        let Some(mut contract) = schema_contract(&schema, version) else {
            bail!(
                "lens {} ({}): schema {} has no `extract` section, so it reads nothing",
                lens.id,
                lens.name,
                schema.name
            );
        };
        // A notes lens reads the notes its connector names whatever sources the team schema lists: a team's schema
        // is written for its connectors' records, and a note pinned to no team reaches the lens only through the
        // note router ([`Router`]). The lens's key is unchanged, so no backlog it decided is read again.
        let notes = &mut contract.sources.prefixes;
        if lens.connector == "mcp"
            && !notes.is_empty()
            && !notes.iter().any(|p| "mcp:".starts_with(p.as_str()))
        {
            notes.push("mcp:".to_string());
        }
        let goals = lens.goals.trim();
        if !goals.is_empty() {
            contract.statement = format!("{}. For this team: {}", contract.statement, goals);
        }
        Ok(Self {
            key: key(team, &lens, version),
            lens,
            prefixes,
            contract,
            schema,
        })
    }

    /// Whether the lens reads `ep`: its connector names it, the team schema's sources hold it, and it is a kind
    /// extraction reads: what [`run`] reads.
    pub fn selects(&self, org: &Scope, ep: &Episode) -> bool {
        self.connector_names(ep)
            && self.contract.claims(ep)
            && crate::extract::typed(org, ep)
            && episode_types::of(ep).is_some()
    }

    /// Whether the lens's connector names the episode's source.
    fn connector_names(&self, ep: &Episode) -> bool {
        self.prefixes.iter().any(|p| ep.source.starts_with(p))
    }
}

/// What a lens run decided.
#[derive(Debug, Default)]
pub struct LensRun {
    /// Episodes the model read, and the facts it wrote of them.
    pub read: usize,
    pub facts: usize,
    /// Decided without a model: an episode an earlier lens of the team decided (a team reads an episode once).
    pub read_by_earlier_lens: usize,
    pub failed: usize,
    /// The org and team context its prompts carried ([`Extractor::context_said`]), for its log line.
    pub context: String,
    /// The note router ([`Router`]): notes it routed to this team (or several), those it routed
    /// elsewhere or was unsure of (recorded under [`Router::skip_key`]), and those it gave no answer for (left
    /// undecided).
    pub routed_here: usize,
    pub routed_away: usize,
    pub unrouted: usize,
    /// Why it stopped before deciding every selected episode, if it did.
    pub stopped: Option<String>,
}

/// What one offer of a batch writes: the offer, the facts it kept, and the episodes it read.
type OfferWrites = (Arc<Offer>, Vec<Fact>, Vec<Extraction>);

/// How much of a note's text the router reads: its head.
const NOTE_CHARS: usize = 16_000;

/// What the router asks of a note: which of the org's teams keeps it. Followed by the teams' names.
const ROUTE: &str = "The input is a note someone in an organization saved while working with an AI agent. \
    Which team's shared memory does the note belong in?";
/// The router's two answers that name no single team.
const SEVERAL: &str = "several";
const NONE: &str = "none";
const SEVERAL_WHEN: &str = "Genuinely needed by more than one of the teams.";
const NONE_WHEN: &str = "A personal preference, a writing or working style for an AI assistant, or something no \
    team keeps track of.";

/// How sure the router must be of a team for that team's lenses to read a note. Set on 200 staging notes extraction
/// reads, labelled by two models and checked by hand: asked as [`Router::route`] asks, Jev decided 78% of them at
/// this bar, 88% rightly, and sent none to the other team; at 0.9 it decided 69%, 91% rightly.
pub const ROUTED_AT: f64 = 0.8;

/// Between a lens's key and the router's version in the key a note routed away is recorded under
/// ([`Router::skip_key`]).
pub const ROUTED_AWAY: &str = "~route:";

/// Whether `ep` is a note someone saved through the MCP tools (`mcp:`): what the router routes. A note saved through
/// a team's own MCP URL is in that team's scope, so every one an org lens sees was pinned to no team.
pub fn routed(ep: &Episode) -> bool {
    ep.source.starts_with("mcp:")
}

/// What a team keeps, for the router: its lenses' goals (each once) and its schema's description.
pub fn describe(lenses: &[Lens], schema: &Schema) -> String {
    let mut seen = HashSet::new();
    let mut parts: Vec<&str> = lenses
        .iter()
        .map(|l| l.goals.trim())
        .filter(|g| !g.is_empty() && seen.insert(*g))
        .collect();
    parts.push(schema.description.trim());
    parts.retain(|p| !p.is_empty());
    parts.join(" ")
}

/// The note router: a decisions model asked, per note no team was pinned to, which of the org's teams keeps it, so
/// a team's lenses read only the notes routed to it (or to several teams). Its version names the question, the
/// teams as described, the bar and the model, so a note routed away is asked again once any of them changes.
pub struct Router {
    decider: crate::decide::Decider,
    /// Each team with lenses, in name order, and what it keeps ([`describe`]).
    teams: Vec<(String, String)>,
    version: String,
}

impl Router {
    /// None where no team has lenses, or a team is named like an answer that names none.
    pub fn new(decider: crate::decide::Decider, teams: Vec<(String, String)>) -> Option<Self> {
        use std::hash::{Hash, Hasher};
        if teams.is_empty() || teams.iter().any(|(t, _)| t == SEVERAL || t == NONE) {
            return None;
        }
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (
            ROUTE,
            SEVERAL_WHEN,
            NONE_WHEN,
            &teams,
            ROUTED_AT.to_bits(),
            NOTE_CHARS,
            decider.model(),
        )
            .hash(&mut h);
        let version = format!("r1-{:08x}", h.finish() as u32);
        Some(Router {
            decider,
            teams,
            version,
        })
    }

    /// The router for `org`'s teams with lenses, on the route extraction takes (a person's notes go nowhere
    /// extraction doesn't send them); None where there is no decisions model there or no team has lenses.
    pub fn for_org(dir: &crate::people::directory::Directory, org: &str) -> Result<Option<Self>> {
        let Some(o) = dir.orgs.get(org) else {
            return Ok(None);
        };
        let mut teams = vec![];
        for (t, s) in &o.team_settings {
            let Some(set) = s.lenses.as_ref().filter(|l| !l.lenses.is_empty()) else {
                continue;
            };
            if !o.teams.contains_key(t) {
                continue;
            }
            let schema = pinned(&set.schema, set.version)?;
            teams.push((t.clone(), describe(&set.lenses, &schema)));
        }
        if teams.is_empty() {
            return Ok(None);
        }
        Ok(crate::decide::Decider::on_extraction_route()?.and_then(|d| Self::new(d, teams)))
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// The key this router records the notes it routed away from `key`'s lens under.
    pub fn skip_key(&self, key: &str) -> String {
        format!("{key}{ROUTED_AWAY}{}", self.version)
    }

    /// Whether `team`'s lenses read a note the router answered `a` for: routed to it, or to several teams.
    pub fn reads(team: &str, a: &crate::decide::Answer) -> bool {
        a.chose(team, ROUTED_AT) || a.chose(SEVERAL, ROUTED_AT)
    }

    /// The router's answer for each of `notes` (a note's text); `None` where the model gave none or its request
    /// failed: such a note stays undecided, never routed away.
    pub async fn route(&self, lens: &str, notes: &[String]) -> Vec<Option<crate::decide::Answer>> {
        let names: Vec<&str> = self.teams.iter().map(|(t, _)| t.as_str()).collect();
        let question = format!("{ROUTE} The organization's teams: {}.", names.join(", "));
        let mut options: Vec<(String, String)> = self.teams.clone();
        if self.teams.len() > 1 {
            options.push((SEVERAL.into(), SEVERAL_WHEN.into()));
        }
        options.push((NONE.into(), NONE_WHEN.into()));
        let items: Vec<(usize, String)> = notes.iter().cloned().enumerate().collect();
        futures::stream::iter(items)
            .map(|(i, text): (usize, String)| {
                let (question, options) = (question.clone(), options.clone());
                async move {
                    let mut t = text.as_str();
                    if let Some((at, _)) = t.char_indices().nth(NOTE_CHARS) {
                        t = &t[..at];
                    }
                    let asked = vec![(
                        "team".to_string(),
                        crate::decide::Question::Choice(question, options),
                    )];
                    // The question is ROUTE and the teams, its options the teams: its fixed text is ROUTE and the
                    // fixed options.
                    let template =
                        Prompt::of("decide.lens_route", &[ROUTE, SEVERAL_WHEN, NONE_WHEN]);
                    let t = serde_json::json!(t);
                    let a = match with_prompt(template, self.decider.decide(&t, asked)).await {
                        Ok(mut a) => a.remove("team"),
                        Err(e) => {
                            eprintln!("lens {lens}: the note router failed: {e:#}");
                            None
                        }
                    };
                    (i, a)
                }
            })
            .buffer_unordered(*PARALLEL)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .fold(vec![None; notes.len()], |mut out, (i, a)| {
                out[i] = a;
                out
            })
    }
}

/// Built-in schema `name` at `version`: the current one, or one shipped before (`schemas/past/`). A team's lenses
/// stay at the version they were set at, so a newer built-in doesn't re-read their backlog on its own.
pub fn pinned(name: &str, version: u32) -> Result<Schema> {
    schema::builtin_at(name, version)
}

/// Reads with `ready` the org episodes it selects that it hasn't decided, newest first, a batch at a time, and
/// commits each batch's facts, tagged for `team`, with its decisions under the lens's key ([`Ready::key`]): a run
/// that stops resumes where it stopped, and a second run decides nothing. An episode one of `earlier` (the keys of
/// the team's lenses before this one) decided is recorded as decided without a read. Offered the team's schema laid
/// over the org's, which is also what its facts are checked against at commit: where both declare a predicate, the
/// org's definition stands in both. With `router`, a note ([`routed`]) is read only where the router routes it to `team` or to several
/// teams; one it routes elsewhere, or isn't sure enough of, is recorded under its skip key, one it gives no answer
/// for stays undecided.
///
/// The team is the one the directory has when the run starts: a team the org doesn't have is refused, and a team
/// purged while the run read (made again since or not) takes what the run wrote for it ([`settle`]).
#[allow(clippy::too_many_arguments)]
pub async fn run(
    store: &Store,
    org: &Scope,
    team: &str,
    ready: &Ready,
    earlier: &[String],
    ex: &Extractor,
    router: Option<&Router>,
    max_episodes: usize,
) -> Result<LensRun> {
    let made = team_made(store, org, team).await?;
    anyhow::ensure!(
        made.is_some(),
        "{org} has no team {team}: a lens reads for a team it has"
    );
    let out = read_batches(store, org, team, ready, earlier, ex, router, max_episodes).await;
    // Only a run that may have written a fact asks again: one that stopped partway may have, too.
    if out.as_ref().map_or(true, |r| r.facts > 0) {
        settle(store, org, team, made).await?;
    }
    out
}

/// When team `team` of `org` was made, as the directory says now; none where the org has no such team. A team
/// purged and made again under its name was made later.
pub async fn team_made(store: &Store, org: &Scope, team: &str) -> Result<Option<i64>> {
    let dir = Directory::fresh(store).await?;
    Ok(org
        .org_name()
        .and_then(|o| dir.orgs.get(o))
        .filter(|o| o.teams.contains_key(team))
        .map(|o| o.team_made_at.get(team).copied().unwrap_or(0)))
}

/// After a lens of `team` wrote into `org` in a run that started when the team was the one made at `made`: where
/// it no longer is (purged meanwhile: gone, or another team under its name), every fact tagged for the team is
/// retracted ([`Store::retract_lens`]), as its purge retracted those written before it. The purge takes the team
/// from the directory before it retracts, so a lens's write lands before the purge's retraction or is seen here.
/// A team made again has had no lens of its own run yet where one server runs the lenses in turn, so nothing of
/// the new team's goes. Returns how many facts were retracted.
pub async fn settle(store: &Store, org: &Scope, team: &str, made: Option<i64>) -> Result<usize> {
    if made.is_some() && team_made(store, org, team).await? == made {
        return Ok(0);
    }
    store.retract_lens(org, team, "purge_team").await
}

#[allow(clippy::too_many_arguments)]
async fn read_batches(
    store: &Store,
    org: &Scope,
    team: &str,
    ready: &Ready,
    earlier: &[String],
    ex: &Extractor,
    router: Option<&Router>,
    max_episodes: usize,
) -> Result<LensRun> {
    let tag = crate::lens_tag(team)
        .with_context(|| format!("team {team:?}: its lens tag would be no valid tag"))?;
    anyhow::ensure!(
        org.team_name().is_none(),
        "{org} is a team: a lens reads its org's scope"
    );
    // Read for the team: its org's context and its own ([`crate::context`]).
    let ex = &match org.org_name().map(|o| crate::Scope::team(o, team)) {
        Some(Ok(t)) => crate::context::onto(store, &t, ex).await,
        _ => crate::context::onto(store, org, ex).await,
    };
    let org_schema = store.schema(org, MAIN).await?;
    let base = schema::overlay(org_schema.as_deref(), &ready.schema)
        .with_context(|| format!("team schema {} on the org's", ready.schema.name))?;
    let mut out = LensRun {
        context: ex.context_said().to_string(),
        ..Default::default()
    };
    let mut decided: HashSet<String> = store.extracted(org, &ready.key).await?;
    let route_key = router.map(|r| r.skip_key(&ready.key));
    if let Some(k) = &route_key {
        decided.extend(store.extracted(org, k).await?);
    }
    let mut taken: HashSet<String> = HashSet::new();
    for k in earlier.iter().filter(|k| **k != ready.key) {
        taken.extend(store.extracted(org, k).await?);
    }
    let heads = store.current_episodes(org).await?;
    let mut todo: Vec<&Episode> = heads
        .values()
        .filter(|ep| !decided.contains(&ep.episode_id) && ready.selects(org, ep))
        .collect();
    todo.sort_by(|a, b| (b.occurred_at, &b.episode_id).cmp(&(a.occurred_at, &a.episode_id)));
    let total = todo.len();
    todo.truncate(max_episodes);
    let mut offers: HashMap<OfferKey, Arc<Offer>> = HashMap::new();
    for batch in todo.chunks((*PARALLEL * 4).max(1)) {
        // Owners are read at each batch: one set after is refused at commit, and the run stops.
        let owned: HashSet<String> = store
            .entity_owners(org)
            .await?
            .into_iter()
            .map(|o| o.entity)
            .collect();
        let mut reads: Vec<Extraction> = vec![];
        let mut jobs: Vec<(Episode, Arc<Offer>)> = vec![];
        let mut down: Option<String> = None;
        let decide = |id: &str, facts: i64| Extraction {
            episode_id: id.to_string(),
            extractor: ready.key.clone(),
            facts,
            tokens: None,
            usd: None,
        };
        let wanted: Vec<&Episode> = batch
            .iter()
            .copied()
            .filter(|ep| {
                if taken.contains(&ep.episode_id) {
                    out.read_by_earlier_lens += 1;
                    reads.push(decide(&ep.episode_id, 0));
                    false
                } else {
                    true
                }
            })
            .collect();
        let bodies = store
            .episode_bodies(org, wanted.iter().map(|e| e.episode_id.clone()).collect())
            .await?;
        for head in wanted {
            let Some(body) = bodies.get(&head.episode_id) else {
                out.failed += 1;
                reads.push(decide(&head.episode_id, FAILED_TRY));
                continue;
            };
            let ep = Episode {
                body: body.clone(),
                ..head.clone()
            };
            let Some(kind) = episode_types::of(&ep) else {
                continue;
            };
            let k = (kind.name(), statements(ready.contract.style.as_ref(), &ep));
            let offer = match offers.get(&k) {
                Some(o) => o.clone(),
                None => {
                    let o = Arc::new(Offer::new(ex, &base, &ready.contract, kind, k.1)?);
                    offers.insert(k, o.clone());
                    o
                }
            };
            // A kind no model reads (a CRM record): the engine's facts of it are the org's already.
            if !offer.kind.uses_model() {
                reads.push(decide(&ep.episode_id, 0));
                continue;
            }
            jobs.push((ep, offer));
        }
        // The note router, for notes no team was pinned to: this team's lenses read only those routed here.
        let mut routed_away: Vec<Extraction> = vec![];
        if let Some(r) = router {
            let (notes, rest): (Vec<_>, Vec<_>) = jobs.into_iter().partition(|(ep, _)| routed(ep));
            jobs = rest;
            let texts: Vec<String> = notes
                .iter()
                .map(|(ep, _)| String::from_utf8_lossy(&ep.body).into_owned())
                .collect();
            let answers = r.route(&ready.lens.id, &texts).await;
            let none = !answers.is_empty() && answers.iter().all(Option::is_none);
            for ((ep, o), a) in notes.into_iter().zip(answers) {
                match a {
                    Some(a) if Router::reads(team, &a) => {
                        out.routed_here += 1;
                        jobs.push((ep, o));
                    }
                    Some(_) => {
                        out.routed_away += 1;
                        routed_away.push(Extraction {
                            extractor: route_key.clone().unwrap(),
                            ..decide(&ep.episode_id, 0)
                        });
                    }
                    None => out.unrouted += 1,
                }
            }
            if none {
                down = Some(
                    "the note router (a decisions model) gave no answer for a whole batch"
                        .to_string(),
                );
            }
        }
        let listing = Listing::for_offers(store, org, MAIN, jobs.iter().map(|(_, o)| &**o)).await;
        let listing = listing.as_ref();
        let results: Vec<(Episode, Arc<Offer>, Result<super::Found>)> = futures::stream::iter(jobs)
            .map(|(ep, o)| async move {
                let r = ex.extract_offer(&o, &ep, listing);
                let r = crate::rounds::tried("lenses", &ep.episode_id, r).await;
                (ep, o, r)
            })
            .buffer_unordered(ex.parallel(*PARALLEL))
            .collect()
            .await;
        // Per offer (an episode type), as each is checked against what it offered.
        let mut by_offer: BTreeMap<String, OfferWrites> = BTreeMap::new();
        for (ep, o, r) in results {
            match r {
                Ok(found) => {
                    let engine: HashSet<&str> =
                        o.kind.engine_predicates().iter().copied().collect();
                    let mut facts = vec![];
                    for mut f in found.facts {
                        // Left out: what the engine writes from the episode's own fields (the org holds them
                        // already), and what is about an entity someone owns (a lens's write is never held for an
                        // owner's review).
                        if engine.contains(f.predicate.as_str())
                            || owned.contains(f.entity.as_str())
                        {
                            continue;
                        }
                        f.tags = f
                            .tags
                            .iter()
                            .cloned()
                            .chain([tag.as_str().into()])
                            .collect();
                        facts.push(f);
                    }
                    out.read += 1;
                    out.facts += facts.len();
                    let e = by_offer
                        .entry(o.actor.clone())
                        .or_insert_with(|| (o.clone(), vec![], vec![]));
                    e.2.push(Extraction {
                        tokens: found.tokens,
                        usd: found.usd,
                        ..decide(&ep.episode_id, facts.len() as i64)
                    });
                    e.1.extend(facts);
                }
                Err(e) if super::super::costs_a_try(&e) => {
                    eprintln!("lens {} on {}: {e:#}", ready.lens.id, ep.episode_id);
                    out.failed += 1;
                    reads.push(decide(&ep.episode_id, FAILED_TRY));
                }
                Err(e) => {
                    eprintln!("lens {} on {}: {e:#}", ready.lens.id, ep.episode_id);
                    down = Some(format!("the model's API is unavailable: {e:#}"));
                }
            }
        }
        let lens = ready
            .key
            .strip_prefix(crate::LENS_ACTOR)
            .unwrap_or(&ready.key);
        for (actor, (offer, facts, read)) in by_offer {
            store
                .commit_lens_extracted(org, lens, &actor, &facts, &read, Some(&offer.checked))
                .await?;
            decided.extend(read.into_iter().map(|r| r.episode_id));
        }
        if !reads.is_empty() {
            store
                .commit_lens_extracted(org, lens, "decided", &[], &reads, None)
                .await?;
        }
        if !routed_away.is_empty() {
            store
                .commit_lens_extracted(org, lens, "routed", &[], &routed_away, None)
                .await?;
        }
        if let Some(why) = down {
            out.stopped = Some(why);
            break;
        }
    }
    if out.stopped.is_none() && total > max_episodes {
        out.stopped = Some(format!("{max_episodes} of {total} decided"));
    }
    Ok(out)
}
