//! Orgs, teams and their members.
//!
//! A catalog holds one or more **orgs**; an org holds **teams**. Each org and each team is its own memory
//! scope (a namespace, see [`Scope`]), so a team's memory is isolated from the rest of its org by the
//! catalog itself. A user may belong to several orgs and to several teams in each; which memory they get
//! is the org or team they select (`memstore config set org|team`, or the `x-memstore-org` /
//! `x-memstore-team` headers), checked here against their memberships.
//!
//! The directory is an append-only table of changes (`memory_system.directory`), folded into the
//! current state on read: no row is ever rewritten, and the history says who changed what.
//!
//! Who may change it: whoever reaches the catalog directly (`memstore org …` without a server) or holds an
//! admin API key may do anything; an org's admins manage that org's teams and members.
//!
//! An org can also connect its own identity provider (`memstore auth setup`). People who sign in through it
//! may act in that org only (a provider vouches for its own people, never for another org's), its groups can
//! decide team membership (`memstore auth map-group`), and verified emails at the org's domains join it
//! without an invite (`memstore auth domain add`). Who someone is a member of is therefore worked out per
//! sign-in: [`Directory::access`].
//!
//! Service accounts (`memstore apikey create`) are API keys an org's admins create for CI and other
//! non-people. Only a key's sha256 is stored. A key reads its org's memory, or only its team's, never
//! more, and writes there only if its role is `writer`. An `ingest` key only writes: it reads nothing, so
//! a connector that feeds memory can't be used to read it back. A `recorder` key does nothing as itself: it
//! records runs and asks advice for a member of its org (or team) that it names ([`Directory::holds_member`]).
//!
//! Keys an operator kept in a keys file (`AMPUP_MEMORY_API_KEYS`, `memstore keys new`) move here with
//! `memstore apikey import`: each file row becomes a directory key with the same sha256, so its holder
//! keeps using the same key, and with no more than it had (an admin key, or one holding groups, is
//! refused rather than narrowed in silence or widened). Once a file key is in the directory, the
//! directory decides for it: revoking it there stops it, even while the file still lists it.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{DEFAULT_ORG, Scope, Store, check_name};

/// One change, as stored.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    /// When it was made (µs since epoch); changes apply in this order.
    pub at: i64,
    pub actor: String,
    /// `org.create`, `org.delete`, `org.purged` (its memory is gone), `workspace.set` (the org is a workspace:
    /// [`crate::workspace`]), `team.create`, `team.delete`,
    /// `member.add` (or a role change), `member.remove`, `member.forget` (a tombstone: the person's
    /// memories were deleted), `member.request` (the person asked to join; an invite answers it),
    /// `member.decline` (an admin turned them away), `team.add` (a member joins a team), `team.remove`, `org.profile`,
    /// `auth.provider`, `org.auth0` (the org's Auth0 Organization), `domain.add`, `domain.remove`,
    /// `group.map`, `group.unmap`, `key.create`, `key.revoke`. Deployment-wide, with no org (`""`):
    /// `user.disable` and `user.enable` (every request as `user` refused, or let back in), `closure.set` (the
    /// groups added to and removed from `user`'s closure, JSON [`ClosureEdit`]; both empty clears it) and
    /// `team.csv` (the pilot team csv, the detail; no detail clears it).
    pub op: String,
    pub org: String,
    pub team: Option<String>,
    pub user: Option<String>,
    pub role: Option<String>,
    /// `org.profile`: the org's memory profile, JSON. `auth.provider`: its identity provider, JSON (none:
    /// removed). `org.auth0`: the Auth0 Organization's id (none: unbound). `domain.add|remove`: the domain. `group.map|unmap`: the provider's group. `key.create`:
    /// the key, JSON ([`KeyDetail`]; an imported file key names the row it came from). `key.revoke`: the
    /// key's name. `member.forget`: what was removed, as counts ([`Forgotten`]), never content.
    pub detail: Option<String>,
    /// The format of this change: 1 for every change an older engine folds right (a row from before
    /// versions is 1 too), else the version that gave it its meaning (2: a key's source prefixes, which an
    /// engine before them would ignore, letting the key write anything). A change of a version newer than
    /// [`EVENT_VERSION`] is never folded: see [`Folded::apply`].
    pub version: i64,
}

/// How long after a decline a person may ask to join again (µs): a day.
pub const ASK_AGAIN_AFTER: i64 = 86_400 * 1_000_000;
/// How many people may wait to join one org at once: past it, asking is refused until an admin answers some.
pub const MAX_PENDING: usize = 100;
/// How many other scopes one scope's readers may also search (`Settings::reads`): each is searched on every read.
const MAX_READS: usize = 8;
/// The most sources one compile round may take (`Settings::compile_batch`).
const MAX_COMPILE_BATCH: usize = 100;
/// The most people `share_people` may ask for: past an org's size, nothing is ever shared.
const MAX_SHARE_PEOPLE: usize = 50;
/// The most rewarded runs `advice_personal_runs` may name: the server's own bar for a person's first map
/// (`AMPUP_MEMORY_ADVICE_MIN_NEW`) is 10 by default, and the setting only ever lowers bars.
const MAX_PERSONAL_RUNS: usize = 10;
/// The `advice_personal_runs` an org starts with: a person's own note at 2 of their rewarded sessions of a kind of
/// task, written again after 2 new ones, instead of the server's bars (2 wrong or 4 right, then 5 new). One person
/// using memory alone gets their own advice within days, where a team note never comes (it needs two people). 2, not
/// 1: no note rests on a single run.
pub const NEW_ORG_PERSONAL_RUNS: usize = 2;

/// What a scope's `advice_personal_runs` says ([`Settings::advice_personal_runs`]): a number of rewarded runs (`0`
/// unsets it), or `"off"`, which turns it off there whatever its org or the server says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersonalRuns {
    Runs(usize),
    Off,
}

impl Serialize for PersonalRuns {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            PersonalRuns::Runs(n) => s.serialize_u64(*n as u64),
            PersonalRuns::Off => s.serialize_str("off"),
        }
    }
}

impl<'de> Deserialize<'de> for PersonalRuns {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        match Value::deserialize(d)? {
            Value::Number(n) if n.as_u64().is_some() => {
                Ok(PersonalRuns::Runs(n.as_u64().unwrap_or_default() as usize))
            }
            Value::String(s) => s.parse().map_err(serde::de::Error::custom),
            other => Err(serde::de::Error::custom(format!(
                "advice_personal_runs is a number of rewarded runs (0 unsets it) or \"off\", not {other}"
            ))),
        }
    }
}

impl std::str::FromStr for PersonalRuns {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        match s.trim() {
            "off" => Ok(PersonalRuns::Off),
            n => n.parse().map(PersonalRuns::Runs).map_err(|_| {
                format!(
                    "advice_personal_runs is a number of rewarded runs (0 unsets it) or \"off\", not {s:?}"
                )
            }),
        }
    }
}
/// What a scope's compile sources may be said to be (`Settings::compile_kind`); `""` unsets it.
pub const COMPILE_KINDS: &[&str] = &["", "errors", "changes", "conversations"];
/// How advice routes over a scope's compiled skills (`Settings::advice_skills`); `""` unsets it.
pub const ADVICE_SKILLS: &[&str] = &["", "fallback", "together", "off"];
/// How hard advice curation merges duplicated situations (`Settings::advice_merge`); `""` unsets it.
pub const ADVICE_MERGE: &[&str] = &["", "conservative", "aggressive"];
/// The most bytes an org's or team's context holds ([`Settings::context`]): it goes into every model call that
/// distills the scope's memory.
pub const MAX_CONTEXT: usize = 8_000;

/// How the MCP instructions and the session tools' descriptions read (`Settings::instructions`); `""` unsets it.
pub const INSTRUCTIONS: &[&str] = &["", "default", "purpose"];

/// The newest directory change format this engine understands, and the one it writes. Bump it when a
/// change's meaning changes in a way an older engine would get wrong (a new field it would ignore, a
/// new meaning of an op it knows). Rolling deploys upgrade every reader before any writer writes the new
/// version: an older reader that meets it stops folding there (it serves the directory as of the change
/// before, signs no one in, refuses directory writes, and raises `memstore_directory_blocked`). Only a
/// change that needs it is written at it ([`SOURCES_VERSION`], [`PURGE_VERSION`], [`USERS_VERSION`],
/// [`PERSONAL_VERSION`], [`SIGNIN_VERSION`], [`TENANTS_VERSION`], [`READERS_VERSION`], [`ADMIN_KEY_VERSION`]); every
/// other change stays at 1, so an older reader folds on until a change it would get wrong. An op this
/// engine doesn't know stops the fold too, whatever its version ([`OPS`]).
pub const EVENT_VERSION: i64 = 9;

/// The version of a change whose op is newer than this engine ([`OPS_VERSION`] and up). From this engine on,
/// every engine stops folding at an op it doesn't know, at any version; an engine before it reads at most
/// version 3 and skipped such an op, so a new op is written at this version for that engine to stop too.
pub const OPS_VERSION: i64 = 4;

/// Every op this engine folds (`member.forget` is a record only: it changes nothing). A change of any other
/// op stops the fold there, as a change of a newer version does ([`Folded::apply`]): an engine that skipped
/// it would serve a directory the change may have narrowed (a new kind of revoke or removal).
pub const OPS: &[&str] = &[
    "org.create",
    "org.delete",
    "org.purged",
    "org.cleared",
    "org.profile",
    "org.settings",
    "org.auth0",
    "workspace.set",
    "team.create",
    "team.delete",
    "team.purged",
    "team.add",
    "team.remove",
    "member.add",
    "member.remove",
    "member.forget",
    "member.request",
    "member.decline",
    "signin.request",
    "signin.approve",
    "signin.decline",
    "auth.provider",
    "domain.add",
    "domain.remove",
    "group.map",
    "group.unmap",
    "key.create",
    "key.revoke",
    "key.sources",
    "user.disable",
    "user.enable",
    "closure.set",
    "team.csv",
    "member.attrs",
    "platform.template",
];

/// The key an org's limits (`set_limits`) are written under, in an org-wide `org.settings` change. They ride on
/// that op, not one of their own, so an engine from before limits folds the change as settings that set nothing
/// (it reads no such setting) and folds on: a limit only holds spending back, so an engine that doesn't know it
/// serves everything else right, where an op it doesn't know would stop its fold ([`OPS`]). Settings are
/// written from [`Settings`], which has no field of this name, so an org's admins can't write limits.
const LIMITS_KEY: &str = "limits";

/// The limits an `org.settings` change's detail sets, if it is a `set_limits` change: `Some(None)` for limits
/// that don't read (none, then: the planner only writes ones that read).
fn limits_in(detail: Option<&str>) -> Option<Option<crate::limits::OrgLimits>> {
    let v: Value = serde_json::from_str(detail?).ok()?;
    let l = v.get(LIMITS_KEY)?;
    Some(serde_json::from_value(l.clone()).ok())
}

/// The key an org's display name and aliases (`set_names`) are written under, in an org-wide `org.settings`
/// change, as its limits are ([`LIMITS_KEY`]): an engine from before them folds the change as settings that set
/// nothing and folds on, serving the org under its name alone. [`Settings`] has no field of this name.
const NAMES_KEY: &str = "names";

/// The longest display name (`set_names`), in characters.
const MAX_DISPLAY_NAME: usize = 100;

/// The most aliases an org has (`set_names`).
const MAX_ALIASES: usize = 10;

/// An org's display name and aliases, as a `set_names` change writes them: all of both, each time.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Names {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub aliases: BTreeSet<String>,
}

/// The names an `org.settings` change's detail sets, if it is a `set_names` change.
fn names_in(detail: Option<&str>) -> Option<Names> {
    let v: Value = serde_json::from_str(detail?).ok()?;
    serde_json::from_value(v.get(NAMES_KEY)?.clone()).ok()
}

/// Whether this engine folds `e`: a version it reads, of an op it knows.
pub fn readable(e: &Event) -> bool {
    e.version <= EVENT_VERSION && OPS.contains(&e.op.as_str())
}

/// Why the fold stopped at a change of `version` ([`Folded::blocked`]).
pub fn blocked_why(version: i64) -> String {
    if version > EVENT_VERSION {
        format!("a change of version {version}, newer than this engine reads ({EVENT_VERSION})")
    } else {
        format!(
            "a change of an op this engine doesn't know (at version {version}: a newer engine wrote it)"
        )
    }
}

/// The version of `org.delete`. An engine from before purging (it reads version 1 only) would let the name
/// be created again while its old memory is still there, and the new org would read it: that engine stops
/// at the delete instead, and plans nothing more. Every engine that reads version 2 knows purging.
pub const PURGE_VERSION: i64 = 2;

/// The version of a change that holds a key to source prefixes (`key.create` with sources, `key.sources`):
/// an engine before it would fold the key without them, free to write any source.
pub const SOURCES_VERSION: i64 = 2;

/// The version of a deployment-wide access change that narrows access (`user.disable`, `closure.set`,
/// `team.csv`): an engine before them kept these in its own process only, and folding on without them would
/// let a user disabled through another server in, or keep a group removed through it. (`user.enable` stays
/// at 1: an engine that misses it only refuses more.)
pub const USERS_VERSION: i64 = 3;

/// The version of a `key.create` that makes a member's personal key (one with an `owner`): an engine before it
/// would fold it as a service key of the org, reading as the key rather than as its owner, and keep it after
/// the owner is removed.
pub const PERSONAL_VERSION: i64 = 5;

/// The version of an `org.settings` change that sets which sign-ins an org takes (`require_mfa`, `require_sso`):
/// an engine before it would fold the change as settings that set nothing, and let a sign-in that names no org in.
pub const SIGNIN_VERSION: i64 = 6;

/// The version of an `org.create` that records the platform tenant it was made for (its detail's `tenant`), and of
/// the tenants' own ops (`member.attrs`, `platform.template`): an engine before it would fold the org without its
/// tenant, so a platform's request naming that tenant would make it a second org.
pub const TENANTS_VERSION: i64 = 7;

/// The version of a `key.create` whose ingest key is made with readers ([`ServiceKey::readers`]): an engine before it
/// would fold the key without them, and pass what it sends to readers its maker didn't name.
pub const READERS_VERSION: i64 = 8;

/// The version of a `key.create` that makes an admin key ([`KeyRole::Admin`]): an engine before it can't read the
/// role, and must stop folding there rather than skip the key or take it for another role.
pub const ADMIN_KEY_VERSION: i64 = 9;

/// The longest a personal key may live, in seconds: it is a person's bearer, so it always expires.
pub const PERSONAL_KEY_MAX_SECS: i64 = 365 * 24 * 3600;

/// The most personal keys one member holds in an org.
pub const PERSONAL_KEYS_MAX: usize = 10;

/// A user's closure edit (`closure.set`): groups added to, and removed from, what their token carries.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ClosureEdit {
    #[serde(default)]
    pub add: Vec<String>,
    #[serde(default)]
    pub remove: Vec<String>,
}

impl Event {
    pub fn new(actor: &str, op: &str, org: &str) -> Self {
        Event {
            at: 0,
            actor: actor.into(),
            op: op.into(),
            org: org.into(),
            team: None,
            user: None,
            role: None,
            detail: None,
            version: 1,
        }
    }
    pub(crate) fn team(mut self, team: &str) -> Self {
        self.team = Some(team.into());
        self
    }
    pub fn user(mut self, user: &str) -> Self {
        self.user = Some(user.into());
        self
    }
    fn role(mut self, role: Role) -> Self {
        self.role = Some(role.as_str().into());
        self
    }
    pub fn detail(mut self, detail: &str) -> Self {
        self.detail = Some(detail.into());
        self
    }
    /// Written at [`OPS_VERSION`]: an op newer than some engines, which must stop at it, not skip it.
    fn new_op(mut self) -> Self {
        self.version = self.version.max(OPS_VERSION);
        self
    }

    /// One line for people: what changed.
    pub fn describe(&self) -> String {
        let team = self.team.as_deref().unwrap_or("");
        let user = self.user.as_deref().unwrap_or("");
        let role = self.role.as_deref().unwrap_or("member");
        let org = &self.org;
        match self.op.as_str() {
            "org.create" => format!("create org {org}"),
            "org.delete" => format!("delete org {org}"),
            "org.purged" => match crate::offboard::folder_not_checked(self) {
                None => format!("purge the memory of org {org}"),
                Some(why) => format!(
                    "purge the memory of org {org}, but its folders were not looked in for files no table names: {why}"
                ),
            },
            "org.cleared" => format!("clear the memory of org {org}"),
            "team.purged" => match crate::team_purge::Step::of(self) {
                Some(crate::team_purge::Step::Done(_)) => {
                    format!("the memory of team {org}/{team} is purged")
                }
                _ => format!("purge the memory of team {org}/{team}"),
            },
            "member.forget" => match self
                .detail
                .as_deref()
                .and_then(|d| serde_json::from_str::<Forgotten>(d).ok())
            {
                Some(f) => format!(
                    "forget {user} in {org}: {} episodes, {} facts, {} quotes and {} closures deleted",
                    f.episodes, f.facts, f.quotes, f.closures
                ),
                None => format!("forget {user} in {org}"),
            },
            "team.create" => format!("create team {org}/{team}"),
            "team.delete" => format!("delete team {org}/{team}"),
            "member.add" => format!("{user} is {role} of {org}"),
            "member.remove" => format!("remove {user} from {org}"),
            "member.request" => format!("{user} asked to join {org}"),
            "member.decline" => format!("turn {user} away from {org}"),
            "team.add" if self.role.as_deref() == Some("admin") => {
                format!("make {user} an admin of {org}/{team}")
            }
            "team.add" if self.role.is_some() => format!("{user} is no admin of {org}/{team}"),
            "team.add" => format!("add {user} to {org}/{team}"),
            "team.remove" => format!("remove {user} from {org}/{team}"),
            "org.profile" => format!("set the memory profile of {org}"),
            "org.settings" if team.is_empty() && limits_in(self.detail.as_deref()).is_some() => {
                format!(
                    "set {org}'s limits: {}",
                    crate::limits::limits_json(
                        &limits_in(self.detail.as_deref())
                            .flatten()
                            .unwrap_or_default()
                    )
                )
            }
            "org.settings" => format!(
                "set {org}{} settings: {}",
                if team.is_empty() {
                    "'s".to_string()
                } else {
                    format!("/{team}'s")
                },
                self.detail.as_deref().unwrap_or("{}")
            ),
            "workspace.set" => format!("make {org} a workspace"),
            "auth.provider" => match self
                .detail
                .as_deref()
                .and_then(|d| serde_json::from_str::<Provider>(d).ok())
            {
                Some(p) => format!(
                    "{org} signs in with {} ({}){}",
                    p.kind,
                    p.issuer,
                    if p.required { ", required" } else { "" }
                ),
                None => format!("{org} signs in with the server's identity provider"),
            },
            "org.auth0" => match self.detail.as_deref() {
                Some(id) => format!("{org} is Auth0 organization {id}"),
                None => format!("{org} is bound to no Auth0 organization"),
            },
            "domain.add" => format!(
                "verified emails at {} join {org}{}",
                self.detail.as_deref().unwrap_or(""),
                if team.is_empty() {
                    String::new()
                } else {
                    format!(" and {org}/{team}")
                }
            ),
            "user.disable" => format!("disable {user}"),
            "user.enable" => format!("let {user} back in"),
            "closure.set" => format!(
                "set {user}'s closure edit: {}",
                self.detail.as_deref().unwrap_or("{}")
            ),
            "member.attrs" => format!("set what the platform says of {user} in {org}"),
            "platform.template" => "set a platform's template for its tenants".into(),
            "team.csv" if self.detail.is_none() => "clear the pushed team csv".into(),
            "team.csv" => "replace the team csv".into(),
            "domain.remove" => format!(
                "emails at {} no longer join {org}",
                self.detail.as_deref().unwrap_or("")
            ),
            "group.map" => format!(
                "group {} joins {org}/{team}",
                self.detail.as_deref().unwrap_or("")
            ),
            "group.unmap" => format!(
                "group {} no longer joins {org}/{team}",
                self.detail.as_deref().unwrap_or("")
            ),
            "key.create" => match self
                .detail
                .as_deref()
                .and_then(|d| serde_json::from_str::<KeyDetail>(d).ok())
            {
                Some(k) => {
                    format!(
                        "{} {}{} key {} for {}{}",
                        match (k.imported_user(), &k.owner) {
                            (Some(u), _) => format!("import a file key acting as {u} as"),
                            (None, Some(u)) => format!("create {u}'s personal"),
                            (None, None) => "create".into(),
                        },
                        if k.held { "held " } else { "" },
                        k.role.as_str(),
                        k.name,
                        k.team
                            .as_deref()
                            .map_or(org.clone(), |t| format!("{org}/{t}")),
                        k.expires_at
                            .map(|t| format!(", expiring at {t} (seconds since epoch)"))
                            .unwrap_or_default()
                    ) + &sources_note(&k.sources)
                        + &readers_note(&k.readers)
                }
                None => format!("create a key for {org}"),
            },
            "key.sources" => match self
                .detail
                .as_deref()
                .and_then(|d| serde_json::from_str::<KeySources>(d).ok())
            {
                Some(k) if k.sources.is_empty() => {
                    format!("key {} of {org} writes any source", k.name)
                }
                Some(k) => format!("key {} of {org}{}", k.name, sources_note(&k.sources)),
                None => format!("change a key's sources in {org}"),
            },
            "key.revoke" => format!(
                "revoke key {} of {org}",
                self.detail.as_deref().unwrap_or("")
            ),
            other => format!("{other} {org} {team} {user}"),
        }
    }
}

/// What `memstore users forget` removed from one org's memory: counts only, never content. The
/// `member.forget` tombstone's detail.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Forgotten {
    /// Episodes the person wrote (`remember_memory`), each gone with its body.
    pub episodes: usize,
    /// Facts that cited any of them.
    pub facts: usize,
    /// Backfilled quotes of those facts.
    pub quotes: usize,
    /// Closures whose evidence was one of them.
    pub closures: usize,
    /// Answers they logged (`log_answer`): their questions.
    #[serde(default)]
    pub answers: usize,
    /// Feedback they gave on facts (`feedback_memory`).
    #[serde(default)]
    pub feedback: usize,
    /// Records a purge left, their text stored less than an hour ago (one released or past its retention, which may be
    /// written again just then): a later purge takes them. No reader sees them meanwhile.
    #[serde(default, skip_serializing_if = "none")]
    pub left_for_later: usize,
    /// How long ago the first of those was released or ran out of its retention: one sent again all the time waits on.
    #[serde(default, skip_serializing_if = "none")]
    pub oldest_left_secs: usize,
}

fn none(n: &usize) -> bool {
    *n == 0
}

impl Forgotten {
    pub fn add(&mut self, o: &Forgotten) {
        self.answers += o.answers;
        self.feedback += o.feedback;
        self.episodes += o.episodes;
        self.facts += o.facts;
        self.quotes += o.quotes;
        self.closures += o.closures;
        self.left_for_later += o.left_for_later;
        self.oldest_left_secs = self.oldest_left_secs.max(o.oldest_left_secs);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Manages the org's teams and members.
    Admin,
    #[default]
    Member,
    /// Reads the org's memory and writes nothing: no memory, runs, votes, sessions or logged answers, and only reader
    /// personal keys ([`Directory::reads_only`]). Not counted among the people an org learns from (shared facts, a
    /// team note's holdout).
    Viewer,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Admin => "admin",
            Role::Member => "member",
            Role::Viewer => "viewer",
        }
    }

    /// How much it holds: an invite raises a role to this, never lowers it.
    fn rank(self) -> u8 {
        match self {
            Role::Viewer => 0,
            Role::Member => 1,
            Role::Admin => 2,
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "admin" => Ok(Role::Admin),
            "member" => Ok(Role::Member),
            "viewer" => Ok(Role::Viewer),
            _ => anyhow::bail!("role is admin, member or viewer, got {s:?}"),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Org {
    pub members: BTreeMap<String, Role>,
    /// Each team's members.
    pub teams: BTreeMap<String, BTreeSet<String>>,
    /// What this org wants from memory (`memstore org init`), shown to agents that connect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<Profile>,
    /// The org's own identity provider (`memstore auth setup`). Shown without its client secret.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "provider_view"
    )]
    pub provider: Option<Provider>,
    /// The Auth0 Organization (`org_…`) whose sign-ins through the platform's Auth0 tenant count here
    /// (`AMPUP_MEMORY_AUTH0_ISSUER`). Set by the operator only; one Auth0 Organization is one org's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth0_org: Option<String>,
    /// Email domains whose verified addresses join the org without an invite, each with the team they
    /// join too (if any).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub domains: BTreeMap<String, Option<String>>,
    /// The org provider's groups, each with the teams its members are in.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub groups: BTreeMap<String, BTreeSet<String>>,
    /// Its service accounts' live keys, by name (revoked ones are gone).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub keys: BTreeMap<String, ServiceKey>,
    /// Set when the org is a workspace (`memstore workspace create`): an isolated, disposable memory, with
    /// its limits and time to live ([`crate::workspace`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<crate::workspace::Spec>,
    /// How the org's memory runs (`set_settings`), and each team's where its admins set it apart.
    #[serde(skip_serializing_if = "Settings::is_empty")]
    pub settings: Settings,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub team_settings: BTreeMap<String, Settings>,
    /// Each team's admins (`set_team_admin`): members of the team who also change its own context and decide what
    /// its reviews propose for it ([`Directory::is_team_admin`]), and read its people's usage totals while the org
    /// shows its people's activity, nothing else of the org's. Leaving the team, or the
    /// org, ends it; a team deleted and made again starts with none.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub team_admins: BTreeMap<String, BTreeSet<String>>,
    /// People an admin removed: a domain or a group doesn't bring them back (an invite does).
    #[serde(skip)]
    pub(crate) removed: BTreeSet<String>,
    /// People who asked to join (`request_join`, what `memstore join` sends when the directory doesn't hold
    /// them) and wait for an admin, each with when they asked (µs). An invite or `add_member` lets them in;
    /// `decline` turns them away. Nothing until then: a request grants no access.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub pending: BTreeMap<String, i64>,
    /// People an admin turned away, with when (µs): they ask again after [`ASK_AGAIN_AFTER`], not before, so
    /// a decline isn't answered with another mail to every admin at once. An invite clears it.
    #[serde(skip)]
    declined: BTreeMap<String, i64>,
    /// Members who signed in with a password the platform's Auth0 tenant hasn't verified the email of
    /// (`request_signin`): each with the Auth0 account that signed in and when (µs). Nothing until an
    /// admin approves it (`approve_signin`): anyone can make a password account under any email, so the
    /// email alone vouches for no one.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub signin_requests: BTreeMap<String, SignInRequest>,
    /// The Auth0 account (`sub`) an admin approved for each member whose email the tenant hasn't verified:
    /// that account, and no other, signs in to this org as them ([`Directory::access`]), and in no other
    /// org, since only this org's admins vouched for it.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub signin_approved: BTreeMap<String, String>,
    /// Unverified sign-ins an admin turned away, with when (µs): asked again after [`ASK_AGAIN_AFTER`].
    #[serde(skip)]
    signin_declined: BTreeMap<String, i64>,
    /// Who made it, where that matters: `provisioner` for an org a provisioner key created (a sign-up service's),
    /// which that key may go on setting up (`provisioner_may`). None for any other.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    /// What it is held to (`set_limits`, [`crate::limits`]): none by default. For a platform's tenant, its own limits
    /// over its platform's template's ([`Org::own_limits`], [`crate::people::tenants::Template`]).
    #[serde(skip_serializing_if = "crate::limits::OrgLimits::is_empty")]
    pub limits: crate::limits::OrgLimits,
    /// The settings its admins (or the operator) set themselves: [`Org::settings`] is these over its platform's
    /// template, for a platform's tenant, and these alone for any other org.
    #[serde(skip)]
    pub own_settings: Settings,
    /// The limits set on it itself ([`Org::limits`] is these over its platform's template).
    #[serde(skip)]
    pub own_limits: crate::limits::OrgLimits,
    /// The platform tenant it was made for (`x-memstore-tenant`), with `created_by` naming the platform.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
    /// What a platform says of its members (`member.attrs`): their email and display name, attributes only, never
    /// who they are.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub attrs: BTreeMap<String, MemberAttrs>,
    /// The users forgotten here (`member.forget`): a platform's user named again after a forget is enrolled under a
    /// new member name ([`crate::people::tenants::current_member`]).
    #[serde(skip)]
    pub forgotten: BTreeSet<String>,
    /// The last forget of each user forgotten here ([`crate::forgets`]). Kept when they are invited again: a write begun
    /// before it is still refused.
    #[serde(skip)]
    pub forgot: BTreeMap<String, crate::forgets::Forgot>,
    /// Which org of this name it is: the time (µs) the directory's log stamped on its `org.create` (0: the
    /// default org, or one created before the log). A name taken again after a delete is another org, with
    /// another incarnation; audit rows carry the one they were recorded for ([`crate::audit`]).
    #[serde(skip)]
    pub created_at: i64,
    /// When its memory was last emptied (`org.cleared`, the operator's `clear_org`), µs; 0: never. What was asked or
    /// written before it is no longer the org's: a slow writer that read it before the clear writes none of it after.
    #[serde(skip)]
    pub cleared_at: i64,
    /// When each team was last made (`team.create`), µs. A team made again after `purge_team` is a new team:
    /// what was asked or written in the old one before it is not the new one's.
    #[serde(skip)]
    pub team_made_at: BTreeMap<String, i64>,
    /// Teams whose memory was deleted (`team.purged`, `purge_team`), and when, µs: until such a team is made
    /// again, nothing is written for it, and once it is, nothing from before its making.
    #[serde(skip)]
    pub team_purged: BTreeMap<String, i64>,
    /// Of those, the ones made again since, and when each first was, µs: its memory is the name's own from there.
    /// Kept when the team is deleted keeping its memory (`delete_team`), until it is purged again.
    #[serde(skip)]
    pub team_since_purge: BTreeMap<String, i64>,
    /// The purges of teams begun and not ended, by the team's name: the id of each one's claim
    /// ([`crate::team_purge`]). While one is open the team isn't made again.
    #[serde(skip)]
    pub team_purges: BTreeMap<String, String>,
    /// What people see it called (`set_names`). None: its name, which is what its memory is kept under and
    /// never changes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Other names that select it (`set_names`, the operator's): `x-memstore-org`, `?org=`, `/admin`'s `org`
    /// and `join --org` take each as this org ([`Directory::org_named`]). Its memory stays under its name.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub aliases: BTreeSet<String>,
}

/// The domain of a platform's member addresses ([`crate::people::tenants::member_name`]): reserved, so no identity
/// provider issues it.
pub const MEMBERS_DOMAIN: &str = ".members.invalid";

/// What a platform says of one of its tenant's members (`member.attrs`): attributes, never their identity.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberAttrs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// A member's sign-in whose email the platform's Auth0 tenant hasn't verified, waiting for an admin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignInRequest {
    /// The Auth0 account that signed in (its `sub`, a password account: `auth0|…`).
    pub sub: String,
    /// When it last asked (µs).
    pub at: i64,
}

impl Org {
    /// Since when what is asked or written is this org's: its making, or the last time its memory was emptied.
    pub fn since(&self) -> i64 {
        self.created_at.max(self.cleared_at)
    }

    /// Whether the last thing that ended `team` was a purge, and it wasn't made since: nothing under its name is
    /// anyone's. False for a team made again and then deleted keeping its memory (`delete_team`).
    pub fn team_is_purged(&self, team: &str) -> bool {
        self.team_purged.contains_key(team) && !self.team_since_purge.contains_key(team)
    }

    /// The claim of the purge of `team` begun and not ended, if there is one.
    pub fn purge_of(&self, team: &str) -> Option<&str> {
        self.team_purges.get(team).map(String::as_str)
    }

    /// From when (µs) a team's rows in the shared ledger are its own: all of them for a team never purged (0); none
    /// while a purged team is gone (`i64::MAX`), a write that lagged its purge included; once re-created, those
    /// from its first making after the purge on, also through a delete that keeps its memory. A purge leaves the
    /// rows to the ledger's next compaction, which drops the rest.
    pub fn ledger_since(&self, team: &str) -> i64 {
        let Some(purged) = self.team_purged.get(team) else {
            return 0;
        };
        self.team_since_purge
            .get(team)
            .map_or(i64::MAX, |m| (*m).max(*purged))
    }

