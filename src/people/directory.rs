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
    /// `org.create`, `org.delete`, `team.create`, `team.delete`, `member.add` (or a role change),
    /// `member.remove`, `team.add` (a member joins a team), `team.remove`, `org.profile`.
    pub op: String,
    pub org: String,
    pub team: Option<String>,
    pub user: Option<String>,
    pub role: Option<String>,
    /// `org.profile`: the org's memory profile, JSON.
    pub detail: Option<String>,
}

impl Event {
    fn new(actor: &str, op: &str, org: &str) -> Self {
        Event {
            at: 0,
            actor: actor.into(),
            op: op.into(),
            org: org.into(),
            team: None,
            user: None,
            role: None,
            detail: None,
        }
    }
    fn team(mut self, team: &str) -> Self {
        self.team = Some(team.into());
        self
    }
    fn user(mut self, user: &str) -> Self {
        self.user = Some(user.into());
        self
    }
    fn role(mut self, role: Role) -> Self {
        self.role = Some(role.as_str().into());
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
            "team.create" => format!("create team {org}/{team}"),
            "team.delete" => format!("delete team {org}/{team}"),
            "member.add" => format!("{user} is {role} of {org}"),
            "member.remove" => format!("remove {user} from {org}"),
            "team.add" => format!("add {user} to {org}/{team}"),
            "team.remove" => format!("remove {user} from {org}/{team}"),
            "org.profile" => format!("set the memory profile of {org}"),
            other => format!("{other} {org} {team} {user}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Manages the org's teams and members.
    Admin,
    #[default]
    Member,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Admin => "admin",
            Role::Member => "member",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "admin" => Ok(Role::Admin),
            "member" => Ok(Role::Member),
            _ => anyhow::bail!("role is admin or member, got {s:?}"),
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

/// The directory as of its last change.
#[derive(Clone, Debug, Serialize)]
pub struct Directory {
    pub orgs: BTreeMap<String, Org>,
}

/// User ids are compared as the IdP's emails are: case-insensitively.
pub fn user_id(u: &str) -> String {
    u.trim().to_lowercase()
}

impl Directory {
    /// The state after `events`. The default org always exists: it is the catalog's own memory.
    pub fn fold(events: &[Event]) -> Self {
        let mut orgs: BTreeMap<String, Org> = BTreeMap::new();
        orgs.insert(DEFAULT_ORG.into(), Org::default());
        for e in events {
            let user = e.user.as_deref().map(user_id);
            let team = e.team.as_deref();
            if e.op == "org.create" {
                orgs.entry(e.org.clone()).or_default();
                continue;
            }
            if e.op == "org.delete" {
                orgs.remove(&e.org);
                continue;
            }
            let Some(org) = orgs.get_mut(&e.org) else {
                continue;
            };
            match (e.op.as_str(), team, user) {
                ("team.create", Some(t), _) => {
                    org.teams.entry(t.into()).or_default();
                }
                ("team.delete", Some(t), _) => {
                    org.teams.remove(t);
                }
                ("member.add", _, Some(u)) => {
                    let role = e.role.as_deref().and_then(|r| Role::parse(r).ok());
                    org.members.insert(u, role.unwrap_or_default());
                }
                ("member.remove", _, Some(u)) => {
                    org.members.remove(&u);
                    for m in org.teams.values_mut() {
                        m.remove(&u);
                    }
                }
                ("team.add", Some(t), Some(u)) if org.members.contains_key(&u) => {
                    if let Some(m) = org.teams.get_mut(t) {
                        m.insert(u);
                    }
                }
                ("team.remove", Some(t), Some(u)) => {
                    if let Some(m) = org.teams.get_mut(t) {
                        m.remove(&u);
                    }
                }
                ("org.profile", _, _) => {
                    org.profile = e
                        .detail
                        .as_deref()
                        .and_then(|d| serde_json::from_str(d).ok());
                }
                _ => {} // a change from a newer engine: ignored
            }
        }
        Directory { orgs }
    }

    pub async fn load(store: &Store) -> Result<Self> {
        Ok(Self::fold(&store.directory_events().await?))
    }

    fn org(&self, org: &str) -> Result<&Org> {
        self.orgs
            .get(org)
            .ok_or_else(|| anyhow::anyhow!("no org {org}"))
    }

    pub fn is_admin(&self, user: &str, org: &str) -> bool {
        self.orgs
            .get(org)
            .and_then(|o| o.members.get(&user_id(user)))
            == Some(&Role::Admin)
    }

    /// The orgs `user` belongs to, with their role and teams there.
    pub fn memberships(&self, user: &str) -> Value {
        let user = user_id(user);
        let mut out = serde_json::Map::new();
        for (name, org) in &self.orgs {
            if let Some(role) = org.members.get(&user) {
                let teams: Vec<&String> = org
                    .teams
                    .iter()
                    .filter(|(_, m)| m.contains(&user))
                    .map(|(t, _)| t)
                    .collect();
                out.insert(name.clone(), json!({"role": role, "teams": teams}));
            }
        }
        Value::Object(out)
    }

    /// The memory `user` gets for a selection: the team's scope when `team` is given, else the org's.
    /// With no org named, the one org they belong to (several: they must choose). Refused unless they
    /// are a member of that org and, for a team, of that team: org admins included, since a team is
    /// isolated from the rest of its org.
    pub fn resolve(&self, user: &str, org: Option<&str>, team: Option<&str>) -> Result<Scope> {
        let user = user_id(user);
        let org = match org {
            Some(o) => o.to_string(),
            None => {
                let mine: Vec<&String> = self
                    .orgs
                    .iter()
                    .filter(|(_, o)| o.members.contains_key(&user))
                    .map(|(n, _)| n)
                    .collect();
                match mine.as_slice() {
                    [one] => (*one).clone(),
                    [] => anyhow::bail!("{user} belongs to no org"),
                    many => anyhow::bail!(
                        "{user} belongs to several orgs ({}): select one",
                        many.iter()
                            .map(|s| s.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                }
            }
        };
        let o = self
            .orgs
            .get(&org)
            .filter(|o| o.members.contains_key(&user))
            .ok_or_else(|| anyhow::anyhow!("{user} is not a member of org {org}"))?;
        match team {
            None => Scope::org(&org),
            Some(t) => {
                o.teams
                    .get(t)
                    .filter(|m| m.contains(&user))
                    .ok_or_else(|| anyhow::anyhow!("{user} is not a member of team {org}/{t}"))?;
                Scope::team(&org, t)
            }
        }
    }
}

/// Who asks for a change. `superuser`: reaches the catalog directly, or holds an admin API key.
#[derive(Clone, Debug)]
pub struct Actor {
    pub user: String,
    pub superuser: bool,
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

/// A change someone asks for.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Change {
    CreateOrg {
        org: String,
        /// Its first admin.
        admin: Option<String>,
    },
    DeleteOrg {
        org: String,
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
    /// Set what the org wants from memory (`memstore org init`).
    SetProfile {
        org: String,
        profile: Profile,
    },
    /// Make the org's members, roles and teams what an IdP export says. Teams it names are created;
    /// members it doesn't list are removed, unless `keep_absent`.
    Sync {
        org: String,
        members: Vec<SyncMember>,
        #[serde(default)]
        keep_absent: bool,
    },
}

impl Change {
    pub fn org(&self) -> &str {
        match self {
            Change::CreateOrg { org, .. }
            | Change::DeleteOrg { org }
            | Change::CreateTeam { org, .. }
            | Change::DeleteTeam { org, .. }
            | Change::AddMember { org, .. }
            | Change::RemoveMember { org, .. }
            | Change::AddToTeam { org, .. }
            | Change::RemoveFromTeam { org, .. }
            | Change::Invite { org, .. }
            | Change::SetProfile { org, .. }
            | Change::Sync { org, .. } => org,
        }
    }
}

/// A change the caller can fix; its message is shown to them.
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

/// The events that make `change`, checked against `dir` and what `actor` may do. Nothing is written.
pub fn plan(dir: &Directory, actor: &Actor, change: &Change) -> Result<Vec<Event>> {
    let org_name = change.org();
    if check_name("org", org_name).is_err() {
        refuse!(
            "invalid org name {org_name:?}: use lower-case letters, digits and single underscores"
        );
    }
    let me = actor.user.as_str();
    // Creating and deleting orgs is the catalog owner's; the rest is the org's admins'.
    let owner_only = matches!(change, Change::CreateOrg { .. } | Change::DeleteOrg { .. });
    if !actor.superuser && (owner_only || !dir.is_admin(me, org_name)) {
        refuse!(
            "{me} may not change org {org_name}{}",
            if owner_only {
                " (creating and deleting orgs needs the catalog owner or an admin key)"
            } else {
                " (only its admins may)"
            }
        );
    }
    let ev = |op: &str| Event::new(me, op, org_name);
    if let Change::CreateOrg { admin, .. } = change {
        if dir.orgs.contains_key(org_name) {
            refuse!("org {org_name} already exists");
        }
        let mut out = vec![ev("org.create")];
        if let Some(a) = admin {
            out.push(ev("member.add").user(&user_id(a)).role(Role::Admin));
        }
        return Ok(out);
    }
    let Ok(org) = dir.org(org_name) else {
        refuse!("no org {org_name}");
    };
    let team_ok = |t: &str| -> Result<()> {
        if check_name("team", t).is_err() {
            refuse!(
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
    // An org admin can't take away their own admin role: someone must be left to manage the org.
    let keeps_me = |gone: bool| -> Result<()> {
        if gone && !actor.superuser {
            refuse!("{me} can't remove their own admin role from {org_name}");
        }
        Ok(())
    };
    Ok(match change {
        Change::CreateOrg { .. } => unreachable!(),
        Change::DeleteOrg { .. } => {
            if org_name == DEFAULT_ORG {
                refuse!("the default org can't be deleted");
            }
            vec![ev("org.delete")]
        }
        Change::CreateTeam { team, .. } => {
            team_ok(team)?;
            if org.teams.contains_key(team) {
                refuse!("team {org_name}/{team} already exists");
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
            vec![ev("member.add").user(&u).role(*role)]
        }
        Change::RemoveMember { user, .. } => {
            let u = user_id(user);
            if !org.members.contains_key(&u) {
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
                    out.push(ev("member.add").user(&u).role(Role::Member));
                }
                out.push(ev("team.add").team(team).user(&u));
            }
            out
        }
        Change::RemoveFromTeam { team, users, .. } => {
            has_team(team)?;
            users
                .iter()
                .map(|u| ev("team.remove").team(team).user(&user_id(u)))
                .collect()
        }
        Change::Invite { members, .. } => {
            let mut out = vec![];
            for m in members {
                let u = user_id(&m.user);
                if !u.contains('@') || u.starts_with('@') || u.ends_with('@') {
                    refuse!("{u:?} is not an email address");
                }
                for t in &m.teams {
                    has_team(t)?;
                }
                // An invite never demotes: an admin invited again as a member stays an admin.
                match org.members.get(&u) {
                    None => out.push(ev("member.add").user(&u).role(m.role)),
                    Some(Role::Member) if m.role == Role::Admin => {
                        out.push(ev("member.add").user(&u).role(Role::Admin))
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
                    refuse!("a member without a user");
                }
                if listed.insert(u.clone(), m).is_some() {
                    refuse!("{u} is listed twice");
                }
            }
            let wanted_teams: BTreeSet<&str> = members
                .iter()
                .flat_map(|m| m.teams.iter().map(String::as_str))
                .collect();
            for t in &wanted_teams {
                team_ok(t)?;
                if !org.teams.contains_key(*t) {
                    out.push(ev("team.create").team(t));
                }
            }
            let me_id = user_id(me);
            for (u, m) in &listed {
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
                    if !org.teams.get(*t).is_some_and(|h| h.contains(u)) {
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

/// Make `change` as `actor`: check it, write its events, and create the memory of any org or team it
/// creates. Returns what changed (empty: nothing to do).
pub async fn apply(store: &Store, actor: &Actor, change: &Change) -> Result<Vec<Event>> {
    let dir = Directory::load(store).await?;
    let events = plan(&dir, actor, change)?;
    store.append_directory(&events).await?;
    for e in &events {
        match (e.op.as_str(), &e.team) {
            ("org.create", _) => store.ensure_scope(&Scope::org(&e.org)?).await?,
            ("team.create", Some(t)) => store.ensure_scope(&Scope::team(&e.org, t)?).await?,
            _ => {}
        }
    }
    Ok(events)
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
