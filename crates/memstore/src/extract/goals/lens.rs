//! A team lens: a standing extraction from the org's episodes into one team (docs/PLAN_TEAM_LENSES.md). A lens names
//! a connector, the team's goals, the fact types it wants and a filter; it reads the org episodes its connector
//! selects with the team's schema, and its facts live in the org scope tagged `lens-<team>` ([`crate::lens_tag`]).
//!
//! This holds what selects a lens's episodes and the contract it reads them under, and [`dry_run`], which counts
//! what a lens would read without reading or writing anything. Writing is not here yet.

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use std::collections::HashMap;
use std::sync::Arc;

use futures::StreamExt;
use memstore_core::genai_trace::{Prompt, with_prompt};

use super::{
    Contract, Listing, Offer, PARALLEL, REPLY_TOKENS_GUESS, Refused, prepare, schema_contract,
};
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
            key: key(team, &lens, version),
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
    /// Of `selected`, those with a decision under the lens's key already (read or failed), or skipped by the judge
    /// that judges now ([`Judge::skip_key`]): `skipped` of them.
    pub decided: usize,
    pub skipped: usize,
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
    /// The judge's version, and of the episodes it was asked about (an even spread of those left to judge): how many,
    /// how many it found relevant, and how many it gave no answer for.
    pub judge: Option<String>,
    pub judged: usize,
    pub judged_relevant: usize,
    pub judged_unanswered: usize,
    pub judge_usd: f64,
    /// Each episode judged: its id, source, the text the judge read (its head) and the likelihood it gave.
    #[serde(skip)]
    pub judged_episodes: Vec<(String, String, String, Option<f64>)>,
}

/// The first two `:`-separated segments of a source (`slack:acme`, `hubspot:deal`): how the dry run groups them.
fn family(source: &str) -> String {
    source.splitn(3, ':').take(2).collect::<Vec<_>>().join(":")
}