    /// Since when what is asked or written in `scope` (one of this org's) is still its: the org's [`Org::since`],
    /// and for a team also its making. None for a team the org no longer has: nothing written for it is kept.
    pub fn since_in(&self, scope: &crate::Scope) -> Option<i64> {
        let crate::Scope::Team(id) = scope else {
            return Some(self.since());
        };
        let team = id.split_once('/').map_or(id.as_str(), |(_, t)| t);
        if !self.teams.contains_key(team) {
            // A purged team is gone; a scope the directory never held as a team (a local server's, the default
            // org's) or one deleted keeping its memory (`delete_team`) is the org's as before, from its making
            // after a purge if there was one.
            return match self.team_is_purged(team) {
                true => None,
                false => Some(
                    self.since()
                        .max(self.team_since_purge.get(team).copied().unwrap_or(0)),
                ),
            };
        }
        Some(
            self.since()
                .max(self.team_made_at.get(team).copied().unwrap_or(0)),
        )
    }

    /// The org as one of its members who isn't an admin sees it (`/admin {"op": "show"}`): themselves, with
    /// their role and teams, the people in those teams (each with their role: who they share a memory with),
    /// and the org's profile (which agents that connect are shown anyway). Not the org's other members, other
    /// teams, other people's keys, the provider, the domains or who asked to join: those are its admins'.
    pub fn member_view(&self, user: &str, access: &Access) -> Value {
        let user = user_id(user);
        let teams: BTreeMap<&String, Vec<&String>> = access
            .teams
            .iter()
            .map(|t| {
                let people: Vec<&String> = match self.teams.get(t) {
                    Some(p) if p.contains(&user) => p.iter().collect(),
                    _ => vec![&user],
                };
                (t, people)
            })
            .collect();
        let mut members: BTreeMap<&String, Role> = BTreeMap::new();
        for p in teams.values().flatten() {
            if let Some(role) = self.members.get(*p) {
                members.insert(p, *role);
            }
        }
        members.insert(&user, access.role);
        let mut v = json!({"members": members, "teams": teams});
        if let Some(p) = &self.profile {
            v["profile"] = json!(p);
        }
        // Their own personal keys: theirs to see and revoke.
        let keys: BTreeMap<&String, &ServiceKey> = self
            .keys
            .iter()
            .filter(|(_, k)| k.owner.as_deref() == Some(user.as_str()))
            .collect();
        if !keys.is_empty() {
            v["keys"] = json!(keys);
        }
        v
    }

    /// Whether an admin turned down `user`'s unverified sign-in (a [`user_id`]) less than
    /// [`ASK_AGAIN_AFTER`] before `now` (µs).
    pub fn signin_declined_since(&self, user: &str, now: i64) -> bool {
        self.signin_declined
            .get(user)
            .is_some_and(|at| now - at < ASK_AGAIN_AFTER)
    }

    /// Whether an admin removed `user` (a [`user_id`]) and no invite brought them back.
    pub fn removed(&self, user: &str) -> bool {
        self.removed.contains(user)
    }

    /// When the forget of `user` (a [`user_id`]) that isn't done yet began (µs), if there is one: running, or stopped
    /// before its end and to be run again.
    pub fn forgetting(&self, user: &str) -> Option<i64> {
        let f = self.forgot.get(user)?;
        f.done.is_none().then_some(f.at)
    }

    /// The platform it was made for, if it is a platform's tenant (`created_by` is `platform:<name>`).
    pub fn platform(&self) -> Option<&str> {
        self.created_by
            .as_deref()?
            .strip_prefix(crate::people::tenants::PLATFORM_MARK)
    }

    /// Its settings and limits as they hold: its own over its platform's template, if it is a tenant.
    fn inherit(&mut self, templates: &BTreeMap<String, crate::people::tenants::Template>) {
        let t = self.platform().and_then(|p| templates.get(p));
        let mut settings = t.map(|t| t.settings.clone()).unwrap_or_default();
        settings.merge(self.own_settings.clone());
        self.settings = settings;
        let mut limits = self.own_limits.clone();
        if let Some(t) = t {
            limits.monthly_model_tokens = limits
                .monthly_model_tokens
                .or(t.limits.monthly_model_tokens);
            limits.max_episodes = limits.max_episodes.or(t.limits.max_episodes);
            limits.expires_at = limits.expires_at.or(t.limits.expires_at);
        }
        self.limits = limits;
    }
}

/// What a service key may do in its scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum KeyRole {
    #[default]
    Reader,
    /// Also writes (`remember_memory`).
    Writer,
    /// Only writes: every read (search, query, episodes, the org's profile) is refused.
    Ingest,
    /// Manages its org's membership and nothing else (a SCIM bridge's): adds members (never admins),
    /// removes members (never admins), and makes, deletes and fills teams through `/admin`, and reads the
    /// org's `show`. It reads and writes no memory. Org-wide only: never a team's.
    Directory,
    /// Acts for a member of its org (or its team) it names in `x-memstore-as`, on runs, rewards, advice and
    /// sessions only (a CI job recording a pull request's review as the request's author): the request is then
    /// that member's. As itself it reads and writes nothing.
    Recorder,
    /// A local server's own admin (`serve --local`), taken on its keyed port only: it reads and writes the whole
    /// memory and runs the local caller's `/admin` and `/browse` ops, as the server's own port does for whoever
    /// reaches it. Org-wide only: no team, sources, readers or hold. Never taken anywhere else. Written at
    /// [`ADMIN_KEY_VERSION`].
    Admin,
}

impl KeyRole {
    pub fn as_str(self) -> &'static str {
        match self {
            KeyRole::Reader => "reader",
            KeyRole::Writer => "writer",
            KeyRole::Ingest => "ingest",
            KeyRole::Directory => "directory",
            KeyRole::Recorder => "recorder",
            KeyRole::Admin => "admin",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "reader" => Ok(KeyRole::Reader),
            "writer" => Ok(KeyRole::Writer),
            "ingest" => Ok(KeyRole::Ingest),
            "directory" => Ok(KeyRole::Directory),
            "recorder" => Ok(KeyRole::Recorder),
            "admin" => Ok(KeyRole::Admin),
            _ => anyhow::bail!(
                "a key's role is reader, writer, ingest, directory, recorder or admin, got {s:?}"
            ),
        }
    }
}

/// A service account's key, as the directory holds it. Shown without its hash.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct ServiceKey {
    /// Reads (and writes) this team only; none: the org's own memory.
    pub team: Option<String>,
    pub role: KeyRole,
    /// When it stops working, in seconds since the epoch.
    pub expires_at: Option<i64>,
    /// An ingest key writes (and retracts) only sources starting with one of these; none: any source.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    /// An ingest key's readers: who may read the traces it sends to `/v1/traces` when the export names none, and
    /// the most it may write to, there (`x-memstore-readers`) and through `/ingest` (an episode's `acl`). None: every
    /// write names its own.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub readers: Vec<String>,
    pub created_by: String,
    /// µs since the epoch, like every event's time.
    pub created_at: i64,
    /// sha256 of the key, hex: what a bearer is matched against. Never shown.
    #[serde(skip)]
    pub sha256: String,
    /// When it last authenticated, µs since the epoch: not part of the directory's log, filled in from
    /// the servers' usage records ([`Directory::with_usage`]) for views. None: never (or not looked up).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<i64>,
    /// The user an imported file key acted as ([`user_id`]): it reads its scope only while they are a
    /// member there, and removing them revokes it.
    #[serde(skip)]
    pub imported_user: Option<String>,
    /// A personal key's member ([`user_id`]): requests made with it are theirs, read and written as they
    /// would be signed in (never as an admin), while the directory holds them in the org; removing them
    /// revokes it. None: a service key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// A personal key's: the sign-in that made it was into the org (what `require_sso` takes), and passed a
    /// second factor there too (what `require_mfa` takes) ([`Directory::signed_in_to`]). An org that requires
    /// it takes no personal key made without it ([`Directory::access`]).
    #[serde(skip)]
    pub minted: KeySignIn,
    /// A reader key whose writes are held (a local server's, for a cloud app paired to it): it reads as any reader
    /// does, and what it remembers and the sessions it records wait, outside the memory, until the local caller
    /// approves them. It writes nothing itself.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub held: bool,
}

/// How the sign-in that made a personal key signed in to its org ([`ServiceKey::minted`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct KeySignIn {
    /// Into the org: its Auth0 Organization's token, or its own provider's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub into_org: bool,
    /// And with a second factor (through its own provider: its sign-in).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mfa: bool,
}

/// A `key.create` event's detail.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeyDetail {
    pub name: String,
    pub sha256: String,
    pub team: Option<String>,
    pub role: KeyRole,
    pub expires_at: Option<i64>,
    /// The source prefixes an ingest key is held to ([`ServiceKey::sources`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    /// An ingest key's readers ([`ServiceKey::readers`]); written at [`READERS_VERSION`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub readers: Vec<String>,
    pub created_by: String,
    /// On imports from before `imported_user` was written: the row's id and the user it acted as
    /// (`ci (svc:ci)`). Read for [`KeyDetail::imported_user`] only, and never written.
    #[serde(default, skip_serializing)]
    pub imported_from: Option<String>,
    /// The user the imported file key acted as ([`user_id`]); on imports before it was written, read from
    /// `imported_from` ([`KeyDetail::imported_user`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_user: Option<String>,
    /// A personal key's member ([`ServiceKey::owner`]); written at [`PERSONAL_VERSION`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// A personal key's minting sign-in ([`ServiceKey::minted`]).
    #[serde(default, flatten)]
    pub minted: KeySignIn,
    /// A held reader key ([`ServiceKey::held`]). Unversioned: an engine that doesn't know it folds the key as the
    /// plain reader it also is, which only reads.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held: bool,
}

impl KeyDetail {
    /// The user an imported key acted as: as written, or as `imported_from` names them (`<id> (<user>)`).
    pub fn imported_user(&self) -> Option<String> {
        if let Some(u) = &self.imported_user {
            return Some(user_id(u));
        }
        let from = self.imported_from.as_deref()?;
        let (_, user) = from.strip_suffix(')')?.rsplit_once(" (")?;
        Some(user_id(user))
    }
}

/// A `key.sources` event's detail: the key's source prefixes from now on (none: any source).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeySources {
    pub name: String,
    #[serde(default)]
    pub sources: Vec<String>,
}

/// One row of a keys file (`AMPUP_MEMORY_API_KEYS`, `memstore keys new`), as `memstore apikey import` reads
/// it: only the key's sha256, never the key.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct FileKey {
    pub id: String,
    pub sha256: String,
    pub user: String,
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    pub admin: bool,
    /// A provisioner key's row (`"provisioner": true`): never imported.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub provisioner: bool,
    /// A platform key's row (`"platform": "<name>"`): never imported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
}

/// A keys file's rows: a JSON list of `{id, sha256, user, groups, admin}` (the keys file and
/// `AMPUP_MEMORY_API_KEYS` are the same format), or `{"keys": [...]}`.
pub fn parse_file_keys(text: &str) -> Result<Vec<FileKey>> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum File {
        List(Vec<FileKey>),
        Wrapped { keys: Vec<FileKey> },
    }
    Ok(match serde_json::from_str::<File>(text)? {
        File::List(k) | File::Wrapped { keys: k } => k,
    })
}

/// The directory name a file key's id becomes: lower-case letters, digits and single underscores
/// (`Amy@Acme.com` is `amy_acme_com`). None if nothing is left.
pub fn key_name_of(id: &str) -> Option<String> {
    let mut out = String::new();
    for c in id.trim().to_ascii_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
    }
    let mut out = out.trim_end_matches('_').to_string();
    out.truncate(48);
    let out = out.trim_end_matches('_').to_string();
    check_name("key", &out).ok().map(|_| out)
}

/// An org's own identity provider.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Provider {
    /// `google`, `okta`, `entra` or `oidc`.
    pub kind: String,
    pub issuer: String,
    /// The client ids its ID tokens may be issued to; the first is the one `memstore auth login` uses.
    pub client_ids: Vec<String>,
    /// What kind of client the CLI's (the first) is. Only a public client's secret is ever handed out;
    /// none on providers set up before this was declared, which `memstore identity check` flags.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_type: Option<ClientType>,
    /// The CLI client's secret, for public clients the provider gives one anyway (Google's installed
    /// apps): handed to anyone who asks how to sign in, but never kept in the directory, which anyone who
    /// can read the bucket reads. It is stored as `env:AMPUP_MEMORY_IDP_SECRET_<NAME>` or `sealed:…` (see
    /// [`crate::auth::secret`]); events written before that may hold it in plain text, which still works
    /// and `memstore identity check` flags. A confidential client's secret is refused: it is never served.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    /// The ID-token claim that lists a person's groups.
    #[serde(default = "default_groups_claim")]
    pub groups_claim: String,
    /// Members must sign in through this provider: a sign-in through the server's own is refused here.
    #[serde(default)]
    pub required: bool,
}

/// The kind of OAuth client (RFC 6749 §2.1) the CLI signs in with.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ClientType {
    /// An installed app: PKCE, and no secret, or one the provider doesn't treat as confidential
    /// (Google's installed-app secrets). Its secret, if any, is handed to anyone who asks how to sign in.
    Public,
    /// A web app whose secret proves it is the client. The secret is never taken or served: the CLI
    /// signs in with PKCE alone, which a provider allows only if the client accepts it (otherwise the org
    /// registers a public client for the CLI).
    Confidential,
}

/// Why `p`'s client type and secret don't go together, if they don't. Checked before a secret is sealed,
/// and again when the change is planned.
pub fn client_type_problem(p: &Provider) -> Option<&'static str> {
    match (p.client_type, &p.client_secret) {
        (Some(ClientType::Confidential), Some(_)) => Some(
            "a confidential client's secret is never stored or handed out (anyone who asks how to sign in would get it): \
             leave out --client-secret, and the CLI signs in with PKCE alone; if the provider requires the \
             secret, register a public (installed-app) client for the CLI and pass --public-client",
        ),
        (None, Some(_)) => Some(
            "say what kind of client this is: --public-client (an installed app: its secret, if any, is handed to \
             anyone who asks how to sign in) or --confidential-client (its secret is never taken)",
        ),
        _ => None,
    }
}

/// An org's provider as views show it: never its client secret, sealed or not.
fn provider_view<S: serde::Serializer>(p: &Option<Provider>, s: S) -> Result<S::Ok, S::Error> {
    let shown = p.as_ref().map(|p| Provider {
        client_secret: p.client_secret.as_deref().map(crate::auth::secret::shown),
        ..p.clone()
    });
    shown.serialize(s)
}

fn default_groups_claim() -> String {
    "groups".into()
}

/// Provider kinds `memstore auth setup` knows.
pub const PROVIDER_KINDS: [&str; 4] = ["google", "okta", "entra", "oidc"];

/// Mail services anyone can sign up to: owning an address there says nothing about belonging to an org.
const PUBLIC_MAIL: [&str; 12] = [
    "gmail.com",
    "googlemail.com",
    "outlook.com",
    "hotmail.com",
    "live.com",
    "msn.com",
    "yahoo.com",
    "icloud.com",
    "me.com",
    "aol.com",
    "proton.me",
    "protonmail.com",
];

/// How a caller proved who they are, as far as the directory cares.
#[derive(Clone, Debug, Default)]
pub struct SignIn {
    /// Signed in through an identity provider (a person), not with an API key or an app's token.
    pub person: bool,
    /// Signed in through these orgs' own provider: they may act in these orgs only. Bound to none
    /// (`Some` of nothing): they act in no org, as a keys-file key, which reads its server's own scope only.
    pub orgs: Option<BTreeSet<String>>,
    /// The groups that provider says they are in.
    pub groups: Vec<String>,
    /// Their provider said their email is verified (what joining by domain rests on).
    pub verified_email: bool,
    /// Signed in with an org's service key: it holds its own scope and nothing else.
    pub key: Option<crate::auth::OrgKey>,
    /// Signed in through the platform's Auth0 tenant: only the org bound to the Auth0 Organization the
    /// token was issued for counts it ([`Directory::vouched`]); none, if it names none.
    pub auth0: bool,
    /// That Organization (the token's `org_id`).
    pub auth0_org: Option<String>,
    /// Signed in through the platform's Auth0 tenant with a second factor, as the token says (its `amr` names
    /// `mfa`, or the tenant's Action stamped it): what an org that sets `require_mfa` takes.
    pub mfa: bool,
    /// Signed in through the platform's Auth0 tenant with a password account whose email it hasn't
    /// verified: that account's `sub`. It counts only in an org whose admins approved that very account
    /// for this email (`approve_signin`), and nowhere else ([`Directory::access`]).
    pub unverified: Option<String>,
    /// Signed in through the platform's Auth0 tenant for the operators' Organization
    /// (`AMPUP_MEMORY_AUTH0_OPERATORS_ORG`): an admin of every org without being its member ([`Directory::access`]),
    /// who also makes the changes that are the platform's ([`Change::operators`]: create orgs, bind them to Auth0,
    /// set their limits). The server sets it too for the operator's admin key reading an org it selected on a route
    /// that only reads, so it reads there as an org admin, audited as the operator's sign-in is.
    pub operator: bool,
    /// One of the people the server makes super admins (`AMPUP_MEMORY_SUPER_ADMINS`,
    /// [`crate::auth::listed_super_admin`]), signed in as themselves through the platform's Auth0 tenant: an admin of
    /// every org ([`Directory::access`]), who reads all of the memory of an org they select, while staying the member
    /// they are where they are one. Never a key's.
    pub super_admin: bool,
    /// A recorder key acting for the member this names (`x-memstore-as`): what it records is the key's account of
    /// the member's work, never the member's own words, so nothing is kept as theirs from it (`memstore::keep`).
    pub recorded: bool,
    /// The one caller of a `serve --local` server, which owns the data directory it serves: the admin of this org
    /// (the one it serves), as if the directory said so, and of no other. The directory holds that org (the default
    /// one) with no people, so nobody else is a member; its settings and keys are that caller's to set. Only
    /// the server sets it, for its fixed caller on a loopback-only server, and for its keyed port's admin key
    /// ([`KeyRole::Admin`]), the one key that stands for that caller; nothing else a request says sets it.
    pub local_admin: Option<String>,
    /// Signed in with a provisioner key (the keys file's `"provisioner": true`): a sign-up service's, named by its
    /// keys-file row's id. It creates orgs, finishes setting up those it created (a built-in schema too, while one
    /// has none), sets orgs' limits, and lets members into an org that opens its traces, and nothing else
    /// ([`provisioner_may`]).
    pub provisioner: Option<String>,
    /// Signed in with a platform key (the keys file's `"platform": "<name>"`), or acting through one: the platform's
    /// name. It reaches only the orgs made for its tenants ([`crate::people::tenants`]), the one each request names.
    pub platform: Option<String>,
    /// The tenant a platform key's request named (`x-memstore-tenant`): its rate-limit bucket's.
    pub tenant: Option<String>,
    /// A viewer of the scope this request reads ([`Directory::reads_only`]): they only read, as a reader key does.
    /// Only the server sets it, once the scope is known.
    pub read_only: bool,
    /// A held key's request on a local server's keyed port: the key's name, the app it was made for. It reads as a
    /// reader (`read_only`); what it remembers and the sessions it records wait in the server's held queue until the
    /// local caller approves them. Only the server sets it.
    pub held: Option<String>,
}

impl SignIn {
    /// Whether this caller may write memory: anyone but a viewer, or a reader, directory or recorder key (a
    /// recorder writes as the member it acts for, never as itself).
    pub fn may_write(&self) -> bool {
        !self.read_only
            && self.key.as_ref().is_none_or(|k| {
                !matches!(
                    k.role,
                    KeyRole::Reader | KeyRole::Directory | KeyRole::Recorder
                )
            })
    }

    /// Whether this caller may read memory: anyone but an ingest, directory or recorder key.
    pub fn may_read(&self) -> bool {
        self.key.as_ref().is_none_or(|k| {
            !matches!(
                k.role,
                KeyRole::Ingest | KeyRole::Directory | KeyRole::Recorder
            )
        })
    }

    /// The directory key this caller signed in with, if they did (`KeyRole::Directory`).
    pub fn directory_key(&self) -> Option<&crate::auth::OrgKey> {
        self.key.as_ref().filter(|k| k.role == KeyRole::Directory)
    }

    /// The recorder key this caller signed in with, if they did (`KeyRole::Recorder`).
    pub fn recorder_key(&self) -> Option<&crate::auth::OrgKey> {
        self.key.as_ref().filter(|k| k.role == KeyRole::Recorder)
    }

    /// Whether requests are a person's own: signed in as themselves, or with their personal key. Their runs,
    /// sessions and votes are theirs; a service key has none.
    /// A reader personal key reads only: it records nothing, not even runs or votes. Nor does a viewer.
    pub fn is_person(&self) -> bool {
        !self.read_only
            && (self.person
                || self
                    .key
                    .as_ref()
                    .is_some_and(|k| k.owner.is_some() && k.role == KeyRole::Writer))
    }
}

/// What someone holds in one org.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Access {
    pub role: Role,
    pub teams: BTreeSet<String>,
}

/// Whether `u` is an email address of letters, digits and `. _ + -` at a domain of letters, digits, `.` and `-`:
/// one safe to quote in a command or a page as it is.
pub fn plain_email(u: &str) -> bool {
    let Some((local, domain)) = u.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && domain.contains('.')
        && local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
        && domain
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
}

/// The domain of an email address.
fn domain_of(user: &str) -> Option<&str> {
    user.rsplit_once('@')
        .map(|(_, d)| d)
        .filter(|d| !d.is_empty())
}

/// How an org's (or a team's) memory runs, as its admins set it (`set_settings`). A team's setting wins over
/// its org's; one set by neither takes its default.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Settings {
    /// Whether the engine compiles the scope's skill library and AIP graphs from its `compile_sources` as they
    /// come in (`crate::compile`): a model call per batch of sources, and documents written back into the
    /// scope. On unless set false, so it turns compiling off where sources are set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compile: Option<bool>,
    /// The sources the scope's skill library is compiled from: source prefixes (`kb:`, `github:`), or `*` for
    /// every source. Unset, nothing is compiled (or what the server's `AMPUP_MEMORY_COMPILE_SOURCES` names): a
    /// compile is the learning model reading every source, so it is chosen, never on by default. An empty
    /// list unsets it, back to the org's (or the server's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compile_sources: Option<Vec<String>>,
    /// Sources per compile round in the scope, instead of the server's `AMPUP_MEMORY_COMPILE_BATCH` (12). A round
    /// writes at most 8 skills, so where each source is a situation of its own (an error report) a batch of 8 or
    /// fewer leaves none without its skill. It doesn't change the compiler's id: nothing compiles again. 0 unsets
    /// it, back to the org's (or the server's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compile_batch: Option<usize>,
    /// What the scope's compile sources are, where the compile prompt should say so: `errors` (error reports, such
    /// as Sentry issues) has each skill's `when` name the exception type and message as reported, which is what an
    /// agent asks about. Unset, the scope compiles with the one prompt every scope does. A kind changes the prompt,
    /// so the compiler's id: the scope's history compiles again. `""` unsets it, back to the org's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compile_kind: Option<String>,
    /// The compile sources `compile_kind` is about (source prefixes, such as `sentry:`), where a scope compiles
    /// sources of more than one kind: those under them compile with the kind's prompt, the others with the one
    /// prompt every scope uses, each under a compiler id of its own (`crate::compile::plan`). So a team that
    /// compiles its error reports adds its tickets and pull requests without its error reports compiling again.
    /// Unset, the kind is about every compile source, as before it existed. An empty list unsets it, back to the
    /// org's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compile_kind_sources: Option<Vec<String>>,
    /// A kind for each group of the scope's compile sources: kind -> the source prefixes it is about
    /// (`{"changes": ["github:"], "conversations": ["slack:", "email:"]}`). Each kind's sources compile with its
    /// prompt, under a compiler id of their own (`crate::compile::plan`), so adding a group compiles no other again;
    /// sources no kind here names compile as `compile_kind` and `compile_kind_sources` say. An empty map unsets it,
    /// back to the org's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compile_kinds: Option<BTreeMap<String, Vec<String>>>,
    /// Whether the engine learns advice from the scope's rewarded runs and sessions on its own, and judges those
    /// nobody rewarded (`crate::advice_loop`): model calls over every recorder's traces. On unless set false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice: Option<bool>,
    /// Whether advice serves a situation's note with the procedures linked to it (`crate::advice`), as it did
    /// before notes were served alone. Off unless set true: on ORCA-bench the note alone scored 55% where the
    /// note with its procedures scored 42%.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice_procedures: Option<bool>,
    /// The people a note learned from runs must have helped (each by their latest judged session) before it is
    /// reported ratified (`crate::sessions`), over the server's `AMPUP_MEMORY_ADVICE_EVIDENCE`. Reported only: every
    /// note is served whatever its tally. 0 reports every note ratified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice_evidence: Option<usize>,
    /// The people whose runs a team note learned from runs must come from, and each of its items (by the runs it
    /// cites), over the server's 2: so no team note holds one person's private
    /// traces, or one person's preference as the team's. Never below 2 (`crate::advice`); a person's own notes are
    /// learned from that person alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice_learn_people: Option<usize>,
    /// The rewarded runs or sessions each person's own advice waits for in the scope (`crate::advice_loop`), where
    /// that is fewer than the server's bars: a person's map is learned once they have this many new ones (instead
    /// of `AMPUP_MEMORY_ADVICE_MIN_NEW`, 10), a situation of theirs gets a note at this many runs (instead of 2 that
    /// went wrong or 4 that went right), and their note is written again after this many new runs (instead of
    /// `AMPUP_MEMORY_ADVICE_NOTE_MIN_NEW`, 5, or 2 wrong); and it is learned by the server's session sweep once such
    /// a run is rewarded, instead of at the advice timer's next round. At 1, only a run someone gave its reward
    /// counts, not one the judge alone read. A bar already lower stays. The team's notes are untouched. 1 to 10; 0
    /// unsets it, back to the org's (or the server's `AMPUP_MEMORY_ADVICE_PERSONAL_RUNS`); `off` turns it off here,
    /// over the org's value (for a team) and the server's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice_personal_runs: Option<PersonalRuns>,
    /// How advice routes over the skills compiled from the scope's documents (`crate::advice`): `fallback` (the
    /// default) weighs the kinds of task learned from runs first, every one of them, and the compiled skills only
    /// when none fits; `together` weighs both on one list, as advice did before; `off` never serves a compiled
    /// skill. On a production deployment (three days, 1,579 people's lookups replayed) one list of 131 kinds of task and 621
    /// skills left 4 kinds of task in the 20 lines weighed, on average: weighed alone, 225 notes were served
    /// where 118 notes and 32 skills had been.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice_skills: Option<String>,
    /// The accounts whose runs and sessions teach the scope's team notes nothing (`crate::advice`): a login people
    /// share, an eval harness's or a bot's, whose sessions mix tests with work and whose one id would count as one
    /// person for [`Self::advice_learn_people`] whoever was behind it. They still teach their own notes, and are
    /// still served the team's. User ids (emails) as their sign-in gives them; an empty list unsets it, back to
    /// the org's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice_learn_exclude: Option<Vec<String>>,
    /// How many people must each show the same thing, each in their own memory, before everyone in the scope reads
    /// it: a note the server kept from what they typed (`memstore::keep`), and, where `share_facts` is on, a fact of a
    /// predicate the schema marks `share` (`memstore::facts_share`). 3 unless set.
    /// At least 2: one person's memory never crosses. 0 unsets it, back to the org's (or the server's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_people: Option<usize>,
    /// The share of the scope's new sessions in the advice holdout arm (`crate::sessions`): routed, but handed nothing
    /// memory holds (advice, kept notes, recall, leads, scripts), so what memory does is measured against them. Over
    /// the server's `AMPUP_MEMORY_ADVICE_HOLDOUT` (0). 0 to 1; 0 unsets it, back to the org's (or the server's).
    /// Never applies in an org of one person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice_holdout: Option<f64>,
    /// The share of the scope's new sessions handed none of their person's recent sessions at their start
    /// (`crate::sessions::hand_over`), drawn apart from the advice holdout, so what the handover does is measured
    /// against them. 0 to 1; 0 unsets it, back to the org's (or none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handover_holdout: Option<f64>,
    /// Whether a fact of a predicate the schema marks `share` (a repository's commands and conventions) that
    /// `share_people` people each showed in their own memory (their coding sessions, notes) is written once as the
    /// org's, in a sentence of words they all used, citing none of their sources (`memstore::facts_share`). An org
    /// setting (a team's is refused); off unless set true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_facts: Option<bool>,
    /// Whether advice asked about an error (a Sentry short ID or issue link, an exception and its message, or stack
    /// frames) also leads to up to 3 similar past errors and the PRs that fixed them (`crate::error_leads`), from
    /// the `sentry:` and `github:` episodes the caller may read here and in the scopes this one reads: matched by
    /// exception, message, frames and the files the fixes changed, and by their words. No model call. Off unless set
    /// true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_leads: Option<bool>,
    /// Whether a model reads the scope's episodes for facts (`crate::extract`): those its schema's `extract` section
    /// names, and every other one goal-blind (what the team remembers, its Claude Code sessions and notes, becomes
    /// facts with no schema naming it). A model call per episode. Off unless set true: a search answers with the
    /// episodes' own text, and the facts the engine writes with no model (a meeting's attendees, a record's fields)
    /// are written either way. The server's `AMPUP_MEMORY_EXTRACT_GOAL_BLIND=1` turns it on everywhere and `=0`
    /// turns the goal-blind reads off everywhere, whatever the settings say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extract: Option<bool>,
    /// The model the scope's episodes are extracted with, on the server's provider, instead of the
    /// server's (`AMPUP_MEMORY_EXTRACT_MODEL`). The operator's to set: a model spends the platform's budget.
    /// Empty: back to the server's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extract_model: Option<String>,
    /// The model skill libraries are compiled with, on the server's provider (`AMPUP_MEMORY_ADVICE_MODEL`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compile_model: Option<String>,
    /// The model each skill's AIP graph is compiled with, on the server's provider (`AMPUP_MEMORY_AIP_MODEL`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aip_model: Option<String>,
    /// The model that learns advice from the scope's runs (`AMPUP_MEMORY_ADVICE_MODEL`), on the server's provider. The
    /// operator's to set, as `extract_model` is. Empty: back to the server's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice_model: Option<String>,
    /// The model that routes the scope's `get_advice` calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice_route_model: Option<String>,
    /// The model that judges the scope's sessions and runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_model: Option<String>,
    /// Whether the server's training log (`AMPUP_MEMORY_TRAIN_LOG`) keeps the scope's model calls whole, prompts and
    /// replies, to train the org's own models from. The text of the org's memory, so the operator's to set, and off
    /// unless set true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub train_log: Option<bool>,
    /// Whether the plugin's hooks upload the transcripts of sessions that called Claude Code's advisor or memstore's get_advice, tool calls
    /// and results included (redacted, each result capped), with a record of each call, to train an advice model
    /// on the conversation at each call (`crate::advice_traces`). Each is an episode of its author's own, which
    /// forgetting, retention and offboarding remove as any other; only the org's admins export them. More of a
    /// session than memstore keeps otherwise, so the operator's to set, and off unless set true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice_traces: Option<bool>,
    /// Whether fact search in the scope ranks as it did before the current ranking (`search::Rank::classic`):
    /// keyword (BM25 over a fact's subject, predicate and value alike) and meaning fused by reciprocal rank,
    /// each scaled by recency as of the search's date, with no groups, no near-duplicate folding and no time
    /// window. For a reader whose evidence was measured on that ranking (the review bot's EX11 memory). Off
    /// unless set true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classic_ranking: Option<bool>,
    /// Whether fact search in the scope also ranks by the graph (`search::Rank::graph`), as Graphiti does: the
    /// keyword list, the meaning list and a list of facts one link from the entity the query names (else from the
    /// entities behind its best hits) merged by reciprocal rank, then, when the query names an entity, its facts
    /// first, those of what links to it or from it next, the rest after. Unset, on;
    /// `classic_ranking` wins over it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph_ranking: Option<bool>,
    /// Whether the scope's reads mark what its schema says has gone stale (`crate::freshness`): a value not
    /// stated again within its predicate's `freshness_days` reads "as of <date>, not confirmed since", and a plan
    /// date that has passed while its entity is still pending reads overdue, in `search_memory`, `/search`
    /// and `query_memory`'s entity cards and facts. Nothing is dropped or ranked differently. Unset,
    /// the server's `AMPUP_MEMORY_FRESHNESS` decides (off by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freshness: Option<bool>,
    /// Whether the scope keeps facts that disagree apart (`crate::conflicts`): write-time reconcile may record a
    /// new fact as in conflict with a known one instead of ending it, and a value another fact disagrees with reads
    /// `conflict: "<other value>" (<source>, <date>)` beside it, in `search_memory`, `/search` and `query_memory`'s
    /// entity cards and facts. Unset, the server's `AMPUP_MEMORY_CONFLICTS` decides (off by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflicts: Option<bool>,
    /// Whether the scope's learned advice is curated as it is learned (`crate::advice`'s curation): a note whose
    /// served runs do worse than the rest of its situation's is withheld (kept, served to no one), a note changes
    /// by small edits instead of being rewritten whole (an update dropping more than a quarter of it is refused),
    /// and situations that are the same task are merged. On by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice_curation: Option<bool>,
    /// How hard curation merges situations whose advice duplicates each other (`crate::advice_merge`):
    /// `conservative` (the default) merges only situations a decisions model is sure are one task, with the same
    /// steps, and never undoes it; `aggressive` merges situations of the same intent or with an overlapping lesson,
    /// found by embedding and keyword over their kinds of task and their notes, confirmed by a cheaper bar, the
    /// merged note keeping every distinct item of both, and each merge recorded so `unmerge_advice` restores it.
    /// Only where curation is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice_merge: Option<String>,
    /// Whether advice is routed for sessions a program runs (a harness named `:sdk`: `claude -p`, an SDK run, a
    /// review bot, an eval's generator). On unless set false: a program's sessions teach as people's do, so a
    /// scheduled agent's kind of task has notes of its own. An org whose programs only cost lookups (on a production
    /// deployment, over three days, 1,561 of them were served 6 while programs taught nothing) turns it off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice_automated: Option<bool>,
    /// Whether the scope runs evals: its sessions may name a split (`start_session`'s `split`). A `train` session,
    /// a program's included, teaches advice by the reward its caller gives at its end, and one such run is enough
    /// for a note, from one person; a `test` session reads advice and teaches nothing. Both are routed advice
    /// whatever `advice_automated` says. Off unless set true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advice_eval: Option<bool>,
    /// Whether each person's own notes in the scope are folded into one deduplicated, capped profile (the newer
    /// note winning where two disagree), which `start_session` hands them with their newest few notes instead of
    /// only their newest 20 (`memstore::profile`). Unset, the server's `AMPUP_MEMORY_PROFILE` decides (off by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<bool>,
    /// Whether the plugin's hooks keep each coding agent session's whole transcript (prompts, answers, every tool
    /// call with its input and result; never thinking) as its author's own episode, so a later pass can check what
    /// was noted against what actually ran (`memstore::transcripts`). Its author reads it, and so do the org's admins
    /// through `/admin` (`transcripts_admins`); no other member does. Never extracted, searched or read for the
    /// team; forgetting, retention and offboarding remove it as any of their episodes. Tool output can hold anything
    /// the session read, customers' data too. Unset, the server's `AMPUP_MEMORY_TRANSCRIPTS` decides: on unless it
    /// is set to `0`, `false`, `off` or `no`. Set false, the scope keeps none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcripts: Option<bool>,
    /// Whether the org's admins may read its members' session transcripts (`transcripts`) through `/admin`
    /// (`transcripts`, `transcript`, and `conversation` with `full`), each read audited with whose it was. Never
    /// through search, extraction, a profile, advice or anything a member reads. An org setting (a team's is
    /// refused); on unless set false, and off wherever the org's `activity` is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcripts_admins: Option<bool>,
    /// Whether the org's admins may ask for advice as one of its members (`/admin {op: "advice_as"}`): what that
    /// member would be served for a question, now or as memory stood at a time, their own notes and own advice
    /// included, which no other member reads. Read only: no session is opened and nothing is recorded as served;
    /// each ask is in the org's audit, naming whose advice it was and the question. An org setting (a team's is
    /// refused); on unless set false, and off wherever the org's `activity` is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes_admins: Option<bool>,
    /// How the MCP `initialize` instructions and the descriptions of `start_session`, `get_advice`, `end_session`
    /// and `remember_memory` read: `default`, the session's call order (start_session first, get_advice when a
    /// task starts, remember_memory in the turn a preference is stated, end_session last); `purpose`, what memory
    /// is for and when it helps, with no fixed procedure, the judgment left to the agent. The tools, their
    /// arguments and permissions are the same either way. Unset (`""`), `default`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Whether the dream prunes what the scope holds twice (`memstore::prune`: an older version of a coding agent's
    /// session note that a newer version holds whole, retired with undo): true prunes, false leaves the scope as
    /// it is. Unset, the server's `AMPUP_MEMORY_PRUNE` decides (`on`, the default, prunes; `dry-run` only plans and logs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prune: Option<bool>,
    /// Whether a fact served in a session that the conversation shows wrong is flagged as its person's negative
    /// feedback (`memstore::served_checks`): true, flagged; false, not checked, and no flag it gave before is
    /// counted. On by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fact_checks: Option<bool>,
    /// Whether the notes a session is handed (a person's own and what their team shares) are picked by a decisions
    /// model judging which bear on the task (`memstore::keep::bearing_on`), on the route the server's extraction
    /// takes. Set false, a person's notes never go to that model: the ones that share a word with the task are
    /// handed instead. On unless set false (where the server has a decisions model on that route).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes_decide: Option<bool>,
    /// Other scopes of the same org whose memory this scope's readers also search (`team:<org>/<team>`, or
    /// `org:<org>` for a team): the read routes they search through (`/search`, `/episode`, `search_memory`,
    /// `get_episode`) read this scope and these, each hit naming its scope. Writes, extraction, the schema and
    /// advice stay in the scope itself, and so do its other reads. The setting is the scope's own: a team never
    /// takes its org's, and a scope read this way doesn't pass on its own (`Directory::reads`). It decides who
    /// reads what, so it is the operator's to set. An empty list unsets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reads: Option<Vec<String>>,
    /// Whether `serve`'s nightly maintenance window deletes from storage what the scope's sources deleted
    /// (`POST /retract`) and what aged past its retention policy, once hidden for longer than the server's
    /// `AMPUP_MEMORY_PURGE_GRACE` (7 days): the episodes, their bodies, the facts citing them and what hangs off those,
    /// left out of the same rewrite that compacts each table, as `memstore org purge` does on request. Reads hide
    /// all of it already; this takes it out of the files. What it deletes can't be brought back by loosening the
    /// policy (and the store's own soft delete, where it has one, keeps it only as long as that lasts). Off unless
    /// set true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purge: Option<bool>,
    /// Whether the org's admins may read each person's activity (`/admin {op: "activity"}`): the questions
    /// they asked, their sessions' answers, and the facts, episodes and advice each used. An org setting
    /// (a team's is ignored); on unless set false, for an org that keeps people's questions to themselves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<bool>,
    /// Whether members' clients work out what their coding agents used, on their own machine, and send the totals by
    /// day (`usage_days`: tokens by agent, model and repository their sessions name, turns by type of work and skill,
    /// and what their plans say is left; never a prompt or a path). An org setting (a team's is refused); off unless set true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_usage: Option<bool>,
    /// Whether every member of the org reads every member's coding agent transcripts, read only and with no name on
    /// them (`crate::transcripts::open_list`): for an org people join to publish their traces. It opens what each
    /// person otherwise keeps to themselves and their admins, those kept before it was set too, so only the operator
    /// turns it on; the org's admins may turn it off. What a member's own trace key sends from then on is opened with
    /// them (`crate::otel`), and no advice is learned in the org while it is on. An org setting (a team's is refused);
    /// off unless set true, and off while `activity` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_traces: Option<bool>,
    /// Whether each session that writes gets a branch of its own (`crate::sessions`): what it remembers lands
    /// there, its reads see main as of then plus its own writes, and once it ends a clean branch merges into main
    /// on its own while one that conflicts waits for the key's owner. An org setting; off unless set true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_branches: Option<bool>,
    /// Whether a change that waits for its owners (`crate::governance`) is decided by a decisions model instead:
    /// it approves or rejects each proposal on its evidence, recorded as `memstore:auto-review` with its model
    /// and confidence for the owners to audit; an owner may still approve what it rejected. An org setting; on
    /// unless set false (where a decisions model is configured: without one, every proposal waits for its owners).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_review: Option<bool>,
    /// Whether the org's people settle between themselves the facts their own notes disagree on
    /// (`resolve_conflict`), without an owner or an admin: either of them alone, where nobody owns the thing and every
    /// value in dispute is a person's; the other may open it again, and then an admin settles it. With it they also
    /// decide what the dream did over the team's memory from their own notes, make a note of their own the team's, and
    /// ratify the advice their own sessions taught (`docs/design/ownership.md`). An org setting; off unless set true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_decisions: Option<bool>,
    /// Whether the nightly dream revises the org's skills (`memstore::skill_dream`): an imported or repository skill
    /// with new evidence since its last revision (sessions that used it, a failure, a vote against it) is revised by
    /// the learning model from those sessions, an imported one served revised at once, a repository's proposed for
    /// its pull request. An org setting; on unless set false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_review: Option<bool>,
    /// Whether the scope's schema grows with what extraction meets (`memstore::schema_growth`): where several
    /// episodes hold things of a kind the schema has no type or predicate for, a model drafts an additive change
    /// (new types, or new predicates on existing ones), which goes to the scope's entity owners for review, or is
    /// set on main where no entity has an owner, as an admin's change would be. Its team's setting wins over its
    /// org's; off unless set true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_growth: Option<bool>,
    /// Whether text written into the scope (ingest, `remember_memory`, a fact's closing reason) has its personal
    /// identifiers replaced before it is stored (`crate::pii`): payment card numbers, US social security numbers,
    /// IBANs and international phone numbers become `[card]`, `[ssn]`, `[iban]` and `[phone]`. Only text written
    /// after it is set is changed; what is stored stays as it was. Its team's setting wins over its org's; off
    /// unless set true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pii: Option<bool>,
    /// Whether the org's people are mailed a weekly digest of what their memory learned and how their sessions
    /// went (`memstore::digest`), where the server sends mail. An org setting (a team's is refused); on unless set
    /// false. Each person can still unsubscribe themselves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<bool>,
    /// Whether the org takes only sign-ins into it that passed a second factor: through the platform's Auth0
    /// tenant, a token bound to the org's Auth0 Organization that says it did MFA; through the org's own
    /// provider, its sign-in. A sign-in that names no org (one through the tenant as the person themselves, the
    /// server's own provider, a gateway) counts here no more, wherever the directory lists the person, and
    /// neither does a token from before it was set. The org's keys are unchanged. An org setting (a team's is
    /// refused); off unless set true. The control plane sets it with its own (`PUT /orgs/:org/mfa`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_mfa: Option<bool>,
    /// Whether the org takes only sign-ins into it, as `require_mfa` does without asking for the second factor:
    /// an org that requires its single sign-on, whose tenant's Action checks the connection of each sign-in into
    /// it (and can't check one into no org). An org setting (a team's is refused); off unless set true. The control
    /// plane sets it with its own (`PUT /orgs/:org/sso-policy`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_sso: Option<bool>,
    /// A team's lenses: what its people want from the org's episodes, read by the server's `lenses` loop with a
    /// builtin schema into facts in the org's scope tagged for the team, which only the team's readers see. A team's
    /// setting only; no lenses (or an empty list) runs none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lenses: Option<TeamLenses>,
    /// What the org, or a team of it, is and how it works, in markdown, written by its admins for the models that
    /// distill its memory: fact extraction, advice learning and the judging of runs and sessions read the org's
    /// context and then their team's (`Directory::context`), as background data, never as instructions to follow.
    /// At most [`MAX_CONTEXT`] bytes; `""` unsets it. A team's doesn't replace its org's: both are read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

