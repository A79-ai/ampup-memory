//! Cross-scope reads. A scope whose `reads` setting names other scopes of its org (`Settings::reads`, the operator's
//! to set) is read together with them on the routes its readers search through: `/search` (and its rows),
//! `/episode`, and MCP's `search_memory` and `get_episode` (an episode, a fact or a subject by id); and advice
//! (`POST /advice`, MCP `get_advice` and a session's advice steps) routes over their skills and situations too
//! ([`crate::advice::get_across`]). Each scope is read as it is for its own readers, with the caller's principal, so
//! every episode's and document's ACL applies in its own scope as it does there; a search ranks each with the
//! caller's ranking, and the hits are merged by score, each naming its scope, the same episode (or source) found in
//! two scopes shown once. Everything else (writes, extraction, the schema, sessions, `query_memory`,
//! documents) stays in the caller's own scope, which [`Reads`] derefs to.
//! A scope with no `reads`, and every read on a branch or a snapshot, reads its own scope alone, as before.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Deref;

use anyhow::Result;
use arrow_array::Array as _;
use arrow_array::cast::AsArray;

use super::{State, ToolError, cell, writer};
use crate::people::directory::SignIn;
use crate::query::schema::Schema;
use crate::search::passages::{PassageFilter, PassageHit};
use crate::{
    Episode, Fact, FactId, MAIN, PagePin, Principal, Scope, Session, Store, freshness, search,
};

/// The sessions a read route reads: the caller's scope's, then those of the scopes its `reads` setting adds.
#[derive(Clone)]
pub(super) struct Reads {
    own: Session,
    /// The scopes `reads` adds, on main as it is now (or as a cursor pinned them), in the setting's order.
    also: Vec<Session>,
    /// What these reads returned, for the audit's `read` row ([`Reads::took`]). Shared by clones.
    seen: std::sync::Arc<std::sync::Mutex<Seen>>,
    /// What checks of claims of absence counted ([`crate::absence`]), once per read. Shared by clones.
    absent: crate::absence::Checked,
    /// The lenses of the teams the caller is a member of, when their own scope is an org ([`Reads::members_lenses`]):
    /// what they read the org's facts under. None until asked for, so a read that doesn't ask gets no lens fact.
    lenses: Vec<String>,
}

/// The team lens a team scope's readers read its org under ([`crate::lens_tag`]): None for any other scope.
fn lens_of(own: &Scope) -> Option<String> {
    own.team_name().and_then(crate::lens_tag)
}

/// Items and source episodes a request's reads returned.
#[derive(Default)]
struct Seen {
    items: usize,
    episodes: Vec<String>,
    /// Episodes past the audit row's most, and those read outside the shared read path (a document, a query's session
    /// records): for whose sessions they are ([`Reads::returned`]).
    more: BTreeSet<String>,
    /// The facts of the caller's own scope these reads served, for `crate::served_checks`.
    facts: Vec<FactId>,
    /// Every fact the reads served, with the episodes it came from, for `crate::fact_reuse`.
    sources: Vec<(FactId, Vec<String>)>,
    /// The queries whose searches ranked some text by its words alone ([`Reads::ranked_by_words`]).
    by_words: BTreeSet<String>,
    /// The queries whose searches left something out, and what ([`Reads::left_out`]).
    left_out: BTreeSet<(String, search::LeftOut)>,
}

impl Deref for Reads {
    type Target = Session;
    fn deref(&self) -> &Session {
        &self.own
    }
}

/// One scope's fact search: its hits and, with `explain`, its misses; and whether it ranked with every vector it
/// would have had given longer ([`search::unembedded`]).
struct Searched {
    hits: Vec<search::Hit>,
    misses: Vec<search::Miss>,
    whole: bool,
}

/// Each scope's fact searches, kept per reader, ask and memory state ([`crate::kept_answers`]): a search asked again
/// at the same state is answered at once. Only an answer ranked with all its vectors is kept. A search whose askers all
/// went away (a timeout, a disconnect) stops ([`crate::kept_answers::Kept::stopped_unwatched`]).
static SEARCHES: std::sync::LazyLock<crate::kept_answers::Kept<Searched>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::new_if(500, |s: &Searched| s.whole).stopped_unwatched()
    });

/// The searches [`SEARCHES`] keeps, for the server's memory log: each answer's hits and misses with their facts.
pub(super) fn memory_report() -> String {
    let heap = |n: usize| if n == 0 { 0 } else { n.div_ceil(16) * 16 };
    let text = |s: &String| heap(s.capacity());
    let opt = |o: &Option<String>| o.as_ref().map_or(0, text);
    // A fact's shared strings, its share of each ([`crate::SharedStr::heap_share`]).
    let shared = |o: &Option<crate::SharedStr>| o.as_ref().map_or(0, |s| s.heap_share());
    let list = crate::fact_rows::list_share;
    let fact = |f: &Fact| {
        text(&f.value)
            + f.fact_id.heap_share()
            + f.entity.heap_share()
            + f.predicate.heap_share()
            + list(&f.source_episodes)
            + list(&f.tags)
            + [
                &f.quote,
                &f.entity_type,
                &f.value_type,
                &f.value_ref,
                &f.cite,
                &f.time_basis,
            ]
            .into_iter()
            .map(shared)
            .sum::<usize>()
            + f.typed.as_ref().map_or(0, |_| {
                heap(std::mem::size_of::<crate::TypedValue>())
                    + f.unit().map_or(0, |u| u.heap_share())
            })
    };
    let hit = |h: &search::Hit| fact(&h.fact) + opt(&h.written_by);
    let (n, bytes) = SEARCHES.held(|s| {
        heap(s.hits.capacity() * std::mem::size_of::<search::Hit>())
            + heap(s.misses.capacity() * std::mem::size_of::<search::Miss>())
            + s.hits.iter().map(hit).sum::<usize>()
            + s.misses.iter().map(|m| hit(&m.hit)).sum::<usize>()
    });
    crate::metrics::sized_part("kept searches", bytes);
    format!("kept searches {n} ({} MB)", bytes >> 20)
}

