//! Owner review operations use the signed-in person and the ordinary scope resolver. An org admin may decide any
//! proposal in their org for its owners (the decision names them as an admin), but still reads no team they do not
//! belong to, and no proposal whose evidence they may not read.

use super::*;

pub(super) async fn handle(
    store: &Store,
    who: &Principal,
    via: &SignIn,
    req: &Value,
) -> Result<Value> {
    use crate::people::directory::{Directory, Invalid};
    let field = |k: &str| req[k].as_str().unwrap_or_default();
    let org = field("org");
    crate::check_name("org", org).map_err(|e| Invalid(e.to_string()))?;
    // A read is decided by the directory requests are signed in by (`Directory::behind`); a change, by the
    // directory at most the max staleness old.
    let dir = match field("op") {
        "entity_owners" | "list_proposals" | "entity_graph" | "get_proposal" | "list_conflicts"
        | "list_resolutions" => Directory::behind(store).await?,
        _ => Directory::load(store).await?,
    };
    crate::phases::mark("governance directory");
    let scope = dir.resolve(
        who.user(),
        via,
        Some(org),
        req["team"].as_str().filter(|t| !t.is_empty()),
    )?;
    let reader = as_member(who, org);
    let admin = dir.is_admin(who.user(), via, org);
    // A viewer reads the review lists and the graph, and changes nothing: no owner, proposal, decision or fact.
    let reads = matches!(
        field("op"),
        "entity_owners"
            | "list_proposals"
            | "entity_graph"
            | "get_proposal"
            | "list_conflicts"
            | "list_resolutions"
    );
    if !reads && dir.reads_only(who.user(), via, &scope) {
        return Err(crate::people::directory::Refused(format!(
            "{} only reads: they are a viewer of org {org}",
            who.user()
        ))
        .into());
    }
    // Whether its people decide between themselves (the org's `member_decisions`), and the caller is one: signed in as
    // themselves, never a key.
    let members = dir.member_decisions(org) && via.person && via.key.is_none();
    let result = match field("op") {
        "share_note" => Ok(super::note_share::handle(store, &reader, members, &scope, req).await?),
        "add_fact" | "check_conflicts" | "list_conflicts" | "resolve_conflict"
        | "list_resolutions" | "reopen_conflict" => {
            Ok(super::conflict_ops::handle(store, &reader, admin, members, &scope, req).await?)
        }
        "set_entity_owner" => serde_json::to_value(
            store
                .set_entity_owner(
                    &scope,
                    who,
                    via,
                    field("entity"),
                    field("owner"),
                    req["revision"].as_str(),
                )
                .await?,
        ),
        "remove_entity_owner" => {
            store
                .remove_entity_owner(&scope, who, via, field("entity"), field("revision"))
                .await?;
            Ok(json!({}))
        }
        "entity_owners" => serde_json::to_value(store.entity_owners_held(&scope).await?),
        "list_proposals" => {
            let limit = req["limit"].as_u64().unwrap_or(200).clamp(1, 500) as usize;
            let entity = req["entity"].as_str().filter(|e| !e.is_empty());
            // `count: true` (Studio's Home): how many wait for review, and how many of those on the caller, as the
            // list would list them ([`Store::proposals_waiting`]), from governance as this server holds it. Null
            // while one of those needs its branch's state built (built in the background): Home asks again.
            if req["count"] == true {
                let waiting = waiting_kept(store, &scope, &reader).await?;
                let waiting = waiting.as_ref();
                crate::phases::mark("proposals counted");
                // The proposals page is most often opened from Home: once counted, its list is worked out meanwhile
                // and kept for it ([`proposals_kept`]), never on this request.
                if waiting.is_some() {
                    let ahead = (store.clone(), scope.clone(), reader.clone());
                    tokio::spawn(crate::loads::later(async move {
                        let (store, scope, reader) = ahead;
                        if let Err(e) = proposals_kept(&store, &scope, &reader).await {
                            eprintln!("proposals in {scope} not listed ahead of the page: {e:#}");
                        }
                    }));
                }
                return Ok(json!({"org": org, "scope": scope.to_string(),
                    "result": {"waiting": waiting, "building": waiting.is_none()}}));
            }
            let all = proposals_kept(store, &scope, &reader).await?;
            crate::phases::mark("proposals read");
            let listed: Vec<&crate::governance::ProposalSummary> = all
                .iter()
                .filter(|p| entity.is_none_or(|e| p.entities.iter().any(|x| x == e)))
                .take(limit)
                .collect();
            serde_json::to_value(json!({"proposals": listed}))
        }
        "entity_graph" => {
            // At most `limit` entities (default 300, the most a page draws), keeping `entity` among them.
            let max = req["limit"].as_u64().unwrap_or(300).clamp(1, 2000) as usize;
            let keep = req["entity"].as_str().filter(|e| !e.is_empty());
            Ok(graph_kept(store, &scope, &reader, max, keep).await?)
        }
        "propose_branch" => serde_json::to_value(
            store
                .propose_branch(&scope, field("branch"), &reader)
                .await?,
        ),
        "get_proposal" => serde_json::to_value(
            store
                .held(store.proposal(&scope, field("proposal"), &reader))
                .await?,
        ),
        "review_proposal" => {
            let approve = match field("decision") {
                "approve" => true,
                "reject" => false,
                _ => return Err(Invalid("decision is approve or reject".into()).into()),
            };
            // A rejection ends nothing, so it takes no expiry.
            let expires_at = match approve {
                true => Some(super::conflict_ops::expiry(req)?),
                false => None,
            };
            serde_json::to_value(
                store
                    .review_proposal(
                        &scope,
                        field("proposal"),
                        field("digest"),
                        &reader,
                        approve,
                        req["note"].as_str(),
                        admin,
                        expires_at,
                    )
                    .await?,
            )
        }
        _ => unreachable!(),
    }?;
    // What an action changed (an owner, a proposal, a decision, a fact) shows on the next graph read, built then.
    if !matches!(
        field("op"),
        "entity_owners"
            | "list_proposals"
            | "entity_graph"
            | "get_proposal"
            | "list_conflicts"
            | "list_resolutions"
    ) {
        // And on the next read of the review lists, for whoever changed it first of all.
        // Named by its op, one of those matched above (never who made it, nor what it named).
        crate::kept_answers::changed(
            &scope.namespace(),
            &format!("governance op {}", field("op")),
        );
    }
    Ok(json!({"org": org, "scope": scope.to_string(), "result": result}))
}

