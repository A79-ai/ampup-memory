//! The dream's decisions as an org's builders review them (`/admin` ops, an org admin's, beside owner review in
//! [`super::governance`]), and as each person reviews their own: a member lists, applies, dismisses and undoes the
//! decisions made in their own pass, over their own memory for them alone ([`Decision::is_of`]), and with the org's
//! `member_decisions` on, those over what the team reads that rest on their own notes or what they own ([`theirs`]:
//! one of them decides, another may take that back, and from then on it is an admin's). No other. The
//! dream applies what it is sure of and records each decision ([`crate::dream`]); a builder sees what it did and why,
//! and takes back any one of them:
//!
//! - `dream_decisions`: the scope's decisions, newest first, in pages (`limit`, `after`), filtered by `kind` (one or a
//!   list of `end`, `link`, `name`, `merge`, `share`, `prune`, `own`, `task`), `status` (`applied`, `waiting`,
//!   `undone`, `dismissed`, `released`), `entity` (those resting on a fact about it) and `since` (decided then or
//!   later, µs): what each did in plain words, the facts it rests on (`view` `mine`, the default: only decisions whose
//!   facts the admin reads as a member; `org`: the whole org's, whoever's memory each rests on), the model's reason
//!   where one was kept (for a team share, with `cites`: the ids of the notes it was shared from, never their text or
//!   who wrote them), and who reviewed it; `total` is how many the filters keep, `counts` the scope's in all (and those
//!   applied in the last seven days, and of those waiting the edits to advice). With it, the newest pass that decided
//!   something (`last_pass`), when a pass last ran at all (`last_run`: its last commit in the ledger, a change or not,
//!   and the pass it was), and whether one is running. With `passes` (1 to 100), also what became of the newest that
//!   many passes' decisions (`passes`, over the whole org's whatever the view, by `kind`, `entity` and `since` but
//!   every status): applied at once or left waiting, then undone, dismissed or applied by a person, still waiting, or
//!   released, and the rate undone and dismissed, per kind. The standing precision signal of each pass; `ampup-memory
//!   dream <scope> --report` prints the same.
//! - `undo_dream_decision`: takes back one applied decision (any of the org's, as `view` `org` lists them): an ended
//!   fact is current again, a link or a name is gone, two merged ids are two again, a team share is the people's own
//!   again, pruned versions are back (within [`crate::prune::undo_window`]).
//!   `dismiss_dream_decision` does the same for one waiting.
//!   `apply_dream_decision` applies one waiting (or one undone or dismissed before, or one the dream released once
//!   what it rests on is readable by its audience again: no pass decides it again, its parts being weighed). A
//!   released share stays released: what it rests on was forgotten or deleted.
//! - `dream_now`: a pass over the scope now, within the dream's budget ([`dream::Budget`]) and under its scope
//!   lock, in the background.
//!
//! Where no model reads the scope for facts ([`crate::extract::model_reads_in`]) the decisions about facts
//! ([`about_facts`]) are left alone: none waiting is listed or counted, none can be applied, and no pass starts. Those
//! applied before are still listed and can be undone. `extracting` in the list says which it is.
//!
//! A decision applies to whoever may read its record (an ending's closure and a name's facts cite it, a link is
//! it), so each of these is an ACL change of that one record: to its audience, or to no one ([`FORGOTTEN`]). Each is
//! recorded as a review ([`dream::REVIEWED`]: the person, the action, and what no pass may decide again), committed
//! in the person's name, and the next pass reads it: it never makes again a decision someone undid or dismissed.

use std::sync::{LazyLock, Mutex};

use super::*;
use crate::dream::{
    self, ALIASES, ENDS, MERGES, REVIEW_SOURCE, REVIEWED, WAITING_ACL, WEIGHED_ACL,
};
use crate::{AclChange, ChangedSince};
use crate::{AclTarget, DREAM_SAME, EPISODES, Episode, FACTS, FORGOTTEN, Fact, FactId};

/// Decision records one list reads at most, the newest first, beside every one still waiting for review.
const MAX_READ: usize = 2_000;
/// What the CLI's report reads at most: a one-off read, not held by a server.
const MAX_REPORT_READ: usize = 200_000;
/// What a decision's facts show of a value.
const VALUE_CHARS: usize = 300;
/// How far back from the newest decision of a record that names no pass the rest of its pass reach (µs).
const UNNAMED_PASS: i64 = 3_600_000_000;
/// The week `applied_week` counts (µs).
const WEEK_MICROS: i64 = 7 * 86_400_000_000;

/// The scopes a `dream_now` pass is running over in this process, and the last such pass that failed.
static RUNNING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
static FAILED: LazyLock<Mutex<HashMap<String, (i64, String)>>> = LazyLock::new(Default::default);

pub(super) async fn handle(
    state: &Arc<State>,
    store: &Store,
    who: &Principal,
    via: &SignIn,
    req: &Value,
) -> Result<Value> {
    use crate::people::directory::{Directory, Invalid, Refused};
    let org = req["org"].as_str().unwrap_or_default();
    crate::check_name("org", org).map_err(|e| Invalid(e.to_string()))?;
    // The list is decided by the directory requests are signed in by (`Directory::behind`); a review, by the
    // directory at most the max staleness old.
    let dir = match req["op"] == "dream_decisions" {
        true => Directory::behind(store).await?,
        false => Directory::load(store).await?,
    };
    crate::phases::mark("dream directory");
    // A member who is no admin reviews what the dream decided over their own memory, and nothing else: a person signed
    // in (a key has no memory of its own), asking for no more than their own (never the org's view, its passes'
    // outcomes, or a pass).
    let admin = dir.is_admin(who.user(), via, org);
    let own = via.person
        && via.key.is_none()
        && req["op"] != "dream_now"
        && View::of(req)? == View::Mine
        && req["passes"].is_null();
    if !admin && !own {
        return Err(Refused(format!(
            "{} may not review org {org}'s dream (only its admins may)",
            who.user()
        ))
        .into());
    }
    let scope = dir.resolve(
        who.user(),
        via,
        Some(org),
        req["team"].as_str().filter(|t| !t.is_empty()),
    )?;
    if !admin && dir.reads_only(who.user(), via, &scope) {
        return Err(Refused(format!(
            "{} only reads: they are a viewer of org {org}",
            who.user()
        ))
        .into());
    }
    // A list reads the view asked for; a review acts as the org's, so an admin acts on any decision either view shows.
    // A member reads and acts as themselves, on their own alone.
    let reader = match admin && req["op"] != "dream_decisions" {
        true => reader_of(who, org, View::Org),
        false => reader_of(who, org, View::of(req)?),
    };
    let only = (!admin).then(|| Member {
        user: crate::auth::norm_id(who.user()),
        shared: dir.member_decisions(org),
    });
    let only = only.as_ref();
    let id = req["id"].as_str().unwrap_or_default();
    let extracting = crate::extract::model_reads_by(&dir, &scope);
    let result = match req["op"].as_str().unwrap_or_default() {
        "dream_decisions" => list(store, &scope, &reader, only, extracting, req).await,
        "dream_now" if !extracting => Err(Refused(OFF.into()).into()),
        "undo_dream_decision" => {
            review(
                store,
                &scope,
                who,
                &reader,
                only,
                extracting,
                id,
                Action::Undo,
            )
            .await
        }
        "dismiss_dream_decision" => {
            review(
                store,
                &scope,
                who,
                &reader,
                only,
                extracting,
                id,
                Action::Dismiss,
            )
            .await
        }
        "apply_dream_decision" => {
            review(
                store,
                &scope,
                who,
                &reader,
                only,
                extracting,
                id,
                Action::Apply,
            )
            .await
        }
        "dream_now" => now(state, store, &scope, who).await,
        _ => unreachable!(),
    };
    // What a review changed shows on the next list, its maker's first of all: also one that failed part way.
    if req["op"] != "dream_decisions" {
        crate::kept_answers::changed(&scope.namespace(), "a dream decision reviewed");
    }
    Ok(json!({"org": org, "scope": scope.to_string(), "result": result?}))
}

/// What a refusal says where the scope's extraction is off.
pub(super) const OFF: &str =
    "extraction is off for this memory, so the dream leaves its facts as they are";

/// Whether a decision of this kind changes what facts say or are filed under, rather than a team share or a prune.
fn about_facts(kind: &str) -> bool {
    matches!(kind, "end" | "link" | "name" | "merge")
}

/// Whose of the org's decisions a list reads (`view`): the admin's own (`mine`, the default), those resting only on
/// facts they read as a member of the org, or the whole org's (`org`), whoever's memory each rests on.
#[derive(Clone, Copy, PartialEq)]
enum View {
    Mine,
    Org,
}

impl View {
    fn of(req: &Value) -> Result<Self> {
        match req["view"].as_str().unwrap_or("mine") {
            "mine" | "" => Ok(View::Mine),
            "org" => Ok(View::Org),
            _ => Err(crate::people::directory::Invalid("view is mine or org".into()).into()),
        }
    }
}

/// Who an admin reads the dream's decisions as, in `view`: a member of `org` (what it shares with everyone, and what
/// is theirs), or everyone in it ([`Principal::reading_all`]). The dream decides over the whole org's memory, so its
/// admins review all of it, whoever's memory a decision rests on: only an org's admin reaches here
/// ([`handle`], [`prime`]).
fn reader_of(who: &Principal, org: &str, view: View) -> Principal {
    let reader = as_member(who, org);
    match view {
        View::Mine => reader,
        View::Org => reader.reading_all(),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Undo,
    Dismiss,
    Apply,
}

impl Action {
    fn word(self) -> &'static str {
        match self {
            Action::Undo => "undo",
            Action::Dismiss => "dismiss",
            Action::Apply => "apply",
        }
    }
}

