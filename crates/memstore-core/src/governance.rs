//! Owner-reviewed publication. Policies and decisions share the memory ledger, so a concurrent
//! policy change invalidates a publication's compare-and-set. A proposal names immutable commits;
//! an actor string, a branch name or an old approval never grants permission to publish new work.

use super::*;
use serde::{Deserialize, Serialize};

pub(crate) const TABLE: &str = "governance";

/// The prefix of the branches main's extraction holds owned changes on ([`Store::stage_extracted`]).
pub const HELD_PREFIX: &str = "held-";

/// Who proposes what extraction held back for its owners.
pub const EXTRACT_PROPOSER: &str = "memstore:extract";

/// Main refused a commit: it changes what an owner holds, and no approved proposal publishes exactly it.
#[derive(Debug)]
pub struct OwnerApprovalRequired;

impl std::fmt::Display for OwnerApprovalRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "owner approval required: stage protected changes on a branch and submit a proposal",
        )
    }
}

impl std::error::Error for OwnerApprovalRequired {}

impl OwnerApprovalRequired {
    /// Whether `e`, or what it wraps, is this refusal.
    pub fn caused(e: &anyhow::Error) -> bool {
        e.chain().any(|c| c.is::<Self>())
    }

    /// Whether an error's text (`{e:#}`, its context chain included) ends in this refusal: the group commit hands
    /// each caller its outcome as text.
    pub(crate) fn is_message(e: &str) -> bool {
        let m = Self.to_string();
        e == m || e.ends_with(&format!(": {m}"))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Owner {
    pub entity: String,
    pub user: String,
    pub revision: String,
    /// When this owner was recorded, µs since the epoch.
    #[serde(default)]
    pub since: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Proposal {
    pub id: String,
    pub branch: String,
    pub digest: String,
    pub base: Vec<String>,
    pub heads: Vec<String>,
    pub policy_revision: String,
    pub required_owners: BTreeSet<String>,
    pub changes: Vec<serde_json::Value>,
    pub evidence: BTreeSet<String>,
    pub created_by: String,
    /// When the proposal was recorded (the ledger's time for its row), µs since the epoch.
    #[serde(default)]
    pub created_at: i64,
}

/// One owner's recorded decision on a proposal.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Decision {
    pub user: String,
    pub approve: bool,
    /// µs since the epoch.
    pub at: i64,
    /// Why, for a rejection: the proposer reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// An episode a proposal rests on, as the reader may know it. A proposal is shown only to someone
/// who may read all of its evidence, so `readable` is always true here; it is kept for the API's shape.
#[derive(Clone, Debug, Serialize)]
pub struct EvidenceRef {
    pub id: String,
    pub source: String,
    pub occurred_at: i64,
    pub readable: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Review {
    pub proposal: Proposal,
    pub approvals: BTreeSet<String>,
    pub rejected: bool,
    pub status: String,
    pub decisions: Vec<Decision>,
    /// Why a proposal is stale: `draft_changed`, `base_changed` or `ownership_changed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_reason: Option<&'static str>,
    /// When it reached main (the merge's ledger time), once published.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<i64>,
    /// The latest of: proposed, a decision, published.
    pub updated_at: i64,
    pub evidence_details: Vec<EvidenceRef>,
}

/// A proposal as the inbox lists it.
#[derive(Clone, Debug, Serialize)]
pub struct ProposalSummary {
    pub id: String,
    pub branch: String,
    pub digest: String,
    pub status: String,
    pub required_owners: BTreeSet<String>,
    pub approvals: BTreeSet<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejected_by: Option<String>,
    pub created_by: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// The entities its changes name.
    pub entities: Vec<String>,
    pub changes: usize,
    /// Its first fact change (entity, predicate, value), so two proposals on one entity read apart in a list.
    /// The reader may read it: a proposal is listed only to someone who may read all of its evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_reason: Option<&'static str>,
}

/// The entities of a scope and how they connect, as one reader sees them, with open proposals over it.
#[derive(Clone, Debug, Serialize)]
pub struct GraphNode {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub owner: Option<String>,
    /// Facts true now that the reader may read.
    pub facts: usize,
    /// Open proposals (pending, approved or stale) that change it.
    pub pending: Vec<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct GraphEdge {
    pub from: String,
    pub to: String,
    pub predicate: String,
    /// The proposal this link exists in only, when it hasn't reached main.
    pub pending: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Graph {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Event {
    Owner {
        entity: String,
        user: String,
    },
    OwnerRemoved {
        entity: String,
    },
    Proposal {
        proposal: Proposal,
    },
    Decision {
        proposal: String,
        digest: String,
        user: String,
        approve: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
}

#[derive(Default)]
struct State {
    owners: BTreeMap<String, Owner>,
    proposals: BTreeMap<String, Proposal>,
    approvals: BTreeMap<String, BTreeSet<String>>,
    rejected: BTreeSet<String>,
    /// Every decision on each proposal, in the order recorded.
    decisions: BTreeMap<String, Vec<Decision>>,
    /// The ledger time of the latest event about each proposal.
    updated: BTreeMap<String, i64>,
    metadata: HashSet<String>,
    /// Open proposals main has moved past without touching what they change ([`Store::moved_past`]).
    clear: HashSet<String>,
}

impl State {
    fn revision(&self) -> Result<String> {
        Ok(auth::hex(&Sha256::digest(serde_json::to_vec(
            &self.owners,
        )?)))
    }

    // Approval records advance main without changing the memory a reviewer saw.
    fn memory_heads(&self, ledger: &Ledger) -> Vec<String> {
        let mut todo = ledger.heads(MAIN);
        let mut heads = BTreeSet::new();
        let mut seen = HashSet::new();
        while let Some(id) = todo.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            if self.metadata.contains(&id) {
                if let Some(row) = ledger.rows.iter().find(|r| r.commit_id == id) {
                    todo.extend(row.parents.clone());
                }
            } else {
                heads.insert(id);
            }
        }
        heads.into_iter().collect()
    }

    fn current(&self, ledger: &Ledger, p: &Proposal) -> Result<bool> {
        Ok(self.stale_reason(ledger, p)?.is_none())
    }

    /// Why the proposal no longer describes what would publish, or None while it does.
    fn stale_reason(&self, ledger: &Ledger, p: &Proposal) -> Result<Option<&'static str>> {
        Ok(if p.policy_revision != self.revision()? {
            Some("ownership_changed")
        } else if p.base != self.memory_heads(ledger) && !self.clear.contains(&p.id) {
            Some("base_changed")
        } else if p.heads != sorted(ledger.heads(&p.branch)) {
            Some("draft_changed")
        } else {
            None
        })
    }

    fn accepted(&self, p: &Proposal) -> bool {
        !self.rejected.contains(&p.id)
            && self
                .approvals
                .get(&p.id)
                .is_some_and(|a| p.required_owners.is_subset(a))
    }
}

#[derive(Default)]
struct Impact {
    owners: BTreeSet<String>,
    evidence: BTreeSet<String>,
    changes: Vec<serde_json::Value>,
}

/// The owners of the entities a fact version names: its subject, and its value where that is an entity.
fn owners_of(state: &State, f: &Fact) -> BTreeSet<String> {
    [
        Some(f.entity.as_str()),
        Some(f.value.as_str()),
        f.value_ref.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter_map(|id| state.owners.get(id).map(|o| o.user.clone()))
    .collect()
}

/// Per episode, the owners of the facts among `facts` that cite it. Until producers carry explicit lineage,
/// shared evidence conservatively carries ownership. This also covers copies made by a subject merge racing
/// the first owner assignment.
fn evidence_owners<'a>(
    state: &State,
    facts: impl Iterator<Item = &'a Fact>,
) -> HashMap<String, BTreeSet<String>> {
    let mut out: HashMap<String, BTreeSet<String>> = HashMap::new();
    for f in facts {
        let required = owners_of(state, f);
        for source in &f.source_episodes {
            out.entry(source.clone())
                .or_default()
                .extend(required.clone());
        }
    }
    out
}

/// Who must approve fact version `f`: the owners it names, and those of every fact sharing its evidence.
fn required_for(
    state: &State,
    evidence: &HashMap<String, BTreeSet<String>>,
    f: &Fact,
) -> BTreeSet<String> {
    let mut required = owners_of(state, f);
    for source in &f.source_episodes {
        if let Some(owners) = evidence.get(source) {
            required.extend(owners.clone());
        }
    }
    required
}

fn sorted(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

/// Where a proposal stands ([`Store::status_of`]).
struct Standing {
    status: &'static str,
    rejected: bool,
    stale_reason: Option<&'static str>,
    published_at: Option<i64>,
    updated_at: i64,
}

/// The entities a proposal's changes name, each once, in order of first mention.
fn entities_of(p: &Proposal) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in &p.changes {
        if let Some(e) = c["entity"].as_str()
            && !out.iter().any(|x| x == e)
        {
            out.push(e.to_string());
        }
    }
    out
}

/// What a stored governance row names, for the erasures (`crate::offboard`): the proposal it is (`proposal`
/// with `is_proposal`) or decides on, the episodes a proposal cites (its evidence and each fact row's), and the
/// user it names (an owner, a decision's reviewer, a proposal's proposer), and the entity whose ownership it
/// sets or removes. None where the body isn't an event.
pub(crate) struct Names {
    pub proposal: Option<String>,
    pub is_proposal: bool,
    pub evidence: BTreeSet<String>,
    pub user: Option<String>,
    pub entity: Option<String>,
}

pub(crate) fn names(body: &str) -> Option<Names> {
    Some(match serde_json::from_str::<Event>(body).ok()? {
        Event::Owner { user, entity } => Names {
            proposal: None,
            is_proposal: false,
            evidence: BTreeSet::new(),
            user: Some(user),
            entity: Some(entity),
        },
        Event::OwnerRemoved { entity } => Names {
            proposal: None,
            is_proposal: false,
            evidence: BTreeSet::new(),
            user: None,
            entity: Some(entity),
        },
        Event::Proposal { proposal } => {
            let mut evidence = proposal.evidence.clone();
            for c in &proposal.changes {
                if let Some(a) = c["evidence"].as_array() {
                    evidence.extend(a.iter().filter_map(|v| v.as_str()).map(str::to_string));
                }
            }
            Names {
                proposal: Some(proposal.id),
                is_proposal: true,
                evidence,
                user: Some(proposal.created_by),
                entity: None,
            }
        }
        Event::Decision { proposal, user, .. } => Names {
            proposal: Some(proposal),
            is_proposal: false,
            evidence: BTreeSet::new(),
            user: Some(user),
            entity: None,
        },
    })
}

pub(crate) fn table_schema() -> Result<Schema> {
    schema(&[
        ("commit_id", true, PrimitiveType::String),
        ("body", true, PrimitiveType::String),
        ("recorded_at", true, PrimitiveType::Timestamptz),
    ])
}

impl Store {
    /// Publication checks cannot use an eventually refreshed table or a cached "missing" result.
    async fn governance_rows(&self, scope: &Scope, name: &str) -> Result<Arc<Vec<RecordBatch>>> {
        let ns = scope.namespace();
        self.forget_missing(&ns, name);
        self.invalidate(&ns, name);
        self.side_rows(&ns, name).await
    }

    async fn governance_state(&self, scope: &Scope, ledger: &Ledger) -> Result<State> {
        let rows = self.governance_rows(scope, TABLE).await?;
        let visible = ledger.visible(MAIN);
        let mut events = HashMap::new();
        for b in rows.iter() {
            for (id, body) in strings(b, "commit_id").into_iter().zip(strings(b, "body")) {
                if visible.contains(&id) {
                    // A row this engine can't read is left out, not a reason to refuse every write to the
                    // scope: nothing it would have granted is granted (a decision it held doesn't count).
                    let Ok(event) = serde_json::from_str::<Event>(&body) else {
                        eprintln!("governance: skipping an unreadable row at commit {id}");
                        continue;
                    };
                    anyhow::ensure!(
                        events.insert(id, event).is_none(),
                        "duplicate governance commit"
                    );
                }
            }
        }
        let mut ordered: Vec<_> = ledger
            .rows
            .iter()
            .filter(|r| events.contains_key(&r.commit_id))
            .collect();
        ordered.sort_by_key(|r| r.recorded_at);
        let mut state = State::default();
        for row in ordered {
            state.metadata.insert(row.commit_id.clone());
            match events.remove(&row.commit_id).unwrap() {
                Event::Owner { entity, user } => {
                    state.owners.insert(
                        entity.clone(),
                        Owner {
                            entity,
                            user,
                            revision: row.commit_id.clone(),
                            since: row.recorded_at,
                        },
                    );
                }
                Event::OwnerRemoved { entity } => {
                    state.owners.remove(&entity);
                }
                Event::Proposal { mut proposal } => {
                    proposal.created_at = row.recorded_at;
                    state.updated.insert(proposal.id.clone(), row.recorded_at);
                    state.proposals.insert(proposal.id.clone(), proposal);
                }
                Event::Decision {
                    proposal,
                    digest,
                    user,
                    approve,
                    note,
                } => {
                    // A decision on a proposal no longer stored (its evidence was erased) or that doesn't fit
                    // its proposal grants nothing and is left out.
                    let Some(p) = state.proposals.get(&proposal) else {
                        continue;
                    };
                    if p.digest == digest && p.required_owners.contains(&user) {
                        state.updated.insert(proposal.clone(), row.recorded_at);
                        state
                            .decisions
                            .entry(proposal.clone())
                            .or_default()
                            .push(Decision {
                                user: user.clone(),
                                approve,
                                at: row.recorded_at,
                                note,
                            });
                        if approve {
                            state.approvals.entry(proposal).or_default().insert(user);
                        } else {
                            state.rejected.insert(proposal);
                        }
                    } else {
                        eprintln!(
                            "governance: skipping a decision that doesn't fit proposal {proposal}"
                        );
                    }
                }
            }
        }
        state.clear = self.moved_past(scope, ledger, &state).await?;
        Ok(state)
    }

    /// The open proposals main has moved past since their base without touching what they change: no commit
    /// since then writes a fact on one of their keys, a version, closure, quote or retraction of one of their
    /// facts, or anything about their evidence, and none changes the schema or withdraws an extractor's facts.
    /// Such a proposal still describes what publishing it changes, so a busy main (extraction commits every few
    /// seconds) doesn't void it. Anything else that moved main since its base makes it stale, as before.
    async fn moved_past(
        &self,
        scope: &Scope,
        ledger: &Ledger,
        state: &State,
    ) -> Result<HashSet<String>> {
        let heads = state.memory_heads(ledger);
        let main = ledger.visible(MAIN);
        let open: Vec<&Proposal> = state
            .proposals
            .values()
            .filter(|p| {
                p.base != heads
                    && !state.rejected.contains(&p.id)
                    && !p.heads.iter().all(|h| main.contains(h))
            })
            .collect();
        let mut out = HashSet::new();
        if open.is_empty() {
            return Ok(out);
        }
        let col = |b: &RecordBatch, name: &str, i: usize| -> Option<String> {
            b.column_by_name(name)
                .and_then(|c| c.as_any().downcast_ref::<StringArray>())
                .filter(|c| !c.is_null(i))
                .map(|c| c.value(i).to_string())
        };
        let facts: Vec<(String, Fact)> = self
            .governance_rows(scope, FACTS)
            .await?
            .iter()
            .flat_map(|b| decode_facts(b, "source_episodes"))
            .collect();
        let mut side = Vec::new();
        for table in [CLOSURES, QUOTES, RETRACTIONS, EPISODES, SCHEMAS] {
            side.push((table, self.governance_rows(scope, table).await?));
        }
        for p in open {
            let before = ledger.reachable(&p.base);
            let since: HashSet<&String> = main
                .iter()
                .filter(|c| !before.contains(*c) && !state.metadata.contains(*c))
                .collect();
            let keys: HashSet<(&str, &str)> = p
                .changes
                .iter()
                .filter(|c| c["kind"] == "fact")
                .filter_map(|c| Some((c["entity"].as_str()?, c["predicate"].as_str()?)))
                .collect();
            let ids: HashSet<&str> = p
                .changes
                .iter()
                .filter_map(|c| c["id"].as_str().or(c["fact_id"].as_str()))
                .collect();
            // Its evidence, and what the values on its keys cite (what its owners reviewed as "before"): an ACL
            // change or a delete of one of those changes what they read.
            let evidence: HashSet<&str> = p
                .evidence
                .iter()
                .map(String::as_str)
                .chain(
                    facts
                        .iter()
                        .filter(|(_, f)| keys.contains(&(f.entity.as_str(), f.predicate.as_str())))
                        .flat_map(|(_, f)| f.source_episodes.iter().map(String::as_str)),
                )
                .collect();
            let touched_fact = facts.iter().any(|(c, f)| {
                since.contains(c)
                    && (keys.contains(&(f.entity.as_str(), f.predicate.as_str()))
                        || ids.contains(f.fact_id.as_str())
                        || f.source_episodes
                            .iter()
                            .any(|e| evidence.contains(e.as_str())))
            });
            let touched_side = side.iter().any(|(table, rows)| {
                rows.iter().any(|b| {
                    let commits = strings(b, "commit_id");
                    (0..b.num_rows()).any(|i| {
                        since.contains(&commits[i])
                            && match *table {
                                SCHEMAS => true,
                                EPISODES => col(b, "episode_id", i)
                                    .is_some_and(|e| evidence.contains(e.as_str())),
                                _ => {
                                    col(b, "actor_prefix", i).is_some()
                                        || col(b, "fact_id", i)
                                            .is_some_and(|f| ids.contains(f.as_str()))
                                        || col(b, "episode_id", i)
                                            .is_some_and(|e| evidence.contains(e.as_str()))
                                }
                            }
                    })
                })
            });
            if !touched_fact && !touched_side {
                out.insert(p.id.clone());
            }
        }
        Ok(out)
    }

    async fn governance_ledger(&self, scope: &Scope) -> Result<Ledger> {
        let snap = self.ledger_now().await?;
        Ok(Ledger::from_batches(&snap.rows, &scope.namespace()))
    }

    async fn governance_event(
        &self,
        scope: &Scope,
        who: &Principal,
        event: Event,
        expected: Vec<String>,
    ) -> Result<()> {
        self.check_fence()?;
        let ns = scope.namespace();
        let id = uuid::Uuid::new_v4().to_string();
        let table = self.write_target(&ns, TABLE).await?;
        let col = |s: String| -> ArrayRef { Arc::new(StringArray::from(vec![s])) };
        append(
            &*self.catalog(),
            &table,
            vec![
                ("commit_id", col(id.clone())),
                ("body", col(serde_json::to_string(&event)?)),
                ("recorded_at", ts([Some(self.now())])),
            ],
            OnConflict::Recommit,
        )
        .await?;
        self.invalidate(&ns, TABLE);
        self.append_ledger(&id, scope, MAIN, who.user(), &|ledger| {
            anyhow::ensure!(
                sorted(ledger.heads(MAIN)) == expected,
                "memory changed while recording review; retry"
            );
            Ok(ledger.heads(MAIN))
        })
        .await
    }

    /// The first assignment is bootstrapped by an org admin; an existing owner alone can transfer it.
    /// The owner must be an explicit member of the scope. Assignment does not attest existing facts.
    pub async fn set_entity_owner(
        &self,
        scope: &Scope,
        who: &Principal,
        via: &directory::SignIn,
        entity: &str,
        user: &str,
        expected_revision: Option<&str>,
    ) -> Result<Owner> {
        anyhow::ensure!(
            !entity.is_empty() && entity.len() <= 512 && !entity.contains([',', '\n', '\r']),
            "invalid entity id"
        );
        let org = scope
            .org_name()
            .ok_or_else(|| anyhow::anyhow!("ownership requires an organization"))?;
        let dir = directory::Directory::load(self).await?;
        let team = match scope {
            Scope::Team(id) => Some(id.rsplit('/').next().unwrap()),
            _ => None,
        };
        dir.resolve(who.user(), via, Some(org), team)?;
        let user = auth::norm_id(user);
        anyhow::ensure!(
            dir.holds_member(&user, org, team),
            "owner must be a member of this scope"
        );
        self.ensure_scope(scope).await?;
        let ledger = self.governance_ledger(scope).await?;
        let state = self.governance_state(scope, &ledger).await?;
        match state.owners.get(entity) {
            Some(old) => {
                anyhow::ensure!(
                    old.user == auth::norm_id(who.user()),
                    "only the current owner may transfer ownership"
                );
                anyhow::ensure!(old.user != user, "already the owner");
                anyhow::ensure!(
                    expected_revision == Some(old.revision.as_str()),
                    "ownership revision changed; refresh before transferring"
                );
            }
            None => {
                anyhow::ensure!(expected_revision.is_none(), "entity has no owner revision");
                anyhow::ensure!(
                    dir.is_admin(who.user(), via, org),
                    "only an org admin may assign the first owner"
                );
            }
        }
        self.governance_event(
            scope,
            who,
            Event::Owner {
                entity: entity.into(),
                user,
            },
            sorted(ledger.heads(MAIN)),
        )
        .await?;
        self.entity_owners(scope)
            .await?
            .into_iter()
            .find(|o| o.entity == entity)
            .ok_or_else(|| anyhow::anyhow!("owner was not recorded"))
    }

    /// The owner, or an org admin, removes an entity's owner: its changes publish without review again.
    /// The caller names the ownership revision they saw, so a transfer and a removal can't race.
    pub async fn remove_entity_owner(
        &self,
        scope: &Scope,
        who: &Principal,
        via: &directory::SignIn,
        entity: &str,
        expected_revision: &str,
    ) -> Result<()> {
        let org = scope
            .org_name()
            .ok_or_else(|| anyhow::anyhow!("ownership requires an organization"))?;
        let dir = directory::Directory::load(self).await?;
        let team = match scope {
            Scope::Team(id) => Some(id.rsplit('/').next().unwrap()),
            _ => None,
        };
        dir.resolve(who.user(), via, Some(org), team)?;
        let ledger = self.governance_ledger(scope).await?;
        let state = self.governance_state(scope, &ledger).await?;
        let old = state
            .owners
            .get(entity)
            .ok_or_else(|| anyhow::anyhow!("entity has no owner"))?;
        anyhow::ensure!(
            old.user == auth::norm_id(who.user()) || dir.is_admin(who.user(), via, org),
            "only the owner or an org admin may remove an owner"
        );
        anyhow::ensure!(
            old.revision == expected_revision,
            "ownership revision changed; refresh before removing"
        );
        self.governance_event(
            scope,
            who,
            Event::OwnerRemoved {
                entity: entity.into(),
            },
            sorted(ledger.heads(MAIN)),
        )
        .await
    }

    pub async fn entity_owners(&self, scope: &Scope) -> Result<Vec<Owner>> {
        let ledger = self.governance_ledger(scope).await?;
        Ok(self
            .governance_state(scope, &ledger)
            .await?
            .owners
            .into_values()
            .collect())
    }

    pub(crate) async fn check_owned_subject_merge(
        &self,
        scope: &Scope,
        from: &str,
        into: &str,
    ) -> Result<()> {
        let ledger = self.governance_ledger(scope).await?;
        let state = self.governance_state(scope, &ledger).await?;
        anyhow::ensure!(
            !state.owners.contains_key(from) && !state.owners.contains_key(into),
            "owner approval required: protected subject merges need an ownership migration and are not supported yet"
        );
        Ok(())
    }

    /// Conservative impact discovery over the actual immutable rows, never a caller's claimed manifest.
    /// Schema and generated-document changes currently require every owner in the scope. This can be
    /// narrowed only when those producers carry complete dependency manifests.
    async fn governance_impact(
        &self,
        scope: &Scope,
        commits: &HashSet<String>,
        published: &HashSet<String>,
        state: &State,
    ) -> Result<Impact> {
        let mut out = Impact::default();
        if state.owners.is_empty() {
            return Ok(out);
        }
        let all_owners: BTreeSet<_> = state.owners.values().map(|o| o.user.clone()).collect();
        let fact_rows = self.governance_rows(scope, FACTS).await?;
        let mut facts: HashMap<String, Vec<Fact>> = HashMap::new();
        let decoded: Vec<_> = fact_rows
            .iter()
            .flat_map(|b| decode_facts(b, "source_episodes"))
            .collect();
        for (_, f) in &decoded {
            facts.entry(f.fact_id.clone()).or_default().push(f.clone());
        }
        let evidence_owners = evidence_owners(
            state,
            decoded
                .iter()
                .filter(|(c, _)| published.contains(c) || commits.contains(c))
                .map(|(_, f)| f),
        );
        let required_for = |f: &Fact| required_for(state, &evidence_owners, f);
        for (commit, f) in decoded {
            if commits.contains(&commit) {
                // Reusing an id under another subject must not hide its protected identity.
                let owners: BTreeSet<_> =
                    facts[&f.fact_id].iter().flat_map(&required_for).collect();
                if !owners.is_empty() {
                    out.owners.extend(owners);
                    out.evidence.extend(f.source_episodes.clone());
                    out.changes.push(serde_json::json!({"kind":"fact", "id":f.fact_id,
                            "entity":f.entity,"predicate":f.predicate,"value":f.value,
                            "valid_from":f.valid_from,"valid_to":f.valid_to,"evidence":f.source_episodes}));
                }
            }
        }
        for table in [CLOSURES, QUOTES, RETRACTIONS, SCHEMAS, EPISODES, AGGREGATES] {
            let rows = self.governance_rows(scope, table).await?;
            // ACL-only changes to an existing episode remain immediate, including documents.
            // Compare every non-ACL metadata field; sharing a document key alone is insufficient.
            let signature = |b: &RecordBatch, i: usize| {
                let text = |name: &str| {
                    b.column_by_name(name)
                        .and_then(|c| c.as_any().downcast_ref::<StringArray>())
                        .filter(|c| !c.is_null(i))
                        .map(|c| c.value(i).to_string())
                };
                let time = b
                    .column_by_name("occurred_at")
                    .and_then(|c| c.as_any().downcast_ref::<TimestampMicrosecondArray>())
                    .filter(|c| !c.is_null(i))
                    .map(|c| c.value(i));
                let indexed = b
                    .column_by_name("index_text")
                    .and_then(|c| c.as_any().downcast_ref::<arrow_array::BooleanArray>())
                    .filter(|c| !c.is_null(i))
                    .is_none_or(|c| c.value(i));
                (
                    text("episode_id"),
                    text("source"),
                    time,
                    text("about"),
                    indexed,
                    text("document"),
                )
            };
            let existing: HashSet<_> = if table == EPISODES {
                rows.iter()
                    .flat_map(|b| {
                        strings(b, "commit_id")
                            .into_iter()
                            .enumerate()
                            .filter(|(_, id)| published.contains(id))
                            .map(|(i, _)| signature(b, i))
                            .collect::<Vec<_>>()
                    })
                    .collect()
            } else {
                HashSet::new()
            };
            let document_ids: HashSet<String> = if table == EPISODES {
                rows.iter()
                    .flat_map(|b| {
                        let ids = strings(b, "episode_id");
                        let docs = b
                            .column_by_name("document")
                            .and_then(|c| c.as_any().downcast_ref::<StringArray>());
                        strings(b, "commit_id")
                            .into_iter()
                            .enumerate()
                            .filter(|(i, c)| {
                                published.contains(c) && docs.is_some_and(|d| !d.is_null(*i))
                            })
                            .map(|(i, _)| ids[i].clone())
                            .collect::<Vec<_>>()
                    })
                    .collect()
            } else {
                HashSet::new()
            };
            for b in rows.iter() {
                let ids = strings(b, "commit_id");
                for (i, id) in ids
                    .iter()
                    .enumerate()
                    .filter(|(_, id)| commits.contains(*id))
                {
                    let value = |name: &str| -> Option<String> {
                        b.column_by_name(name)
                            .and_then(|c| c.as_any().downcast_ref::<StringArray>())
                            .filter(|c| !c.is_null(i))
                            .map(|c| c.value(i).to_string())
                    };
                    let mut owners = BTreeSet::new();
                    match table {
                        CLOSURES | QUOTES | RETRACTIONS => {
                            if let Some(fid) = value("fact_id") {
                                let versions = facts
                                    .get(&fid)
                                    .ok_or_else(|| anyhow::anyhow!("unknown changed fact {fid}"))?;
                                owners.extend(versions.iter().flat_map(&required_for));
                                if !owners.is_empty() {
                                    out.evidence.extend(
                                        versions.iter().flat_map(|f| f.source_episodes.clone()),
                                    );
                                }
                            }
                            // Source erasure and ACL enforcement remain immediate. Semantic extractor
                            // withdrawal, which has no exact fact list, conservatively needs every owner.
                            if value("actor_prefix").is_some() {
                                owners.extend(all_owners.clone());
                            }
                            // Retiring an older source version is a semantic replacement, not erasure.
                            if b.column_by_name("superseded")
                                .and_then(|c| {
                                    c.as_any().downcast_ref::<arrow_array::BooleanArray>()
                                })
                                .is_some_and(|c| !c.is_null(i) && c.value(i))
                            {
                                owners.extend(all_owners.clone());
                            }
                            // The closure's episode, and the version a retraction retires, are what the
                            // reviewer reads.
                            if matches!(table, CLOSURES | RETRACTIONS)
                                && !owners.is_empty()
                                && let Some(e) = value("episode_id")
                            {
                                out.evidence.insert(e);
                            }
                        }
                        SCHEMAS => {
                            owners.extend(all_owners.clone());
                        }
                        EPISODES => {
                            let was_document =
                                value("episode_id").is_some_and(|id| document_ids.contains(&id));
                            if (value("document").is_some() || was_document)
                                && !existing.contains(&signature(b, i))
                            {
                                owners.extend(all_owners.clone());
                                if let Some(e) = value("episode_id") {
                                    out.evidence.insert(e);
                                }
                            }
                        }
                        AGGREGATES => {
                            owners.extend(all_owners.clone());
                            if let Some(es) = value("episodes") {
                                out.evidence.extend(
                                    es.split(',').filter(|e| !e.is_empty()).map(str::to_string),
                                );
                            }
                        }
                        _ => unreachable!(),
                    }
                    if !owners.is_empty() {
                        out.owners.extend(owners);
                        let mut change = serde_json::Map::new();
                        change.insert("kind".into(), table.into());
                        change.insert("commit".into(), id.clone().into());
                        for name in [
                            "fact_id",
                            "episode_id",
                            "source",
                            "document",
                            "body",
                            "subject",
                            "key",
                            "value",
                            "note",
                            "actor_prefix",
                            "quote",
                            "name",
                            "version",
                            "cites",
                            "audience",
                        ] {
                            if let Some(v) = value(name) {
                                change.insert(name.into(), v.into());
                            }
                        }
                        for name in ["valid_to", "as_of"] {
                            if let Some(column) = b.column_by_name(name).and_then(|c| {
                                c.as_any().downcast_ref::<TimestampMicrosecondArray>()
                            }) && !column.is_null(i)
                            {
                                change.insert(name.into(), column.value(i).into());
                            }
                        }
                        out.changes.push(change.into());
                    }
                }
            }
        }
        out.changes.sort_by_key(|v| v.to_string());
        Ok(out)
    }

    async fn governance_readable(
        &self,
        scope: &Scope,
        p: &Proposal,
        who: &Principal,
    ) -> Result<()> {
        let vis = self.visibility(scope, &p.branch).await?;
        anyhow::ensure!(
            p.evidence
                .iter()
                .all(|id| !vis.is_gone(id) && vis.acls.get(id).is_some_and(|acl| who.can_see(acl))),
            "review includes evidence you cannot read"
        );
        // Fail closed: a fact row that cites no episode is readable by no one on main, so a proposal
        // carrying one is shown only to those who must act on it (its owners) and who made it.
        let grounded = p.changes.iter().all(|c| {
            c["kind"] != "fact" || c["evidence"].as_array().is_some_and(|a| !a.is_empty())
        });
        let insider = p.required_owners.contains(&auth::norm_id(who.user()))
            || auth::norm_id(&p.created_by) == auth::norm_id(who.user());
        anyhow::ensure!(
            grounded || insider,
            "review includes a change whose evidence you cannot read"
        );
        Ok(())
    }

    pub async fn propose_branch(
        &self,
        scope: &Scope,
        branch: &str,
        who: &Principal,
    ) -> Result<Review> {
        self.propose_as(scope, branch, who, true)
            .await?
            .ok_or_else(|| anyhow::anyhow!("proposal made without a review"))
    }

    /// [`Store::propose_branch`]; `readable`: whether the proposer must read its evidence. Only the engine skips
    /// it, proposing what it held back ([`Store::stage_extracted`]) as [`EXTRACT_PROPOSER`], which reads
    /// nothing: every reader of the proposal, its owners included, is still checked on reading it.
    async fn propose_as(
        &self,
        scope: &Scope,
        branch: &str,
        who: &Principal,
        readable: bool,
    ) -> Result<Option<Review>> {
        anyhow::ensure!(
            !branch.is_empty() && branch != MAIN,
            "proposal requires a draft branch"
        );
        let ledger = self.governance_ledger(scope).await?;
        anyhow::ensure!(ledger.base(branch).is_some(), "no such branch");
        let state = self.governance_state(scope, &ledger).await?;
        let heads = sorted(ledger.heads(branch));
        let main = ledger.visible(MAIN);
        let new: HashSet<_> = ledger
            .reachable(&heads)
            .difference(&main)
            .cloned()
            .collect();
        let impact = self.governance_impact(scope, &new, &main, &state).await?;
        anyhow::ensure!(!impact.owners.is_empty(), "branch has no protected changes");
        let base = state.memory_heads(&ledger);
        let policy_revision = state.revision()?;
        let digest = auth::hex(&Sha256::digest(serde_json::to_vec(&(
            scope.to_string(),
            &base,
            &heads,
            &policy_revision,
            &impact.changes,
            &impact.evidence,
            &impact.owners,
        ))?));
        if let Some(p) = state.proposals.values().find(|p| p.digest == digest) {
            if !readable {
                return Ok(None);
            }
            self.governance_readable(scope, p, who).await?;
            return self
                .review_from(scope, &ledger, &state, p, who)
                .await
                .map(Some);
        }
        let p = Proposal {
            id: uuid::Uuid::new_v4().to_string(),
            branch: branch.into(),
            digest,
            base,
            heads,
            policy_revision,
            required_owners: impact.owners,
            changes: impact.changes,
            evidence: impact.evidence,
            created_by: who.user().into(),
            created_at: self.now(),
        };
        // Readability first: what a conflict would say about the branch is for those who may read it.
        if readable {
            self.governance_readable(scope, &p, who).await?;
        }
        anyhow::ensure!(
            self.branch_diff(scope, branch).await?.conflicts.is_empty(),
            "resolve branch conflicts before proposing"
        );
        self.governance_event(
            scope,
            who,
            Event::Proposal {
                proposal: p.clone(),
            },
            sorted(ledger.heads(MAIN)),
        )
        .await?;
        if !readable {
            return Ok(None);
        }
        self.proposal(scope, &p.id, who).await.map(Some)
    }

    /// Where a proposal stands, from the ledger and the stored events alone: no table is read.
    fn status_of(ledger: &Ledger, state: &State, p: &Proposal) -> Result<Standing> {
        let main = ledger.visible(MAIN);
        let published = p.heads.iter().all(|h| main.contains(h));
        let rejected = state.rejected.contains(&p.id);
        let stale_reason = state.stale_reason(ledger, p)?;
        let status = if published {
            "published"
        } else if rejected {
            "rejected"
        } else if stale_reason.is_some() {
            "stale"
        } else if state.accepted(p) {
            "approved"
        } else {
            "pending_review"
        };
        // When it reached main: the earliest main row that brought a head in (the merge, or the head itself).
        let published_at = published
            .then(|| {
                ledger
                    .rows
                    .iter()
                    .filter(|r| r.branch == MAIN && main.contains(&r.commit_id))
                    .filter(|r| {
                        p.heads.contains(&r.commit_id)
                            || r.parents.iter().any(|x| p.heads.contains(x))
                    })
                    .map(|r| r.recorded_at)
                    .min()
            })
            .flatten();
        let updated_at = state
            .updated
            .get(&p.id)
            .copied()
            .unwrap_or(p.created_at)
            .max(published_at.unwrap_or(i64::MIN));
        Ok(Standing {
            status,
            rejected,
            stale_reason: (status == "stale").then_some(stale_reason).flatten(),
            published_at,
            updated_at,
        })
    }

    /// The review of `p` for a reader who may read it (checked by the caller).
    async fn review_from(
        &self,
        scope: &Scope,
        ledger: &Ledger,
        state: &State,
        p: &Proposal,
        who: &Principal,
    ) -> Result<Review> {
        let s = Self::status_of(ledger, state, p)?;
        Ok(Review {
            proposal: self.with_before(scope, ledger, who, p.clone()).await?,
            approvals: state.approvals.get(&p.id).cloned().unwrap_or_default(),
            rejected: s.rejected,
            status: s.status.into(),
            decisions: state.decisions.get(&p.id).cloned().unwrap_or_default(),
            stale_reason: s.stale_reason,
            published_at: s.published_at,
            updated_at: s.updated_at,
            evidence_details: self.evidence_details(scope, p).await?,
        })
    }

    /// Each fact row with `before`: what main said for its entity and predicate when the owners reviewed it, as
    /// this reader may read it (null when nothing was there, or when its sources are closed to them). That is main
    /// at the proposal's base: a decision needs the base to still be main's, so a pending proposal reads main as
    /// it is now, and a decided one keeps reading what it was decided against, not what it changed main to.
    /// A predicate that holds several values (`many`) is added to, never replaced: `before` is the value itself
    /// when main held it already (unchanged), else null (new), and `held` lists the other values main held.
    /// Computed per reader, never stored: the proposal's rows are the same for everyone, what main holds is not.
    async fn with_before(
        &self,
        scope: &Scope,
        ledger: &Ledger,
        who: &Principal,
        mut p: Proposal,
    ) -> Result<Proposal> {
        let wanted: HashSet<(String, String)> = p
            .changes
            .iter()
            .filter(|c| c["kind"] == "fact")
            .filter_map(|c| {
                Some((
                    c["entity"].as_str()?.to_string(),
                    c["predicate"].as_str()?.to_string(),
                ))
            })
            .collect();
        if wanted.is_empty() {
            return Ok(p);
        }
        let ns = scope.namespace();
        let (vis, rows, closure_rows) = tokio::try_join!(
            self.visibility(scope, MAIN),
            self.rows(&ns, FACTS),
            self.side_rows(&ns, CLOSURES)
        )?;
        // Main at the base: the commits it reached, and its time, past which nothing had ended yet.
        let at_base = ledger.reachable(&p.base);
        let times = ledger.times();
        let base_at = p
            .base
            .iter()
            .filter_map(|c| times.get(c.as_str()).copied())
            .max()
            .unwrap_or(i64::MIN);
        // The closures main had at the base, newest recorded first. One committed later, even with an earlier
        // end, wasn't there when the owners reviewed.
        let mut closed: HashMap<String, Vec<(i64, i64, String)>> = HashMap::new();
        for b in closure_rows.iter() {
            let (commit, fid, ep) = (
                strings(b, "commit_id"),
                strings(b, "fact_id"),
                strings(b, "episode_id"),
            );
            let (end, recorded) = (timestamps(b, "valid_to"), timestamps(b, "recorded_at"));
            for i in 0..b.num_rows() {
                if at_base.contains(&commit[i])
                    && let Some(t) = end[i]
                {
                    closed.entry(fid[i].clone()).or_default().push((
                        recorded[i].unwrap_or(i64::MIN),
                        t,
                        ep[i].clone(),
                    ));
                }
            }
        }
        for v in closed.values_mut() {
            v.sort_by_key(|a| std::cmp::Reverse(a.0));
        }
        // Whether the fact no longer held on main at the base, for this reader: a merge set it aside (it never
        // held, whoever reads), or its stated end or the newest closure they can see came by then (as
        // `Vis::valid_to`, over the closures at the base).
        let ended = |f: &Fact| {
            let list = closed
                .get(&f.fact_id)
                .map(Vec::as_slice)
                .unwrap_or_default();
            if list.iter().any(|(_, _, e)| vis.merges.contains(e)) {
                return true;
            }
            let end = list
                .iter()
                .find(|(_, _, e)| vis.can_see_episode(e, who))
                .map(|(_, t, _)| *t);
            match (f.valid_to, end) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            }
            .is_some_and(|t| t <= base_at)
        };
        let schema = vis.schema.clone();
        let many = |entity: &str, predicate: &str| {
            schema.as_deref().is_none_or(|s| {
                s.card(s.entity_type(entity), predicate) == crate::query::schema::Card::Many
            })
        };
        let mut newest: HashMap<(String, String), (i64, String)> = HashMap::new();
        let mut held: HashMap<(String, String), BTreeSet<String>> = HashMap::new();
        for b in rows.rows.iter() {
            for (commit, f) in decode_facts(b, "source_episodes") {
                let key = (f.entity.clone(), f.predicate.clone());
                // `allows` is read now on purpose: what was retracted or forgotten since stays gone, even here.
                if !wanted.contains(&key)
                    || !at_base.contains(&commit)
                    || !vis.allows(&commit, &f, who, None)
                    || ended(&f)
                {
                    continue;
                }
                held.entry(key.clone()).or_default().insert(f.value.clone());
                let e = newest.entry(key).or_insert((i64::MIN, String::new()));
                if f.valid_from >= e.0 {
                    *e = (f.valid_from, f.value.clone());
                }
            }
        }
        for c in p.changes.iter_mut().filter(|c| c["kind"] == "fact") {
            let key = (
                c["entity"].as_str().unwrap_or_default().to_string(),
                c["predicate"].as_str().unwrap_or_default().to_string(),
            );
            if many(&key.0, &key.1) {
                let value = c["value"].as_str().unwrap_or_default().to_string();
                let had = held.get(&key);
                c["before"] = if had.is_some_and(|h| h.contains(&value)) {
                    serde_json::Value::String(value.clone())
                } else {
                    serde_json::Value::Null
                };
                c["many"] = serde_json::Value::Bool(true);
                c["held"] = serde_json::json!(
                    had.into_iter()
                        .flatten()
                        .filter(|v| **v != value)
                        .collect::<Vec<_>>()
                );
            } else {
                c["before"] = newest
                    .get(&key)
                    .map(|(_, v)| serde_json::Value::String(v.clone()))
                    .unwrap_or(serde_json::Value::Null);
            }
        }
        Ok(p)
    }

    /// Each evidence episode's source and time, from the rows the proposal's branch committed.
    async fn evidence_details(&self, scope: &Scope, p: &Proposal) -> Result<Vec<EvidenceRef>> {
        let ns = scope.namespace();
        let vis = self.visibility(scope, &p.branch).await?;
        let mut out: BTreeMap<String, EvidenceRef> = BTreeMap::new();
        for b in self.rows(&ns, EPISODES).await?.rows.iter() {
            let (commit, id, source) = (
                strings(b, "commit_id"),
                strings(b, "episode_id"),
                strings(b, "source"),
            );
            let at = timestamps(b, "occurred_at");
            for i in 0..b.num_rows() {
                if vis.committed.contains(&commit[i]) && p.evidence.contains(&id[i]) {
                    out.entry(id[i].clone()).or_insert_with(|| EvidenceRef {
                        id: id[i].clone(),
                        source: source[i].clone(),
                        occurred_at: at[i].unwrap_or_default(),
                        readable: true,
                    });
                }
            }
        }
        Ok(p.evidence
            .iter()
            .map(|id| {
                out.remove(id).unwrap_or_else(|| EvidenceRef {
                    id: id.clone(),
                    source: String::new(),
                    occurred_at: 0,
                    readable: true,
                })
            })
            .collect())
    }

    /// The proposals this reader may see (all of whose evidence they may read), newest activity first;
    /// `entity` keeps only those that change it.
    pub async fn list_proposals(
        &self,
        scope: &Scope,
        who: &Principal,
        entity: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ProposalSummary>> {
        let ledger = self.governance_ledger(scope).await?;
        let state = self.governance_state(scope, &ledger).await?;
        let mut out = Vec::new();
        for p in state.proposals.values() {
            let entities = entities_of(p);
            if entity.is_some_and(|e| !entities.iter().any(|x| x == e)) {
                continue;
            }
            // A proposal whose evidence the reader can't read is not theirs to know about.
            if self.governance_readable(scope, p, who).await.is_err() {
                continue;
            }
            let s = Self::status_of(&ledger, &state, p)?;
            out.push(ProposalSummary {
                id: p.id.clone(),
                branch: p.branch.clone(),
                digest: p.digest.clone(),
                status: s.status.into(),
                required_owners: p.required_owners.clone(),
                approvals: state.approvals.get(&p.id).cloned().unwrap_or_default(),
                rejected_by: state
                    .decisions
                    .get(&p.id)
                    .and_then(|ds| ds.iter().find(|d| !d.approve))
                    .map(|d| d.user.clone()),
                created_by: p.created_by.clone(),
                created_at: p.created_at,
                updated_at: s.updated_at,
                entities,
                changes: p.changes.len(),
                first: p.changes.iter().find(|c| c["kind"] == "fact").map(|c| {
                    serde_json::json!({"entity": c["entity"], "predicate": c["predicate"],
                        "value": c["value"]})
                }),
                stale_reason: s.stale_reason,
            });
        }
        out.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        out.truncate(limit);
        Ok(out)
    }

    /// The entities of main as this reader sees them, linked where a fact names another entity, with
    /// the owners and the open proposals drawn over them.
    pub async fn entity_graph(&self, scope: &Scope, who: &Principal) -> Result<Graph> {
        let ns = scope.namespace();
        let ledger = self.governance_ledger(scope).await?;
        let state = self.governance_state(scope, &ledger).await?;
        let (vis, rows) = tokio::try_join!(self.visibility(scope, MAIN), self.rows(&ns, FACTS))?;
        // Every fact the reader may read, once each, as they see it.
        let mut seen = HashSet::new();
        let mut facts: Vec<Fact> = Vec::new();
        for b in rows.rows.iter() {
            for (commit, f) in decode_facts(b, "source_episodes") {
                if vis.committed.contains(&commit)
                    && vis.allows(&commit, &f, who, None)
                    && seen.insert(f.fact_id.clone())
                {
                    facts.push(vis.annotate(f, who));
                }
            }
        }
        let now = self.now();
        let current = |f: &Fact| f.valid_to.is_none_or(|t| t > now);
        let entities: BTreeSet<String> = facts
            .iter()
            .filter(|f| current(f))
            .flat_map(|f| std::iter::once(f.entity.clone()).chain(f.value_ref.clone()))
            .collect();
        let mut counts: HashMap<&str, usize> = HashMap::new();
        let mut edges: Vec<GraphEdge> = Vec::new();
        let mut linked: HashSet<(String, String, String)> = HashSet::new();
        for f in facts.iter().filter(|f| current(f)) {
            *counts.entry(f.entity.as_str()).or_default() += 1;
            let to = f
                .value_ref
                .clone()
                .or_else(|| entities.contains(&f.value).then(|| f.value.clone()));
            if let Some(to) = to
                && to != f.entity
                && linked.insert((f.entity.clone(), to.clone(), f.predicate.clone()))
            {
                edges.push(GraphEdge {
                    from: f.entity.clone(),
                    to,
                    predicate: f.predicate.clone(),
                    pending: None,
                });
            }
        }
        // Open proposals the reader may see: what they change, and the links they would add.
        let mut pending: HashMap<String, Vec<String>> = HashMap::new();
        for p in state.proposals.values() {
            if !matches!(
                Self::status_of(&ledger, &state, p)?.status,
                "pending_review" | "approved" | "stale"
            ) || self.governance_readable(scope, p, who).await.is_err()
            {
                continue;
            }
            for e in entities_of(p) {
                pending.entry(e).or_default().push(p.id.clone());
            }
            for c in &p.changes {
                let (Some(from), Some(to)) = (c["entity"].as_str(), c["value"].as_str()) else {
                    continue;
                };
                let predicate = c["predicate"].as_str().unwrap_or_default();
                if entities.contains(to)
                    && from != to
                    && linked.insert((from.into(), to.into(), predicate.into()))
                {
                    edges.push(GraphEdge {
                        from: from.into(),
                        to: to.into(),
                        predicate: predicate.into(),
                        pending: Some(p.id.clone()),
                    });
                }
            }
        }
        let mut all: BTreeSet<String> = entities;
        all.extend(pending.keys().cloned());
        let nodes = all
            .into_iter()
            .map(|id| GraphNode {
                kind: id
                    .split_once(':')
                    .map(|(t, _)| t)
                    .unwrap_or("_")
                    .to_string(),
                owner: state.owners.get(&id).map(|o| o.user.clone()),
                facts: counts.get(id.as_str()).copied().unwrap_or_default(),
                pending: pending.remove(&id).unwrap_or_default(),
                id,
            })
            .collect();
        Ok(Graph { nodes, edges })
    }

    pub async fn proposal(&self, scope: &Scope, id: &str, who: &Principal) -> Result<Review> {
        let ledger = self.governance_ledger(scope).await?;
        let state = self.governance_state(scope, &ledger).await?;
        let p = state
            .proposals
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("no such proposal"))?;
        self.governance_readable(scope, p, who).await?;
        self.review_from(scope, &ledger, &state, p, who).await
    }

    /// Store the authenticated owner's decision. Publishing is a separate idempotent merge, so a lost
    /// HTTP response or a restart after approval can safely retry it through the ordinary merge gate.
    pub async fn review_proposal(
        &self,
        scope: &Scope,
        id: &str,
        digest: &str,
        who: &Principal,
        approve: bool,
        note: Option<&str>,
    ) -> Result<Review> {
        let ledger = self.governance_ledger(scope).await?;
        let state = self.governance_state(scope, &ledger).await?;
        let p = state
            .proposals
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("no such proposal"))?;
        let user = auth::norm_id(who.user());
        anyhow::ensure!(
            p.required_owners.contains(&user),
            "only a required owner may review this proposal"
        );
        anyhow::ensure!(
            note.is_none_or(|n| n.len() <= 2000),
            "note is too long (2000 bytes at most)"
        );
        anyhow::ensure!(p.digest == digest, "proposal digest changed");
        self.governance_readable(scope, p, who).await?;
        if p.heads.iter().all(|h| ledger.visible(MAIN).contains(h)) {
            return self.review_from(scope, &ledger, &state, p, who).await;
        }
        anyhow::ensure!(
            state.current(&ledger, p)?,
            "proposal is stale; propose the current revision"
        );
        anyhow::ensure!(!state.rejected.contains(id), "proposal was rejected");
        if !approve || !state.approvals.get(id).is_some_and(|a| a.contains(&user)) {
            self.governance_event(
                scope,
                who,
                Event::Decision {
                    proposal: id.into(),
                    digest: digest.into(),
                    user,
                    approve,
                    note: note
                        .filter(|n| !n.trim().is_empty())
                        .map(|n| n.trim().to_string()),
                },
                sorted(ledger.heads(MAIN)),
            )
            .await?;
        }
        let review = self.proposal(scope, id, who).await?;
        if review.status == "approved" {
            self.merge(scope, &review.proposal.branch, who.user())
                .await?;
        }
        self.proposal(scope, id, who).await
    }

    /// Called inside both ledger CAS loops, after rows are staged but before they become visible.
    pub(crate) async fn authorize_publication(
        &self,
        scope: &Scope,
        commit: &str,
        parents: &[String],
        ledger: &Ledger,
    ) -> Result<()> {
        let state = self.governance_state(scope, ledger).await?;
        if state.owners.is_empty() {
            return Ok(());
        }
        let main = ledger.visible(MAIN);
        let mut new: HashSet<_> = ledger
            .reachable(parents)
            .difference(&main)
            .cloned()
            .collect();
        new.insert(commit.into());
        let impact = self.governance_impact(scope, &new, &main, &state).await?;
        if impact.owners.is_empty() {
            return Ok(());
        }
        for p in state.proposals.values() {
            if !state.accepted(p) || !state.current(ledger, p)? {
                continue;
            }
            let allowed: HashSet<_> = ledger
                .reachable(&p.heads)
                .difference(&main)
                .cloned()
                .collect();
            let proposed = self
                .governance_impact(scope, &allowed, &main, &state)
                .await?;
            // The merge commit itself must add no new protected rows (including resolutions).
            if new.iter().all(|c| c == commit || allowed.contains(c))
                && allowed.is_subset(&new)
                && impact.changes == proposed.changes
                && impact.owners == p.required_owners
                && proposed.changes == p.changes
            {
                return Ok(());
            }
        }
        Err(OwnerApprovalRequired.into())
    }

    /// An extraction main refused ([`OwnerApprovalRequired`]): what it read about owned entities waits for their
    /// owners, and the rest lands. The facts and closures of each episode a protected fact cites (shared evidence
    /// carries ownership, as [`Store::authorize_publication`] counts it) go to a branch named for those
    /// episodes, with a proposal for its owners made by [`EXTRACT_PROPOSER`]; the other facts, and every
    /// episode's read, commit to main, so the extractor doesn't read the batch again. The branch is written
    /// first: a failure before main's commit leaves the episodes unread, and the next run lands on the same
    /// branch (and the same proposal) instead of a new one.
    pub(crate) async fn stage_extracted(
        &self,
        scope: &Scope,
        actor: &str,
        facts: &[Fact],
        extractions: &[Extraction],
        closures: &[Closure],
        adds: Option<&schema::Schema>,
    ) -> Result<String> {
        let ledger = self.governance_ledger(scope).await?;
        let state = self.governance_state(scope, &ledger).await?;
        let main = ledger.visible(MAIN);
        let decoded: Vec<_> = self
            .governance_rows(scope, FACTS)
            .await?
            .iter()
            .flat_map(|b| decode_facts(b, "source_episodes"))
            .collect();
        let mut versions: HashMap<&str, Vec<&Fact>> = HashMap::new();
        for f in decoded.iter().map(|(_, f)| f).chain(facts) {
            versions.entry(f.fact_id.as_str()).or_default().push(f);
        }
        let evidence = evidence_owners(
            &state,
            decoded
                .iter()
                .filter(|(c, _)| main.contains(c))
                .map(|(_, f)| f)
                .chain(facts),
        );
        let protected = |id: &str| {
            versions.get(id).is_some_and(|vs| {
                vs.iter()
                    .any(|f| !required_for(&state, &evidence, f).is_empty())
            })
        };
        // The episodes held back: every one a protected fact or closure cites.
        let mut held: BTreeSet<String> = BTreeSet::new();
        for f in facts.iter().filter(|f| protected(&f.fact_id)) {
            held.extend(f.source_episodes.iter().cloned());
        }
        for c in closures.iter().filter(|c| protected(&c.fact_id)) {
            held.insert(c.episode_id.clone());
        }
        let waits =
            |f: &Fact| protected(&f.fact_id) || f.source_episodes.iter().any(|e| held.contains(e));
        let ends = |c: &Closure| protected(&c.fact_id) || held.contains(&c.episode_id);
        let (staged, landed): (Vec<Fact>, Vec<Fact>) =
            facts.iter().cloned().partition(|f| waits(f));
        let (staged_ends, landed_ends): (Vec<Closure>, Vec<Closure>) =
            closures.iter().cloned().partition(|c| ends(c));
        anyhow::ensure!(
            !staged.is_empty() || !staged_ends.is_empty(),
            "owner approval required, though no fact of this extraction is protected"
        );
        // Named for what it holds (the episodes, and the facts and closures read from them), so a retry of this
        // write finds it again, and a later read of the same episodes that says something else gets its own.
        let mut what: Vec<String> = held.iter().cloned().collect();
        what.extend(
            staged
                .iter()
                .map(|f| format!("{}|{}|{}|{}", f.entity, f.predicate, f.value, f.valid_from)),
        );
        what.extend(
            staged_ends
                .iter()
                .map(|c| format!("{}|{}|{}", c.fact_id, c.valid_to, c.episode_id)),
        );
        let branch = format!(
            "{HELD_PREFIX}{}",
            &auth::hex(&Sha256::digest(what.join(",")))[..12]
        );
        let mut reads: Vec<Extraction> = extractions
            .iter()
            .filter(|x| held.contains(&x.episode_id))
            .cloned()
            .collect();
        if reads.is_empty() {
            reads = extractions.to_vec();
        }
        if ledger.base(&branch).is_none() {
            self.make_branch(scope, &branch, actor).await?;
        }
        // Written once (a second commit would void the proposal made for the first): a retry finds the branch
        // already holding these reads.
        let extractor = &reads[0].extractor;
        let written = self.extracted_on(scope, &branch, extractor).await?;
        if !reads.iter().all(|x| written.contains(&x.episode_id)) {
            self.commit_extracted_on(scope, &branch, actor, &staged, &reads, &staged_ends, adds)
                .await?;
        }
        // A proposal that can't be made now (a conflict with main, say) leaves the branch for an admin in Branches;
        // the read still lands, so the extractor moves on.
        let proposer = Principal::new(EXTRACT_PROPOSER, &[]);
        if let Err(e) = self.propose_as(scope, &branch, &proposer, false).await {
            eprintln!("held {branch} in {scope} for its owners, without a proposal: {e:#}");
        }
        let id = match self
            .commit_full(
                scope,
                MAIN,
                actor,
                &[],
                &landed,
                extractions,
                &landed_ends,
                adds,
            )
            .await
        {
            // The guard holds more than this split counted: the rest waits on the branch too (its proposal made
            // again, the first one stale), and main takes the reads alone, which no owner holds.
            Err(e)
                if OwnerApprovalRequired::caused(&e)
                    && !(landed.is_empty() && landed_ends.is_empty()) =>
            {
                self.commit_extracted_on(
                    scope,
                    &branch,
                    actor,
                    &landed,
                    extractions,
                    &landed_ends,
                    adds,
                )
                .await?;
                if let Err(e) = self.propose_as(scope, &branch, &proposer, false).await {
                    eprintln!("held {branch} in {scope} for its owners, without a proposal: {e:#}");
                }
                self.commit_full(scope, MAIN, actor, &[], &[], extractions, &[], adds)
                    .await?
            }
            r => r?,
        };
        eprintln!(
            "held {} facts and {} closures of {} episodes in {scope} on {branch} for their owners",
            staged.len(),
            staged_ends.len(),
            held.len()
        );
        Ok(id)
    }
}