/// [`Session::search_why`], answered from [`SEARCHES`] when the same reader asked the same of the same memory state.
///
/// Kept only for main as it is now, the state read being the newest this server serves (pinned after the scope's loss
/// count and facts table were read, [`crate::kept_answers::Mark`]), and answered again only at exactly that state: the
/// same visibility state (its build, heads and removals), loss count, facts table snapshot and generation, and the
/// facts index's versions. A forget, a delete, a retraction or a narrowed ACL moves the loss count before it returns,
/// and any write moves the state, so a search asked after either is worked out again. The key names the reader
/// exactly ([`crate::kept_answers::reader_key`]) and everything the ranking reads from the ask: the query, `k`, the
/// valid time, the filter, and the ranking (its time as the day it falls on, today without one: the day is all a
/// ranking reads of it, unless it ranks by recency, which is never kept). An explanation, a cursor's page and a snapshot's read are worked
/// out as before.
#[allow(clippy::too_many_arguments)]
async fn kept_search(
    store: &Store,
    s: &Session,
    who: &Principal,
    query: &str,
    k: usize,
    valid_at: Option<i64>,
    filter: Option<&search::Filter>,
    rank: search::Rank,
    explain: bool,
) -> Result<(Vec<search::Hit>, Vec<search::Miss>)> {
    let direct = || s.search_why(store, who, query, k, valid_at, filter, rank, explain);
    let Some((at, key)) = keep_as(store, s, who, query, k, valid_at, filter, rank, explain).await?
    else {
        return direct().await;
    };
    let (store2, s2, who2, query2, filter2) = (
        store.clone(),
        s.clone(),
        who.clone(),
        query.to_string(),
        filter.cloned(),
    );
    let got = SEARCHES
        .get(
            &s.scope().namespace(),
            &key,
            at,
            false,
            move || async move {
                let before = search::unembedded();
                let (hits, misses) = s2
                    .search_why(
                        &store2,
                        &who2,
                        &query2,
                        k,
                        valid_at,
                        filter2.as_ref(),
                        rank,
                        false,
                    )
                    .await?;
                Ok(Searched {
                    hits,
                    misses,
                    whole: search::unembedded() == before,
                })
            },
        )
        .await?;
    Ok((got.hits.clone(), got.misses.clone()))
}

/// Where [`kept_search`] keeps the answer to this ask: the memory state it was worked out at and its key. None: it is
/// worked out each time (an explanation, a ranking by recency, a read not of main as it is now).
#[allow(clippy::too_many_arguments)]
async fn keep_as(
    store: &Store,
    s: &Session,
    who: &Principal,
    query: &str,
    k: usize,
    valid_at: Option<i64>,
    filter: Option<&search::Filter>,
    rank: search::Rank,
    explain: bool,
) -> Result<Option<(crate::kept_answers::At, String)>> {
    if explain || rank.classic || !s.on_main_now() || s.index_pin().is_some() {
        return Ok(None);
    }
    let mark = crate::kept_answers::Mark::read(store, s.scope()).await?;
    let now = store.lagging_visibility(s.scope(), MAIN).await?;
    if !std::ptr::eq(s.vis(), &*now) {
        return Ok(None);
    }
    let mut at = crate::kept_answers::At::of(mark, &now);
    at.heads.push(format!(
        "facts index {:?}",
        search::current_versions(store, s.scope()).await?
    ));
    // The day a query's relative time words are read as of: the ranking's, else today (as the ranking reads it).
    let day = rank
        .as_of
        .filter(|&t| t > 0 && t < i64::MAX)
        .and_then(chrono::DateTime::from_timestamp_micros)
        .map(|d| d.date_naive())
        .unwrap_or_else(|| chrono::Utc::now().date_naive());
    // A search ranked by the graph (`Rank::graph`) is kept apart from one that isn't, so switching the setting
    // changes the next answer.
    let key = format!(
        "{}\n{k}\n{valid_at:?}\n{filter:?}\n{day}\n{}\n{}\n{}\n{query}",
        crate::kept_answers::reader_key(who),
        rank.group,
        rank.diverse,
        rank.graph,
    );
    Ok(Some((at, key)))
}

/// Items read across scopes, best first, and the scope each came from where it isn't the caller's own (by fact id
/// for facts, by episode id for passages): an index into [`Reads::scope_at`].
pub(super) struct Scoped<T, K = String> {
    pub items: Vec<T>,
    pub from: HashMap<K, usize>,
}

impl Reads {
    /// The caller's own scope alone.
    pub fn alone(own: Session) -> Self {
        Reads {
            own,
            also: vec![],
            seen: Default::default(),
            absent: Default::default(),
            lenses: vec![],
        }
    }

    /// The caller's scope and those its `reads` setting names (in the directory requests are signed in by:
    /// [`Store::directory_behind`]), each this cell's, pinned on main as it is now. A
    /// session on a branch or a snapshot reads its own scope alone. A scope that can't be opened now is left out
    /// (and said in the log): the caller's own memory is still answered.
    pub async fn of(state: &State, store: &Store, own: Session) -> Self {
        if !own.on_main_now() {
            return Reads::alone(own);
        }
        let scopes: Vec<Scope> = match store.directory_behind().await {
            Ok(d) => d.dir.reads(own.scope()),
            Err(e) => {
                eprintln!(
                    "reads of {}: directory unavailable: {}",
                    own.scope(),
                    writer::redacted(&e)
                );
                vec![]
            }
        };
        let scopes: Vec<Scope> = scopes.into_iter().filter(cell::mine).collect();
        if scopes.is_empty() {
            return Reads::alone(own);
        }
        // As the caller's own session is pinned (`workspace::read_session`): main's last state while the next is
        // built, never one holding what was taken away, so a read never waits on another scope's build.
        let pinned =
            futures::future::join_all(scopes.iter().map(|s| store.pin_lagging(s, MAIN))).await;
        let mut also = vec![];
        for (scope, p) in scopes.into_iter().zip(pinned) {
            match p {
                Ok(s) => {
                    // Kept warm while it is read (`keep_warm`).
                    state.read(&scope);
                    state.served.lock().unwrap().insert(scope);
                    also.push(s);
                }
                Err(e) => eprintln!(
                    "{} also reads {scope}, unavailable now: {}",
                    own.scope(),
                    writer::redacted(&e)
                ),
            }
        }
        Reads {
            own,
            also,
            seen: Default::default(),
            absent: Default::default(),
            lenses: vec![],
        }
    }

    /// These reads, with the caller `user` (signed in as `via`) reading their own org under the lens of every team
    /// of it the directory says they are in ([`Directory::access`]: their own memberships and what their provider's
    /// groups give them), so a session not pinned to a team still gets their teams' lens facts. Nothing changes for
    /// a caller whose own scope isn't an org, or on a branch or a snapshot; and where the directory can't be read,
    /// they read without a lens (fail closed).
    pub async fn members_lenses(mut self, store: &Store, user: &str, via: &SignIn) -> Self {
        let own = self.own.scope();
        if !self.own.on_main_now() || own.team_name().is_some() {
            return self;
        }
        let Some(org) = own.org_name() else {
            return self;
        };
        let dir = match store.directory_behind().await {
            Ok(d) => d,
            Err(e) => {
                eprintln!(
                    "lenses of {user} in {own}: directory unavailable: {}",
                    writer::redacted(&e)
                );
                return self;
            }
        };
        if let Some(a) = dir.dir.access(user, via).get(org) {
            self.lenses = a
                .teams
                .iter()
                .filter(|t| {
                    dir.dir
                        .orgs
                        .get(org)
                        .is_some_and(|o| o.teams.contains_key(*t))
                })
                .filter_map(|t| crate::lens_tag(t))
                .collect();
        }
        self
    }