/// Where a decision stands, from its record's ACL and its newest review. The words are its wire status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    /// Its record waits for review ([`WAITING_ACL`]).
    Waiting,
    /// It stands: its record applies to its audience.
    Applied,
    /// Its record applies to no one, taken back by a review: `undo`, `dismiss`, or by the dream itself (`released`,
    /// once what it rests on is gone for its audience).
    Undone,
    Dismissed,
    Released,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Waiting => "waiting",
            Status::Applied => "applied",
            Status::Undone => "undone",
            Status::Dismissed => "dismissed",
            Status::Released => "released",
        }
    }

    /// Whether a reviewer may take `action` on a decision standing here. A released one may be applied again: no
    /// pass decides it again, its parts being weighed.
    fn allows(self, action: Action) -> bool {
        match self {
            Status::Waiting => matches!(action, Action::Apply | Action::Dismiss),
            Status::Applied => action == Action::Undo,
            Status::Undone | Status::Dismissed | Status::Released => action == Action::Apply,
        }
    }

    /// Never applied: what it would do rather than what it did.
    fn unapplied(self) -> bool {
        matches!(self, Status::Waiting | Status::Dismissed)
    }
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One decision as the page shows it.
#[derive(Clone)]
struct Decision {
    /// Its record (a team share: the shared note).
    id: String,
    /// What its review is filed under: the record's key, or `keep/shared/<note>`.
    key: String,
    kind: &'static str,
    status: Status,
    /// Who it applies to once applied.
    audience: String,
    /// When it was decided, and the pass it was decided in (none for a share, or a record from before passes were
    /// named).
    at: i64,
    pass: Option<i64>,
    by: String,
    /// Recorded waiting for a person (its body's `waiting`: the model was unsure), not applied at once.
    held: bool,
    /// The facts it rests on, each with its part in it, and whether the caller may read them all.
    facts: Vec<(&'static str, Fact, bool)>,
    readable: bool,
    /// A shared note's words, while it is shared.
    text: Option<String>,
    /// A prune's record (ids and sizes, [`crate::prune`]); null for any other kind.
    pruned: Value,
    /// What keeps a pass from deciding it again ([`dream::block_of`]).
    block: Option<String>,
    review: Option<Value>,
    /// How long its record's body is.
    bytes: usize,
}

/// A member who is no admin, reviewing the decisions that are theirs.
struct Member {
    /// Their id, normalized.
    user: String,
    /// Whether the org lets its people decide between themselves (`member_decisions`): those over what the team reads
    /// are theirs too, where [`theirs`] says so.
    shared: bool,
}

impl Member {
    /// Whether `d`, theirs to see, is theirs to take `action` on. Their own always. One over what the team reads: until
    /// someone else decided it, and then only to take back what another member applied, so two people never undo each
    /// other in turns, and what an admin decided stands.
    fn may(&self, d: &Decision, action: Action) -> bool {
        let Some(r) = d.review.as_ref().filter(|_| !d.is_of(&self.user)) else {
            return true;
        };
        let by = |u: &Value| u.as_str().map(crate::auth::norm_id).as_deref() == Some(&*self.user);
        r["auto"] == true
            || by(&r["by"])
            || (action == Action::Undo && r["member"] == true && r["action"] == "apply")
    }
}

/// The decisions of `ds` that are `m`'s, by id: their own ([`Decision::is_of`]), and where the org lets its people
/// decide between themselves, one over what the team reads whose facts they may all read, that is about
///
/// - things with owners: where every one of those is theirs, and no one else's;
/// - things without: where what it changes (the fact it ends, the link, the name) is from their own note, or every fact
///   it rests on is from people's own notes and one of them is theirs. A note never ends what a connector brought or a
///   key wrote by its own author's word: that stays an admin's.
async fn theirs(
    store: &Store,
    scope: &Scope,
    reader: &Principal,
    m: &Member,
    ds: &[Decision],
) -> Result<HashSet<String>> {
    let mut out: HashSet<String> = ds
        .iter()
        .filter(|d| d.is_of(&m.user))
        .map(|d| d.id.clone())
        .collect();
    let shared: Vec<&Decision> = ds
        .iter()
        .filter(|d| {
            d.readable
                && !d.facts.is_empty()
                && matches!(d.kind, "end" | "link" | "merge" | "name")
                && !d.audience.starts_with("user:")
        })
        .collect();
    if !m.shared || shared.is_empty() {
        return Ok(out);
    }
    let owners: HashMap<String, String> = store
        .entity_owners_held(scope)
        .await?
        .into_iter()
        .map(|o| (o.entity, crate::auth::norm_id(&o.user)))
        .collect();
    let cited: HashSet<String> = shared
        .iter()
        .flat_map(|d| &d.facts)
        .flat_map(|(_, f, _)| f.source_episodes.iter().map(|e| e.to_string()))
        .collect();
    let sources = store
        .pin(scope, MAIN)
        .await?
        .episode_sources(store, reader, &cited.into_iter().collect::<Vec<_>>())
        .await?;
    // Who wrote a fact: every person whose note it cites, the dream's own records aside. None where it cites anything
    // else, or something the member can't read.
    let writers = |d: &Decision, f: &Fact| -> Option<HashSet<String>> {
        let mut by = HashSet::new();
        for e in f.source_episodes.iter().filter(|e| **e != d.id) {
            let (source, _) = sources.get(e.as_str())?;
            if !source.starts_with(dream::SOURCE) {
                by.insert(super::conflict_ops::person_of(source)?);
            }
        }
        (!by.is_empty()).then_some(by)
    };
    for d in shared {
        let owned: Vec<&String> = d
            .facts
            .iter()
            .filter_map(|(_, f, _)| owners.get(f.entity.as_str()))
            .collect();
        let is = match owned.is_empty() {
            false => owned.iter().all(|o| **o == m.user),
            true => {
                let by: Vec<(bool, Option<HashSet<String>>)> = d
                    .facts
                    .iter()
                    .map(|(role, f, _)| (!matches!(*role, "by" | "keep" | "copy"), writers(d, f)))
                    .collect();
                let mine =
                    |w: &Option<HashSet<String>>| w.as_ref().is_some_and(|w| w.contains(&m.user));
                by.iter().any(|(changed, w)| *changed && mine(w))
                    || (by.iter().all(|(_, w)| w.is_some()) && by.iter().any(|(_, w)| mine(w)))
            }
        };
        if is {
            out.insert(d.id.clone());
        }
    }
    Ok(out)
}

impl Decision {
    /// Whether it is `user`'s own to review: decided over their memory for them alone (their own pass), so it applies
    /// to no one else. Never a share (the team's) or a prune (the storage's). Read from its record, which says so
    /// whoever its ACL lets read it now: one waiting, or taken back, is theirs still.
    fn is_of(&self, user: &str) -> bool {
        !matches!(self.kind, "share" | "prune")
            && self
                .audience
                .strip_prefix("user:")
                .is_some_and(|u| crate::auth::norm_id(u) == user)
    }

    /// What may be done with it now: as its status allows, except that a released share stays released. A share is
    /// released when what it rests on was forgotten or deleted, and applying one isn't checked against its parts.
    fn allows(&self, action: Action) -> bool {
        // A prune is undone, once, while its versions' text is kept: none waits, and none is applied by a person.
        if self.kind == "prune" {
            return self.status == Status::Applied
                && action == Action::Undo
                && self.pruned["until"]
                    .as_i64()
                    .is_some_and(|t| crate::now_micros() < t);
        }
        // A change to a task note taken back stays taken back: the note may have moved on since.
        if self.kind == "task" && self.status == Status::Undone {
            return false;
        }
        self.status.allows(action) && !(self.status == Status::Released && self.kind == "share")
    }
}

/// What a list of the dream's decisions reads, as one reader reads it at one memory state.
struct Listed {
    /// The decisions the reader may read, newest first.
    decisions: Vec<Decision>,
    /// When a pass last ran, as the ledger has it ([`dream::last_run`]).
    last_run: Option<(i64, Option<i64>)>,
    /// The model's reason for each of them where one was kept, by decision.
    reasons: HashMap<String, Reason>,
    /// Whether older records were left out ([`MAX_READ`]).
    capped: bool,
    /// Whether the facts table's rows it read are of the snapshot the state it was asked at names
    /// ([`crate::kept_answers::Mark`]) or a later one. The state names the snapshot of the table's plan, and the rows
    /// held are refreshed apart from it, only by the reads that read them: rows that lag it hold none of the facts
    /// written since, though the state may hold the records of the decisions that wrote them. A name's record without
    /// its fact is no decision the reader may read, and is left out; kept as the state's, such a list would leave it
    /// out until main moved on again (the next write, however long after). So the list waits for rows of that
    /// snapshot ([`crate::Store::rows_at_least`]), and one that still read earlier ones is answered to the asks that
    /// waited for it, never kept.
    caught_up: bool,
}

/// Each reader's decisions, by memory state ([`crate::kept_answers`]): reading them reads every episode and fact
/// of the scope. Only what the memory holds: whether a pass runs here now, and the counts that depend on the time,
/// are worked out on each list. Worked out from the facts table's rows of the snapshot its state names or a later
/// one, and kept only then ([`Listed::caught_up`]).
static LISTED: LazyLock<crate::kept_answers::Kept<Listed>> = LazyLock::new(|| {
    crate::kept_answers::Kept::new(200)
        .however_old()
        .keeping_only(|l: &Listed| l.caught_up)
        .sized("dream decisions", |l| {
            let opt = |o: &Option<String>| o.as_ref().map_or(0, String::capacity);
            let decision = |d: &Decision| {
                d.id.capacity()
                    + d.key.capacity()
                    + d.audience.capacity()
                    + d.by.capacity()
                    + opt(&d.text)
                    + opt(&d.block)
                    + d.facts
                        .iter()
                        .map(|(_, f, _)| crate::fact_rows::fact_heap_bytes(f))
                        .sum::<usize>()
                    + crate::kept_answers::value_bytes(&d.pruned)
                    + crate::kept_answers::option_value_bytes(&d.review)
            };
            l.decisions.capacity() * std::mem::size_of::<Decision>()
                + l.decisions.iter().map(decision).sum::<usize>()
                + l.reasons
                    .iter()
                    .map(|(k, v)| {
                        k.capacity()
                            + v.why.capacity()
                            + v.cites.iter().map(|c| c.capacity() + 24).sum::<usize>()
                            + 80
                    })
                    .sum::<usize>()
        })
});

/// Warm-up's: the decisions list of `who` (signed in by `via`) on `scope` of org `org`, as `dream_decisions` works it out
/// for them, kept on this server for their first Review page. Only for one of the org's admins as the directory says
/// now (`dream_decisions` lists for no one else), and kept by the same reader key a request keeps it by: their own
/// answer, nobody else's. Whether it was worked out (false: not an admin).
pub(super) async fn prime(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    via: &SignIn,
    org: &str,
) -> Result<bool> {
    let dir = crate::people::directory::Directory::behind(store).await?;
    if !dir.is_admin(who.user(), via, org) {
        return Ok(false);
    }
    // The org's view: Home counts it, and its banner opens Review on it.
    let reader = reader_of(who, org, View::Org);
    let mark = crate::kept_answers::Mark::read(store, scope).await?;
    let vis = store.lagging_visibility(scope, MAIN).await?;
    kept_list(
        store,
        scope,
        &reader,
        crate::kept_answers::At::of(mark, &vis),
    )
    .await?;
    Ok(true)
}

/// `reader`'s list as [`LISTED`] keeps it: the facts table's rows of snapshot `named` (the state's) or a later one.
async fn listed(store: &Store, scope: &Scope, reader: &Principal, named: i64) -> Result<Listed> {
    let started = std::time::Instant::now();
    let read = decisions(store, scope, reader, false, MAX_READ, Some(named)).await?;
    let caught_up = read.facts_read >= named;
    let decided = started.elapsed();
    let last_run = dream::last_run(store, scope, &read.vis, &read.eps).await?;
    let ran = started.elapsed();
    let capped = read.capped;
    let decisions: Vec<Decision> = read.decisions.into_iter().filter(|d| d.readable).collect();
    let ids: HashSet<&str> = decisions.iter().map(|d| d.id.as_str()).collect();
    // Through the last visibility state, as the decisions were read: a reason goes with what it cites.
    let reasons = reasons(store, scope, |id| ids.contains(id)).await?;
    // Worked out away from the request that asked (a kept answer's work), so its steps are said here when slow.
    if started.elapsed() > std::time::Duration::from_secs(1) {
        let ms = |d: std::time::Duration| d.as_millis();
        eprintln!(
            "slow dream list: {scope} in {} ms ({} decisions; episodes {}, bodies {}, facts {}, last run {}, reasons {})",
            ms(started.elapsed()),
            decisions.len(),
            ms(read.took[0]),
            ms(read.took[1]),
            ms(read.took[2]),
            ms(ran - decided),
            ms(started.elapsed() - ran)
        );
    }
    Ok(Listed {
        decisions,
        last_run,
        reasons,
        capped,
        caught_up,
    })
}

/// Bodies of the dream's records and of the reviews of them, per scope, by episode id. An episode's id is its body's
/// hash, so a body read once is the same ever after: a list reads from storage only the records new since the last.
/// Only these, the engine's own JSON naming facts by id: a team share's body (a person's words) is read for the
/// page that shows it, each time.
static BODIES: LazyLock<Mutex<HashMap<String, Bodies>>> = LazyLock::new(Default::default);

/// Episode bodies by id.
pub(crate) type Bodies = HashMap<String, Arc<Vec<u8>>>;

/// The record bodies [`BODIES`] holds, for the server's memory log.
pub(super) fn memory_report() -> String {
    let all = BODIES.lock().unwrap();
    let (mut n, mut bytes) = (0, 0);
    for (scope, held) in all.iter() {
        bytes += scope.capacity();
        for (id, body) in held {
            n += 1;
            bytes += id.capacity() + body.capacity() + 64;
        }
    }
    crate::metrics::sized_part("dream record bodies", bytes);
    format!("dream record bodies {n} ({} MB)", bytes >> 20)
}

/// The bodies of `want` (records and reviews, see [`BODIES`]): held ones as held, the rest read now. Only `want`
/// stays held, so what a list no longer shows is dropped.
async fn record_bodies(store: &Store, scope: &Scope, want: &[String]) -> Result<Bodies> {
    let key = scope.namespace();
    let missing: Vec<String> = {
        let all = BODIES.lock().unwrap();
        let held = all.get(&key);
        want.iter()
            .filter(|id| held.is_none_or(|h| !h.contains_key(*id)))
            .cloned()
            .collect()
    };
    // Held as each part is read: a read cut short (a start that waits no longer for it) leaves the rest less to read.
    for chunk in missing.chunks(256) {
        let read = store.episode_bodies(scope, chunk.to_vec()).await?;
        let mut all = BODIES.lock().unwrap();
        let held = all.entry(key.clone()).or_default();
        held.extend(read.into_iter().map(|(id, b)| (id, Arc::new(b))));
    }
    let wanted: HashSet<&str> = want.iter().map(String::as_str).collect();
    let mut all = BODIES.lock().unwrap();
    let held = all.entry(key).or_default();
    held.retain(|id, _| wanted.contains(id.as_str()));
    Ok(held.iter().map(|(id, b)| (id.clone(), b.clone())).collect())
}

/// The bodies of `ids`, suggestions of the dream's: those [`BODIES`] holds, the rest from storage. `keep`: what is read
/// is held from then on, as a list holds it, up to as many as a list reads; the next list lets go of what it doesn't
/// show. One with no text stored is left out; one that can't be read is an error.
pub(crate) async fn held_bodies(
    store: &Store,
    scope: &Scope,
    ids: Vec<String>,
    keep: bool,
) -> Result<Bodies> {
    use futures::{StreamExt, TryStreamExt};
    let mut out = Bodies::new();
    let mut unread = vec![];
    {
        let all = BODIES.lock().unwrap();
        let held = all.get(&scope.namespace());
        for id in ids {
            match held.and_then(|h| h.get(&id)) {
                Some(b) => drop(out.insert(id, b.clone())),
                None => unread.push(id),
            }
        }
    }
    let read = unread.into_iter().map(|id| async move {
        let body = store.stored_body(scope, &id).await?;
        anyhow::Ok(body.map(|b| (id, Arc::new(b))))
    });
    let read: Vec<Option<_>> = futures::stream::iter(read)
        .buffer_unordered(64)
        .try_collect()
        .await?;
    let read: Vec<(String, Arc<Vec<u8>>)> = read.into_iter().flatten().collect();
    if keep && !read.is_empty() {
        let mut all = BODIES.lock().unwrap();
        let held = all.entry(scope.namespace()).or_default();
        let room = MAX_READ.saturating_sub(held.len());
        held.extend(read.iter().take(room).cloned());
    }
    out.extend(read);
    Ok(out)
}

/// Lets go of the bodies held of `ids`, deleted now.
pub(crate) fn let_go<'a>(scope: &Scope, ids: impl Iterator<Item = &'a str>) {
    if let Some(held) = BODIES.lock().unwrap().get_mut(&scope.namespace()) {
        ids.for_each(|id| drop(held.remove(id)));
    }
}

