//! A team lens: a standing extraction from the org's episodes into one team (docs/PLAN_TEAM_LENSES.md). A lens names
//! a connector, the team's goals, the fact types it wants and a filter; it reads the org episodes its connector
//! selects with the team's schema, and its facts live in the org scope tagged `lens-<team>` ([`crate::lens_tag`]).
//!
//! This holds what selects a lens's episodes and the contract it reads them under, and [`dry_run`], which counts
//! what a lens would read without reading or writing anything. Writing is not here yet.

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use std::collections::HashMap;
use std::sync::Arc;

use futures::StreamExt;

use super::{
    Contract, Listing, Offer, PARALLEL, REPLY_TOKENS_GUESS, Refused, prepare, schema_contract,
};
use crate::episode_types;
use crate::extract::Extractor;
use crate::query::schema::{self, Schema};
use crate::{Episode, Extraction, FAILED_TRY, Fact, MAIN, Scope, Store};

/// A lens as the console keeps it (`POST /orgs/:org/teams/:team/lenses`). A lens never changes once saved: an edit
/// is a new lens, so its id names what it asks.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Lens {
    pub id: String,
    pub name: String,
    pub connector: String,
    #[serde(default)]
    pub goals: String,
    #[serde(default)]
    pub fact_types: Vec<String>,
    #[serde(default)]
    pub filter: String,
}

/// The source prefixes a connector's episodes are filed under. A connector not named here selects nothing, and the
/// dry run says so rather than guessing.
pub fn prefixes(connector: &str) -> Option<&'static [&'static str]> {
    Some(match connector {
        "crm" => &[
            "hubspot:",
            "salesforce:",
            "dynamicsCRM:",
            "crm:",
            "email:hubspot:",
        ],
        "ampup" => &["ampup:"],
        "email" => &["email:", "gmail:", "outlook:"],
        "slack" => &["slack:"],
        "github" => &["github:", "git:"],
        "linear" => &["linear:"],
        "calendar" => &["calendar:"],
        "calls" => &["gong:", "fireflies:", "fathom:", "granola:", "zoom:"],
        "mcp" => &["mcp:"],
        _ => return None,
    })
}

/// The key a lens's reads are recorded under in the org's `extractions`: the lens and the version of the team's
/// schema it reads with, so a new schema version is a new key (read again only through a backfill, as the schema's
/// own versions are).
pub fn key(lens: &Lens, schema_version: u32) -> String {
    format!("lens:{}@v{schema_version}", lens.id)
}

/// One term of a lens's `filter`: `<what>:<pattern>`, `*` matching any run of characters.
#[derive(Clone, Debug, PartialEq)]
enum Term {
    /// The episode is about an id of this type matching the pattern (`repo:acme/*`, `deal:*`, `channel:sales-*`).
    About(String, String),
    /// The episode's source matches the pattern (`source:slack:acme:thread:*`).
    Source(String),
}

/// The filter's terms the dry run can check from an episode's head, and those it can't (they need the body, such
/// as `external:yes`, and are left to the relevance judgement).
fn terms(filter: &str) -> (Vec<Term>, Vec<String>) {
    let (mut known, mut left) = (vec![], vec![]);
    for t in filter.split_whitespace() {
        match t.split_once(':') {
            Some(("source", p)) if !p.is_empty() => known.push(Term::Source(p.to_string())),
            Some(("external", _)) | None => left.push(t.to_string()),
            Some((ty, p)) if !p.is_empty() => known.push(Term::About(
                ty.to_string(),
                p.trim_start_matches('#').to_string(),
            )),
            _ => left.push(t.to_string()),
        }
    }
    (known, left)
}

/// Whether `text` matches `pattern`, where `*` matches any run of characters (none included).
fn glob(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !text.starts_with(first) || text.len() < first.len() + last.len() || !text.ends_with(last) {
        return false;
    }
    let mut rest = &text[first.len()..text.len() - last.len()];
    for p in &parts[1..parts.len() - 1] {
        match rest.find(p) {
            Some(i) => rest = &rest[i + p.len()..],
            None => return false,
        }
    }
    true
}