/// Each reader's proposals, by memory state. A Studio page's read, as the count Home shows beside it ([`WAITING`]):
/// answered however old while memory lost nothing since (a proposal's own branch moving is a loss here: its heads
/// are pinned), the next worked out in the background ([`crate::kept_answers::Kept::however_old`]). Worked out on
/// the request once ten minutes had passed, a Review page opened every few hours waited seconds on it each time.
static PROPOSALS: std::sync::LazyLock<
    crate::kept_answers::Kept<Vec<crate::governance::ProposalSummary>>,
> = std::sync::LazyLock::new(|| {
    crate::kept_answers::Kept::new(500)
        .however_old()
        .sized("proposals", |l| {
            l.capacity() * std::mem::size_of::<crate::governance::ProposalSummary>()
                + l.iter()
                    .map(crate::kept_answers::serialized_bytes)
                    .sum::<usize>()
        })
});

/// Every proposal `reader` may see, newest activity first ([`Store::list_proposals`]), kept by memory state: each
/// list reads the governance tables and builds the visibility of every proposal's branch. Kept by main's state and
/// the heads of every branch a proposal is on (the only others a list reads), and only main may have moved on for a
/// kept list to answer while the next is made: a proposal's branch's change (a draft changed, evidence forgotten
/// there) is listed on the read that follows it.
pub(super) async fn proposals_kept(
    store: &Store,
    scope: &Scope,
    reader: &Principal,
) -> Result<std::sync::Arc<Vec<crate::governance::ProposalSummary>>> {
    let at = proposals_at(store, scope).await?;
    PROPOSALS
        .get(
            &scope.namespace(),
            &crate::kept_answers::reader_key(reader),
            at,
            true,
            || {
                let (store, scope, reader) = (store.clone(), scope.clone(), reader.clone());
                async move {
                    // Worked out apart from the request that asked for it, which may stop waiting: its own line when
                    // slow (300 ms or more, what a page that opens on it may wait at most), with its steps.
                    let started = std::time::Instant::now();
                    let (list, timed) = crate::phases::timed(store.held(store.list_proposals(
                        &scope,
                        &reader,
                        None,
                        usize::MAX,
                    )))
                    .await;
                    if started.elapsed() >= Duration::from_millis(300) {
                        eprintln!(
                            "slow proposals list: {scope} in {} ms ({})",
                            started.elapsed().as_millis(),
                            timed.marks
                        );
                    }
                    list
                }
            },
        )
        .await
}

/// The memory state a list or count of a scope's proposals is kept by ([`proposals_kept`]): main's state and the heads
/// of every branch a proposal is on.
async fn proposals_at(store: &Store, scope: &Scope) -> Result<crate::kept_answers::At> {
    let mark = crate::kept_answers::Mark::read(store, scope).await?;
    let vis = store.lagging_visibility(scope, crate::MAIN).await?;
    let mut at = crate::kept_answers::At::of(mark, &vis);
    at.pinned = store
        .proposal_branch_heads_held(scope)
        .await?
        .into_iter()
        .filter(|(b, _)| b != crate::MAIN)
        .map(|(b, heads)| format!("{b} {}", heads.join(",")))
        .collect();
    Ok(at)
}