/// Counts what `lens` would read in `org`, and estimates what reading it costs from `sample` bodies at most. Reads
/// the episodes' heads, the lens key's decisions and the sampled bodies; writes nothing.
#[allow(clippy::too_many_arguments)]
pub async fn dry_run(
    store: &Store,
    org: &Scope,
    ready: &Ready,
    ex: &Extractor,
    judge: Option<&Judge>,
    sample: usize,
    judge_sample: usize,
    price: Option<(f64, f64)>,
) -> Result<DryRun> {
    let heads = store.current_episodes(org).await?;
    let mut decided: HashSet<String> = store.extracted(org, &ready.key).await?;
    let skipped: HashSet<String> = match judge {
        Some(j) => store.extracted(org, &j.skip_key(&ready.key)).await?,
        None => HashSet::new(),
    };
    decided.extend(skipped.iter().cloned());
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
            out.skipped += skipped.contains(&ep.episode_id) as usize;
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
    if let Some(j) = judge.filter(|_| judge_sample > 0) {
        judge_some(store, org, ready, ex, j, &to_read, judge_sample, &mut out).await?;
    }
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

/// Asks `judge` about `n` of the episodes left to judge in `to_read` (an even spread, oldest to newest), and records
/// each answer in `out`. Writes nothing.
#[allow(clippy::too_many_arguments)]
async fn judge_some(
    store: &Store,
    org: &Scope,
    ready: &Ready,
    ex: &Extractor,
    judge: &Judge,
    to_read: &[&Episode],
    n: usize,
    out: &mut DryRun,
) -> Result<()> {
    let left: Vec<&Episode> = to_read
        .iter()
        .copied()
        .filter(|e| !ready.filter_keeps(e))
        .collect();
    let step = (left.len() / n.max(1)).max(1);
    let picked: Vec<&Episode> = left.iter().step_by(step).take(n).copied().collect();
    let bodies = store
        .episode_bodies(org, picked.iter().map(|e| e.episode_id.clone()).collect())
        .await?;
    let mut asked: Vec<(&Episode, String)> = vec![];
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
        let Ok(offer) = Offer::new(ex, &ready.schema, &ready.contract, kind) else {
            continue;
        };
        if !offer.kind.uses_model() {
            continue;
        }
        if let Some(t) = judged_text(&offer, &ep) {
            asked.push((head, t));
        }
    }
    let usd0 = judge.usd();
    let texts: Vec<String> = asked.iter().map(|(_, t)| t.clone()).collect();
    let answers = judge.relevance(ready, &texts).await;
    out.judge = Some(judge.version().to_string());
    for ((ep, text), p) in asked.into_iter().zip(answers) {
        out.judged += 1;
        match p {
            Some(p) if p >= RELEVANT_AT => out.judged_relevant += 1,
            Some(_) => {}
            None => out.judged_unanswered += 1,
        }
        let head: String = text.chars().take(JUDGE_CHARS).collect();
        out.judged_episodes
            .push((ep.episode_id.clone(), ep.source.clone(), head, p));
    }
    out.judge_usd = judge.usd() - usd0;
    Ok(())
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
    /// The org and team context its prompts carried ([`Extractor::context_said`]), for its log line.
    pub context: String,
    /// The relevance judgement ([`Judge`]): its version, episodes it found relevant (read) and those it skipped
    /// (recorded under [`Judge::skip_key`]), those it gave no answer for (left undecided), and what it cost.
    pub judge: Option<String>,
    pub kept_by_judge: usize,
    pub skipped: usize,
    pub unjudged: usize,
    pub kept_by_filter: usize,
    pub judge_usd: f64,
    /// The note router ([`Router`]): its version, notes it routed to this team (or several), those it routed
    /// elsewhere or was unsure of (recorded under [`Router::skip_key`]), and those it gave no answer for (left
    /// undecided).
    pub router: Option<String>,
    pub routed_here: usize,
    pub routed_away: usize,
    pub unrouted: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub usd: Option<f64>,
    /// Why it stopped before deciding every selected episode, if it did.
    pub stopped: Option<String>,
}

/// What one offer of a batch writes: the offer, the facts it kept, and the episodes it read.
type OfferWrites = (Arc<Offer>, Vec<Fact>, Vec<Extraction>);

/// What a lens asks of an episode its filter didn't keep, about the episode's text (the state): whether the team
/// would want any of it remembered. Followed by the team, its goals and the fact types it keeps. The first wording
/// ("text only about other teams' work holds nothing") scored relevant sales calls 0.23 to 0.49 (recall 0.62 at 0.5,
/// though it ranked them well, AUC 0.88): one thing the team keeps is enough, whatever else the text is about.
const RELEVANT: &str = "The text in the state holds at least one thing this team would want remembered for what it \
    keeps track of (below). One such thing is enough, however much of the text is about something else. Count \
    anything said by or about a customer, prospect, partner, competitor, deal, commitment, decision, plan, problem \
    or piece of work that what the team keeps track of names. Only text with nothing at all of that (an automated \
    notice, a newsletter, small talk, or work wholly outside what the team keeps track of) holds nothing for it.";

/// How likely the judge must find an episode relevant ([`RELEVANT`]) for the lens to read it. Set on the first
/// calibration sample (staging, 200 episodes labelled blind): low, as a wrong skip loses facts and a wrong keep costs
/// only a read; checked on a fresh sample before use.
pub const RELEVANT_AT: f64 = 0.3;

/// How much of an episode's text, as extraction renders it, the judge reads: the head of a long call or thread.
const JUDGE_CHARS: usize = 16_000;

/// Between a lens's key and the judge's version in the key a skip is recorded under ([`Judge::skip_key`]).
pub const SKIP: &str = "~skip:";

/// The relevance judgement: a decisions model asked, per episode, whether the lens's team would want anything in it.
/// Its version names the question, the bar and the model, so a skip one judge recorded is judged again by another.
pub struct Judge {
    decider: crate::decide::Decider,
    version: String,
}