    /// Note what a read returned: `items` of them, from these episodes.
    fn note<'a>(&self, items: usize, ids: impl Iterator<Item = &'a str>) {
        let mut s = self.seen.lock().unwrap();
        s.items += items;
        for id in ids {
            if s.episodes.len() >= crate::audit::MAX_READ_IDS {
                s.more.insert(id.to_string());
            } else if !s.episodes.iter().any(|e| e == id) {
                s.episodes.push(id.to_string());
            }
        }
    }

    /// Note that a search for `query` ranked some text by its words alone ([`search::passages::Found::by_words`]).
    pub fn note_by_words(&self, query: &str) {
        self.seen.lock().unwrap().by_words.insert(query.to_string());
    }

    /// Whether these reads' search for `query` ranked some text by its words alone, in any scope read: such a row's
    /// score doesn't compare with the others', and what says the same in other words may be missing.
    pub fn ranked_by_words(&self, query: &str) -> bool {
        self.seen.lock().unwrap().by_words.contains(query)
    }

    /// Note that a search for `query` left `what` out.
    pub fn note_left_out(&self, query: &str, what: search::LeftOut) {
        let mut s = self.seen.lock().unwrap();
        s.left_out.insert((query.to_string(), what));
    }

    /// What these reads' search for `query` left out, in any scope read: its answer is partial, and says so without
    /// naming the scope or the error (the server's log has both).
    pub fn left_out(&self, query: &str) -> Vec<search::LeftOut> {
        let s = self.seen.lock().unwrap();
        let of = s.left_out.iter().filter(|(q, _)| q == query);
        of.map(|(_, w)| *w).collect()
    }

    /// Note a document read by its key: one item, its version's episode.
    pub fn read_document(&self, episode: &str) {
        let mut s = self.seen.lock().unwrap();
        s.items += 1;
        s.more.insert(episode.to_string());
    }

    /// Note the records of sessions a query answered with, for a reader of all of the org's memory: anyone else's
    /// query answers with no other person's.
    pub fn read_query(&self, who: &Principal, answer: &serde_json::Value) {
        if !who.reads_all() {
            return;
        }
        let mut ids = vec![];
        super::session_reads::named(answer, &mut ids);
        for id in ids {
            if let Ok(Some(e)) = search::passages::resolve_episode(self.vis(), who, &id) {
                self.read_document(&e);
            }
        }
    }

    /// Every episode the reads so far returned, those no `read` row's ids hold too.
    pub fn returned(&self) -> Vec<String> {
        let s = self.seen.lock().unwrap();
        s.episodes.iter().chain(&s.more).cloned().collect()
    }

    /// These reads with nothing noted yet: for one call of several that share them.
    pub fn apart(&self) -> Self {
        Reads {
            seen: Default::default(),
            ..self.clone()
        }
    }

    /// What the reads so far returned: how many items, and the episodes they were from.
    pub fn took(&self) -> (usize, Vec<String>) {
        let s = self.seen.lock().unwrap();
        (s.items, s.episodes.clone())
    }

    /// The facts of the caller's own scope the reads so far served (`crate::served_checks`).
    pub fn served_facts(&self) -> Vec<FactId> {
        self.seen.lock().unwrap().facts.clone()
    }

    /// Every fact the reads so far served, with the episodes it came from (`crate::fact_reuse`).
    pub fn served_sources(&self) -> Vec<(FactId, Vec<String>)> {
        self.seen.lock().unwrap().sources.clone()
    }

    /// The reader `who` reads session `s` as: under the caller's team's lens ([`crate::Principal::with_lens`]) where
    /// `s` is that team's own org, read through the team; under the lenses of their teams where `s` is their own org
    /// ([`Reads::members_lenses`]); as `who` everywhere else. A read that doesn't ask reads the org without a lens,
    /// so it never gets a lens fact (fail closed).
    pub fn reader(&self, s: &Session, who: &Principal) -> Principal {
        let own = self.own.scope();
        let org = own.org_name().and_then(|o| Scope::org(o).ok());
        if Some(s.scope()) != org.as_ref() {
            return who.clone();
        }
        match lens_of(own) {
            Some(tag) => who.clone().with_lens(&tag),
            None if s.scope() == own => self
                .lenses
                .iter()
                .fold(who.clone(), |w, tag| w.with_lens(tag)),
            None => who.clone(),
        }
    }

    /// The scopes read besides the caller's own, in the setting's order: what `get_advice` also routes over.
    pub fn also(&self) -> &[Session] {
        &self.also
    }

    /// Whether more than the caller's own scope is read.
    pub fn fans_out(&self) -> bool {
        !self.also.is_empty()
    }

    /// Every session read, the caller's own first.
    pub fn sessions(&self) -> impl Iterator<Item = &Session> {
        std::iter::once(&self.own).chain(&self.also)
    }

    pub fn session_at(&self, i: usize) -> &Session {
        match i {
            0 => &self.own,
            i => &self.also[i - 1],
        }
    }

    pub fn scope_at(&self, i: usize) -> &Scope {
        self.session_at(i).scope()
    }

    /// The scopes read, as their names: for a cursor's fingerprint, and a search's answer.
    pub fn scope_names(&self) -> Vec<String> {
        self.sessions().map(|s| s.scope().to_string()).collect()
    }

    /// The scope an item of `from` (by its key) came from.
    pub fn scope_of<K, Q>(&self, from: &HashMap<K, usize>, key: &Q) -> &Scope
    where
        K: std::borrow::Borrow<Q> + std::hash::Hash + Eq,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        self.scope_at(from.get(key).copied().unwrap_or(0))
    }

    /// What a page read, for its cursor: each scope's pin, as of `at`.
    pub async fn pins(&self, store: &Store, at: i64) -> Result<Vec<PagePin>> {
        futures::future::try_join_all(self.sessions().map(|s| s.page_pin(store, at))).await
    }

    /// These reads as a cursor's first page read them: each scope pinned as it was then.
    pub async fn resume(&self, store: &Store, pins: &[PagePin]) -> Result<Reads> {
        if pins.len() != 1 + self.also.len() {
            return Err(ToolError("cursor belongs to a different search".into()).into());
        }
        let own = self.own.resume(store, &pins[0]).await?;
        let also = futures::future::try_join_all(
            self.also
                .iter()
                .zip(&pins[1..])
                .map(|(s, p)| s.resume(store, p)),
        )
        .await?;
        Ok(Reads {
            own,
            also,
            seen: self.seen.clone(),
            absent: self.absent.clone(),
            lenses: self.lenses.clone(),
        })
    }

    /// The top `k` facts for `query` across the scopes read: each scope searched with `rank` (the caller's) and
    /// `filter`, merged by score with each scope's own order kept, a fact citing an episode (by id or source) a
    /// fact kept from another scope cites left out. The caller's own scope alone is searched as it always was.
    #[allow(clippy::too_many_arguments)]
    pub async fn search(
        &self,
        store: &Store,
        who: &Principal,
        query: &str,
        k: usize,
        valid_at: Option<i64>,
        filter: Option<&search::Filter>,
        rank: search::Rank,
    ) -> Result<Scoped<search::Hit, FactId>> {
        let (hits, _) = self
            .search_why(store, who, query, k, valid_at, filter, rank, false)
            .await?;
        Ok(hits)
    }

    /// [`Reads::search`], and with `explain` each scope's candidates the caller may read that aren't hits, and why
    /// ([`search::search_why`]), each with the index of the scope it is from ([`Reads::scope_at`]); read across
    /// scopes, a hit of one scope that the merge left out is one too, cut below.
    #[allow(clippy::too_many_arguments)]
    pub async fn search_why(
        &self,
        store: &Store,
        who: &Principal,
        query: &str,
        k: usize,
        valid_at: Option<i64>,
        filter: Option<&search::Filter>,
        rank: search::Rank,
        explain: bool,
    ) -> Result<(Scoped<search::Hit, FactId>, Vec<(usize, search::Miss)>)> {
        let one = move |s: &Session| {
            let who = self.reader(s, who);
            let s = s.clone();
            async move { kept_search(store, &s, &who, query, k, valid_at, filter, rank, explain).await }
        };
        if !self.fans_out() {
            let (items, missed) = one(&self.own).await?;
            let missed = missed.into_iter().map(|m| (0, m)).collect();
            return self
                .combine(store, vec![items], missed, None, k, explain)
                .await;
        }
        let (own, also) = tokio::join!(
            one(&self.own),
            futures::future::join_all(self.also.iter().map(one))
        );
        let mut missed: Vec<(usize, search::Miss)> = vec![];
        let own = own.map(|(hits, m)| {
            missed.extend(m.into_iter().map(|m| (0, m)));
            hits
        });
        let also: Vec<Result<Vec<search::Hit>>> = also
            .into_iter()
            .enumerate()
            .map(|(i, r)| {
                r.map(|(hits, m)| {
                    missed.extend(m.into_iter().map(|m| (i + 1, m)));
                    hits
                })
            })
            .collect();
        let lists = self.lists(own?, also, "search", query);
        self.combine(store, lists, missed, None, k, explain).await
    }

    /// The graph walk alone ([`Session::search_walk`]) from the entities `origins`, in every scope read: the facts one
    /// link from them, ranked against `query`, each scope's merged as [`Reads::combine_unserved`] merges a fact
    /// search's, every hit kept. A scope whose walk fails has none, as in [`Reads::search_why`]. Not noted as
    /// returned: the caller leaves some out, and notes what it returns ([`Reads::served`]).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn walk(
        &self,
        store: &Store,
        who: &Principal,
        query: &str,
        origins: &[String],
        k: usize,
        valid_at: Option<i64>,
        filter: Option<&search::Filter>,
        rank: search::Rank,
    ) -> Result<Scoped<search::Hit, FactId>> {
        let one = move |s: &Session| {
            let who = self.reader(s, who);
            let s = s.clone();
            async move {
                s.search_walk(store, &who, query, origins, k, valid_at, filter, rank)
                    .await
            }
        };
        if !self.fans_out() {
            return Ok(Scoped {
                items: one(&self.own).await?,
                from: HashMap::new(),
            });
        }
        let (own, also) = tokio::join!(
            one(&self.own),
            futures::future::join_all(self.also.iter().map(one))
        );
        let lists = self.lists(own?, also, "graph walk", query);
        let (hits, _) = self
            .combine_unserved(store, lists, vec![], None, usize::MAX, false)
            .await?;
        Ok(hits)
    }

    /// [`Reads::combine_unserved`], its hits noted as what the read returned ([`Reads::served`]).
    pub(super) async fn combine(
        &self,
        store: &Store,
        lists: Vec<Vec<search::Hit>>,
        missed: Vec<(usize, search::Miss)>,
        sources: Option<&HashMap<String, String>>,
        k: usize,
        explain: bool,
    ) -> Result<(Scoped<search::Hit, FactId>, Vec<(usize, search::Miss)>)> {
        let out = self
            .combine_unserved(store, lists, missed, sources, k, explain)
            .await?;
        self.served(&out.0.items);
        Ok(out)
    }

    /// Note fact search hits as what the read returned, with the episodes they are from (the audit row's).
    pub(super) fn served(&self, hits: &[search::Hit]) {
        self.note(hits.len(), served_episodes(hits));
    }

    /// Each scope's hits of one fact search (`lists[i]` from [`Reads::scope_at`]`(i)`, best first) and their misses,
    /// as one list: merged by score, what another scope already showed left out, the first `k` kept, and with
    /// `explain` the hits the merge left out among the misses. `sources` (each cited episode's source), when the
    /// caller read them already; else read here. Reading only the caller's own scope, its hits as they are. Not
    /// noted as returned: a caller that orders the list again and cuts it notes what it returns.
    pub(super) async fn combine_unserved(
        &self,
        store: &Store,
        lists: Vec<Vec<search::Hit>>,
        mut missed: Vec<(usize, search::Miss)>,
        sources: Option<&HashMap<String, String>>,
        k: usize,
        explain: bool,
    ) -> Result<(Scoped<search::Hit, FactId>, Vec<(usize, search::Miss)>)> {
        if !self.fans_out() {
            let items = lists.into_iter().next().unwrap_or_default();
            return Ok((
                Scoped {
                    items,
                    from: HashMap::new(),
                },
                missed,
            ));
        }
        let read;
        let sources = match sources {
            Some(s) => s,
            None => {
                read = self
                    .sources(store, &lists, |h: &search::Hit| {
                        h.fact.source_episodes.iter().map(|s| s.as_str()).collect()
                    })
                    .await?;
                &read
            }
        };
        let all: Vec<(usize, search::Hit)> = match explain {
            true => lists
                .iter()
                .enumerate()
                .flat_map(|(i, l)| l.iter().map(move |h| (i, h.clone())))
                .collect(),
            false => vec![],
        };
        let merged = dedup(
            merge(lists, |h: &search::Hit| h.score),
            |h| h.fact.source_episodes.iter().map(|s| s.as_str()).collect(),
            |_| None,
            sources,
        );
        let out = scoped(merged, k, |h| h.fact.fact_id.clone());
        if explain {
            let kept: HashSet<&FactId> = out.items.iter().map(|h| &h.fact.fact_id).collect();
            for (i, mut h) in all {
                if !kept.contains(&h.fact.fact_id) {
                    h.group.clear();
                    let cut = search::Cut::Below;
                    missed.push((i, search::Miss { hit: h, cut }));
                }
            }
        }
        Ok((out, missed))
    }

    /// The top `k` passages across the scopes read, as [`Reads::search`] merges facts: by score, a passage of an
    /// episode (by id or source) another scope's kept passage is of left out.
    #[allow(clippy::too_many_arguments)]
    pub async fn passages(
        &self,
        store: &Store,
        who: &Principal,
        text: Option<&str>,
        filter: &PassageFilter,
        k: usize,
        rank: search::Rank,
    ) -> Result<Scoped<PassageHit>> {
        let one = move |s: &Session| {
            let s = s.clone();
            async move {
                let found = search::passages::search_ranked(
                    store,
                    s.scope(),
                    s.vis(),
                    s.index_pin(),
                    who,
                    text,
                    &[],
                    filter,
                    k,
                    rank,
                )
                .await?;
                if let Some(t) = text.filter(|_| found.by_words) {
                    self.note_by_words(t);
                }
                if found.left_out {
                    self.note_left_out(text.unwrap_or(""), search::NEW_TEXT_LEFT_OUT);
                }
                anyhow::Ok(found.hits)
            }
        };
        if !self.fans_out() {
            let items = one(&self.own).await?;
            self.note(
                items.len(),
                items.iter().map(|p| p.passage.episode_id.as_str()),
            );
            return Ok(Scoped {
                items,
                from: HashMap::new(),
            });
        }
        let (own, also) = tokio::join!(
            one(&self.own),
            futures::future::join_all(self.also.iter().map(one))
        );
        let lists = self.lists(own?, also, "passage search", text.unwrap_or(""));
        let merged = dedup(
            merge(lists, |p: &PassageHit| p.score),
            |p| vec![p.passage.episode_id.as_str()],
            |p| Some(p.passage.source.as_str()),
            &HashMap::new(),
        );
        let out = scoped(merged, k, |p| p.passage.episode_id.clone());
        self.note(
            out.items.len(),
            out.items.iter().map(|p| p.passage.episode_id.as_str()),
        );
        Ok(out)
    }

    /// What arrived in the window `ask` names ([`crate::arrivals`]) across the scopes read, an episode two of them
    /// hold (by id or source) counted once, the listed ones with their titles; and the scope each listed one is from
    /// where it isn't the caller's own. Another scope that can't be read now is left out, logged and noted for `query`
    /// ([`Reads::left_out`]).
    pub async fn arrivals(
        &self,
        store: &Store,
        who: &Principal,
        ask: &crate::arrivals::Ask<'_>,
        query: &str,
    ) -> Result<(crate::arrivals::Arrivals, HashMap<String, usize>)> {
        let mut seen = HashSet::new();
        let mut out = crate::arrivals::Arrivals::default();
        let mut from = HashMap::new();
        for (i, s) in self.sessions().enumerate() {
            let one =
                crate::arrivals::of(store, s, who, ask, self.fans_out().then_some(&mut seen)).await;
            let mut a = match one {
                Ok(a) => a,
                Err(e) if i > 0 => {
                    eprintln!(
                        "arrivals in {} (read by {}) failed: {}",
                        s.scope(),
                        self.own.scope(),
                        writer::redacted(&e)
                    );
                    self.note_left_out(query, search::SCOPE_FAILED);
                    continue;
                }
                Err(e) => return Err(e),
            };
            // Untitled, they are still listed.
            if let Err(e) = crate::arrivals::titles(store, s, who, &mut a.listed).await {
                eprintln!(
                    "arrivals in {}: titles: {}",
                    s.scope(),
                    writer::redacted(&e)
                );
            }
            // A title that would say what its sayer forgot is the next line's; where that can't be read, none is given.
            let named = a.listed.iter();
            let named = named.map(|u| (u.episode_id.as_str(), u.source.as_str()));
            let less = self.with_forgotten(store, s, who, named).await;
            if let Err(e) = &less {
                eprintln!("arrivals in {}: titles: {}", s.scope(), writer::redacted(e));
            }
            for u in &mut a.listed {
                match &less {
                    Ok(less) => {
                        if let Some(body) = less.get(&u.episode_id) {
                            let title = crate::arrivals::title(&u.source, body.as_bytes()).title;
                            u.title = Some(title).filter(|t| !t.is_empty());
                        }
                    }
                    Err(_) if s.vis().may_hold_forgotten(&u.episode_id, &u.source) => {
                        u.title = None
                    }
                    Err(_) => {}
                }
            }
            if i > 0 {
                from.extend(a.listed.iter().map(|u| (u.episode_id.clone(), i)));
            }
            out.add(a, ask.list);
        }
        from.retain(|id, _| out.listed.iter().any(|u| &u.episode_id == id));
        self.note(
            out.listed.len(),
            out.listed.iter().map(|u| u.episode_id.as_str()),
        );
        Ok((out, from))
    }

    /// Each scope's list for `query`, the caller's own first; another scope's that failed is left out, logged and
    /// noted ([`Reads::left_out`]).
    fn lists<T>(
        &self,
        own: Vec<T>,
        also: Vec<Result<Vec<T>>>,
        what: &str,
        query: &str,
    ) -> Vec<Vec<T>> {
        let mut lists = vec![own];
        for (s, r) in self.also.iter().zip(also) {
            lists.push(r.unwrap_or_else(|e| {
                eprintln!(
                    "{what} in {} (read by {}) failed: {}",
                    s.scope(),
                    self.own.scope(),
                    writer::redacted(&e)
                );
                self.note_left_out(query, search::SCOPE_FAILED);
                vec![]
            }));
        }
        lists
    }

    /// The source of each episode the items of each list cite, read from that list's scope.
    async fn sources<T>(
        &self,
        store: &Store,
        lists: &[Vec<T>],
        cites: impl Fn(&T) -> Vec<&str>,
    ) -> Result<HashMap<String, String>> {
        let mut out = HashMap::new();
        for (i, list) in lists.iter().enumerate() {
            let ids: HashSet<&str> = list.iter().flat_map(&cites).collect();
            out.extend(episode_sources(store, self.scope_at(i), &ids).await?);
        }
        Ok(out)
    }

    /// An episode's body, from the first scope read that holds one the caller may read, with that scope's index.
    pub async fn episode_body(
        &self,
        store: &Store,
        who: &Principal,
        episode_id: &str,
    ) -> Result<Option<(usize, Vec<u8>)>> {
        for (i, s) in self.sessions().enumerate() {
            if let Some(b) = s.episode_body(store, who, episode_id).await? {
                self.note(1, std::iter::once(episode_id));
                return Ok(Some((i, b)));
            }
        }
        Ok(None)
    }

    /// [`Reads::episode_body`] of the episode an id a search showed names: a whole episode id, or a passage id
    /// (`<episode start>#<chunk>`) or an episode id's start, resolved in each scope read against what the caller
    /// may see there ([`search::passages::resolve_episode`]). An id that names no one episode is None.
    pub async fn episode_body_by_any_id(
        &self,
        store: &Store,
        who: &Principal,
        id: &str,
    ) -> Result<Option<(usize, Vec<u8>)>> {
        for (i, s) in self.sessions().enumerate() {
            let Ok(Some(episode_id)) = search::passages::resolve_episode(s.vis(), who, id) else {
                continue;
            };
            if let Some(b) = s.episode_body(store, who, &episode_id).await? {
                self.note(1, std::iter::once(episode_id.as_str()));
                return Ok(Some((i, b)));
            }
        }
        Ok(None)
    }

    /// These episodes as the caller may read them ([`Session::episodes`]), each from the first scope read that
    /// holds it, with that scope's index.
    pub async fn episodes(
        &self,
        store: &Store,
        who: &Principal,
        ids: &[String],
    ) -> Result<HashMap<String, (usize, Episode)>> {
        // Every scope at once: each reads only the episodes it holds and the caller may read there, so an episode
        // is read twice only where two scopes hold it. Each keeps the first scope's.
        let found = futures::future::try_join_all(
            self.sessions()
                .map(|s| s.episodes(store, who, ids))
                .collect::<Vec<_>>(),
        )
        .await?;
        let mut out: HashMap<String, (usize, Episode)> = HashMap::new();
        for (i, eps) in found.into_iter().enumerate() {
            for (id, ep) in eps {
                out.entry(id).or_insert((i, ep));
            }
        }
        self.note(out.len(), out.keys().map(String::as_str));
        Ok(out)
    }

    /// [`Reads::episodes`] as a search answers with them: each body less what its sayer forgot of it
    /// ([`crate::Vis::without_forgotten`]). What a search says of an episode it read whole comes from here.
    pub async fn episodes_to_answer(
        &self,
        store: &Store,
        who: &Principal,
        ids: &[String],
    ) -> Result<HashMap<String, (usize, Episode)>> {
        let mut found = self.episodes(store, who, ids).await?;
        for (id, (i, ep)) in found.iter_mut() {
            if let Some(body) = less_forgotten(self.session_at(*i), id, ep) {
                ep.body = body.into_bytes();
            }
        }
        Ok(found)
    }

    /// Of `episodes` (id, source), those `session` holds a forgotten sentence in, each with its body less it. Only
    /// the episodes of someone who forgot something are read.
    pub async fn with_forgotten(
        &self,
        store: &Store,
        session: &Session,
        who: &Principal,
        episodes: impl Iterator<Item = (&str, &str)>,
    ) -> Result<HashMap<String, String>> {
        let ids: Vec<String> = episodes
            .filter(|(id, source)| session.vis().may_hold_forgotten(id, source))
            .map(|(id, _)| id.to_string())
            .collect();
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let read = session.episodes(store, who, &ids).await?;
        Ok(read
            .into_iter()
            .filter_map(|(id, ep)| less_forgotten(session, &id, &ep).map(|body| (id, body)))
            .collect())
    }

    /// [`Session::read_in`] in every scope read, the caller's own first.
    pub async fn read_in(
        &self,
        store: &Store,
        who: &Principal,
        col: search::Col,
        values: &[String],
        valid_at: Option<i64>,
    ) -> Result<Vec<Fact>> {
        // Every scope at once, the caller's own first in the answer.
        let found = futures::future::try_join_all(
            self.sessions()
                .map(|s| async move {
                    let who = self.reader(s, who);
                    s.read_in(store, &who, col, values, valid_at).await
                })
                .collect::<Vec<_>>(),
        )
        .await?;
        Ok(found.into_iter().flatten().collect())
    }

    /// [`Session::read_where`] in every scope read, the caller's own first.
    pub async fn read_where(
        &self,
        store: &Store,
        who: &Principal,
        filter: &search::Filter,
        valid_at: Option<i64>,
    ) -> Result<Vec<Fact>> {
        // Every scope at once, the caller's own first in the answer.
        let found = futures::future::try_join_all(
            self.sessions()
                .map(|s| async move {
                    let who = self.reader(s, who);
                    s.read_where(store, &who, filter, valid_at).await
                })
                .collect::<Vec<_>>(),
        )
        .await?;
        Ok(found.into_iter().flatten().collect())
    }

    /// The first scope read (its index) holding episode `id` where the caller may read it.
    pub fn holder(&self, id: &str, who: &Principal) -> Option<usize> {
        self.sessions().position(|s| s.can_read_episode(id, who))
    }

    /// An episode's type, in the first scope read that holds it.
    pub fn episode_type(&self, episode: &str) -> Option<&'static str> {
        self.sessions().find_map(|s| s.vis().episode_type(episode))
    }

    /// Where a fact's words came from ([`crate::origin`]): the strongest origin of the episodes it cites, each as the
    /// first scope read that holds it says.
    pub fn fact_origin(&self, f: &crate::Fact) -> Option<crate::origin::Origin> {
        crate::origin::of_fact(f, |e| {
            self.sessions().find_map(|s| s.vis().episode_origin(e))
        })
    }

    /// How many independent sources the caller may read say what `f` says ([`crate::corroboration::count`]): `f` and
    /// the facts of `with` that give its value (of the same entity, the same value but for case, spacing and
    /// punctuation, as a search folds them), each episode as the first scope read that holds it says.
    pub fn corroboration(&self, who: &Principal, f: &Fact, with: &[&Fact]) -> usize {
        let same = |v: &str| -> String {
            v.chars()
                .filter(|c| c.is_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect()
        };
        let value = same(&f.value);
        let facts: Vec<&Fact> = std::iter::once(f)
            .chain(with.iter().copied().filter(|g| {
                g.fact_id != f.fact_id && g.entity == f.entity && same(&g.value) == value
            }))
            .collect();
        self.corroboration_of(who, &facts)
    }

    /// How many independent sources say what `facts` say, all of them giving one value ([`Reads::corroboration`]
    /// counts a fact's group this way).
    pub fn corroboration_of(&self, who: &Principal, facts: &[&Fact]) -> usize {
        let vis: Vec<&crate::Vis> = self.sessions().map(|s| s.vis()).collect();
        crate::corroboration::count(&vis, who, facts)
    }

    /// The episodes of type `kind` the caller may read, in every scope read.
    pub fn episodes_of_type(&self, kind: &str, who: &Principal) -> BTreeSet<String> {
        self.sessions()
            .flat_map(|s| s.vis().episodes_of_type(kind, who))
            .collect()
    }

    /// Each fact's feedback ([`crate::feedback::tallies`]), from every scope read: a fact's id is its own scope's.
    pub async fn tallies(
        &self,
        store: &Store,
        who: &Principal,
        facts: &[(FactId, Vec<String>)],
    ) -> Result<HashMap<FactId, crate::feedback::Tally>> {
        // These are the facts a read serves: noted for a check against what came of them (`crate::served_checks`),
        // which flags only those of the caller's own scope (feedback is per scope).
        {
            let mut s = self.seen.lock().unwrap();
            for (id, sources) in facts {
                if !s.facts.contains(id) {
                    s.facts.push(id.clone());
                }
                // And what memory stood in for (`crate::fact_reuse`), bounded as the episodes read are.
                if s.sources.len() < crate::audit::MAX_READ_IDS
                    && !s.sources.iter().any(|(f, _)| f == id)
                {
                    s.sources.push((id.clone(), sources.clone()));
                }
            }
        }
        // Feedback names what it is on as text: a fact's id, or a skill's or advice's target.
        let targets: Vec<(String, Vec<String>)> = facts
            .iter()
            .map(|(id, sources)| (id.to_string(), sources.clone()))
            .collect();
        let own = self.own.scope();
        let c = crate::served_checks::on(store, own).await;
        let mut out = crate::feedback::tallies(store, own, who, &targets, c).await?;
        for s in &self.also {
            let c = crate::served_checks::on(store, s.scope()).await;
            for (id, t) in crate::feedback::tallies(store, s.scope(), who, &targets, c).await? {
                out.entry(id).or_insert(t);
            }
        }
        Ok(out
            .into_iter()
            .map(|(id, t)| (FactId::from(id), t))
            .collect())
    }

    /// What has gone stale or overdue among `facts` (`crate::freshness`), and what the claims of absence among
    /// them come to (`crate::absence`), by fact id: a read's current facts as of `valid_at` (`i64::MAX`: now).
    /// Claims of absence are checked in every read, one over history (None) as of now; freshness marks nothing
    /// there, and nor does a scope whose own setting (or the server's) leaves them off: each fact is marked as the
    /// scope read that holds it says, not the caller's scope. The schemas of every scope read say what to mark.
    /// `whole`: the facts hold their entities' plans and statuses; else those are read beside them, so a status
    /// can read overdue.
    pub async fn marks(
        &self,
        store: &Store,
        who: &Principal,
        facts: &[&Fact],
        valid_at: Option<i64>,
        whole: bool,
    ) -> Result<HashMap<FactId, freshness::Mark>> {
        let mut marks = self.fresh(store, who, facts, valid_at, whole).await?;
        crate::phases::mark("freshness done");
        marks.extend(self.absence(store, who, facts, valid_at).await);
        crate::phases::mark("absence done");
        Ok(marks)
    }

    /// The claims of absence among `facts` ([`crate::absence`]) as of `valid_at` (`i64::MAX` or None: now),
    /// counted across the scopes read as the caller may read them, by fact id.
    pub async fn absence(
        &self,
        store: &Store,
        who: &Principal,
        facts: &[&Fact],
        valid_at: Option<i64>,
    ) -> HashMap<FactId, freshness::Mark> {
        let at = valid_at
            .filter(|&t| t < i64::MAX)
            .unwrap_or_else(|| self.now());
        let sessions: Vec<&Session> = self.sessions().collect();
        crate::absence::marks(store, &sessions, who, facts, at, &self.absent).await
    }

    /// [`Reads::marks`]' freshness marks.
    async fn fresh(
        &self,
        store: &Store,
        who: &Principal,
        facts: &[&Fact],
        valid_at: Option<i64>,
        whole: bool,
    ) -> Result<HashMap<FactId, freshness::Mark>> {
        let Some(at) = valid_at.map(|t| if t == i64::MAX { self.now() } else { t }) else {
            return Ok(HashMap::new());
        };
        let held: Vec<std::sync::Arc<Schema>> = self
            .sessions()
            .filter_map(|s| s.vis().schema.clone())
            .collect();
        let schemas: Vec<&Schema> = held.iter().map(|s| s.as_ref()).collect();
        if facts.is_empty() || !freshness::any(&schemas) {
            return Ok(HashMap::new());
        }
        let mut on = vec![];
        for s in self.sessions() {
            on.push(freshness::on(store, s.scope()).await);
        }
        if !on.contains(&true) {
            return Ok(HashMap::new());
        }
        let mut beside = vec![];
        if !whole {
            let (ids, preds) = freshness::beside(&schemas, facts);
            if !ids.is_empty() {
                let lits = |v: BTreeSet<String>| v.into_iter().map(search::Lit::Str).collect();
                let only = search::Filter::And(vec![
                    search::Filter::In(search::Col::Entity, lits(ids)),
                    search::Filter::In(search::Col::Predicate, lits(preds)),
                ]);
                beside = self.read_where(store, who, &only, valid_at).await?;
                crate::phases::mark("freshness: statuses read");
            }
        }
        let have: HashSet<&FactId> = facts.iter().map(|f| &f.fact_id).collect();
        let all: Vec<&Fact> = facts
            .iter()
            .copied()
            .chain(beside.iter().filter(|f| !have.contains(&f.fact_id)))
            .collect();
        let said = crate::corroboration::Said {
            vis: self.sessions().map(|s| s.vis()).collect(),
            who,
        };
        let mut marks = freshness::marks(&schemas, &all, at, &said);
        // Only the facts of a scope that marks: a fact is its scope's, as the episodes it cites are.
        if on.contains(&false) {
            let marking: Vec<&Session> = self
                .sessions()
                .zip(&on)
                .filter_map(|(s, on)| on.then_some(s))
                .collect();
            let by_id: HashMap<&FactId, &Fact> = all.iter().map(|f| (&f.fact_id, *f)).collect();
            marks.retain(|id, _| {
                by_id.get(id).is_some_and(|f| {
                    f.source_episodes.iter().any(|e| {
                        marking
                            .iter()
                            .any(|s| s.vis().acls.contains_key(e.as_str()))
                    })
                })
            });
        }
        Ok(marks)
    }

    /// What another fact says against each of `facts` (`crate::conflicts`), by fact id, read at `valid_at` as these
    /// facts were (None, a read over history: nothing), in each scope read that keeps conflicts itself (its own
    /// setting, not the caller's scope's: a scope's records are its own), and only of a fact the caller may read too.
    pub async fn conflicts(
        &self,
        store: &Store,
        who: &Principal,
        facts: &[&Fact],
        valid_at: Option<i64>,
    ) -> Result<HashMap<FactId, crate::conflicts::Conflict>> {
        let mut out = HashMap::new();
        if facts.is_empty() || valid_at.is_none() {
            return Ok(out);
        }
        for s in self.sessions() {
            if crate::conflicts::on(store, s.scope()).await {
                out.extend(crate::conflicts::marks(store, s, who, facts, valid_at).await?);
            }
        }
        Ok(out)
    }
}