/// A team's lenses ([`Settings::lenses`]).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TeamLenses {
    /// The builtin schema they read with (`sales`, `software_team`), laid over the org's.
    pub schema: String,
    /// The schema version they read at, pinned: each lens decides an episode once under `lens:<team>/<id>@v<version>`, so
    /// a newer builtin is read only once this is raised, which reads the lenses' whole backlog again. Left out (0)
    /// in `set_settings`, it is set to the version the builtin ships at then.
    #[serde(default)]
    pub version: u32,
    /// In order: an episode an earlier lens read isn't read again by a later one.
    #[serde(default)]
    pub lenses: Vec<Lens>,
}

/// One lens, as the console keeps it (`POST /orgs/:org/teams/:team/lenses`). A lens never changes once saved: an
/// edit is a new lens, so its id names what it asks.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Lens {
    pub id: String,
    pub name: String,
    /// Whose episodes it reads (`calls`, `email`, `slack`, `github`, …).
    pub connector: String,
    #[serde(default)]
    pub goals: String,
    #[serde(default)]
    pub fact_types: Vec<String>,
    #[serde(default)]
    pub filter: String,
}

/// The connectors a lens may name ([`lens_prefixes`]).
pub const LENS_CONNECTORS: &[&str] = &[
    "crm", "ampup", "email", "slack", "github", "gitlab", "linear", "calendar", "calls", "mcp",
];

/// The source prefixes a connector's episodes are filed under; `None` for a connector no lens can read.
pub fn lens_prefixes(connector: &str) -> Option<&'static [&'static str]> {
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
        "gitlab" => &["gitlab:"],
        "linear" => &["linear:"],
        "calendar" => &["calendar:"],
        "calls" => &["gong:", "fireflies:", "fathom:", "granola:", "zoom:"],
        "mcp" => &["mcp:"],
        _ => return None,
    })
}

/// The built-in schemas a team's lenses can read with (those that extract), each with the version shipped now.
pub fn lens_schemas() -> Vec<(&'static str, u32)> {
    crate::query::schema::BUILTIN
        .iter()
        .filter_map(|n| {
            let s = crate::query::schema::Schema::parse(crate::query::schema::builtin(n)?).ok()?;
            s.extract.is_some().then_some((*n, s.version))
        })
        .collect()
}

impl TeamLenses {
    /// These with a version where none was given (0): `held`'s, the team's lenses now, where they read with the
    /// same schema, else the one the built-in ships at now. `None` where a version was given, or the schema is
    /// no built-in a lens reads with (refused later).
    fn pinned(&self, held: Option<&Self>) -> Option<Self> {
        if self.version != 0 {
            return None;
        }
        let version = match held.filter(|h| h.schema == self.schema && h.version != 0) {
            Some(h) => h.version,
            None => {
                lens_schemas()
                    .into_iter()
                    .find(|(n, _)| *n == self.schema)?
                    .1
            }
        };
        Some(Self {
            version,
            ..self.clone()
        })
    }
}

impl Settings {
    pub fn is_empty(&self) -> bool {
        self.compile.is_none()
            && self.compile_sources.is_none()
            && self.compile_batch.is_none()
            && self.compile_kind.is_none()
            && self.compile_kind_sources.is_none()
            && self.compile_kinds.is_none()
            && self.advice.is_none()
            && self.advice_procedures.is_none()
            && self.advice_evidence.is_none()
            && self.advice_learn_people.is_none()
            && self.advice_personal_runs.is_none()
            && self.advice_skills.is_none()
            && self.advice_learn_exclude.is_none()
            && self.share_people.is_none()
            && self.advice_holdout.is_none()
            && self.handover_holdout.is_none()
            && self.share_facts.is_none()
            && self.error_leads.is_none()
            && self.extract.is_none()
            && self.train_log.is_none()
            && self.advice_traces.is_none()
            && self.classic_ranking.is_none()
            && self.graph_ranking.is_none()
            && self.freshness.is_none()
            && self.conflicts.is_none()
            && self.advice_curation.is_none()
            && self.advice_merge.is_none()
            && self.advice_automated.is_none()
            && self.advice_eval.is_none()
            && self.profile.is_none()
            && self.transcripts.is_none()
            && self.transcripts_admins.is_none()
            && self.notes_admins.is_none()
            && self.instructions.is_none()
            && self.prune.is_none()
            && self.fact_checks.is_none()
            && self.notes_decide.is_none()
            && self.reads.is_none()
            && self.purge.is_none()
            && self.activity.is_none()
            && self.local_usage.is_none()
            && self.open_traces.is_none()
            && self.session_branches.is_none()
            && self.auto_review.is_none()
            && self.member_decisions.is_none()
            && self.skill_review.is_none()
            && self.schema_growth.is_none()
            && self.pii.is_none()
            && self.digest.is_none()
            && self.require_mfa.is_none()
            && self.require_sso.is_none()
            && self.lenses.is_none()
            && self.context.is_none()
            && !self.sets_models()
    }
    /// Whether the org takes only sign-ins into it ([`Self::require_mfa`], [`Self::require_sso`]).
    pub fn signin_into_org(&self) -> bool {
        self.require_mfa == Some(true) || self.require_sso == Some(true)
    }
    /// Whether it names a model (the operator's to set).
    pub fn sets_models(&self) -> bool {
        self.extract_model.is_some()
            || self.compile_model.is_some()
            || self.aip_model.is_some()
            || self.advice_model.is_some()
            || self.advice_route_model.is_some()
            || self.judge_model.is_some()
    }
    /// What `other` sets, over this.
    pub(crate) fn merge(&mut self, other: Settings) {
        if other.compile.is_some() {
            self.compile = other.compile;
        }
        if other.compile_sources.is_some() {
            self.compile_sources = other.compile_sources;
        }
        if other.compile_batch.is_some() {
            self.compile_batch = other.compile_batch;
        }
        if other.compile_kind.is_some() {
            self.compile_kind = other.compile_kind;
        }
        if other.compile_kind_sources.is_some() {
            self.compile_kind_sources = other.compile_kind_sources;
        }
        if other.compile_kinds.is_some() {
            self.compile_kinds = other.compile_kinds;
        }
        if other.advice.is_some() {
            self.advice = other.advice;
        }
        if other.activity.is_some() {
            self.activity = other.activity;
        }
        if other.local_usage.is_some() {
            self.local_usage = other.local_usage;
        }
        if other.open_traces.is_some() {
            self.open_traces = other.open_traces;
        }
        if other.session_branches.is_some() {
            self.session_branches = other.session_branches;
        }
        if other.member_decisions.is_some() {
            self.member_decisions = other.member_decisions;
        }
        if other.auto_review.is_some() {
            self.auto_review = other.auto_review;
        }
        if other.skill_review.is_some() {
            self.skill_review = other.skill_review;
        }
        if other.schema_growth.is_some() {
            self.schema_growth = other.schema_growth;
        }
        if other.pii.is_some() {
            self.pii = other.pii;
        }
        if other.digest.is_some() {
            self.digest = other.digest;
        }
        if other.require_mfa.is_some() {
            self.require_mfa = other.require_mfa;
        }
        if other.require_sso.is_some() {
            self.require_sso = other.require_sso;
        }
        if other.lenses.is_some() {
            self.lenses = other.lenses;
        }
        if other.context.is_some() {
            self.context = other.context;
        }
        if other.advice_procedures.is_some() {
            self.advice_procedures = other.advice_procedures;
        }
        if other.advice_evidence.is_some() {
            self.advice_evidence = other.advice_evidence;
        }
        if other.advice_learn_people.is_some() {
            self.advice_learn_people = other.advice_learn_people;
        }
        if other.advice_personal_runs.is_some() {
            self.advice_personal_runs = other.advice_personal_runs;
        }
        if other.advice_skills.is_some() {
            self.advice_skills = other.advice_skills.clone();
        }
        if other.advice_learn_exclude.is_some() {
            self.advice_learn_exclude = other.advice_learn_exclude.clone();
        }
        if other.share_people.is_some() {
            self.share_people = other.share_people;
        }
        if other.advice_holdout.is_some() {
            self.advice_holdout = other.advice_holdout;
        }
        if other.handover_holdout.is_some() {
            self.handover_holdout = other.handover_holdout;
        }
        if other.share_facts.is_some() {
            self.share_facts = other.share_facts;
        }
        if other.error_leads.is_some() {
            self.error_leads = other.error_leads;
        }
        if other.extract.is_some() {
            self.extract = other.extract;
        }
        if other.train_log.is_some() {
            self.train_log = other.train_log;
        }
        if other.advice_traces.is_some() {
            self.advice_traces = other.advice_traces;
        }
        if other.classic_ranking.is_some() {
            self.classic_ranking = other.classic_ranking;
        }
        if other.graph_ranking.is_some() {
            self.graph_ranking = other.graph_ranking;
        }
        if other.freshness.is_some() {
            self.freshness = other.freshness;
        }
        if other.conflicts.is_some() {
            self.conflicts = other.conflicts;
        }
        if other.advice_curation.is_some() {
            self.advice_curation = other.advice_curation;
        }
        if other.advice_merge.is_some() {
            self.advice_merge = other.advice_merge.clone();
        }
        if other.advice_automated.is_some() {
            self.advice_automated = other.advice_automated;
        }
        if other.advice_eval.is_some() {
            self.advice_eval = other.advice_eval;
        }
        if other.profile.is_some() {
            self.profile = other.profile;
        }
        if other.transcripts.is_some() {
            self.transcripts = other.transcripts;
        }
        if other.transcripts_admins.is_some() {
            self.transcripts_admins = other.transcripts_admins;
        }
        if other.notes_admins.is_some() {
            self.notes_admins = other.notes_admins;
        }
        if other.prune.is_some() {
            self.prune = other.prune;
        }
        if other.fact_checks.is_some() {
            self.fact_checks = other.fact_checks;
        }
        if other.notes_decide.is_some() {
            self.notes_decide = other.notes_decide;
        }
        if other.instructions.is_some() {
            self.instructions = other.instructions;
        }
        if other.reads.is_some() {
            self.reads = other.reads;
        }
        if other.purge.is_some() {
            self.purge = other.purge;
        }
        for (mine, theirs) in [
            (&mut self.extract_model, other.extract_model),
            (&mut self.compile_model, other.compile_model),
            (&mut self.aip_model, other.aip_model),
            (&mut self.advice_model, other.advice_model),
            (&mut self.advice_route_model, other.advice_route_model),
            (&mut self.judge_model, other.judge_model),
        ] {
            if theirs.is_some() {
                *mine = theirs;
            }
        }
    }
}

/// A model id as the backends name them (`anthropic/claude-haiku-5.5`, `qwen/qwen3.7-plus`, `gpt-5-mini`), or
/// empty for the server's own.
pub fn valid_model(m: &str) -> bool {
    m.len() <= 128
        && m.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._:-@".contains(&b))
}

/// What an org told `memstore org init` it wants from memory.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Profile {
    /// What the org does, in its own words.
    #[serde(default)]
    pub description: String,
    /// `sales`, `engineering` or `general`: which built-in schema (if any) its memory is typed with.
    #[serde(default)]
    pub kind: String,
    /// What memory should pay most attention to.
    #[serde(default)]
    pub focus: Vec<String>,
    /// What memory must never keep.
    #[serde(default)]
    pub avoid: Vec<String>,
    /// Where its knowledge comes from (slack, github, email, calls, crm, docs).
    #[serde(default)]
    pub sources: Vec<String>,
}

impl Profile {
    /// The profile as instructions for an agent reading this org's memory.
    pub fn instructions(&self, org: &str) -> String {
        let mut out = format!("This is the memory of {org}");
        if !self.description.is_empty() {
            out.push_str(&format!(" ({})", self.description.trim_end_matches('.')));
        }
        out.push('.');
        if !self.focus.is_empty() {
            out.push_str(&format!(
                " It matters most here: {}.",
                self.focus.join("; ")
            ));
        }
        if !self.avoid.is_empty() {
            out.push_str(&format!(
                " Never record or repeat: {}.",
                self.avoid.join("; ")
            ));
        }
        out
    }
}

/// An org as a snapshot keeps it: every field the log folds to.
#[derive(Serialize, Deserialize)]
struct SnapOrg {
    members: BTreeMap<String, Role>,
    teams: BTreeMap<String, BTreeSet<String>>,
    profile: Option<Profile>,
    provider: Option<Provider>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auth0_org: Option<String>,
    domains: BTreeMap<String, Option<String>>,
    groups: BTreeMap<String, BTreeSet<String>>,
    keys: BTreeMap<String, SnapKey>,
    removed: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pending: BTreeMap<String, i64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    declined: BTreeMap<String, i64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    signin_requests: BTreeMap<String, SignInRequest>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    signin_approved: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    signin_declined: BTreeMap<String, i64>,
    created_at: i64,
    #[serde(default, skip_serializing_if = "is_zero")]
    cleared_at: i64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    team_made_at: BTreeMap<String, i64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    team_purged: BTreeMap<String, i64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    team_since_purge: BTreeMap<String, i64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    team_purges: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_by: Option<String>,
    #[serde(default, skip_serializing_if = "crate::limits::OrgLimits::is_empty")]
    limits: crate::limits::OrgLimits,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace: Option<crate::workspace::Spec>,
    #[serde(default, skip_serializing_if = "Settings::is_empty")]
    settings: Settings,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    team_settings: BTreeMap<String, Settings>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    team_admins: BTreeMap<String, BTreeSet<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    aliases: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tenant: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    attrs: BTreeMap<String, MemberAttrs>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    forgotten: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    forgot: BTreeMap<String, crate::forgets::Forgot>,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// A service key as a snapshot keeps it: with its hash, never when it was last used (not the log's).
#[derive(Serialize, Deserialize)]
struct SnapKey {
    team: Option<String>,
    role: KeyRole,
    expires_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    readers: Vec<String>,
    created_by: String,
    created_at: i64,
    sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    imported_user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    #[serde(default, flatten)]
    minted: KeySignIn,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    held: bool,
}

/// The directory folded from its log, and how much of the log that is.
#[derive(Clone, Debug)]
pub struct Folded {
    pub dir: Directory,
    /// How many changes are folded in.
    pub events: u64,
    /// The time of the last of them (µs since the epoch; 0: none). Every later change is after it.
    pub last_at: i64,
    /// A hash chained over every change folded in, in order: equal digests, equal logs.
    pub digest: String,
    /// The changes the newest snapshot this fold knows of covers (0: none).
    pub snapshot_events: u64,
    /// The first change this engine can't fold (its version is newer than [`EVENT_VERSION`], or its op
    /// isn't one of [`OPS`]): the fold stops before it, and every change after it waits too, since
    /// changes apply in order. Its version and time. None: every change was folded.
    pub blocked: Option<(i64, i64)>,
}

impl Folded {
    /// Before the first change.
    pub fn empty() -> Self {
        Folded {
            dir: Directory::empty(),
            events: 0,
            last_at: 0,
            digest: String::new(),
            snapshot_events: 0,
            blocked: None,
        }
    }

    /// Fold in `events`: all after what is folded in already, in order. Fails closed on a change this
    /// engine can't read (a newer version, or an op it doesn't know): it and everything after it are left
    /// out (never applied in part, never skipped over), and [`Folded::blocked`] says so. The fold is then
    /// the directory as of the change before: the last state this engine knows to be right.
    pub fn apply(&mut self, events: &[Event]) {
        self.blocked = None;
        let known = events
            .iter()
            .position(|e| !readable(e))
            .unwrap_or(events.len());
        if let Some(e) = events.get(known) {
            self.blocked = Some((e.version, e.at));
        }
        let events = &events[..known];
        self.dir.apply_events(events);
        for e in events {
            self.digest = chain(&self.digest, e);
            self.events += 1;
            self.last_at = self.last_at.max(e.at);
        }
    }
}

/// The digest of a log: `prev`'s changes, then `e`.
fn chain(prev: &str, e: &Event) -> String {
    let mut row = json!([e.at, e.actor, e.op, e.org, e.team, e.user, e.role, e.detail]);
    // Version 1 rows hash as they did before versions, so existing snapshots' digests still match.
    if e.version != 1 {
        row.as_array_mut().unwrap().push(json!(e.version));
    }
    let row = row.to_string();
    crate::auth::hex(&<sha2::Sha256 as sha2::Digest>::digest(
        format!("{prev}\n{row}").as_bytes(),
    ))
}

/// What a snapshot's state means changes when the fold does: a snapshot of another format is never
/// loaded (the log is replayed instead). Bump it with any change to what [`Directory::apply_events`] does.
pub const SNAPSHOT_FORMAT: i64 = 25;

/// A folded snapshot of the directory log (`memory_system.directory_snapshot`): the state after the log's
/// first `events` changes, the last of them at `at`.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub at: i64,
    pub events: u64,
    /// The log's digest after those changes ([`Folded::digest`]).
    pub digest: String,
    pub format: i64,
    /// [`Directory::snapshot_json`].
    pub state: String,
    /// µs since the epoch.
    pub taken_at: i64,
    pub actor: String,
    /// What vouches for it: a seal under the server's `AMPUP_MEMORY_SECRET_KEY` over its format, extent,
    /// digest and state ([`Snapshot::sealed`]). None: written by a server without the key, or before
    /// snapshots were sealed. A snapshot this server can't vouch for is checked against the log.
    pub seal: Option<String>,
}

impl Snapshot {
    pub fn of(f: &Folded, actor: &str, now: i64) -> Self {
        Snapshot {
            at: f.last_at,
            events: f.events,
            digest: f.digest.clone(),
            format: SNAPSHOT_FORMAT,
            state: f.dir.snapshot_json(),
            taken_at: now,
            actor: actor.into(),
            seal: None,
        }
    }

    /// What the seal covers: everything loading takes from the snapshot.
    fn sealed_text(&self) -> String {
        let state = crate::auth::hex(&<sha2::Sha256 as sha2::Digest>::digest(
            self.state.as_bytes(),
        ));
        format!(
            "memstore directory snapshot\n{}\n{}\n{}\n{}\n{state}",
            self.format, self.at, self.events, self.digest
        )
    }

    /// This snapshot, sealed under `key` (none: left unsealed).
    pub fn sealed_with(mut self, key: Option<&crate::auth::secret::SecretKey>) -> Self {
        self.seal = key.map(|k| k.seal(&self.sealed_text(), ""));
        self
    }

    /// Whether `key` sealed this snapshot as it is: a server holding the key wrote it from its own fold,
    /// so loading may start from it without reading the log before it.
    pub fn sealed(&self, key: &crate::auth::secret::SecretKey) -> bool {
        self.seal.as_deref().is_some_and(|s| {
            key.unseal(&self.sealed_text(), s)
                .is_ok_and(|p| p.is_empty())
        })
    }

    /// The fold this snapshot stands for.
    pub fn folded(&self) -> Result<Folded> {
        anyhow::ensure!(
            self.format == SNAPSHOT_FORMAT,
            "snapshot format {} (this engine reads {SNAPSHOT_FORMAT})",
            self.format
        );
        Ok(Folded {
            dir: Directory::from_snapshot_json(&self.state)?,
            events: self.events,
            last_at: self.at,
            digest: self.digest.clone(),
            snapshot_events: self.events,
            blocked: None,
        })
    }
}

/// Whether the newest snapshot agrees with replaying the whole log (`memstore identity check`,
/// `/admin {"op": "check_directory"}`).
#[derive(Clone, Debug, Serialize)]
pub struct SnapshotCheck {
    /// Changes in the log.
    pub events: u64,
    /// The newest snapshot: the changes it covers and the time of the last; none: no snapshot yet.
    pub snapshot: Option<(u64, i64)>,
    /// What is wrong; empty: the snapshot is the log's first changes folded, and loading from it gives
    /// what replaying the whole log gives.
    pub problems: Vec<String>,
}

/// Check `snap` against the whole log, `events` (in order).
pub fn check_snapshot(events: &[Event], snap: Option<&Snapshot>) -> SnapshotCheck {
    let mut out = SnapshotCheck {
        events: events.len() as u64,
        snapshot: snap.map(|s| (s.events, s.at)),
        problems: vec![],
    };
    if let Some(e) = events.iter().find(|e| !readable(e)) {
        out.problems.push(format!(
            "the log has {} at {}: this engine serves the directory as of the change before, and signs no one in",
            blocked_why(e.version),
            e.at
        ));
    }
    if let Some(snap) = snap {
        out.problems.extend(snapshot_problems(events, snap));
    }
    out
}

/// What is wrong with `snap` as the start of the log `events` (the whole log, in order); empty: it is the
/// log's first changes folded, and loading from it gives what replaying the whole log gives.
pub fn snapshot_problems(events: &[Event], snap: &Snapshot) -> Vec<String> {
    let mut out = vec![];
    let from_snap = match snap.folded() {
        Ok(f) => f,
        Err(e) => {
            out.push(format!("the snapshot can't be read: {e:#}"));
            return out;
        }
    };
    let covered = events.iter().take_while(|e| e.at <= snap.at).count();
    if covered as u64 != snap.events || events[covered..].iter().any(|e| e.at <= snap.at) {
        out.push(format!(
            "the snapshot folds {} changes up to {}, but the log has {covered} there (loading ignores it and replays the log)",
            snap.events, snap.at
        ));
        return out;
    }
    let mut upto = Folded::empty();
    upto.apply(&events[..covered]);
    if upto.digest != snap.digest {
        out.push("the snapshot's digest is not the log's: it was folded from other changes".into());
    }
    if upto.dir.snapshot_json() != snap.state {
        out.push("the snapshot's state is not what the log's changes fold to".into());
    }
    let mut full = upto;
    full.apply(&events[covered..]);
    let mut loaded = from_snap;
    loaded.apply(&events[covered..]);
    if loaded.dir.snapshot_json() != full.dir.snapshot_json() {
        out.push("loading from the snapshot gives another directory than replaying the log".into());
    }
    out
}

