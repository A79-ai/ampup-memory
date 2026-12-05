//! A team lens: a standing extraction from the org's episodes into one team (docs/PLAN_TEAM_LENSES.md). A lens names
//! a connector, the team's goals, the fact types it wants and a filter; it reads the org episodes its connector
//! selects with the team's schema, and its facts live in the org scope tagged `lens-<team>` ([`crate::lens_tag`]).
//!
//! This holds what selects a lens's episodes and the contract it reads them under, and [`dry_run`], which counts
//! what a lens would read without reading or writing anything. Writing is not here yet.

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::{Contract, Offer, REPLY_TOKENS_GUESS, prepare, schema_contract};
use crate::episode_types;
use crate::extract::Extractor;
use crate::query::schema::Schema;
use crate::{Episode, Scope, Store};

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