impl Judge {
    pub fn new(decider: crate::decide::Decider) -> Self {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (
            RELEVANT,
            RELEVANT_AT.to_bits(),
            JUDGE_CHARS,
            decider.model(),
        )
            .hash(&mut h);
        let version = format!("j2-{:08x}", h.finish() as u32);
        Judge { decider, version }
    }

    /// The decisions model on the route extraction takes: the org's episodes go nowhere extraction doesn't send them.
    pub fn from_env() -> Result<Option<Self>> {
        Ok(crate::decide::Decider::on_extraction_route()?.map(Self::new))
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// The key this judge records `key`'s skips under: an episode it skipped is decided for this judge only.
    pub fn skip_key(&self, key: &str) -> String {
        format!("{key}{SKIP}{}", self.version)
    }

    /// What the judge has spent, in dollars, as the API reports it.
    pub fn usd(&self) -> f64 {
        self.decider.spent().1
    }

    /// How likely each of `texts` (an episode's rendered text) holds something for `ready`'s team; `None` where the
    /// model gave no answer or its request failed: such an episode stays undecided, never skipped.
    pub async fn relevance(&self, ready: &Ready, texts: &[String]) -> Vec<Option<f64>> {
        let question = format!(
            "{RELEVANT} The team: {}. What it keeps track of: {}. The kinds of facts it keeps: {}.",
            ready.lens.name,
            ready.lens.goals.trim(),
            ready.types.join(", ")
        );
        // Owned items: a closure over borrowed ones isn't general enough for the server's spawned lens loop.
        let items: Vec<(usize, String)> = texts.iter().cloned().enumerate().collect();
        futures::stream::iter(items)
            .map(|(i, text): (usize, String)| {
                let question = question.clone();
                async move {
                    let mut t = text.as_str();
                    if let Some((at, _)) = t.char_indices().nth(JUDGE_CHARS) {
                        t = &t[..at];
                    }
                    let asked = vec![(
                        "relevant".to_string(),
                        crate::decide::Question::Likely(question),
                    )];
                    // The question is RELEVANT and the team's lens: its fixed text is RELEVANT.
                    let template = Prompt::of("decide.lens_relevant", &[RELEVANT]);
                    let t = serde_json::json!(t);
                    let p = match with_prompt(template, self.decider.decide(&t, asked)).await {
                        Ok(a) => a.get("relevant").map(|a| a.likely()),
                        Err(e) => {
                            eprintln!("lens {}: the judge failed: {e:#}", ready.lens.id);
                            None
                        }
                    };
                    (i, p)
                }
            })
            .buffer_unordered(*PARALLEL)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .fold(vec![None; texts.len()], |mut out, (i, p)| {
                out[i] = p;
                out
            })
    }
}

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
            JUDGE_CHARS,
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
                    if let Some((at, _)) = t.char_indices().nth(JUDGE_CHARS) {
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

/// An episode's text as extraction reads it under `offer`, for the judge; `None` where its type can't read it (the
/// extraction records that failure).
fn judged_text(offer: &Offer, ep: &Episode) -> Option<String> {
    let units = offer.kind.read_units(ep).ok()?;
    Some(episode_types::render(&units))
}

/// Reads with `ready` the org episodes it selects that it hasn't decided, newest first, a batch at a time, and
/// commits each batch's facts, tagged for `team`, with its decisions under the lens's key ([`Ready::key`]): a run
/// that stops resumes where it stopped, and a second run decides nothing. An episode one of `earlier` (the keys of
/// the team's lenses before this one) decided is recorded as decided without a read. Offered the team's schema laid
/// over the org's, which is also what its facts are checked against at commit: where both declare a predicate, the
/// org's definition stands in both. An episode the filter doesn't keep is read only if `judge` finds it relevant;
/// one it skips is recorded under its skip key, one it gives no answer for stays undecided. With no judge, every
/// selected episode is read. An earlier lens's skips don't take an episode from this one: each lens judges by its
/// own goals. With `router`, a note ([`routed`]) is read only where the router routes it to `team` or to several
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
    judge: Option<&Judge>,
    router: Option<&Router>,
    opts: &RunOpts,
) -> Result<LensRun> {
    let made = team_made(store, org, team).await?;
    anyhow::ensure!(
        made.is_some(),
        "{org} has no team {team}: a lens reads for a team it has"
    );
    let out = read_batches(store, org, team, ready, earlier, ex, judge, router, opts).await;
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
    judge: Option<&Judge>,
    router: Option<&Router>,
    opts: &RunOpts,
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
        judge: judge.map(|j| j.version().to_string()),
        router: router.map(|r| r.version().to_string()),
        context: ex.context_said().to_string(),
        ..Default::default()
    };
    let mut decided: HashSet<String> = store.extracted(org, &ready.key).await?;
    let skip_key = judge.map(|j| j.skip_key(&ready.key));
    if let Some(k) = &skip_key {
        decided.extend(store.extracted(org, k).await?);
    }
    let route_key = router.map(|r| r.skip_key(&ready.key));
    if let Some(k) = &route_key {
        decided.extend(store.extracted(org, k).await?);
    }
    let usd0 = judge.map(Judge::usd).unwrap_or_default();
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
        // The relevance judgement, for what the filter didn't keep.
        let mut skips: Vec<Extraction> = vec![];
        if let Some(j) = judge {
            let (ask, keep): (Vec<_>, Vec<_>) = jobs
                .into_iter()
                .partition(|(ep, _)| !ready.filter_keeps(ep));
            out.kept_by_filter += keep.len();
            jobs = keep;
            let (texts, unreadable): (Vec<_>, Vec<_>) = ask
                .into_iter()
                .map(|(ep, o)| (judged_text(&o, &ep), ep, o))
                .partition(|(t, _, _)| t.is_some());
            // Unreadable by its type: extraction records the failure.
            jobs.extend(unreadable.into_iter().map(|(_, ep, o)| (ep, o)));
            let asked: Vec<String> = texts.iter().map(|(t, _, _)| t.clone().unwrap()).collect();
            let answers = j.relevance(ready, &asked).await;
            let none = !answers.is_empty() && answers.iter().all(Option::is_none);
            for ((_, ep, o), p) in texts.into_iter().zip(answers) {
                match p {
                    Some(p) if p >= RELEVANT_AT => {
                        out.kept_by_judge += 1;
                        jobs.push((ep, o));
                    }
                    Some(_) => {
                        out.skipped += 1;
                        skips.push(Extraction {
                            extractor: skip_key.clone().unwrap(),
                            ..decide(&ep.episode_id, 0)
                        });
                    }
                    None => out.unjudged += 1,
                }
            }
            if none {
                down = Some(
                    "the judge (a decisions model) gave no answer for a whole batch".to_string(),
                );
            }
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
                            f.tags = f
                                .tags
                                .iter()
                                .cloned()
                                .chain([tag.as_str().into()])
                                .collect();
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
                        usd: found.usd,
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
        if !skips.is_empty() {
            store
                .commit_lens_extracted(org, lens, "skipped", &[], &skips, None)
                .await?;
        }
        if !routed_away.is_empty() {
            store
                .commit_lens_extracted(org, lens, "routed", &[], &routed_away, None)
                .await?;
        }
        out.judge_usd = judge.map(Judge::usd).unwrap_or_default() - usd0;
        let (i, o) = ex.usage();
        (out.input_tokens, out.output_tokens) = (i - in0, o - out0);
        out.usd = spend(out.input_tokens, out.output_tokens);
        if let Some(why) = down {
            out.stopped = Some(why);
            break;
        }
        if let (Some(max), Some(usd)) = (opts.max_usd, out.usd.map(|u| u + out.judge_usd))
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