impl Term {
    fn keeps(&self, ep: &Episode) -> bool {
        match self {
            Term::Source(p) => glob(p, &ep.source),
            Term::About(ty, p) => ep.about.iter().any(|id| {
                id.split_once(':')
                    .is_some_and(|(t, rest)| t == ty && glob(p, rest.trim_start_matches('#')))
            }),
        }
    }
}

/// A lens made ready to read: what selects its episodes and the contract it reads them under.
pub struct Ready {
    pub lens: Lens,
    pub key: String,
    pub prefixes: &'static [&'static str],
    /// The team schema's contract, its statement carrying the lens's goals.
    pub contract: Contract,
    pub schema: Schema,
    /// The fact types the lens asked for that the team schema has, and those it doesn't (dropped).
    pub types: Vec<String>,
    pub dropped: Vec<String>,
    filter: Vec<Term>,
    /// Filter terms only the body can answer: left to the relevance judgement.
    pub unchecked: Vec<String>,
}

impl Ready {
    /// `lens` with the team's schema (`schema`, the `version`-th set on the team): refused when the schema extracts
    /// nothing or the connector is one no source prefix is known for.
    pub fn new(lens: Lens, schema: Schema, version: u32) -> Result<Self> {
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
        let goals = lens.goals.trim();
        if !goals.is_empty() {
            contract.statement = format!("{}. For this team: {}", contract.statement, goals);
        }
        let (types, dropped) = if lens.fact_types.is_empty() {
            (schema.types.keys().cloned().collect(), vec![])
        } else {
            lens.fact_types
                .iter()
                .cloned()
                .partition(|t| schema.types.contains_key(t))
        };
        let (filter, unchecked) = terms(&lens.filter);
        Ok(Self {
            key: key(&lens, version),
            lens,
            prefixes,
            contract,
            schema,
            types,
            dropped,
            filter,
            unchecked,
        })
    }

    /// Whether the lens reads `ep`: its connector names it, the team schema's sources hold it, and it is a kind
    /// extraction reads. What the dry run counts as selected, and what [`run`] reads.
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

    /// Whether the filter keeps the episode from its head alone: any checkable term does. None to check: none kept
    /// (all go to the relevance judgement).
    fn filter_keeps(&self, ep: &Episode) -> bool {
        self.filter.iter().any(|t| t.keeps(ep))
    }
}

/// What a lens would read over the org's episodes as they stand. Every org episode is counted (heads only, no
/// bodies), so the counts are complete; tokens and dollars are estimated from a sample of bodies.
#[derive(Debug, Default, Serialize)]
pub struct DryRun {
    pub lens: String,
    pub name: String,
    pub connector: String,
    pub key: String,
    pub schema: String,
    pub schema_version: u32,
    /// Every committed, unretracted episode in the org scope.
    pub org_episodes: usize,
    /// Those the connector's prefixes name.
    pub by_connector: usize,
    /// Of those, ones the team schema's `extract.sources` leaves out.
    pub outside_schema_sources: usize,
    /// Of those left, ones no extraction reads (traces, transcripts, coding sessions' notes, imported skills).
    pub never_read: usize,
    /// What the lens reads: named by the connector, in the schema's sources, a kind extraction reads.
    pub selected: usize,
    /// Of `selected`, those with a decision under the lens's key already (read, skipped or failed).
    pub decided: usize,
    /// Of the undecided, those the filter's terms keep from the episode's head.
    pub kept_by_filter: usize,
    /// The undecided the filter didn't keep: left to the relevance judgement (step 3).
    pub to_judge: usize,
    /// selected == decided + kept_by_filter + to_judge.
    pub sums: bool,
    pub prefixes: Vec<String>,
    /// `selected` by the source's first two segments, largest first.
    pub selected_by_source: Vec<(String, usize)>,
    pub types_offered: usize,
    pub types_dropped: Vec<String>,
    pub filter_unchecked: Vec<String>,
    /// Bodies read to estimate tokens, of those to read.
    pub sampled: usize,
    /// Sampled episodes their type couldn't read (extraction would fail on them too).
    pub sample_unreadable: usize,
    /// Estimated tokens to read every undecided selected episode (an upper bound: the judgement will skip some).
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub usd: Option<f64>,
    /// The episodes selected, for counting those two lenses of one team both select.
    #[serde(skip)]
    pub selected_ids: HashSet<String>,
}