/// Of a facts batch, the rows a list needs: facts named by id (`ids`), or citing one of `records` (a name a dream
/// gave cites its record). Read from the columns as stored, so only those rows are decoded; None: no row.
fn rows_wanted(
    b: &arrow_array::RecordBatch,
    ids: &HashSet<String>,
    records: &HashSet<&str>,
) -> Option<arrow_array::BooleanArray> {
    // As the table cache holds them, as stored or coded ([`crate::Text`]).
    let col = |n: &str| crate::text(b, n);
    let (Some(fid), Some(src)) = (col("fact_id"), col("source_episodes")) else {
        // Stored some other way: every row is decoded, as before.
        return Some(arrow_array::BooleanArray::from(vec![true; b.num_rows()]));
    };
    let mask: arrow_array::BooleanArray = (0..b.num_rows())
        .map(|i| {
            Some(
                (!fid.is_null(i) && ids.contains(fid.value(i)))
                    || (!src.is_null(i) && src.value(i).split(',').any(|e| records.contains(e))),
            )
        })
        .collect();
    (mask.true_count() > 0).then_some(mask)
}

/// The team's shares: a note enough people said, and a fact enough people's own memories showed.
fn is_share(source: &str) -> bool {
    source
        .strip_prefix(crate::REMEMBER_SOURCE)
        .and_then(|s| s.strip_prefix(':'))
        == Some(crate::origin::SHARED)
        || crate::facts_share::is_source(source)
}

/// Whether a decision's record waits for a person: the dream was unsure, and no one has applied or dismissed it.
fn is_waiting(e: &Episode) -> bool {
    e.acl.iter().any(|a| a == WAITING_ACL)
}

/// Whether an episode is a dream's record of a decision: an ending, a link, a name, a merge or a prune.
fn decided(e: &Episode) -> bool {
    e.document.as_deref().is_some_and(|d| {
        d.starts_with(ENDS)
            || d.starts_with(DREAM_SAME)
            || d.starts_with(ALIASES)
            || d.starts_with(MERGES)
            || d.starts_with(crate::prune::PRUNED)
            || d.starts_with(crate::dream_notes::OWN)
            || d.starts_with(crate::dream_notes::TASK)
    }) && e.source.starts_with(dream::SOURCE)
        && e.source != REVIEW_SOURCE
}

/// What a decision goes by, and its review names ([`REVIEWED`]): its record's document, or a share's own episode.
fn key_of(e: &Episode) -> String {
    match is_share(&e.source) {
        true => format!("{}{}", crate::keep::SHARED_KEY, e.episode_id),
        false => e.document.clone().unwrap_or_default(),
    }
}

/// Of a scope's current episodes, the decisions' records (the newest `cap` and every one still waiting, each
/// document's newest version), the newest review of each of them (by what it reviewed: when, and its episode), and
/// the episodes whose bodies a list reads ([`record_bodies`]: every record's but a share's, and every review's), and
/// whether older records were left out by the cap. Whoever reads.
#[allow(clippy::type_complexity)]
fn records_of(
    eps: &HashMap<String, Episode>,
    cap: usize,
) -> (
    Vec<&Episode>,
    HashMap<String, (i64, String)>,
    Vec<String>,
    bool,
) {
    let mut records: Vec<&Episode> = eps
        .values()
        .filter(|e| decided(e) || is_share(&e.source))
        .collect();
    records.sort_by_key(|e| std::cmp::Reverse(e.recorded_at.unwrap_or_default()));
    // The newest `cap`, and past it only the records still waiting: each is one a person may still apply or dismiss,
    // and most apply on their own once they have waited long enough ([`apply_waited`]), so none is hidden from either
    // however many decisions came after it. Of each document, its newest version only, whether the cap keeps it or
    // not: an older one was released (what it rested on went) before this was decided.
    let (mut n, mut capped) = (0, false);
    let mut seen: HashSet<&str> = HashSet::new();
    records.retain(|e| {
        n += 1;
        let newest = e.document.as_deref().is_none_or(|d| seen.insert(d));
        if n > cap && !is_waiting(e) {
            capped = true;
            return false;
        }
        newest
    });
    let mut reviews: HashMap<String, (i64, String)> = HashMap::new();
    for e in eps.values().filter(|e| e.source == REVIEW_SOURCE) {
        if let Some(k) = e.document.as_deref().and_then(|d| d.strip_prefix(REVIEWED)) {
            let at = e.recorded_at.unwrap_or_default();
            let r = reviews
                .entry(k.to_string())
                .or_insert((at, e.episode_id.clone()));
            if at > r.0 {
                *r = (at, e.episode_id.clone());
            }
        }
    }
    let mut want: Vec<String> = records
        .iter()
        .filter(|e| !is_share(&e.source))
        .map(|e| e.episode_id.clone())
        .collect();
    // Only of the records kept: a decision left out by the cap isn't shown, so nothing reads its review.
    let shown: HashSet<String> = records.iter().map(|e| key_of(e)).collect();
    reviews.retain(|k, _| shown.contains(k));
    want.extend(reviews.values().map(|(_, id)| id.clone()));
    (records, reviews, want, capped)
}

/// Read what the first list of `scope`'s decisions would read from storage whoever asks (Studio's Home asks for one
/// at every open): the bodies of the dream's records and of the reviews of them, each a read of its own. How many.
pub(super) async fn warm(store: &Store, scope: &Scope) -> Result<usize> {
    let vis = store.lagging_visibility(scope, MAIN).await?;
    let eps = store
        .current_episodes_seen_where(scope, &vis, dream_episode)
        .await?;
    let (_, _, want, _) = records_of(&eps, MAX_READ);
    Ok(record_bodies(store, scope, &want).await?.len())
}

/// What one read of the decisions found, with the state it read them in, and how long it took to read the episodes,
/// the bodies and the facts.
struct Read {
    decisions: Vec<Decision>,
    vis: Arc<crate::Vis>,
    /// The dream's own episodes ([`dream_episode`]): its records, the reviews of them and its weighed records.
    eps: HashMap<String, Episode>,
    /// Whether older records were left out ([`MAX_READ`]).
    capped: bool,
    /// The sequence number of the facts table's snapshot whose rows were read: 0 for none.
    facts_read: i64,
    took: [std::time::Duration; 3],
}

/// Whether an episode is one a list of the decisions reads, by its source and document: a decision's record
/// ([`decided`]) or a team share's, a review of one, or a pass's weighed record (what [`dream::last_run`] reads).
fn dream_episode(source: &str, document: Option<&str>) -> bool {
    let doc = document.unwrap_or_default();
    (source.starts_with(dream::SOURCE)
        && source != REVIEW_SOURCE
        && [
            ENDS,
            DREAM_SAME,
            ALIASES,
            MERGES,
            crate::prune::PRUNED,
            crate::dream_notes::OWN,
            crate::dream_notes::TASK,
        ]
        .iter()
        .any(|p| doc.starts_with(p)))
        || is_share(source)
        || source == REVIEW_SOURCE
        || (dream::pass_actor(source) && doc.starts_with(dream::WEIGHED))
}