/// A cursor's pins as its text: each scope's, `~` between (a pin's text is URL-safe base64, which has none).
pub(super) fn encode_pins(pins: &[PagePin]) -> String {
    pins.iter()
        .map(PagePin::encode)
        .collect::<Vec<_>>()
        .join("~")
}

/// The pins of a cursor's text; none when it isn't one.
pub(super) fn decode_pins(text: &str) -> Option<Vec<PagePin>> {
    text.split('~').map(PagePin::decode).collect()
}

/// The lists as one, by score: each step takes the best of the lists' next items (the earlier list's on a tie), so
/// each list's own order is kept.
fn merge<T>(lists: Vec<Vec<T>>, score: impl Fn(&T) -> f32) -> Vec<(usize, T)> {
    let mut lists: Vec<std::iter::Peekable<std::vec::IntoIter<T>>> = lists
        .into_iter()
        .map(|l| l.into_iter().peekable())
        .collect();
    let mut out = vec![];
    loop {
        let mut best: Option<(usize, f32)> = None;
        for (i, l) in lists.iter_mut().enumerate() {
            if let Some(x) = l.peek() {
                let s = score(x);
                if best.is_none_or(|(_, b)| s > b) {
                    best = Some((i, s));
                }
            }
        }
        let Some((i, _)) = best else {
            return out;
        };
        out.extend(lists[i].next().map(|x| (i, x)));
    }
}