/// The first two `:`-separated segments of a source (`slack:acme`, `hubspot:deal`): how the dry run groups them.
fn family(source: &str) -> String {
    source.splitn(3, ':').take(2).collect::<Vec<_>>().join(":")
}

/// Counts what `lens` would read in `org`, and estimates what reading it costs from `sample` bodies at most. Reads
/// the episodes' heads, the lens key's decisions and the sampled bodies; writes nothing.
pub async fn dry_run(
    store: &Store,
    org: &Scope,
    ready: &Ready,
    ex: &Extractor,
    sample: usize,
    price: Option<(f64, f64)>,
) -> Result<DryRun> {
    let heads = store.current_episodes(org).await?;
    let decided: HashSet<String> = store.extracted(org, &ready.key).await?;
    let mut out = DryRun {
        lens: ready.lens.id.clone(),
        name: ready.lens.name.clone(),
        connector: ready.lens.connector.clone(),
        key: ready.key.clone(),
        schema: ready.schema.name.clone(),
        schema_version: ready.contract.version,
        org_episodes: heads.len(),
        prefixes: ready.prefixes.iter().map(|p| p.to_string()).collect(),
        types_offered: ready.types.len(),
        types_dropped: ready.dropped.clone(),
        filter_unchecked: ready.unchecked.clone(),
        ..Default::default()
    };
    let mut families: BTreeMap<String, usize> = BTreeMap::new();
    let mut to_read: Vec<&Episode> = vec![];
    for ep in heads.values() {
        if !ready.connector_names(ep) {
            continue;
        }
        out.by_connector += 1;
        if !ready.contract.claims(ep) {
            out.outside_schema_sources += 1;
            continue;
        }
        if !crate::extract::typed(org, ep) || episode_types::of(ep).is_none() {
            out.never_read += 1;
            continue;
        }
        out.selected += 1;
        out.selected_ids.insert(ep.episode_id.clone());
        *families.entry(family(&ep.source)).or_default() += 1;
        if decided.contains(&ep.episode_id) {
            out.decided += 1;
        } else {
            if ready.filter_keeps(ep) {
                out.kept_by_filter += 1;
            } else {
                out.to_judge += 1;
            }
            to_read.push(ep);
        }
    }
    out.sums = out.selected == out.decided + out.kept_by_filter + out.to_judge;
    let mut families: Vec<(String, usize)> = families.into_iter().collect();
    families.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out.selected_by_source = families;
    // An even spread over the episodes to read, oldest to newest, so the sample is not one week's.
    to_read.sort_by(|a, b| (a.occurred_at, &a.episode_id).cmp(&(b.occurred_at, &b.episode_id)));
    let step = (to_read.len() / sample.max(1)).max(1);
    let picked: Vec<&Episode> = to_read.iter().step_by(step).take(sample).copied().collect();
    let bodies = store
        .episode_bodies(org, picked.iter().map(|e| e.episode_id.clone()).collect())
        .await?;
    let (mut tin, mut tout, mut n) = (0u64, 0u64, 0usize);
    let mut offers: BTreeMap<&'static str, Offer> = BTreeMap::new();
    for head in picked {
        let Some(body) = bodies.get(&head.episode_id) else {
            continue;
        };
        let ep = Episode {
            body: body.clone(),
            ..head.clone()
        };
        let Some(kind) = episode_types::of(&ep) else {
            continue;
        };
        if !offers.contains_key(kind.name()) {
            match Offer::new(ex, &ready.schema, &ready.contract, kind) {
                Ok(o) => {
                    offers.insert(kind.name(), o);
                }
                Err(e) => {
                    eprintln!("lens {}: {} not offered: {e:#}", ready.lens.id, kind.name());
                    continue;
                }
            }
        }
        match prepare(&offers[kind.name()], &ep, None) {
            Ok(p) => {
                n += 1;
                for prompt in p.prompts {
                    tin += (prompt.len() / 4) as u64;
                    tout += REPLY_TOKENS_GUESS;
                }
            }
            Err(e) => {
                out.sample_unreadable += 1;
                eprintln!(
                    "lens {}: {} unreadable as {}: {e:#}",
                    ready.lens.id,
                    ep.episode_id,
                    kind.name()
                );
            }
        }
    }
    out.sampled = n;
    if n > 0 {
        let scale = to_read.len() as f64 / n as f64;
        out.input_tokens = (tin as f64 * scale) as u64;
        out.output_tokens = (tout as f64 * scale) as u64;
        out.usd = price.map(|(pi, po)| {
            (out.input_tokens as f64 * pi + out.output_tokens as f64 * po) / 1_000_000.0
        });
    }
    Ok(out)
}