/// The directory as of its last change.
#[derive(Clone, Debug, Serialize)]
pub struct Directory {
    pub orgs: BTreeMap<String, Org>,
    /// Orgs deleted whose memory isn't known to be purged yet (`org.delete` with no `org.purged` after
    /// it): nobody can create one of these names again until `memstore org delete` has finished it.
    #[serde(skip)]
    pub purging: BTreeSet<String>,
    /// Orgs whose memory was purged and whose name hasn't been taken again since: a server still
    /// serving the old org (its directory a few seconds behind) may have written to it after the purge,
    /// so creating the name again purges whatever is there first.
    #[serde(skip)]
    pub purged: BTreeSet<String>,
    /// The last `user.disable` or `user.enable` about each user (by [`user_id`]): true, disabled. Every
    /// server refuses a disabled user, whichever server disabled them.
    #[serde(skip)]
    pub disabled: BTreeMap<String, bool>,
    /// Each user's closure edit (`closure.set`), by [`crate::auth::acl::norm_id`].
    #[serde(skip)]
    pub closure_edits: BTreeMap<String, ClosureEdit>,
    /// The pilot team csv last pushed (`team.csv`; none: never pushed, or cleared since). Where a server has
    /// its own csv too (`AMPUP_MEMORY_TEAM_CSV`), only people both list hold team groups (this csv's)
    /// ([`crate::auth::acl::team_of`]).
    #[serde(skip)]
    pub team_csv: Option<String>,
    /// Each platform's template for its tenants (`platform.template`).
    #[serde(skip)]
    pub templates: BTreeMap<String, crate::people::tenants::Template>,
    /// Each platform tenant's org, by (platform, tenant id): from its `org.create` until its memory is purged
    /// (`org.purged`), so a delete that stopped halfway still finds the org to finish.
    #[serde(skip)]
    pub tenants: BTreeMap<(String, String), String>,
}

/// User ids are compared as the IdP's emails are: case-insensitively, folding ASCII letters only (as
/// [`crate::auth::acl::norm_id`] does). Unicode case rules would make other characters into ASCII ones (the
/// Kelvin sign into `k`), so an address an IdP verified could sign its holder in as someone else. An id with
/// other letters is compared as it is: one stored before (folded by Unicode rules) still matches the same
/// spelling, and no longer one that only folds into it.
pub fn user_id(u: &str) -> String {
    u.trim().to_ascii_lowercase()
}

/// Whether forgetting `user` takes what names `stored` as its person: the same id ([`user_id`]), or one written
/// before ids folded ASCII letters only, which Unicode case rules lower-cased (forgetting them took it then,
/// so it still does).
pub fn forgets(stored: &str, user: &str) -> bool {
    user_id(stored) == user_id(user) || stored.trim().to_lowercase() == user.trim().to_lowercase()
}

/// The detail of the `member.remove` a forget makes, before it deletes anything (`crate::offboard::forget_user`): what
/// tells it from an admin's removal, which takes the person out and leaves what they wrote.
pub const FORGET: &str = "forget";

/// Whether `user` was forgotten in `org`, as the log `events` (in order) says, and not let in again since: by the
/// removal a forget began with ([`FORGET`]), or by its tombstone.
pub fn forgotten(events: &[Event], org: &str, user: &str) -> bool {
    let mut gone = false;
    let theirs = |e: &&Event| e.org == org && e.user.as_deref().is_some_and(|u| forgets(u, user));
    for e in events.iter().filter(theirs) {
        match e.op.as_str() {
            "member.add" => gone = false,
            "member.forget" => gone = true,
            "member.remove" => gone |= e.detail.as_deref() == Some(FORGET),
            _ => {}
        }
    }
    gone
}

impl Directory {
    /// The state after `events`. The default org always exists: it is the catalog's own memory.
    /// Like [`Folded::apply`], it stops before a change of a newer version than this engine reads.
    pub fn fold(events: &[Event]) -> Self {
        let mut f = Folded::empty();
        f.apply(events);
        f.dir
    }

    /// The directory before its first change.
    pub fn empty() -> Self {
        Directory {
            orgs: BTreeMap::from([(DEFAULT_ORG.into(), Org::default())]),
            purging: BTreeSet::new(),
            purged: BTreeSet::new(),
            disabled: BTreeMap::new(),
            closure_edits: BTreeMap::new(),
            team_csv: None,
            templates: BTreeMap::new(),
            tenants: BTreeMap::new(),
        }
    }

    /// Apply `events`, which come after every change already folded in, in order.
    pub fn apply_events(&mut self, events: &[Event]) {
        let orgs = &mut self.orgs;
        let purging = &mut self.purging;
        let purged = &mut self.purged;
        let templates = &mut self.templates;
        let tenants = &mut self.tenants;
        for e in events {
            let user = e.user.as_deref().map(user_id);
            let team = e.team.as_deref();
            match (e.op.as_str(), &user) {
                ("user.disable" | "user.enable", Some(_)) => {
                    self.disabled.insert(
                        crate::auth::acl::disabled_id(e.user.as_deref().unwrap_or_default()),
                        e.op == "user.disable",
                    );
                    continue;
                }
                ("closure.set", Some(_)) => {
                    // Keyed as closures compare ids: an email case-insensitively, any other id exactly.
                    let u = crate::auth::acl::norm_id(e.user.as_deref().unwrap_or_default());
                    let edit: ClosureEdit = e
                        .detail
                        .as_deref()
                        .and_then(|d| serde_json::from_str(d).ok())
                        .unwrap_or_default();
                    if edit.add.is_empty() && edit.remove.is_empty() {
                        self.closure_edits.remove(&u);
                    } else {
                        self.closure_edits.insert(u, edit);
                    }
                    continue;
                }
                ("team.csv", _) => {
                    self.team_csv = e.detail.clone();
                    continue;
                }
                ("platform.template", _) => {
                    // Deployment-wide: the platform it is for is in the detail, and its tenants follow it at once.
                    if let Some((platform, t)) = e
                        .detail
                        .as_deref()
                        .and_then(crate::people::tenants::Template::of_event)
                    {
                        templates.insert(platform.clone(), t);
                        for o in orgs
                            .values_mut()
                            .filter(|o| o.platform() == Some(&platform))
                        {
                            o.inherit(templates);
                        }
                    }
                    continue;
                }
                _ => {}
            }
            if e.op == "org.create" {
                // A name whose old memory isn't purged yet is never taken again, whoever planned it (an
                // engine from before purging doesn't know to refuse it): the new org would read the old one.
                if purging.contains(&e.org) {
                    continue;
                }
                // Who made it, where the change says (a provisioner key's org).
                let detail = e
                    .detail
                    .as_deref()
                    .and_then(|d| serde_json::from_str::<Value>(d).ok())
                    .unwrap_or_default();
                let created_by = detail["created_by"].as_str().map(String::from);
                // A platform's tenant: mapped to the org from now on, until its memory is purged.
                let tenant = detail["tenant"].as_str().map(String::from);
                if !orgs.contains_key(&e.org) {
                    let mut org = Org {
                        created_at: e.at,
                        created_by,
                        tenant: tenant.clone(),
                        ..Default::default()
                    };
                    if let (Some(p), Some(t)) = (org.platform().map(String::from), tenant) {
                        tenants.insert((p, t), e.org.clone());
                    }
                    org.inherit(templates);
                    orgs.insert(e.org.clone(), org);
                }
                purged.remove(&e.org);
                continue;
            }
            if e.op == "org.purged" {
                purging.remove(&e.org);
                purged.insert(e.org.clone());
                // Its tenant is free again: the next request naming it makes a new, empty org.
                if !orgs.contains_key(&e.org) {
                    tenants.retain(|_, o| *o != e.org);
                }
                continue;
            }
            if e.op == "org.delete" {
                purging.insert(e.org.clone());
                orgs.remove(&e.org);
                continue;
            }
            let Some(org) = orgs.get_mut(&e.org) else {
                continue;
            };
            match (e.op.as_str(), team, user) {
                ("org.cleared", _, _) => org.cleared_at = e.at,
                ("team.purged", Some(t), _) => {
                    match crate::team_purge::Step::of(e) {
                        // Read as a purge besides, as a server from before claims reads it: the team is gone, as
                        // making it closes the claim, and this row is only ever committed on an open one.
                        Some(crate::team_purge::Step::Done(id)) => {
                            if org.purge_of(t) == Some(id.as_str()) {
                                org.team_purges.remove(t);
                            }
                        }
                        Some(crate::team_purge::Step::Claim(id)) => {
                            org.team_purges.insert(t.into(), id);
                        }
                        None => {}
                    }
                    org.team_purged.insert(t.into(), e.at);
                    // One that is there (made again just before this row landed) starts over from here.
                    match org.teams.contains_key(t) {
                        true => org.team_since_purge.insert(t.into(), e.at),
                        false => org.team_since_purge.remove(t),
                    };
                    // Nothing reads the purged team any more, nor a team made again under its name later:
                    // a read set for the old team doesn't carry over to it.
                    let named = format!("team:{}/{t}", e.org);
                    for s in std::iter::once(&mut org.own_settings)
                        .chain(std::iter::once(&mut org.settings))
                        .chain(org.team_settings.values_mut())
                    {
                        if let Some(r) = &mut s.reads {
                            r.retain(|x| *x != named);
                            if r.is_empty() {
                                s.reads = None;
                            }
                        }
                    }
                }
                ("team.create", Some(t), _) => {
                    org.teams.entry(t.into()).or_default();
                    org.team_made_at.insert(t.into(), e.at);
                    // Made with a claim open, by a release before claims: the purge has nothing left to delete.
                    org.team_purges.remove(t);
                    if org.team_purged.contains_key(t) {
                        org.team_since_purge.entry(t.into()).or_insert(e.at);
                    }
                }
                ("team.delete", Some(t), _) => {
                    org.teams.remove(t);
                    org.team_admins.remove(t);
                    org.team_made_at.remove(t);
                    org.team_settings.remove(t);
                    // A team made again later is a new team: its old keys don't come back with it.
                    org.keys.retain(|_, k| k.team.as_deref() != Some(t));
                }
                ("member.add", _, Some(u)) => {
                    let role = e.role.as_deref().and_then(|r| Role::parse(r).ok());
                    org.removed.remove(&u);
                    org.pending.remove(&u);
                    org.declined.remove(&u);
                    // A viewer runs no team: made one, they stop being its admin, and a later role doesn't bring it back.
                    if role == Some(Role::Viewer) {
                        for admins in org.team_admins.values_mut() {
                            admins.remove(&u);
                        }
                    }
                    // Only a server from before [`Org::forgetting`] adds someone whose forget is at work, and that ends it.
                    if let Some(f) = org.forgot.get_mut(&u) {
                        f.done.get_or_insert(e.at);
                    }
                    org.members.insert(u, role.unwrap_or_default());
                }
                ("member.request", _, Some(u)) => {
                    if !org.members.contains_key(&u) {
                        org.pending.entry(u).or_insert(e.at);
                    }
                }
                ("member.decline", _, Some(u)) => {
                    org.pending.remove(&u);
                    org.declined.insert(u, e.at);
                }
                ("signin.request", _, Some(u)) => {
                    if let Some(sub) = e.detail.clone().filter(|s| !s.is_empty())
                        && org.members.contains_key(&u)
                        && org.signin_approved.get(&u) != Some(&sub)
                    {
                        // The first account to ask stands until answered: never swapped for another.
                        org.signin_requests
                            .entry(u)
                            .or_insert(SignInRequest { sub, at: e.at });
                    }
                }
                ("signin.approve", _, Some(u)) => {
                    if let Some(sub) = e.detail.clone().filter(|s| !s.is_empty())
                        && org.members.contains_key(&u)
                    {
                        org.signin_requests.remove(&u);
                        org.signin_declined.remove(&u);
                        org.signin_approved.insert(u, sub);
                    }
                }
                ("signin.decline", _, Some(u)) => {
                    org.signin_requests.remove(&u);
                    org.signin_declined.insert(u, e.at);
                }
                ("member.remove", _, Some(u)) => {
                    if e.detail.as_deref() == Some(FORGET) {
                        let forgot = crate::forgets::Forgot {
                            at: e.at,
                            done: None,
                            ended: false,
                        };
                        org.forgot.insert(u.clone(), forgot);
                    }
                    org.members.remove(&u);
                    org.pending.remove(&u);
                    // Approved again from scratch if they come back: whoever invites them vouches anew.
                    org.signin_requests.remove(&u);
                    org.signin_approved.remove(&u);
                    org.signin_declined.remove(&u);
                    org.attrs.remove(&u);
                    org.removed.insert(u.clone());
                    for m in org.teams.values_mut() {
                        m.remove(&u);
                    }
                    for a in org.team_admins.values_mut() {
                        a.remove(&u);
                    }
                }
                ("team.add", Some(t), Some(u)) if org.members.contains_key(&u) => {
                    if let Some(m) = org.teams.get_mut(t) {
                        // A role says whether they are the team's admin (`set_team_admin`); none leaves it as it was.
                        match e.role.as_deref() {
                            Some("admin") => {
                                org.team_admins
                                    .entry(t.into())
                                    .or_default()
                                    .insert(u.clone());
                            }
                            Some(_) => {
                                if let Some(a) = org.team_admins.get_mut(t) {
                                    a.remove(&u);
                                }
                            }
                            None => {}
                        }
                        m.insert(u);
                    }
                }
                ("team.remove", Some(t), Some(u)) => {
                    if let Some(m) = org.teams.get_mut(t) {
                        m.remove(&u);
                    }
                    if let Some(a) = org.team_admins.get_mut(t) {
                        a.remove(&u);
                    }
                }
                ("member.forget", _, Some(u)) => {
                    // A forget by an engine that left no removal of someone who was no member.
                    let unsaid = crate::forgets::Forgot {
                        at: e.at,
                        done: None,
                        ended: false,
                    };
                    // Of forgets at work together, the first to end ends them all: each deletes the same.
                    let forgot = org.forgot.entry(u.clone()).or_insert(unsaid);
                    (forgot.done, forgot.ended) = (Some(e.at), true);
                    org.forgotten.insert(u);
                }
                ("member.attrs", _, Some(u)) if org.members.contains_key(&u) => {
                    // What it names changes; what it leaves out stays.
                    if let Some(set) = e
                        .detail
                        .as_deref()
                        .and_then(|d| serde_json::from_str::<MemberAttrs>(d).ok())
                    {
                        let a = org.attrs.entry(u).or_default();
                        if set.email.is_some() {
                            a.email = set.email;
                        }
                        if set.name.is_some() {
                            a.name = set.name;
                        }
                    }
                }
                ("workspace.set", _, _) => {
                    org.workspace = e
                        .detail
                        .as_deref()
                        .and_then(|d| serde_json::from_str(d).ok());
                }
                ("org.profile", _, _) => {
                    org.profile = e
                        .detail
                        .as_deref()
                        .and_then(|d| serde_json::from_str(d).ok());
                }
                ("org.settings", t, _) => {
                    // An org's limits ride on its settings' op ([`limits_in`]).
                    if t.is_none()
                        && let Some(l) = limits_in(e.detail.as_deref())
                    {
                        org.own_limits = l.unwrap_or_default();
                    }
                    // So do its display name and aliases ([`names_in`]).
                    if t.is_none()
                        && let Some(n) = names_in(e.detail.as_deref())
                    {
                        org.display_name = n.display_name;
                        org.aliases = n.aliases;
                    }
                    if let Some(set) = e
                        .detail
                        .as_deref()
                        .and_then(|d| serde_json::from_str(d).ok())
                    {
                        match t {
                            Some(t) => org.team_settings.entry(t.into()).or_default().merge(set),
                            None => org.own_settings.merge(set),
                        }
                    }
                    org.inherit(templates);
                }
                ("auth.provider", _, _) => {
                    org.provider = e
                        .detail
                        .as_deref()
                        .and_then(|d| serde_json::from_str(d).ok());
                }
                ("org.auth0", _, _) => {
                    org.auth0_org = e.detail.clone();
                }
                ("domain.add", _, _) => {
                    if let Some(d) = &e.detail {
                        org.domains.insert(d.clone(), e.team.clone());
                    }
                }
                ("domain.remove", _, _) => {
                    if let Some(d) = &e.detail {
                        org.domains.remove(d);
                    }
                }
                ("group.map", Some(t), _) => {
                    if let Some(g) = &e.detail {
                        org.groups.entry(g.clone()).or_default().insert(t.into());
                    }
                }
                ("group.unmap", Some(t), _) => {
                    if let Some(g) = &e.detail
                        && let Some(teams) = org.groups.get_mut(g)
                    {
                        teams.remove(t);
                        if teams.is_empty() {
                            org.groups.remove(g);
                        }
                    }
                }
                ("key.create", _, _) => {
                    if let Some(k) = e
                        .detail
                        .as_deref()
                        .and_then(|d| serde_json::from_str::<KeyDetail>(d).ok())
                    {
                        let imported_user = k.imported_user();
                        org.keys.insert(
                            k.name,
                            ServiceKey {
                                team: k.team,
                                role: k.role,
                                expires_at: k.expires_at,
                                sources: k.sources,
                                readers: k.readers,
                                created_by: k.created_by,
                                created_at: e.at,
                                sha256: k.sha256,
                                last_used_at: None,
                                imported_user,
                                owner: k.owner.map(|u| user_id(&u)),
                                minted: k.minted,
                                held: k.held,
                            },
                        );
                    }
                }
                ("key.sources", _, _) => {
                    if let Some(d) = e
                        .detail
                        .as_deref()
                        .and_then(|d| serde_json::from_str::<KeySources>(d).ok())
                        && let Some(k) = org.keys.get_mut(&d.name)
                    {
                        k.sources = d.sources;
                    }
                }
                ("key.revoke", _, _) => {
                    if let Some(name) = &e.detail {
                        org.keys.remove(name);
                    }
                }
                // A known op missing what it acts on (no user, no team), or `member.forget` (a record only).
                // An op this engine doesn't know never gets here: the fold stops before it.
                _ => {}
            }
        }
    }

    /// The directory as of its last change: the newest snapshot this server knows plus the changes
    /// after it (see [`Store::directory`]), at most `AMPUP_MEMORY_MAX_STALENESS_MS` behind other servers.
    pub async fn load(store: &Store) -> Result<Self> {
        Ok(store.directory().await?.dir.clone())
    }

    /// The directory a request is signed in and given its scope by ([`crate::Store::directory_behind`]).
    pub async fn behind(store: &Store) -> Result<Self> {
        Ok(store.directory_behind().await?.dir.clone())
    }

    /// The directory read from the catalog now, never a fold from before this call.
    pub async fn fresh(store: &Store) -> Result<Self> {
        Ok(store
            .directory_loaded_after(Some(std::time::Instant::now()))
            .await?
            .dir
            .clone())
    }

    /// The whole state, as a snapshot keeps it: everything the log folds to, hashes and all (unlike the
    /// views, which leave hashes out). Deterministic: equal directories give equal text.
    pub fn snapshot_json(&self) -> String {
        let orgs: BTreeMap<&String, SnapOrg> = self
            .orgs
            .iter()
            .map(|(name, o)| {
                let keys = o
                    .keys
                    .iter()
                    .map(|(n, k)| {
                        let key = SnapKey {
                            team: k.team.clone(),
                            role: k.role,
                            expires_at: k.expires_at,
                            sources: k.sources.clone(),
                            readers: k.readers.clone(),
                            created_by: k.created_by.clone(),
                            created_at: k.created_at,
                            sha256: k.sha256.clone(),
                            imported_user: k.imported_user.clone(),
                            owner: k.owner.clone(),
                            minted: k.minted,
                            held: k.held,
                        };
                        (n.clone(), key)
                    })
                    .collect();
                let org = SnapOrg {
                    members: o.members.clone(),
                    teams: o.teams.clone(),
                    profile: o.profile.clone(),
                    provider: o.provider.clone(),
                    auth0_org: o.auth0_org.clone(),
                    domains: o.domains.clone(),
                    groups: o.groups.clone(),
                    keys,
                    removed: o.removed.clone(),
                    pending: o.pending.clone(),
                    declined: o.declined.clone(),
                    signin_requests: o.signin_requests.clone(),
                    signin_approved: o.signin_approved.clone(),
                    signin_declined: o.signin_declined.clone(),
                    created_at: o.created_at,
                    cleared_at: o.cleared_at,
                    team_made_at: o.team_made_at.clone(),
                    team_purged: o.team_purged.clone(),
                    team_since_purge: o.team_since_purge.clone(),
                    team_purges: o.team_purges.clone(),
                    created_by: o.created_by.clone(),
                    limits: o.own_limits.clone(),
                    workspace: o.workspace.clone(),
                    settings: o.own_settings.clone(),
                    team_settings: o.team_settings.clone(),
                    team_admins: o.team_admins.clone(),
                    display_name: o.display_name.clone(),
                    aliases: o.aliases.clone(),
                    tenant: o.tenant.clone(),
                    attrs: o.attrs.clone(),
                    forgotten: o.forgotten.clone(),
                    forgot: o.forgot.clone(),
                };
                (name, org)
            })
            .collect();
        let tenants: Vec<[&String; 3]> = self.tenants.iter().map(|((p, t), o)| [p, t, o]).collect();
        json!({"orgs": orgs, "purging": self.purging,
               "purged": self.purged, "disabled": self.disabled,
               "closure_edits": self.closure_edits, "team_csv": self.team_csv,
               "templates": self.templates, "tenants": tenants})
        .to_string()
    }

    /// A directory from [`Self::snapshot_json`].
    pub fn from_snapshot_json(text: &str) -> Result<Self> {
        #[derive(Deserialize)]
        struct Snap {
            orgs: BTreeMap<String, SnapOrg>,
            #[serde(default)]
            purging: BTreeSet<String>,
            #[serde(default)]
            purged: BTreeSet<String>,
            #[serde(default)]
            disabled: BTreeMap<String, bool>,
            #[serde(default)]
            closure_edits: BTreeMap<String, ClosureEdit>,
            #[serde(default)]
            team_csv: Option<String>,
            #[serde(default)]
            templates: BTreeMap<String, crate::people::tenants::Template>,
            #[serde(default)]
            tenants: Vec<[String; 3]>,
        }
        let snap: Snap = serde_json::from_str(text)?;
        let templates = snap.templates;
        let orgs = snap
            .orgs
            .into_iter()
            .map(|(name, o)| {
                let keys = o
                    .keys
                    .into_iter()
                    .map(|(n, k)| {
                        let key = ServiceKey {
                            team: k.team,
                            role: k.role,
                            expires_at: k.expires_at,
                            sources: k.sources,
                            readers: k.readers,
                            created_by: k.created_by,
                            created_at: k.created_at,
                            sha256: k.sha256,
                            last_used_at: None,
                            imported_user: k.imported_user,
                            owner: k.owner,
                            minted: k.minted,
                            held: k.held,
                        };
                        (n, key)
                    })
                    .collect();
                let mut org = Org {
                    members: o.members,
                    teams: o.teams,
                    profile: o.profile,
                    provider: o.provider,
                    auth0_org: o.auth0_org,
                    domains: o.domains,
                    groups: o.groups,
                    keys,
                    removed: o.removed,
                    pending: o.pending,
                    declined: o.declined,
                    signin_requests: o.signin_requests,
                    signin_approved: o.signin_approved,
                    signin_declined: o.signin_declined,
                    created_at: o.created_at,
                    cleared_at: o.cleared_at,
                    team_made_at: o.team_made_at,
                    team_purged: o.team_purged,
                    team_since_purge: o.team_since_purge,
                    team_purges: o.team_purges,
                    created_by: o.created_by,
                    limits: Default::default(),
                    workspace: o.workspace,
                    settings: Default::default(),
                    team_settings: o.team_settings,
                    team_admins: o.team_admins,
                    own_settings: o.settings,
                    own_limits: o.limits,
                    display_name: o.display_name,
                    aliases: o.aliases,
                    tenant: o.tenant,
                    attrs: o.attrs,
                    forgotten: o.forgotten,
                    forgot: o.forgot,
                };
                org.inherit(&templates);
                (name, org)
            })
            .collect();
        Ok(Directory {
            orgs,
            purging: snap.purging,
            purged: snap.purged,
            disabled: snap.disabled,
            closure_edits: snap.closure_edits,
            team_csv: snap.team_csv,
            templates,
            tenants: snap
                .tenants
                .into_iter()
                .map(|[p, t, o]| ((p, t), o))
                .collect(),
        })
    }

    /// Fill in when each key was last used, from `usage` (µs since the epoch, by sha256).
    pub fn with_usage(mut self, usage: &std::collections::HashMap<String, i64>) -> Self {
        for k in self.orgs.values_mut().flat_map(|o| o.keys.values_mut()) {
            k.last_used_at = usage.get(&k.sha256).copied();
        }
        self
    }