/// Every decision of `scope`, newest first, read for `reader`: dream records of an ending, a link or a name (the
/// newest version of each), and the notes the server shared with the team ([`crate::keep::share`]). `fresh`: read
/// from the tables as they are now, for an undo, apply or dismiss, which acts on what it finds. Otherwise, for the
/// page's list, main's last visibility state while the next is built ([`Store::lagging_visibility`]: never one
/// holding what was taken away since) and the tables as this server holds them: the list never waits for another
/// server's write, nor makes every reader here read the tables again. A share's words aren't read here
/// ([`share_texts`]). At most the newest `cap` records ([`MAX_READ`] for the page and its reviews), and every one
/// still waiting however old. The facts table's rows of snapshot `facts_at_least` or a later one when given
/// ([`crate::Store::rows_at_least`]: a list kept as of a state, [`Listed::caught_up`]).
async fn decisions(
    store: &Store,
    scope: &Scope,
    reader: &Principal,
    fresh: bool,
    cap: usize,
    facts_at_least: Option<i64>,
) -> Result<Read> {
    let ns = scope.namespace();
    let started = std::time::Instant::now();
    let (vis, eps) = match fresh {
        true => {
            store.invalidate(&ns, EPISODES);
            store.invalidate(&ns, FACTS);
            let eps = store.current_episodes(scope).await?;
            (store.visibility(scope, MAIN).await?, eps)
        }
        // Only the dream's episodes decoded: the rest of a large scope's (hundreds of thousands) were decoded and
        // dropped on every list.
        false => {
            let vis = store.lagging_visibility(scope, MAIN).await?;
            let eps = store
                .current_episodes_seen_where(scope, &vis, dream_episode)
                .await?;
            (vis, eps)
        }
    };
    crate::phases::mark("dream episodes");
    let episodes_took = started.elapsed();
    let (records, reviews, want, capped) = records_of(&eps, cap);
    let bodies = record_bodies(store, scope, &want).await?;
    crate::phases::mark("dream bodies");
    let bodies_took = started.elapsed() - episodes_took;
    let json_of = |id: &str| -> Value {
        bodies
            .get(id)
            .and_then(|b| serde_json::from_slice(b).ok())
            .unwrap_or(Value::Null)
    };
    // The facts they rest on: by id, and each name a dream gave, by the record it cites.
    let mut wanted: HashSet<String> = HashSet::new();
    let ids: HashSet<&str> = records.iter().map(|e| e.episode_id.as_str()).collect();
    for e in &records {
        let b = json_of(&e.episode_id);
        for k in ["old", "by", "keep", "dup", "moved", "copy"] {
            if let Some(f) = b[k].as_str() {
                wanted.insert(f.to_string());
            }
        }
    }
    let mut facts: HashMap<FactId, (String, Fact)> = HashMap::new();
    let mut named: HashMap<String, (String, Fact)> = HashMap::new();
    let fact_rows = match facts_at_least {
        Some(seq) => store.rows_at_least(&ns, FACTS, seq).await?,
        None => store.rows(&ns, FACTS).await?,
    };
    let facts_read = fact_rows.sequence_number();
    for b in fact_rows.rows.iter() {
        let Some(mask) = rows_wanted(b, &wanted, &ids) else {
            continue;
        };
        for (c, f) in crate::decode_facts_where(b, "source_episodes", &mask)? {
            if !vis.committed.contains(&c) {
                continue;
            }
            if let Some(r) = f.source_episodes.iter().find(|e| ids.contains(e.as_str())) {
                named.insert(r.to_string(), (c.clone(), f.clone()));
            }
            // The records name ids as text, matched against each row's as text above.
            if wanted.contains(&*f.fact_id.text()) {
                facts.insert(f.fact_id.clone(), (c, f));
            }
        }
    }
    crate::phases::mark("dream facts");
    let facts_took = started.elapsed() - episodes_took - bodies_took;
    // A fact the caller may read: committed, not retracted, and every episode it comes from theirs to read (a
    // dream's record aside: it is the decision, not its evidence).
    let readable = |c: &str, f: &Fact| {
        !f.is_lens()
            && vis.committed.contains(c)
            && !vis.withheld(f)
            && f.source_episodes
                .iter()
                .all(|e| eps.get(e.as_str()).is_some_and(decided) || vis.can_see_episode(e, reader))
    };
    // A suggestion about a person's notes goes with any of them they forgot, for every reader and every action, and a
    // change to a task note with what it quotes.
    let under = |prefix: &str| -> Vec<(&str, Value)> {
        (records.iter())
            .filter(|e| key_of(e).starts_with(prefix))
            .map(|e| (e.episode_id.as_str(), json_of(&e.episode_id)))
            .filter(|(_, b)| !b.is_null())
            .collect()
    };
    let (own, task) = (
        under(crate::dream_notes::OWN),
        under(crate::dream_notes::TASK),
    );
    let own = own.iter().map(|(id, b)| (*id, b));
    let task = task.iter().map(|(id, b)| (*id, b));
    let mut gone_notes = crate::dream_notes::resting_on_gone(store, scope, &vis, own).await?;
    gone_notes.extend(crate::dream_notes::changes_on_gone(store, scope, &vis, task).await?);
    let mut out = vec![];
    for e in records {
        if gone_notes.contains(&e.episode_id) {
            continue;
        }
        let b = json_of(&e.episode_id);
        let acl = &e.acl;
        let gone = !acl.is_empty() && acl.iter().all(|a| a == FORGOTTEN);
        let waiting = is_waiting(e);
        let key = key_of(e);
        let (kind, key, mut parts): (&str, String, Vec<(&'static str, &str)>) =
            if is_share(&e.source) {
                ("share", key, vec![])
            } else {
                if key.starts_with(ENDS) {
                    ("end", key, vec![("old", "old"), ("by", "by")])
                } else if key.starts_with(crate::prune::PRUNED) {
                    ("prune", key, vec![])
                } else if key.starts_with(crate::dream_notes::OWN) {
                    ("own", key, vec![])
                } else if key.starts_with(crate::dream_notes::TASK) {
                    ("task", key, vec![])
                } else if key.starts_with(DREAM_SAME) {
                    ("link", key, vec![("keep", "keep"), ("dup", "dup")])
                } else if key.starts_with(MERGES) {
                    ("merge", key, vec![("moved", "moved"), ("copy", "copy")])
                } else {
                    ("name", key, vec![])
                }
            };
        let mut fs: Vec<(&'static str, Fact, bool)> = vec![];
        for (role, field) in parts.drain(..) {
            if let Some((c, f)) = b[field]
                .as_str()
                .and_then(|id| facts.get(&FactId::from(id)))
            {
                fs.push((role, f.clone(), readable(c, f)));
            }
        }
        if kind == "name"
            && let Some((c, f)) = named.get(&e.episode_id)
        {
            fs.push((
                if f.predicate == crate::query::schema::NAME {
                    "name"
                } else {
                    "alias"
                },
                f.clone(),
                readable(c, f),
            ));
        }
        let all_read = match kind {
            // A share is the team's (`*`): any member reads it while it stands. A prune's record holds ids and
            // sizes only, for the org's admins (who alone list decisions) to undo.
            "share" | "prune" | "task" => true,
            // A suggestion about a person's own notes quotes them: theirs alone to read, whoever lists.
            // A local server's one caller ([`SERVICE_PRINCIPAL`]) holds the whole memory it serves.
            "own" => {
                reader.user() == SERVICE_PRINCIPAL
                    || b["audience"]
                        .as_str()
                        .and_then(|a| a.strip_prefix("user:"))
                        .is_some_and(|u| {
                            crate::auth::norm_id(u) == crate::auth::norm_id(reader.user())
                        })
            }
            "end" | "link" | "merge" => fs.len() == 2 && fs.iter().all(|(_, _, r)| *r),
            _ => fs.len() == 1 && fs[0].2,
        };
        let review = reviews
            .get(&key)
            .map(|(_, id)| json_of(id))
            .filter(|r| !r.is_null());
        let action = review.as_ref().and_then(|r| r["action"].as_str());
        let status = if waiting {
            Status::Waiting
        } else if gone {
            match action {
                Some("undo") => Status::Undone,
                Some("dismiss") => Status::Dismissed,
                _ => Status::Released,
            }
        } else {
            Status::Applied
        };
        // Another's suggestion about their own notes isn't listed at all: not even that it exists.
        if kind == "own" && !all_read {
            continue;
        }
        let alias = fs.iter().find(|(r, _, _)| *r == "alias" || *r == "name");
        out.push(Decision {
            id: e.episode_id.clone(),
            block: match kind {
                "share" => Some(key.clone()),
                // What no pass prunes again is read from the undone records themselves.
                "prune" => None,
                // The ids the merge's facts are about: the one merged, and the one kept.
                "merge" => match &fs[..] {
                    [(_, moved, _), (_, copy, _)] => {
                        Some(dream::merge_block(&moved.entity, &copy.entity))
                    }
                    _ => None,
                },
                _ => dream::block_of(&key, alias.map(|(_, f, _)| f)),
            },
            key,
            kind,
            status,
            audience: match kind {
                "share" => "*".into(),
                "prune" => b["readers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(","),
                _ => b["audience"].as_str().unwrap_or_default().to_string(),
            },
            at: b["at"]
                .as_i64()
                .unwrap_or_else(|| e.recorded_at.unwrap_or_default()),
            pass: b["pass"].as_i64(),
            by: e.source.clone(),
            held: b["waiting"] == true,
            facts: fs,
            readable: all_read,
            text: None,
            // A copies prune's rows (thousands of ids) aren't held for a list: an undo reads them again.
            pruned: match kind {
                "prune" => {
                    let mut b = b.clone();
                    if let Some(o) = b.as_object_mut() {
                        o.remove("rows");
                    }
                    b
                }
                // What it suggests or changed, and why: the page shows it from here.
                "own" | "task" => b.clone(),
                _ => Value::Null,
            },
            review,
            bytes: bodies.get(&e.episode_id).map_or(0, |b| b.len()),
        });
    }
    out.sort_by_key(|d| std::cmp::Reverse(d.at));
    Ok(Read {
        decisions: out,
        vis,
        eps,
        capped,
        facts_read,
        took: [episodes_took, bodies_took, facts_took],
    })
}

/// The words of each team share in `page` that is still shared, read from storage for the page that shows them.
async fn share_texts(
    store: &Store,
    scope: &Scope,
    page: &[&Decision],
) -> Result<HashMap<String, String>> {
    let ids: Vec<String> = page
        .iter()
        .filter(|d| d.kind == "share" && d.status == Status::Applied)
        .map(|d| d.id.clone())
        .collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    Ok(store
        .episode_bodies(scope, ids)
        .await?
        .into_iter()
        .map(|(id, b)| {
            let text = String::from_utf8_lossy(&b)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            (id, text)
        })
        .collect())
}

fn clip(s: &str) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    match s.chars().count() > VALUE_CHARS {
        true => format!("{}…", s.chars().take(VALUE_CHARS).collect::<String>()),
        false => s,
    }
}

/// What a decision did (or, waiting, would do), in plain words.
fn summary(d: &Decision) -> String {
    let fact = |role: &str| {
        d.facts
            .iter()
            .find(|(r, _, _)| *r == role)
            .map(|(_, f, _)| f)
    };
    // A thing as people name it: its id without its type (`project:billing-export`: billing-export).
    let thing = |f: &Fact| {
        f.entity
            .split_once(':')
            .map_or(f.entity.as_str(), |(_, n)| n)
            .replace(['_', '-'], " ")
    };
    let pred = |f: &Fact| f.predicate.replace('_', " ");
    // One never applied (waiting, or dismissed) says what it would do.
    let waiting = d.status.unapplied();
    match d.kind {
        "end" => match (fact("old"), fact("by")) {
            (Some(o), Some(b)) => format!(
                "{} {}'s {} \"{}\": a newer fact says \"{}\".",
                if waiting { "Would end" } else { "Ended" },
                thing(o),
                pred(o),
                clip(&o.value),
                clip(&b.value)
            ),
            _ => "Ended a fact a newer one replaced.".into(),
        },
        "link" => match (fact("keep"), fact("dup")) {
            (Some(k), Some(_)) => format!(
                "These two facts about {} say the same thing, so the dream {} them: agents are served one.",
                thing(k),
                if waiting { "would link" } else { "linked" }
            ),
            _ => "Linked two facts that say the same thing.".into(),
        },
        "name" => match (fact("alias"), fact("name")) {
            (Some(f), _) => format!(
                "{} {} also \"{}\": one thing under two names, so a search for either finds it.",
                if waiting { "Would name" } else { "Named" },
                thing(f),
                clip(&f.value)
            ),
            (None, Some(f)) => format!(
                "{} {} the name \"{}\", so the other names it goes by lead to it.",
                if waiting { "Would give" } else { "Gave" },
                f.entity,
                clip(&f.value)
            ),
            _ => "Gave a thing another name it goes by.".into(),
        },
        "merge" => match (fact("moved"), fact("copy")) {
            (Some(m), Some(c)) => format!(
                "{} {} into {}: one thing under two ids, so what is said of either is read as said of {}.",
                if waiting { "Would merge" } else { "Merged" },
                m.entity,
                c.entity,
                c.entity
            ),
            _ => "Merged one thing filed under two ids.".into(),
        },
        "prune" if crate::search::passages::passage_class(&d.pruned) => {
            let n = d.pruned["passages"].as_u64().unwrap_or(0);
            let texts = d.pruned["texts"].as_u64().unwrap_or(0);
            let mb = d.pruned["bytes"].as_u64().unwrap_or(0) as f64 / 1_048_576.0;
            let what = if d.pruned["class"] == crate::prune::REPEATED {
                "word-for-word repeats of what the same source holds elsewhere for the same people"
            } else if d.pruned["class"] == crate::prune::OLDER {
                "older versions' passages that the newest version holds word for word for the same people"
            } else {
                "word-for-word copies of what another source holds for the same people"
            };
            format!(
                "Took {n} passage{} out of search ({mb:.1} MB, {texts} distinct text{}): {what}, which search still \
                 finds there. The episodes holding them are unchanged.",
                if n == 1 { "" } else { "s" },
                if texts == 1 { "" } else { "s" }
            )
        }
        "own" => {
            let b = &d.pruned;
            let quoted = |v: &Value| {
                v.as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(|t| format!("\"{}\"", clip(t)))
                    .collect::<Vec<_>>()
                    .join(" and ")
            };
            let text = b["text"].as_str().map(clip).unwrap_or_default();
            match (b["change"].as_str().unwrap_or_default(), waiting) {
                ("merge", true) => format!(
                    "Merge your notes {} into one: \"{text}\"",
                    quoted(&b["texts"])
                ),
                ("merge", false) => format!(
                    "Merged your notes {} into one: \"{text}\"",
                    quoted(&b["texts"])
                ),
                ("rewrite", true) => {
                    format!("Rewrite your note {} as \"{text}\"", quoted(&b["texts"]))
                }
                ("rewrite", false) => {
                    format!("Rewrote your note {} as \"{text}\"", quoted(&b["texts"]))
                }
                (_, w) => format!(
                    "{} your older note {}{}",
                    if w { "End" } else { "Ended" },
                    quoted(&b["texts"]),
                    b["by_text"]
                        .as_str()
                        .map(|t| format!(": your newer note says \"{}\"", clip(t)))
                        .unwrap_or_default()
                ),
            }
        }
        "task" => {
            let b = &d.pruned;
            let items = b["items"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|x| {
                    let t = clip(x["text"].as_str().unwrap_or_default());
                    let w = clip(x["with"].as_str().unwrap_or_default());
                    match x["kind"].as_str() {
                        Some("rule") => format!("\"{t}\" (the team rule \"{w}\" says otherwise)"),
                        Some("clash") => format!("\"{t}\" (it clashes with \"{w}\")"),
                        _ => format!("\"{t}\" (the note already says \"{w}\")"),
                    }
                })
                .collect::<Vec<_>>()
                .join("; ");
            let task = b["key"]
                .as_str()
                .unwrap_or_default()
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .replace('-', " ");
            format!(
                "{} the task note \"{task}\": {items}",
                if waiting {
                    "Take out of"
                } else {
                    "Took out of"
                }
            )
        }
        "prune" => {
            let n = d.pruned["episodes"].as_array().map_or(0, Vec::len);
            let mb = d.pruned["bytes"].as_u64().unwrap_or(0) as f64 / 1_048_576.0;
            let passages = d.pruned["passages"].as_u64().unwrap_or(0);
            format!(
                "Pruned {n} older version{} of coding sessions' notes, each held whole by a newer version the same \
                 people read: {mb:.1} MB and {passages} passages no longer searched twice.",
                if n == 1 { "" } else { "s" }
            )
        }
        _ => match &d.text {
            Some(t) => format!("Shared with the whole team: \"{}\"", clip(t)),
            None => "Shared a note with the whole team.".into(),
        },
    }
}

/// Why a decision was made, as its record in the log keeps it: the reason, and for a team share the ids of the notes
/// it cites (never their text or who wrote them).
struct Reason {
    why: String,
    cites: Vec<String>,
}

/// The kept reasons of the decisions `wanted` keeps, by decision. Only the reasons are copied out of the log, never
/// the rest of it (a GB in a large org).
async fn reasons(
    store: &Store,
    scope: &Scope,
    wanted: impl Fn(&str) -> bool,
) -> Result<HashMap<String, Reason>> {
    Ok(crate::qa_log::list_where(store, scope, None, |l| {
        l.kind.as_deref() == Some(dream::REASON_KIND) && wanted(l.answer_id.as_str())
    })
    .await?
    .iter()
    .filter_map(|l| {
        let why = l.answer.as_deref()?.to_string();
        let cites = l.episodes.to_vec();
        Some((l.answer_id.clone(), Reason { why, cites }))
    })
    .collect())
}

/// `d` as the page shows it: what may be done with it, by `only` where the reader is no admin.
fn view(
    d: &Decision,
    why: Option<&Reason>,
    shared_at: usize,
    only: Option<&Member>,
    extracting: bool,
) -> Value {
    let can = |a: Action| {
        d.allows(a)
            && only.is_none_or(|m| m.may(d, a))
            && (extracting || a != Action::Apply || !about_facts(d.kind))
    };
    let facts: Vec<Value> = d
        .facts
        .iter()
        .map(|(role, f, _)| {
            json!({
                "role": role, "id": f.fact_id, "entity": f.entity, "predicate": f.predicate,
                "value": clip(&f.value), "valid_from": f.valid_from,
            })
        })
        .collect();
    let cites = why.map_or(&[][..], |r| &r.cites[..]);
    let why = why.map(|r| r.why.clone()).or_else(|| match d.kind {
        "share" => Some(format!(
            "At least {shared_at} people said the same, each in their own memory"
        )),
        "own" => d.pruned["why"].as_str().map(str::to_string),
        "task" => Some(
            d.pruned["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x["why"].as_str())
                .collect::<Vec<_>>()
                .join(" "),
        )
        .filter(|w| !w.is_empty()),
        _ => None,
    });
    json!({
        "id": d.id,
        "kind": d.kind,
        "status": d.status.as_str(),
        "summary": summary(d),
        "why": why,
        "cites": cites,
        "at": d.at,
        "pass": d.pass,
        "by": d.by,
        "audience": d.audience,
        "facts": facts,
        "reviewed": d.review.as_ref().map(|r| json!({
            "action": r["action"], "by": r["by"], "at": r["at"],
            "auto": r["auto"].as_bool().unwrap_or(false), "waited_days": r["waited_days"],
        })),
        "undo_until": d.pruned["until"],
        "prune_class": d.pruned["class"],
        "detail": detail(d),
        "can_undo": can(Action::Undo),
        "can_apply": can(Action::Apply),
        "can_dismiss": can(Action::Dismiss),
    })
}

/// An advice decision's parts, for Review to show each on its own: the notes a merge or rewrite of a person's own
/// takes (`texts`) and what it leaves (`text`), or the steps a team task note loses (`items`, each with the line it
/// repeats or the team rule it goes against) and which note (`key`). The same text its summary quotes, unclipped; none
/// for any other kind.
fn detail(d: &Decision) -> Value {
    let b = &d.pruned;
    match d.kind {
        "own" => json!({
            "change": b["change"], "texts": b["texts"], "text": b["text"], "by_text": b["by_text"],
        }),
        "task" => json!({
            "key": b["key"],
            "items": b["items"].as_array().into_iter().flatten().map(|x| json!({
                "kind": x["kind"], "text": x["text"], "with": x["with"], "why": x["why"],
            })).collect::<Vec<_>>(),
        }),
        _ => Value::Null,
    }
}

/// The decisions `reader` reads, as `req` filters them; with `only`, that member's alone ([`theirs`]),
/// counts and passes included. Without `extracting`, none about facts that waits.
async fn list(
    store: &Store,
    scope: &Scope,
    reader: &Principal,
    only: Option<&Member>,
    extracting: bool,
    req: &Value,
) -> Result<Value> {
    use crate::people::directory::Invalid;
    // One kind or a list of them (Review's Dream tab: the decisions about facts, not those about advice).
    let kinds: Vec<&str> = match &req["kind"] {
        Value::Null => vec![],
        Value::String(k) if k.is_empty() => vec![],
        Value::String(k) => vec![k.as_str()],
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
        _ => return Err(Invalid("kind is a kind or a list of them".into()).into()),
    };
    if kinds.iter().any(|k| {
        ![
            "end", "link", "name", "merge", "share", "prune", "own", "task",
        ]
        .contains(k)
    }) {
        return Err(
            Invalid("kind is end, link, name, merge, share, prune, own or task".into()).into(),
        );
    }
    let statuses: Vec<&str> = match &req["status"] {
        Value::Null => vec![],
        Value::String(s) => vec![s.as_str()],
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
        _ => return Err(Invalid("status is a status or a list of them".into()).into()),
    };
    let entity = req["entity"].as_str().filter(|e| !e.is_empty());
    let since = match &req["since"] {
        Value::Null => None,
        v => Some(
            v.as_i64()
                .ok_or_else(|| Invalid("since is a time in microseconds".into()))?,
        ),
    };
    let limit = req["limit"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
    let passes = match &req["passes"] {
        Value::Null => None,
        v => Some(
            v.as_u64()
                .filter(|n| (1..=MAX_PASSES as u64).contains(n))
                .ok_or_else(|| {
                    Invalid(format!("passes is a number of passes, 1 to {MAX_PASSES}"))
                })? as usize,
        ),
    };
    let mark = crate::kept_answers::Mark::read(store, scope).await?;
    let vis = store.lagging_visibility(scope, MAIN).await?;
    crate::phases::mark("dream state");
    let at = crate::kept_answers::At::of(mark, &vis);
    let kept = kept_list(store, scope, reader, at.clone()).await?;
    crate::phases::mark("dream decisions kept");
    let theirs = match only {
        Some(m) => Some(theirs(store, scope, reader, m, &kept.decisions).await?),
        None => None,
    };
    let all: Vec<&Decision> = kept
        .decisions
        .iter()
        .filter(|d| theirs.as_ref().is_none_or(|t| t.contains(&d.id)))
        .filter(|d| extracting || d.status != Status::Waiting || !about_facts(d.kind))
        .collect();
    // The newest pass that decided something, for the banner: the decisions that name it. Records from before
    // passes were named name none: theirs are those decided within an hour of the newest of them (the gate keeps
    // passes a day apart), a pass being minutes.
    let dreamt: Vec<&Decision> = all
        .iter()
        .copied()
        .filter(|d| !matches!(d.kind, "share" | "prune" | "own" | "task"))
        .collect();
    let newest = dreamt.iter().filter_map(|d| d.pass).max();
    let unnamed = dreamt
        .iter()
        .filter(|d| d.pass.is_none())
        .map(|d| d.at)
        .max();
    let of_last: Vec<&Decision> = match (newest, unnamed) {
        (Some(p), _) => dreamt.into_iter().filter(|d| d.pass == Some(p)).collect(),
        (None, Some(t)) => dreamt
            .into_iter()
            .filter(|d| d.pass.is_none() && d.at > t - UNNAMED_PASS)
            .collect(),
        (None, None) => vec![],
    };
    let in_last = (!of_last.is_empty()).then(|| {
        let n = |k: &str| {
            of_last
                .iter()
                .filter(|d| d.kind == k && d.status != Status::Waiting)
                .count()
        };
        json!({
            "at": newest.unwrap_or_else(|| of_last.iter().map(|d| d.at).min().unwrap_or_default()),
            "ended": n("end"),
            "linked": n("link"),
            "named": n("name"),
            "merged": n("merge"),
            "waiting": of_last.iter().filter(|d| d.status == Status::Waiting).count(),
        })
    });
    // When a pass last ran at all, a change or not, and which: its last commit in the ledger, or this process's last
    // pass where that is newer (one that weighed nothing commits nothing; what it did is `dreaming.last`).
    let here = dream::last_pass(scope);
    let ran = match (kept.last_run, &here) {
        (Some((at, _)), Some((t, _))) if *t > at => Some(json!({"at": t, "pass": null})),
        (Some((at, pass)), _) => Some(json!({"at": at, "pass": pass})),
        (None, Some((t, _))) => Some(json!({"at": t, "pass": null})),
        (None, None) => None,
    };
    let week = crate::now_micros() - WEEK_MICROS;
    let counts = json!({
        "waiting": all.iter().filter(|d| d.status == Status::Waiting).count(),
        // Of those, the edits to advice: Review's To decide lists them, its Dream tab the rest.
        "waiting_advice": all
            .iter()
            .filter(|d| d.status == Status::Waiting && matches!(d.kind, "own" | "task"))
            .count(),
        "applied": all.iter().filter(|d| d.status == Status::Applied).count(),
        "applied_week": all.iter().filter(|d| d.status == Status::Applied && d.at >= week).count(),
        "history": all.iter().filter(|d| !matches!(d.status, Status::Waiting | Status::Applied)).count(),
    });
    let filtered = |d: &&Decision| {
        (kinds.is_empty() || kinds.contains(&d.kind))
            && entity.is_none_or(|e| d.facts.iter().any(|(_, f, _)| f.entity == e))
            && since.is_none_or(|t| d.at >= t)
    };
    let shown: Vec<&Decision> = all
        .iter()
        .copied()
        .filter(filtered)
        .filter(|d| statuses.is_empty() || statuses.contains(&d.status.as_str()))
        .collect();
    // Each pass's outcomes, over the whole org's decisions whatever the view (the admin's own are a biased sample),
    // and every status: the outcomes are what a status filter would cut.
    let outcomes = match passes {
        None => None,
        Some(n) => {
            let org = match reader.reads_all() {
                true => kept.clone(),
                false => kept_list(store, scope, &reader.clone().reading_all(), at).await?,
            };
            let of: Vec<&Decision> = org.decisions.iter().filter(filtered).collect();
            Some(pass_outcomes(&of, n, org.capped))
        }
    };
    let start = match req["after"].as_str().filter(|a| !a.is_empty()) {
        None => 0,
        Some(a) => {
            shown
                .iter()
                .position(|d| d.id == a)
                .ok_or_else(|| Invalid("unknown page cursor".into()))?
                + 1
        }
    };
    let page = &shown[start.min(shown.len())..(start + limit).min(shown.len())];
    let next = (start + limit < shown.len()).then(|| page.last().map(|d| d.id.clone()));
    let total = shown.len();
    let mut texts = share_texts(store, scope, page).await?;
    crate::phases::mark("dream shares read");
    let page: Vec<Decision> = page
        .iter()
        .map(|d| Decision {
            text: texts.remove(&d.id),
            ..(*d).clone()
        })
        .collect();
    let reasons = &kept.reasons;
    let shared_at = crate::keep::people_in(store, scope).await;
    crate::phases::mark("dream people");
    let mut out = json!({
        "decisions": page.iter().map(|d| view(d, reasons.get(&d.id), shared_at, only, extracting)).collect::<Vec<_>>(),
        "next_page": next.flatten(),
        "total": total,
        "counts": counts,
        "last_pass": in_last,
        "last_run": ran,
        "scope": scope.to_string(),
        "extracting": extracting,
        "dreaming": dreaming(scope, here, extracting),
    });
    if let Some(p) = outcomes {
        out["passes"] = p;
    }
    // Whose decisions these are: the whole org's, or what the reader reads or owns.
    out["view"] = json!(match View::of(req)? {
        View::Org => "org",
        View::Mine => "mine",
    });
    // A pass's own counts are the whole org's, and a pass an admin's to start.
    if only.is_some() {
        out["dreaming"] = json!({"available": false, "running": out["dreaming"]["running"], "last": null, "failed": null});
    }
    Ok(out)
}

/// `reader`'s decisions as kept at `at` ([`LISTED`]), or worked out now.
async fn kept_list(
    store: &Store,
    scope: &Scope,
    reader: &Principal,
    at: crate::kept_answers::At,
) -> Result<Arc<Listed>> {
    let named = at.facts_sequence();
    LISTED
        .get(
            &scope.namespace(),
            &crate::kept_answers::reader_key(reader),
            at,
            true,
            || {
                let (store, scope, reader) = (store.clone(), scope.clone(), reader.clone());
                async move { listed(&store, &scope, &reader, named).await }
            },
        )
        .await
}

/// The most passes one outcomes report covers.
const MAX_PASSES: usize = 100;

/// What became of each of the newest `n` passes' decisions (endings, links, names), newest first: how many the pass
/// applied at once and how many it left waiting, and of those how many a person undid, dismissed or applied, how
/// many still wait, and how many the dream released itself (what they rested on went: not a person's verdict). The
/// rejected rate is undone and dismissed over all the pass decided, beside how many were reviewed at all: one no
/// one reviewed isn't known to be right. Decisions recorded before passes were named go together in a last row
/// (`pass` null). `capped`: the read left older records out ([`MAX_READ`]), so the oldest passes read may be partial.
fn pass_outcomes(all: &[&Decision], n: usize, capped: bool) -> Value {
    const KINDS: [&str; 4] = ["end", "link", "name", "merge"];
    let dreamt: Vec<&Decision> = all
        .iter()
        .copied()
        .filter(|d| KINDS.contains(&d.kind))
        .collect();
    let mut by_pass: BTreeMap<Option<i64>, Vec<&Decision>> = BTreeMap::new();
    for d in &dreamt {
        by_pass.entry(d.pass).or_default().push(d);
    }
    // Past the cap a read keeps only the records still waiting ([`records_of`]): the oldest pass with any other
    // decision is the one the cap cut through, and each pass before it shows only its waiting ones.
    let cut = dreamt
        .iter()
        .filter(|d| d.status != Status::Waiting)
        .filter_map(|d| d.pass)
        .min();
    let mut rows: Vec<(Option<i64>, &Vec<&Decision>)> = by_pass
        .iter()
        .filter(|(p, _)| p.is_some())
        .rev()
        .take(n)
        .map(|(p, ds)| (*p, ds))
        .collect();
    if rows.len() < n
        && let Some(ds) = by_pass.get(&None)
    {
        rows.push((None, ds));
    }
    let row = |pass: Option<i64>, ds: &[&Decision]| {
        let mut kinds = serde_json::Map::new();
        for k in KINDS {
            let of: Vec<&Decision> = ds.iter().copied().filter(|d| d.kind == k).collect();
            kinds.insert(k.into(), outcome(&of));
        }
        json!({
            "pass": pass,
            "at": pass.unwrap_or_else(|| ds.iter().map(|d| d.at).min().unwrap_or_default()),
            "partial": capped && pass.is_none_or(|p| cut.is_none_or(|c| p <= c)),
            "kinds": kinds,
            "all": outcome(ds),
        })
    };
    let shown: Vec<&Decision> = rows.iter().flat_map(|(_, ds)| ds.iter().copied()).collect();
    let mut kinds = serde_json::Map::new();
    for k in KINDS {
        let of: Vec<&Decision> = shown.iter().copied().filter(|d| d.kind == k).collect();
        kinds.insert(k.into(), outcome(&of));
    }
    json!({
        "passes": rows.iter().map(|(p, ds)| row(*p, ds)).collect::<Vec<_>>(),
        "total": {"kinds": kinds, "all": outcome(&shown)},
        "capped": capped,
    })
}

/// The outcomes of some decisions ([`pass_outcomes`]).
fn outcome(ds: &[&Decision]) -> Value {
    let count = |f: &dyn Fn(&Decision) -> bool| ds.iter().filter(|d| f(d)).count();
    let reviewed_as = |d: &Decision, a: &str| d.review.as_ref().is_some_and(|r| r["action"] == a);
    let decided = ds.len();
    let undone = count(&|d| d.status == Status::Undone);
    let dismissed = count(&|d| d.status == Status::Dismissed);
    let auto = |d: &Decision| d.review.as_ref().is_some_and(|r| r["auto"] == true);
    let applied = count(&|d| d.status == Status::Applied && reviewed_as(d, "apply") && !auto(d));
    let auto_applied =
        count(&|d| d.status == Status::Applied && reviewed_as(d, "apply") && auto(d));
    let rejected = undone + dismissed;
    // From decided to its newest review, of those a person reviewed (µs).
    let mut waits: Vec<i64> = ds
        .iter()
        .filter(|d| {
            matches!(
                d.status,
                Status::Undone | Status::Dismissed | Status::Applied
            ) && !auto(d)
        })
        .filter_map(|d| d.review.as_ref()?["at"].as_i64().map(|t| t - d.at))
        .filter(|w| *w >= 0)
        .collect();
    waits.sort_unstable();
    json!({
        "decided": decided,
        "at_once": count(&|d| !d.held),
        "held": count(&|d| d.held),
        "undone": undone,
        "dismissed": dismissed,
        "applied": applied,
        "auto_applied": auto_applied,
        "waiting": count(&|d| d.status == Status::Waiting),
        "released": count(&|d| d.status == Status::Released),
        "standing": count(&|d| d.status == Status::Applied && d.review.is_none()),
        "reviewed": rejected + applied,
        "rejected": rejected,
        "rejected_rate": (decided > 0).then(|| rejected as f64 / decided as f64),
        "review_median": waits.get(waits.len() / 2),
    })
}

/// The CLI's report (`ampup-memory dream <scope> --report`): what became of the newest `passes` passes' decisions
/// ([`pass_outcomes`]), over the whole scope's, read from storage as it is. Reads only, and past the page's
/// [`MAX_READ`] (to [`MAX_REPORT_READ`]): a large pass fills the page's read alone, leaving out the passes before it.
pub async fn pass_report(store: &Store, scope: &Scope, passes: usize) -> Result<Value> {
    let reader = Principal::new("operator", &["*"]).reading_all();
    let read = decisions(store, scope, &reader, false, MAX_REPORT_READ, None).await?;
    let all: Vec<&Decision> = read.decisions.iter().filter(|d| d.readable).collect();
    Ok(pass_outcomes(
        &all,
        passes.clamp(1, MAX_PASSES),
        read.capped,
    ))
}

/// What this process knows of `scope`'s dream, not its memory: whether it can dream, whether a pass runs here, the
/// last pass here (`here`, [`dream::last_pass`]) and the last that failed here.
fn dreaming(scope: &Scope, here: Option<(i64, Value)>, extracting: bool) -> Value {
    let key = scope.to_string();
    let available = extracting
        && dream::internal_scheduler()
        && crate::extract::Extractor::dream_from_env()
            .ok()
            .flatten()
            .is_some();
    json!({
        "available": available,
        "running": RUNNING.lock().unwrap().contains(&key),
        "last": here.map(|(at, counts)| json!({"at": at, "counts": counts})),
        "failed": FAILED.lock().unwrap().get(&key).map(|(at, e)| json!({"at": at, "error": e})),
    })
}

/// Apply, undo or dismiss one decision: its record's ACL to its audience or to no one, and a review recorded beside
/// it (in the order below, so a failure between the two leaves the decision as it was).
#[allow(clippy::too_many_arguments)]
async fn review(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    reader: &Principal,
    only: Option<&Member>,
    extracting: bool,
    id: &str,
    action: Action,
) -> Result<Value> {
    use crate::people::directory::{Invalid, Refused};
    if id.is_empty() {
        return Err(Invalid("id names the decision".into()).into());
    }
    let read = decisions(store, scope, reader, true, MAX_READ, None).await?;
    let theirs = match only {
        Some(m) => Some(theirs(store, scope, reader, m, &read.decisions).await?),
        None => None,
    };
    // One that isn't the member's is refused as one that isn't there.
    let Some(d) = read
        .decisions
        .iter()
        .find(|d| d.id == id && d.readable && theirs.as_ref().is_none_or(|t| t.contains(id)))
    else {
        return Err(Refused(format!(
            "no decision {id:?} in {scope} whose facts you may read"
        ))
        .into());
    };
    if !d.allows(action) {
        return Err(Refused(format!(
            "this decision is {}: it can't be {}",
            d.status,
            match action {
                Action::Undo => "undone",
                Action::Dismiss => "dismissed",
                Action::Apply => "applied",
            }
        ))
        .into());
    }
    if !extracting && action == Action::Apply && about_facts(d.kind) {
        return Err(Refused(OFF.into()).into());
    }
    if only.is_some_and(|m| !m.may(d, action)) {
        return Err(Refused(
            "someone else already decided this one: an org admin decides it from here".into(),
        )
        .into());
    }
    act(store, scope, who.user(), &read, d, action, only.is_some()).await?;
    let after = decisions(store, scope, reader, true, MAX_READ, None)
        .await?
        .decisions;
    let reasons = reasons(store, scope, |i| i == id).await?;
    let shared_at = crate::keep::people_in(store, scope).await;
    Ok(after
        .iter()
        .find(|x| x.id == id)
        .map(|x| view(x, reasons.get(id), shared_at, only, extracting))
        .unwrap_or(json!({"id": id})))
}

/// Whether `d` can be applied: what it rests on is there, still readable by its audience.
fn may_apply(vis: &crate::Vis, d: &Decision) -> Result<()> {
    use crate::people::directory::Refused;
    if matches!(d.kind, "share" | "own" | "task") {
        return Ok(());
    }
    let audience = crate::extract::audience(std::slice::from_ref(&d.audience))
        .pop()
        .ok_or_else(|| Refused("its audience is no longer one".into()))?;
    let shown = d.facts.iter().all(|(_, f, _)| {
        f.source_episodes
            .iter()
            .filter(|e| **e != d.id)
            .all(|e| vis.can_see_episode(e, &audience))
    });
    if !shown || d.facts.is_empty() {
        return Err(Refused(
            "what it rests on is gone for its audience: it can't be applied".into(),
        )
        .into());
    }
    Ok(())
}

/// The record of `by` taking `action` on `d` ([`act`]), as a `member` who is no admin where they did.
fn review_of(
    by: &str,
    d: &Decision,
    action: Action,
    waited_days: Option<u64>,
    member: bool,
) -> Episode {
    let now = crate::now_micros();
    let mut body = json!({
        "action": action.word(), "decision": d.id, "key": d.key,
        "block": if action == Action::Apply { None } else { d.block.clone() },
        "by": by, "at": now,
    });
    if member {
        body["member"] = json!(true);
    }
    if let Some(days) = waited_days {
        body["auto"] = json!(true);
        body["waited_days"] = json!(days);
    }
    let mut mark = Episode::sourced(REVIEW_SOURCE, body.to_string().as_bytes(), &[WEIGHED_ACL])
        .without_text_index()
        .version_of(&format!("{REVIEWED}{}", d.key));
    mark.occurred_at = now;
    mark
}

/// `d`, as `read` found it, given to `acl` with its `review` ([`Store::change_acls_recorded`]).
fn change_of(read: &Read, d: &Decision, acl: &str, review: Episode) -> AclChange {
    AclChange {
        id: d.id.clone(),
        from: read
            .eps
            .get(&d.id)
            .map(|e| e.acl.clone())
            .unwrap_or_default(),
        to: vec![acl.to_string()],
        record: review,
    }
}

/// How many times a dismissal is made again when something else changed the decision first.
const DISMISS_TRIES: usize = 5;

/// Takes `action` on `d` as `by`, a person's sign-in: the review recorded (who, what and when) and the record's ACL
/// changed. In one commit to apply or dismiss it, which lands only on the decision as it was read, on whichever server
/// something else changed it: one dismissed meanwhile isn't applied, and one applied meanwhile is dismissed all the
/// same, a person's no being the last word. To undo it, in the order that leaves the decision as it was when one of
/// them fails.
async fn act(
    store: &Store,
    scope: &Scope,
    by: &str,
    read: &Read,
    d: &Decision,
    action: Action,
    member: bool,
) -> Result<()> {
    use crate::people::directory::Refused;
    // The owners of what it rests on must approve first: neither is written, and it stays as it was.
    let waits = |e: anyhow::Error| match crate::governance::OwnerApprovalRequired::refused(&e) {
        true => anyhow::Error::new(crate::governance::OwnerApprovalRequired).context(format!(
            "the owners of what it rests on must approve its audience reading it: it is still {}",
            d.status
        )),
        false => e,
    };
    let mark = review_of(by, d, action, None, member);
    // About a person's own notes: what it does to them, its record and the review go in one commit, and none of it where a
    // note was forgotten, or anything else of it changed, since.
    if d.kind == "own" && action != Action::Dismiss {
        let from = change_of(read, d, FORGOTTEN, mark.clone()).from;
        let (this, body) = ((d.id.as_str(), from), &d.pruned);
        let done = match action {
            Action::Undo => crate::dream_notes::undo_own(store, scope, by, this, body, mark).await,
            _ => crate::dream_notes::apply_own(store, scope, by, this, body, mark).await,
        };
        return match done {
            Err(e) if e.is::<ChangedSince>() => Err(Refused(
                "it, or a note it is about, changed meanwhile: nothing was done".into(),
            )
            .into()),
            done => done.map_err(waits),
        };
    }
    match action {
        // The ACL and the review in one commit: a record its audience reads stands as `applied`, whatever its review.
        // Changed first, a list read between the two (another server's, or one behind the tables) found it applied
        // with no review, as if the pass had applied it at once; and had the review's commit failed it stayed so, no
        // longer waiting, so never applied again and never shown as applied on its own.
        Action::Apply => {
            may_apply(&read.vis, d)?;
            // What it suggests is done first: one failing leaves it waiting, to be applied again.
            if d.kind == "task" {
                crate::dream_notes::apply_task(store, scope, by, &d.pruned).await?;
            }
            let change = change_of(read, d, &d.audience, mark);
            let changed = store.change_acls_recorded(scope, by, &[change]).await;
            let n = match changed {
                Err(e) if e.is::<ChangedSince>() => 0,
                n => n.map_err(waits)?.len(),
            };
            if n == 0 {
                return Err(Refused(format!(
                    "it is no longer {}: it was applied or dismissed meanwhile",
                    d.status
                ))
                .into());
            }
        }
        Action::Dismiss => {
            let mut change = change_of(read, d, FORGOTTEN, mark);
            let mut tries = 1;
            loop {
                let changed = store
                    .change_acls_recorded(scope, by, std::slice::from_ref(&change))
                    .await;
                match changed {
                    Ok(ids) if !ids.is_empty() => break,
                    Err(e) if !e.is::<ChangedSince>() => return Err(waits(e)),
                    // Changed since: from what it is now, the review kept whatever that is.
                    _ if tries < DISMISS_TRIES => {
                        tries += 1;
                        let now = store.current_episodes(scope).await?.remove(&d.id);
                        change.from = now.context("the decision is gone")?.acl;
                    }
                    _ => anyhow::bail!("the decision keeps changing: dismiss it again"),
                }
            }
        }
        // Two commits, ordered so that one failing between them leaves the decision as it was, to be retried. A
        // record that applies to no one reads its status from its newest review (`undone`, `dismissed`, else
        // `released`), so taking one back records the review first: until its ACL changes the record still stands
        // as `applied`, and the review's block only keeps a pass from deciding again what it is taking back.
        Action::Undo => {
            store
                .commit_derived(scope, by, &[mark], &[], &[], &[])
                .await?;
            // A prune undone brings its versions (or its passages) back before its record says so: one failing between
            // them leaves the record standing, to be undone again (and the review keeps the next pass from pruning them
            // again).
            if d.kind == "task" {
                crate::dream_notes::undo_task(store, scope, by, &d.pruned).await?;
            }
            if d.kind == "prune" {
                let record = store
                    .episode_bodies(scope, vec![d.id.clone()])
                    .await?
                    .remove(&d.id)
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                    .context("the prune's record couldn't be read: undo it again")?;
                crate::prune::undo(store, scope, by, &record)
                    .await
                    .context("what it pruned is not back: undo it again")?;
            }
            let target = AclTarget::Episode(d.id.clone());
            store
                .change_acl(scope, by, &target, &[FORGOTTEN.to_string()])
                .await
                .with_context(|| format!("the decision is still {}: undo it again", d.status))?;
        }
    }
    eprintln!(
        "dream review: {by} {} a {} decision in {scope}",
        match action {
            Action::Undo => "undid",
            Action::Dismiss => "dismissed",
            Action::Apply => "applied",
        },
        d.kind
    );
    Ok(())
}

/// Who applies a decision that waited longer than [`waited_days`] with no one reviewing it: an engine sign-in no
/// person holds, recorded as the review's `by` and as the commits' actor.
pub const AUTO_BY: &str = "memstore:dream-wait";

/// How long a decision the model was unsure of waits for a person before it applies on its own, but for a change to a
/// task note, which never does
/// (`AMPUP_MEMORY_DREAM_WAIT_DAYS`, default 7 days; `0` or `off`: it waits for a person however long).
pub fn waited_days() -> Option<u64> {
    Some(crate::settings::DREAM_WAIT_DAYS.get()).filter(|n| *n > 0)
}

/// The record of the night's look at the decisions that waited ([`nightly`]): when it last finished, so a restart, or
/// the hourly look after the window, doesn't look again the same night.
const WAITED_RECORD: &str = "dream/waited/last";

/// The night's look at the decisions of `scope` that waited `days` for a person ([`apply_waited`]), in the dream's
/// step ([`dream::tick`]): none once one finished since `since` (µs, the dream's night). One that ends early (a store
/// failing, a server that stops) records nothing, so the next look that night goes on with what still waits. What it
/// did, or why it didn't, as counts; never failing.
pub async fn nightly(store: &Store, scope: &Scope, days: u64, since: i64) -> Value {
    let started = std::time::Instant::now();
    if last_waited(store, scope)
        .await
        .is_some_and(|at| at >= since)
    {
        return json!({"result": "skipped", "skipped_for": "ran"});
    }
    let look = crate::rounds::tried("dream_waited", scope, apply_waited(store, scope, days)).await;
    let ms = started.elapsed().as_millis() as u64;
    match look {
        Ok(n) => {
            if n > 0 {
                eprintln!(
                    "dream: {n} decisions in {scope} waited {days} days for review and applied"
                );
            }
            if let Err(e) = record_waited(store, scope, n).await {
                eprintln!(
                    "dream: the look at the waited decisions in {scope} wasn't recorded: {e:#}"
                );
            }
            json!({"result": "done", "applied": n, "duration_ms": ms})
        }
        Err(e) => {
            eprintln!("dream: a look at the waited decisions in {scope} ended: {e:#}");
            json!({"result": "failed", "error": writer::redacted(&e), "duration_ms": ms})
        }
    }
}

/// When the night's look last finished ([`WAITED_RECORD`]).
async fn last_waited(store: &Store, scope: &Scope) -> Option<i64> {
    let session = store.pin(scope, MAIN).await.ok()?;
    let body = session.engine_document(store, WAITED_RECORD).await.ok()??;
    serde_json::from_slice::<Value>(&body).ok()?["at"].as_i64()
}

/// Records that the night's look finished, having applied `applied`: an engine document no reader holds.
async fn record_waited(store: &Store, scope: &Scope, applied: usize) -> Result<()> {
    let now = crate::now_micros();
    let body = json!({"kind": "dream_waited", "at": now, "applied": applied});
    let mut e = Episode::sourced(AUTO_BY, body.to_string().as_bytes(), &[WEIGHED_ACL])
        .without_text_index()
        .version_of(WAITED_RECORD);
    e.occurred_at = now;
    store.commit(scope, AUTO_BY, &[e], &[]).await?;
    Ok(())
}

/// Applies each decision of `scope` that has waited for a person at least `days` (its record's `at`) with no one
/// applying or dismissing it: silence is a yes. Not a change to a task note ([`crate::dream_notes`]), which waits for a
/// person however long. Each is applied as a person's Apply is, its review recorded under
/// [`AUTO_BY`] with `auto` and the days it waited, so Review shows it and anyone may still undo it. One whose facts
/// its audience may no longer read, or whose audience reads it only once the owners of what it rests on approve, is
/// left waiting (the release, or those owners, settle it), as a person's Apply would be refused. Returns how many
/// were applied.
///
/// Many go in one commit ([`WAITED_TOGETHER`]), since memory is read again after each. Each keeps a review of its own,
/// and one refused leaves the others to land ([`apply_together`]). The decisions are read again for each commit: one a
/// person dismissed since the last, or whose facts were forgotten, isn't applied. A look ends where the store fails,
/// with that error. That, or a server that stops, leaves each decision applied with its review, or waiting for the next
/// look.
pub async fn apply_waited(store: &Store, scope: &Scope, days: u64) -> Result<usize> {
    apply_waited_by(store, scope, days, WAITED_TOGETHER).await
}

/// How many decisions that waited are applied in one commit, and of how many bytes of records at most.
const WAITED_TOGETHER: usize = 200;
const WAITED_BYTES: usize = 4 << 20;

/// How many commits of one look are made again because another changed a decision of theirs first.
const WAITED_AGAIN: usize = 20;

/// [`apply_waited`], at most `most` in one commit.
pub async fn apply_waited_by(
    store: &Store,
    scope: &Scope,
    days: u64,
    most: usize,
) -> Result<usize> {
    let reader = Principal::new(AUTO_BY, &[]).reading_all();
    let cutoff = crate::now_micros() - days as i64 * 86_400_000_000;
    let mut tried: HashSet<String> = HashSet::new();
    let (mut applied, mut again) = (0, 0);
    loop {
        let read = decisions(store, scope, &reader, true, MAX_READ, None).await?;
        let owners = store.entity_owners(scope).await?;
        let owned: HashSet<&str> = owners.iter().map(|o| o.entity.as_str()).collect();
        // What an owner may have to approve goes by itself: a commit refused leaves rows that memory is read again for.
        let (mut together, mut alone) = (vec![], vec![]);
        let mut size = 0;
        for d in read
            .decisions
            .iter()
            .filter(|d| d.status == Status::Waiting && d.at <= cutoff && d.allows(Action::Apply))
            // Which of a task note's items is right is a person's to say, however long it takes.
            .filter(|d| d.kind != "task")
            // One a person dismissed whose record still waits (what took it from them failed) is theirs to dismiss.
            .filter(|d| !d.review.as_ref().is_some_and(|r| r["action"] == "dismiss"))
        {
            if tried.contains(&d.id) {
                continue;
            }
            if together.len() + alone.len() == most || (size > 0 && size + d.bytes > WAITED_BYTES) {
                break;
            }
            tried.insert(d.id.clone());
            if let Err(e) = may_apply(&read.vis, d) {
                left_waiting(scope, d, days, &e);
                continue;
            }
            size += d.bytes;
            let of_owner = |f: &Fact| owned.contains(&*f.entity) || owned.contains(&*f.value);
            match d.facts.iter().any(|(_, f, _)| of_owner(f)) {
                true => alone.push(vec![d]),
                false => together.push(d),
            }
        }
        if together.is_empty() && alone.is_empty() {
            return Ok(applied);
        }
        if !together.is_empty() {
            alone.push(together);
        }
        let (n, changed, failed) = apply_together(store, scope, days, &read, alone).await;
        // Another commit wrote one of them first: what still waits of them is decided again from what they are now.
        if !changed.is_empty() && again < WAITED_AGAIN {
            again += 1;
            for id in &changed {
                tried.remove(id);
            }
        }
        if n > 0 {
            crate::kept_answers::changed(
                &scope.namespace(),
                "dream decisions applied after waiting",
            );
        }
        applied += n;
        if let Some(e) = failed {
            return Err(e.context(format!(
                "{applied} applied, the rest left for the next look"
            )));
        }
        crate::priority::pause_for_reads().await;
    }
}

/// Applies each of `todo`, decisions that each may be ([`may_apply`]), in one commit; where that is refused for what is
/// in it ([`crate::refused_for_content`]), half of them and then the other, down to the one it is about, which is left
/// waiting. Any other error ends it: it is the store that fails, and fewer in a commit would only be more commits.
/// Returns how many were applied, those of a commit that didn't land because something else changed one of them since
/// `read` ([`ChangedSince`]), and the error that ended it.
async fn apply_together(
    store: &Store,
    scope: &Scope,
    days: u64,
    read: &Read,
    mut todo: Vec<Vec<&Decision>>,
) -> (usize, Vec<String>, Option<anyhow::Error>) {
    let (mut applied, mut changed) = (0, vec![]);
    while let Some(ds) = todo.pop() {
        let changes: Vec<AclChange> = ds
            .iter()
            .map(|d| {
                let review = review_of(AUTO_BY, d, Action::Apply, Some(days), false);
                change_of(read, d, &d.audience, review)
            })
            .collect();
        match store.change_acls_recorded(scope, AUTO_BY, &changes).await {
            Ok(ids) => {
                applied += ids.len();
                for d in ds.iter().filter(|d| ids.contains(&d.id)) {
                    eprintln!(
                        "dream review: {AUTO_BY} applied a {} decision in {scope} after it waited {days} days",
                        d.kind
                    );
                }
            }
            Err(e) if e.is::<ChangedSince>() => changed.extend(ds.iter().map(|d| d.id.clone())),
            Err(e) if !crate::refused_for_content(&e) => return (applied, changed, Some(e)),
            Err(_) if ds.len() > 1 => {
                let (first, rest) = ds.split_at(ds.len() / 2);
                todo.extend([rest.to_vec(), first.to_vec()]);
            }
            Err(e) => left_waiting(scope, ds[0], days, &e),
        }
    }
    (applied, changed, None)
}

fn left_waiting(scope: &Scope, d: &Decision, days: u64, why: &anyhow::Error) {
    eprintln!(
        "dream: a {} decision in {scope} waited {days} days and was left waiting: {why:#}",
        d.kind
    );
}

/// A pass over `scope` now, in the background: within the dream's budget, under its scope lock (a pass already
/// running anywhere holds it, and this one waits its turn), only where this server runs passes itself.
async fn now(state: &Arc<State>, store: &Store, scope: &Scope, who: &Principal) -> Result<Value> {
    use crate::people::directory::Refused;
    if !dream::internal_scheduler() {
        return Err(Refused(
            "here the dream runs as scheduled jobs: start a reconcile dream instead".into(),
        )
        .into());
    }
    let Some(ex) = crate::extract::Extractor::dream_from_env()? else {
        return Err(Refused("no dreaming model is configured (AMPUP_MEMORY_LLM)".into()).into());
    };
    let budget = dream::Budget::default();
    let key = scope.to_string();
    if !RUNNING.lock().unwrap().insert(key.clone()) {
        return Ok(json!({"started": false, "running": true}));
    }
    FAILED.lock().unwrap().remove(&key);
    eprintln!("dream now: {} started a pass over {scope}", who.user());
    let (store, scope) = (store.clone(), scope.clone());
    state.background("dream", async move {
        let _running = crate::running::running(format!("dream now {scope}"));
        let pass = dream::pass(&store, &scope, &ex, &budget, false);
        let pass = crate::rounds::tried("dream", &scope, pass);
        match crate::log_org::with(scope.org_name(), pass).await {
            Ok(r) => eprintln!("dream now over {scope}: {}", r.counts()),
            Err(e) => {
                eprintln!("dream now over {scope} failed: {e:#}");
                FAILED
                    .lock()
                    .unwrap()
                    .insert(key.clone(), (crate::now_micros(), writer::redacted(&e)));
            }
        }
        crate::kept_answers::changed(&scope.namespace(), "a dream pass asked for ran");
        RUNNING.lock().unwrap().remove(&key);
    });
    Ok(json!({"started": true, "running": true}))
}