/// The lenses in a file: one lens, a list of them, or a team as the console's `GET /orgs/:org/teams/:team` gives it
/// (its `lenses`).
pub fn parse_lenses(text: &str) -> Result<Vec<Lens>> {
    let v: serde_json::Value = serde_json::from_str(text).context("lenses: not JSON")?;
    let list = match &v {
        serde_json::Value::Array(_) => v.clone(),
        serde_json::Value::Object(o) if o.contains_key("lenses") => o["lenses"].clone(),
        serde_json::Value::Object(o)
            if o.contains_key("team") && o["team"].get("lenses").is_some() =>
        {
            o["team"]["lenses"].clone()
        }
        serde_json::Value::Object(_) => serde_json::Value::Array(vec![v.clone()]),
        _ => bail!("lenses: expected a lens, a list of lenses or a team"),
    };
    serde_json::from_value(list).context("lenses: each needs id, name and connector")
}

/// Limits for a lens run.
#[derive(Clone, Debug, Default)]
pub struct RunOpts {
    /// Decide at most this many episodes in this run.
    pub max_episodes: usize,
    /// Stop once the spend reaches this many dollars (needs `price`).
    pub max_usd: Option<f64>,
    /// Dollars per million input and output tokens.
    pub price: Option<(f64, f64)>,
}

/// What a lens run decided.
#[derive(Debug, Default, Serialize)]
pub struct LensRun {
    pub lens: String,
    pub key: String,
    pub tag: String,
    /// Episodes the model read, and the facts it wrote of them.
    pub read: usize,
    pub facts: usize,
    /// Facts left out: what the engine writes from the episode's own fields (the org holds them already), and those
    /// about an entity someone owns (a lens's write is never held for an owner's review).
    pub engine_facts_left: usize,
    pub owned_facts_left: usize,
    /// Decided without a model: a kind only the engine reads (a CRM record), or an episode an earlier lens of the
    /// team decided (a team reads an episode once).
    pub engine_read: usize,
    pub read_by_earlier_lens: usize,
    pub failed: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub usd: Option<f64>,
    /// Why it stopped before deciding every selected episode, if it did.
    pub stopped: Option<String>,
}

/// What one offer of a batch writes: the offer, the facts it kept, and the episodes it read.
type OfferWrites = (Arc<Offer>, Vec<Fact>, Vec<Extraction>);