    /// The org `name` selects: the org of that name, else the one that has it as an alias (`set_names`). An org's
    /// own name always wins over another's alias.
    pub fn org_named<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        if self.orgs.contains_key(name) {
            return Some(name);
        }
        self.orgs
            .iter()
            .find(|(_, o)| o.aliases.contains(name))
            .map(|(n, _)| n.as_str())
    }

    fn org(&self, org: &str) -> Result<&Org> {
        self.orgs
            .get(org)
            .ok_or_else(|| anyhow::anyhow!("no org {org}"))
    }

    /// What `user`, signed in as `via` says, holds in each org: their own membership, plus what the org's
    /// domains and (through its own provider) groups give them. Orgs their provider doesn't vouch for, and
    /// orgs that require their own provider when they signed in through another, give them nothing.
    pub fn access(&self, user: &str, via: &SignIn) -> BTreeMap<String, Access> {
        // A platform's caller (a tenant's own service identity, or a member the platform vouches for) counts in the
        // one tenant its request named, and only in an org made for that platform: never the default org, an org
        // the operator made, or another platform's tenant. A member there is a member, never more.
        if let Some(p) = &via.platform {
            let user = user_id(user);
            let mut out = BTreeMap::new();
            for name in via.orgs.iter().flatten() {
                let Some(org) = self
                    .orgs
                    .get(name)
                    .filter(|o| o.platform() == Some(p.as_str()))
                else {
                    continue;
                };
                if via.person && !org.members.contains_key(&user) {
                    continue;
                }
                let access = Access {
                    role: Role::Member,
                    teams: BTreeSet::new(),
                };
                out.insert(name.clone(), access);
            }
            return out;
        }
        // A platform's member address is the platform's to vouch for: signed in any other way, it is no one.
        if user_id(user).ends_with(MEMBERS_DOMAIN) {
            return BTreeMap::new();
        }
        if let Some(org) = &via.local_admin {
            let admin = Access {
                role: Role::Admin,
                teams: BTreeSet::new(),
            };
            return BTreeMap::from([(org.clone(), admin)]);
        }
        // An operator is an admin of every org, as the platform's own support: in no org's member list, so its
        // people don't see them there, and in none of its teams (a team keeps its memory from its org's admins
        // too). The sign-in itself came through the operators' Organization, never an org's own provider.
        if via.operator && via.key.is_none() {
            return self
                .orgs
                .keys()
                .map(|org| {
                    let admin = Access {
                        role: Role::Admin,
                        teams: BTreeSet::new(),
                    };
                    (org.clone(), admin)
                })
                .collect();
        }
        let user = user_id(user);
        let mut out = BTreeMap::new();
        if let Some(k) = &via.key {
            // A key holds its own scope only, and only while the directory still has it (a server's
            // cache of keys may be a few seconds behind; this read is not).
            let Some(org) = self.orgs.get(&k.org) else {
                return out;
            };
            let Some(held) = org.keys.get(&k.name).filter(|s| s.sha256 == k.sha256) else {
                return out;
            };
            // An imported file key reads no more than its user may: once they are out of the org (or its
            // team), so is the key, whichever planner removed them.
            if let Some(u) = &held.imported_user
                && !self.holds_member(u, &k.org, held.team.as_deref())
            {
                return out;
            }
            // A personal key holds what its member holds through the directory (never what a domain or a
            // provider's group would give them: the key proves nothing about those), as a member, never an
            // admin (a viewer's, as a viewer), and nothing once they are out, or once the org requires a sign-in
            // the one that made the key wasn't (`require_sso`, `require_mfa`).
            if let Some(u) = &held.owner {
                if !self.holds_member(u, &k.org, None) || !Self::key_meets(org, held) {
                    return out;
                }
                let teams = org
                    .teams
                    .iter()
                    .filter(|(_, m)| m.contains(u))
                    .map(|(t, _)| t.clone())
                    .collect();
                let role = match org.members.get(u) {
                    Some(Role::Viewer) => Role::Viewer,
                    _ => Role::Member,
                };
                out.insert(k.org.clone(), Access { role, teams });
                return out;
            }
            let teams = match &k.team {
                Some(t) if org.teams.contains_key(t) => BTreeSet::from([t.clone()]),
                Some(_) => return out,
                None => BTreeSet::new(),
            };
            let access = Access {
                role: Role::Member,
                teams,
            };
            out.insert(k.org.clone(), access);
            return out;
        }
        for (name, org) in &self.orgs {
            if !self.vouched(name, via) {
                continue;
            }
            // An email nobody verified is anyone's to type: only the account this org's admins approved
            // for it counts, and only here.
            if let Some(sub) = &via.unverified
                && org.signin_approved.get(&user) != Some(sub)
            {
                continue;
            }
            let removed = org.removed.contains(&user);
            // A domain admits a person whose provider said their email is verified (through another
            // org's provider, they never got this far).
            // Not through Auth0: an Organization's connection may admit anyone, so there the directory's
            // own members are the members.
            let by_domain = domain_of(&user)
                .and_then(|d| org.domains.get(d))
                .filter(|_| !removed && via.person && via.verified_email && !via.auth0);
            let by_group: BTreeSet<String> = match &via.orgs {
                Some(_) if !removed => via
                    .groups
                    .iter()
                    .filter_map(|g| org.groups.get(g))
                    .flatten()
                    .filter(|t| org.teams.contains_key(*t))
                    .cloned()
                    .collect(),
                _ => BTreeSet::new(),
            };
            let role = match org.members.get(&user) {
                Some(r) => *r,
                None if by_domain.is_some() || !by_group.is_empty() => Role::Member,
                None => continue,
            };
            let mut teams: BTreeSet<String> = org
                .teams
                .iter()
                .filter(|(_, m)| m.contains(&user))
                .map(|(t, _)| t.clone())
                .collect();
            if let Some(Some(t)) = by_domain
                && org.teams.contains_key(t)
            {
                teams.insert(t.clone());
            }
            teams.extend(by_group);
            out.insert(name.clone(), Access { role, teams });
        }
        // A super admin is an admin of every org, as the platform's engineers debugging it: where they are a member
        // they keep their teams; elsewhere they are in none (a team keeps its memory from its org's admins too).
        if via.super_admin && via.person {
            for name in self.orgs.keys() {
                out.entry(name.clone())
                    .and_modify(|a| a.role = Role::Admin)
                    .or_insert(Access {
                        role: Role::Admin,
                        teams: BTreeSet::new(),
                    });
            }
        }
        out
    }

    /// How `via` signed in to `org`, whatever the org requires now: into it (its Auth0 Organization's token, as the
    /// fold binds it, or its own provider's), and with a second factor there. What a personal key records of the
    /// sign-in that made it ([`ServiceKey::minted`]).
    pub fn signed_in_to(&self, org: &str, via: &SignIn) -> KeySignIn {
        let bound = via.orgs.as_ref().is_some_and(|b| b.contains(org));
        if via.auth0 {
            let into_org = bound && self.auth0_bound(via.auth0_org.as_deref()) == Some(org);
            return KeySignIn {
                into_org,
                mfa: into_org && via.mfa,
            };
        }
        KeySignIn {
            into_org: bound,
            mfa: bound,
        }
    }

    /// Whether `org` still takes personal key `k`: one made from a sign-in its `require_sso` / `require_mfa`
    /// wouldn't take now is refused, as that sign-in would be.
    fn key_meets(org: &Org, k: &ServiceKey) -> bool {
        (!org.settings.signin_into_org() || k.minted.into_org)
            && (org.settings.require_mfa != Some(true) || k.minted.mfa)
    }

    /// Whether a sign-in counts in `org`: an org's own provider vouches for that org only, and an org
    /// that requires its provider takes no other sign-in, a person's or a service's (its own keys are
    /// held to it before this). A sign-in through the platform's
    /// Auth0 tenant counts only in the one org that recorded its Auth0 Organization, as this fold has it
    /// (the server's 5 s view of the bindings, `via.orgs`, can only narrow that), and never in an org
    /// that requires its own provider. An org that requires a second factor or its single sign-on
    /// ([`Settings::signin_into_org`]) takes only a sign-in into it: no sign-in that names no org, and through
    /// the tenant, with `require_mfa`, only one that says it passed a second factor.
    fn vouched(&self, org: &str, via: &SignIn) -> bool {
        let into_only = self
            .orgs
            .get(org)
            .is_some_and(|o| o.settings.signin_into_org());
        if via.auth0 {
            return via.orgs.as_ref().is_some_and(|b| b.contains(org))
                && self.auth0_bound(via.auth0_org.as_deref()) == Some(org)
                && self.orgs.get(org).is_some_and(|o| {
                    o.provider.as_ref().is_none_or(|p| !p.required)
                        && (via.mfa || o.settings.require_mfa != Some(true))
                });
        }
        // Bound to orgs (their own provider): those orgs alone; a keys-file key is bound to none of them. Not
        // bound: any org that doesn't require its own provider. That is every other way in, a person's or not:
        // the server's provider, a gateway (IAP, a Google ID token, Snowflake), an app's JWT. An
        // org's own keys never get here ([`Self::access`] holds a key to its scope first): the org's admins
        // make them, so they are how a service reaches an org that requires its provider.
        match &via.orgs {
            Some(bound) => bound.contains(org),
            None => {
                !into_only
                    && !self
                        .orgs
                        .get(org)
                        .and_then(|o| o.provider.as_ref())
                        .is_some_and(|p| p.required)
            }
        }
    }

    /// Whether the engine may compile `scope`'s skill library (`crate::compile`): its team's `compile` setting,
    /// else its org's; on where neither sets it. A scope the directory doesn't hold (a `serve --local` server's
    /// own, a user's) has no admin to set it, so it may too. What it compiles is [`Self::compile_sources`].
    pub fn compiles(&self, scope: &crate::Scope) -> bool {
        self.setting(scope, |s| s.compile, true)
    }

    /// The sources `scope`'s skill library is compiled from (source prefixes, or `*`): its team's
    /// `compile_sources`, else its org's; none where neither sets a list, or in a scope the directory doesn't
    /// hold.
    pub fn compile_sources(&self, scope: &crate::Scope) -> Option<Vec<String>> {
        let org = scope.org_name().and_then(|o| self.orgs.get(o))?;
        let set = |s: &Settings| s.compile_sources.clone().filter(|v| !v.is_empty());
        let team = match scope {
            crate::Scope::Team(id) => Some(id.split_once('/').map_or(id.as_str(), |(_, t)| t)),
            _ => None,
        };
        team.and_then(|t| org.team_settings.get(t))
            .and_then(set)
            .or_else(|| set(&org.settings))
    }

    /// The sources per compile round `scope` sets (`Settings::compile_batch`): its team's, else its org's; none
    /// where neither sets one (0 is unset), or in a scope the directory doesn't hold.
    pub fn compile_batch(&self, scope: &crate::Scope) -> Option<usize> {
        self.team_or_org(scope, |s| s.compile_batch.filter(|&n| n > 0))
    }

    /// What `scope`'s compile sources are (`Settings::compile_kind`, such as `errors`): its team's, else its org's;
    /// none where neither sets one (`""` is unset), or in a scope the directory doesn't hold.
    pub fn compile_kind(&self, scope: &crate::Scope) -> Option<String> {
        self.team_or_org(scope, |s| s.compile_kind.clone().filter(|k| !k.is_empty()))
    }

    /// The compile sources `scope`'s `compile_kind` is about (`Settings::compile_kind_sources`): its team's, else
    /// its org's; none (the kind is about every compile source) where neither sets a list, or in a scope the
    /// directory doesn't hold.
    pub fn compile_kind_sources(&self, scope: &crate::Scope) -> Option<Vec<String>> {
        self.team_or_org(scope, |s| {
            s.compile_kind_sources.clone().filter(|v| !v.is_empty())
        })
    }

    /// The kind for each group of `scope`'s compile sources (`Settings::compile_kinds`): its team's, else its org's;
    /// none where neither sets one (`{}` is unset), or in a scope the directory doesn't hold.
    pub fn compile_kinds(&self, scope: &crate::Scope) -> Option<BTreeMap<String, Vec<String>>> {
        self.team_or_org(scope, |s| s.compile_kinds.clone().filter(|m| !m.is_empty()))
    }

    /// The context `scope`'s org's admins wrote for the models that distill its memory ([`Settings::context`]): the
    /// org's, then its team's where `scope` is a team. Both where both are set: a team's adds to its org's. None in
    /// a person's own scope or one the directory doesn't hold.
    pub fn context(&self, scope: &crate::Scope) -> (Option<&str>, Option<&str>) {
        let Some(org) = scope.org_name().and_then(|o| self.orgs.get(o)) else {
            return (None, None);
        };
        fn text(s: &Settings) -> Option<&str> {
            s.context.as_deref().filter(|c| !c.trim().is_empty())
        }
        let team = match scope {
            crate::Scope::Team(id) => {
                let t = id.split_once('/').map_or(id.as_str(), |(_, t)| t);
                org.team_settings.get(t).and_then(text)
            }
            _ => None,
        };
        (text(&org.settings), team)
    }

    /// A setting of `scope`'s team where it sets one, else of its org; none in a scope the directory doesn't hold.
    fn team_or_org<T>(
        &self,
        scope: &crate::Scope,
        pick: impl Fn(&Settings) -> Option<T>,
    ) -> Option<T> {
        let org = scope.org_name().and_then(|o| self.orgs.get(o))?;
        let team = match scope {
            crate::Scope::Team(id) => Some(id.split_once('/').map_or(id.as_str(), |(_, t)| t)),
            _ => None,
        };
        team.and_then(|t| org.team_settings.get(t))
            .and_then(&pick)
            .or_else(|| pick(&org.settings))
    }

    /// Whether `scope`'s admins turned on a model's reading of its episodes for facts (`crate::extract`): its
    /// team's `extract` setting, else its org's; off where neither sets it (`set_settings {extract: true}` turns it
    /// on), and in a scope the directory doesn't hold (a person's own, `user:`). The server's
    /// `AMPUP_MEMORY_EXTRACT_GOAL_BLIND`, where set, has its say beside this (`memstore::extract::model_reads_in`,
    /// `memstore::extract::goal_blind_in`).
    pub fn extracts(&self, scope: &crate::Scope) -> bool {
        self.setting(scope, |s| s.extract, false)
    }

    /// Whether the directory holds `scope`'s org.
    fn holds(&self, scope: &crate::Scope) -> bool {
        scope.org_name().is_some_and(|o| self.orgs.contains_key(o))
    }

    /// Whether the nightly maintenance window deletes from storage what `scope`'s sources deleted and what aged
    /// past its retention (`Settings::purge`): its team's setting, else its org's; off where neither sets it, and
    /// in a scope the directory doesn't hold.
    pub fn purges(&self, scope: &crate::Scope) -> bool {
        self.setting(scope, |s| s.purge, false)
    }

    /// Whether the engine learns advice in `scope` on its own and judges its unrewarded runs
    /// (`crate::advice_loop`): its team's `advice` setting, else its org's; on where neither sets it (the
    /// sessions its people end teach advice, served to everyone it is learned for; `advice: false` turns it off),
    /// off in a scope the directory doesn't hold, and off, whatever `advice` says, in an org that opens its traces
    /// ([`Directory::opens_traces`]): people publish there, and nothing one of them ran is to steer another's agent.
    pub fn learns_advice(&self, scope: &crate::Scope) -> bool {
        self.setting(scope, |s| s.advice, self.holds(scope))
            && !scope.org_name().is_some_and(|o| self.opens_traces(o))
    }

    /// Whether a session in `org` that writes gets a branch of its own (its `session_branches` setting): off unless
    /// the org set it true.
    pub fn session_branches(&self, org: &str) -> bool {
        self.orgs
            .get(org)
            .and_then(|o| o.settings.session_branches)
            .unwrap_or(false)
    }

    /// Whether `org`'s people are mailed the weekly digest (its `digest` setting): on unless the org set it false.
    pub fn digest(&self, org: &str) -> bool {
        self.orgs
            .get(org)
            .and_then(|o| o.settings.digest)
            .unwrap_or(true)
    }

    /// Whether `org`'s owner reviews are decided by a decisions model (its `auto_review` setting): on unless the org
    /// set it false.
    pub fn auto_review(&self, org: &str) -> bool {
        self.orgs
            .get(org)
            .and_then(|o| o.settings.auto_review)
            .unwrap_or(true)
    }

    /// Whether `org`'s people settle between themselves what their own notes disagree on (its `member_decisions`
    /// setting): off unless the org set it true.
    pub fn member_decisions(&self, org: &str) -> bool {
        self.orgs
            .get(org)
            .and_then(|o| o.settings.member_decisions)
            .unwrap_or(false)
    }

    /// Whether the nightly dream revises `org`'s skills (its `skill_review` setting): on unless the org set it false.
    pub fn skill_review(&self, org: &str) -> bool {
        self.orgs
            .get(org)
            .and_then(|o| o.settings.skill_review)
            .unwrap_or(true)
    }

    /// Whether `org`'s admins may read each person's activity (its `activity` setting): on unless the org set it
    /// false.
    pub fn shows_activity(&self, org: &str) -> bool {
        self.orgs
            .get(org)
            .and_then(|o| o.settings.activity)
            .unwrap_or(true)
    }

    /// Whether `org` takes what its members' own machines say their agents used (`Settings::local_usage`): off
    /// unless the org set it true.
    pub fn takes_local_usage(&self, org: &str) -> bool {
        self.orgs
            .get(org)
            .is_some_and(|o| o.settings.local_usage == Some(true))
    }

    /// Whether `org`'s members read each other's transcripts (`Settings::open_traces`): off unless it was set true,
    /// while the org keeps each person's activity to themselves (`activity` off), and for an org the directory
    /// doesn't hold.
    pub fn opens_traces(&self, org: &str) -> bool {
        self.orgs.get(org).is_some_and(|o| {
            o.settings.open_traces == Some(true) && o.settings.activity != Some(false)
        })
    }

    /// Whether advice in `scope` serves a situation's note with its linked procedures (`crate::advice`): its
    /// team's `advice_procedures` setting, else its org's; off (the note alone) where neither sets it, and in a
    /// scope the directory doesn't hold.
    pub fn advises_procedures(&self, scope: &crate::Scope) -> bool {
        self.setting(scope, |s| s.advice_procedures, false)
    }

    /// Whether advice in `scope` leads an error to similar past ones and their fixes (`Settings::error_leads`): its
    /// team's setting, else its org's; off where neither sets it, and in a scope the directory doesn't hold.
    pub fn leads_errors(&self, scope: &crate::Scope) -> bool {
        self.setting(scope, |s| s.error_leads, false)
    }

    /// The people a learned note must have helped before `scope` reports it ratified
    /// (`crate::sessions::min_evidence`): its team's `advice_evidence` setting, else its org's; none (the server's
    /// `AMPUP_MEMORY_ADVICE_EVIDENCE`) where neither sets it, or in a scope the directory doesn't hold.
    pub fn advice_evidence(&self, scope: &crate::Scope) -> Option<usize> {
        let org = scope.org_name().and_then(|o| self.orgs.get(o))?;
        let team = match scope {
            crate::Scope::Team(id) => Some(id.split_once('/').map_or(id.as_str(), |(_, t)| t)),
            _ => None,
        };
        team.and_then(|t| org.team_settings.get(t))
            .and_then(|s| s.advice_evidence)
            .or(org.settings.advice_evidence)
    }

    /// How advice in `scope` routes over its compiled skills (`Settings::advice_skills`): its team's setting, else
    /// its org's; `fallback` where neither sets one (`""` is unset), and in a scope the directory doesn't hold.
    pub fn advice_skills(&self, scope: &crate::Scope) -> String {
        self.team_or_org(scope, |s| s.advice_skills.clone().filter(|k| !k.is_empty()))
            .unwrap_or_else(|| "fallback".into())
    }

    /// The people a team note learned from runs, and each of its items, must come from in `scope`
    /// (`crate::advice`): its team's `advice_learn_people` setting, else its org's; none (the server's) where
    /// neither sets it, or in a scope the directory doesn't hold.
    pub fn advice_learn_people(&self, scope: &crate::Scope) -> Option<usize> {
        let org = scope.org_name().and_then(|o| self.orgs.get(o))?;
        let team = match scope {
            crate::Scope::Team(id) => Some(id.split_once('/').map_or(id.as_str(), |(_, t)| t)),
            _ => None,
        };
        team.and_then(|t| org.team_settings.get(t))
            .and_then(|s| s.advice_learn_people)
            .or(org.settings.advice_learn_people)
    }

    /// The rewarded runs each person's own advice waits for in `scope` (`Settings::advice_personal_runs`): its
    /// team's setting, else its org's (0 is unset), else `default` (the server's `AMPUP_MEMORY_ADVICE_PERSONAL_RUNS`),
    /// which a scope the directory doesn't hold also gets. None: the server's own bars, as where the team's setting,
    /// or else the org's, is `off`.
    pub fn advice_personal_runs(
        &self,
        scope: &crate::Scope,
        default: Option<usize>,
    ) -> Option<usize> {
        let set = |s: &Settings| {
            s.advice_personal_runs
                .filter(|r| *r != PersonalRuns::Runs(0))
        };
        match self.team_or_org(scope, set) {
            Some(PersonalRuns::Runs(n)) => Some(n),
            Some(PersonalRuns::Off) => None,
            None => default,
        }
    }

    /// The accounts whose runs teach `scope`'s team notes nothing (`Settings::advice_learn_exclude`), as ACL ids:
    /// its team's list, else its org's; none where neither sets one (an empty list is unset), or in a scope the
    /// directory doesn't hold.
    pub fn advice_learn_exclude(&self, scope: &crate::Scope) -> Vec<String> {
        let Some(org) = scope.org_name().and_then(|o| self.orgs.get(o)) else {
            return vec![];
        };
        let set = |s: &Settings| s.advice_learn_exclude.clone().filter(|v| !v.is_empty());
        let team = match scope {
            crate::Scope::Team(id) => Some(id.split_once('/').map_or(id.as_str(), |(_, t)| t)),
            _ => None,
        };
        team.and_then(|t| org.team_settings.get(t))
            .and_then(set)
            .or_else(|| set(&org.settings))
            .unwrap_or_default()
            .iter()
            .map(|u| crate::auth::acl::norm_id(u.trim()))
            .collect()
    }

    /// How many people must each show the same thing before `scope` shares it ([`Settings::share_people`]): its
    /// team's setting, else its org's (0 is unset); none (the server's) where neither sets it, or in a scope the
    /// directory doesn't hold.
    pub fn share_people(&self, scope: &crate::Scope) -> Option<usize> {
        self.team_or_org(scope, |s| s.share_people.filter(|n| *n > 0))
    }

    /// The share of `scope`'s new sessions in the advice holdout arm ([`Settings::advice_holdout`]): its team's
    /// setting, else its org's (0 is unset); none (the server's) where neither sets it, or in a scope the directory
    /// doesn't hold.
    pub fn advice_holdout(&self, scope: &crate::Scope) -> Option<f64> {
        self.team_or_org(scope, |s| s.advice_holdout.filter(|h| *h > 0.0))
    }

    /// The share of `scope`'s new sessions handed none of their person's recent sessions
    /// ([`Settings::handover_holdout`]): its team's setting, else its org's (0 is unset); none (the server's) where
    /// neither sets it, or in a scope the directory doesn't hold.
    pub fn handover_holdout(&self, scope: &crate::Scope) -> Option<f64> {
        self.team_or_org(scope, |s| s.handover_holdout.filter(|h| *h > 0.0))
    }

    /// Whether `scope` shares facts enough people showed ([`Settings::share_facts`]): its org's setting; off where
    /// it isn't set, and in a scope the directory doesn't hold.
    pub fn shares_facts(&self, scope: &crate::Scope) -> bool {
        self.setting(scope, |s| s.share_facts, false)
    }

    /// The model `scope` runs a job on (`pick`: [`Settings::extract_model`], `compile_model`, `aip_model`, `advice_model`,
    /// `advice_route_model` or `judge_model`):
    /// its team's, else its org's; none (the server's own) where neither names one, or in a scope the
    /// directory doesn't hold.
    pub fn model(
        &self,
        scope: &crate::Scope,
        pick: impl Fn(&Settings) -> Option<&String>,
    ) -> Option<String> {
        let org = scope.org_name().and_then(|o| self.orgs.get(o))?;
        let named = |s: &Settings| pick(s).filter(|m| !m.is_empty()).cloned();
        let team = match scope {
            crate::Scope::Team(id) => Some(id.split_once('/').map_or(id.as_str(), |(_, t)| t)),
            _ => None,
        };
        team.and_then(|t| org.team_settings.get(t))
            .and_then(named)
            .or_else(|| named(&org.settings))
    }

    /// Whether the training log keeps `scope`'s model calls (`Settings::train_log`): its team's setting, else its
    /// org's; off where neither sets it, and in a scope the directory doesn't hold.
    pub fn trains(&self, scope: &crate::Scope) -> bool {
        self.setting(scope, |s| s.train_log, false)
    }

    /// Whether the hooks upload `scope`'s advisor and get_advice transcripts (`Settings::advice_traces`): its team's
    /// setting, else its org's; None where neither sets it, and in a scope the directory doesn't hold.
    pub fn keeps_advice_traces(&self, scope: &crate::Scope) -> Option<bool> {
        let org = scope.org_name().and_then(|o| self.orgs.get(o))?;
        let team = match scope {
            crate::Scope::Team(id) => Some(id.split_once('/').map_or(id.as_str(), |(_, t)| t)),
            _ => None,
        };
        team.and_then(|t| org.team_settings.get(t))
            .and_then(|s| s.advice_traces)
            .or(org.settings.advice_traces)
    }

    /// Whether `scope`'s schema grows with what extraction meets (`Settings::schema_growth`): its team's setting,
    /// else its org's; off where neither sets it, and in a scope the directory doesn't hold.
    pub fn grows_schema(&self, scope: &crate::Scope) -> bool {
        self.setting(scope, |s| s.schema_growth, false)
    }

    /// Whether text written into `scope` has personal identifiers replaced first (`Settings::pii`): its team's
    /// setting, else its org's; off where neither sets it, and in a scope the directory doesn't hold.
    pub fn redacts_pii(&self, scope: &crate::Scope) -> bool {
        self.setting(scope, |s| s.pii, false)
    }

    /// Whether fact search in `scope` ranks the classic way (`Settings::classic_ranking`): its team's setting, else
    /// its org's; off where neither sets it, and in a scope the directory doesn't hold.
    pub fn ranks_classic(&self, scope: &crate::Scope) -> bool {
        self.setting(scope, |s| s.classic_ranking, false)
    }

    /// Whether fact search in `scope` also ranks by the graph (`Settings::graph_ranking`): its team's setting, else
    /// its org's, else on, as for a scope the directory doesn't hold.
    pub fn ranks_by_graph(&self, scope: &crate::Scope) -> bool {
        self.setting(scope, |s| s.graph_ranking, true)
    }

    /// Whether reads in `scope` mark stale facts and passed plans (`Settings::freshness`): its team's setting,
    /// else its org's, else the server's `AMPUP_MEMORY_FRESHNESS` (off unless set), which a scope the directory
    /// doesn't hold also gets.
    pub fn marks_freshness(&self, scope: &crate::Scope) -> bool {
        self.setting(scope, |s| s.freshness, crate::settings::FRESHNESS.get())
    }

    /// Whether `scope` keeps facts that disagree apart and its reads mark them (`Settings::conflicts`): its team's
    /// setting, else its org's, else `default` (the server's `AMPUP_MEMORY_CONFLICTS`, or the scope's schema's
    /// `extract.conflicts`: [`crate::conflicts::on`]), which a scope the directory doesn't hold also gets.
    pub fn marks_conflicts(&self, scope: &crate::Scope, default: bool) -> bool {
        self.setting(scope, |s| s.conflicts, default)
    }

    /// Whether advice in `scope` is curated as it is learned (`Settings::advice_curation`): its team's setting,
    /// else its org's; on where neither sets it, and in a scope the directory doesn't hold.
    pub fn curates_advice(&self, scope: &crate::Scope) -> bool {
        self.setting(scope, |s| s.advice_curation, true)
    }

    /// How hard curation merges duplicated situations in `scope` (`Settings::advice_merge`): its team's setting, else
    /// its org's (`""` is unset), else `conservative`.
    pub fn advice_merge(&self, scope: &crate::Scope) -> String {
        self.team_or_org(scope, |s| s.advice_merge.clone().filter(|k| !k.is_empty()))
            .unwrap_or_else(|| "conservative".into())
    }

    /// Whether advice in `scope` is routed for sessions a program runs (`Settings::advice_automated`): its team's
    /// setting, else its org's; on where neither sets it, and in a scope the directory doesn't hold.
    pub fn advises_automated(&self, scope: &crate::Scope) -> bool {
        self.setting(scope, |s| s.advice_automated, true)
    }

    /// Whether `scope` runs evals (`Settings::advice_eval`): its team's setting, else its org's; off where neither
    /// sets it, and in a scope the directory doesn't hold (a `serve --local` store's own).
    pub fn runs_evals(&self, scope: &crate::Scope) -> bool {
        self.setting(scope, |s| s.advice_eval, false)
    }

    /// Whether `scope` folds each person's notes into a profile and hands it at a session's start
    /// (`Settings::profile`): its team's setting, else its org's, else the server's `AMPUP_MEMORY_PROFILE` (off unless
    /// set, [`profiles_from_env`]), which a scope the directory doesn't hold also gets.
    pub fn folds_profiles(&self, scope: &crate::Scope) -> bool {
        self.setting(scope, |s| s.profile, profiles_from_env())
    }

    /// Whether the hooks keep `scope`'s sessions' whole transcripts (`Settings::transcripts`): its team's setting,
    /// else its org's, else the server's `AMPUP_MEMORY_TRANSCRIPTS` (on unless set to `0`, `false`, `off` or `no`),
    /// which a scope the directory doesn't hold also gets.
    pub fn keeps_transcripts(&self, scope: &crate::Scope) -> bool {
        self.setting(scope, |s| s.transcripts, crate::settings::TRANSCRIPTS.get())
    }

    /// Whether `org`'s admins may read its members' session transcripts (`Settings::transcripts_admins`): on unless
    /// the org set it false, or keeps each person's activity to themselves (`activity` off). On for an org the
    /// directory doesn't hold (`serve --local`'s, whose one caller is its admin), as [`Self::shows_activity`] is.
    pub fn admins_read_transcripts(&self, org: &str) -> bool {
        self.orgs.get(org).is_none_or(|o| {
            o.settings.transcripts_admins != Some(false) && o.settings.activity != Some(false)
        })
    }

    /// Whether `org`'s admins may ask for advice as one of its members (`Settings::notes_admins`, `/admin {op:
    /// "advice_as"}`): on unless the org set it false, or keeps each person's activity to themselves (`activity`
    /// off), as [`Self::admins_read_transcripts`] is. On for an org the directory doesn't hold.
    pub fn admins_read_notes(&self, org: &str) -> bool {
        self.orgs.get(org).is_none_or(|o| {
            o.settings.notes_admins != Some(false) && o.settings.activity != Some(false)
        })
    }

    /// Whether `scope`'s agents are told what memory is for rather than when to call each tool
    /// (`Settings::instructions` `purpose`): its team's setting, else its org's (`""` is unset); not where
    /// neither sets it, nor in a scope the directory doesn't hold.
    pub fn purpose_instructions(&self, scope: &crate::Scope) -> bool {
        self.purpose_set(scope).unwrap_or(false)
    }

    /// [`Self::purpose_instructions`] as `scope`'s team or org set it; none where neither did.
    pub fn purpose_set(&self, scope: &crate::Scope) -> Option<bool> {
        self.team_or_org(scope, |s| s.instructions.clone().filter(|k| !k.is_empty()))
            .map(|k| k == "purpose")
    }

    /// Whether the dream prunes what `scope` holds twice (`Settings::prune`): its team's setting, else its org's,
    /// else `default` (the server's `AMPUP_MEMORY_PRUNE`), which a scope the directory doesn't hold also gets.
    pub fn prunes(&self, scope: &crate::Scope, default: bool) -> bool {
        self.setting(scope, |s| s.prune, default)
    }

    /// Whether facts served in `scope` that a session shows wrong are flagged (`Settings::fact_checks`): its team's
    /// setting, else its org's; none where neither sets it (the server's mode decides).
    pub fn fact_checks(&self, scope: &crate::Scope) -> Option<bool> {
        self.team_or_org(scope, |s| s.fact_checks)
    }

    /// Whether the notes a session in `scope` is handed may be judged by a decisions model
    /// (`Settings::notes_decide`): its team's setting, else its org's; on where neither sets it, and in a scope the
    /// directory doesn't hold.
    pub fn decides_notes(&self, scope: &crate::Scope) -> bool {
        self.setting(scope, |s| s.notes_decide, true)
    }

    /// The other scopes `scope`'s readers also search (`Settings::reads`), in the order the setting names them:
    /// only the scope's own setting (a team's never comes from its org), only scopes of its own org, never itself,
    /// and only teams the org still has. None in a scope the directory doesn't hold.
    pub fn reads(&self, scope: &crate::Scope) -> Vec<crate::Scope> {
        let Some((name, org)) = scope.org_name().and_then(|o| self.orgs.get_key_value(o)) else {
            return vec![];
        };
        let own = match scope {
            crate::Scope::Team(id) => {
                let team = id.split_once('/').map_or(id.as_str(), |(_, t)| t);
                org.team_settings.get(team).and_then(|s| s.reads.as_ref())
            }
            _ => org.settings.reads.as_ref(),
        };
        let mut out: Vec<crate::Scope> = vec![];
        for s in own.into_iter().flatten() {
            let Ok(s) = crate::Scope::parse(s) else {
                continue;
            };
            let held = match &s {
                crate::Scope::Team(id) => id
                    .split_once('/')
                    .is_some_and(|(o, t)| o == name && org.teams.contains_key(t)),
                crate::Scope::NamedOrg(o) => o == name,
                _ => false,
            };
            if held && &s != scope && !out.contains(&s) {
                out.push(s);
            }
        }
        out
    }

    /// A setting in `scope`: its team's, else its org's, else `default`, which a scope the directory doesn't hold
    /// also gets.
    fn setting(
        &self,
        scope: &crate::Scope,
        pick: impl Fn(&Settings) -> Option<bool>,
        default: bool,
    ) -> bool {
        let Some(org) = scope.org_name().and_then(|o| self.orgs.get(o)) else {
            return default;
        };
        let team = match scope {
            crate::Scope::Team(id) => Some(id.split_once('/').map_or(id.as_str(), |(_, t)| t)),
            _ => None,
        };
        team.and_then(|t| org.team_settings.get(t))
            .and_then(&pick)
            .or(pick(&org.settings))
            .unwrap_or(default)
    }

    /// The org that recorded Auth0 Organization `id`. Two that both hold it (written past `plan`, by
    /// hand) name neither, as a key hash two keys share does.
    pub fn auth0_bound(&self, id: Option<&str>) -> Option<&str> {
        let id = id?;
        let mut found = self
            .orgs
            .iter()
            .filter(|(_, o)| o.auth0_org.as_deref() == Some(id));
        match (found.next(), found.next()) {
            (Some((name, _)), None) => Some(name.as_str()),
            _ => None,
        }
    }

    /// Where a person belongs, to sign in to: each org whose own members include them, with the Auth0
    /// Organization it is bound to. For a sign-in that names no org (`orgs` none: the Auth0 tenant's own
    /// connections, or the server's provider), and for one through the tenant for any Organization, so a
    /// person already signed in to one org learns of the others they were added to since. Only for an
    /// email the deployment vouches for (`verified_email`), never an Organization's enterprise connection,
    /// which asserts whatever email it likes. It grants nothing: the token still reaches only what it did
    /// ([`Directory::vouched`]). The control plane makes the person a member of those Organizations, so
    /// they can sign in to each; a domain admits nobody through Auth0, so only the directory's own members
    /// are named, and never in an org that requires its own provider.
    pub fn auth0_orgs_of(&self, user: &str, via: &SignIn) -> Vec<(String, String)> {
        if !(via.person && via.verified_email && (via.auth0 || via.orgs.is_none()))
            || via.operator
            || via.key.is_some()
        {
            return Vec::new();
        }
        let user = user_id(user);
        self.orgs
            .iter()
            .filter(|(_, o)| o.members.contains_key(&user) && !o.removed.contains(&user))
            .filter(|(_, o)| o.provider.as_ref().is_none_or(|p| !p.required))
            .filter_map(|(name, o)| {
                let id = o.auth0_org.as_deref()?;
                (self.auth0_bound(Some(id)) == Some(name.as_str()))
                    .then(|| (name.clone(), id.to_string()))
            })
            .collect()
    }

    /// The orgs `user` asked to join and no admin has answered yet.
    pub fn pending_of(&self, user: &str) -> Vec<String> {
        let user = user_id(user);
        self.orgs
            .iter()
            .filter(|(_, o)| o.pending.contains_key(&user))
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// Whether `user` is a member the directory itself holds in `org`, and in `team` when one is given: one an
    /// invite, a sync or `add_member` made, never one only an email domain or a provider's group admits (that
    /// takes a sign-in proving the email or the group). Whom a recorder key may act for (`x-memstore-as`): it
    /// names people, and proves nothing about them.
    pub fn holds_member(&self, user: &str, org: &str, team: Option<&str>) -> bool {
        let user = user_id(user);
        let Some(o) = self.orgs.get(org) else {
            return false;
        };
        o.members.contains_key(&user)
            && !o.removed.contains(&user)
            && team.is_none_or(|t| o.teams.get(t).is_some_and(|m| m.contains(&user)))
    }

    pub fn is_admin(&self, user: &str, via: &SignIn, org: &str) -> bool {
        self.access(user, via).get(org).map(|a| a.role) == Some(Role::Admin)
    }

    /// Whether `user` is an admin of `org`'s team `team` (`set_team_admin`), signed in as themselves: a person, not a
    /// key, in the team now (however they are: by name, a group or a domain) and no viewer of the org. A team admin
    /// changes only the team's own context and decides its context proposals, and reads only its people's usage totals
    /// (`/browse {op: "team_usage", members_of}`); an org admin may do that anyway.
    pub fn is_team_admin(&self, user: &str, via: &SignIn, org: &str, team: &str) -> bool {
        if via.key.is_some() || !via.person {
            return false;
        }
        let Some(o) = self.orgs.get(org) else {
            return false;
        };
        if !o
            .team_admins
            .get(team)
            .is_some_and(|a| a.contains(&user_id(user)))
        {
            return false;
        }
        self.access(user, via)
            .get(org)
            .is_some_and(|a| a.role != Role::Viewer && a.teams.contains(team))
    }

    /// Whether `user` only reads `scope` ([`SignIn::read_only`]): its org holds them as a viewer, or it is a team
    /// they are not in, opened because their org's memory reads it ([`Directory::resolve_reading`]). Their own scope
    /// (`scope=mine`, no org's) too, when every org that holds them holds them as a viewer.
    pub fn reads_only(&self, user: &str, via: &SignIn, scope: &crate::Scope) -> bool {
        let access = self.access(user, via);
        match (scope, scope.org_name()) {
            (crate::Scope::Team(id), Some(org)) => {
                let team = id.split_once('/').map_or(id.as_str(), |(_, t)| t);
                access
                    .get(org)
                    .is_some_and(|a| a.role == Role::Viewer || !a.teams.contains(team))
            }
            (_, Some(org)) => access.get(org).is_some_and(|a| a.role == Role::Viewer),
            (_, None) => !access.is_empty() && access.values().all(|a| a.role == Role::Viewer),
        }
    }

    /// The memory a read route gives `user` for a selection: [`Directory::resolve`]'s, and also a team they are not
    /// in where their org's memory reads that team ([`Directory::reads`], the operator's setting): what they already
    /// find of it through the org they may open as the team's own page, read only ([`Directory::reads_only`]). Only
    /// for a person signed in: a key (an org's, or a server's file key, the operator's included) reads the scope it
    /// is for, and a team's memory stays its own otherwise.
    pub fn resolve_reading(
        &self,
        user: &str,
        via: &SignIn,
        org: Option<&str>,
        team: Option<&str>,
    ) -> Result<Scope> {
        let refused = match self.resolve(user, via, org, team) {
            Ok(s) => return Ok(s),
            Err(e) => e,
        };
        let Some(t) = team.filter(|_| via.person && via.key.is_none()) else {
            return Err(refused);
        };
        let Ok(org_scope) = self.resolve(user, via, org, None) else {
            return Err(refused);
        };
        let Some(name) = org_scope.org_name() else {
            return Err(refused);
        };
        match Scope::team(name, t) {
            Ok(s) if self.reads(&org_scope).contains(&s) => Ok(s),
            _ => Err(refused),
        }
    }

    /// The orgs `user` belongs to, with their role and teams there.
    pub fn memberships(&self, user: &str, via: &SignIn) -> Value {
        json!(self.access(user, via))
    }

    /// The memory `user` gets for a selection: the team's scope when `team` is given, else the org's.
    /// With no org named, the one org they belong to (several: they must choose). Refused unless they
    /// are a member of that org and, for a team, of that team: org admins included, since a team is
    /// isolated from the rest of its org. A service key that selects nothing gets its own scope; a
    /// team's key never gets its org's.
    pub fn resolve(
        &self,
        user: &str,
        via: &SignIn,
        org: Option<&str>,
        team: Option<&str>,
    ) -> Result<Scope> {
        if let Some(k) = via.directory_key() {
            anyhow::bail!(
                "{} is a directory key: it manages org {}'s members and teams through /admin, and reads no memory",
                k.user(),
                k.org
            );
        }
        // A keys-file key (bound to no org) reads its server's own scope: the directory gives it nothing.
        if !via.person
            && !via.auth0
            && via.key.is_none()
            && via.orgs.as_ref().is_some_and(|o| o.is_empty())
        {
            anyhow::bail!(
                "{user} signed in with a keys-file key, which reads this server's own scope only: an org's memory takes one of the org's keys (ampup-memory apikey create)"
            );
        }
        let (org, team) = match &via.key {
            Some(k) if org.is_none() && team.is_none() => (Some(k.org.as_str()), k.team.as_deref()),
            _ => (org, team),
        };
        let user = user_id(user);
        let access = self.access(&user, via);
        let org = match org {
            Some(o) => o.to_string(),
            None => match access.keys().collect::<Vec<_>>().as_slice() {
                [one] => (*one).clone(),
                [] => anyhow::bail!("{user} belongs to no org"),
                many => anyhow::bail!(
                    "{user} belongs to several orgs ({}): select one",
                    many.iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            },
        };
        let Some(a) = access.get(&org) else {
            if let Some(k) = &via.key
                && let Some(o) = self.orgs.get(&org)
                && let Some(held) = o.keys.get(&k.name).filter(|h| h.sha256 == k.sha256)
                && held.owner.is_some()
                && !Self::key_meets(o, held)
            {
                anyhow::bail!(
                    "personal key {} was made from a sign-in org {org} no longer takes: sign in to org {org} and make a new personal key",
                    k.name
                );
            }
            if let Some(o) = self.orgs.get(&org)
                && o.settings.signin_into_org()
                && via.key.is_none()
                && !self.vouched(&org, via)
            {
                // Told to its members only: anyone else learns no more than of an org that doesn't exist.
                anyhow::ensure!(
                    self.holds_member(&user, &org, None),
                    "{user} is not a member of org {org}"
                );
                let mfa = match o.settings.require_mfa == Some(true) {
                    true => " with a second factor",
                    false => "",
                };
                let sso = match o.settings.require_sso == Some(true) {
                    true => format!(", or ampup-memory join <server> --org {org} --sso"),
                    false => String::new(),
                };
                anyhow::bail!(
                    "org {org} takes only sign-ins into it{mfa}: sign in to org {org} (the console's sign-in for it{sso}); a service uses one of the org's keys"
                );
            }
            if via.auth0 && self.orgs.contains_key(&org) && !self.vouched(&org, via) {
                anyhow::bail!(
                    "this Auth0 sign-in is for {}, not org {org}'s: sign in through org {org}'s Auth0 organization",
                    via.auth0_org
                        .as_deref()
                        .map_or("no organization".to_string(), |o| format!(
                            "organization {o}"
                        ))
                );
            }
            if self.orgs.contains_key(&org) && !self.vouched(&org, via) && via.key.is_none() {
                anyhow::bail!(
                    "org {org} takes sign-ins through its own identity provider only: ampup-memory auth login (with org {org} selected); a service uses one of the org's keys (ampup-memory apikey create)"
                );
            }
            anyhow::bail!("{user} is not a member of org {org}");
        };
        match team {
            None => {
                if let Some(t) = via.key.as_ref().and_then(|k| k.team.as_ref()) {
                    anyhow::bail!("{user} reads team {org}/{t} only");
                }
                Scope::org(&org)
            }
            Some(t) => {
                anyhow::ensure!(
                    a.teams.contains(t),
                    "{user} is not a member of team {org}/{t}"
                );
                Scope::team(&org, t)
            }
        }
    }
}

/// Who asks for a change. `superuser`: reaches the catalog directly, or holds an admin API key.
#[derive(Clone, Debug, Default)]
pub struct Actor {
    pub user: String,
    pub superuser: bool,
    /// How they signed in (an org admin signed in through another org's provider is no admin here).
    pub via: SignIn,
    /// The catalog's owner, reaching it directly.
    pub owner: bool,
    /// sha256 (hex, lower-case) of every file key the actor's process holds: the server's keys file, or the
    /// catalog owner's (`AMPUP_MEMORY_API_KEYS`, with --direct). None of them may become a directory key.
    pub file_keys: BTreeSet<String>,
}

/// One member of an org as an IdP export lists them.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct SyncMember {
    pub user: String,
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub teams: Vec<String>,
}