/// Each reader's count of the proposals waiting for review (Studio's Home), kept by the same memory state as their
/// list ([`proposals_at`]): counting reads the governance tables and every waiting proposal's evidence (235-270 ms
/// on staging, 1.5 s while a visit's other reads run), on every Home. A count not made yet (a branch's state still
/// to build: null) is not kept. A page's number: answered however old while memory lost nothing since (a proposal's
/// own branch moving is a loss here: its heads are pinned), the next counted in the background
/// ([`crate::kept_answers::Kept::however_old`]), as Home's other parts are, so a visit long after the last isn't
/// kept waiting on it.
static WAITING: std::sync::LazyLock<crate::kept_answers::Kept<Option<crate::governance::Waiting>>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::new_if(500, Option::is_some)
            .however_old()
            .sized("proposals waiting", |_| 0)
    });

/// How many proposals wait for `reader`'s review in `scope`, and how many on them ([`Store::proposals_waiting`]),
/// kept as their list is.
pub(super) async fn waiting_kept(
    store: &Store,
    scope: &Scope,
    reader: &Principal,
) -> Result<std::sync::Arc<Option<crate::governance::Waiting>>> {
    let at = proposals_at(store, scope).await?;
    WAITING
        .get(
            &scope.namespace(),
            &crate::kept_answers::reader_key(reader),
            at,
            true,
            || {
                let (store, scope, reader) = (store.clone(), scope.clone(), reader.clone());
                async move { store.held(store.proposals_waiting(&scope, &reader)).await }
            },
        )
        .await
}

/// The entity graph of `scope` as `reader` sees it ([`Store::entity_graph`]), each node named where its id says
/// nothing (a meeting by its call's title). Drawn from the facts table's rows of snapshot `named` (the state's it is
/// kept at) or a later one.
async fn graph(
    store: &Store,
    scope: &Scope,
    reader: &Principal,
    max: usize,
    keep: Option<&str>,
    named: i64,
) -> Result<Drawn> {
    let graph = store
        .held(store.entity_graph(scope, reader, max, keep, Some(named)))
        .await?;
    let caught_up = graph.facts_read >= named;
    let graph = serde_json::to_value(graph)?;
    // The episodes, every one the reader may read, only when a node needs naming, on main's last state.
    let mut ids = vec![];
    crate::names::ids_in(&graph, &mut ids);
    let graph = match ids.is_empty() {
        true => graph,
        false => {
            let session = store.pin_lagging(scope, crate::MAIN).await?;
            let eps = crate::browse::episodes(store, &session, reader).await?;
            crate::names::attach(store, &session, reader, graph, &eps).await?
        }
    };
    Ok(Drawn { graph, caught_up })
}

/// Each reader's last graph, by scope, reader (user and every group they read as), `limit` and `entity`: never
/// shared between readers. Drawn from the facts table's rows of the snapshot its state names or a later one, and
/// kept only then ([`Drawn::caught_up`]).
static GRAPHS: std::sync::LazyLock<crate::kept_answers::Kept<Drawn>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::new(500)
            .keeping_only(|d: &Drawn| d.caught_up)
            .sized("graphs", |d: &Drawn| {
                crate::kept_answers::value_bytes(&d.graph)
            })
    });

/// A graph drawn for [`GRAPHS`].
struct Drawn {
    graph: Value,
    /// Whether the facts table's rows it was drawn from are of the snapshot the state it was asked at names
    /// ([`crate::kept_answers::Mark`]) or a later one. The state names the snapshot of the table's plan, and the rows
    /// held are refreshed apart from it, only by the reads that read them: rows that lag it hold none of the facts
    /// written since. Kept as the state's, such a graph would leave out what they say (a new thing, a new link) until
    /// main moved on again (the next write, however long after). So it is drawn from rows of that snapshot
    /// ([`crate::Store::rows_at_least`]), and one still drawn from earlier ones is answered to the asks that waited
    /// for it, never kept.
    caught_up: bool,
}

/// [`graph`], kept by memory state ([`crate::kept_answers`]): building it reads and decodes every fact the reader
/// may read, seconds in a large org. At the same state it is the same graph. Once main moved on, the kept one
/// answers at once while the new one is built in the background for the next read, but never once memory lost
/// something since it was built; only a reader's first graph (or one after a restart or a loss) is built on the
/// request.
async fn graph_kept(
    store: &Store,
    scope: &Scope,
    reader: &Principal,
    max: usize,
    keep: Option<&str>,
) -> Result<Value> {
    let mark = crate::kept_answers::Mark::read(store, scope).await?;
    let named = mark.facts_sequence();
    let vis = store.lagging_visibility(scope, crate::MAIN).await?;
    let key = format!(
        "{}\n{max}\n{}",
        crate::kept_answers::reader_key(reader),
        keep.unwrap_or_default()
    );
    let drawn = GRAPHS
        .get(
            &scope.namespace(),
            &key,
            crate::kept_answers::At::of(mark, &vis),
            true,
            || {
                let (store, scope, reader) = (store.clone(), scope.clone(), reader.clone());
                let keep = keep.map(String::from);
                async move { graph(&store, &scope, &reader, max, keep.as_deref(), named).await }
            },
        )
        .await?;
    Ok(drawn.graph.clone())
}