/// Reads with `ready` the org episodes it selects that it hasn't decided, newest first, a batch at a time, and
/// commits each batch's facts, tagged for `team`, with its decisions under the lens's key ([`Ready::key`]): a run
/// that stops resumes where it stopped, and a second run decides nothing. An episode one of `earlier` (the keys of
/// the team's lenses before this one) decided is recorded as decided without a read. Offered the team's schema laid
/// over the org's, which is also what its facts are checked against at commit: where both declare a predicate, the
/// org's definition stands in both. No relevance judgement yet: every selected episode is read.
pub async fn run(
    store: &Store,
    org: &Scope,
    team: &str,
    ready: &Ready,
    earlier: &[String],
    ex: &Extractor,
    opts: &RunOpts,
) -> Result<LensRun> {
    let tag = crate::lens_tag(team)
        .with_context(|| format!("team {team:?}: its lens tag would be no valid tag"))?;
    anyhow::ensure!(
        org.team_name().is_none(),
        "{org} is a team: a lens reads its org's scope"
    );
    if opts.max_usd.is_some() && opts.price.is_none() {
        bail!("a dollar budget needs a price (AMPUP_MEMORY_EXTRACT_PRICE)");
    }
    let org_schema = store.schema(org, MAIN).await?;
    let base = schema::overlay(org_schema.as_deref(), &ready.schema)
        .with_context(|| format!("team schema {} on the org's", ready.schema.name))?;
    let mut out = LensRun {
        lens: ready.lens.id.clone(),
        key: ready.key.clone(),
        tag: tag.clone(),
        ..Default::default()
    };
    let mut decided: HashSet<String> = store.extracted(org, &ready.key).await?;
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
    todo.truncate(opts.max_episodes);
    let spend = |i: u64, o: u64| {
        opts.price
            .map(|(pi, po)| (i as f64 * pi + o as f64 * po) / 1_000_000.0)
    };
    let (in0, out0) = ex.usage();
    let mut offers: HashMap<&'static str, Arc<Offer>> = HashMap::new();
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
        let decide = |id: &str, facts: i64| Extraction {
            episode_id: id.to_string(),
            extractor: ready.key.clone(),
            facts,
            tokens: None,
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
            let offer = match offers.get(kind.name()) {
                Some(o) => o.clone(),
                None => {
                    let o = Arc::new(Offer::new(ex, &base, &ready.contract, kind)?);
                    offers.insert(kind.name(), o.clone());
                    o
                }
            };
            // A kind no model reads (a CRM record): the engine's facts of it are the org's already.
            if !offer.kind.uses_model() {
                out.engine_read += 1;
                reads.push(decide(&ep.episode_id, 0));
                continue;
            }
            jobs.push((ep, offer));
        }
        let listing = Listing::for_offers(store, org, MAIN, jobs.iter().map(|(_, o)| &**o)).await;
        let listing = listing.as_ref();
        let results: Vec<(Episode, Arc<Offer>, Result<super::Found>)> = futures::stream::iter(jobs)
            .map(|(ep, o)| async move {
                let r = ex.extract_offer(&o, &ep, listing).await;
                (ep, o, r)
            })
            .buffer_unordered(ex.parallel(*PARALLEL))
            .collect()
            .await;
        // Per offer (an episode type), as each is checked against what it offered.
        let mut by_offer: BTreeMap<String, OfferWrites> = BTreeMap::new();
        let mut down = None;
        for (ep, o, r) in results {
            match r {
                Ok(found) => {
                    let engine: HashSet<&str> =
                        o.kind.engine_predicates().iter().copied().collect();
                    let mut facts = vec![];
                    for mut f in found.facts {
                        if engine.contains(f.predicate.as_str()) {
                            out.engine_facts_left += 1;
                        } else if owned.contains(f.entity.as_str()) {
                            out.owned_facts_left += 1;
                        } else {
                            f.tags.push(tag.as_str().into());
                            facts.push(f);
                        }
                    }
                    out.read += 1;
                    out.facts += facts.len();
                    let e = by_offer
                        .entry(o.actor.clone())
                        .or_insert_with(|| (o.clone(), vec![], vec![]));
                    e.2.push(Extraction {
                        tokens: found.tokens,
                        ..decide(&ep.episode_id, facts.len() as i64)
                    });
                    e.1.extend(facts);
                }
                Err(e) if e.downcast_ref::<Refused>().is_some() => {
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
        let (i, o) = ex.usage();
        (out.input_tokens, out.output_tokens) = (i - in0, o - out0);
        out.usd = spend(out.input_tokens, out.output_tokens);
        if let Some(why) = down {
            out.stopped = Some(why);
            break;
        }
        if let (Some(max), Some(usd)) = (opts.max_usd, out.usd)
            && usd >= max
        {
            out.stopped = Some(format!("the budget: ${usd:.2} of ${max:.2}"));
            break;
        }
    }
    if out.stopped.is_none() && total > opts.max_episodes {
        out.stopped = Some(format!(
            "--max-episodes {}: {} of {total} decided",
            opts.max_episodes,
            opts.max_episodes.min(total)
        ));
    }
    Ok(out)
}