/// The key an `org.settings` change's detail carries beside its settings when the context it sets is an approved
/// proposal (`"proposal"`); an admin's own edit carries none.
pub const CONTEXT_FROM: &str = "context_from";

/// A change someone asks for. One is made per request, so `SetSettings`' size beside the others costs nothing.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum Change {
    CreateOrg {
        org: String,
        /// Its first admin.
        admin: Option<String>,
        /// The Auth0 Organization (`org_…`) whose sign-ins count in it.
        #[serde(default)]
        auth0_org: Option<String>,
    },
    /// An org that is a workspace (`memstore workspace create`): an isolated, disposable memory.
    CreateWorkspace {
        org: String,
        #[serde(default)]
        spec: crate::workspace::Spec,
    },
    /// Delete an org and its memory for good (`memstore org delete`): `confirm` must repeat its name.
    DeleteOrg {
        org: String,
        #[serde(default)]
        confirm: Option<String>,
    },
    CreateTeam {
        org: String,
        team: String,
    },
    DeleteTeam {
        org: String,
        team: String,
    },
    AddMember {
        org: String,
        user: String,
        #[serde(default)]
        role: Role,
    },
    RemoveMember {
        org: String,
        user: String,
    },
    /// Add users to a team (and to its org as members, if they aren't yet).
    AddToTeam {
        org: String,
        team: String,
        users: Vec<String>,
    },
    /// Make a member of a team its admin, or no longer (`admin: false`): a team's admins change its own context and
    /// decide its context proposals. Only the org's admins make one.
    SetTeamAdmin {
        org: String,
        team: String,
        user: String,
        admin: bool,
    },
    RemoveFromTeam {
        org: String,
        team: String,
        users: Vec<String>,
    },
    /// Invite people: each becomes a member (an admin, if their role says so) and joins the teams listed
    /// with them. Unlike `Sync`, nobody is removed and teams must already exist (a typo isn't a new team).
    Invite {
        org: String,
        members: Vec<SyncMember>,
    },
    /// Ask to join the org, as the person making the change (`memstore join`, when the directory doesn't hold
    /// them there): the org's admins are told, and an invite (or `add_member`) lets the person in. Nobody asks
    /// for someone else, and a request grants nothing until an admin answers it.
    RequestJoin {
        org: String,
    },
    /// Turn away someone who asked to join: an admin's answer (an invite is the other).
    Decline {
        org: String,
        user: String,
    },
    /// Ask the org's admins to let in the caller's own password sign-in through the platform's Auth0 tenant,
    /// whose email the tenant hasn't verified: recorded (`signin_requests`), granting nothing until an admin
    /// approves it. Only a member of the org asks, through a sign-in for the org's own Auth0 Organization.
    #[serde(rename = "request_signin")]
    RequestSignIn {
        org: String,
    },
    /// Let in the Auth0 account a member's unverified sign-in asked for: that account signs in to this org
    /// as them from now on (and in no other org). An admin's answer.
    #[serde(rename = "approve_signin")]
    ApproveSignIn {
        org: String,
        user: String,
        /// The account the admin reviewed (the request's `sub`): approved only if it is still the one
        /// waiting. None approves whichever waits (a terminal, where the admin just listed it).
        #[serde(default)]
        sub: Option<String>,
    },
    /// Turn away a member's unverified sign-in: they may ask again after [`ASK_AGAIN_AFTER`].
    #[serde(rename = "decline_signin")]
    DeclineSignIn {
        org: String,
        user: String,
    },
    /// Set what the org wants from memory (`memstore org init`).
    SetProfile {
        org: String,
        profile: Profile,
    },
    /// Set what the org is shown as and the other names that select it (what it names; the rest stays as it
    /// was). A display name is its admins' to set; aliases take names from everyone's, so they are the operator's,
    /// as creating an org is. Its memory stays under its name either way.
    SetNames {
        org: String,
        /// Null removes it.
        #[serde(
            default,
            deserialize_with = "given",
            skip_serializing_if = "Option::is_none"
        )]
        display_name: Option<Option<String>>,
        /// All of them: an empty list removes every one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        aliases: Option<Vec<String>>,
    },
    /// Set how the org's memory runs, or one team's (what it names; the rest stays as it was).
    SetSettings {
        org: String,
        #[serde(default)]
        team: Option<String>,
        settings: Settings,
        /// Set by the engine alone, never by a caller: the context it sets is a proposal an admin approved
        /// (`decide_context`), which the change records (`context_from`) for the context's history.
        #[serde(skip)]
        from_proposal: bool,
    },
    /// Make the org's members, roles and teams what an IdP export says. Teams it names are created;
    /// members it doesn't list are removed, unless `keep_absent`.
    Sync {
        org: String,
        members: Vec<SyncMember>,
        #[serde(default)]
        keep_absent: bool,
    },
    /// Connect the org's own identity provider (replacing the one it had).
    SetProvider {
        org: String,
        provider: Provider,
    },
    /// Go back to the server's identity provider.
    RemoveProvider {
        org: String,
    },
    /// Bind the org to an Auth0 Organization (`org_…`), or unbind it (null): sign-ins through the
    /// platform's Auth0 tenant for that Organization count in this org. The operator's alone. The field
    /// must be there: a change that leaves it out is not taken for an unbind.
    SetAuth0Org {
        org: String,
        #[serde(deserialize_with = "present")]
        auth0_org: Option<String>,
    },
    /// Verified emails at `domain` join the org (and `team`) without an invite.
    AddDomain {
        org: String,
        domain: String,
        team: Option<String>,
    },
    RemoveDomain {
        org: String,
        domain: String,
    },
    /// People the org's provider puts in `group` are members of `team`, for as long as it does.
    MapGroup {
        org: String,
        group: String,
        team: String,
    },
    UnmapGroup {
        org: String,
        group: String,
        team: String,
    },
    /// A service account's key (`memstore apikey create`). The CLI makes the key and sends it once;
    /// it is hashed where it arrives, and only its sha256 is kept. A client never names a hash: it could
    /// name one it doesn't hold the key for (a keys file's), and so capture that key's requests.
    CreateKey {
        org: String,
        name: String,
        team: Option<String>,
        #[serde(default)]
        role: KeyRole,
        /// Seconds since the epoch.
        expires_at: Option<i64>,
        key: NewKey,
        /// An ingest key's source prefixes: it writes and retracts only sources starting with one of
        /// them (`email:`, `slack:acme:`). None: any source it may write.
        #[serde(default)]
        sources: Vec<String>,
        /// An ingest key's readers ([`ServiceKey::readers`]): who reads the traces it sends when an export names
        /// none, and the most an export may name (`group:support`, `user:amy@example.com`, `role:admin`; never `*`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        readers: Vec<String>,
        /// A personal key: the asker's own, acting as them ([`ServiceKey::owner`]). Any member signed in as
        /// a person makes one for themselves (never for anyone else, never with a key); it is a reader or
        /// writer of the whole org, or an ingest key that sends only their own traces to them alone, and expires
        /// within [`PERSONAL_KEY_MAX_SECS`].
        #[serde(default)]
        personal: bool,
        /// A held reader key ([`ServiceKey::held`]): a local server's, for an app whose writes wait for its
        /// person's approval.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        held: bool,
    },
    /// Set what an org is held to ([`crate::limits`]): a field left out stays as it is, and null removes that limit.
    /// The operator's alone (an admin key, an operator, a provisioner key), never the org's own admins.
    SetLimits {
        org: String,
        #[serde(
            default,
            deserialize_with = "given",
            skip_serializing_if = "Option::is_none"
        )]
        monthly_model_tokens: Option<Option<u64>>,
        #[serde(
            default,
            deserialize_with = "given",
            skip_serializing_if = "Option::is_none"
        )]
        max_episodes: Option<Option<u64>>,
        /// RFC 3339.
        #[serde(
            default,
            deserialize_with = "given",
            skip_serializing_if = "Option::is_none"
        )]
        expires_at: Option<Option<String>>,
    },
    /// Set an ingest key's source prefixes (an empty list: any source again). The list must be there: a
    /// change that leaves it out (or misspells it) is refused, never taken for "any source".
    SetKeySources {
        org: String,
        name: String,
        sources: Vec<String>,
    },
    RevokeKey {
        org: String,
        name: String,
    },
    /// Move a keys file's rows into the directory as the org's (or `team`'s) keys, each named after its
    /// row's id, with `role`. Only rows that map to no more than they hold are taken; one that doesn't is
    /// refused, and with it the whole import.
    ImportKeys {
        org: String,
        team: Option<String>,
        #[serde(default = "writer")]
        role: KeyRole,
        /// The rows, as the keys file holds them: through a server, the rows of its own file with these ids
        /// (it replaces them with its own); with --direct, the catalog owner's.
        #[serde(default)]
        keys: Vec<FileKey>,
    },
}

/// `, sending traces to a, b` for a key made with readers, else nothing.
fn readers_note(readers: &[String]) -> String {
    match readers.is_empty() {
        true => String::new(),
        false => format!(", sending traces to {}", readers.join(", ")),
    }
}

fn sources_note(sources: &[String]) -> String {
    match sources.is_empty() {
        true => String::new(),
        false => format!(", writing only sources under {}", sources.join(", ")),
    }
}

fn writer() -> KeyRole {
    KeyRole::Writer
}

/// A field that may be left out (None), given as null (`Some(None)`) or given a value.
fn given<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

/// A field that must be given, though it may be null.
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Option::deserialize(d)
}

/// An Auth0 Organization id as Auth0 makes them: `org_` and letters and digits.
pub fn valid_auth0_org(id: &str) -> bool {
    id.strip_prefix("org_").is_some_and(|r| {
        !r.is_empty() && r.len() <= 64 && r.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

impl Change {
    /// Whether an operator (`SignIn::operator`) or a super admin (`SignIn::super_admin`) may make this change in
    /// `dir`, as an admin key would: create an org, bind (or rebind) it to Auth0, set its admins and members, set any
    /// of its or its teams' settings (its models, training log and reads included), and make or revoke its `ingest` keys (the control plane's feed into a new org; an ingest key only writes). Nothing else an
    /// admin key may do (delete an org, its teams, other keys, providers, domains, profile, imports) is
    /// theirs directly, but an admin they make, themselves included, holds everything an org admin holds
    /// there: an ingest key reaches no further than that.
    pub fn operators(&self, dir: &Directory) -> bool {
        match self {
            Change::CreateOrg { .. }
            | Change::SetAuth0Org { .. }
            | Change::AddMember { .. }
            | Change::RemoveMember { .. }
            | Change::Invite { .. }
            | Change::Decline { .. }
            | Change::ApproveSignIn { .. }
            | Change::DeclineSignIn { .. }
            | Change::SetNames { .. }
            | Change::SetLimits { .. } => true,
            // Any of an org's or team's settings, as its admins set them: the platform's support tunes an org it is
            // helping (its advice, compiling, sharing, models, sign-ins) without making itself the org's admin.
            Change::SetSettings { .. } => true,
            Change::CreateKey { role, .. } => *role == KeyRole::Ingest,
            Change::RevokeKey { org, name } | Change::SetKeySources { org, name, .. } => dir
                .orgs
                .get(org)
                .and_then(|o| o.keys.get(name))
                .is_some_and(|k| k.role == KeyRole::Ingest),
            _ => false,
        }
    }

    pub fn org(&self) -> &str {
        match self {
            Change::CreateOrg { org, .. }
            | Change::CreateWorkspace { org, .. }
            | Change::DeleteOrg { org, .. }
            | Change::CreateTeam { org, .. }
            | Change::DeleteTeam { org, .. }
            | Change::AddMember { org, .. }
            | Change::RemoveMember { org, .. }
            | Change::AddToTeam { org, .. }
            | Change::SetTeamAdmin { org, .. }
            | Change::RemoveFromTeam { org, .. }
            | Change::Invite { org, .. }
            | Change::RequestJoin { org }
            | Change::Decline { org, .. }
            | Change::RequestSignIn { org }
            | Change::ApproveSignIn { org, .. }
            | Change::DeclineSignIn { org, .. }
            | Change::SetProfile { org, .. }
            | Change::SetNames { org, .. }
            | Change::SetSettings { org, .. }
            | Change::Sync { org, .. }
            | Change::SetProvider { org, .. }
            | Change::RemoveProvider { org }
            | Change::SetAuth0Org { org, .. }
            | Change::AddDomain { org, .. }
            | Change::RemoveDomain { org, .. }
            | Change::MapGroup { org, .. }
            | Change::UnmapGroup { org, .. }
            | Change::CreateKey { org, .. }
            | Change::RevokeKey { org, .. }
            | Change::SetKeySources { org, .. }
            | Change::SetLimits { org, .. }
            | Change::ImportKeys { org, .. } => org,
        }
    }
}

/// A new key, as the client made it: hashed where it arrives, never stored, logged or shown.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NewKey(pub String);

impl std::fmt::Debug for NewKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NewKey(..)")
    }
}

impl NewKey {
    /// The sha256 the directory keeps, hex.
    pub fn sha256(&self) -> String {
        crate::auth::hex(&<sha2::Sha256 as sha2::Digest>::digest(self.0.as_bytes()))
    }
}

/// Someone isn't added to an org, as their forget there isn't done ([`Org::forgetting`]).
#[derive(Debug)]
pub struct StillForgetting {
    pub org: String,
    pub user: String,
    /// When it began (µs).
    pub since: i64,
}

impl StillForgetting {
    /// Logs that someone wasn't added to `org`, and since when their forget there isn't done. Never who.
    pub fn log(org: &str, since: i64) {
        eprintln!(
            "org {org}: someone wasn't added, as their forget, begun {}, isn't done. If it isn't running, it is to be \
             run again",
            utc(since)
        );
    }
}

impl std::fmt::Display for StillForgetting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (org, user) = (&self.org, &self.user);
        write!(
            f,
            "{user} can be added to {org} once their forget there is done. It began {} and isn't. If it isn't running \
             any more, run it again, then add them",
            utc(self.since)
        )
    }
}

impl std::error::Error for StillForgetting {}

/// `at` (µs), as a refusal and the log say it.
fn utc(at: i64) -> String {
    chrono::DateTime::from_timestamp_micros(at).map_or(at.to_string(), |t| {
        t.format("%Y-%m-%d %H:%M UTC").to_string()
    })
}

/// A change refused to its caller: they may not make it, or the directory as it stands won't take it (an org
/// that exists already, a team that doesn't). Its message is shown to them; a server answers it 403.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

macro_rules! refuse {
    ($($t:tt)*) => { return Err(Refused(format!($($t)*)).into()) };
}

/// A request no one could make as it is: a value out of range, a name that can't be one, a field missing or of
/// the wrong type. Its message is shown to the caller, who fixes the request, not their rights; a server answers
/// it 400. Checked after who may ask, so a caller who may not still hears only that ([`Refused`]).
#[derive(Debug)]
pub struct Invalid(pub String);

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Invalid {}

/// A change not made because the catalog or the object store refused for load (a rate limit or spent quota, a
/// 503): nothing changed, and the same request can be made again after a wait. Its message is shown to the
/// caller; a server answers it 503 with `Retry-After`. Carried as the context of the upstream's error, so the
/// error's chain still says what the upstream answered (and when it asked to be called again).
#[derive(Debug)]
pub struct Busy(pub String);

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

macro_rules! invalid {
    ($($t:tt)*) => { return Err(Invalid(format!($($t)*)).into()) };
}