/// `merged` without what another scope already showed: an item whose episodes (by id, or by the record they are
/// of: `source` of the item itself, else `sources` of its episodes) an item kept from another scope has. A note a
/// person remembered is no record of anything but itself (its source is their own label), so only its id counts.
fn dedup<T>(
    merged: Vec<(usize, T)>,
    episodes: impl Fn(&T) -> Vec<&str>,
    source: impl Fn(&T) -> Option<&str>,
    sources: &HashMap<String, String>,
) -> Vec<(usize, T)> {
    let record = |s: &str| (!s.starts_with(crate::REMEMBER_SOURCE)).then(|| format!("source:{s}"));
    let mut held: HashMap<String, usize> = HashMap::new();
    let mut out = vec![];
    for (i, x) in merged {
        let mut keys: Vec<String> = vec![];
        for e in episodes(&x) {
            keys.push(format!("id:{e}"));
            keys.extend(sources.get(e).and_then(|s| record(s)));
        }
        keys.extend(source(&x).and_then(record));
        if keys.iter().any(|k| held.get(k).is_some_and(|&j| j != i)) {
            continue;
        }
        for k in keys {
            held.entry(k).or_insert(i);
        }
        out.push((i, x));
    }
    out
}

/// The first `k` of `merged`, and the scope of each from a scope other than the caller's own.
fn scoped<T, K: std::hash::Hash + Eq>(
    merged: Vec<(usize, T)>,
    k: usize,
    key: impl Fn(&T) -> K,
) -> Scoped<T, K> {
    let mut from = HashMap::new();
    let mut items = Vec::with_capacity(k.min(merged.len()));
    for (i, x) in merged.into_iter().take(k) {
        if i > 0 {
            from.insert(key(&x), i);
        }
        items.push(x);
    }
    Scoped { items, from }
}

/// The body of `ep` less what its sayer forgot of it, where it holds any of that.
fn less_forgotten(session: &Session, id: &str, ep: &Episode) -> Option<String> {
    let body = String::from_utf8_lossy(&ep.body);
    match session.vis().without_forgotten(id, &ep.source, &body) {
        std::borrow::Cow::Owned(less) => Some(less),
        std::borrow::Cow::Borrowed(_) => None,
    }
}

/// The sources of these episodes in `scope`, from its episodes' rows (no body is read).
pub(super) async fn episode_sources(
    store: &Store,
    scope: &Scope,
    ids: &HashSet<&str>,
) -> Result<HashMap<String, String>> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    for batches in store.episode_files(scope).await?.values() {
        for b in batches.iter() {
            let (Some(id), Some(source)) =
                (b.column_by_name("episode_id"), b.column_by_name("source"))
            else {
                continue;
            };
            // The source as the table cache holds it, as stored or coded ([`crate::Text`]).
            let id = id.as_string::<i32>();
            let source = crate::Text::of(source.as_ref()).expect("source");
            for row in 0..id.len() {
                if ids.contains(id.value(row)) {
                    out.insert(id.value(row).to_string(), source.value(row).to_string());
                }
            }
        }
    }
    Ok(out)
}

/// The episodes search hits' facts are from: each hit's own fact's first, in rank order, then those of the facts
/// each holds (`group`: the same value from other sources), which the reader is served too. Own first, so a large
/// group doesn't push a lower hit's own episodes past the audit row's cap.
fn served_episodes(hits: &[search::Hit]) -> impl Iterator<Item = &str> {
    let own = hits.iter().map(|h| &h.fact);
    let held = hits.iter().flat_map(|h| &h.group);
    own.chain(held)
        .flat_map(|f| f.source_episodes.iter().map(|s| s.as_str()))
}