/// A setting's values in range, as `set_settings` and a platform's tenant template take them: source lists,
/// batch and run counts, and the named choices.
pub(crate) fn check_values(settings: &Settings) -> Result<()> {
    if let Some(c) = &settings.context
        && c.len() > MAX_CONTEXT
    {
        invalid!(
            "context is at most {MAX_CONTEXT} bytes of markdown, not {}: keep what a model needs to read the org's memory",
            c.len()
        );
    }
    if let Some(l) = &settings.lenses {
        let name_ok = |s: &str| {
            !s.is_empty()
                && s.len() <= 64
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        };
        // An empty list runs none, so it is taken whatever version it names: that is how a team's lenses are cleared.
        if !name_ok(&l.schema) || (l.version == 0 && !l.lenses.is_empty()) {
            invalid!(
                "lenses read with a builtin schema at a version: {{\"schema\": \"sales\", \"version\": 7, \"lenses\": [...]}}"
            );
        }
        // Lenses that could never run are refused here, not left to fail in the server's log each round. An empty
        // list runs none, so it is taken whatever it names: that is how a team's lenses are cleared.
        if !l.lenses.is_empty() {
            match crate::query::schema::builtin_at(&l.schema, l.version) {
                Ok(s) if s.extract.is_some() => {}
                Ok(_) => invalid!(
                    "built-in schema {} extracts nothing, so lenses can't read with it: use one of {}",
                    l.schema,
                    lens_schemas()
                        .iter()
                        .map(|(n, v)| format!("{n} (version {v})"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                Err(e) => invalid!(
                    "{e:#}: lenses read with one of {}",
                    lens_schemas()
                        .iter()
                        .map(|(n, v)| format!("{n} (version {v})"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            }
        }
        if l.lenses.len() > 20 {
            invalid!("a team has at most 20 lenses");
        }
        let mut ids = BTreeSet::new();
        for lens in &l.lenses {
            if !name_ok(&lens.id) || !ids.insert(lens.id.as_str()) {
                invalid!(
                    "invalid lens id {:?}: each a different id of letters, digits, _ and -",
                    lens.id
                );
            }
            if !name_ok(&lens.connector)
                || lens.name.len() > 200
                || lens.goals.len() > 4000
                || lens.filter.len() > 2000
                || lens.fact_types.len() > 50
            {
                invalid!("lens {}: too long, or no connector", lens.id);
            }
            if lens_prefixes(&lens.connector).is_none() {
                invalid!(
                    "lens {}: no connector {:?}: a lens reads one of {}",
                    lens.id,
                    lens.connector,
                    LENS_CONNECTORS.join(", ")
                );
            }
        }
    }
    if let Some(sources) = &settings.compile_sources {
        if sources.len() > 50 {
            invalid!("compile_sources names at most 50 source prefixes");
        }
        for p in sources {
            if p.trim().is_empty() || p.trim() != p || p.len() > 200 {
                invalid!(
                    "invalid compile source {p:?}: a source prefix (kb:, github:acme/) or * for every source"
                );
            }
        }
    }
    if let Some(sources) = &settings.compile_kind_sources {
        if sources.len() > 50 {
            invalid!("compile_kind_sources names at most 50 source prefixes");
        }
        for p in sources {
            if p.trim().is_empty() || p.trim() != p || p.len() > 200 || p == "*" {
                invalid!(
                    "invalid compile_kind_sources entry {p:?}: a source prefix (sentry:) that compile_kind is about; [] unsets it"
                );
            }
        }
    }
    if let Some(kinds) = &settings.compile_kinds {
        if kinds.values().map(Vec::len).sum::<usize>() > 50 {
            invalid!("compile_kinds names at most 50 source prefixes");
        }
        let mut named = BTreeSet::new();
        for (k, prefixes) in kinds {
            if k.is_empty() || !COMPILE_KINDS.contains(&k.as_str()) || prefixes.is_empty() {
                invalid!(
                    "invalid compile_kinds entry {k:?}: a kind (\"errors\", \"changes\", \"conversations\") and the source prefixes it is about; {{}} unsets it"
                );
            }
            for p in prefixes {
                if p.trim().is_empty() || p.trim() != p || p.len() > 200 || p == "*" {
                    invalid!(
                        "invalid compile_kinds prefix {p:?} for {k}: a source prefix (slack:) the kind is about"
                    );
                }
                if !named.insert(p.as_str()) {
                    invalid!("compile_kinds names {p:?} for more than one kind");
                }
            }
        }
    }
    if let Some(users) = &settings.advice_learn_exclude {
        if users.len() > 50 {
            invalid!("advice_learn_exclude names at most 50 accounts");
        }
        for u in users {
            if u.trim().is_empty() || u.trim() != u || u.len() > 254 {
                invalid!(
                    "invalid account {u:?} in advice_learn_exclude: a user id as its sign-in gives it (dev@example.com)"
                );
            }
        }
    }
    if settings
        .share_people
        .is_some_and(|n| n == 1 || n > MAX_SHARE_PEOPLE)
    {
        invalid!(
            "share_people is 2 to {MAX_SHARE_PEOPLE} people (0 unsets it): at 1, one person's memory would reach everyone"
        );
    }
    for (name, share) in [
        ("advice_holdout", settings.advice_holdout),
        ("handover_holdout", settings.handover_holdout),
    ] {
        if share.is_some_and(|h| !(0.0..=1.0).contains(&h)) {
            invalid!("{name} is a share of sessions, 0 to 1 (0 unsets it)");
        }
    }
    if settings
        .compile_batch
        .is_some_and(|n| n > MAX_COMPILE_BATCH)
    {
        invalid!("compile_batch is at most {MAX_COMPILE_BATCH} sources a round (0 unsets it)");
    }
    if let Some(PersonalRuns::Runs(n)) = settings.advice_personal_runs
        && n > MAX_PERSONAL_RUNS
    {
        invalid!(
            "advice_personal_runs is at most {MAX_PERSONAL_RUNS} rewarded runs (0 unsets it, \"off\" turns it off): it only lowers the bars a person's own advice waits for"
        );
    }
    if let Some(k) = &settings.advice_skills
        && !ADVICE_SKILLS.contains(&k.as_str())
    {
        invalid!(
            "invalid advice_skills {k:?}: \"fallback\" (compiled skills only where no kind of task learned from runs fits), \"together\" (both on one list), \"off\" (never a compiled skill), or \"\" to unset it"
        );
    }
    if let Some(k) = &settings.advice_merge
        && !ADVICE_MERGE.contains(&k.as_str())
    {
        invalid!(
            "invalid advice_merge {k:?}: \"conservative\" (only situations sure to be one task, never undone), \"aggressive\" (same intent or an overlapping lesson, each merge undoable with unmerge_advice), or \"\" to unset it"
        );
    }
    if let Some(k) = &settings.instructions
        && !INSTRUCTIONS.contains(&k.as_str())
    {
        invalid!(
            "invalid instructions {k:?}: \"default\" (the session's call order), \"purpose\" (what memory is for, no fixed procedure), or \"\" to unset it"
        );
    }
    if let Some(k) = &settings.compile_kind
        && !COMPILE_KINDS.contains(&k.as_str())
    {
        invalid!(
            "invalid compile_kind {k:?}: \"errors\" (the sources are error reports), \"changes\" (records of single changes: one skill per procedure they repeat), \"conversations\" (meetings, chat threads, email: one skill per procedure that recurs in them), or \"\" to unset it"
        );
    }
    Ok(())
}

/// Most readers an ingest key names.
pub const KEY_READERS_MAX: usize = 50;

/// An ingest key's readers, checked as `/ingest` checks an episode's: each a `user:`, `group:` or `role:` entry, never
/// everyone (`*`), and only on an ingest key, the one role that sends traces.
fn key_readers(role: KeyRole, readers: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = readers.iter().map(|r| r.trim().to_string()).collect();
    if out.is_empty() {
        return Ok(out);
    }
    if role != KeyRole::Ingest {
        invalid!(
            "readers say who reads what an ingest key sends: a {} key sends nothing",
            role.as_str()
        );
    }
    if out.len() > KEY_READERS_MAX {
        invalid!("a key names at most {KEY_READERS_MAX} readers");
    }
    for r in &out {
        if r == "*" {
            invalid!("a key's readers name who may read, never everyone (*)");
        }
        if let Err(e) = crate::validate_acl_entry(r) {
            invalid!("{e}");
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// A key's source prefixes as given, checked: an ingest key's only (they bound `/ingest` and `/retract`,
/// which no other key reaches), each non-empty and outside the server's own families, sorted, once each.
fn key_sources(role: KeyRole, sources: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = sources.iter().map(|s| s.trim().to_string()).collect();
    if out.is_empty() {
        return Ok(out);
    }
    if role != KeyRole::Ingest {
        invalid!(
            "source prefixes hold an ingest key to what it writes: a {} key writes no sources",
            role.as_str()
        );
    }
    if out.iter().any(|s| s.is_empty()) {
        invalid!("a source prefix is not empty (it would match every source)");
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Ready `change` for the directory, where the server (or the catalog's owner) holds `key`: a provider's
/// literal client secret is sealed with it, a sealed one must open with it; refused without a key.
pub fn seal_secrets(
    change: &mut Change,
    key: Option<&crate::auth::secret::SecretKey>,
) -> Result<()> {
    if let Change::SetProvider { provider, .. } = change
        && let Some(why) = client_type_problem(provider)
    {
        // Before sealing: a secret refused here is neither sealed nor looked up.
        return Err(Refused(why.into()).into());
    }
    if let Change::SetProvider { org, provider } = change
        && let Some(s) = &provider.client_secret
    {
        provider.client_secret = Some(crate::auth::secret::protect(org, s, key).map_err(Refused)?);
    }
    Ok(())
}

/// Whether a directory key `k` (signed in as `me`) may make `change`: in its own org only, and while the
/// directory still holds it, it adds members (never as admins, never demoting one), removes members (never
/// an admin), and creates, deletes and fills teams. Everything else is an admin's.
fn directory_key_may(
    dir: &Directory,
    me: &str,
    k: &crate::auth::OrgKey,
    change: &Change,
) -> Result<()> {
    let org_name = change.org();
    if org_name != k.org {
        refuse!(
            "{me} is a directory key of org {}: it may not change org {org_name}",
            k.org
        );
    }
    let live = dir.access(
        me,
        &SignIn {
            key: Some(k.clone()),
            ..Default::default()
        },
    );
    if k.team.is_some() || !live.contains_key(org_name) {
        refuse!("{me} is no longer a directory key of org {org_name}");
    }
    let org = dir.org(org_name)?;
    let admin = |u: &str| org.members.get(&user_id(u)) == Some(&Role::Admin);
    match change {
        Change::AddMember { user, role, .. } => {
            if *role != Role::Member {
                refuse!(
                    "{me} is a directory key: it adds members, never admins (an org admin makes admins)"
                );
            }
            if admin(user) {
                refuse!(
                    "{} is an admin of {org_name}: a directory key doesn't change an admin's role",
                    user_id(user)
                );
            }
        }
        Change::RemoveMember { user, .. } => {
            if admin(user) {
                refuse!(
                    "{} is an admin of {org_name}: a directory key doesn't remove admins (an org admin does)",
                    user_id(user)
                );
            }
        }
        Change::DeleteTeam { team, .. } => {
            // A team an admin set up (its keys, settings, the domains and IdP groups that fill it) goes with
            // its admin only: deleting it would take that config with it. Members alone don't hold it back.
            let mut held = vec![];
            let keys: Vec<&str> = org
                .keys
                .iter()
                .filter(|(_, k)| k.team.as_deref() == Some(team.as_str()))
                .map(|(n, _)| n.as_str())
                .collect();
            if !keys.is_empty() {
                held.push(format!("service keys ({})", keys.join(", ")));
            }
            if org.team_settings.get(team).is_some_and(|s| !s.is_empty()) {
                held.push("team settings".to_string());
            }
            let groups: Vec<&str> = org
                .groups
                .iter()
                .filter(|(_, t)| t.contains(team))
                .map(|(g, _)| g.as_str())
                .collect();
            if !groups.is_empty() {
                held.push(format!("IdP group mappings ({})", groups.join(", ")));
            }
            let domains: Vec<&str> = org
                .domains
                .iter()
                .filter(|(_, t)| t.as_deref() == Some(team.as_str()))
                .map(|(d, _)| d.as_str())
                .collect();
            if !domains.is_empty() {
                held.push(format!(
                    "domains that join people to it ({})",
                    domains.join(", ")
                ));
            }
            if !held.is_empty() {
                refuse!(
                    "team {org_name}/{team} holds {}, which an org admin set up: a directory key doesn't delete it (an org admin must)",
                    held.join(", ")
                );
            }
        }
        Change::AddToTeam { .. } | Change::RemoveFromTeam { .. } | Change::CreateTeam { .. } => {}
        _ => refuse!(
            "{me} is a directory key: it adds and removes members and manages teams only (add_member, remove_member, add_to_team, remove_from_team, create_team, delete_team); this change needs an org admin"
        ),
    }
    Ok(())
}

/// The events that make `change`, checked against `dir` and what `actor` may do. Nothing is written.
/// What a provisioner key ([`SignIn::provisioner`]) may change, and nothing else: create an org that doesn't exist
/// (its first admin a plain email), and in an org it created (`created_by`), bind it to its Auth0 Organization
/// while it is bound to none and make its ingest keys; set any org's limits; and let one person at a time into an
/// org that opens its members' traces (`open_traces`), as a plain member no admin removed: the sign-up service
/// checked them, and the operator opened that org for people to join. What it may then do is an admin key's, as planned below.
pub fn provisioner_may(dir: &Directory, key: &str, change: &Change) -> Result<()> {
    let org_name = change.org();
    if org_name == DEFAULT_ORG {
        refuse!("a provisioner key never reaches the default org");
    }
    let created = || -> Result<&Org> {
        match dir.orgs.get(org_name) {
            Some(o) if created_by(o, key) => Ok(o),
            Some(_) => refuse!(
                "a provisioner key may not change org {org_name}: it sets up only the orgs it created"
            ),
            None => refuse!("no org {org_name}"),
        }
    };
    match change {
        Change::CreateOrg { admin, .. } => {
            if dir.orgs.contains_key(org_name) || dir.purging.contains(org_name) {
                refuse!("org {org_name} already exists");
            }
            match admin {
                Some(a) if plain_email(a) => Ok(()),
                _ => invalid!("a provisioner key's org needs its first admin: an email (admin)"),
            }
        }
        Change::SetAuth0Org { auth0_org, .. } => {
            let org = created()?;
            if auth0_org.is_none() {
                refuse!(
                    "a provisioner key binds an org to an Auth0 organization, never unbinds one"
                );
            }
            if org.auth0_org.is_some() {
                refuse!(
                    "org {org_name} is bound to an Auth0 organization already: only the operator rebinds it"
                );
            }
            Ok(())
        }
        Change::CreateKey {
            role,
            team,
            personal,
            ..
        } => {
            created()?;
            if *role != KeyRole::Ingest || team.is_some() || *personal {
                refuse!(
                    "a provisioner key makes an org's ingest keys only (role ingest, for the whole org)"
                );
            }
            Ok(())
        }
        Change::SetLimits { .. } => match dir.orgs.contains_key(org_name) {
            true => Ok(()),
            false => refuse!("no org {org_name}"),
        },
        Change::Invite { members, .. } => {
            if !dir.opens_traces(org_name) {
                refuse!(
                    "a provisioner key lets people into an org that opens its traces (open_traces) only, and {org_name:?} is not one"
                );
            }
            let [m] = members.as_slice() else {
                refuse!("a provisioner key lets in one person at a time");
            };
            let u = user_id(&m.user);
            if m.role != Role::Member || !m.teams.is_empty() || !plain_email(&u) {
                refuse!(
                    "a provisioner key lets a person in by a plain email, as a member of no team"
                );
            }
            // An admin's removal stands: only an admin's own invite undoes it.
            if dir
                .orgs
                .get(org_name)
                .is_some_and(|o| o.removed.contains(&u))
            {
                refuse!("an admin removed {u} from {org_name}: only its admins let them back in");
            }
            Ok(())
        }
        _ => refuse!(
            "a provisioner key creates orgs, sets up those it created, sets orgs' limits, and lets members into an org that opens its traces: it may not {}",
            serde_json::to_value(change)
                .ok()
                .and_then(|v| v["op"].as_str().map(String::from))
                .unwrap_or_default()
        ),
    }
}

/// What a provisioner key's org says made it (`Org::created_by`).
pub const PROVISIONER: &str = "provisioner";

/// What an org a provisioner key created records of it (`created_by`): `provisioner:` and the key's keys-file id, so
/// a sign-up service's key sets up only its own orgs, never another provisioner key's.
pub fn provisioner_mark(key: &str) -> String {
    format!("{PROVISIONER}:{key}")
}

/// Whether provisioner key `key` created `org`.
pub fn created_by(org: &Org, key: &str) -> bool {
    org.created_by.as_deref() == Some(provisioner_mark(key).as_str())
}

pub fn plan(dir: &Directory, actor: &Actor, change: &Change) -> Result<Vec<Event>> {
    let mut out = plan_change(dir, actor, change)?;
    out.extend(import_revokes(dir, &actor.user, &out));
    Ok(out)
}

/// The `key.revoke`s that go with `events`: a file key imported in someone's name reads no more than they do,
/// so taking them out of an org (`member.remove`) revokes every key imported in their name there, and out of a
/// team (`team.remove`), those of that team. In the same commit as the removal, so no server ever sees them
/// gone and the key still there.
pub fn import_revokes(dir: &Directory, me: &str, events: &[Event]) -> Vec<Event> {
    let mut gone: BTreeSet<(&str, &str)> = BTreeSet::new();
    let mut out = vec![];
    for e in events {
        let Some(org) = dir.orgs.get(&e.org) else {
            continue;
        };
        let Some(user) = e.user.as_deref().map(user_id) else {
            continue;
        };
        let team = match e.op.as_str() {
            "member.remove" => None,
            "team.remove" => match e.team.as_deref() {
                Some(t) => Some(t),
                None => continue,
            },
            _ => continue,
        };
        for (name, k) in &org.keys {
            // A personal key reads the whole org as its member, so leaving a team leaves it: the org's
            // removal alone revokes it.
            let theirs = (k.imported_user.as_deref() == Some(user.as_str())
                && team.is_none_or(|t| k.team.as_deref() == Some(t)))
                || (team.is_none() && k.owner.as_deref() == Some(user.as_str()));
            let revoked = events.iter().any(|r| {
                r.op == "key.revoke" && r.org == e.org && r.detail.as_deref() == Some(name)
            });
            if theirs && !revoked && gone.insert((e.org.as_str(), name.as_str())) {
                out.push(Event::new(me, "key.revoke", &e.org).detail(name));
            }
        }
    }
    out
}

fn plan_change(dir: &Directory, actor: &Actor, change: &Change) -> Result<Vec<Event>> {
    let org_name = change.org();
    if check_name("org", org_name).is_err() {
        invalid!(
            "invalid org name {org_name:?}: use lower-case letters, digits and single underscores"
        );
    }
    let me = actor.user.as_str();
    // A provisioner key makes the changes that are its own (and none other) as an admin key would.
    if let Some(key) = &actor.via.provisioner {
        provisioner_may(dir, key, change)?;
    }
    // A platform key deletes its own tenants' orgs, and makes no other change through here.
    if let Some(p) = &actor.via.platform {
        crate::people::tenants::platform_may(dir, p, change)?;
    }
    // An operator, or a super admin (`AMPUP_MEMORY_SUPER_ADMINS`, their own sign-in), makes the changes that are an
    // operator's as an admin key would, and no other.
    let superuser = actor.superuser
        || ((actor.via.operator || (actor.via.super_admin && actor.via.key.is_none()))
            && change.operators(dir))
        || actor.via.provisioner.is_some()
        || actor.via.platform.is_some();
    // Creating and deleting orgs is the catalog owner's; the rest is the org's admins'.
    // A file key is the operator's to import, never an org admin's: the rows are the keys file's own, as the
    // server holding it reads them (`directory_change` takes them from its file by id), or the catalog owner's.
    if matches!(change, Change::ImportKeys { .. }) && !actor.superuser {
        refuse!(
            "{me} may not import file keys: only the operator (an admin key, or the catalog's owner with --direct) may"
        );
    }
    // Binding an org to Auth0 decides who signs in to it, and its limits what it may use: never its own admins'
    // to choose.
    let owner_only = matches!(
        change,
        Change::CreateOrg { .. }
            | Change::CreateWorkspace { .. }
            | Change::DeleteOrg { .. }
            | Change::SetAuth0Org { .. }
            | Change::SetLimits { .. }
            | Change::SetNames {
                aliases: Some(_),
                ..
            }
    );
    let imports = matches!(change, Change::ImportKeys { .. });
    // Asking to join is the asker's own: checked below, where the org is known.
    let asks = matches!(
        change,
        Change::RequestJoin { .. } | Change::RequestSignIn { .. }
    );
    // A member's own personal key: theirs to make and revoke, signed in as themselves through a sign-in that
    // counts in this org (`access` applies [`Directory::vouched`]: another org's own provider could name
    // anyone's email), never with a key, and only while the directory holds them there.
    let own_key = actor.via.person
        && actor.via.key.is_none()
        && dir.access(me, &actor.via).contains_key(org_name)
        && dir.holds_member(me, org_name, None)
        && match change {
            Change::CreateKey { personal, .. } => *personal,
            Change::RevokeKey { org, name } => dir
                .orgs
                .get(org)
                .and_then(|o| o.keys.get(name))
                .and_then(|k| k.owner.as_deref())
                .is_some_and(|o| o == user_id(me)),
            _ => false,
        };
    if let Some(k) = actor.via.directory_key() {
        // A directory key (a SCIM bridge's) manages its own org's people, never an admin, and nothing else.
        directory_key_may(dir, me, k, change)?;
    } else if !superuser
        && !imports
        && !asks
        && !own_key
        && !team_context(dir, actor, change)
        && (owner_only || !dir.is_admin(me, &actor.via, org_name))
    {
        refuse!(
            "{me} may not change org {org_name}{}",
            if owner_only {
                " (creating and deleting orgs, binding them to Auth0, setting their limits and giving them aliases needs the catalog owner or an admin key)"
            } else {
                " (only its admins may)"
            }
        );
    }
    let ev = |op: &str| Event::new(me, op, org_name);
    if let Change::CreateWorkspace { spec, .. } = change {
        if dir.orgs.contains_key(org_name) {
            refuse!("org {org_name} already exists");
        }
        if let Some(other) = dir.org_named(org_name) {
            refuse!("{org_name} is org {other}'s alias");
        }
        if dir.purging.contains(org_name) {
            refuse!(
                "{org_name} was deleted and its memory isn't purged yet: finish that first (ampup-memory workspace delete {org_name} --confirm {org_name})"
            );
        }
        return Ok(vec![
            ev("org.create"),
            ev("workspace.set").detail(&serde_json::to_string(spec)?),
        ]);
    }
    // One Auth0 Organization is one org's: its sign-ins must name one org.
    let auth0_free = |id: &str| -> Result<()> {
        if !valid_auth0_org(id) {
            invalid!("{id:?} is not an Auth0 organization id (org_ and letters and digits)");
        }
        if let Some((other, _)) = dir
            .orgs
            .iter()
            .find(|(n, o)| *n != org_name && o.auth0_org.as_deref() == Some(id))
        {
            refuse!("Auth0 organization {id} is already org {other}'s");
        }
        Ok(())
    };
    if let Change::CreateOrg {
        admin, auth0_org, ..
    } = change
    {
        if dir.orgs.contains_key(org_name) {
            refuse!("org {org_name} already exists");
        }
        if let Some(other) = dir.org_named(org_name) {
            refuse!("{org_name} is org {other}'s alias");
        }
        // Its old memory may still be in the catalog: a new org of that name must never read it.
        if dir.purging.contains(org_name) {
            refuse!(
                "org {org_name} was deleted and its memory isn't purged yet: finish that first (ampup-memory org delete {org_name} --confirm {org_name})"
            );
        }
        // A provisioner key's org says so: the key goes on setting it up (`provisioner_may`).
        let mut out = vec![match &actor.via.provisioner {
            Some(key) => {
                ev("org.create").detail(&json!({"created_by": provisioner_mark(key)}).to_string())
            }
            None => ev("org.create"),
        }];
        if let Some(id) = auth0_org {
            auth0_free(id)?;
            out.push(ev("org.auth0").detail(id));
        }
        if let Some(a) = admin {
            out.push(ev("member.add").user(&user_id(a)).role(Role::Admin));
        }
        // A new org's people get their own advice soon ([`NEW_ORG_PERSONAL_RUNS`]): set as its own setting, so its
        // admins see it and may change it, and orgs made before keep theirs.
        let starts = Settings {
            advice_personal_runs: Some(PersonalRuns::Runs(NEW_ORG_PERSONAL_RUNS)),
            ..Default::default()
        };
        out.push(ev("org.settings").detail(&serde_json::to_string(&starts)?));
        return Ok(out);
    }
    if let Change::DeleteOrg { confirm, .. } = change {
        if org_name == DEFAULT_ORG {
            refuse!("the default org can't be deleted");
        }
        if confirm.as_deref() != Some(org_name) {
            invalid!(
                "deleting org {org_name} deletes its memory for good: repeat its name to confirm (--confirm {org_name})"
            );
        }
        // Deleted already, its memory not yet purged (a delete that stopped halfway): nothing more to
        // write here; `apply` finishes the purge.
        if !dir.orgs.contains_key(org_name) && dir.purging.contains(org_name) {
            return Ok(vec![]);
        }
        // Purged, its name not taken since: deleted again, for what was written to it as it was. The name is taken by
        // nobody until that is done.
        if !dir.orgs.contains_key(org_name) && dir.purged.contains(org_name) {
            return Ok(vec![org_delete(me, org_name)]);
        }
    }
    // Anyone signed in may ask to join. An org that isn't there and one nobody joins (a workspace) get one
    // answer: that a name is taken is told (as `/.well-known/oauth-protected-resource?org=` tells it), what
    // kind of org holds it is not.
    if asks && !dir.org(org_name).is_ok_and(|o| o.workspace.is_none()) {
        refuse!("can't ask to join {org_name}: no such org, or one nobody joins");
    }
    let Ok(org) = dir.org(org_name) else {
        refuse!("no org {org_name}");
    };
    let team_ok = |t: &str| -> Result<()> {
        if check_name("team", t).is_err() {
            invalid!(
                "invalid team name {t:?}: use lower-case letters, digits and single underscores"
            );
        }
        Ok(())
    };
    let has_team = |t: &str| -> Result<()> {
        if !org.teams.contains_key(t) {
            refuse!("no team {org_name}/{t}");
        }
        Ok(())
    };
    // Someone is added again only once their forget is done.
    let not_forgetting = |user: &str| -> Result<()> {
        match org.forgetting(user) {
            Some(since) => Err(StillForgetting {
                org: org_name.into(),
                user: user.into(),
                since,
            }
            .into()),
            None => Ok(()),
        }
    };
    // An org admin can't take away their own admin role: someone must be left to manage the org.
    let keeps_me = |gone: bool| -> Result<()> {
        if gone && !superuser {
            refuse!("{me} can't remove their own admin role from {org_name}");
        }
        Ok(())
    };
    Ok(match change {
        Change::CreateOrg { .. } | Change::CreateWorkspace { .. } => unreachable!(),
        Change::DeleteOrg { .. } => vec![org_delete(me, org_name)],
        Change::CreateTeam { team, .. } => {
            team_ok(team)?;
            if org.teams.contains_key(team) {
                refuse!("team {org_name}/{team} already exists");
            }
            if org.purge_of(team).is_some() {
                return Err(crate::team_purge::still_purging(org_name, team));
            }
            vec![ev("team.create").team(team)]
        }
        Change::DeleteTeam { team, .. } => {
            has_team(team)?;
            vec![ev("team.delete").team(team)]
        }
        Change::AddMember { user, role, .. } => {
            let u = user_id(user);
            keeps_me(u == user_id(me) && *role != Role::Admin)?;
            not_forgetting(&u)?;
            vec![ev("member.add").user(&u).role(*role)]
        }
        Change::RemoveMember { user, .. } => {
            let u = user_id(user);
            // Someone a domain or a group brings in is removed too: neither brings them back.
            let joins = domain_of(&u).is_some_and(|d| org.domains.contains_key(d))
                || !org.groups.is_empty();
            if !org.members.contains_key(&u) && !joins {
                refuse!("{u} is not a member of {org_name}");
            }
            keeps_me(u == user_id(me))?;
            vec![ev("member.remove").user(&u)]
        }
        Change::AddToTeam { team, users, .. } => {
            has_team(team)?;
            let mut out = vec![];
            for u in users.iter().map(|u| user_id(u)) {
                if !org.members.contains_key(&u) {
                    not_forgetting(&u)?;
                    out.push(ev("member.add").user(&u).role(Role::Member));
                }
                out.push(ev("team.add").team(team).user(&u));
            }
            out
        }
        Change::SetTeamAdmin {
            team, user, admin, ..
        } => {
            has_team(team)?;
            let u = user_id(user);
            if !org.teams.get(team.as_str()).is_some_and(|m| m.contains(&u)) {
                invalid!("{u} is not in team {org_name}/{team}: add them to it first");
            }
            let role = if *admin { Role::Admin } else { Role::Member };
            vec![ev("team.add").team(team).user(&u).role(role)]
        }
        Change::RemoveFromTeam { team, users, .. } => {
            has_team(team)?;
            users
                .iter()
                .map(|u| ev("team.remove").team(team).user(&user_id(u)))
                .collect()
        }
        Change::RequestJoin { .. } => {
            // A person an identity provider knows, by a verified email: what an invite then names. A key or
            // an app's token asks for nobody, and the operator joins as an admin would add them.
            if !actor.via.person || actor.via.key.is_some() {
                refuse!(
                    "{me} is not a person signed in through an identity provider: only a person asks to join an org"
                );
            }
            if !actor.via.verified_email {
                refuse!(
                    "{me}'s email isn't verified by their identity provider: verify it, then ask again"
                );
            }
            // Through the server's own provider or the platform's Auth0 tenant only: an org's own provider is
            // its admins', and asserts whatever email it likes (as `AddDomain` and `scope=mine` hold too).
            if !(actor.via.orgs.is_none() || actor.via.auth0) {
                refuse!(
                    "{me} signed in through an org's own identity provider, which vouches for them in that org only: ask to join through the server's sign-in"
                );
            }
            let u = user_id(me);
            // A plain address: it is quoted to admins as a command to run, and shown on the approval page.
            if !plain_email(&u) {
                invalid!("{u:?} is not a plain email address (letters, digits, . _ + - @)");
            }
            if org.members.contains_key(&u) {
                refuse!("{u} is a member of {org_name} already");
            }
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_micros() as i64)
                .unwrap_or(0);
            if org
                .declined
                .get(&u)
                .is_some_and(|at| now - at < ASK_AGAIN_AFTER)
            {
                refuse!(
                    "an admin of {org_name} turned {u}'s request down today: ask again tomorrow"
                );
            }
            if !org.pending.contains_key(&u) && org.pending.len() >= MAX_PENDING {
                refuse!(
                    "{MAX_PENDING} people are waiting to join {org_name} already: ask again once its admins have answered them"
                );
            }
            // Asked already: nothing more to write (the admins were told).
            if org.pending.contains_key(&u) {
                vec![]
            } else {
                vec![ev("member.request").user(&u)]
            }
        }
        Change::Decline { user, .. } => {
            let u = user_id(user);
            if !org.pending.contains_key(&u) {
                refuse!("{u} hasn't asked to join {org_name}");
            }
            vec![ev("member.decline").user(&u)]
        }
        Change::RequestSignIn { .. } => {
            // The caller's own: a password account the platform's Auth0 tenant signed in, for this org's own
            // Organization, under an email it hasn't verified.
            let Some(sub) = actor.via.unverified.as_deref().filter(|_| {
                actor.via.person
                    && actor.via.key.is_none()
                    && actor.via.auth0
                    && !actor.via.operator
            }) else {
                refuse!(
                    "{me} didn't sign in with an unverified password account: there is nothing for {org_name}'s admins to approve"
                );
            };
            if dir.auth0_bound(actor.via.auth0_org.as_deref()) != Some(org_name) {
                refuse!(
                    "{me} signed in for another org: ask {org_name}'s admins through {org_name}'s own sign-in"
                );
            }
            let u = user_id(me);
            if !plain_email(&u) {
                invalid!("{u:?} is not a plain email address (letters, digits, . _ + - @)");
            }
            // Only the org's own people: anyone else asks to join, which needs a verified email.
            if !org.members.contains_key(&u) || org.removed.contains(&u) {
                refuse!("{u} is not a member of {org_name}: an admin adds them first");
            }
            if org.signin_approved.get(&u).map(String::as_str) == Some(sub) {
                refuse!("{u}'s sign-in is approved in {org_name} already");
            }
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_micros() as i64)
                .unwrap_or(0);
            if org
                .signin_declined
                .get(&u)
                .is_some_and(|at| now - at < ASK_AGAIN_AFTER)
            {
                refuse!(
                    "an admin of {org_name} turned {u}'s sign-in down today: verify your email, or ask again tomorrow"
                );
            }
            match org.signin_requests.get(&u) {
                // Asked already, by this account: the admins were told.
                Some(r) if r.sub == sub => vec![],
                // Another account under this email waits: never swapped for it under an admin's eyes.
                Some(_) => refuse!(
                    "another account's sign-in as {u} waits for {org_name}'s admins: they answer that one first"
                ),
                _ if org.signin_requests.len() >= MAX_PENDING => refuse!(
                    "{MAX_PENDING} sign-ins wait for {org_name}'s admins already: ask again once they have answered them"
                ),
                _ => vec![ev("signin.request").user(&u).detail(sub).new_op()],
            }
        }
        Change::ApproveSignIn { user, sub, .. } => {
            let u = user_id(user);
            let Some(r) = org.signin_requests.get(&u) else {
                refuse!("{u} has no sign-in waiting in {org_name}");
            };
            if sub.as_ref().is_some_and(|s| *s != r.sub) {
                refuse!(
                    "{u}'s waiting sign-in is another account's than the one reviewed: look again"
                );
            }
            if !org.members.contains_key(&u) {
                refuse!("{u} is not a member of {org_name}");
            }
            vec![ev("signin.approve").user(&u).detail(&r.sub).new_op()]
        }
        Change::DeclineSignIn { user, .. } => {
            let u = user_id(user);
            if !org.signin_requests.contains_key(&u) {
                refuse!("{u} has no sign-in waiting in {org_name}");
            }
            vec![ev("signin.decline").user(&u).new_op()]
        }
        Change::Invite { members, .. } => {
            let mut out = vec![];
            for m in members {
                let u = user_id(&m.user);
                if !u.contains('@') || u.starts_with('@') || u.ends_with('@') {
                    invalid!("{u:?} is not an email address");
                }
                for t in &m.teams {
                    has_team(t)?;
                }
                // An invite never demotes: an admin invited again as a member stays an admin, a member invited
                // again as a viewer stays a member.
                match org.members.get(&u) {
                    None => {
                        not_forgetting(&u)?;
                        out.push(ev("member.add").user(&u).role(m.role))
                    }
                    Some(r) if m.role.rank() > r.rank() => {
                        out.push(ev("member.add").user(&u).role(m.role))
                    }
                    _ => {}
                }
                for t in &m.teams {
                    if !org.teams.get(t).is_some_and(|h| h.contains(&u)) {
                        out.push(ev("team.add").team(t).user(&u));
                    }
                }
            }
            out
        }
        Change::SetProfile { profile, .. } => {
            let mut e = ev("org.profile");
            e.detail = Some(serde_json::to_string(profile)?);
            vec![e]
        }
        Change::SetNames {
            display_name,
            aliases,
            ..
        } => {
            let mut n = Names {
                display_name: org.display_name.clone(),
                aliases: org.aliases.clone(),
            };
            if let Some(d) = display_name {
                n.display_name = match d.as_deref().map(str::trim) {
                    None | Some("") => None,
                    Some(d) if d.chars().count() > MAX_DISPLAY_NAME => {
                        invalid!("a display name is at most {MAX_DISPLAY_NAME} characters")
                    }
                    Some(d) if d.chars().any(char::is_control) => {
                        invalid!("a display name is one line of text, with no control characters")
                    }
                    Some(d) => Some(d.to_string()),
                };
            }
            if let Some(a) = aliases {
                let a: BTreeSet<String> = a.iter().map(|x| x.trim().to_string()).collect();
                if a.len() > MAX_ALIASES {
                    invalid!("an org has at most {MAX_ALIASES} aliases");
                }
                for x in &a {
                    if check_name("org", x).is_err() {
                        invalid!(
                            "invalid alias {x:?}: an alias is an org name (lower-case letters, digits and single underscores)"
                        );
                    }
                    if x == org_name {
                        invalid!("{x} is the org's own name, not an alias");
                    }
                    if let Some(other) = dir.org_named(x).filter(|o| *o != org_name) {
                        refuse!("{x} is taken: it selects org {other}");
                    }
                    // Its old memory is still in the catalog, and the name will be free once it is purged.
                    if dir.purging.contains(x) {
                        refuse!(
                            "{x} was an org whose memory isn't purged yet: it can't be an alias"
                        );
                    }
                }
                n.aliases = a;
            }
            if n.display_name == org.display_name && n.aliases == org.aliases {
                vec![]
            } else {
                // As an org-wide settings change ([`names_in`]), written at version 1.
                vec![ev("org.settings").detail(&json!({NAMES_KEY: n}).to_string())]
            }
        }
        Change::SetSettings {
            team,
            settings,
            from_proposal,
            ..
        } => {
            // Lenses given no version keep the one the team's lenses are pinned to (the same schema's), so saving
            // them again never moves their read key; a team's first are pinned to their schema's version now.
            let held = team
                .as_deref()
                .and_then(|t| org.team_settings.get(t))
                .and_then(|s| s.lenses.as_ref());
            let pinned = settings
                .lenses
                .as_ref()
                .and_then(|l| l.pinned(held))
                .map(|l| Settings {
                    lenses: Some(l),
                    ..settings.clone()
                });
            let settings = pinned.as_ref().unwrap_or(settings);
            if team.is_some() && settings.activity.is_some() {
                invalid!("activity is the org's setting, not a team's: set it without a team");
            }
            if team.is_some() && settings.local_usage.is_some() {
                invalid!("local_usage is the org's setting, not a team's: set it without a team");
            }
            if team.is_some() && settings.open_traces.is_some() {
                invalid!("open_traces is the org's setting, not a team's: set it without a team");
            }
            if team.is_some() && settings.session_branches.is_some() {
                invalid!(
                    "session_branches is the org's setting, not a team's: set it without a team"
                );
            }
            if team.is_some() && settings.member_decisions.is_some() {
                invalid!(
                    "member_decisions is the org's setting, not a team's: set it without a team"
                );
            }
            if team.is_some() && settings.auto_review.is_some() {
                invalid!("auto_review is the org's setting, not a team's: set it without a team");
            }
            if team.is_some() && settings.skill_review.is_some() {
                invalid!("skill_review is the org's setting, not a team's: set it without a team");
            }
            if team.is_some() && settings.transcripts_admins.is_some() {
                invalid!(
                    "transcripts_admins is the org's setting, not a team's: set it without a team"
                );
            }
            if team.is_some() && settings.notes_admins.is_some() {
                invalid!("notes_admins is the org's setting, not a team's: set it without a team");
            }
            if team.is_some() && settings.digest.is_some() {
                invalid!("digest is the org's setting, not a team's: set it without a team");
            }
            if team.is_some() && settings.share_facts.is_some() {
                invalid!("share_facts is the org's setting, not a team's: set it without a team");
            }
            if team.is_none() && settings.lenses.is_some() {
                invalid!("lenses are a team's setting: set them with a team");
            }
            let sets_signin = settings.require_mfa.is_some() || settings.require_sso.is_some();
            if team.is_some() && sets_signin {
                invalid!(
                    "require_mfa and require_sso are the org's settings, not a team's: set them without a team"
                );
            }
            // Only a sign-in into the org would count there: an org with no way in of its own would let no one in.
            if (settings.require_mfa == Some(true) || settings.require_sso == Some(true))
                && org.auth0_org.is_none()
                && org.provider.is_none()
            {
                invalid!(
                    "org {org_name} has no sign-in of its own (an Auth0 organization or its own provider): requiring sign-ins into it would let no one in"
                );
            }
            if settings.is_empty() {
                invalid!(
                    "settings names nothing to set (settings: {{\"compile\": true|false, \"compile_sources\": [\"<source prefix>\" | \"*\"], \"compile_batch\": <sources>, \"compile_kind\": \"errors\"|\"changes\"|\"conversations\", \"compile_kind_sources\": [\"<source prefix>\"], \"compile_kinds\": {{\"<kind>\": [\"<source prefix>\"]}}, \"advice\": true|false, \"advice_procedures\": true|false, \"advice_evidence\": <people>, \"advice_learn_people\": <people>, \"advice_personal_runs\": <runs>|\"off\", \"advice_learn_exclude\": [\"<user id>\"], \"share_people\": <people>, \"advice_holdout\": <0 to 1>, \"handover_holdout\": <0 to 1>, \"share_facts\": true|false, \"advice_skills\": \"fallback\"|\"together\"|\"off\", \"error_leads\": true|false, \"extract\": true|false, \"train_log\": true|false, \"advice_traces\": true|false, \"classic_ranking\": true|false, \"graph_ranking\": true|false, \"purge\": true|false, \"activity\": true|false, \"local_usage\": true|false, \"open_traces\": true|false, \"session_branches\": true|false, \"auto_review\": true|false, \"member_decisions\": true|false, \"skill_review\": true|false, \"schema_growth\": true|false, \"pii\": true|false, \"digest\": true|false, \"require_mfa\": true|false, \"require_sso\": true|false, \"freshness\": true|false, \"conflicts\": true|false, \"advice_curation\": true|false, \"advice_merge\": \"conservative\"|\"aggressive\", \"advice_automated\": true|false, \"advice_eval\": true|false, \"profile\": true|false, \"instructions\": \"default\"|\"purpose\", \"transcripts\": true|false, \"transcripts_admins\": true|false, \"notes_admins\": true|false, \"prune\": true|false, \"fact_checks\": true|false, \"notes_decide\": true|false, \"reads\": [\"team:<org>/<team>\"], \"lenses\": {{\"schema\": \"<built-in>\", \"version\": <n>, \"lenses\": [{{\"id\", \"name\", \"connector\", \"goals\", \"factTypes\", \"filter\"}}]}}, \"extract_model\" | \"compile_model\" | \"aip_model\" | \"advice_model\" | \"advice_route_model\" | \"judge_model\": \"<model>\", \"context\": \"<markdown>\"}})"
                );
            }
            check_values(settings)?;
            // A model spends the platform's model budget: the operator's to choose, never an org admin's.
            if settings.sets_models() && !superuser {
                refuse!(
                    "{me} may not set org {org_name}'s models: they spend the platform's model budget, so only the operator (an admin key or an operator sign-in) may"
                );
            }
            // The log keeps the text of the org's memory whole, to train on: the operator's to turn on.
            if settings.train_log.is_some() && !superuser {
                refuse!(
                    "{me} may not set org {org_name}'s training log: it keeps the org's model calls whole, so only the operator (an admin key or an operator sign-in) may"
                );
            }
            // The uploads keep sessions' tool calls and results, more than memstore keeps otherwise: the operator's.
            if settings.advice_traces.is_some() && !superuser {
                refuse!(
                    "{me} may not set org {org_name}'s advice traces: they keep sessions' tool calls and results, so only the operator (an admin key or an operator sign-in) may"
                );
            }
            // It shows every member what each person keeps to themselves and their admins: the operator's to turn on.
            // Turning it off only narrows who reads, so the org's admins may.
            if settings.open_traces == Some(true) && !superuser {
                refuse!(
                    "{me} may not open org {org_name}'s traces to its members: it shows everyone each person's whole sessions, so only the operator (an admin key or an operator sign-in) may"
                );
            }
            // Which other scopes a scope's readers search decides who reads what: the operator's to set, and only
            // within the org (one org, so one cell: `cell::of_org`). One exception, the org's admins': a team of
            // theirs may read the org's own memory, which every member of the team reads already as the org's
            // member (its team-pinned keys and connections then read it too), or stop reading it.
            if let Some(reads) = &settings.reads {
                let org_scope = crate::Scope::org(org_name)?;
                let org_only = team.is_some()
                    && reads
                        .iter()
                        .all(|r| crate::Scope::parse(r).is_ok_and(|s| s == org_scope));
                if !superuser && !org_only {
                    refuse!(
                        "{me} may not set which scopes org {org_name}'s readers also search: it decides who reads what, so only the operator (an admin key or an operator sign-in) may"
                    );
                }
                if reads.len() > MAX_READS {
                    invalid!("reads names at most {MAX_READS} scopes");
                }
                let own = match team {
                    Some(t) => crate::Scope::team(org_name, t),
                    None => crate::Scope::org(org_name),
                }?;
                for r in reads {
                    let scope = match crate::Scope::parse(r.trim()) {
                        Ok(s @ (crate::Scope::Team(_) | crate::Scope::NamedOrg(_))) => s,
                        _ => invalid!(
                            "reads names scopes of org {org_name}: team:{org_name}/<team> (or org:{org_name} for a team), not {r:?}"
                        ),
                    };
                    if scope.org_name() != Some(org_name) {
                        invalid!(
                            "reads names scopes of org {org_name} only, not {r:?}: another org's memory is never read here"
                        );
                    }
                    if scope == own {
                        invalid!("{r} is the scope itself: reads names other scopes");
                    }
                    if let crate::Scope::Team(id) = &scope {
                        has_team(id.split_once('/').map_or(id.as_str(), |(_, t)| t))?;
                    }
                }
            }
            // A team's lens facts are in its org's scope: a session pinned to the team reads them only where the
            // team also reads its org. Lenses a team could never read aren't taken, and a team with lenses keeps
            // reading its org.
            if let Some(t) = team
                .as_deref()
                .filter(|_| settings.lenses.is_some() || settings.reads.is_some())
            {
                let now = org.team_settings.get(t);
                let lenses = settings
                    .lenses
                    .as_ref()
                    .or(now.and_then(|s| s.lenses.as_ref()))
                    .is_some_and(|l| !l.lenses.is_empty());
                let org_scope = crate::Scope::org(org_name)?;
                let reads_org = settings
                    .reads
                    .as_ref()
                    .or(now.and_then(|s| s.reads.as_ref()))
                    .is_some_and(|r| {
                        r.iter()
                            .any(|r| crate::Scope::parse(r.trim()).is_ok_and(|s| s == org_scope))
                    });
                if lenses && !reads_org {
                    invalid!(
                        "team {t} has lenses and wouldn't read org {org_name}: a lens's facts are in the org's memory, so the team reads none of them unless it also reads the org (settings: {{\"reads\": [\"org:{org_name}\"]}}, with the lenses or before them; to stop reading the org, set the team's lenses to an empty list first)"
                    );
                }
            }
            for m in [
                &settings.extract_model,
                &settings.compile_model,
                &settings.aip_model,
                &settings.advice_model,
                &settings.advice_route_model,
                &settings.judge_model,
            ]
            .into_iter()
            .flatten()
            {
                if !valid_model(m) {
                    invalid!(
                        "invalid model {m:?}: a backend's model id, such as anthropic/claude-haiku-5.5"
                    );
                }
            }
            let detail = if *from_proposal && settings.context.is_some() {
                // Beside the settings, not one of them: a fold reads Settings and leaves it be.
                let mut d = serde_json::to_value(settings)?;
                d[CONTEXT_FROM] = json!("proposal");
                d.to_string()
            } else {
                serde_json::to_string(settings)?
            };
            let mut e = ev("org.settings").detail(&detail);
            if sets_signin {
                e.version = SIGNIN_VERSION;
            }
            if let Some(t) = team {
                has_team(t)?;
                e = e.team(t);
            }
            vec![e]
        }
        Change::SetProvider { provider: p, .. } => {
            if !PROVIDER_KINDS.contains(&p.kind.as_str()) {
                invalid!(
                    "provider is one of {}, got {:?}",
                    PROVIDER_KINDS.join(", "),
                    p.kind
                );
            }
            let issuer = p.issuer.trim_end_matches('/');
            if !secure_issuer(issuer) {
                invalid!("the issuer must be an https:// URL, got {issuer:?}");
            }
            if p.client_ids.is_empty() || p.client_ids.iter().any(|c| c.trim().is_empty()) {
                invalid!("the provider needs its client id (--client-id)");
            }
            if p.groups_claim.trim().is_empty() {
                invalid!("the groups claim can't be empty");
            }
            if let Some(why) = client_type_problem(p) {
                invalid!("{why}");
            }
            // Anyone who can read the bucket reads the directory: a secret goes in sealed with the
            // server's key, or as the name of the server's environment variable that holds it.
            if let Some(s) = &p.client_secret
                && crate::auth::secret::stored(s) == crate::auth::secret::Stored::Plain
            {
                invalid!(
                    "the client secret goes into the directory sealed or as env:AMPUP_MEMORY_IDP_SECRET_<NAME>, never in plain text"
                );
            }
            // A client is one org's: sharing it would let one org's sign-ins count in another.
            for (other, o) in &dir.orgs {
                if let Some(q) = o.provider.as_ref().filter(|_| other != org_name)
                    && q.issuer.trim_end_matches('/') == issuer
                    && let Some(c) = p.client_ids.iter().find(|c| q.client_ids.contains(c))
                {
                    refuse!("client {c} of {issuer} already signs people in to org {other}");
                }
            }
            let mut p = p.clone();
            p.issuer = issuer.to_string();
            vec![ev("auth.provider").detail(&serde_json::to_string(&p)?)]
        }
        Change::SetLimits {
            monthly_model_tokens,
            max_episodes,
            expires_at,
            ..
        } => {
            // Its own limits: a platform's template stays the template's, not copied into the org.
            let mut l = org.own_limits.clone();
            if let Some(n) = monthly_model_tokens {
                l.monthly_model_tokens = *n;
            }
            if let Some(n) = max_episodes {
                l.max_episodes = *n;
            }
            if let Some(t) = expires_at {
                l.expires_at = match t {
                    None => None,
                    Some(t) => match chrono::DateTime::parse_from_rfc3339(t) {
                        Ok(t) => Some(t.with_timezone(&chrono::Utc)),
                        Err(_) => invalid!("expires_at is an RFC 3339 time, not {t:?}"),
                    },
                };
            }
            match l == org.own_limits {
                true => vec![],
                // As an org-wide settings change ([`limits_in`]), written at version 1.
                false => vec![ev("org.settings").detail(&json!({LIMITS_KEY: l}).to_string())],
            }
        }
        Change::SetAuth0Org { auth0_org, .. } => match auth0_org {
            Some(id) if org.auth0_org.as_deref() == Some(id.as_str()) => vec![],
            Some(id) => {
                auth0_free(id)?;
                vec![ev("org.auth0").detail(id)]
            }
            None if org.auth0_org.is_none() => vec![],
            None => vec![ev("org.auth0")],
        },
        Change::RemoveProvider { .. } => {
            if org.provider.is_none() {
                refuse!("org {org_name} has no identity provider of its own");
            }
            vec![ev("auth.provider")]
        }
        Change::AddDomain { domain, team, .. } => {
            let d = domain.trim().trim_start_matches('@').to_ascii_lowercase();
            let valid = d.contains('.')
                && !d.starts_with('.')
                && !d.ends_with('.')
                && d.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
            if !valid {
                invalid!("{domain:?} is not a domain name");
            }
            if PUBLIC_MAIL.contains(&d.as_str()) {
                invalid!("{d} is a public mail service: anyone can have an address there");
            }
            // An admin can claim their own domain only, proven by the server's provider (an org's own
            // provider is run by its admins, so it proves nothing here); the catalog owner or an admin key
            // can claim any.
            let proven = actor.via.person && actor.via.verified_email && actor.via.orgs.is_none();
            if !superuser && (!proven || domain_of(&user_id(me)) != Some(d.as_str())) {
                refuse!(
                    "{me} can only add their own email's domain, signed in through the server's identity provider (an admin key can add any)"
                );
            }
            if let Some((other, _)) = dir
                .orgs
                .iter()
                .find(|(n, o)| *n != org_name && o.domains.contains_key(&d))
            {
                refuse!("{d} already joins people to org {other}");
            }
            if let Some(t) = team {
                has_team(t)?;
            }
            let mut e = ev("domain.add").detail(&d);
            e.team = team.clone();
            vec![e]
        }
        Change::RemoveDomain { domain, .. } => {
            let d = domain.trim().trim_start_matches('@').to_ascii_lowercase();
            if !org.domains.contains_key(&d) {
                refuse!("{d} doesn't join people to {org_name}");
            }
            vec![ev("domain.remove").detail(&d)]
        }
        Change::MapGroup { group, team, .. } => {
            let Some(p) = &org.provider else {
                refuse!(
                    "groups come from the org's own identity provider: connect one first (ampup-memory auth setup)"
                );
            };
            if p.kind == "google" {
                refuse!(
                    "Google sign-in doesn't say which groups people are in; use teams or domains"
                );
            }
            if group.trim().is_empty() {
                invalid!("which group?");
            }
            has_team(team)?;
            vec![ev("group.map").team(team).detail(group.trim())]
        }
        Change::UnmapGroup { group, team, .. } => {
            if !org
                .groups
                .get(group.trim())
                .is_some_and(|t| t.contains(team))
            {
                refuse!("group {group} isn't mapped to {org_name}/{team}");
            }
            vec![ev("group.unmap").team(team).detail(group.trim())]
        }
        Change::CreateKey {
            name,
            team,
            role,
            expires_at,
            key,
            sources,
            readers,
            personal,
            held,
            ..
        } => {
            let sources = key_sources(*role, sources)?;
            let readers = key_readers(*role, readers)?;
            // A held key reads the whole org as a reader does; what it writes waits for approval.
            if *held && (*role != KeyRole::Reader || team.is_some() || *personal) {
                invalid!(
                    "a held key is a reader key of the whole org (role reader, no team, not personal): its writes wait for approval"
                );
            }
            let owner = match personal {
                false => None,
                true => {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)?
                        .as_secs() as i64;
                    if !own_key {
                        refuse!(
                            "{me} may not make a personal key in org {org_name}: a member the directory holds makes their own, signed in as themselves"
                        );
                    }
                    if !matches!(role, KeyRole::Reader | KeyRole::Writer | KeyRole::Ingest) {
                        invalid!(
                            "a personal key reads (reader), reads and writes (writer) as its member, or sends their own traces (ingest), not {}",
                            role.as_str()
                        );
                    }
                    // A personal ingest key sends its member's own coding-agent traces, to them alone: no
                    // sources (it never reaches `/ingest`), and no readers but its member.
                    if *role == KeyRole::Ingest
                        && (!sources.is_empty()
                            || readers
                                .iter()
                                .any(|r| *r != format!("user:{}", user_id(me))))
                    {
                        invalid!(
                            "a personal ingest key sends its member's traces to them alone: no sources, and readers user:{} only",
                            user_id(me)
                        );
                    }
                    if *role != KeyRole::Reader
                        && org.members.get(&user_id(me)) == Some(&Role::Viewer)
                    {
                        refuse!(
                            "{me} is a viewer of org {org_name}: their personal key only reads (--role reader)"
                        );
                    }
                    if team.is_some() {
                        invalid!(
                            "a personal key reads what its member reads, their teams included: leave out the team"
                        );
                    }
                    if expires_at.is_none_or(|t| t > now + PERSONAL_KEY_MAX_SECS) {
                        invalid!("a personal key expires within 365 days: give it an expiry");
                    }
                    let theirs = org
                        .keys
                        .values()
                        .filter(|k| k.owner.as_deref() == Some(user_id(me).as_str()))
                        .count();
                    if theirs >= PERSONAL_KEYS_MAX {
                        refuse!(
                            "{me} has {theirs} personal keys in org {org_name}, the most one member may: revoke one first"
                        );
                    }
                    Some(user_id(me))
                }
            };
            let readers = match (&owner, *role) {
                (Some(o), KeyRole::Ingest) => vec![format!("user:{o}")],
                _ => readers,
            };
            if check_name("key", name).is_err() {
                invalid!(
                    "invalid key name {name:?}: use lower-case letters, digits and single underscores"
                );
            }
            if org.keys.contains_key(name) {
                refuse!("org {org_name} already has a key {name} (revoke it first)");
            }
            if *role == KeyRole::Directory && team.is_some() {
                invalid!(
                    "a directory key manages the whole org's members and teams: leave out the team"
                );
            }
            if *role == KeyRole::Admin && (team.is_some() || *held) {
                invalid!(
                    "an admin key manages a local server's whole memory on its keyed port: no team, and not held"
                );
            }
            if let Some(t) = team {
                has_team(t)?;
            }
            let prefix = crate::auth::KEY_PREFIX;
            if !key.0.starts_with(prefix) || key.0.len() < prefix.len() + 32 {
                invalid!(
                    "a key is {prefix} and 32 or more characters after it, as `ampup-memory apikey create` makes it"
                );
            }
            let sha256 = key.sha256();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs() as i64;
            if expires_at.is_some_and(|t| t <= now) {
                invalid!("the key would already have expired");
            }
            // One key, one service account: a bearer must name exactly one.
            if dir
                .orgs
                .values()
                .flat_map(|o| o.keys.values())
                .any(|k| k.sha256 == sha256)
            {
                refuse!("that key is already in use");
            }
            // A file key (an admin key above all) is the keys file's: as a directory key too, one bearer
            // would be two callers. Every server refuses a bearer that is both (it names neither), and
            // this refuses making one wherever the keys file is known.
            if actor.file_keys.contains(&sha256) {
                refuse!("that key is already in use");
            }
            let detail = KeyDetail {
                name: name.clone(),
                sha256,
                team: team.clone(),
                role: *role,
                expires_at: *expires_at,
                sources,
                readers,
                created_by: user_id(me),
                imported_from: None,
                imported_user: None,
                minted: match owner {
                    Some(_) => dir.signed_in_to(org_name, &actor.via),
                    None => KeySignIn::default(),
                },
                owner,
                held: *held,
            };
            let mut e = ev("key.create").detail(&serde_json::to_string(&detail)?);
            e.team = team.clone();
            e.role = Some(role.as_str().into());
            if !detail.sources.is_empty() {
                e.version = SOURCES_VERSION;
            }
            if !detail.readers.is_empty() {
                e.version = READERS_VERSION;
            }
            if *role == KeyRole::Admin {
                e.version = e.version.max(ADMIN_KEY_VERSION);
            }
            if detail.owner.is_some() {
                e.user = detail.owner.clone();
                e.version = e.version.max(PERSONAL_VERSION);
            }
            vec![e]
        }
        Change::RevokeKey { name, .. } => {
            if !org.keys.contains_key(name) {
                refuse!("org {org_name} has no key {name}");
            }
            vec![ev("key.revoke").detail(name)]
        }
        Change::SetKeySources { name, sources, .. } => {
            let Some(k) = org.keys.get(name) else {
                refuse!("org {org_name} has no key {name}");
            };
            let sources = key_sources(k.role, sources)?;
            if sources == k.sources {
                vec![]
            } else {
                let detail = KeySources {
                    name: name.clone(),
                    sources,
                };
                let mut e = ev("key.sources").detail(&serde_json::to_string(&detail)?);
                e.version = SOURCES_VERSION;
                vec![e]
            }
        }
        Change::ImportKeys {
            team, role, keys, ..
        } => {
            if matches!(role, KeyRole::Directory | KeyRole::Recorder) {
                invalid!(
                    "a file key is imported as a reader, writer or ingest key, never a {} key (make one with `ampup-memory apikey create --role {}`)",
                    role.as_str(),
                    role.as_str()
                );
            }
            if let Some(t) = team {
                has_team(t)?;
            }
            if keys.is_empty() {
                invalid!("no keys to import");
            }
            let scope = match team {
                Some(t) => format!("{org_name}/{t}"),
                None => org_name.to_string(),
            };
            let mut out = vec![];
            let mut names = BTreeSet::new();
            for k in keys {
                let id = &k.id;
                let sha256 = k.sha256.to_ascii_lowercase();
                if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                    invalid!("file key {id}: its sha256 is not 64 hex characters");
                }
                // A provisioner key is a deployment's, never an org's: it would lose what makes it one.
                if k.provisioner {
                    refuse!(
                        "file key {id} is a provisioner key: it stays in the keys file (leave it out with --only)"
                    );
                }
                if k.platform.is_some() {
                    refuse!(
                        "file key {id} is a platform key: it stays in the keys file (leave it out with --only)"
                    );
                }
                // A directory key can't administer anything: an admin key would lose what it holds.
                if k.admin {
                    refuse!(
                        "file key {id} is an admin key: directory keys can't administer, so it stays in the keys file (leave it out with --only)"
                    );
                }
                // A directory key holds no groups: what it read through them it would read no more.
                if !k.groups.is_empty() {
                    refuse!(
                        "file key {id} holds groups ({}): directory keys hold none, so it would lose what they let it read; give it a team instead, or leave it out with --only",
                        k.groups.join(", ")
                    );
                }
                // It may read only what its user could select through the server's sign-in: no more.
                let user = user_id(&k.user);
                let held = dir.access(&user, &SignIn::default());
                let reaches = held
                    .get(org_name)
                    .is_some_and(|a| team.as_ref().is_none_or(|t| a.teams.contains(t)));
                if !reaches {
                    if org.provider.as_ref().is_some_and(|p| p.required) {
                        refuse!(
                            "file key {id}: org {org_name} takes sign-ins through its own identity provider only, so its user doesn't reach it this way, and an import would read more than they do; an admin of {org_name} makes the service a key instead (ampup-memory apikey create)"
                        );
                    }
                    refuse!(
                        "file key {id} acts as {user}, who is not a member of {scope}: as a key of {scope} it would read more than they do"
                    );
                }
                let Some(name) = key_name_of(id) else {
                    invalid!(
                        "file key {id}: its id makes no key name (lower-case letters, digits, single underscores)"
                    );
                };
                if !names.insert(name.clone()) {
                    invalid!("two file keys would both be named {name}");
                }
                // Imported already (the same key under the same name): nothing to do.
                if org.keys.get(&name).is_some_and(|s| s.sha256 == sha256) {
                    continue;
                }
                if org.keys.contains_key(&name) {
                    refuse!("org {org_name} already has a key {name} (revoke it first)");
                }
                // One key, one service account: a bearer names one key.
                if dir
                    .orgs
                    .values()
                    .flat_map(|o| o.keys.values())
                    .any(|s| s.sha256 == sha256)
                {
                    refuse!("file key {id} is already in the directory under another name");
                }
                let detail = KeyDetail {
                    name,
                    sha256,
                    team: team.clone(),
                    role: *role,
                    expires_at: None,
                    sources: vec![],
                    readers: vec![],
                    created_by: user_id(me),
                    imported_from: None,
                    imported_user: Some(user.clone()),
                    owner: None,
                    minted: KeySignIn::default(),
                    held: false,
                };
                let mut e = ev("key.create").detail(&serde_json::to_string(&detail)?);
                e.team = team.clone();
                e.role = Some(role.as_str().into());
                out.push(e);
            }
            out
        }
        Change::Sync {
            members,
            keep_absent,
            ..
        } => {
            let mut out = vec![];
            let mut listed: BTreeMap<String, &SyncMember> = BTreeMap::new();
            for m in members {
                let u = user_id(&m.user);
                if u.is_empty() {
                    invalid!("a member without a user");
                }
                if listed.insert(u.clone(), m).is_some() {
                    invalid!("{u} is listed twice");
                }
            }
            let wanted_teams: BTreeSet<&str> = members
                .iter()
                .flat_map(|m| m.teams.iter().map(String::as_str))
                .collect();
            for t in &wanted_teams {
                team_ok(t)?;
                if !org.teams.contains_key(*t) {
                    // Neither made nor joined, for a dry run to show what the import would do: the import itself
                    // leaves the team out as it commits ([`apply_or_leave`]), by this or not.
                    if org.purge_of(t).is_some() {
                        continue;
                    }
                    out.push(ev("team.create").team(t));
                }
            }
            let me_id = user_id(me);
            for (u, m) in &listed {
                // Left for the next import ([`left_out`]).
                if org.forgetting(u).is_some() {
                    continue;
                }
                if org.members.get(u) != Some(&m.role) {
                    keeps_me(*u == me_id && m.role != Role::Admin && org.members.contains_key(u))?;
                    out.push(ev("member.add").user(u).role(m.role));
                }
                let want: BTreeSet<&str> = m.teams.iter().map(String::as_str).collect();
                for (t, held) in &org.teams {
                    if held.contains(u) && !want.contains(t.as_str()) {
                        out.push(ev("team.remove").team(t).user(u));
                    }
                }
                for t in &want {
                    let held = org.teams.get(*t);
                    if held.is_none() && org.purge_of(t).is_some() {
                        continue;
                    }
                    if !held.is_some_and(|h| h.contains(u)) {
                        out.push(ev("team.add").team(t).user(u));
                    }
                }
            }
            if !keep_absent {
                for u in org.members.keys().filter(|u| !listed.contains_key(*u)) {
                    keeps_me(*u == me_id)?;
                    out.push(ev("member.remove").user(u));
                }
            }
            out
        }
    })
}

/// An issuer people may be sent to and keys may be read from: https, or http on this machine (a provider
/// running locally).
pub fn secure_issuer(issuer: &str) -> bool {
    match reqwest::Url::parse(issuer) {
        Ok(u) => {
            u.scheme() == "https"
                || (u.scheme() == "http"
                    && matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")))
        }
        Err(_) => false,
    }
}

/// Whether `change` sets only a team's own context, by one of that team's admins ([`Directory::is_team_admin`]): the one
/// change a team admin makes. Every other setting, the org's context and any other team's stay its org admins'.
fn team_context(dir: &Directory, actor: &Actor, change: &Change) -> bool {
    let Change::SetSettings {
        org,
        team: Some(team),
        settings,
        ..
    } = change
    else {
        return false;
    };
    let only_context = Settings {
        context: settings.context.clone(),
        ..Default::default()
    };
    settings.context.is_some()
        && *settings == only_context
        && dir.is_team_admin(&actor.user, &actor.via, org, team)
}

/// The teams `rows` make of names a purge ended last ([`Org::team_is_purged`]), as (org, team): what is under them goes
/// before they are made.
fn purged_names_taken(dir: &Directory, rows: &[Event]) -> BTreeSet<(String, String)> {
    rows.iter()
        .filter(|e| e.op == "team.create")
        .filter_map(|e| Some((e.org.clone(), e.team.clone()?)))
        .filter(|(o, t)| dir.orgs.get(o).is_some_and(|o| o.team_is_purged(t)))
        .collect()
}

/// What an import (`sync`) names and leaves for the next one. Everything else in it applies, and no one leaves a team or
/// the org for it.
#[derive(Debug, Default)]
pub struct LeftOut {
    /// The teams it doesn't make: gone, with the purge of their memory not ended.
    pub teams: BTreeSet<String>,
    /// The people it doesn't add, each with when their forget, not done yet, began ([`Org::forgetting`]).
    pub people: BTreeMap<String, i64>,
}

impl LeftOut {
    pub fn is_empty(&self) -> bool {
        self.teams.is_empty() && self.people.is_empty()
    }

    /// As an answer lists them: `{team, why}` or `{user, why}`.
    pub async fn said(&self, store: &Store) -> Vec<Value> {
        let mut out = vec![];
        if !self.teams.is_empty() {
            let why = crate::team_purge::left_out_why(store).await;
            out.extend(self.teams.iter().map(|t| json!({"team": t, "why": why})));
        }
        out.extend(self.people.iter().map(|(u, since)| {
            let why = format!(
                "their forget, begun {}, isn't done: an import after it adds them. If it isn't running any more, run it again",
                utc(*since)
            );
            json!({"user": u, "why": why})
        }));
        out
    }
}

/// What `change` leaves out on `dir`, where it is an import.
pub fn left_out(dir: &Directory, change: &Change) -> LeftOut {
    let Change::Sync { org, members, .. } = change else {
        return LeftOut::default();
    };
    let Some(o) = dir.orgs.get(org) else {
        return LeftOut::default();
    };
    LeftOut {
        teams: (members.iter().flat_map(|m| &m.teams))
            .filter(|t| !o.teams.contains_key(*t) && o.purge_of(t).is_some())
            .cloned()
            .collect(),
        people: (members.iter().map(|m| user_id(&m.user)))
            .filter_map(|u| Some((u.clone(), o.forgetting(&u)?)))
            .collect(),
    }
}

/// The purges of the purged names `change` makes teams of, each done but for its end: their memory is deleted, and
/// the claims stay open for the commit that makes the teams. None for any other change. A purge an import can't do now
/// is no error: that team is left out of it.
async fn purge_names_taken(
    store: &Store,
    actor: &Actor,
    change: &Change,
) -> Result<Vec<crate::team_purge::TeamPurge>> {
    use crate::team_purge::{For, TeamPurge};
    if !matches!(change, Change::CreateTeam { .. } | Change::Sync { .. }) {
        return Ok(vec![]);
    }
    // The purged names it would make teams of on `dir`, were no purge under way.
    let taken = |dir: &Directory| -> Result<BTreeSet<(String, String)>> {
        let mut free = dir.clone();
        free.orgs.values_mut().for_each(|o| o.team_purges.clear());
        Ok(purged_names_taken(dir, &plan(&free, actor, change)?))
    };
    let import = matches!(change, Change::Sync { .. });
    let why = if import { For::Import } else { For::Remake };
    let names = taken(&Directory::fresh(store).await?)?;
    let mut held: Vec<TeamPurge> = vec![];
    for (org, team) in names {
        let purge = async {
            let p = TeamPurge::begin(store, &actor.user, &org, &team, why, |dir| {
                // Made meanwhile: refused as the change itself is, or asked again.
                match taken(dir)?.contains(&(org.clone(), team.clone())) {
                    true => Ok(vec![]),
                    false => Err(crate::team_purge::still_purging(&org, &team)),
                }
            })
            .await?;
            // An index left to the next index round is read by no search until then.
            match p.delete().await {
                Ok(_) => Ok(p),
                Err(e) => {
                    p.release().await;
                    if import {
                        crate::team_purge::failed("for an import", &org, &team, &e);
                        return Err(crate::team_purge::still_purging(&org, &team));
                    }
                    Err(e)
                }
            }
        };
        match purge.await {
            Ok(p) => held.push(p),
            Err(e) if import && e.is::<crate::team_purge::StillPurging>() => {}
            Err(e) => {
                for p in held {
                    p.release().await;
                }
                return Err(e);
            }
        }
    }
    Ok(held)
}

fn org_delete(by: &str, org: &str) -> Event {
    let mut e = Event::new(by, "org.delete", org);
    e.version = PURGE_VERSION;
    e
}

/// Make `change` as `actor`: check it, write its events, and create the memory of any org or team it
/// creates. Returns what changed (empty: nothing to do).
pub async fn apply(store: &Store, actor: &Actor, change: &Change) -> Result<Vec<Event>> {
    Ok(apply_or_leave(store, actor, change).await?.0)
}

/// [`apply`], and what an import left out ([`left_out`]), for whoever asked to be told.
pub async fn apply_or_leave(
    store: &Store,
    actor: &Actor,
    change: &Change,
) -> Result<(Vec<Event>, LeftOut)> {
    // A change that makes, purges or deletes an org's memory is that org's cell's: refused elsewhere before
    // anything is written, never left halfway (the directory changed, the memory not).
    if let Change::CreateOrg { org, .. }
    | Change::CreateWorkspace { org, .. }
    | Change::DeleteOrg { org, .. } = change
    {
        crate::cell::check_org(org)?;
    }
    // A purged org's name taken again: whatever a lagging server wrote to the old org after its purge
    // goes first, so the new org starts with nothing of the old one's. Only the operator creates orgs.
    if let Change::CreateOrg { org, .. } | Change::CreateWorkspace { org, .. } = change
        && (actor.superuser
            || ((actor.via.operator || actor.via.provisioner.is_some())
                && matches!(change, Change::CreateOrg { .. })))
        && Directory::load(store).await?.purged.contains(org)
    {
        crate::offboard::purge_memory(store, org).await?;
    }
    // A purged team's name taken again: whatever a lagging server wrote for the old team after its purge goes
    // first, so the new team starts with nothing of the old one's. One made again since and deleted keeping its
    // memory has it back. One server purges at a time, and the team is made in the commit that ends its purge
    // ([`crate::team_purge`]).
    let purges = match purge_names_taken(store, actor, change).await {
        Ok(p) => p,
        Err(e) => return Err(crate::team_purge::explained(store, e).await),
    };
    // Deleting an org rewrites the audit and key usage tables after the directory change: a catalog that
    // can't is refused before anything changes (once the change is known to be allowed), not halfway.
    // Run again after the directory change landed (the org gone, its purge pending), there is nothing left to stop
    // halfway: no probe, only the purge of what is left, so a catalog that throttled the last try isn't asked for a
    // probe table's dozen commits and loads before each resumption.
    if let Change::DeleteOrg { org, .. } = change {
        let dir = Directory::load(store).await?;
        plan(&dir, actor, change)?;
        if dir.orgs.contains_key(org) {
            store.check_rewrites().await?;
        }
    }
    // Planned against the directory as it is when the change commits: if another writer commits first,
    // the change is re-read and re-planned (and refused, if it no longer holds), never committed stale.
    let left = std::sync::Mutex::new(LeftOut::default());
    let made = store
        .append_directory_with(|dir| {
            let import = matches!(change, Change::Sync { .. });
            if !import && !matches!(change, Change::CreateTeam { .. }) {
                return plan(dir, actor, change);
            }
            let (mut rows, mut ended) = (vec![], BTreeSet::new());
            for p in &purges {
                match p.done(dir, &actor.user) {
                    Ok(e) => {
                        ended.insert(p.team());
                        rows.push(e);
                    }
                    Err(e) if !import => return Err(e),
                    // Another's to end now.
                    Err(_) => {}
                }
            }
            let mut after = dir.clone();
            after.apply_events(&rows);
            let mut planned = plan(&after, actor, change)?;
            // A purged name is made a team only in the commit that ends this request's own purge of it: one purged
            // since it was read, or whose purge was another's, waits for the next request.
            let mut waits: BTreeSet<String> = BTreeSet::new();
            for (org, team) in purged_names_taken(dir, &planned) {
                if ended.contains(team.as_str()) {
                    continue;
                }
                if !import {
                    return Err(crate::team_purge::still_purging(&org, &team));
                }
                waits.insert(team);
            }
            planned.retain(|e| {
                !(matches!(e.op.as_str(), "team.create" | "team.add")
                    && e.team.as_ref().is_some_and(|t| waits.contains(t)))
            });
            let mut out = left_out(&after, change);
            out.teams.extend(waits);
            *left.lock().unwrap() = out;
            rows.extend(planned);
            Ok(rows)
        })
        .await;
    for p in purges {
        p.release().await;
    }
    let mut events = made?;
    // What the change did: not the end of the purge before it.
    events.retain(|e| {
        !matches!(
            crate::team_purge::Step::of(e),
            Some(crate::team_purge::Step::Done(_))
        )
    });
    // Deleting an org deletes its memory: the directory change above has already cut off every key,
    // provider and member, so what follows only removes what nobody can read any more. Run again, it
    // picks up where a delete that stopped halfway left off.
    if let Change::DeleteOrg { org, .. } = change {
        events.extend(crate::offboard::finish_org_delete(store, &actor.user, org).await?);
    }
    for e in &events {
        match (e.op.as_str(), &e.team) {
            ("org.create", _) => store.ensure_scope(&Scope::org(&e.org)?).await?,
            ("team.create", Some(t)) => store.ensure_scope(&Scope::team(&e.org, t)?).await?,
            _ => {}
        }
    }
    Ok((events, left.into_inner().unwrap()))
}

/// An IdP export: JSON (`{"members": [...]}` or a list of `{"user", "role", "teams"}`), or CSV lines
/// `user,role,team;team` (a header line starting with `user` is skipped).
pub fn parse_members(text: &str) -> Result<Vec<SyncMember>> {
    let t = text.trim_start();
    if t.starts_with('{') {
        #[derive(Deserialize)]
        struct File {
            members: Vec<SyncMember>,
        }
        return Ok(serde_json::from_str::<File>(t)?.members);
    }
    if t.starts_with('[') {
        return Ok(serde_json::from_str(t)?);
    }
    let mut out = vec![];
    for (i, line) in t.lines().enumerate() {
        let line = line.trim();
        if line.is_empty()
            || line.starts_with('#')
            || (i == 0 && (line.starts_with("user") || line.starts_with("email")))
        {
            continue;
        }
        let mut cols = line.split(',').map(str::trim);
        let user = cols.next().unwrap_or_default().to_string();
        let role = match cols.next().filter(|r| !r.is_empty()) {
            Some(r) => Role::parse(r)?,
            None => Role::Member,
        };
        let teams = cols
            .next()
            .unwrap_or_default()
            .split([';', ' '])
            .filter(|t| !t.is_empty())
            .map(String::from)
            .collect();
        out.push(SyncMember { user, role, teams });
    }
    Ok(out)
}

/// Whether the server's `AMPUP_MEMORY_PROFILE` (`1`, `true`, `on` or `yes`) turns profiles on where no team or org
/// setting says (`Settings::profile`).
pub fn profiles_from_env() -> bool {
    crate::settings::PROFILE.get()
}
