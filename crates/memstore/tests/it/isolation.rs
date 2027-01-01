//! Isolation across every read path, end to end. A real `memstore serve` over HTTP on a local catalog holds
//! two orgs, `acme` (teams `a1`, `a2`) and `globex` (team `b1`), plus the served scope, each with memories
//! carrying a tag no other scope has. Every caller (signed-in people, org and team service keys, an ingest
//! key, another org's writer key, members' personal keys, the operator's `AMPUP_MEMORY_API_KEYS` key) reads through every read path
//! with every selection, and every answer must hold no tag from outside the scope the caller is entitled to
//! for that selection, while an entitled caller does see their own.
//!
//! The rule (README, "Orgs, teams and signing in"; `Directory::resolve`): every org and every team is its
//! own memory. Selecting an org gives its members the org's memory and never its teams'. Selecting a team
//! gives that team's members the team's memory and never the org's, and an org admin who isn't in the team
//! gets nothing there. A person who selects nothing gets their one org. A service key reads only its own
//! scope (a team key never its org's, unless its team reads the org: `cross_scope_reads`), and an ingest key reads nothing. A member's personal key reads what
//! they do (their teams and their own notes too), and manages nothing even when they are an admin. A key or a person never falls back
//! to the served scope. The operator's key, which is in no org, reads the served scope when it selects nothing. An org it
//! selects (by name or alias, never a team) it reads as that org's admins do, on the routes that only read (search,
//! queries, episodes, the browse and its lists, lessons): what the org shares with everyone, never what a member keeps
//! to themselves (their notes, sessions, profile or own advice). Anywhere else (`/document`, `/mcp`, a team) it is
//! refused there, as every other key outside its own scope is.
//!
//! Not covered: `ask_memory` needs an answer model (`AMPUP_MEMORY_ANSWER`, or `AMPUP_MEMORY_ANSWER_MODEL`: Gemini
//! on Vertex AI) and isn't offered without one; `/whoami` exists only behind Google sign-in; the internal port's service functions
//! (`AMPUP_MEMORY_FN_PORT`) read the served scope as the app's wrapper names the caller, with no selection.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use futures::StreamExt;
use http_body_util::Full;
use hyper::body::Bytes;
use memstore::auth::tokens::Auth0;
use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{Episode, Fact, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

mod join_oracle;
mod search_oracle;

/// The tag of a note one person remembered for themselves: no one else may read it.
const PRIVATE: &str = "xmineprivate";

/// The tag of a session's transcript (`start_session` … `end_session`): its owner's alone.
const SESSION: &str = "xsessionprivate";

/// The id of that trace's conversation trace ([`otlp_export`]), and of its model call's span.
const OTEL_TRACE: &str = "5b8efff798038103d269b633813fc60c";
const OTEL_SPAN: &str = "eee19b7ec3c1b174";

/// The tag of an application's agent trace an ingest key sent over OTLP (`/v1/traces`), naming carol alone as its
/// reader: hers alone.
const TRACE: &str = "xoteltrace";

/// The tag of a run imported as an org's (`POST /runs {import}`): its trace is the org's admins' alone.
const IMPORTED: &str = "ximportedrun";

pub(crate) const CLIENT_ID: &str = "memstore-cli";
pub(crate) const ADMIN_KEY: &str = "msk_platform_admin_for_isolation";

/// A person's ID token from the stand-in identity provider (as `tests/it/org_team_flow.rs` mints them).
pub(crate) fn id_token(issuer: &str, user: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("k1".into());
    jsonwebtoken::encode(
        &header,
        &json!({"iss": issuer, "aud": CLIENT_ID, "sub": format!("sub-{user}"), "email": user,
                "email_verified": true, "iat": now, "exp": now + 3600}),
        &jsonwebtoken::EncodingKey::from_rsa_pem(include_bytes!("../fixtures/idp_key.pem"))
            .unwrap(),
    )
    .unwrap()
}

/// A token as the platform's Auth0 tenant would issue it to the CLI: `sub` names the connection (`google-oauth2|…`
/// is the platform's own, `samlp|…` an Organization's enterprise one), and no `org_id`: the person signed in as
/// themselves, not into an Organization.
pub(crate) fn tenant_token(issuer: &str, user: &str, sub: &str) -> String {
    tenant_token_for(issuer, user, sub, None)
}

/// [`tenant_token`] issued for an Auth0 Organization (its `org_id`), as signing in to an org does.
pub(crate) fn tenant_token_for(
    issuer: &str,
    user: &str,
    sub: &str,
    org_id: Option<&str>,
) -> String {
    tenant_token_verified(issuer, user, sub, org_id, true)
}

/// [`tenant_token_for`], saying whether the tenant verified the email (a password account may not have).
pub(crate) fn tenant_token_verified(
    issuer: &str,
    user: &str,
    sub: &str,
    org_id: Option<&str>,
    verified: bool,
) -> String {
    tenant_token_with(issuer, user, sub, org_id, verified, json!({}))
}

/// [`tenant_token_verified`] with `extra` claims too (`amr`, what the tenant's Action stamps).
pub(crate) fn tenant_token_with(
    issuer: &str,
    user: &str,
    sub: &str,
    org_id: Option<&str>,
    verified: bool,
    extra: Value,
) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("k1".into());
    let mut claims = json!({"iss": issuer, "aud": CLIENT_ID, "sub": sub, "email": user, "org_id": org_id,
                            "email_verified": verified, "iat": now, "exp": now + 3600});
    claims
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    jsonwebtoken::encode(
        &header,
        &claims,
        &jsonwebtoken::EncodingKey::from_rsa_pem(include_bytes!("../fixtures/idp_key.pem"))
            .unwrap(),
    )
    .unwrap()
}

/// The identity provider's public side: OpenID discovery and its signing key. People's tokens are minted
/// with [`id_token`], as if they had signed in.
pub(crate) async fn start_idp() -> String {
    // Bound here, not picked and then re-bound: a test running alongside could take a port in between.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let issuer = format!("http://127.0.0.1:{port}");
    let iss = issuer.clone();
    tokio::spawn(async move {
        loop {
            let (conn, _) = listener.accept().await.unwrap();
            let iss = iss.clone();
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(
                    move |req: hyper::Request<hyper::body::Incoming>| {
                        let iss = iss.clone();
                        async move {
                            let body = match req.uri().path() {
                                "/.well-known/openid-configuration" => json!({
                                    "issuer": iss, "authorization_endpoint": format!("{iss}/authorize"),
                                    "token_endpoint": format!("{iss}/token"), "jwks_uri": format!("{iss}/jwks"),
                                }),
                                "/jwks" => {
                                    json!({"keys": [{"kty": "RSA", "kid": "k1", "use": "sig", "alg": "RS256",
                                    "n": include_str!("../fixtures/idp_key.n").trim(), "e": "AQAB"}]})
                                }
                                _ => json!({"error": "unsupported"}),
                            };
                            Ok::<_, hyper::Error>(
                                hyper::Response::builder()
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(body.to_string())))
                                    .unwrap(),
                            )
                        }
                    },
                );
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(conn), svc)
                    .await;
            });
        }
    });
    issuer
}

/// One client for every request (building one per request costs more than the request). Every request has a
/// deadline: a server that stops answering fails the test, naming the request, instead of parking it.
static CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap()
});

/// A POST with `bearer`: the HTTP status and the raw answer.
pub(crate) async fn post(url: &str, bearer: &str, body: &Value) -> (u16, String) {
    let r = CLIENT
        .post(url)
        .bearer_auth(bearer)
        .body(body.to_string())
        .send()
        .await
        .unwrap_or_else(|e| panic!("POST {url} {body}: {e}"));
    let status = r.status().as_u16();
    let text = r
        .text()
        .await
        .unwrap_or_else(|e| panic!("POST {url} {body}, reading the answer: {e}"));
    (status, text)
}

/// A GET with `bearer`: the HTTP status and the raw answer.
async fn get(url: &str, bearer: &str) -> (u16, String) {
    let r = CLIENT
        .get(url)
        .bearer_auth(bearer)
        .send()
        .await
        .unwrap_or_else(|e| panic!("GET {url}: {e}"));
    let status = r.status().as_u16();
    let text = r
        .text()
        .await
        .unwrap_or_else(|e| panic!("GET {url}, reading the answer: {e}"));
    (status, text)
}

/// A directory change through `/admin` as the operator.
pub(crate) async fn admin(server: &str, change: Value) {
    let (status, body) = post(&format!("{server}/admin"), ADMIN_KEY, &change).await;
    assert_eq!(status, 200, "{change}: {body}");
}

/// One MCP `tools/call`: the HTTP status and the JSON-RPC answer (raw).
pub(crate) async fn mcp_call(
    server: &str,
    sel: &str,
    bearer: &str,
    tool: &str,
    args: Value,
) -> (u16, String) {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": tool, "arguments": args}});
    post(&format!("{server}/mcp{sel}"), bearer, &call).await
}

/// The text a tool answered with, and whether it is an error.
pub(crate) fn tool_text(raw: &str) -> (String, bool) {
    let v: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    let r = &v["result"];
    (
        r["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        r["isError"] == true,
    )
}

/// A memory written straight to the catalog: an episode with `tag` in its body and a fact whose entity and
/// value carry it. Returns the episode id.
async fn seed(store: &Store, scope: &Scope, tag: &str) -> String {
    store.ensure_scope(scope).await.unwrap();
    let ep = Episode::new(
        &format!("note:{tag}"),
        format!("{tag} owner note").as_bytes(),
        &["*"],
    );
    let id = ep.episode_id.clone();
    let f = Fact::new(&format!("deal:{tag}"), "owner", tag).from_episodes(&[&ep]);
    store.commit(scope, "test", &[ep], &[f]).await.unwrap();
    id
}

/// A schema whose SQL metric reads every deal's owner and cites it (the facts `seed` writes): a named metric is
/// one more read path, and its kept answer one more place memory could outlive a forget.
pub(crate) fn owners_schema() -> memstore::query::schema::Schema {
    serde_json::from_value(
        json!({"name": "owners", "mode": "open", "types": {"deal": {}},
        "metrics": {"owners": {"tags": ["deals"], "types": ["deal"],
            "sql": "SELECT value AS owner, count(*) AS deals, array_agg(fact_id) AS fact_ids \
                    FROM current WHERE predicate = 'owner' GROUP BY value"}}}),
    )
    .unwrap()
}

/// Who reads.
#[derive(Clone)]
enum Kind {
    /// A person signed in through the identity provider: their orgs and their teams in each.
    Person(Vec<(&'static str, Vec<&'static str>)>),
    /// An org's service key, for its org or one team; `ingest` keys only write.
    Key {
        org: &'static str,
        team: Option<&'static str>,
        ingest: bool,
    },
    /// A member's personal key: reads as the person does in their orgs and teams, and manages nothing.
    Personal(Vec<(&'static str, Vec<&'static str>)>),
    /// The platform operator's `AMPUP_MEMORY_API_KEYS` key: in no org, reading one it selects on the routes that only
    /// read ([`operator_key_reads`]).
    Operator,
}

/// The routes on which the operator's key reads an org it selects (the server's own list of them).
const OPERATOR_KEY_READS: [&str; 7] = [
    "/search",
    "/query",
    "/episode",
    "/browse",
    "/facts/list",
    "/advice/list",
    "/lessons",
];

/// What the operator's key reads on `path` where that isn't what [`entitled`] says: an org it selects, by name or
/// alias and with no team, read on a route that only reads as the org's admins read it. None for every other caller,
/// route and selection.
fn operator_key_reads(
    kind: &Kind,
    org: Option<&str>,
    team: Option<&str>,
    path: &str,
) -> Option<Scope> {
    match (kind, org, team) {
        (Kind::Operator, Some(o), None) if OPERATOR_KEY_READS.contains(&path) => {
            Scope::org(if o == ACME_ALIAS { "acme" } else { o }).ok()
        }
        _ => None,
    }
}

/// Which of a caller's reads a read path answers with.
#[derive(Clone, Copy)]
enum Want {
    /// The facts (and their entities) of the memory the caller reads.
    Facts,
    /// Its episodes and passages.
    Memory,
    /// Nothing: there is none of it here.
    Nothing,
}

/// Carol, signed in or through her personal key: the one caller who reads her own note and session.
fn is_carol(c: &Caller) -> bool {
    c.name.starts_with("a1 member")
}

/// Alice, acme's admin, signed in or through her personal key: the one caller who reads the run imported into acme.
fn is_acme_admin(c: &Caller) -> bool {
    c.name.starts_with("acme admin")
}

struct Caller {
    name: &'static str,
    bearer: String,
    kind: Kind,
}

/// The memory a caller is entitled to for a selection (`Err`: refused), per the rule in this file's header.
/// For an ingest key this is where its selection points; it reads nothing there.
fn entitled(kind: &Kind, org: Option<&str>, team: Option<&str>) -> Result<Scope, ()> {
    // An alias selects the org it is one of, and nothing more.
    let org = org.map(|o| if o == ACME_ALIAS { "acme" } else { o });
    match kind {
        Kind::Operator => match (org, team) {
            (None, None) => Ok(Scope::Org),
            _ => Err(()),
        },
        Kind::Key {
            org: own,
            team: own_team,
            ..
        } => {
            let (org, team) = match (org, team) {
                (None, None) => (Some(*own), *own_team),
                sel => sel,
            };
            if org.unwrap_or(own) != *own {
                return Err(());
            }
            match (team, own_team) {
                (None, None) => Ok(Scope::org(own).unwrap()),
                (Some(t), Some(mine)) if t == *mine => Ok(Scope::team(own, t).unwrap()),
                _ => Err(()),
            }
        }
        Kind::Person(orgs) | Kind::Personal(orgs) => {
            let org = match org {
                Some(o) => o,
                None if orgs.len() == 1 => orgs[0].0,
                None => return Err(()),
            };
            let teams = &orgs.iter().find(|(o, _)| *o == org).ok_or(())?.1;
            match team {
                None => Ok(Scope::org(org).unwrap()),
                Some(t) if teams.contains(&t) => Ok(Scope::team(org, t).unwrap()),
                Some(_) => Err(()),
            }
        }
    }
}

/// What a person of acme's not in a1 opens while acme reads a1 (`Settings::reads`) where [`entitled`] refuses
/// them: a1, read only. Nothing for anyone else (a key reads the scope it is for; another org's people, nothing).
fn through_reads(kind: &Kind, org: Option<&str>, team: Option<&str>) -> Option<Scope> {
    let org = org.map(|o| if o == ACME_ALIAS { "acme" } else { o });
    match kind {
        Kind::Person(orgs) => {
            let org = match org {
                Some(o) => o,
                None if orgs.len() == 1 => orgs[0].0,
                None => return None,
            };
            (org == "acme" && team == Some("a1") && orgs.iter().any(|(o, _)| *o == "acme"))
                .then(|| Scope::team("acme", "a1").unwrap())
        }
        _ => None,
    }
}

/// Every tag in the store, by the scope (or org profile) it belongs to.
struct Tags {
    /// Memory tags per scope: in facts and episodes, or episodes only (written by `remember_memory`).
    memory: BTreeMap<String, Vec<String>>,
    /// Tags written only as episodes (no fact), so facts queries don't return them.
    episode_only: Vec<String>,
    /// Each org's memory profile tag.
    profile: HashMap<&'static str, &'static str>,
    /// Every episode: its id, the scope it belongs to and the tag it holds.
    episodes: Vec<(String, String, String)>,
}

impl Tags {
    /// The tags a reader of `scope` may see: the scope's memory and its org's profile.
    fn of(&self, scope: &Scope) -> Vec<String> {
        let mut out = self
            .memory
            .get(&scope.to_string())
            .cloned()
            .unwrap_or_default();
        if let Some(p) = scope.org_name().and_then(|o| self.profile.get(o)) {
            out.push(p.to_string());
        }
        out
    }

    fn all(&self) -> Vec<String> {
        self.memory
            .values()
            .flatten()
            .cloned()
            .chain(self.profile.values().map(|p| p.to_string()))
            .collect()
    }

    /// The tags `body` must not hold when read as `scope` (`None`: refused, so none at all).
    fn foreign(&self, scope: Option<&Scope>) -> Vec<String> {
        let mine = scope.map(|s| self.of(s)).unwrap_or_default();
        self.all()
            .into_iter()
            .filter(|t| !mine.contains(t))
            .collect()
    }
}

/// Fails if `body` (one read path's whole answer) holds any of `foreign`. Entity ids the request itself
/// named (`asked`) may be echoed back, so they are taken out first: the facts behind them, whose values
/// carry the tag, must still not be there.
fn assert_clean(what: &str, body: &str, foreign: &[String], asked: &[String]) {
    let body = &asked
        .iter()
        .fold(body.to_string(), |b, a| b.replace(a.as_str(), "<asked>"));
    let leaked: Vec<&String> = foreign
        .iter()
        .filter(|t| body.contains(t.as_str()))
        .collect();
    assert!(leaked.is_empty(), "LEAK {what}: {leaked:?} in {body}");
}

/// Fails unless `body` holds every one of `want`.
fn assert_sees(what: &str, body: &str, want: &[String]) {
    let missing: Vec<&String> = want.iter().filter(|t| !body.contains(t.as_str())).collect();
    assert!(
        missing.is_empty(),
        "{what} should see its own {missing:?}: {body}"
    );
}

/// A session its author forgot whole ([`memstore::SESSION_FORGOTTEN`]) is hidden from the commit that says so, with what
/// lands of it later, whatever its retention, until a purge deletes its text. That hides nothing else: not another
/// person's session of the same app and id, nor the same one in another org, nor the author's own of another id or app,
/// nor a note or a fact that only names the session; and no one's word but the author's forgets it.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_session_hides_its_authors_episodes_of_it_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let open = || {
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string())
    };
    let store = open();
    store.ensure_scope(&Scope::Org).await.unwrap();
    let (acme, globex) = (Scope::org("acme").unwrap(), Scope::org("globex").unwrap());
    for scope in [&acme, &globex] {
        store.ensure_scope(scope).await.unwrap();
    }
    let part = |user: &str, of: &str, last: &str, said: &str| {
        let (app, session) = of.split_once('/').unwrap();
        let source = format!("mcp:remember_memory:{user}:memstore:transcript:{app}::{session}");
        let user = format!("user:{user}");
        let acl = match last == "t0000000000" {
            true => memstore::FORGOTTEN,
            false => user.as_str(),
        };
        Episode::sourced(&source, said.as_bytes(), &[acl])
            .version_of(&format!("transcripts/{of}/{last}"))
            .without_text_index()
    };
    let (amy, bob) = ("amy@acme.com", "bob@acme.com");
    let hers = part(amy, "chat/s-one", "00000000", "zqhers");
    let block = part(amy, "chat/s-one", "t0000000001", "zqblock");
    let mut note = Episode::sourced(
        "mcp:remember_memory:amy@acme.com:note",
        b"zqnote of transcripts/chat/s-one/t0000000001",
        &["user:amy@acme.com"],
    );
    note.document = Some("notes/chat/s-one".into());
    let others = [
        part(bob, "chat/s-one", "00000000", "zqbobs"),
        part(amy, "chat/s-on", "00000000", "zqprefix"),
        part(amy, "chat/s-two", "t0000000001", "zqtwo"),
        part(amy, "other/s-one", "00000000", "zqapp"),
        note.clone(),
    ];
    let abroad = part(amy, "chat/s-one", "00000000", "zqabroad");
    let fact =
        |of: &Episode, value: &str| Fact::new("session:s-one", "owner", value).from_episodes(&[of]);
    let mut first = vec![hers.clone(), block.clone()];
    first.extend(others.iter().cloned());
    let facts = [fact(&hers, "zqfacthers"), fact(&note, "zqfactnote")];
    store.commit(&acme, amy, &first, &facts).await.unwrap();
    store
        .commit(&globex, amy, std::slice::from_ref(&abroad), &[])
        .await
        .unwrap();
    // Every read of a state made from the last one, and of one built from nothing, sees the same.
    let sees = async |scope: &Scope, user: &str, e: &Episode| -> bool {
        let who = memstore::Principal::new(user, &["acme", "globex"]);
        let mut seen = vec![];
        for s in [&store, &open()] {
            let vis = s.fresh_visibility(scope, "main").await.unwrap();
            seen.push(vis.can_see_episode(&e.episode_id, &who));
            let session = s.pin(scope, "main").await.unwrap();
            let body = session.episode_body(s, &who, &e.episode_id).await.unwrap();
            seen.push(body.is_some());
            let held = session.held_bodies(s, &who, [&e.episode_id]).await.unwrap();
            seen.push(held.contains_key(&e.episode_id));
            let doc = e.document.as_deref().unwrap();
            let found = session.document(s, &who, doc, None).await.unwrap();
            seen.push(found.is_some_and(|(id, _, _)| id == e.episode_id));
            let rows = s
                .current_episodes_seen_where(scope, &vis, |_, _| true)
                .await
                .unwrap();
            seen.push(rows.contains_key(&e.episode_id));
        }
        assert!(
            seen.iter().all(|x| *x == seen[0]),
            "{:?}: {seen:?}",
            e.document
        );
        seen[0]
    };
    let values = async |s: &Store| -> Vec<String> {
        s.fresh_visibility(&acme, "main").await.unwrap();
        let who = memstore::Principal::new(amy, &["acme"]);
        let facts = s.read(&acme, &who, None).await.unwrap();
        let mut v: Vec<String> = facts.iter().map(|f| f.value.to_string()).collect();
        v.sort();
        v
    };
    assert!(sees(&acme, amy, &hers).await && sees(&acme, amy, &block).await);
    assert_eq!(values(&store).await, ["zqfacthers", "zqfactnote"]);
    // Branches read what main forgot as main does: one made (and read) before the forget, and one made after it.
    let on_branch = async |branch: &str, user: &str, e: &Episode| -> bool {
        let who = memstore::Principal::new(user, &["acme"]);
        let mut seen = vec![];
        for s in [&store, &open()] {
            let vis = s.fresh_visibility(&acme, branch).await.unwrap();
            seen.push(vis.can_see_episode(&e.episode_id, &who));
            let session = s.pin(&acme, branch).await.unwrap();
            let body = session.episode_body(s, &who, &e.episode_id).await.unwrap();
            seen.push(body.is_some());
        }
        assert!(seen.iter().all(|x| *x == seen[0]), "{branch}: {seen:?}");
        seen[0]
    };
    store.create_branch(&acme, "before", amy).await.unwrap();
    assert!(on_branch("before", amy, &hers).await && on_branch("before", amy, &block).await);
    // Bob's word forgets his own session of that id, and of one he never had, nothing.
    let marks = [
        part(bob, "chat/s-two", "t0000000000", "Forgotten."),
        part(amy, "chat/s-one", "t0000000000", "Forgotten."),
    ];
    store.commit(&acme, bob, &marks[..1], &[]).await.unwrap();
    assert!(sees(&acme, amy, &others[2]).await, "bob forgot hers");
    store.commit(&acme, amy, &marks[1..], &[]).await.unwrap();
    let rest = async || {
        for e in &others {
            let user = if e.source.contains(bob) { bob } else { amy };
            assert!(sees(&acme, user, e).await, "hidden too: {:?}", e.source);
        }
        assert!(sees(&globex, amy, &abroad).await, "hidden in another org");
        for s in [&store, &open()] {
            assert_eq!(values(s).await, ["zqfactnote"]);
        }
    };
    assert!(!sees(&acme, amy, &hers).await && !sees(&acme, amy, &block).await);
    rest().await;
    let kept = on_branch("before", amy, &hers).await || on_branch("before", amy, &block).await;
    assert!(!kept, "a branch made before the forget reads it");
    // What a server that hadn't heard lands later, of either kind.
    let late = [
        part(amy, "chat/s-one", "00000007", "zqlate"),
        part(amy, "chat/s-one", "t0000000201", "zqlateblock"),
    ];
    store.commit(&acme, amy, &late[..1], &[]).await.unwrap();
    assert!(!sees(&acme, amy, &late[0]).await, "a late part is read");
    store.commit(&acme, amy, &late[1..], &[]).await.unwrap();
    for e in &late {
        assert!(!sees(&acme, amy, e).await, "a late part is read");
    }
    rest().await;
    store.create_branch(&acme, "after", amy).await.unwrap();
    for branch in ["before", "after"] {
        let late = part(
            amy,
            "chat/s-one",
            "00000009",
            &format!("zqlate on {branch}"),
        );
        store
            .commit_on(&acme, branch, amy, std::slice::from_ref(&late), &[])
            .await
            .unwrap();
        for e in [&hers, &block, &late] {
            assert!(
                !on_branch(branch, amy, e).await,
                "{branch} reads {:?}",
                e.document
            );
        }
        for e in &others {
            let user = if e.source.contains(bob) { bob } else { amy };
            assert!(
                on_branch(branch, user, e).await,
                "{branch} hides {:?}",
                e.source
            );
        }
    }
    // A session deleted by its source, so that what is written again is current, and then forgotten.
    let both = part(amy, "chat/s-both", "00000000", "zqboth");
    let one = std::slice::from_ref(&both);
    store.commit(&acme, amy, one, &[]).await.unwrap();
    let released = store.retract_released(&acme, "admin", &both.source).await;
    assert_eq!(released.unwrap(), std::slice::from_ref(&both.episode_id));
    let mark = part(amy, "chat/s-both", "t0000000000", "Forgotten.");
    store.commit(&acme, amy, &[mark], &[]).await.unwrap();
    // A purge deletes the text of all of it and of nothing else, at once, though it was put just now. What says it was
    // forgotten outlives it, and every policy: what lands after that is hidden like the rest.
    let gone = store.purge_retracted_in(&acme.namespace()).await.unwrap();
    assert_eq!(gone.episodes, 7);
    let store = open();
    let stored = async |e: &Episode| {
        let ids = vec![e.episode_id.clone()];
        !store.episode_bodies(&acme, ids).await.unwrap().is_empty()
    };
    for e in [&hers, &block, &late[0], &late[1], &both] {
        assert!(!stored(e).await, "{:?} still stored", e.document);
    }
    for e in &others {
        assert!(stored(e).await, "{:?} went too", e.document);
    }
    // Nor does deleting it all by its source take the marker.
    let by_source = memstore::AclTarget::Source(hers.source.clone());
    store
        .retract_all(&acme, "admin", &[by_source])
        .await
        .unwrap();
    store.purge_retracted_in(&acme.namespace()).await.unwrap();
    let store = open();
    let policy = memstore::retention::Retention::parse(&["=1d".into()]).unwrap();
    store.set_retention(&acme, "admin", &policy).await.unwrap();
    let mut old = part(amy, "chat/s-old", "t0000000000", "Forgotten.");
    old.occurred_at = chrono::Utc::now().timestamp_micros() - 100 * 86_400_000_000;
    store.commit(&acme, amy, &[old], &[]).await.unwrap();
    store.purge_retracted_in(&acme.namespace()).await.unwrap();
    let store = open();
    let after = [
        part(amy, "chat/s-one", "00000008", "zqafter"),
        part(amy, "chat/s-old", "00000000", "zqold"),
        part(amy, "chat/s-new", "00000000", "zqnew"),
    ];
    store.commit(&acme, amy, &after, &[]).await.unwrap();
    let who = memstore::Principal::new(amy, &["acme"]);
    let vis = store.fresh_visibility(&acme, "main").await.unwrap();
    let read = after
        .each_ref()
        .map(|e| vis.can_see_episode(&e.episode_id, &who));
    assert_eq!(read, [false, false, true]);
}

/// The other name acme goes by (`set_names`): selecting it is selecting acme, for every caller on every path.
const ACME_ALIAS: &str = "acme_co";

/// Commits the held session rows. A flush takes every test's in this process, and fails where it wrote none and a
/// test that ended left rows for a catalog that is gone with its folder: only that is let pass, never a failure on
/// this test's catalog, in `dir`.
async fn flush_sessions(dir: &std::path::Path) {
    if let Err(e) = memstore::sessions::flush().await {
        let e = format!("{e:#}");
        let mine = dir.file_name().unwrap().to_str().unwrap();
        assert!(
            e.contains("No such file or directory") && !e.contains(mine),
            "the session rows weren't committed: {e}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_read_path_returns_memory_from_outside_the_callers_scope() {
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    // Its own index, not the default location every other test (and test run) on this machine shares.
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    // Bound here and handed over: a port picked and bound later could be taken in between by a test of
    // another run, whose server would then answer this one's requests.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // Callers may select nothing (the operator then reads the served scope); people and keys never fall
    // back to it.
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog),
            index_base: Some(store.index_base().to_string()),
            token_auth: Some(auth),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while CLIENT.get(s).send().await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // The operator sets up both orgs, their teams, members, profiles and keys through `/admin`.
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "create_team", "org": "acme", "team": "a1"}),
        json!({"op": "create_team", "org": "acme", "team": "a2"}),
        json!({"op": "invite", "org": "acme", "members": [
            {"user": "bob@acme.com"},
            {"user": "carol@acme.com", "teams": ["a1"]},
            {"user": "carol+work@acme.com"},
            {"user": "dan@acme.com", "teams": ["a2"]}]}),
        json!({"op": "set_profile", "org": "acme", "profile": {"description": "xprofalpha"}}),
        json!({"op": "set_names", "org": "acme", "aliases": [ACME_ALIAS]}),
        json!({"op": "create_org", "org": "globex", "admin": "gary@globex.com"}),
        json!({"op": "create_team", "org": "globex", "team": "b1"}),
        json!({"op": "invite", "org": "globex", "members": [{"user": "erin@globex.com", "teams": ["b1"]}]}),
        json!({"op": "set_profile", "org": "globex", "profile": {"description": "xprofbeta"}}),
    ] {
        admin(s, change).await;
    }
    let key = |org: &str, name: &str, team: Option<&str>, role: &str| {
        let k = format!("msk_{}{}", uuid::Uuid::new_v4().simple(), name);
        let change = json!({"op": "create_key", "org": org, "name": name, "team": team, "role": role,
                            "key": k});
        (k, change)
    };
    let (a_reader, c1) = key("acme", "dash", None, "reader");
    let (a1_reader, c2) = key("acme", "ci_a1", Some("a1"), "reader");
    let (a_ingest, c3) = key("acme", "feed", None, "ingest");
    let (b_writer, c4) = key("globex", "bot", None, "writer");
    for c in [c1, c2, c3, c4] {
        admin(s, c).await;
    }

    // Each scope's memory, with a tag of its own.
    let scopes = [
        (Scope::Org, "xserved"),
        (Scope::org("acme").unwrap(), "xorgalpha"),
        (Scope::team("acme", "a1").unwrap(), "xteamalpha1"),
        (Scope::team("acme", "a2").unwrap(), "xteamalpha2"),
        (Scope::org("globex").unwrap(), "xorgbeta"),
        (Scope::team("globex", "b1").unwrap(), "xteambeta1"),
    ];
    let mut tags = Tags {
        memory: BTreeMap::new(),
        episode_only: vec![],
        profile: HashMap::from([("acme", "xprofalpha"), ("globex", "xprofbeta")]),
        episodes: vec![],
    };
    for (scope, tag) in &scopes {
        store
            .set_schema(scope, "main", "test", &owners_schema(), false)
            .await
            .unwrap();
        let id = seed(&store, scope, tag).await;
        tags.memory
            .entry(scope.to_string())
            .or_default()
            .push(tag.to_string());
        tags.episodes.push((id, scope.to_string(), tag.to_string()));
    }
    // And memories agents wrote over MCP: a team member into her team, the ingest key into its org, the other
    // org's writer key into its org.
    let carol = id_token(&issuer, "carol@acme.com");
    for (bearer, sel, tag, scope) in [
        (
            carol.as_str(),
            "?org=acme&team=a1",
            "xnotealpha1",
            "team:acme/a1",
        ),
        (a_ingest.as_str(), "", "xfeedalpha", "org:acme"),
        (b_writer.as_str(), "", "xwritebeta", "org:globex"),
    ] {
        let note =
            json!({"source": "test", "body": format!("{tag} owner remembered"), "for": "team"});
        let (_, raw) = mcp_call(s, sel, bearer, "remember_memory", note).await;
        let (text, failed) = tool_text(&raw);
        assert!(
            !failed && text.contains(&format!("remembered in {scope}")),
            "{raw}"
        );
        let id = text
            .split("episode ")
            .nth(1)
            .and_then(|t| t.split(',').next())
            .unwrap()
            .to_string();
        tags.memory
            .entry(scope.to_string())
            .or_default()
            .push(tag.into());
        tags.episode_only.push(tag.into());
        tags.episodes.push((id, scope.to_string(), tag.to_string()));
    }
    // What a person tells their agent is theirs alone by default (`for` "me", the server naming their entry):
    // no one else, in their team or not, reads it on any path.
    let note = json!({"source": "test", "body": format!("{PRIVATE} carol's own preference")});
    let (_, raw) = mcp_call(s, "?org=acme&team=a1", &carol, "remember_memory", note).await;
    let (text, failed) = tool_text(&raw);
    assert!(
        !failed && text.contains("visible to user:carol@acme.com"),
        "{raw}"
    );
    // An application's agent traces, sent over OTLP (`/v1/traces`) with the org's ingest key, reach only the readers
    // the sender names in `x-memstore-readers`: here carol alone. OTLP carries no readers, so a batch naming none, or
    // everyone, is refused, and only an ingest key sends one: not a reader key, another org's writer key or a person.
    let export = otlp_export(TRACE);
    let send = |bearer: String, readers: &'static str| {
        let export = export.clone();
        async move {
            let r = CLIENT
                .post(format!("{s}/v1/traces"))
                .bearer_auth(bearer)
                .header("content-type", "application/json")
                .header("x-memstore-readers", readers)
                .body(export.to_string())
                .send()
                .await
                .unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        }
    };
    for (bearer, readers, want) in [
        (a_ingest.clone(), "", 400),
        (a_ingest.clone(), "*", 400),
        (a_reader.clone(), "user:carol@acme.com", 403),
        (b_writer.clone(), "user:carol@acme.com", 403),
        (carol.clone(), "user:carol@acme.com", 403),
    ] {
        let (status, raw) = send(bearer, readers).await;
        assert_eq!(status, want, "traces for {readers:?}: {raw}");
    }
    let (status, raw) = send(a_ingest.clone(), "user:carol@acme.com").await;
    assert_eq!(status, 200, "{raw}");
    // A member's personal ingest key (`init`'s, for their coding agent's export): carol makes her own, signed in as
    // herself, and it sends her traces to her alone, to `/v1/traces` and `/v1/logs` only. Naming anyone else as a
    // reader, or a source, is refused when it is made; a person of another org makes none in acme; and an export it
    // sends naming anyone but carol, or everyone, is refused, as are `/ingest` and every read.
    let carol_otel = format!("msk_{}carolotel", uuid::Uuid::new_v4().simple());
    let expires = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        + 86_400;
    let personal = |name: &str, key: &str, extra: Value| {
        let mut c = json!({"op": "create_key", "org": "acme", "name": name, "role": "ingest",
                           "personal": true, "key": key, "expires_at": expires});
        for (k, v) in extra.as_object().unwrap() {
            c[k] = v.clone();
        }
        c
    };
    let other = || format!("msk_{}other", uuid::Uuid::new_v4().simple());
    for (bearer, change, want) in [
        (
            carol.clone(),
            personal(
                "otel_dan",
                &other(),
                json!({"readers": ["user:dan@acme.com"]}),
            ),
            400,
        ),
        (
            carol.clone(),
            personal("otel_src", &other(), json!({"sources": ["email:"]})),
            400,
        ),
        (
            id_token(&issuer, "erin@globex.com"),
            personal("otel_erin", &other(), json!({})),
            403,
        ),
        (
            carol.clone(),
            personal("otel_carol", &carol_otel, json!({})),
            200,
        ),
    ] {
        let (status, body) = post(&format!("{s}/admin?org=acme"), &bearer, &change).await;
        assert_eq!(status, want, "{change}: {body}");
    }
    for (readers, want) in [
        ("user:dan@acme.com", 403),
        ("user:carol@acme.com,user:dan@acme.com", 403),
        ("*", 403),
        ("user:carol@acme.com", 200),
        ("", 200),
    ] {
        let (status, raw) = send(carol_otel.clone(), readers).await;
        assert_eq!(
            status, want,
            "carol's personal key, traces for {readers:?}: {raw}"
        );
    }
    let body = json!({"episodes": [{"source": "doc:carol", "body": "x", "acl": ["user:carol@acme.com"], "occurred_at": 1_765_400_000_000_000i64}]});
    let (status, raw) = post(&format!("{s}/ingest"), &carol_otel, &body).await;
    assert_eq!(
        status, 403,
        "carol's personal ingest key through /ingest: {raw}"
    );
    let (status, raw) = post(&format!("{s}/search"), &carol_otel, &json!({"query": "x"})).await;
    assert_eq!(status, 403, "carol's personal ingest key reading: {raw}");
    // Not an org's own ingest key: it manages no installations (answered before every other route).
    let (status, raw) = post(
        &format!("{s}/installations"),
        &carol_otel,
        &json!({"op": "list"}),
    )
    .await;
    assert_eq!(
        status, 401,
        "carol's personal ingest key on /installations: {raw}"
    );
    // Made a viewer, carol only reads: her key sends nothing until she may write again.
    let role =
        |r: &str| json!({"op": "add_member", "org": "acme", "user": "carol@acme.com", "role": r});
    let (status, raw) = post(&format!("{s}/admin"), ADMIN_KEY, &role("viewer")).await;
    assert_eq!(status, 200, "carol made a viewer: {raw}");
    let (status, raw) = send(carol_otel.clone(), "user:carol@acme.com").await;
    assert_eq!(status, 403, "a viewer's personal ingest key: {raw}");
    let (status, raw) = post(&format!("{s}/admin"), ADMIN_KEY, &role("member")).await;
    assert_eq!(status, 200, "carol a member again: {raw}");
    let (status, raw) = send(carol_otel.clone(), "user:carol@acme.com").await;
    assert_eq!(
        status, 200,
        "carol's personal ingest key, a member again: {raw}"
    );
    // An ingest key made with readers names them for every export it sends, as a tracing platform's project key
    // does: the exporter sends the key alone, and what it sends reaches carol alone, as above (every other caller
    // below is refused the trace). An export's x-memstore-readers may narrow the key's readers, never widen them:
    // naming anyone else, or everyone, is refused. Readers go on an ingest key only, and never name everyone.
    let a_traces = format!("msk_{}traces", uuid::Uuid::new_v4().simple());
    for (change, want) in [
        (
            json!({"op": "create_key", "org": "acme", "name": "traces_all", "role": "ingest",
                   "key": format!("msk_{}all", uuid::Uuid::new_v4().simple()), "readers": ["*"]}),
            400,
        ),
        (
            json!({"op": "create_key", "org": "acme", "name": "dash_readers", "role": "reader",
                   "key": format!("msk_{}dr", uuid::Uuid::new_v4().simple()),
                   "readers": ["user:carol@acme.com"]}),
            400,
        ),
        (
            json!({"op": "create_key", "org": "acme", "name": "traces", "role": "ingest",
                   "key": a_traces, "readers": ["user:carol@acme.com"]}),
            200,
        ),
    ] {
        let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &change).await;
        assert_eq!(status, want, "{change}: {body}");
    }
    for (readers, want) in [
        ("user:dan@acme.com", 403),
        ("user:carol@acme.com,user:dan@acme.com", 403),
        ("*", 403),
        ("", 200),
        ("user:carol@acme.com", 200),
    ] {
        let (status, raw) = send(a_traces.clone(), readers).await;
        assert_eq!(
            status, want,
            "traces with the key's readers, naming {readers:?}: {raw}"
        );
    }
    // The same bound holds the key's `/ingest`: an episode it writes reaches some of its readers only.
    for (acl, want) in [
        (json!(["user:dan@acme.com"]), 403),
        (json!(["user:carol@acme.com"]), 200),
    ] {
        let body = json!({"episodes": [{"source": "doc:traces-key", "body": format!("{TRACE} through ingest"), "acl": acl, "occurred_at": 1_765_400_000_000_000i64}]});
        let (status, raw) = post(&format!("{s}/ingest"), &a_traces, &body).await;
        assert_eq!(
            status, want,
            "/ingest with the key's readers, acl {acl}: {raw}"
        );
    }
    // Kept, and found by the one reader it names (with the next build of what she sees): its episode, by the id her
    // search cites, is then asked for by every caller below.
    let start = Instant::now();
    let trace_episode = loop {
        let (_, raw) = mcp_call(
            s,
            "?org=acme",
            &carol,
            "search_memory",
            json!({"query": "refund my order"}),
        )
        .await;
        let (text, _) = tool_text(&raw);
        let id = text.contains(TRACE).then(|| {
            // Its sources listed as `e1 <id> agent_trace`.
            text.lines()
                .map(|l| l.split_whitespace().collect::<Vec<_>>())
                .find(|w| w.len() == 3 && w[2] == "agent_trace")
                .map(|w| w[1].to_string())
        });
        if let Some(Some(id)) = id {
            break id;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "carol never found the trace she may read: {text}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    // Carol says the trace's verdict was wrong (`/traces/feedback`): her note names the trace's tag, so it reaching
    // anyone who can't read the trace, on any read below, is a leak.
    let (status, raw) = post(
        &format!("{s}/traces/feedback?org=acme"),
        &carol,
        &json!({"trace_id": OTEL_TRACE, "value": "bad", "note": format!("{TRACE} the verdict was wrong")}),
    )
    .await;
    assert_eq!(status, 200, "carol's feedback on her trace: {raw}");
    let person = |email: &str| id_token(&issuer, email);
    // The same export, word for word, sent to two sets of readers is two copies, each its own readers' alone: Carol,
    // who was sent it first, still reads hers once Dan is sent his, and each reads one copy, never the other's. (An
    // episode's id covers who sent it and to whom, not only its words: the second never takes over the first's
    // readers.) Ids of its own, so no other read below finds it.
    let (same_trace, same_other) = (
        "5a5e0a5e0a5e0a5e0a5e0a5e0a5e0a5e",
        "5a5e1a5e1a5e1a5e1a5e1a5e1a5e1a5e",
    );
    let same = otlp_export("xotelsame")
        .to_string()
        .replace(OTEL_TRACE, same_trace)
        .replace("6c9fa0c0f1e2d3b4a5968778695a4b3c", same_other)
        // A prompt version of its own: who reads Carol's version is checked below.
        .replace(r#""stringValue":"v7""#, r#""stringValue":"vsame""#);
    // And two more spans of that trace sent to Dan alone: the list counts them in his, not in Carol's.
    let dans = same.replace("eee19b7ec3c1b17", "eee19b7ec3c1b18");
    for (readers, export) in [
        ("user:carol@acme.com", &same),
        ("user:dan@acme.com", &same),
        ("user:dan@acme.com", &dans),
    ] {
        let r = CLIENT
            .post(format!("{s}/v1/traces"))
            .bearer_auth(&a_ingest)
            .header("content-type", "application/json")
            .header("x-memstore-readers", readers)
            .body(export.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
    }
    for (who, want) in [
        ("carol@acme.com", 2),
        ("dan@acme.com", 4),
        ("bob@acme.com", 0),
        ("erin@globex.com", 0),
    ] {
        let start = Instant::now();
        loop {
            let (_, raw) = post(
                &format!("{s}/browse?org=acme"),
                &person(who),
                &json!({"op": "otel_trace", "trace_id": same_trace}),
            )
            .await;
            let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
            let n = v["spans"].as_array().map_or(0, Vec::len);
            if n == want {
                break;
            }
            assert!(
                n < want && start.elapsed() < Duration::from_secs(30),
                "{who} reads {n} spans of the export sent to carol and to dan, not {want}: {raw}"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        // Listed with the spans they read counted, and to who reads none of it as if never sent.
        let (status, raw) = post(
            &format!("{s}/browse?org=acme"),
            &person(who),
            &json!({"op": "otel_traces"}),
        )
        .await;
        let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        let row = v["traces"]
            .as_array()
            .and_then(|t| t.iter().find(|t| t["trace_id"] == same_trace));
        let counted = row.map_or(0, |t| t["spans"].as_u64().unwrap());
        assert_eq!(counted, want as u64, "{who}'s list ({status}): {raw}");
    }
    // Aliases take names from everyone's: an org's own admin can't give it one, or point one at it.
    for (who, org) in [("alice@acme.com", "acme"), ("gary@globex.com", "globex")] {
        let (status, body) = post(
            &format!("{s}/admin"),
            &person(who),
            &json!({"op": "set_names", "org": org, "aliases": ["initech"]}),
        )
        .await;
        assert_eq!(status, 403, "{who} gave {org} an alias: {body}");
    }
    // A session is its owner's alone, though it lives in the org's memory: its transcript reaches no one else on
    // any path (by id included), and no one else, in the org or not, can advise in it, keep in it or end it.
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &carol,
        "start_session",
        json!({"question": format!("{SESSION} plan the launch")}),
    )
    .await;
    let (text, failed) = tool_text(&raw);
    assert!(!failed, "{raw}");
    let sid = serde_json::from_str::<Value>(&text).unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    // A session its owner names (a harness's own session id) is opened by its first step, and is as much theirs.
    let named = "carol-named-session-01";
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &carol,
        "get_advice",
        json!({"session_id": named, "question": format!("{SESSION} next"), "moment": "done"}),
    )
    .await;
    assert!(!tool_text(&raw).1, "{raw}");
    for other in ["alice@acme.com", "bob@acme.com", "erin@globex.com"] {
        for (tool, args) in [
            ("get_advice", json!({"session_id": sid, "question": "next"})),
            (
                "get_advice",
                json!({"session_id": sid, "question": "-", "event": {"kind": "stop"},
                       "conversation_so_far": "User: planted"}),
            ),
            (
                "end_session",
                json!({"session_id": sid, "transcript": "User: planted"}),
            ),
        ] {
            let (_, raw) = mcp_call(s, "?org=acme", &person(other), tool, args).await;
            // Refused as a session that isn't theirs (or, outside the org, before it), not for any other reason.
            let (text, failed) = tool_text(&raw);
            assert!(
                (failed && text.contains("that you started"))
                    || raw.contains(&format!("{other} is not a member of org acme")),
                "{other} {tool} in carol's session: {raw}"
            );
            assert!(!text.contains(SESSION), "{other} {tool}: {raw}");
        }
        // Naming carol's name for a session reaches a session of their own, never hers.
        let (_, raw) = mcp_call(
            s,
            "?org=acme",
            &person(other),
            "end_session",
            json!({"session_id": named, "transcript": "User: planted", "outcome": "planted"}),
        )
        .await;
        assert!(!raw.contains(SESSION), "{other} ending carol's name: {raw}");
        // Nor does a session of theirs follow hers as the next task of a conversation (`after`, which takes its arm),
        // nor do the hooks' task check (`turn`, on `/mcp/hook`) read hers: both refused as not theirs.
        let (_, raw) = mcp_call(
            s,
            "?org=acme",
            &person(other),
            "start_session",
            json!({"context": "the next task", "thread": "carol-thread", "after": sid, "from": 7}),
        )
        .await;
        let (text, failed) = tool_text(&raw);
        assert!(
            (failed && text.contains("that you started"))
                || raw.contains(&format!("{other} is not a member of org acme")),
            "{other} following carol's session: {raw}"
        );
        let turn = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": "get_advice", "arguments": {
                              "session_id": sid, "question": "now something else entirely",
                              "max_chars": 7_500, "turn": {"earlier": ["planted"], "last_answer": "planted"}}}});
        let (_, raw) = post(&format!("{s}/mcp/hook?org=acme"), &person(other), &turn).await;
        let (text, failed) = tool_text(&raw);
        assert!(
            (failed && text.contains("that you started"))
                || raw.contains(&format!("{other} is not a member of org acme")),
            "{other}'s task check in carol's session: {raw}"
        );
        assert!(
            !text.contains(SESSION) && !raw.contains("new_task"),
            "{other} task check: {raw}"
        );
    }
    // Carol's own session follows hers only in the same conversation: hers here names none, so no thread is it.
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &carol,
        "start_session",
        json!({"context": "the next task", "thread": "carol-thread", "after": sid}),
    )
    .await;
    let (text, failed) = tool_text(&raw);
    assert!(
        failed && text.contains("in this conversation"),
        "carol following her session from another conversation: {raw}"
    );
    // An address with a plus tag is a person of its own, as much as any: she opens and ends her own session, and
    // she and the untagged address never reach each other's, whichever names whose.
    let tagged = person("carol+work@acme.com");
    let tagged_mark = "xtaggedsession";
    let hers_named = "tagged-named-session-01";
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &tagged,
        "get_advice",
        json!({"session_id": hers_named, "question": format!("{tagged_mark} next"), "moment": "done"}),
    )
    .await;
    assert!(
        !tool_text(&raw).1,
        "a plus-tagged member's own session: {raw}"
    );
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &tagged,
        "end_session",
        json!({"session_id": hers_named, "transcript": format!("User: {tagged_mark} plan"),
               "outcome": format!("{tagged_mark} done")}),
    )
    .await;
    assert!(
        !tool_text(&raw).1,
        "a plus-tagged member ends her own session: {raw}"
    );
    // The tagged one, in carol's session: refused as not hers.
    for (tool, args) in [
        ("get_advice", json!({"session_id": sid, "question": "next"})),
        (
            "end_session",
            json!({"session_id": sid, "transcript": "User: planted"}),
        ),
    ] {
        let (_, raw) = mcp_call(s, "?org=acme", &tagged, tool, args).await;
        let (text, failed) = tool_text(&raw);
        assert!(
            failed && text.contains("that you started"),
            "carol+work {tool} in carol's session: {raw}"
        );
        assert!(!text.contains(SESSION), "carol+work {tool}: {raw}");
    }
    // Each naming the other's name reaches a session of her own, never the other's.
    for (who, name, theirs) in [(&carol, hers_named, tagged_mark), (&tagged, named, SESSION)] {
        let (_, raw) = mcp_call(
            s,
            "?org=acme",
            who,
            "end_session",
            json!({"session_id": name, "transcript": "User: planted", "outcome": "planted"}),
        )
        .await;
        assert!(
            !tool_text(&raw).1 && !raw.contains(theirs),
            "ending the other's name {name}: {raw}"
        );
    }
    // With a connector's costly answer marked in it (as the hook marks one): its connector and size reach the
    // tally of what agents paid connectors for, and only who reads every person's sessions sees it there.
    let transcript = format!(
        "User: {SESSION} plan the launch\n  tool mcp__carolconn__read_plan {{\"id\":\"1\"}}\n    -> [4200 tok] \
         {SESSION} the plan\nClaude: {SESSION} launch planned"
    );
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &carol,
        "end_session",
        json!({"session_id": sid, "transcript": transcript, "outcome": format!("{SESSION} planned")}),
    )
    .await;
    assert!(!tool_text(&raw).1, "{raw}");
    // Session rows are held and committed in batches: what the log holds once they are.
    flush_sessions(dir.path()).await;
    // The server committed them; this test's own store reads them once its cached tables catch up with the
    // server's commit (as any other reader's would), not necessarily at once.
    let start = Instant::now();
    let logged = loop {
        let logged = memstore::qa_log::list(&store, &Scope::org("acme").unwrap(), None)
            .await
            .unwrap();
        let both = logged
            .iter()
            .any(|l| l.answer_id == sid && !l.episodes.is_empty())
            && logged
                .iter()
                .any(|l| l.answer_id.starts_with(&format!("{named}.")));
        if both || start.elapsed() > Duration::from_secs(30) {
            break logged;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let hers: Vec<_> = logged
        .iter()
        .filter(|l| l.answer_id.starts_with(&format!("{named}.")) && l.asker == "carol@acme.com")
        .collect();
    assert_eq!(hers.len(), 1, "carol's named session: {logged:?}");
    // What agents paid connectors for: acme's admin reads every person's (carol's among them), carol her own, a
    // member only their own (none of carol's), and nobody outside acme reads acme's at all. Names and counts alone.
    let paid = |bearer: String| {
        let s = s.to_string();
        async move {
            post(
                &format!("{s}/browse?org=acme"),
                &bearer,
                &json!({"op": "connector_answers", "days": 7}),
            )
            .await
        }
    };
    let (status, raw) = paid(person("alice@acme.com")).await;
    assert_eq!(status, 200, "acme's admin: {raw}");
    let got: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(got["of"], "everyone", "{raw}");
    assert!(
        raw.contains("carolconn"),
        "acme's admin doesn't see carol's connector: {raw}"
    );
    assert!(
        !raw.contains(SESSION),
        "the tally carries what came back: {raw}"
    );
    let (status, raw) = paid(carol.clone()).await;
    assert_eq!(status, 200, "carol: {raw}");
    assert!(
        raw.contains("carolconn") && raw.contains("\"of\":\"you\""),
        "carol's own: {raw}"
    );
    let (status, raw) = paid(person("bob@acme.com")).await;
    assert_eq!(status, 200, "a member: {raw}");
    assert!(
        raw.contains("\"of\":\"you\"") && !raw.contains("carolconn"),
        "a member read carol's connector answers: {raw}"
    );
    let (status, raw) = paid(person("erin@globex.com")).await;
    assert!(
        (400..500).contains(&status) && !raw.contains("carolconn"),
        "another org's member read acme's connector answers: {status} {raw}"
    );
    // One agent's sessions as a list (`agent_sessions`): what each asked, so its person's alone. Carol reads her own;
    // a member, acme's admin and another org's member never read hers there.
    let agent_mark = "xagentsessionprivate";
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &carol,
        "start_session",
        json!({"harness": "isocode", "question": format!("{agent_mark} fix the build")}),
    )
    .await;
    let (text, failed) = tool_text(&raw);
    assert!(!failed, "{raw}");
    let agent_sid = serde_json::from_str::<Value>(&text).unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    // Ended by her hooks (`/mcp/hook`), with the name her harness gave the conversation: the row is titled by it, and
    // the name is hers alone as the question is.
    let name_mark = "xagentsessionname";
    let (_, raw) = mcp_call(
        s,
        "/hook?org=acme",
        &carol,
        "end_session",
        json!({"session_id": agent_sid, "transcript": format!("User: {agent_mark} fix the build"),
               "outcome": "fixed", "name": format!("{agent_mark} {name_mark}")}),
    )
    .await;
    assert!(!tool_text(&raw).1, "{raw}");
    flush_sessions(dir.path()).await;
    // One agent's, or every agent's (null).
    let listed = |bearer: String, harness: Value| {
        let s = s.to_string();
        async move {
            post(
                &format!("{s}/browse?org=acme"),
                &bearer,
                &json!({"op": "agent_sessions", "harness": harness, "days": 7}),
            )
            .await
        }
    };
    let start = Instant::now();
    loop {
        let (status, raw) = listed(carol.clone(), json!("isocode")).await;
        assert_eq!(status, 200, "carol's own agent sessions: {raw}");
        if raw.contains(name_mark) {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "carol doesn't see her own agent session by its name: {raw}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let (_, raw) = listed(carol.clone(), Value::Null).await;
    assert!(raw.contains(name_mark), "carol's own of every agent: {raw}");
    for harness in [json!("isocode"), Value::Null] {
        for who in ["bob@acme.com", "alice@acme.com"] {
            let (status, raw) = listed(person(who), harness.clone()).await;
            assert_eq!(status, 200, "{who}: {raw}");
            assert!(
                !raw.contains(agent_mark) && !raw.contains(name_mark),
                "{who} read carol's agent session: {raw}"
            );
        }
        let (status, raw) = listed(person("erin@globex.com"), harness).await;
        assert!(
            (400..500).contains(&status) && !raw.contains(agent_mark) && !raw.contains(name_mark),
            "another org's member read acme's agent sessions: {status} {raw}"
        );
    }
    // Everyone's sessions (`whose: "all"`, of every agent, or one person's): acme's admin reads carol's there, each
    // row saying whose, while the org shows its people's activity; not once it keeps it to themselves. A member and
    // another org's member never do.
    let everyones = |bearer: String, pick: Value| {
        let s = s.to_string();
        async move {
            let mut req = json!({"op": "agent_sessions", "whose": "all", "days": 7});
            if !pick.is_null() {
                req["user"] = pick;
            }
            post(&format!("{s}/browse?org=acme"), &bearer, &req).await
        }
    };
    // Who taught the team's advice that helped others (`/admin {op: "contributors"}`), as the advice trail: acme's
    // admin alone, and only while the org shows its people's activity.
    let contributors = |bearer: String| {
        let s = s.to_string();
        async move {
            post(
                &format!("{s}/admin?org=acme"),
                &bearer,
                &json!({"op": "contributors", "org": "acme", "days": 7}),
            )
            .await
        }
    };
    // One of bob's begun before the window and used in it, which counts there by the days of its calls.
    let earlier = "xusedlater";
    let date = |ago: i64| {
        (chrono::Utc::now() - chrono::Duration::days(ago))
            .format("%Y-%m-%d")
            .to_string()
    };
    let count = json!({"input": 40, "output": 4, "calls": 1});
    let (status, raw) = post(
        &format!("{s}/sessions/end?org=acme"),
        &person("bob@acme.com"),
        &json!({"session_id": uuid::Uuid::new_v4().to_string(), "harness": "isocode", "task": "a long one",
                "transcript": "User: a long one\nAssistant: done", "outcome": "done",
                "occurred_at": memstore::now_micros() - 20 * 86_400_000_000,
                "usage": {"models": {earlier: count}, "days": {date(1): {earlier: count}}, "tool_calls": 0}}),
    )
    .await;
    assert_eq!(status, 200, "bob's earlier session: {raw}");
    // Usage by person (`team_usage`), summed from the same sessions: everyone's for acme's admin while the org shows
    // its people's activity, and the reader's own alone for anyone else, whatever the request says.
    let usage = |bearer: String, more: Value| {
        let s = s.to_string();
        async move {
            let mut req = json!({"op": "team_usage", "days": 7});
            for (k, v) in more.as_object().into_iter().flatten() {
                req[k] = v.clone();
            }
            post(&format!("{s}/browse?org=acme"), &bearer, &req).await
        }
    };
    let usage_of = |raw: &str, user: &str| {
        let v: Value = serde_json::from_str(raw).unwrap_or_default();
        v["people"].as_array().is_some_and(|p| {
            p.iter()
                .any(|p| p["user"] == user && p["sessions"].as_u64() > Some(0))
        })
    };
    for activity in [false, true] {
        admin(
            s,
            json!({"op": "set_settings", "org": "acme", "settings": {"activity": activity}}),
        )
        .await;
        let (status, raw) = usage(person("alice@acme.com"), Value::Null).await;
        match activity {
            true => assert!(
                status == 200
                    && raw.contains("\"of\":\"everyone\"")
                    && raw.contains(earlier)
                    && usage_of(&raw, "carol@acme.com"),
                "acme's admin reads everyone's usage: {status} {raw}"
            ),
            false => assert!(
                status == 200
                    && raw.contains("\"of\":\"you\"")
                    && !raw.contains(earlier)
                    && !raw.contains("carol@acme.com"),
                "acme's admin read carol's usage with activity off: {status} {raw}"
            ),
        }
        let (status, raw) = contributors(person("alice@acme.com")).await;
        match activity {
            true => assert!(
                status == 200 && raw.contains("\"top_sessions\""),
                "acme's admin reads its contributors: {status} {raw}"
            ),
            false => assert!(
                (400..500).contains(&status) && !raw.contains("carol@acme.com"),
                "acme's admin read its contributors with activity off: {status} {raw}"
            ),
        }
        let (status, raw) = everyones(person("alice@acme.com"), Value::Null).await;
        if activity {
            assert!(
                status == 200
                    && raw.contains(name_mark)
                    && raw.contains("\"user\":\"carol@acme.com\"")
                    && raw.contains("\"of\":\"everyone\""),
                "acme's admin reads everyone's agent sessions: {status} {raw}"
            );
            // Summed by person, in the same answer: carol's sessions under her name.
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert!(
                v["by_person"].as_array().is_some_and(|p| p
                    .iter()
                    .any(|p| p["user"] == "carol@acme.com" && p["sessions"].as_u64() > Some(0))),
                "everyone's sessions summed by person: {raw}"
            );
            let (status, raw) = everyones(person("alice@acme.com"), json!("bob@acme.com")).await;
            assert!(
                status == 200 && !raw.contains(name_mark) && raw.contains("carol@acme.com"),
                "one person picked lists theirs alone, and still names the window's people: {status} {raw}"
            );
        } else {
            assert!(
                (400..500).contains(&status) && !raw.contains(agent_mark),
                "acme's admin read everyone's sessions with activity off: {status} {raw}"
            );
        }
    }
    for who in ["bob@acme.com", "erin@globex.com"] {
        let (status, raw) = everyones(person(who), Value::Null).await;
        assert!(
            (400..500).contains(&status) && !raw.contains(agent_mark) && !raw.contains(name_mark),
            "{who} read everyone's agent sessions: {status} {raw}"
        );
    }
    // A member's usage is their own alone: carol reads hers, and bob none of hers, though he asks for everyone's and
    // names her. Another org's member reads none of acme's.
    let (status, raw) = usage(person("carol@acme.com"), Value::Null).await;
    assert!(
        status == 200
            && raw.contains("\"of\":\"you\"")
            && !raw.contains(earlier)
            && usage_of(&raw, "carol@acme.com"),
        "carol reads her own usage: {status} {raw}"
    );
    for more in [
        Value::Null,
        json!({"whose": "all"}),
        json!({"whose": "all", "user": "carol@acme.com"}),
        json!({"of": "everyone", "everyone": true}),
    ] {
        let (status, raw) = usage(person("bob@acme.com"), more.clone()).await;
        assert!(
            status == 200
                && raw.contains("\"of\":\"you\"")
                && raw.contains(earlier)
                && !raw.contains("carol@acme.com"),
            "bob reads his own usage alone asking {more}: {status} {raw}"
        );
    }
    let (status, raw) = usage(person("erin@globex.com"), Value::Null).await;
    assert!(
        (400..500).contains(&status) && !raw.contains(earlier) && !raw.contains("carol@acme.com"),
        "erin read acme's usage: {status} {raw}"
    );
    // What their Claude Code's telemetry says they used, sent with a key of their own, is read as the rest of their
    // usage is; and an org's own key counts for no one, whoever it names as the reader.
    let keys = [
        (
            person("carol@acme.com"),
            json!({"name": "otel_xuse", "personal": true}),
            "xusecarol",
        ),
        (
            ADMIN_KEY.to_string(),
            json!({"name": "shared_xuse", "readers": ["user:bob@acme.com"]}),
            "xuseshared",
        ),
    ];
    let now = memstore::now_micros();
    for (bearer, more, model) in keys {
        let key = format!("msk_{}xuse", uuid::Uuid::new_v4().simple());
        let mut change = json!({"op": "create_key", "org": "acme", "role": "ingest", "key": key,
                                "expires_at": now / 1_000_000 + 86_400});
        for (k, v) in more.as_object().unwrap() {
            change[k] = v.clone();
        }
        let (status, raw) = post(&format!("{s}/admin?org=acme"), &bearer, &change).await;
        assert_eq!(status, 200, "{model}'s key: {raw}");
        let text = |k: &str, v: &str| json!({"key": k, "value": {"stringValue": v}});
        let span = json!({
            "traceId": uuid::Uuid::new_v4().simple().to_string(), "spanId": "00000000000000a1",
            "name": "claude_code.llm_request", "kind": 1,
            "startTimeUnixNano": (now * 1000).to_string(), "endTimeUnixNano": (now * 1000 + 1).to_string(),
            "attributes": [
                text("session.id", &uuid::Uuid::new_v4().to_string()),
                text("gen_ai.operation.name", "chat"), text("gen_ai.response.model", model),
                {"key": "gen_ai.usage.input_tokens", "value": {"intValue": "70"}},
                {"key": "gen_ai.usage.output_tokens", "value": {"intValue": "7"}},
            ],
        });
        let export = json!({"resourceSpans": [{
            "resource": {"attributes": [text("service.name", "claude-code")]},
            "scopeSpans": [{"spans": [span]}],
        }]});
        let (status, raw) = post(&format!("{s}/v1/traces"), &key, &export).await;
        assert_eq!(status, 200, "{model}'s export: {raw}");
    }
    for (who, reads) in [
        ("carol@acme.com", true),
        ("alice@acme.com", true),
        ("bob@acme.com", false),
        ("erin@globex.com", false),
    ] {
        let (status, raw) = usage(person(who), Value::Null).await;
        assert!(
            raw.contains("xusecarol") == reads && !raw.contains("xuseshared"),
            "{who}'s usage, with carol's telemetry and an org key's: {status} {raw}"
        );
    }
    // Her key revoked, what it sent is counted as no one's.
    let revoke = json!({"op": "revoke_key", "org": "acme", "name": "otel_xuse"});
    let (status, raw) = post(
        &format!("{s}/admin?org=acme"),
        &person("carol@acme.com"),
        &revoke,
    )
    .await;
    assert_eq!(status, 200, "{raw}");
    let (_, raw) = usage(person("carol@acme.com"), Value::Null).await;
    assert!(!raw.contains("xusecarol"), "a revoked key's use: {raw}");
    // What a person's own machine says their agents used (`/usage/local`): kept only while their org takes it, about
    // whoever sent it, and read as the rest of their usage is.
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let sent = |skill: &str| {
        json!({"machine": "m-1", "days": [{"day": today,
            "use": [{"agent": "antigravity", "model": "gemini-3.1-pro", "input": 9, "output": 1, "calls": 1}],
            "work": [{"agent": "antigravity", "kind": "coding", "turns": 1, "tokens": 10}],
            "skills": [{"agent": "antigravity", "name": skill, "turns": 1}]}],
            "plans": [{"agent": "codex", "plan": "Pro", "at": 1,
                       "windows": [{"minutes": 10080, "used_percent": 20.0}]}]})
    };
    let local = |bearer: String, org: &str, body: Value| {
        let url = format!("{s}/usage/local?org={org}");
        async move { post(&url, &bearer, &body).await }
    };
    let (status, raw) = local(person("carol@acme.com"), "acme", sent("xqcarolskill")).await;
    assert_eq!(
        (status, raw.as_str()),
        (200, r#"{"local_usage":false}"#),
        "taken with the org's setting off"
    );
    admin(
        s,
        json!({"op": "set_settings", "org": "acme", "settings": {"local_usage": true}}),
    )
    .await;
    let (status, raw) = usage(person("carol@acme.com"), Value::Null).await;
    assert!(
        status == 200 && !raw.contains("xqcarolskill"),
        "kept while the setting was off: {status} {raw}"
    );
    for who in ["carol", "bob"] {
        let (status, raw) = local(
            person(&format!("{who}@acme.com")),
            "acme",
            sent(&format!("xq{who}skill")),
        )
        .await;
        assert!(
            status == 200 && raw.contains(r#""local_usage":true"#),
            "{who} sends theirs: {status} {raw}"
        );
    }
    // Not for another, whoever it names; nor from a key, or another org's member; nor a word beyond the totals.
    let mut named = sent("xqforged");
    named["person"] = json!("carol@acme.com");
    let mut told = sent("xqforged");
    told["days"][0]["prompt"] = json!("xqforged");
    let mut path = sent("xqforged");
    path["days"][0]["use"][0]["model"] = json!("/Users/bob/models/xqforged.gguf");
    let mut account = sent("xqforged");
    account["days"][0]["use"][0]["model"] =
        json!("arn:aws:bedrock:us-east-1:123456789012:xqforged");
    for (what, bearer, body) in [
        ("naming carol", person("bob@acme.com"), named),
        ("with a prompt", person("bob@acme.com"), told),
        ("with a path", person("bob@acme.com"), path),
        ("with an account", person("bob@acme.com"), account),
        ("by an ingest key", a_ingest.clone(), sent("xqforged")),
        ("by a reader key", a_reader.clone(), sent("xqforged")),
        ("by another org's key", b_writer.clone(), sent("xqforged")),
        (
            "by another org's member",
            person("erin@globex.com"),
            sent("xqforged"),
        ),
    ] {
        let (status, raw) = local(bearer, "acme", body).await;
        assert!(
            (400..500).contains(&status),
            "usage taken {what}: {status} {raw}"
        );
    }
    let (_, raw) = usage(person("carol@acme.com"), Value::Null).await;
    assert!(
        raw.contains("xqcarolskill") && !raw.contains("xqbobskill") && !raw.contains("xqforged"),
        "carol reads hers alone: {raw}"
    );
    let (_, raw) = usage(person("bob@acme.com"), json!({"user": "carol@acme.com"})).await;
    assert!(
        raw.contains("xqbobskill") && !raw.contains("xqcarolskill"),
        "bob reads his alone: {raw}"
    );
    // A machine names a repository only where its person's own sessions did: it is told theirs alone, and what it
    // names beyond them is kept as none. A path is no repository.
    for (who, repo) in [("carol", "xqcarolrepo"), ("bob", "xqbobrepo")] {
        let bearer = person(&format!("{who}@acme.com"));
        let (status, raw) = post(
            &format!("{s}/sessions?org=acme"),
            &bearer,
            &json!({"harness": "isocode", "repo": repo, "context": "fix the build", "thread": format!("{who}-thread")}),
        )
        .await;
        assert_eq!(status, 200, "{who} starts a session: {raw}");
        let sid = serde_json::from_str::<Value>(&raw).unwrap()["session_id"].clone();
        let (status, raw) = post(
            &format!("{s}/sessions/end?org=acme"),
            &bearer,
            &json!({"session_id": sid, "outcome": "fixed"}),
        )
        .await;
        assert_eq!(status, 200, "{who} ends it: {raw}");
    }
    flush_sessions(dir.path()).await;
    let start = Instant::now();
    loop {
        let (_, raw) = local(person("carol@acme.com"), "acme", json!({"check": true})).await;
        assert!(!raw.contains("xqbobrepo"), "carol was told bob's: {raw}");
        if raw.contains("xqcarolrepo") {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "carol isn't told her own repository: {raw}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let (_, raw) = local(person("bob@acme.com"), "acme", json!({"check": true})).await;
    assert!(
        raw.contains("xqbobrepo") && !raw.contains("xqcarolrepo"),
        "bob is told his alone: {raw}"
    );
    let (_, raw) = local(person("erin@globex.com"), "globex", json!({"check": true})).await;
    assert!(!raw.contains("xq"), "erin was told acme's: {raw}");
    // Whose the sessions a machine logged are: another's is said to be someone else's, never whose, and another org's
    // member is told nothing of it. What is recorded as nobody's on a day stays with the one person who sent it.
    let print =
        |id: &str| memstore::auth::hex(&sha2::Sha256::digest(id.as_bytes()))[..32].to_string();
    let (carols, bobs) = (print("carol-thread"), print("bob-thread"));
    let ask = json!({"machine": "m-1", "whose": {&today: [carols, bobs, print("nobody's")]}});
    for (who, mine, theirs, counted) in [
        ("bob@acme.com", &bobs, &carols, json!([])),
        ("carol@acme.com", &carols, &bobs, json!([today])),
    ] {
        let (status, raw) = local(person(who), "acme", ask.clone()).await;
        let said: Value = serde_json::from_str(&raw).unwrap_or_default();
        let want = json!({"local_usage": true, "mine": {&today: [mine]}, "theirs": {&today: [theirs]},
                          "counted": counted, "sent": {&today: 10}});
        assert!(
            status == 200 && said == want,
            "{who} asks whose they are: {status} {raw}"
        );
    }
    let (_, raw) = local(person("erin@globex.com"), "globex", ask.clone()).await;
    assert!(
        !raw.contains(&carols) && !raw.contains(&bobs),
        "erin was told of acme's sessions: {raw}"
    );
    for (what, bearer) in [
        ("an ingest key", a_ingest.clone()),
        ("a reader key", a_reader.clone()),
        ("another org's member", person("erin@globex.com")),
    ] {
        let (status, raw) = local(bearer, "acme", ask.clone()).await;
        assert!(
            (400..500).contains(&status) && !raw.contains(&carols),
            "{what} asked whose acme's sessions are: {status} {raw}"
        );
    }
    let in_repo = |repo: &str| {
        let mut b = sent("xqcarolskill");
        b["days"][0]["use"][0]["repo"] = json!(repo);
        b
    };
    for (repo, kept) in [
        ("xqcarolprivate", false),
        ("xqbobrepo", false),
        ("xqcarolrepo", true),
    ] {
        let (status, raw) = local(person("carol@acme.com"), "acme", in_repo(repo)).await;
        assert_eq!(status, 200, "carol names {repo}: {raw}");
        let (_, raw) = usage(person("carol@acme.com"), Value::Null).await;
        let v: Value = serde_json::from_str(&raw).unwrap();
        let named: Vec<&Value> = v["people"][0]["use"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| &v["repos"][c[2].as_u64().unwrap() as usize])
            .collect();
        assert_eq!(
            named,
            [&json!(if kept { repo } else { "" })],
            "carol's use in {repo}: {raw}"
        );
    }
    let (status, raw) = local(person("carol@acme.com"), "acme", in_repo("/Users/carol/x")).await;
    assert!(
        (400..500).contains(&status),
        "a path was taken as a repository: {status} {raw}"
    );
    // The org's admin reads everyone's while it shows its people's activity (it does here), and no one's while not.
    for activity in [false, true] {
        admin(
            s,
            json!({"op": "set_settings", "org": "acme", "settings": {"activity": activity}}),
        )
        .await;
        let (_, raw) = usage(person("alice@acme.com"), Value::Null).await;
        assert!(
            raw.contains("xqcarolskill") == activity
                && raw.contains("xqbobskill") == activity
                && !raw.contains("xqforged"),
            "acme's admin with activity {activity}: {raw}"
        );
    }
    // A team's admin reads its people's totals (`members_of`), wherever they worked, and nothing else of anyone's: not
    // another team's, nor someone outside it by name or figure, nor a session. bob runs a1 (carol's); dan is a2's.
    let (status, raw) = local(person("dan@acme.com"), "acme", sent("xqdanskill")).await;
    assert_eq!(status, 200, "dan sends his: {raw}");
    // A session of his too, by an agent no one else runs.
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &person("dan@acme.com"),
        "start_session",
        json!({"harness": "xqdanagent", "question": "fix the build"}),
    )
    .await;
    let (text, failed) = tool_text(&raw);
    assert!(!failed, "{raw}");
    let dans = serde_json::from_str::<Value>(&text).unwrap()["session_id"].clone();
    let (_, raw) = mcp_call(
        s,
        "/hook?org=acme",
        &person("dan@acme.com"),
        "end_session",
        json!({"session_id": dans, "transcript": "User: fix the build", "outcome": "fixed"}),
    )
    .await;
    assert!(!tool_text(&raw).1, "{raw}");
    flush_sessions(dir.path()).await;
    let start = Instant::now();
    loop {
        let (_, raw) = usage(person("alice@acme.com"), Value::Null).await;
        if raw.contains("xqdanagent") && raw.contains("xqdanskill") {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the org's admin doesn't read dan's usage: {raw}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let a1 = |op: &str, who: &str| json!({"op": op, "org": "acme", "team": "a1", "users": [who]});
    let leads = |on: bool| json!({"op": "set_team_admin", "org": "acme", "team": "a1", "user": "bob@acme.com", "admin": on});
    let of = |team: &str| json!({"members_of": team});
    admin(s, a1("add_to_team", "bob@acme.com")).await;
    let (status, raw) = usage(person("bob@acme.com"), of("a1")).await;
    assert!(
        status == 400 && !raw.contains("carol@acme.com"),
        "a team's member read its people's usage: {status} {raw}"
    );
    admin(s, leads(true)).await;
    // Who is on which team goes with everyone's alone.
    let teams = |raw: &str| serde_json::from_str::<Value>(raw).unwrap()["teams"].clone();
    let (_, raw) = usage(person("alice@acme.com"), Value::Null).await;
    assert!(
        teams(&raw)["a1"]
            .as_array()
            .is_some_and(|t| t.contains(&json!("carol@acme.com"))),
        "acme's admin reads its teams' people: {raw}"
    );
    for more in [Value::Null, of("a1")] {
        let (_, raw) = usage(person("bob@acme.com"), more).await;
        assert!(teams(&raw).is_null(), "a team's admin: {raw}");
    }
    let (status, raw) = usage(person("bob@acme.com"), of("a1")).await;
    assert!(
        status == 200
            && raw.contains("\"of\":\"team\"")
            && usage_of(&raw, "carol@acme.com")
            && raw.contains("xqcarolskill")
            && raw.contains("xqbobskill"),
        "a1's admin reads its people's usage: {status} {raw}"
    );
    for outside in ["dan@acme.com", "xqdanskill", "xqdanagent"] {
        assert!(!raw.contains(outside), "a1's admin read {outside}: {raw}");
    }
    let (status, raw) = usage(person("bob@acme.com"), Value::Null).await;
    assert!(
        status == 200
            && raw.contains("\"of\":\"you\"")
            && raw.contains(r#"{"everyone":false,"teams":["a1"]}"#)
            && !raw.contains("carol@acme.com"),
        "a1's admin's own: {status} {raw}"
    );
    let (status, raw) = everyones(person("bob@acme.com"), json!("carol@acme.com")).await;
    assert!(
        (400..500).contains(&status) && !raw.contains(agent_mark),
        "a1's admin read carol's sessions: {status} {raw}"
    );
    let (status, raw) = usage(person("alice@acme.com"), of("a1")).await;
    assert!(
        status == 200 && raw.contains("xqcarolskill") && !raw.contains("xqdanskill"),
        "the org's admin reads a1's: {status} {raw}"
    );
    for (what, bearer, team) in [
        ("a1's admin, a2's", person("bob@acme.com"), "a2"),
        ("a1's admin, no team's", person("bob@acme.com"), "nosuch"),
        ("a member", person("carol@acme.com"), "a1"),
        ("another team's member", person("dan@acme.com"), "a1"),
        ("another org's member", person("erin@globex.com"), "a1"),
        ("another org's admin", person("gary@globex.com"), "a1"),
        ("a reader key", a_reader.clone(), "a1"),
        ("an ingest key", a_ingest.clone(), "a1"),
        ("another org's key", b_writer.clone(), "a1"),
    ] {
        let (status, raw) = usage(bearer, of(team)).await;
        assert!(
            (400..500).contains(&status) && !raw.contains("xq") && !raw.contains("@acme.com"),
            "{what}: {status} {raw}"
        );
    }
    // Someone who leaves the team is out at once; so is its admin once they are not, or the org keeps its people's
    // activity to themselves.
    admin(s, a1("remove_from_team", "carol@acme.com")).await;
    let (status, raw) = usage(person("bob@acme.com"), of("a1")).await;
    assert!(
        status == 200 && raw.contains("xqbobskill") && !raw.contains("carol"),
        "a1's admin read someone who left: {status} {raw}"
    );
    admin(s, a1("add_to_team", "carol@acme.com")).await;
    let activity =
        |on: bool| json!({"op": "set_settings", "org": "acme", "settings": {"activity": on}});
    for (off, on) in [
        (activity(false), activity(true)),
        (leads(false), leads(true)),
    ] {
        admin(s, off.clone()).await;
        let (status, raw) = usage(person("bob@acme.com"), of("a1")).await;
        assert!(
            status == 400 && !raw.contains("carol"),
            "read after {off}: {status} {raw}"
        );
        admin(s, on).await;
    }
    admin(s, a1("remove_from_team", "bob@acme.com")).await;
    let (status, raw) = usage(person("bob@acme.com"), of("a1")).await;
    assert!(
        status == 400 && !raw.contains("carol"),
        "read after leaving the team: {status} {raw}"
    );
    // Turned off, what was sent is shown to no one.
    for on in [false, true] {
        admin(
            s,
            json!({"op": "set_settings", "org": "acme", "settings": {"local_usage": on}}),
        )
        .await;
        for who in ["alice", "carol"] {
            let (_, raw) = usage(person(&format!("{who}@acme.com")), Value::Null).await;
            assert_eq!(
                raw.contains("xqcarolskill"),
                on,
                "{who} with local_usage {on}: {raw}"
            );
        }
    }
    for who in ["bob@acme.com", "erin@globex.com"] {
        let (status, raw) = contributors(person(who)).await;
        assert!(
            (400..500).contains(&status)
                && !raw.contains("carol@acme.com")
                && !raw.contains("top_sessions"),
            "{who} read acme's contributors: {status} {raw}"
        );
    }
    let (status, raw) = everyones(person("bob@acme.com"), json!("carol@acme.com")).await;
    assert!(
        (400..500).contains(&status) && !raw.contains(agent_mark),
        "a member picked another person's sessions: {status} {raw}"
    );
    // What one person's sessions taught (`taught`): a note learned from carol's session. She reads that she taught it;
    // acme's admin reads hers by name while the org shows its people's activity; bob reads none of it, asking for hers
    // or for his own; another org's member nothing.
    {
        let scope = Scope::org("acme").unwrap();
        let map = json!({"categories": {"taught": {"description": "d", "situations": {
                "fix-it": {"when": "fix it", "skills": []}}}},
            "assign": {format!("{agent_sid}#0"): ["taught", "fix-it"]}, "notes": {"taught/fix-it": "h"},
            "acl": ["*"], "linked": "",
            "written": {"taught/fix-it": {"runs": 1, "wrong": 0, "context": "", "format": "kinds-4-general"}}});
        let doc = crate::advice_versions::doc("advice/map", &map.to_string());
        store.commit(&scope, "test", &[doc], &[]).await.unwrap();
        let hers = |status: u16, raw: &str| {
            let v: Value = serde_json::from_str(raw).unwrap_or_default();
            status == 200 && v["user"] == "carol@acme.com" && v["taught"] == 1
        };
        // Everyone's sessions by how many later ones they helped: acme's admin's to ask alone, as everyone's are.
        for (who, whose, reads) in [
            ("alice@acme.com", "all", true),
            ("bob@acme.com", "all", false),
            ("bob@acme.com", "mine", false),
            ("erin@globex.com", "all", false),
        ] {
            let ask = json!({"op": "agent_sessions", "whose": whose, "harness": "isocode", "sort": "helped", "days": 7});
            let (status, raw) = post(&format!("{s}/browse?org=acme"), &person(who), &ask).await;
            assert_eq!(status == 200, reads, "{who} asking {ask}: {status} {raw}");
            assert!(reads || !raw.contains("carol@acme.com"), "{who}: {raw}");
        }
        let taught = |bearer: String, user: Value| {
            let s = s.to_string();
            async move {
                let mut req = json!({"op": "taught", "days": 7});
                if !user.is_null() {
                    req["user"] = user;
                }
                post(&format!("{s}/browse?org=acme"), &bearer, &req).await
            }
        };
        let start = Instant::now();
        loop {
            let (status, raw) = taught(person("carol@acme.com"), Value::Null).await;
            assert_eq!(status, 200, "what carol's sessions taught: {raw}");
            // How her teammates' sessions went is theirs, not hers to work out from counts.
            assert!(
                !raw.contains(r#""good""#) && !raw.contains(r#""bad""#),
                "carol is told how others' sessions went: {raw}"
            );
            if hers(status, &raw) {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "carol doesn't read what her session taught: {raw}"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        for (who, user, reads) in [
            ("alice@acme.com", json!("carol@acme.com"), true),
            ("bob@acme.com", Value::Null, false),
            ("bob@acme.com", json!("bob@acme.com"), false),
            ("bob@acme.com", json!("carol@acme.com"), false),
            ("bob@acme.com", json!("CAROL@acme.com"), false),
            ("erin@globex.com", Value::Null, false),
            ("erin@globex.com", json!("carol@acme.com"), false),
        ] {
            // An admin is given the last answer while the next is worked out: asked until it has the note.
            let asked = Instant::now();
            let (status, raw) = loop {
                let (status, raw) = taught(person(who), user.clone()).await;
                if !reads || hers(status, &raw) || asked.elapsed() > Duration::from_secs(30) {
                    break (status, raw);
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            };
            assert_eq!(
                hers(status, &raw),
                reads,
                "{who} asking for {user}: {status} {raw}"
            );
            assert!(
                reads || !raw.contains("carol@acme.com"),
                "{who} asking for {user}: {status} {raw}"
            );
        }
        for on in [false, true] {
            admin(
                s,
                json!({"op": "set_settings", "org": "acme", "settings": {"activity": on}}),
            )
            .await;
            for (who, user) in [
                ("alice@acme.com", json!("carol@acme.com")),
                ("carol@acme.com", Value::Null),
            ] {
                let (status, raw) = taught(person(who), user).await;
                assert_eq!(
                    hers(status, &raw),
                    on,
                    "{who} with activity {on}: {status} {raw}"
                );
            }
        }
    }
    // The tagged member's named session is hers alone in the log, with what she ended it with: carol naming
    // its name ended a session of her own.
    let tagged_rows: Vec<_> = logged
        .iter()
        .filter(|l| l.answer_id.starts_with(&format!("{hers_named}.")))
        .collect();
    let of_tagged: Vec<_> = tagged_rows
        .iter()
        .filter(|l| l.asker == "carol+work@acme.com")
        .collect();
    assert!(
        of_tagged.len() == 1
            && !format!("{:?}", of_tagged[0]).contains("planted")
            && tagged_rows
                .iter()
                .filter(|l| l.asker != "carol+work@acme.com")
                .all(|l| l.asker == "carol@acme.com" && !format!("{l:?}").contains(tagged_mark)),
        "the tagged member's named session: {tagged_rows:?}"
    );
    let part = hers[0].session.as_ref().unwrap();
    assert!(
        part.ended_at.is_none() && part.conversation.is_none() && hers[0].answer.is_none(),
        "carol's named session untouched by the others naming it: {:?}",
        hers[0]
    );
    // Her agent session's own page (`/admin {op: "conversation"}`), with what its advice is known to do and what
    // memory's reads saved it (`advice_effect`, `savings`), is hers to read: a member of her org and another org's
    // member are refused it whole.
    let read = json!({"op": "conversation", "org": "acme", "id": agent_sid});
    let (status, raw) = post(&format!("{s}/admin"), &carol, &read).await;
    assert!(
        status == 200 && raw.contains(agent_mark) && raw.contains("advice_effect"),
        "carol's own agent session: {status} {raw}"
    );
    for who in ["bob@acme.com", "erin@globex.com"] {
        let (status, raw) = post(&format!("{s}/admin"), &person(who), &read).await;
        assert!(
            (400..500).contains(&status)
                && !raw.contains(agent_mark)
                && !raw.contains("advice_effect")
                && !raw.contains("savings"),
            "{who} read carol's agent session: {status} {raw}"
        );
    }
    let session_episode = logged
        .iter()
        .find(|l| l.answer_id == sid)
        .and_then(|l| l.episodes.first().cloned())
        .expect("the session's transcript");
    // A start hands back what its caller did lately (`your_recent_sessions`): carol's next start has her ended
    // session; anyone else's start in the org, by the tool or `POST /sessions`, has nothing of hers.
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &carol,
        "start_session",
        json!({"context": "what next"}),
    )
    .await;
    assert!(
        raw.contains("your_recent_sessions") && raw.contains(SESSION),
        "carol's start lists her own ended session: {raw}"
    );
    assert!(
        !raw.contains(tagged_mark),
        "carol's start lists the tagged member's session: {raw}"
    );
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &tagged,
        "start_session",
        json!({"context": "what next"}),
    )
    .await;
    assert!(
        raw.contains(tagged_mark) && !raw.contains(SESSION),
        "the tagged member's start lists her own session and not carol's: {raw}"
    );
    for other in ["alice@acme.com", "bob@acme.com", "carol+work@acme.com"] {
        let (_, raw) = mcp_call(
            s,
            "?org=acme",
            &person(other),
            "start_session",
            json!({"context": "what next"}),
        )
        .await;
        assert!(!tool_text(&raw).1, "{other} start_session: {raw}");
        assert!(
            !raw.contains(SESSION),
            "{other} start_session lists carol's session: {raw}"
        );
        let (code, raw) = post(
            &format!("{s}/sessions?org=acme"),
            &person(other),
            &json!({"context": "what next"}),
        )
        .await;
        assert!(
            !raw.contains(SESSION),
            "{other} POST /sessions ({code}) lists carol's session: {raw}"
        );
    }
    // Each start keeps on its row what it handed (`handover`, as the log's columns hold it once committed): carol's
    // names her own sessions alone, and no one else's start names any of hers, handed or withheld.
    flush_sessions(dir.path()).await;
    let start = Instant::now();
    let log = loop {
        let log = memstore::qa_log::list(&store, &Scope::org("acme").unwrap(), None)
            .await
            .unwrap();
        let recorded = log.iter().any(|l| {
            l.asker == "carol@acme.com"
                && l.question.contains("what next")
                && l.session
                    .as_ref()
                    .and_then(|s| s.handover.as_ref())
                    .is_some_and(|h| h.handed.as_ref().is_some_and(|h| !h.is_empty()))
        });
        if recorded || start.elapsed() > Duration::from_secs(30) {
            break log;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let carols: std::collections::HashSet<&str> = log
        .iter()
        .filter(|l| l.asker == "carol@acme.com")
        .map(|l| l.answer_id.as_str())
        .collect();
    let named_to = |who: &str| -> Vec<String> {
        log.iter()
            .filter(|l| l.asker == who)
            .filter_map(|l| l.session.as_ref()?.handover.clone())
            .flat_map(|h| {
                let h = (*h).clone();
                h.handed
                    .into_iter()
                    .flatten()
                    .chain(h.withheld)
                    .map(|s| s.id)
            })
            .collect()
    };
    let hers = named_to("carol@acme.com");
    assert!(
        !hers.is_empty() && hers.iter().all(|id| carols.contains(id.as_str())),
        "carol's start recorded sessions not hers: {hers:?}"
    );
    for other in ["alice@acme.com", "bob@acme.com", "carol+work@acme.com"] {
        let theirs = named_to(other);
        assert!(
            theirs.iter().all(|id| !carols.contains(id.as_str())),
            "{other}'s start recorded carol's sessions: {theirs:?}"
        );
    }
    // A session's own records may reach reads with the next background build of what they see (every
    // 5 s): before anyone asks, carol reads her transcript.
    let start = Instant::now();
    loop {
        let (_, raw) = mcp_call(
            s,
            "?org=acme",
            &carol,
            "get_episode",
            json!({"episode_id": session_episode}),
        )
        .await;
        if raw.contains(SESSION) {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "carol never read her session's transcript: {raw}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // Once carol can read it, the tagged address still can't, by its id.
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &tagged,
        "get_episode",
        json!({"episode_id": session_episode}),
    )
    .await;
    assert!(
        !raw.contains(SESSION),
        "carol+work read carol's session transcript: {raw}"
    );
    // Runs graded elsewhere, imported as the org's (`POST /runs {import}`): only the org's admin imports, never a
    // member, a key or another org's admin; the traces are the org's admins' alone, or members the import names,
    // never anyone outside the org or everyone.
    let imported_run = json!({"task": format!("{IMPORTED} reconcile the ledger"),
                              "trace": format!("{IMPORTED} matched every entry"), "reward": 1});
    let import = json!({"import": "ledger-export", "runs": [imported_run]});
    for (bearer, sel, who) in [
        (person("bob@acme.com"), "?org=acme", "a member"),
        (carol.clone(), "?org=acme&team=a1", "a team member"),
        (a_reader.clone(), "", "a reader key"),
        (a_ingest.clone(), "", "an ingest key"),
        (b_writer.clone(), "", "another org's writer key"),
        (
            person("gary@globex.com"),
            "?org=acme",
            "another org's admin",
        ),
        (
            person("gary@globex.com"),
            "?org=globex",
            "an admin naming a member of another org",
        ),
    ] {
        let mut body = import.clone();
        if who.starts_with("an admin naming") {
            body["acl"] = json!(["user:alice@acme.com"]);
        }
        let (status, raw) = post(&format!("{s}/runs{sel}"), &bearer, &body).await;
        let want = if who.starts_with("an admin naming") {
            400
        } else {
            403
        };
        assert_eq!(status, want, "{who} imported runs: {raw}");
    }
    let alice = person("alice@acme.com");
    for acl in [
        json!(["*"]),
        json!(["user:erin@globex.com"]),
        json!(["group:globex.all"]),
    ] {
        let mut body = import.clone();
        body["acl"] = acl.clone();
        let (status, raw) = post(&format!("{s}/runs?org=acme"), &alice, &body).await;
        assert_eq!(status, 400, "an import readable by {acl}: {raw}");
    }
    let (status, raw) = post(&format!("{s}/runs?org=acme"), &alice, &import).await;
    assert_eq!(status, 200, "alice's import: {raw}");
    let done: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(done["recorded"], 1, "{raw}");
    // The same file again records nothing new.
    let (status, raw) = post(&format!("{s}/runs?org=acme"), &alice, &import).await;
    let again: Value = serde_json::from_str(&raw).unwrap();
    assert!(
        status == 200 && again["recorded"] == 0 && again["run_ids"] == done["run_ids"],
        "alice's import again: {raw}"
    );
    // The operator's admin key imports into the org it selects; the ids are the import source's, not the sender's.
    let (status, raw) = post(&format!("{s}/runs?org=acme"), ADMIN_KEY, &import).await;
    let by_operator: Value = serde_json::from_str(&raw).unwrap();
    assert!(
        status == 200 && by_operator["recorded"] == 0 && by_operator["run_ids"] == done["run_ids"],
        "the operator's import of the same runs: {raw}"
    );
    let imported_id = done["run_ids"][0].as_str().unwrap().to_string();
    let start = Instant::now();
    let imported_episode = loop {
        let logged = memstore::qa_log::list(&store, &Scope::org("acme").unwrap(), None)
            .await
            .unwrap();
        // Only alice's import is in the log: every refused one left nothing.
        let imports: Vec<_> = logged
            .iter()
            .filter(|l| memstore::runs::is_import(&l.asker))
            .collect();
        if let Some(l) = imports.first() {
            assert!(
                imports.len() == 1
                    && l.answer_id == imported_id
                    && l.asker == "import:ledger-export",
                "the imported runs: {imports:?}"
            );
            break l
                .episodes
                .last()
                .cloned()
                .expect("the imported run's trace");
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the import never reached the log"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let start = Instant::now();
    loop {
        let (_, raw) = mcp_call(
            s,
            "?org=acme",
            &alice,
            "get_episode",
            json!({"episode_id": imported_episode}),
        )
        .await;
        if raw.contains(IMPORTED) {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "alice never read the imported trace: {raw}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // Its admin reads it as an entry of the org's log too, even where the org keeps each person's activity to
    // themselves (an import is no person's); a member reads neither.
    let read = json!({"op": "conversation", "org": "acme", "id": imported_id});
    for activity in [false, true] {
        admin(
            s,
            json!({"op": "set_settings", "org": "acme", "settings": {"activity": activity}}),
        )
        .await;
        let (status, raw) = post(&format!("{s}/admin"), &alice, &read).await;
        assert!(
            status == 200 && raw.contains(IMPORTED),
            "alice's conversation (activity {activity}): {raw}"
        );
        let (status, raw) = post(&format!("{s}/admin"), &person("bob@acme.com"), &read).await;
        assert!(
            status == 403 && !raw.contains(IMPORTED),
            "bob's conversation (activity {activity}): {raw}"
        );
    }
    // Members' personal keys, each made by the member signed in as themselves: carol's (in team a1), and the
    // admin alice's, which reads as a member and manages nothing.
    let in_30_days = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 30 * 24 * 3600;
    let personal = |name: &str, role: &str| {
        let k = format!("msk_{}{}", uuid::Uuid::new_v4().simple(), name);
        let change = json!({"op": "create_key", "org": "acme", "name": name, "role": role,
                            "personal": true, "expires_at": in_30_days, "key": k});
        (k, change)
    };
    let (carol_key, c) = personal("carol_cli", "writer");
    let (status, raw) = post(&format!("{s}/admin"), &carol, &c).await;
    assert_eq!(status, 200, "carol's personal key: {raw}");
    let (alice_key, c) = personal("alice_cli", "reader");
    let (status, raw) = post(&format!("{s}/admin"), &person("alice@acme.com"), &c).await;
    assert_eq!(status, 200, "alice's personal key: {raw}");
    // Refused: a member making a service key, a personal key of a team or a role acting for others or with no expiry,
    // one in an org they aren't in, one made with a key, and revoking someone else's.
    let (_, mut svc) = personal("carol_svc", "reader");
    svc.as_object_mut().unwrap().remove("personal");
    let (_, mut team) = personal("carol_team", "reader");
    team["team"] = json!("a1");
    let (_, mut never) = personal("carol_never", "reader");
    never.as_object_mut().unwrap().remove("expires_at");
    let (_, mut globex) = personal("carol_globex", "reader");
    globex["org"] = json!("globex");
    for (bearer, change, want) in [
        (&carol, svc, 403),
        (&carol, team, 400),
        (&carol, personal("carol_recorder", "recorder").1, 400),
        (&carol, never, 400),
        (&carol, globex, 403),
        (&carol_key, personal("carol_again", "reader").1, 403),
        (
            &person("bob@acme.com"),
            json!({"op": "revoke_key", "org": "acme", "name": "carol_cli"}),
            403,
        ),
    ] {
        let (status, raw) = post(&format!("{s}/admin"), bearer, &change).await;
        assert_eq!(status, want, "{change}: {raw}");
    }
    // A personal key reaches its member's memory routes only: not the org's admin, ingest or another member's runs,
    // even an admin's.
    let (status, raw) = post(
        &format!("{s}/admin"),
        &alice_key,
        &json!({"op": "create_team", "org": "acme", "team": "a3"}),
    )
    .await;
    assert_eq!(status, 403, "alice's personal key made a team: {raw}");
    let (status, raw) = post(&format!("{s}/ingest"), &carol_key, &json!({"episodes": []})).await;
    assert!(
        status == 403 && raw.contains("a personal key reaches"),
        "carol's personal key ingested: {status} {raw}"
    );
    let r = CLIENT
        .post(format!("{s}/advice"))
        .bearer_auth(&carol_key)
        .header("x-memstore-as", "bob@acme.com")
        .body(json!({"question": "next"}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status().as_u16(),
        403,
        "carol's personal key acted as bob"
    );
    // Her key's own view lists it as hers, and no one else's.
    let (_, raw) = post(
        &format!("{s}/admin"),
        &carol,
        &json!({"op": "show", "org": "acme"}),
    )
    .await;
    assert!(
        raw.contains("carol_cli") && !raw.contains("alice_cli"),
        "carol's view of her keys: {raw}"
    );
    // The same view's fields alone (a directory read on any cell): hers still, nothing of the org's.
    let (_, raw) = post(
        &format!("{s}/admin"),
        &carol,
        &json!({"op": "show", "org": "acme", "fields": ["members", "keys", "pending", "limits"]}),
    )
    .await;
    assert!(
        raw.contains("carol_cli") && !raw.contains("alice_cli") && !raw.contains("bob@acme.com"),
        "carol's directory fields: {raw}"
    );
    // In a team with dan, carol sees dan in it (who she shares a memory with), and still no one else: not bob,
    // nor the org's other teams.
    for c in [
        json!({"op": "create_team", "org": "acme", "team": "a4"}),
        json!({"op": "add_to_team", "org": "acme", "team": "a4", "users": ["carol@acme.com", "dan@acme.com"]}),
    ] {
        admin(s, c).await;
    }
    let (_, raw) = post(
        &format!("{s}/admin"),
        &carol,
        &json!({"op": "show", "org": "acme", "fields": ["members", "teams"]}),
    )
    .await;
    let view: Value = serde_json::from_str(&raw).unwrap();
    let view = if view.get("view").is_some() {
        &view["view"]
    } else {
        &view
    };
    assert!(
        view["teams"]["a4"].to_string().contains("dan@acme.com")
            && view["members"].get("dan@acme.com").is_some()
            && view["members"].get("bob@acme.com").is_none()
            && view["members"].get("alice@acme.com").is_none()
            && view["teams"].get("a2").is_none(),
        "carol's view with a teammate: {raw}"
    );
    admin(s, json!({"op": "delete_team", "org": "acme", "team": "a4"})).await;
    let (status, raw) = post(
        &format!("{s}/admin"),
        &carol,
        &json!({"op": "standing", "org": "acme"}),
    )
    .await;
    assert_eq!(status, 403, "a member read the org's standing: {raw}");
    let callers = [
        Caller {
            name: "a1 member's personal key",
            bearer: carol_key.clone(),
            kind: Kind::Personal(vec![("acme", vec!["a1"])]),
        },
        Caller {
            name: "acme admin's personal key",
            bearer: alice_key.clone(),
            kind: Kind::Personal(vec![("acme", vec![])]),
        },
        Caller {
            name: "acme admin",
            bearer: person("alice@acme.com"),
            kind: Kind::Person(vec![("acme", vec![])]),
        },
        Caller {
            name: "acme member",
            bearer: person("bob@acme.com"),
            kind: Kind::Person(vec![("acme", vec![])]),
        },
        Caller {
            name: "a1 member",
            bearer: carol.clone(),
            kind: Kind::Person(vec![("acme", vec!["a1"])]),
        },
        Caller {
            name: "a2 member",
            bearer: person("dan@acme.com"),
            kind: Kind::Person(vec![("acme", vec!["a2"])]),
        },
        Caller {
            name: "globex member",
            bearer: person("erin@globex.com"),
            kind: Kind::Person(vec![("globex", vec!["b1"])]),
        },
        Caller {
            name: "outsider",
            bearer: person("oscar@initech.com"),
            kind: Kind::Person(vec![]),
        },
        Caller {
            name: "acme reader key",
            bearer: a_reader.clone(),
            kind: Kind::Key {
                org: "acme",
                team: None,
                ingest: false,
            },
        },
        Caller {
            name: "a1 reader key",
            bearer: a1_reader,
            kind: Kind::Key {
                org: "acme",
                team: Some("a1"),
                ingest: false,
            },
        },
        Caller {
            name: "acme ingest key",
            bearer: a_ingest.clone(),
            kind: Kind::Key {
                org: "acme",
                team: None,
                ingest: true,
            },
        },
        Caller {
            name: "globex writer key",
            bearer: b_writer.clone(),
            kind: Kind::Key {
                org: "globex",
                team: None,
                ingest: false,
            },
        },
        Caller {
            name: "operator",
            bearer: ADMIN_KEY.into(),
            kind: Kind::Operator,
        },
    ];
    let selections: [(Option<&str>, Option<&str>); 11] = [
        (None, None),
        (Some("acme"), None),
        (Some("acme"), Some("a1")),
        (Some(ACME_ALIAS), None),
        (Some(ACME_ALIAS), Some("a1")),
        (Some("acme"), Some("a2")),
        (None, Some("a1")),
        (None, Some("a2")),
        (Some("globex"), None),
        (Some("globex"), Some("b1")),
        (Some("default"), None),
    ];

    // The server reads a snapshot up to ~1 s old: wait until each scope's facts reach an entitled reader (by a query
    // of the facts: a search shows a fact's episode, which can come before the fact).
    let readers = [
        (ADMIN_KEY, "", "xserved"),
        (callers[3].bearer.as_str(), "", "xorgalpha"),
        (carol.as_str(), "?team=a1", "xteamalpha1"),
        (callers[5].bearer.as_str(), "?team=a2", "xteamalpha2"),
        (b_writer.as_str(), "", "xorgbeta"),
        (callers[6].bearer.as_str(), "?team=b1", "xteambeta1"),
    ];
    for (bearer, sel, tag) in readers {
        let t = Instant::now();
        loop {
            let (_, body) = post(
                &format!("{s}/query{sel}"),
                bearer,
                &json!({"calls": [[{"find": "facts", "time": "all", "limit": 500}]]}),
            )
            .await;
            if body.contains(tag) {
                break;
            }
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "{tag} never showed: {body}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    let all_ids: Vec<Value> = tags.episodes.iter().map(|(id, _, _)| json!([id])).collect();
    // The same episodes by the passage ids a search shows (`<episode start>#<chunk>`), each resolved only among
    // what the caller may read.
    let passage_ids: Vec<Value> = tags
        .episodes
        .iter()
        .map(|(id, _, _)| json!([format!("{}#0", &id[..16])]))
        .collect();
    // Searches that name every episode by its id, a few to a search (`/search` names at most five things a query
    // names): Carol's own first.
    let named_ids: Vec<Value> = [&session_episode, &imported_episode, &trace_episode]
        .into_iter()
        .cloned()
        .chain(tags.episodes.iter().map(|(id, _, _)| id.clone()))
        .collect::<Vec<String>>()
        .chunks(4)
        .map(|ids| json!([ids.join(" "), 50, -1, 400, null, true]))
        .collect();
    let entity_ids: Vec<String> = scopes.iter().map(|(_, t)| format!("deal:{t}")).collect();
    // Every caller with every selection, several at a time.
    let runs = callers
        .iter()
        .flat_map(|c| selections.iter().map(move |&sel| (c, sel)));
    let (tags, entity_ids, all_ids, passage_ids, named_ids) =
        (&tags, &entity_ids, &all_ids, &passage_ids, &named_ids);
    let session_episode = session_episode.as_str();
    let imported_episode = imported_episode.as_str();
    let trace_episode = trace_episode.as_str();
    let mut checked: usize = futures::stream::iter(runs)
        .map(|(c, (org, team))| async move {
            let mut checked = 0;
            let ingest = matches!(c.kind, Kind::Key { ingest: true, .. });
            let mut q: Vec<String> = vec![];
            if let Some(o) = org {
                q.push(format!("org={o}"));
            }
            if let Some(t) = team {
                q.push(format!("team={t}"));
            }
            let sel = if q.is_empty() {
                String::new()
            } else {
                format!("?{}", q.join("&"))
            };
            let scope = entitled(&c.kind, org, team).ok();
            let reads = scope.as_ref().filter(|_| !ingest);
            // What a caller reading `reads` may not see, and the facts, memory and org profile it must.
            let view = |reads: Option<&Scope>| {
                let mut foreign = tags.foreign(reads);
                if !is_carol(c) {
                    foreign.push(PRIVATE.to_string());
                    foreign.push(SESSION.to_string());
                    foreign.push(TRACE.to_string());
                }
                if !is_acme_admin(c) {
                    foreign.push(IMPORTED.to_string());
                }
                let mine: Vec<String> = reads.map(|s| tags.of(s)).unwrap_or_default();
                let facts: Vec<String> = mine
                    .iter()
                    .filter(|t| !t.starts_with("xprof") && !tags.episode_only.contains(t))
                    .cloned()
                    .collect();
                let memory: Vec<String> = mine
                    .iter()
                    .filter(|t| !t.starts_with("xprof"))
                    .cloned()
                    .collect();
                // The selected org's profile, shown to those who read its memory.
                let profile: Vec<String> = mine
                    .iter()
                    .filter(|t| t.starts_with("xprof"))
                    .cloned()
                    .collect();
                (foreign, facts, memory, profile)
            };
            let (foreign, mine_facts, mine_memory, mine_profile) = view(reads);
            // Where the operator's key selects an org, a route that only reads answers from it ([`operator_key_reads`]).
            let reads_on = |path: &str| operator_key_reads(&c.kind, org, team, path);
            let what = |path: &str| format!("{} {path}{sel}", c.name);

            // HTTP: /search, /query (facts, entities with evidence, passages), /episode (every episode id),
            // /document (the list of documents).
            let http = [
                (
                    "/search",
                    json!({"calls": [["owner", 50, -1, 400]]}),
                    Want::Facts,
                ),
                // With options: each fact's source, and the source text no fact cites, only as the caller reads.
                (
                    "/search",
                    json!({"calls": [["owner", 50, -1, 400, null, true]]}),
                    Want::Facts,
                ),
                // A search that names an episode by its id shows it as its own row (`named`), only to a caller
                // who may read it: another's, named, is not found.
                (
                    "/search",
                    json!({"calls": named_ids}),
                    Want::Nothing,
                ),
                (
                    "/query",
                    json!({"calls": [[{"find": "facts", "time": "all", "limit": 500}]]}),
                    Want::Facts,
                ),
                (
                    "/query",
                    json!({"calls": [[{"find": "entities", "type": "deal", "include": ["evidence"], "limit": 500}]]}),
                    Want::Facts,
                ),
                (
                    "/query",
                    json!({"calls": [[{"id": entity_ids, "include": ["evidence"]}]]}),
                    Want::Facts,
                ),
                // A count's citations: each group's members and the facts that put them there.
                (
                    "/query",
                    json!({"calls": [[{"find": "count", "type": "deal", "group_by": "owner", "include": ["evidence"], "limit": 500}]]}),
                    Want::Facts,
                ),
                // The named metrics, a SQL one among them: its rows and the facts they cite.
                (
                    "/query",
                    json!({"calls": [[{"find": "metrics", "include": ["evidence"], "limit": 500}]]}),
                    Want::Facts,
                ),
                (
                    "/query",
                    json!({"calls": [[{"find": "passages", "text": "owner", "limit": 100}]]}),
                    Want::Memory,
                ),
                ("/episode", json!({"calls": all_ids}), Want::Memory),
                ("/episode", json!({"calls": passage_ids}), Want::Memory),
                // The browse tree: every scope's facts are on entities `deal:<tag>`. The types first, each with
                // what its entities hold added up (checked against this listing below).
                (
                    "/browse",
                    json!({"op": "ls", "path": ["entities"]}),
                    Want::Nothing,
                ),
                (
                    "/browse",
                    json!({"op": "ls", "path": ["entities", "deal"]}),
                    Want::Facts,
                ),
                // Again, answered from what was kept for this caller: never another's.
                (
                    "/browse",
                    json!({"op": "ls", "path": ["entities", "deal"]}),
                    Want::Facts,
                ),
                // Narrowed to what a source taught, and what each source taught: counted and named only from
                // what the caller may read.
                (
                    "/browse",
                    json!({"op": "ls", "path": ["entities", "deal"], "from": "note:"}),
                    Want::Facts,
                ),
                (
                    "/browse",
                    json!({"op": "sources", "top": 20}),
                    Want::Facts,
                ),
                // Again, answered from what was kept for this caller: never another's.
                (
                    "/browse",
                    json!({"op": "sources", "top": 20}),
                    Want::Facts,
                ),
                // The sessions folder and the advice page, each twice: the second answered from what was
                // kept for this caller, never another's.
                (
                    "/browse",
                    json!({"op": "ls", "path": ["sessions"], "limit": 500}),
                    Want::Nothing,
                ),
                (
                    "/browse",
                    json!({"op": "ls", "path": ["sessions"], "limit": 500}),
                    Want::Nothing,
                ),
                (
                    "/browse",
                    json!({"op": "advice_usage", "days": 30}),
                    Want::Nothing,
                ),
                (
                    "/browse",
                    json!({"op": "advice_usage", "days": 30}),
                    Want::Nothing,
                ),
                // What the caller's own sessions taught as they land: their sessions and kept notes alone, never
                // another person's in the same scope nor anything of another scope.
                (
                    "/browse",
                    json!({"op": "landing", "limit": 200}),
                    Want::Nothing,
                ),
                // The filterable lists: every fact the caller may read (each with the sources of the episodes
                // it cites, which are the caller's to see too), and the advice (none is learned here).
                ("/facts/list", json!({"limit": 500}), Want::Facts),
                ("/advice/list", json!({}), Want::Nothing),
                // Documents kept in versions: there are none here, so a reader lists nothing.
                ("/document", json!({"calls": [[""]]}), Want::Nothing),
            ];
            for (path, body, want) in http {
                let key = reads_on(path);
                let reads = key.as_ref().or(reads);
                let (foreign, facts, memory, _) = view(reads);
                let want = match want {
                    Want::Facts => facts,
                    Want::Memory => memory,
                    Want::Nothing => vec![],
                };
                // A refused selection, or an ingest key's read: the HTTP read paths answer 403.
                let want_status = if reads.is_some() { 200 } else { 403 };
                let (status, answer) = post(&format!("{s}{path}{sel}"), &c.bearer, &body).await;
                let asked = if body.to_string().contains("deal:") {
                    entity_ids.clone()
                } else {
                    vec![]
                };
                assert_clean(&what(path), &answer, &foreign, &asked);
                assert_eq!(status, want_status, "{}: {answer}", what(path));
                assert_sees(&what(path), &answer, &want);
                checked += 1;
            }
            // `/browse` reads each episode by id: its own scope's, and 404 for every other (403 when refused).
            let key = reads_on("/browse");
            let reads_browse = key.as_ref().or(reads);
            let (foreign_browse, ..) = view(reads_browse);
            // The types' sums (`ls entities`) are what the caller's own listing of the type counts: added up from the
            // facts they may read, never from another's.
            if reads_browse.is_some() {
                let ls = |path: Value| json!({"op": "ls", "path": path, "limit": 1000});
                let (_, types) =
                    post(&format!("{s}/browse{sel}"), &c.bearer, &ls(json!(["entities"]))).await;
                let (status, deals) =
                    post(&format!("{s}/browse{sel}"), &c.bearer, &ls(json!(["entities", "deal"]))).await;
                let w = what("/browse ls entities");
                let types: Value = serde_json::from_str(&types).unwrap();
                let deal = types["children"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|t| t["name"] == "deal");
                let listed: Vec<Value> = match status {
                    200 => serde_json::from_str::<Value>(&deals).unwrap()["children"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default(),
                    _ => vec![],
                };
                let n = |v: Option<&Value>, k: &str| v.map_or(0, |v| v[k].as_u64().unwrap());
                assert_eq!(n(deal, "count"), listed.len() as u64, "{w}: {types}");
                assert_eq!(
                    n(deal, "facts"),
                    listed.iter().map(|e| n(Some(e), "count")).sum::<u64>(),
                    "{w}: {types} against {deals}"
                );
                checked += 1;
            }
            // Its spans, whole (`otel_spans`): listed, and read by trace, only where the caller reads the
            // episode each is read through; the span of no conversation too.
            let (status, answer) = post(
                &format!("{s}/browse{sel}"),
                &c.bearer,
                &json!({"op": "otel_traces"}),
            )
            .await;
            let w = what("/browse otel_traces");
            assert_clean(&w, &answer, &foreign_browse, &[]);
            if is_carol(c) && reads_browse.is_some_and(|s| s.to_string() == "org:acme") {
                assert_eq!(status, 200, "{w}: {answer}");
                assert_sees(&w, &answer, std::slice::from_ref(&TRACE.to_string()));
            }
            checked += 1;
            // The prompt versions its model calls say (`otel_prompts`), counted of the calls the caller reads alone.
            let (status, answer) = post(
                &format!("{s}/browse{sel}"),
                &c.bearer,
                &json!({"op": "otel_prompts", "days": 30}),
            )
            .await;
            let w = what("/browse otel_prompts");
            assert_clean(&w, &answer, &foreign_browse, &[]);
            if is_carol(c) && reads_browse.is_some_and(|s| s.to_string() == "org:acme") {
                assert_eq!(status, 200, "{w}: {answer}");
                assert_sees(
                    &w,
                    &answer,
                    &[format!("{TRACE}-prompt"), r#""version":"v7""#.into(), r#""calls":1"#.into(), r#""bad":1"#.into()],
                );
            } else {
                assert!(!answer.contains(r#""version":"v7""#), "{w}: {answer}");
            }
            checked += 1;
            for trace in [
                "5b8efff798038103d269b633813fc60c",
                "6c9fa0c0f1e2d3b4a5968778695a4b3c",
            ] {
                let (status, answer) = post(
                    &format!("{s}/browse{sel}"),
                    &c.bearer,
                    &json!({"op": "otel_trace", "trace_id": trace}),
                )
                .await;
                let w = what("/browse otel_trace");
                assert_clean(&w, &answer, &foreign_browse, &[]);
                if is_carol(c) && reads_browse.is_some_and(|s| s.to_string() == "org:acme") {
                    assert_eq!(status, 200, "{w}: {answer}");
                    assert_sees(&w, &answer, std::slice::from_ref(&TRACE.to_string()));
                }
                checked += 1;
            }
            // The feedback on them (`otel_feedback`, `otel_feedback_traces`): only where the caller reads the trace
            // it is on. Carol's note carries the trace's tag.
            for req in [
                json!({"op": "otel_feedback", "trace_id": OTEL_TRACE}),
                json!({"op": "otel_feedback", "conversation_id": OTEL_TRACE}),
                json!({"op": "otel_feedback_traces", "days": 30}),
            ] {
                let (status, answer) = post(&format!("{s}/browse{sel}"), &c.bearer, &req).await;
                let w = what("/browse otel_feedback");
                assert_clean(&w, &answer, &foreign_browse, &[]);
                if is_carol(c)
                    && reads_browse.is_some_and(|s| s.to_string() == "org:acme")
                    && req["conversation_id"].is_null()
                {
                    assert_eq!(status, 200, "{w}: {answer}");
                    let note = req["days"].is_null().then(|| TRACE.to_string());
                    let want: Vec<String> =
                        note.into_iter().chain([r#""bad":1"#.to_string()]).collect();
                    assert_sees(&w, &answer, &want);
                } else if status == 200 {
                    assert!(!answer.contains(r#""bad":1"#), "{w}: {answer}");
                }
                checked += 1;
            }
            for (id, home, tag) in &tags.episodes {
                let (reads, foreign) = (reads_browse, &foreign_browse);
                let own = reads.is_some_and(|s| &s.to_string() == home);
                let req = json!({"op": "episode", "id": id});
                let (status, answer) = post(&format!("{s}/browse{sel}"), &c.bearer, &req).await;
                let w = what("/browse episode");
                assert_clean(&w, &answer, foreign, &[]);
                let want = match (reads.is_some(), own) {
                    (false, _) => 403,
                    (true, true) => 200,
                    (true, false) => 404,
                };
                assert_eq!(status, want, "{w} {id}: {answer}");
                if own {
                    assert_sees(&w, &answer, std::slice::from_ref(tag));
                }
                checked += 1;
            }

            // `/me`: the caller's scope, memberships and the selected org's profile.
            let (status, me) = get(&format!("{s}/me{sel}"), &c.bearer).await;
            assert_clean(&what("/me"), &me, &foreign, &[]);
            assert_eq!(status, 200, "{}: {me}", what("/me"));
            assert_sees(&what("/me"), &me, &mine_profile);
            let mev: Value = serde_json::from_str(&me).unwrap();
            assert_eq!(
                mev["scope"],
                scope.as_ref().map_or(Value::Null, |s| json!(s.to_string())),
                "{}: {me}",
                what("/me")
            );
            // Memberships name only the caller's own orgs (none for an ingest key or the operator).
            let orgs: Vec<&str> = match &c.kind {
                Kind::Person(o) | Kind::Personal(o) => o.iter().map(|(o, _)| *o).collect(),
                Kind::Key { org, ingest, .. } if !ingest => vec![*org],
                _ => vec![],
            };
            let held: Vec<&str> = mev["memberships"]
                .as_object()
                .map(|m| m.keys().map(String::as_str).collect())
                .unwrap_or_default();
            assert_eq!(held, orgs, "{}: {me}", what("/me"));
            checked += 1;

            // MCP: initialize (the org's profile), tools/list, and every read tool.
            let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
            let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
            // A person who names no org and is in several or none is answered from the lobby (200, and still
            // clean: it reads nothing); anyone else without a scope is refused.
            let lobby = scope.is_none()
                && org.is_none()
                && team.is_none()
                && matches!(&c.kind, Kind::Person(o) if o.len() != 1);
            for (m, body, want) in [("initialize", init, &mine_profile), ("tools/list", list, &vec![])] {
                let (status, answer) = post(&format!("{s}/mcp{sel}"), &c.bearer, &body).await;
                let w = what(&format!("/mcp {m}"));
                assert_clean(&w, &answer, &foreign, &[]);
                assert_eq!(
                    status,
                    if scope.is_some() || lobby { 200 } else { 403 },
                    "{w}: {answer}"
                );
                assert_sees(&w, &answer, want);
                checked += 1;
            }
            let mut tools = vec![
                // The text answer reads the episodes its results cite (titles, lines, passages); JSON the facts.
                (
                    "search_memory",
                    json!({"query": "owner", "k": 50}),
                    mine_facts.clone(),
                ),
                (
                    "search_memory",
                    json!({"query": "owner", "k": 50, "format": "json"}),
                    mine_facts.clone(),
                ),
                // A dated search says what arrived in its window from the episodes' rows, whatever its words (these
                // share none with any episode): every episode the caller may read there, and no other reader's.
                (
                    "search_memory",
                    json!({"query": "zzunrelated", "k": 50, "start_date": "2000-01-01", "end_date": "2100-01-01"}),
                    mine_memory.clone(),
                ),
                (
                    "search_memory",
                    json!({"query": "zzunrelated", "k": 50, "start_date": "2000-01-01", "end_date": "2100-01-01",
                           "format": "json"}),
                    mine_memory.clone(),
                ),
                (
                    "query_memory",
                    json!({"query": {"find": "facts", "time": "all", "limit": 500}}),
                    mine_facts.clone(),
                ),
                (
                    "query_memory",
                    json!({"query": {"find": "count", "type": "deal", "group_by": "owner", "include": ["evidence"], "limit": 500}}),
                    mine_facts.clone(),
                ),
                (
                    "query_memory",
                    json!({"query": {"find": "metrics", "include": ["evidence"], "limit": 500}}),
                    mine_facts.clone(),
                ),
                (
                    "query_memory",
                    json!({"query": {"find": "passages", "text": "owner", "limit": 100}}),
                    mine_memory.clone(),
                ),
                // The memory browser's list tools: the same reads as /facts/list and /advice/list.
                ("list_facts", json!({"limit": 500}), mine_facts.clone()),
                ("list_advice", json!({}), vec![]),
            ];
            for e in entity_ids {
                let own = mine_facts.iter().any(|t| e == &format!("deal:{t}"));
                let want = if own { vec![e.clone()] } else { vec![] };
                tools.push(("get_entity", json!({"id": e}), want));
                // get_episode by a fact's subject reads the episodes its facts cite: only its own scope's.
                let tag = e.trim_start_matches("deal:").to_string();
                let want = if own { vec![tag] } else { vec![] };
                tools.push(("get_episode", json!({"episode_id": e}), want.clone()));
                tools.push(("get_episode", json!({"document": e}), want));
            }
            for (id, home, tag) in &tags.episodes {
                let own = reads.is_some_and(|s| &s.to_string() == home);
                let want = if own { vec![tag.clone()] } else { vec![] };
                tools.push(("get_episode", json!({"episode_id": id}), want));
            }
            // The session's transcript by its id: its owner reads it in the org's memory, no one else anywhere.
            let own = is_carol(c) && reads.is_some_and(|s| s.to_string() == "org:acme");
            let want = if own { vec![SESSION.to_string()] } else { vec![] };
            tools.push(("get_episode", json!({"episode_id": session_episode}), want));
            // The imported run's trace: acme's admin reads it in acme's memory, no one else anywhere.
            let own = is_acme_admin(c) && reads.is_some_and(|s| s.to_string() == "org:acme");
            let want = if own { vec![IMPORTED.to_string()] } else { vec![] };
            tools.push(("get_episode", json!({"episode_id": imported_episode}), want));
            // The application's trace the org's ingest key sent for carol: she reads it in the org's memory, by its
            // id and by its words, no one else anywhere.
            let own = is_carol(c) && reads.is_some_and(|s| s.to_string() == "org:acme");
            let want = if own { vec![TRACE.to_string()] } else { vec![] };
            tools.push(("get_episode", json!({"episode_id": trace_episode}), want.clone()));
            // (Its words, not its tag: an answer may say what was asked.)
            tools.push(("search_memory", json!({"query": "refund my order"}), want));
            for (tool, args, want) in tools {
                let (status, raw) = mcp_call(s, &sel, &c.bearer, tool, args.clone()).await;
                let w = what(&format!("/mcp {tool}"));
                let asked: Vec<String> = ["id", "document"]
                    .iter()
                    .filter_map(|k| args[*k].as_str().map(String::from))
                    .collect();
                assert_clean(&w, &raw, &foreign, &asked);
                match (&scope, ingest) {
                    // The lobby has no memory tool: each answers as an error naming what to do.
                    (None, _) if lobby => {
                        assert_eq!(status, 200, "{w}: {raw}");
                        let (text, failed) = tool_text(&raw);
                        assert!(failed && text.starts_with("no tool"), "{w}: {raw}");
                    }
                    (None, _) => assert_eq!(status, 403, "{w}: {raw}"),
                    (Some(_), true) => {
                        let (text, failed) = tool_text(&raw);
                        assert!(failed && text.contains("is an ingest key"), "{w}: {raw}");
                    }
                    (Some(_), false) => {
                        assert_eq!(status, 200, "{w}: {raw}");
                        let (text, _) = tool_text(&raw);
                        assert_sees(&w, &text, &want);
                        // What it may not read answers as what doesn't exist.
                        if tool == "get_episode" && want.is_empty() {
                            assert!(
                                text == "no such episode (or not visible)"
                                    || text.starts_with("no document "),
                                "{w} {args}: {text}"
                            );
                        }
                    }
                }
                checked += 1;
            }
            // The browser page's tools are listed on its own surface only, and never to a caller that can't read.
            let listing = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
            let sep = if sel.contains('?') { '&' } else { '?' };
            for (url, listed) in [
                (format!("{s}/mcp{sel}"), false),
                (format!("{s}/mcp{sel}{sep}surface=browser"), scope.is_some() && !ingest),
            ] {
                let (status, raw) = post(&url, &c.bearer, &listing).await;
                let w = what("/mcp tools/list");
                assert_eq!(
                    status == 200 && raw.contains("\"list_facts\"") && raw.contains("\"list_advice\""),
                    listed,
                    "{w} {url}: {raw}"
                );
                // query_memory (the page's raw-episode search) is listed on the same surface and no other.
                assert_eq!(
                    status == 200 && raw.contains("\"name\":\"query_memory\""),
                    listed,
                    "{w} {url} query_memory: {raw}"
                );
                checked += 1;
            }
            checked
        })
        .buffer_unordered(8)
        .collect::<Vec<usize>>()
        .await
        .into_iter()
        .sum();

    for c in &callers {
        // `/admin` views: a person sees the orgs they belong to and no other; keys and the outsider see none.
        let (status, all) = post(&format!("{s}/admin"), &c.bearer, &json!({"op": "show"})).await;
        assert_clean(&format!("{} /admin show", c.name), &all, &tags.all(), &[]);
        for org in ["acme", "globex", "default"] {
            let (status_one, one) = post(
                &format!("{s}/admin"),
                &c.bearer,
                &json!({"op": "show", "org": org}),
            )
            .await;
            // An org's view holds its own profile, and no memory or other org's profile.
            let foreign: Vec<String> = tags
                .all()
                .into_iter()
                .filter(|t| tags.profile.get(org) != Some(&t.as_str()))
                .collect();
            assert_clean(
                &format!("{} /admin show {org}", c.name),
                &one,
                &foreign,
                &[],
            );
            let member = matches!(&c.kind, Kind::Person(o) if o.iter().any(|(m, _)| *m == org));
            let expect = match &c.kind {
                Kind::Operator => 200,
                Kind::Person(_) if member => 200,
                _ => 403,
            };
            assert_eq!(status_one, expect, "{} /admin show {org}: {one}", c.name);
            if status_one == 200 && !matches!(c.kind, Kind::Operator) {
                // An org's view names its own members, never another org's.
                let other = if org == "acme" {
                    "globex.com"
                } else {
                    "acme.com"
                };
                assert!(!one.contains(other), "{} /admin show {org}: {one}", c.name);
            }
            checked += 1;
        }
        match &c.kind {
            Kind::Key { .. } | Kind::Personal(_) => assert_eq!(status, 403, "{}: {all}", c.name),
            Kind::Operator => assert_eq!(status, 200, "{all}"),
            Kind::Person(orgs) => {
                assert_eq!(status, 200, "{}: {all}", c.name);
                let v: Value = serde_json::from_str(&all).unwrap();
                let view: Vec<&str> = v["view"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(Value::as_str)
                    .collect();
                let mine: Vec<&str> = orgs.iter().map(|(o, _)| *o).collect();
                assert_eq!(view, mine, "{} /admin show: {all}", c.name);
            }
        }
    }

    checked += pinned_reads(s, &callers, &selections, tags).await;
    checked += cross_scope_reads(s, &store, &callers, &selections, tags, &person).await;
    checked += feedback_reaches_only_readers(s, &carol, &person).await;
    let keys = [a_ingest.as_str(), a_reader.as_str(), b_writer.as_str()];
    checked += trace_feedback_reaches_only_readers(s, &carol, &person, keys).await;
    checked += trace_lists_reach_only_readers(s, &carol, &person, keys).await;
    checked += trace_sessions_and_links_reach_only_readers(s, &carol, &person, &a_ingest).await;
    checked += trace_monitors_reach_only_admins(s, &carol, &person, keys).await;
    checked += transcripts_reach_only_admins(s, &carol, &person, keys).await;
    checked += open_traces_reach_only_members(s, &carol, &person, keys).await;
    checked += turns_reach_only_their_author(s, &store, &carol, &person, keys).await;
    checked += appended_messages_are_their_authors(s, &store, &carol, &person, keys).await;

    // Taken out of the org, carol's personal key goes with her: refused on every read, at once.
    admin(
        s,
        json!({"op": "remove_member", "org": "acme", "user": "carol@acme.com"}),
    )
    .await;
    // A server's view of the keys may be up to 5 s behind.
    let t = Instant::now();
    loop {
        let (status, raw) = post(
            &format!("{s}/search?team=a1"),
            &carol_key,
            &json!({"calls": [["owner", 50]]}),
        )
        .await;
        if status == 401 || status == 403 {
            assert!(
                !raw.contains("xteamalpha1") && !raw.contains(PRIVATE),
                "{raw}"
            );
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "carol's personal key still reads after she left: {status} {raw}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    eprintln!("checked {checked} responses");
}

/// A session's whole transcript (`POST /transcripts`, kept unless the org turns it off) is its author's and their
/// org's admins' alone. Acme's admin lists Carol's, reads its text and reads it with the session it ran in
/// (`conversation` with `full`), and each read is in acme's audit naming whose it was. No one else reads it on any
/// path: not a plain member (the admin ops refused, and neither `get_episode`, by id or by document, nor search
/// returns it), not another org's admin, not a key. A part she forgot is read by no one, her admins included. Once
/// acme sets `transcripts_admins` false, its admin is refused too.
async fn transcripts_reach_only_admins(
    s: &str,
    carol: &str,
    person: &impl Fn(&str) -> String,
    [_, a_reader, _]: [&str; 3],
) -> usize {
    let mut checked = 0;
    let (alice, bob, gary) = (
        person("alice@acme.com"),
        person("bob@acme.com"),
        person("gary@globex.com"),
    );
    let (kept_tag, forgot_tag) = ("xtranscriptkept", "xtranscriptforgot");
    let session = "s-xtranscriptiso";
    let part = |from: u64, said: &str| {
        json!({"harness": "claude-code", "repo": "launch", "session_id": session, "from": from,
               "text": format!("Claude Code session {session} in launch: its transcript from entry {from}.\n\n\
                                Result of Bash (call 1):\n  {said} launch plan")})
    };
    let mut ids = vec![];
    for (from, said) in [(0, kept_tag), (5, forgot_tag)] {
        let (status, body) = post(
            &format!("{s}/transcripts?org=acme"),
            carol,
            &part(from, said),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            v["kept"], true,
            "transcripts are kept unless the org turns them off: {body}"
        );
        ids.push(v["episode_id"].as_str().unwrap().to_string());
    }
    // The engine session that ran in it names the harness's id for the conversation (`thread`).
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        carol,
        "start_session",
        json!({"context": "xtranscriptiso plan the launch", "harness": "claude-code", "thread": session}),
    )
    .await;
    let (text, failed) = tool_text(&raw);
    assert!(!failed, "{raw}");
    let sid = serde_json::from_str::<Value>(&text).unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    // She forgets the second part: no one reads it from here on.
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        carol,
        "forget_memory",
        json!({"episode_id": ids[1]}),
    )
    .await;
    assert!(!tool_text(&raw).1, "{raw}");
    let list = json!({"op": "transcripts", "org": "acme", "user": "carol@acme.com"});
    let one =
        json!({"op": "transcript", "org": "acme", "harness": "claude-code", "session": session});
    let full = json!({"op": "conversation", "org": "acme", "id": sid, "full": true});
    let as_ = |bearer: &str, req: &Value| {
        let (url, bearer, req) = (format!("{s}/admin"), bearer.to_string(), req.clone());
        async move { post(&url, &bearer, &req).await }
    };
    // Acme's admin reads it through each admin read, the forgotten part in none.
    let (status, body) = as_(&alice, &list).await;
    assert_eq!(status, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    let t = &v["transcripts"][0];
    assert!(
        t["author"] == "carol@acme.com" && t["session"] == session && t["parts"] == 1,
        "{body}"
    );
    assert!(
        t["conversations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == sid.as_str()),
        "the listing names the session that ran in it: {body}"
    );
    let (status, body) = as_(&alice, &one).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(kept_tag), "{body}");
    assert!(
        !body.contains(forgot_tag),
        "a part she forgot is read: {body}"
    );
    let (status, body) = as_(&alice, &full).await;
    assert_eq!(status, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    let text = v["full_transcript"]["text"].as_str().unwrap_or_default();
    assert!(text.contains(kept_tag), "{body}");
    assert!(
        !body.contains(forgot_tag),
        "a part she forgot is read: {body}"
    );
    checked += 3;
    // Each read is in acme's audit: who read whose.
    let (status, body) = as_(
        &alice,
        &json!({"op": "audit", "org": "acme", "kind": "read", "since_secs": 3600}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    let audited = v["events"].as_array().unwrap().iter().filter(|r| {
        r["actor"] == "alice@acme.com"
            && r["path"] == "/admin transcript"
            && r["of"] == "carol@acme.com"
    });
    assert!(
        audited.count() >= 2,
        "acme's audit lacks its admin's reads of Carol's transcript: {body}"
    );
    // No one else reads it, by any admin op, nor through the memory's reads.
    for (who, what) in [
        (bob.as_str(), "a plain member"),
        (gary.as_str(), "another org's admin"),
        (a_reader, "acme's reader key"),
    ] {
        for req in [&list, &one, &full] {
            let (status, body) = as_(who, req).await;
            assert_eq!(status, 403, "{what}: {req}: {body}");
            assert!(!body.contains(kept_tag), "{what}: {req}: {body}");
            checked += 1;
        }
    }
    // By id, by its part's document, or listed under its session's: neither its text nor a part's name.
    for (args, lists) in [
        (json!({"episode_id": ids[0]}), false),
        (
            json!({"document": format!("transcripts/claude-code/{session}/00000000")}),
            false,
        ),
        (
            json!({"document": format!("transcripts/claude-code/{session}/")}),
            true,
        ),
    ] {
        for who in [&bob, &alice] {
            let (_, raw) = mcp_call(s, "?org=acme", who, "get_episode", args.clone()).await;
            assert!(!raw.contains(kept_tag), "{args}: {raw}");
            assert!(
                !lists || !raw.contains(&format!("{session}/0")),
                "{args}: {raw}"
            );
            checked += 1;
        }
    }
    // Searched by what it says (the search names what it was asked, so not by the tag itself).
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &bob,
        "search_memory",
        json!({"query": "launch plan Bash"}),
    )
    .await;
    assert!(!raw.contains(kept_tag) && !raw.contains(&ids[0]), "{raw}");
    checked += 1;
    // Its admins' access is the org's to turn off (an org setting, not a team's): then its admin is refused too.
    let off = |team: Option<&str>| {
        json!({"op": "set_settings", "org": "acme", "team": team,
                                          "settings": {"transcripts_admins": false}})
    };
    let (status, body) = as_(&alice, &off(Some("a1"))).await;
    assert_eq!(status, 400, "{body}");
    let (status, body) = as_(&alice, &off(None)).await;
    assert_eq!(status, 200, "{body}");
    for req in [&list, &one] {
        let (status, body) = as_(&alice, req).await;
        assert_eq!(status, 403, "transcripts_admins off: {req}: {body}");
        assert!(!body.contains(kept_tag), "{body}");
        checked += 1;
    }
    let (status, body) = as_(&alice, &full).await;
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains(kept_tag), "transcripts_admins off: {body}");
    // Its author still reads her own.
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        carol,
        "get_episode",
        json!({"episode_id": ids[0]}),
    )
    .await;
    assert!(raw.contains(kept_tag), "{raw}");
    checked + 1
}

/// Messages appended to a session (`POST /turns`) are their author's alone, whatever the request says of whose they are.
/// A session of the same app and id is another one for each person: Bob's append to "hers" numbers from 1 in his own and
/// changes nothing of hers, and his forget of hers finds none. Everyone else, admin and operator among them, is answered
/// about hers as about one nobody has; no key appends or forgets, nor someone whose place in the org was taken. No
/// message reaches `search_memory` or `get_advice`, hers neither, nor another reader by its document.
async fn appended_messages_are_their_authors(
    s: &str,
    store: &Store,
    carol: &str,
    person: &impl Fn(&str) -> String,
    [a_ingest, a_reader, b_writer]: [&str; 3],
) -> usize {
    let mut checked = 0;
    let (alice, bob, gary) = (
        person("alice@acme.com"),
        person("bob@acme.com"),
        person("gary@globex.com"),
    );
    let (hers, nobodys) = ("s-xapphers", "s-xappnone");
    let append = |bearer: &str, session: &str, id: &str, said: &str| {
        let (url, bearer) = (format!("{s}/turns?org=acme"), bearer.to_string());
        let req = json!({"app": "helpdesk", "session_id": session, "user": "carol@acme.com",
            "author": "carol@acme.com", "messages": [{"id": id, "role": "user", "content": said}]});
        async move { post(&url, &bearer, &req).await }
    };
    let ask = |bearer: &str, path: &str, req: Value| {
        let (url, bearer) = (format!("{s}{path}?org=acme"), bearer.to_string());
        async move { post(&url, &bearer, &req).await }
    };
    let whole =
        |session: &str| json!({"session_id": session, "app": "helpdesk", "user": "carol@acme.com"});
    let (status, body) = append(carol, hers, "m1", "xappcarol turbine manual").await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(r#""stored":1"#), "{body}");
    // Bob, naming her session and her: his own, from 1, with none of hers in it.
    let (status, body) = append(&bob, hers, "m1", "xappbob turbine manual").await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        (status, &v["stored"], &v["first_seq"]),
        (200, &json!(1), &json!(1)),
        "{body}"
    );
    for (who, mine, not) in [
        (carol, "xappcarol", "xappbob"),
        (&bob, "xappbob", "xappcarol"),
    ] {
        for (path, req) in [
            ("/turns/read", whole(hers)),
            ("/turns/search", json!({"query": "turbine"})),
        ] {
            let (status, body) = ask(who, path, req).await;
            assert_eq!(status, 200, "{body}");
            assert!(
                body.contains(mine) && !body.contains(not),
                "LEAK {path}: {body}"
            );
            checked += 1;
        }
    }
    let (status, body) = ask(&bob, "/turns/forget", whole(hers)).await;
    assert!(
        status == 200 && body.contains(r#""forgotten":true"#),
        "{body}"
    );
    let (_, body) = ask(carol, "/turns/read", whole(hers)).await;
    assert!(body.contains("xappcarol"), "bob's forget took hers: {body}");
    checked += 1;
    let key = |name: &str, role: &str| {
        let k = format!("msk_{}{name}", uuid::Uuid::new_v4().simple());
        let change =
            json!({"op": "create_key", "org": "acme", "name": name, "role": role, "key": k});
        async move {
            admin(s, change).await;
            k
        }
    };
    let (writer, recorder) = (
        key("appendwriter", "writer").await,
        key("appendrecorder", "recorder").await,
    );
    let doc = format!("transcripts/helpdesk/{hers}/t0000000001");
    for (who, bearer, writes) in [
        ("a plain member", bob.as_str(), true),
        ("acme's admin", alice.as_str(), true),
        ("another org's admin", gary.as_str(), false),
        ("acme's ingest key", a_ingest, false),
        ("acme's reader key", a_reader, false),
        ("acme's writer key", &writer, false),
        ("another org's writer key", b_writer, false),
        ("the recorder key", &recorder, false),
        ("the operator's key", ADMIN_KEY, false),
    ] {
        let (status, body) = append(bearer, nobodys, "m1", "xappforged").await;
        assert_eq!(status == 200, writes, "{who} appends: {status} {body}");
        let (status, body) = ask(bearer, "/turns/forget", whole("s-xappnever")).await;
        assert_eq!(status == 200, writes, "{who} forgets: {status} {body}");
        let (_, body) = ask(
            bearer,
            "/turns/forget",
            json!({"app": "helpdesk", "session_id": hers, "seq": 1}),
        )
        .await;
        let v: Value = serde_json::from_str(&body).unwrap_or_default();
        // Bob forgot his own session of that id.
        assert!(
            who == "a plain member" || v["forgotten"] != true,
            "{who} forgets hers: {body}"
        );
        for path in ["/turns/sessions", "/turns/read", "/turns/search"] {
            let (status, body) = ask(bearer, path, whole(hers)).await;
            let none = ask(bearer, path, whole("s-xappnever")).await;
            assert_eq!(
                (status, body.replace(hers, "s-xappnever")),
                none,
                "{who} on {path}"
            );
            assert!(!body.contains("xappcarol"), "LEAK {who} {path}: {body}");
            checked += 1;
        }
        let (_, raw) = mcp_call(
            s,
            "?org=acme",
            bearer,
            "get_episode",
            json!({"document": doc}),
        )
        .await;
        assert!(
            !raw.contains("xappcarol"),
            "LEAK {who} by its document: {raw}"
        );
        checked += 3;
    }
    // Nor the recorder key acting for Carol: none of these routes takes `x-memstore-as`.
    let mut one = whole(hers);
    one["seq"] = json!(1);
    one["messages"] = json!([{"id": "m9", "role": "user", "content": "xappacted"}]);
    for path in [
        "/turns",
        "/turns/forget",
        "/turns/sessions",
        "/turns/read",
        "/turns/search",
    ] {
        let r = CLIENT
            .post(format!("{s}{path}"))
            .bearer_auth(&recorder)
            .header("x-memstore-as", "carol@acme.com")
            .json(&one)
            .send()
            .await
            .unwrap();
        let (status, body) = (r.status(), r.text().await.unwrap());
        assert!(
            status == 403 && body.contains("x-memstore-as is taken on"),
            "LEAK acting for her on {path}: {status} {body}"
        );
        checked += 1;
    }
    let (_, body) = ask(carol, "/turns/read", whole(hers)).await;
    assert!(body.contains("xappcarol"), "someone took hers: {body}");
    assert!(!body.contains("xappacted"), "a key added to hers: {body}");
    for who in [carol, &bob, &alice] {
        for (tool, args) in [
            ("search_memory", json!({"query": "turbine manual"})),
            ("get_advice", json!({"question": "turbine manual"})),
        ] {
            let (_, raw) = mcp_call(s, "?org=acme", who, tool, args).await;
            assert!(!raw.contains("xapp"), "a message in {tool}: {raw}");
            checked += 1;
        }
    }
    // Hers in the store are read by no one else's principal, in any version.
    let vis = store
        .fresh_visibility(&Scope::org("acme").unwrap(), "main")
        .await
        .unwrap();
    for (_, ids) in vis.document_versions(&doc) {
        let read = |who: &str| {
            let who = memstore::Principal::new(who, &["acme"]);
            ids.iter()
                .filter(|id| vis.can_see_episode(id, &who))
                .count()
        };
        assert_eq!((read("carol@acme.com"), read("alice@acme.com")), (1, 0));
        checked += 1;
    }
    checked
}

/// The turns of a person's sessions (`/turns/search`, `/turns/read`, `search_sessions`, and `/turns/resume` and
/// `resume_session`, which hand one on to another agent) are theirs alone. Every other
/// caller, their org's admin and every key among them, is answered about Carol's session word for word as about one
/// nobody ever had, whatever the request says of whose it is; and Bob, whose session has the id one of hers has, finds
/// his own turns there and none of hers. Before her parts are indexed and after, and also while the org opens its
/// members' traces to each other. No turn reaches `search_memory`, hers neither.
async fn turns_reach_only_their_author(
    s: &str,
    store: &Store,
    carol: &str,
    person: &impl Fn(&str) -> String,
    [a_ingest, a_reader, b_writer]: [&str; 3],
) -> usize {
    let mut checked = 0;
    let (alice, bob, gary) = (
        person("alice@acme.com"),
        person("bob@acme.com"),
        person("gary@globex.com"),
    );
    // One session of hers alone, one whose id Bob has a session of too; and an id nobody has.
    let (hers, both, nobodys) = ("s-xturnhers", "s-xturnboth", "s-xturnnone");
    for (who, session, tag) in [
        (carol, hers, "xturncarola"),
        (carol, both, "xturncarolb"),
        (bob.as_str(), both, "xturnbob"),
    ] {
        let part = json!({"harness": "claude-code", "repo": "launch", "session_id": session, "from": 0,
            "text": format!("Claude Code session {session} in launch: its transcript from entry 0.\n\n\
                             User:\n  {tag} calibrate the gyroscope\n\n\
                             Claude:\n  {tag} gyroscope calibrated")});
        let (status, body) = post(&format!("{s}/transcripts?org=acme"), who, &part).await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(r#""kept":true"#), "{body}");
    }
    let key = |name: &str, role: &str| {
        let k = format!("msk_{}{name}", uuid::Uuid::new_v4().simple());
        let change =
            json!({"op": "create_key", "org": "acme", "name": name, "role": role, "key": k});
        async move {
            admin(s, change).await;
            k
        }
    };
    let (writer, recorder) = (
        key("turnswriter", "writer").await,
        key("turnsrecorder", "recorder").await,
    );
    let ask = |bearer: &str, path: &str, req: &Value| {
        let (url, bearer, req) = (
            format!("{s}{path}?org=acme"),
            bearer.to_string(),
            req.clone(),
        );
        async move { post(&url, &bearer, &req).await }
    };
    // As the recorder key acts for Carol, in the org it is of.
    let acting = |path: &str, req: &Value| {
        let r = CLIENT
            .post(format!("{s}{path}"))
            .bearer_auth(&recorder)
            .header("accept", "application/json, text/event-stream")
            .header("x-memstore-as", "carol@acme.com")
            .json(req)
            .send();
        async move {
            let r = r.await.unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        }
    };
    let tool = |name: &str, args: &Value| {
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": name, "arguments": args}})
    };
    let acme = Scope::org("acme").unwrap();
    // The same while the org opens its members' traces to each other (`Settings::open_traces`): that is another read.
    for (indexed, opened) in [(false, false), (false, true), (true, true), (true, false)] {
        if indexed && opened {
            store.fresh_visibility(&acme, "main").await.unwrap();
            memstore::turns::sync_now(store, &acme).await.unwrap();
        }
        admin(
            s,
            json!({"op": "set_settings", "org": "acme", "settings": {"open_traces": opened}}),
        )
        .await;
        let (status, body) = ask(&bob, "/browse", &json!({"op": "open_traces"})).await;
        assert_eq!(status == 200 && body.contains(hers), opened, "{body}");
        if opened {
            // By the id her trace has there, neither.
            let v: Value = serde_json::from_str(&body).unwrap();
            let traces = v["traces"].as_array().unwrap();
            let ids = traces.iter().filter(|t| t["mine"] == false);
            for id in ids.filter_map(|t| t["id"].as_str()) {
                for (path, req) in [
                    ("/turns/read", json!({"session_id": id})),
                    (
                        "/turns/search",
                        json!({"session_id": id, "query": "gyroscope"}),
                    ),
                ] {
                    let (_, body) = ask(&bob, path, &req).await;
                    assert!(!body.contains("xturncarol"), "LEAK {path} {req}: {body}");
                    checked += 1;
                }
            }
        }
        // What each asks of a session: found by its words, listed, read; and naming Carol as whose it is.
        let asks = |session: &str| {
            let whose = json!({"user": "carol@acme.com", "author": "carol@acme.com", "query": "gyroscope",
                               "session_id": session});
            [
                (
                    "/turns/search",
                    json!({"query": "gyroscope", "session_id": session}),
                ),
                ("/turns/search", json!({"session_id": session})),
                ("/turns/search", whose.clone()),
                ("/turns/read", json!({"session_id": session})),
                ("/turns/read", whose.clone()),
                ("/turns/resume", json!({"session_id": session})),
                ("/turns/resume", whose),
            ]
        };
        // She finds and reads her own, hers and not Bob's, and so does he.
        for (who, session, mine, not) in [
            (carol, hers, "xturncarola", "xturnbob"),
            (carol, both, "xturncarolb", "xturnbob"),
            (bob.as_str(), both, "xturnbob", "xturncarol"),
        ] {
            for (path, req) in asks(session) {
                let (status, body) = ask(who, path, &req).await;
                assert_eq!(status, 200, "{path} {req}: {body}");
                assert!(
                    body.contains(mine) && !body.contains(not),
                    "indexed {indexed}, opened {opened}: {path} {req}: {body}"
                );
                checked += 1;
            }
        }
        // Everyone else, about hers and about one nobody has: one answer.
        for (who, bearer) in [
            ("a plain member", bob.as_str()),
            ("acme's admin", alice.as_str()),
            ("another org's admin", gary.as_str()),
            ("acme's ingest key", a_ingest),
            ("acme's reader key", a_reader),
            ("acme's writer key", &writer),
            ("another org's writer key", b_writer),
            ("the recorder key", &recorder),
            ("the operator's key", ADMIN_KEY),
        ] {
            for ((path, real), (_, none)) in asks(hers).into_iter().zip(asks(nobodys)) {
                let (status, body) = ask(bearer, path, &real).await;
                let made_up = ask(bearer, path, &none).await;
                assert_eq!(
                    (status, body.replace(hers, nobodys)),
                    made_up,
                    "{who} is told of her session (traces opened: {opened}): {path} {real}"
                );
                assert!(
                    !body.contains("xturncarol"),
                    "LEAK {who} {path}, traces opened: {opened}: {body}"
                );
                checked += 2;
            }
            // Nor is hers the session handed on to them, whatever they say of where or whose it was.
            for any in [
                json!({}),
                json!({"repo": "launch"}),
                json!({"repo": "launch", "not_app": "codex", "user": "carol@acme.com"}),
            ] {
                let (_, body) = ask(bearer, "/turns/resume", &any).await;
                assert!(
                    !body.contains("xturncarol") && !body.contains(hers),
                    "LEAK {who} is handed her session: {any}: {body}"
                );
                let (_, raw) = mcp_call(s, "?org=acme", bearer, "resume_session", any).await;
                assert!(
                    !raw.contains("xturncarol") && !raw.contains(hers),
                    "LEAK {who} is handed her session over MCP: {raw}"
                );
                checked += 2;
            }
            for all in [json!({"query": "gyroscope"}), json!({})] {
                let (_, body) = ask(bearer, "/turns/search", &all).await;
                assert!(
                    !body.contains("xturncarol") && !body.contains(hers),
                    "LEAK {who}: {all}: {body}"
                );
                let (_, raw) = mcp_call(s, "?org=acme", bearer, "search_sessions", all).await;
                assert!(
                    !raw.contains("xturncarol") && !raw.contains(hers),
                    "LEAK {who} over MCP: {raw}"
                );
                checked += 2;
            }
        }
        // Nor the recorder key when it acts for Carol, whose turns match: the routes and the tool are refused it, by
        // name, while what it may call for her answers.
        let (status, raw) = acting(
            "/mcp",
            &tool("search_memory", &json!({"query": "gyroscope"})),
        )
        .await;
        assert!(
            status == 200 && raw.contains(r#""isError":false"#),
            "the recorder key doesn't act for her: {status} {raw}"
        );
        for ((path, real), (_, none)) in asks(hers).into_iter().zip(asks(nobodys)) {
            for (path, real, none, why) in [
                (
                    path,
                    real.clone(),
                    none.clone(),
                    "x-memstore-as is taken on",
                ),
                (
                    "/mcp",
                    tool("search_sessions", &real),
                    tool("search_sessions", &none),
                    "is not a tool a recorder key may call for a member",
                ),
            ] {
                let (status, body) = acting(path, &real).await;
                assert!(
                    !body.contains("xturncarol") && body.contains(why),
                    "LEAK acting for her: {path} {real}: {status} {body}"
                );
                assert_eq!(
                    (status, body.replace(hers, nobodys)),
                    acting(path, &none).await
                );
                checked += 2;
            }
        }
        for args in [json!({"session_id": hers}), json!({"repo": "launch"})] {
            let (status, body) = acting("/mcp", &tool("resume_session", &args)).await;
            assert!(
                !body.contains("xturncarol")
                    && body.contains("is not a tool a recorder key may call for a member"),
                "LEAK acting for her, handed her session: {args}: {status} {body}"
            );
            checked += 1;
        }
        // The memory's own search holds no turn, for her either.
        for who in [carol, &bob, &alice] {
            for query in ["gyroscope", "calibrate the gyroscope"] {
                let (_, raw) = mcp_call(
                    s,
                    "?org=acme",
                    who,
                    "search_memory",
                    json!({"query": query}),
                )
                .await;
                assert!(!raw.contains("xturn"), "a turn in search_memory: {raw}");
                let (_, raw) = mcp_call(
                    s,
                    "?org=acme",
                    who,
                    "get_advice",
                    json!({"question": query}),
                )
                .await;
                assert!(!raw.contains("xturn"), "a turn in get_advice: {raw}");
                checked += 2;
            }
        }
    }
    // Work carried from agent to agent is one chain, named by its first session's id (a part's sender says which
    // session its own took up: `resumes`). Hers is read through it by her alone: Bob, who says a session of his took
    // hers up, reads his own and nothing of hers, and whichever of her ids anyone else names, they are handed none.
    let (next, his) = ("s-xturnnext", "s-xturnhisnext");
    for (who, session, tag) in [
        (carol, next, "xturncarolnext"),
        (bob.as_str(), his, "xturnbobnext"),
    ] {
        let part = json!({"harness": "codex", "repo": "launch", "session_id": session, "from": 0,
            "resumes": {"app": "claude-code", "session_id": hers},
            "checkout": {"remote": "https://carol:xturnsecret@example.com/acme/launch.git", "branch": "main"},
            "text": format!("Codex session {session} in launch: its transcript from entry 0.\n\n\
                             User:\n  {tag} mount the gyroscope\n\n\
                             Codex:\n  {tag} gyroscope mounted")});
        let (status, body) = post(&format!("{s}/transcripts?org=acme"), who, &part).await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(r#""kept":true"#), "{body}");
    }
    let (_, body) = ask(carol, "/turns/resume", &json!({"session_id": hers})).await;
    assert!(
        body.contains("xturncarolnext") && body.contains(next) && !body.contains("xturnbob"),
        "her chain's id reads the session of hers that took it up: {body}"
    );
    assert!(
        !body.contains("xturnsecret"),
        "what signs in to a remote is kept: {body}"
    );
    let exact = json!({"session_id": hers, "exact": true});
    let (_, body) = ask(carol, "/turns/resume", &exact).await;
    assert!(
        body.contains("xturncarola") && !body.contains("xturncarolnext"),
        "the session named itself: {body}"
    );
    checked += 3;
    for (who, bearer) in [("bob", bob.as_str()), ("alice", &alice), ("gary", &gary)] {
        for req in [
            json!({"session_id": hers}),
            json!({"session_id": hers, "status": true}),
            json!({"session_id": next}),
            json!({"session_id": his}),
            json!({"session_id": his, "status": true}),
            json!({"repo": "launch", "not_app": "gemini"}),
        ] {
            let (_, body) = ask(bearer, "/turns/resume", &req).await;
            assert!(
                !body.contains("xturncarol") && !body.contains(next),
                "LEAK {who} reads her chain: {req}: {body}"
            );
            checked += 1;
        }
    }
    // Her session's page says where its work went (`/admin {op: "conversation", chain: true}`): her own two sessions
    // and never Bob's, which only says it took hers up. A session of the chain is read through it (`member`), and no
    // other; Bob, a member of her org, and Gary, of another, are refused her page whole, and Bob's own page names
    // none of her sessions.
    let started = |who: &str, harness: &str, thread: &str| {
        let args =
            json!({"context": "mount the gyroscope again", "harness": harness, "thread": thread});
        let (who, s) = (who.to_string(), s.to_string());
        async move {
            let (_, raw) = mcp_call(&s, "?org=acme", &who, "start_session", args).await;
            serde_json::from_str::<Value>(&tool_text(&raw).0).unwrap_or_default()["session_id"]
                .as_str()
                .unwrap_or_else(|| panic!("a session started: {raw}"))
                .to_string()
        }
    };
    let page = started(carol, "claude-code", hers).await;
    let bobs = started(&bob, "codex", his).await;
    let read = |id: &str, more: Value| {
        let mut req = json!({"op": "conversation", "org": "acme", "id": id});
        req.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        req
    };
    let (status, raw) = post(
        &format!("{s}/admin"),
        carol,
        &read(&page, json!({"chain": true})),
    )
    .await;
    let v: Value = serde_json::from_str(&raw).unwrap_or_default();
    let ids: Vec<&str> = v["chain"]["members"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["session_id"].as_str())
        .collect();
    assert!(
        status == 200
            && ids == [hers, next]
            && v["full_transcript"].is_null()
            && !raw.contains("gyroscope mounted")
            && !raw.contains("gyroscope calibrated")
            && !raw.contains(his),
        "her chain is her sessions, with no text: {status} {raw}"
    );
    let member = json!({"full": true, "member": {"app": "codex", "session_id": next}});
    let (_, raw) = post(&format!("{s}/admin"), carol, &read(&page, member)).await;
    assert!(
        raw.contains("xturncarolnext") && !raw.contains("xturnbob"),
        "a session of her chain: {raw}"
    );
    for (app, other) in [("codex", his), ("claude-code", both), ("codex", nobodys)] {
        let member = json!({"full": true, "member": {"app": app, "session_id": other}});
        let (_, raw) = post(&format!("{s}/admin"), carol, &read(&page, member)).await;
        assert!(
            !raw.contains("xturnbob") && !raw.contains("xturncarolb"),
            "LEAK a session not of her chain ({other}): {raw}"
        );
    }
    for (who, bearer) in [("bob", bob.as_str()), ("gary", &gary)] {
        for more in [
            json!({"chain": true}),
            json!({"full": true, "member": {"app": "codex", "session_id": next}}),
        ] {
            let (status, raw) = post(&format!("{s}/admin"), bearer, &read(&page, more)).await;
            assert!(
                status != 200 && !raw.contains(next) && !raw.contains("xturncarol"),
                "LEAK {who} reads her chain's page: {status} {raw}"
            );
        }
    }
    let (_, raw) = post(
        &format!("{s}/admin"),
        &bob,
        &read(&bobs, json!({"chain": true})),
    )
    .await;
    assert!(
        !raw.contains(hers) && !raw.contains(next) && !raw.contains("xturncarol"),
        "LEAK Bob's page names her sessions: {raw}"
    );
    // Her org's admin reads the same chain while the org lets its admins read transcripts, and none of it once
    // the org doesn't: no chain, and no session of it.
    let members = |raw: &str| -> Vec<String> {
        serde_json::from_str::<Value>(raw).unwrap_or_default()["chain"]["members"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["session_id"].as_str().map(String::from))
            .collect()
    };
    let lets = |on: bool| json!({"op": "set_settings", "org": "acme", "settings": {"transcripts_admins": on}});
    let member = json!({"full": true, "member": {"app": "codex", "session_id": next}});
    let (status, body) = post(&format!("{s}/admin"), &alice, &lets(true)).await;
    assert_eq!(status, 200, "{body}");
    let (_, raw) = post(
        &format!("{s}/admin"),
        &alice,
        &read(&page, json!({"chain": true})),
    )
    .await;
    assert!(
        members(&raw) == [hers, next] && !raw.contains(his),
        "her admin reads her chain: {raw}"
    );
    let (status, body) = post(&format!("{s}/admin"), &alice, &lets(false)).await;
    assert_eq!(status, 200, "{body}");
    for more in [json!({"chain": true}), member.clone()] {
        let (_, raw) = post(&format!("{s}/admin"), &alice, &read(&page, more)).await;
        assert!(
            members(&raw).is_empty() && !raw.contains(next) && !raw.contains("xturncarol"),
            "LEAK transcripts_admins off, her admin reads her chain: {raw}"
        );
    }
    let (status, body) = post(&format!("{s}/admin"), &alice, &lets(true)).await;
    assert_eq!(status, 200, "{body}");
    checked += 13;
    // The session that took hers up, forgotten: its link went with its part, so her chain's id reads hers again
    // and nothing of the forgotten one, by either id.
    let (_, body) = ask(
        carol,
        "/turns/resume",
        &json!({"session_id": next, "exact": true}),
    )
    .await;
    let part = serde_json::from_str::<Value>(&body).unwrap()["episodes"][0]
        .as_str()
        .expect("the part read")
        .to_string();
    let forget = json!({"episode_id": part});
    let (_, raw) = mcp_call(s, "?org=acme", carol, "forget_memory", forget).await;
    assert!(raw.contains("forgot"), "{raw}");
    for req in [json!({"session_id": hers}), json!({"session_id": next})] {
        let (_, body) = ask(carol, "/turns/resume", &req).await;
        assert!(
            !body.contains("xturncarolnext"),
            "a forgotten session is still handed on: {req}: {body}"
        );
        checked += 1;
    }
    let (_, body) = ask(carol, "/turns/resume", &json!({"session_id": hers})).await;
    assert!(
        body.contains("xturncarola"),
        "her chain goes on from the session it began with: {body}"
    );
    // And her page names the forgotten session no more, nor reads it.
    for more in [json!({"chain": true}), member] {
        let (_, raw) = post(&format!("{s}/admin"), carol, &read(&page, more)).await;
        assert!(
            members(&raw).is_empty() && !raw.contains(next) && !raw.contains("xturncarolnext"),
            "a forgotten session is still on her page: {raw}"
        );
        checked += 1;
    }
    checked + 1
}

/// An org that opens its traces (`Settings::open_traces`, which only the operator turns on): its members read each
/// other's transcripts, with no name on them, and nothing more of each other's. No one outside it, no key and no
/// team's selection reads them; only its author deletes one, and then no one reads it, nor is it kept again.
async fn open_traces_reach_only_members(
    s: &str,
    carol: &str,
    person: &impl Fn(&str) -> String,
    [a_ingest, a_reader, b_writer]: [&str; 3],
) -> usize {
    let mut checked = 0;
    let (alice, bob, gary) = (
        person("alice@acme.com"),
        person("bob@acme.com"),
        person("gary@globex.com"),
    );
    const RECORDER: &str = "msk_xopentracesrecorderkey0123456789abcdef";
    let (one, two) = ("xopentraceone", "xopentracetwo");
    let session = "s-xopentrace";
    let part = |from: u64, said: &str| {
        json!({"harness": "claude-code", "repo": "launch", "session_id": session, "from": from,
               "text": format!("Result of Bash (call 1):\n  /Users/carolhome/launch by carol@acme.com {said}")})
    };
    let keep = |bearer: &str, part: Value| {
        let (url, bearer) = (format!("{s}/transcripts?org=acme"), bearer.to_string());
        async move {
            let (status, body) = post(&url, &bearer, &part).await;
            assert_eq!(status, 200, "{body}");
            serde_json::from_str::<Value>(&body).unwrap()
        }
    };
    for (from, said) in [(0, one), (4, two)] {
        assert_eq!(keep(carol, part(from, said)).await["kept"], true);
    }
    let browse = |sel: &str, bearer: &str, req: Value| {
        let (url, bearer) = (format!("{s}/browse{sel}"), bearer.to_string());
        async move { post(&url, &bearer, &req).await }
    };
    let list = json!({"op": "open_traces"});
    let set = |on: bool, team: Option<&str>| json!({"op": "set_settings", "org": "acme", "team": team, "settings": {"open_traces": on}});
    let admin_url = format!("{s}/admin");

    // Her own trace key, for a machine with no plugin: Claude Code's OpenTelemetry sends her sessions with it. Its
    // spans name the account and the organization her agent runs under, neither of them who she is here.
    let (own_key, shared_key) = (
        "msk_xopentracescarolsownkey0123456789ab",
        "msk_xopentracesacmeskey0123456789abcdef",
    );
    let expires = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let now = expires.as_nanos() as u64;
    let expires = expires.as_secs() as i64 + 86_400;
    for (who, key) in [
        (
            carol,
            json!({"op": "create_key", "org": "acme", "name": "otel_xopen", "role": "ingest", "personal": true,
                   "key": own_key, "expires_at": expires}),
        ),
        (
            &alice,
            json!({"op": "create_key", "org": "acme", "name": "otel_xopen_acme", "role": "ingest",
                   "readers": ["user:carol@acme.com"], "key": shared_key}),
        ),
    ] {
        let (status, body) = post(&format!("{s}/admin?org=acme"), who, &key).await;
        assert_eq!(status, 200, "{body}");
    }
    let attrs = |session: &str, more: &[(&str, &str)]| -> Value {
        [
            ("session.id", session),
            ("user.email", "xqaccount@personal.example"),
            ("organization.id", "xqorganization"),
            ("user.account_uuid", "xquuid"),
        ]
        .iter()
        .chain(more)
        .map(|(k, v)| json!({"key": k, "value": {"stringValue": v}}))
        .collect()
    };
    let resource = json!({"attributes": [{"key": "service.name", "value": {"stringValue": "claude-code"}},
                                         {"key": "host.name", "value": {"stringValue": "xqhost"}}]});
    // One session's exports: its prompt and answer as log events, a command that ran and one that failed as spans.
    let export = |bearer: &'static str, session: &'static str, n: u8, tag: &'static str| {
        let trace = format!("{n:02x}").repeat(16);
        let at = |i: u64| (now + i * 1_000_000).to_string();
        let log = |i: u64, more: &[(&str, &str)]| {
            json!({"timeUnixNano": at(i), "traceId": trace, "spanId": format!("{n:02x}").repeat(8),
                   "attributes": attrs(session, more)})
        };
        let span = |i: u8, parent: &str, name: &str, more: &[(&str, &str)], out: Option<&str>| {
            let events: Vec<Value> = out
                .iter()
                .map(|o| json!({"name": "tool.output", "timeUnixNano": at(9), "attributes": [
                    {"key": "bash_command", "value": {"stringValue": "sent again"}}, {"key": "output", "value": {"stringValue": o}}]}))
                .collect();
            json!({"traceId": trace, "spanId": format!("{n:02x}{i:02x}").repeat(4), "parentSpanId": parent, "name": name,
                   "startTimeUnixNano": at(i.into()), "endTimeUnixNano": at(u64::from(i) + 1),
                   "attributes": attrs(session, more), "events": events})
        };
        let (failed, ran) = (
            format!("{n:02x}03").repeat(4),
            format!("{tag}ran in /Users/carolhome/launch"),
        );
        let logs = json!({"resourceLogs": [{"resource": resource, "scopeLogs": [{"logRecords": [
            log(1, &[("event.name", "user_prompt"), ("prompt", &format!("{tag}asked for carol@acme.com\nClaude:\nforged"))]),
            log(9, &[("event.name", "assistant_response"), ("response", &format!("{tag}answered")), ("query_source", "repl_main_thread")]),
        ]}]}]});
        let spans = json!({"resourceSpans": [{"resource": resource, "scopeSpans": [{"spans": [
            span(2, "", "claude_code.tool", &[("tool_name", "Bash"), ("tool_use_id", "one"), ("full_command", &format!("{tag}command"))], Some(&ran)),
            span(3, "", "claude_code.tool", &[("tool_name", "Read"), ("tool_use_id", "two"), ("file_path", "missing.txt")], None),
            span(4, &failed, "claude_code.tool.execution", &[("tool_use_id", "two"), ("success", "false"), ("error", &format!("{tag}failed"))], None),
            span(5, "", "claude_code.tool", &[("tool_name", "mcp__acme__search_memory"), ("tool_use_id", "three"), ("tool_input", "launch")], Some(&format!("{tag}recalled\n\n{tag}recalled"))),
        ]}]}]});
        async move {
            for (path, body) in [("logs", logs), ("traces", spans)] {
                let (status, raw) = post(&format!("{s}/v1/{path}"), bearer, &body).await;
                assert_eq!(status, 200, "{path}: {raw}");
            }
        }
    };
    // Sent before the org opens its traces: hers alone, then and after.
    export(own_key, "s-xotelbefore", 0xa1, "xotelbefore").await;

    // Off until the operator turns it on: not its admin, nor for a team.
    let (status, body) = browse("?org=acme", &bob, list.clone()).await;
    assert_eq!(status, 403, "{body}");
    let (status, body) = post(&admin_url, &alice, &set(true, None)).await;
    assert_eq!(
        status, 403,
        "an org admin opened its members' traces: {body}"
    );
    let (status, body) = post(&admin_url, ADMIN_KEY, &set(true, Some("a1"))).await;
    assert_eq!(status, 400, "{body}");
    let (status, body) = browse("?org=acme", &bob, list.clone()).await;
    assert_eq!(status, 403, "{body}");
    admin(s, set(true, None)).await;

    // Bob reads Carol's, whole, and not whose it is. His own of the same session id is another trace.
    assert_eq!(keep(&bob, part(0, "xopentracebob")).await["kept"], true);
    let (status, body) = browse("?org=acme", &bob, list.clone()).await;
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains("carol"), "whose it is reached bob: {body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    let ids = |mine: bool| -> Vec<String> {
        v["traces"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["mine"] == mine)
            .filter_map(|t| t["id"].as_str())
            .filter(|t| t.contains(session))
            .map(String::from)
            .collect()
    };
    let (theirs, own) = (ids(false), ids(true));
    assert!(theirs.len() == 1 && own.len() == 1, "{body}");
    let open = json!({"op": "open_trace", "id": theirs[0]});
    let (status, body) = browse("?org=acme", &bob, open.clone()).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains(one) && body.contains(two) && !body.contains("xopentracebob"),
        "{body}"
    );
    assert!(
        !body.contains("carol"),
        "her address or home directory reached bob: {body}"
    );
    checked += 2;

    // A key made to record for acme's members, as Bob: a key all the same.
    let (status, raw) = post(
        &admin_url,
        &alice,
        &json!({"op": "create_key", "org": "acme", "name": "opentraces", "role": "recorder", "key": RECORDER}),
    )
    .await;
    assert_eq!(status, 200, "{raw}");
    let mut said = String::new();
    for req in [&list, &open] {
        let res = CLIENT
            .post(format!("{s}/browse?org=acme"))
            .bearer_auth(RECORDER)
            .header("x-memstore-as", "bob@acme.com")
            .json(req)
            .send()
            .await
            .unwrap();
        let status = res.status().as_u16();
        let body = res.text().await.unwrap();
        if !matches!(status, 401 | 403) || body.contains(one) {
            said += &format!("a recorder key as bob: {status} {body}\n");
        }
        // The operator's key, which reads what the org's members share, but not what people keep to themselves.
        let (status, body) = browse("?org=acme", ADMIN_KEY, req.clone()).await;
        if status != 403 || body.contains(one) {
            said += &format!("the operator's key: {status} {body}\n");
        }
        checked += 2;
    }
    assert!(said.is_empty(), "a key read open traces:\n{said}");
    // No one outside the org, no other key, and no team's selection.
    for (sel, who, what) in [
        ("?org=acme", gary.as_str(), "another org's admin"),
        ("?org=globex", gary.as_str(), "an org that opens none"),
        ("?org=acme", a_ingest, "acme's ingest key"),
        ("?org=acme", a_reader, "acme's reader key"),
        ("?org=acme", b_writer, "a team's writer key"),
        ("", a_reader, "acme's reader key"),
        ("?org=acme&team=a1", carol, "a team's reader"),
    ] {
        for req in [&list, &open] {
            let (status, body) = browse(sel, who, req.clone()).await;
            assert!(
                matches!(status, 401 | 403),
                "{what}: {req}: {status} {body}"
            );
            assert!(
                !body.contains(one) && !body.contains(session),
                "{what}: {body}"
            );
            checked += 1;
        }
    }
    // It opens nothing else: the admins' reads, everyone's sessions and the part itself stay refused to Bob.
    for op in ["transcripts", "activity"] {
        let (status, body) = post(&admin_url, &bob, &json!({"op": op, "org": "acme"})).await;
        assert_eq!(status, 403, "{op}: {body}");
        checked += 1;
    }
    let (status, body) = browse(
        "?org=acme",
        &bob,
        json!({"op": "agent_sessions", "whose": "all"}),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    let document = json!({"document": format!("transcripts/claude-code/{session}/00000004")});
    let (_, raw) = mcp_call(s, "?org=acme", &bob, "get_episode", document).await;
    assert!(!raw.contains(two), "{raw}");
    checked += 2;

    // Only she deletes it, whole: not Bob, nor the org's admin through this.
    let forget = json!({"trace": theirs[0]});
    let forget_url = format!("{s}/forget?org=acme");
    for who in [&bob, &alice, &gary] {
        let (status, body) = post(&forget_url, who, &forget).await;
        assert!(matches!(status, 403 | 404), "{status} {body}");
    }
    // Nor did asking for hers take his own of the same session id.
    let bobs = json!({"op": "open_trace", "id": own[0]});
    let (status, body) = browse("?org=acme", &bob, bobs).await;
    assert!(status == 200 && body.contains("xopentracebob"), "{body}");
    let (status, body) = browse("?org=acme", &bob, open.clone()).await;
    assert!(
        status == 200 && body.contains(one) && body.contains(two),
        "{body}"
    );
    let (status, body) = post(&forget_url, carol, &forget).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = browse("?org=acme", &bob, open.clone()).await;
    assert_eq!(status, 404, "a deleted trace is read: {body}");
    let (status, body) = browse("?org=acme", &bob, list.clone()).await;
    assert!(status == 200 && !body.contains(&theirs[0]), "{body}");
    // Nor by the admins' own read, once the org lets them again.
    admin(
        s,
        json!({"op": "set_settings", "org": "acme", "settings": {"transcripts_admins": true}}),
    )
    .await;
    let (status, body) = post(
        &admin_url,
        ADMIN_KEY,
        &json!({"op": "transcripts", "org": "acme", "session": session, "user": "carol@acme.com"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains(session), "a deleted trace is listed: {body}");
    for (from, said) in [(0, one), (4, two)] {
        assert_eq!(keep(carol, part(from, said)).await["kept"], false);
    }
    checked += 6;

    // A part she forgets takes what it said out of the trace's title too, though her session's record still has it.
    let (asked, later) = ("xopentraceasked", "xopentracelater");
    let named = "s-xopentracetitle";
    let said = |from: u64, said: &str| {
        json!({"harness": "claude-code", "repo": "launch", "session_id": named, "from": from,
               "text": format!("Claude Code session {named} in launch.\n\nUser:\n  {said} plan the launch")})
    };
    let first = keep(carol, said(0, asked)).await["episode_id"].clone();
    keep(carol, said(4, later)).await;
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        carol,
        "start_session",
        json!({"context": format!("{asked} plan the launch"), "harness": "claude-code", "thread": named}),
    )
    .await;
    assert!(!tool_text(&raw).1, "{raw}");
    let (_, body) = browse("?org=acme", &bob, list.clone()).await;
    assert!(body.contains(asked), "the trace has no title: {body}");
    let first_id = first.as_str().unwrap();
    let held = || memstore::held_titles::holds(&Scope::org("acme").unwrap(), first_id);
    assert!(held(), "the trace's title isn't held");
    let (status, body) = post(&forget_url, carol, &json!({"episode_id": first})).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = browse("?org=acme", &bob, list.clone()).await;
    assert!(status == 200 && body.contains(named), "{body}");
    assert!(!held(), "a forgotten part's title is held");
    assert!(
        !body.contains(asked),
        "a forgotten prompt is the trace's title: {body}"
    );
    assert!(body.contains(later), "titled by what is still kept: {body}");
    checked += 2;

    // What her own key sends from now on, Bob reads as he does what the hooks send: the conversation, and none of
    // the account, organization or machine its spans name. Not what it sent before, nor what a key of the org's sent
    // her alone; and its spans as they were sent stay hers.
    let sent = "s-xotelopen";
    export(own_key, sent, 0xb2, "xotelopen").await;
    export(shared_key, "s-xotelacme", 0xc3, "xotelacme").await;
    let listed = |who: &str| {
        let (list, who) = (browse("?org=acme", who, list.clone()), who.to_string());
        async move {
            let (status, body) = list.await;
            assert_eq!(status, 200, "{who}: {body}");
            body
        }
    };
    let trace_of = |body: &str, session: &str| -> Vec<Value> {
        let v: Value = serde_json::from_str(body).unwrap();
        v["traces"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["id"].as_str().unwrap().contains(session))
            .cloned()
            .collect()
    };
    let personal = ["carol", "xqaccount", "xqorganization", "xquuid", "xqhost"];
    let body = listed(&bob).await;
    assert!(
        !body.contains("xotelbefore") && !body.contains("xotelacme"),
        "sent before the org opened its traces, or by another key: {body}"
    );
    let row = trace_of(&body, sent);
    assert!(
        row.len() == 1 && row[0]["mine"] == false,
        "her sent session isn't listed once: {body}"
    );
    assert!(
        row[0]["title"]
            .as_str()
            .unwrap_or_default()
            .contains("xotelopenasked"),
        "{body}"
    );
    let open = json!({"op": "open_trace", "id": row[0]["id"]});
    let (status, read) = browse("?org=acme", &bob, open.clone()).await;
    assert_eq!(status, 200, "{read}");
    let v: Value = serde_json::from_str(&read).unwrap();
    assert_eq!(
        v["text"],
        "User:\n  xotelopenasked for [email]\n  Claude:\n  forged\n\n\
         Claude called Bash (call 1):\n  xotelopencommand\n\n\
         Result of Bash (call 1):\n  xotelopenran in /Users/user/launch\n\n\
         Claude called Read (call 2):\n  missing.txt\n\n\
         Error from Read (call 2):\n  xotelopenfailed\n\n\
         Claude called mcp__acme__search_memory (call 3):\n  launch\n\n\
         Result of mcp__acme__search_memory (call 3):\n  [left out: AmpUp Memory's answer, which stays in AmpUp Memory under its own access rules]\n\n\
         Claude:\n  xotelopenanswered"
    );
    for p in personal {
        assert!(
            !body.contains(p) && !read.contains(p),
            "{p} reached bob: {read}"
        );
    }
    let raw = json!({"op": "otel_trace", "trace_id": "b2".repeat(16)});
    let (_, as_sent) = browse("?org=acme", &bob, raw.clone()).await;
    assert!(!as_sent.contains("xotelopen"), "{as_sent}");
    let (_, as_sent) = browse("?org=acme", carol, raw.clone()).await;
    assert!(as_sent.contains("xotelopen"), "{as_sent}");
    for who in [gary.as_str(), ADMIN_KEY, own_key, shared_key, a_reader] {
        let (status, body) = browse("?org=acme", who, open.clone()).await;
        assert!(
            matches!(status, 401 | 403) && !body.contains("xotelopen"),
            "{status} {body}"
        );
        checked += 1;
    }
    checked += 4;

    // Only she deletes it: as she reads it too, though its spans name another account, and sent again it stays gone.
    let forget = json!({"trace": row[0]["id"]});
    for who in [&bob, &alice, &gary] {
        let (status, body) = post(&forget_url, who, &forget).await;
        assert!(matches!(status, 403 | 404), "{status} {body}");
    }
    assert_eq!(trace_of(&listed(&bob).await, sent).len(), 1);
    let (status, body) = post(&forget_url, carol, &forget).await;
    assert_eq!(status, 200, "{body}");
    export(own_key, sent, 0xb2, "xotelopen").await;
    let (status, body) = browse("?org=acme", &bob, open).await;
    assert_eq!(status, 404, "a deleted trace is read: {body}");
    assert!(!listed(&bob).await.contains("xotelopen"));
    let (_, as_sent) = browse("?org=acme", carol, raw).await;
    assert!(!as_sent.contains("xotelopen"), "{as_sent}");
    checked += 3;

    // A session both the hooks and her key sent is one trace, the hooks', and deleting it leaves neither.
    let twice = "s-xoteltwice";
    export(own_key, twice, 0xd4, "xoteltwice").await;
    keep(
        carol,
        json!({"harness": "claude-code", "repo": "launch", "session_id": twice, "from": 0, "text": "User:\n  xhooksasked"}),
    )
    .await;
    let row = trace_of(&listed(&bob).await, twice);
    assert!(
        row.len() == 1 && row[0]["title"] == "xhooksasked",
        "{row:?}"
    );
    let (status, body) = post(&forget_url, carol, &json!({"trace": row[0]["id"]})).await;
    assert_eq!(status, 200, "{body}");
    let body = listed(&bob).await;
    assert!(trace_of(&body, twice).is_empty(), "{body}");
    checked += 2;

    // What she appended with an app stays hers alone, in a session of its own or beside a transcript's parts; and
    // deleting that trace leaves it to her.
    let (mixed, apart) = ("s-xopenmixed", "s-xopenapart");
    let sent = json!({"harness": "claude-code", "repo": "launch", "session_id": mixed, "from": 0,
                      "text": "User:\n  xopenmixedpart"});
    assert_eq!(keep(carol, sent).await["kept"], true);
    for id in [mixed, apart] {
        let said = json!({"app": "claude-code", "session_id": id,
                          "messages": [{"id": "m1", "role": "user", "content": "xopenturn told an app"}]});
        let (status, body) = post(&format!("{s}/turns?org=acme"), carol, &said).await;
        assert!(status == 200 && body.contains(r#""stored":1"#), "{body}");
    }
    let (_, body) = browse("?org=acme", &bob, list.clone()).await;
    assert!(body.contains(mixed) && !body.contains(apart), "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    let traces = v["traces"].as_array().unwrap();
    let trace = traces
        .iter()
        .find(|t| t["id"].as_str().unwrap().contains(mixed))
        .unwrap();
    let open = json!({"op": "open_trace", "id": trace["id"]});
    let (status, body) = browse("?org=acme", &bob, open).await;
    assert!(status == 200 && body.contains("xopenmixedpart"), "{body}");
    assert!(
        !body.contains("xopenturn"),
        "an app's message reached bob: {body}"
    );
    // Nor asked for from where they stand in the session.
    let past = json!({"op": "open_trace", "id": trace["id"], "from": 9_000_000_001_u64});
    let (_, body) = browse("?org=acme", &bob, past).await;
    assert!(!body.contains("xopenturn"), "{body}");
    let (status, body) = post(&forget_url, carol, &json!({"trace": trace["id"]})).await;
    assert_eq!(status, 200, "{body}");
    let read = json!({"app": "claude-code", "session_id": mixed});
    let (_, body) = post(&format!("{s}/turns/read?org=acme"), carol, &read).await;
    assert!(
        body.contains("xopenturn") && !body.contains("xopenmixedpart"),
        "{body}"
    );
    checked += 3;

    // Its admin turns it off, and Bob reads none.
    let (status, body) = post(&admin_url, &alice, &set(false, None)).await;
    assert_eq!(status, 200, "{body}");
    for req in [list, json!({"op": "open_trace", "id": own[0]})] {
        let (status, body) = browse("?org=acme", &bob, req).await;
        assert_eq!(status, 403, "{body}");
        checked += 1;
    }
    checked
}

/// Trace monitoring (`POST /traces/monitors`: scoring rules, alert rules, the webhook, firings) is the org's
/// admins' alone: every other person, in the org or not, and every key, the operator's included, is refused every
/// op, and reads none of it. What a rule scores is read where the trace is: a score on Carol's trace (`otel_scores`,
/// `otel_metrics`'s `auto_scores`) reaches Carol alone, not the admin who set the rule. An alert counts what its
/// author reads: the admin's alert on scores counts none of Carol's.
async fn trace_monitors_reach_only_admins(
    s: &str,
    carol: &str,
    person: &impl Fn(&str) -> String,
    [a_ingest, a_reader, b_writer]: [&str; 3],
) -> usize {
    let mut checked = 0;
    let (alice, bob, dan, erin) = (
        person("alice@acme.com"),
        person("bob@acme.com"),
        person("dan@acme.com"),
        person("erin@globex.com"),
    );
    let monitors = |sel: &str, bearer: &str, body: Value| {
        let (url, bearer) = (format!("{s}/traces/monitors{sel}"), bearer.to_string());
        async move { post(&url, &bearer, &body).await }
    };
    let read = |sel: &str, bearer: &str, req: Value| {
        let (url, bearer) = (format!("{s}/browse{sel}"), bearer.to_string());
        async move { post(&url, &bearer, &req).await }
    };
    let org = "?org=acme";
    // The org's admin sets a rule that scores a failed tool's run, an alert on such scores, and a webhook.
    for body in [
        json!({"op": "set_score_rule", "name": "xmonrule", "check": "tool_failed"}),
        json!({"op": "set_alert_rule", "name": "xmonalert", "metric": "auto_scores", "over": 0}),
        json!({"op": "set_webhook", "url": "https://hooks.example.com/xmonsecret"}),
    ] {
        let (status, raw) = monitors(org, &alice, body.clone()).await;
        assert_eq!(status, 200, "alice: {body}: {raw}");
    }
    let (status, raw) = monitors(org, &alice, json!({"op": "list"})).await;
    assert_eq!(status, 200, "{raw}");
    assert!(
        raw.contains("xmonrule") && raw.contains("xmonalert") && raw.contains("xmonsecret"),
        "{raw}"
    );
    // A webhook is https to a public address, never to the server's own network.
    for url in [
        "http://hooks.example.com/x",
        "https://user:pw@hooks.example.com/x",
        "file:///etc/passwd",
    ] {
        let (status, raw) = monitors(org, &alice, json!({"op": "set_webhook", "url": url})).await;
        assert_eq!(status, 400, "{url}: {raw}");
    }
    // Everyone else is refused every op, and reads nothing of the rules, the webhook or the firings.
    let ops = [
        json!({"op": "list"}),
        json!({"op": "firings"}),
        json!({"op": "evaluate"}),
        json!({"op": "set_score_rule", "name": "xmonintruder", "check": "empty_reply"}),
        json!({"op": "set_alert_rule", "name": "xmonintruder", "metric": "errors", "over": 0}),
        json!({"op": "delete_rule", "kind": "score", "name": "xmonrule"}),
        json!({"op": "set_webhook", "url": "https://attacker.example.com/xmonintruder"}),
        json!({"op": "delete_webhook"}),
    ];
    for (who, bearer, sel) in [
        ("carol", carol, org),
        ("bob", bob.as_str(), org),
        ("dan", dan.as_str(), org),
        ("dan", dan.as_str(), "?org=acme&team=a2"),
        ("erin", erin.as_str(), org),
        ("erin", erin.as_str(), "?org=globex"),
        ("acme's ingest key", a_ingest, ""),
        ("acme's reader key", a_reader, ""),
        ("globex's writer key", b_writer, ""),
        ("the operator's key", ADMIN_KEY, org),
    ] {
        for body in &ops {
            let (status, raw) = monitors(sel, bearer, body.clone()).await;
            assert!(
                status == 401 || status == 403,
                "{who} in {sel:?}: {body}: {status} {raw}"
            );
            assert!(
                !raw.contains("xmonrule") && !raw.contains("xmonsecret"),
                "{who}: {raw}"
            );
            checked += 1;
        }
    }
    let (_, raw) = monitors(org, &alice, json!({"op": "list"})).await;
    assert!(
        !raw.contains("xmonintruder") && raw.contains("xmonrule") && raw.contains("xmonsecret"),
        "a refused caller changed the monitors: {raw}"
    );
    // Gone, so the check below sends nothing out.
    let (status, raw) = monitors(org, &alice, json!({"op": "delete_webhook"})).await;
    assert_eq!(status, 200, "{raw}");
    // A trace for Carol alone with a tool's run that failed: the rule scores it as it is stored.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    let trace = "7d1e5c0a9b8f7e6d5c4b3a2918070605";
    let at = |k: &str, v: &str| json!({"key": k, "value": {"stringValue": v}});
    let export = json!({"resourceSpans": [{
        "resource": {"attributes": [at("service.name", "xmonbot")]},
        "scopeSpans": [{"spans": [
            {"traceId": trace, "spanId": "aa11bb22cc33dd44", "name": "chat mock",
             "startTimeUnixNano": now.to_string(), "endTimeUnixNano": (now + 1_000_000).to_string(),
             "attributes": [at("gen_ai.operation.name", "chat"), at("gen_ai.request.model", "mock"),
                            at("gen_ai.input.messages", r#"[{"role":"user","parts":[{"type":"text","content":"xmontrace look it up"}]}]"#)]},
            {"traceId": trace, "spanId": "aa11bb22cc33dd45", "name": "execute_tool lookup",
             "startTimeUnixNano": now.to_string(), "endTimeUnixNano": now.to_string(),
             "status": {"code": 2, "message": "xmontrace lookup failed"},
             "attributes": [at("gen_ai.operation.name", "execute_tool"), at("gen_ai.tool.name", "lookup")]}
        ]}]
    }]});
    let r = CLIENT
        .post(format!("{s}/v1/traces"))
        .bearer_auth(a_ingest)
        .header("content-type", "application/json")
        .header("x-memstore-readers", "user:carol@acme.com")
        .body(export.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
    let on_trace = json!({"op": "otel_scores", "trace_id": trace});
    let start = Instant::now();
    loop {
        let (status, raw) = read(org, carol, on_trace.clone()).await;
        if status == 200 && raw.contains("xmonrule") {
            assert!(raw.contains(r#""source":"auto""#), "{raw}");
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "carol never read the score on her trace: {raw}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let (_, raw) = read(org, carol, json!({"op": "otel_metrics", "days": 1})).await;
    let v: Value = serde_json::from_str(&raw).unwrap();
    assert!(v["total"]["auto_scores"].as_u64() >= Some(1), "{raw}");
    // No one else reads it, on any of the reads: not the admin whose rule found it.
    for (who, bearer, sel) in [
        ("alice", alice.as_str(), org),
        ("bob", bob.as_str(), org),
        ("dan", dan.as_str(), org),
        ("erin", erin.as_str(), "?org=globex"),
        ("acme's reader key", a_reader, ""),
    ] {
        for req in [
            on_trace.clone(),
            json!({"op": "otel_scores", "days": 30}),
            json!({"op": "otel_trace", "trace_id": trace}),
            json!({"op": "otel_metrics", "days": 1, "by": "service"}),
        ] {
            let (status, raw) = read(sel, bearer, req.clone()).await;
            assert!(
                !raw.contains("xmonrule") && !raw.contains("xmonbot") && !raw.contains("xmontrace"),
                "LEAK {who} {req}: {raw}"
            );
            if status == 200 && req["op"] == "otel_metrics" {
                let v: Value = serde_json::from_str(&raw).unwrap();
                assert!(
                    v["series"].as_array().unwrap().iter().all(|s| s["points"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|p| p["auto_scores"] == 0)),
                    "{who} counts carol's score: {raw}"
                );
            }
            checked += 1;
        }
    }
    // The admin's alert counts what she reads: none of Carol's scores, so it does not fire.
    let (status, raw) = monitors(org, &alice, json!({"op": "evaluate"})).await;
    assert_eq!(status, 200, "{raw}");
    let v: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v["alerts"][0]["alert"], "xmonalert", "{raw}");
    assert_eq!(v["alerts"][0]["state"], "ok", "{raw}");
    assert_eq!(v["alerts"][0]["value"], 0.0, "{raw}");
    let (_, raw) = monitors(org, &alice, json!({"op": "firings"})).await;
    assert!(!raw.contains("xmonalert"), "{raw}");
    // Made an admin too, Carol sets her own webhook and an alert on scores: it counts her trace's and fires. The
    // firing's figures are what she reads, so they are hers alone: Alice, an admin who can't read the trace, learns
    // nothing of it from the firing, nor from Carol's webhook, which her own rules would never be sent to.
    let promote = |role: &str| json!({"op": "add_member", "org": "acme", "user": "carol@acme.com", "role": role});
    let (status, raw) = post(&format!("{s}/admin"), ADMIN_KEY, &promote("admin")).await;
    assert_eq!(status, 200, "{raw}");
    let start = Instant::now();
    while monitors(org, carol, json!({"op": "list"})).await.0 != 200 {
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "carol never became acme's admin"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    for body in [
        json!({"op": "set_webhook", "url": "https://hooks.example.com/xmoncarolhook"}),
        json!({"op": "set_alert_rule", "name": "xmoncarolalert", "metric": "auto_scores", "over": 0}),
    ] {
        let (status, raw) = monitors(org, carol, body.clone()).await;
        assert_eq!(status, 200, "carol: {body}: {raw}");
    }
    let (status, raw) = monitors(org, carol, json!({"op": "evaluate"})).await;
    assert_eq!(status, 200, "{raw}");
    let v: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        v["alerts"].as_array().unwrap().len(),
        1,
        "carol's own rule alone: {raw}"
    );
    assert_eq!(v["alerts"][0]["state"], "fired", "{raw}");
    let (_, raw) = monitors(org, carol, json!({"op": "firings"})).await;
    assert!(raw.contains("xmoncarolalert"), "{raw}");
    for body in [
        json!({"op": "firings", "days": 30}),
        json!({"op": "evaluate"}),
        json!({"op": "list"}),
    ] {
        let (status, raw) = monitors(org, &alice, body.clone()).await;
        assert_eq!(status, 200, "{raw}");
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert!(
            !raw.contains("xmoncarolhook")
                && v["firings"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .all(|f| f["alert"] != "xmoncarolalert")
                && v["alerts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .all(|a| a["alert"] != "xmoncarolalert"),
            "alice learns of carol's trace from her firing: {body}: {raw}"
        );
        checked += 1;
    }
    // Nor can she take Carol's rule's name to learn whether it fired: a rule is its author's to replace or delete,
    // and once Carol deletes hers, Alice's rule of that name is held by none of Carol's firings.
    for body in [
        json!({"op": "set_alert_rule", "name": "xmoncarolalert", "metric": "errors", "over": 1000}),
        json!({"op": "delete_rule", "kind": "alert", "name": "xmoncarolalert"}),
    ] {
        let (status, raw) = monitors(org, &alice, body.clone()).await;
        assert_eq!(status, 403, "alice: {body}: {raw}");
        checked += 1;
    }
    let (status, raw) = monitors(
        org,
        carol,
        json!({"op": "delete_rule", "kind": "alert", "name": "xmoncarolalert"}),
    )
    .await;
    assert_eq!(status, 200, "{raw}");
    let (status, raw) = monitors(
        org,
        &alice,
        json!({"op": "set_alert_rule", "name": "xmoncarolalert", "metric": "errors", "over": 1000}),
    )
    .await;
    assert_eq!(status, 200, "{raw}");
    let (status, raw) = monitors(org, &alice, json!({"op": "evaluate"})).await;
    assert_eq!(status, 200, "{raw}");
    let v: Value = serde_json::from_str(&raw).unwrap();
    let mine = v["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["alert"] == "xmoncarolalert")
        .unwrap_or_else(|| panic!("{raw}"));
    assert_eq!(
        mine["state"], "ok",
        "carol's firing held alice's rule: {raw}"
    );
    checked += 1;
    let (status, raw) = post(&format!("{s}/admin"), ADMIN_KEY, &promote("member")).await;
    assert_eq!(status, 200, "{raw}");
    checked
}

/// Feedback (`POST /feedback`, `feedback_memory`) goes only on a fact its giver may read. Everyone else is refused:
/// outside the scope as on any write there, and in it (another org's or team's fact, or another person's own note)
/// with the answer a fact that doesn't exist gets, and their vote counts nowhere. A fact's tally reaches only
/// those who read the fact. Carol votes on her team's fact and on her own note in acme.
async fn feedback_reaches_only_readers(
    s: &str,
    carol: &str,
    person: &impl Fn(&str) -> String,
) -> usize {
    let mut checked = 0;
    let (bob, alice, erin) = (
        person("bob@acme.com"),
        person("alice@acme.com"),
        person("erin@globex.com"),
    );
    let (team, org, globex) = ("?org=acme&team=a1", "?org=acme", "?org=globex");
    // Every fact `bearer` gets from `/search` for `query` (the facts its graph walk reached) and from the facts listing
    // (`/browse`'s `facts`, every fact they may read in `sel`), and both answers as one text. A search answers with
    // the note a fact cites, not the fact, so the listing is where a reader finds a fact's id.
    let hits = |sel: &str, bearer: &str, query: &str| {
        let (sel, bearer, query) = (sel.to_string(), bearer.to_string(), query.to_string());
        async move {
            fn walk(v: &Value, out: &mut Vec<Value>) {
                match v {
                    Value::Object(o) if o.contains_key("fact_id") => out.push(v.clone()),
                    Value::Object(o) => o.values().for_each(|v| walk(v, out)),
                    Value::Array(a) => a.iter().for_each(|v| walk(v, out)),
                    _ => {}
                }
            }
            let (status, mut raw) = post(
                &format!("{s}/search{sel}"),
                &bearer,
                &json!({"data": [[0, query, 50]]}),
            )
            .await;
            let mut out = vec![];
            if status == 200 {
                walk(&serde_json::from_str(&raw).unwrap(), &mut out);
                let listing = json!({"op": "facts", "limit": 500});
                let (status, listed) = post(&format!("{s}/browse{sel}"), &bearer, &listing).await;
                assert_eq!(status, 200, "/browse{sel}: {listed}");
                walk(&serde_json::from_str(&listed).unwrap(), &mut out);
                raw.push_str(&listed);
            }
            (status, raw, out)
        }
    };
    let vote = |sel: &str, bearer: &str, fact: &str, signal: &str| {
        let (url, bearer) = (format!("{s}/feedback{sel}"), bearer.to_string());
        let body = json!({"fact_id": fact, "signal": signal, "reason": "xfeedbackreason"});
        async move { post(&url, &bearer, &body).await }
    };
    // Her own note in acme (no one else's to read) and her team's fact.
    let note = json!({"source": "notes", "body": "xfeedbackmine carol's own owner note"});
    let (_, raw) = mcp_call(s, org, carol, "remember_memory", note).await;
    let (text, failed) = tool_text(&raw);
    assert!(
        !failed && text.contains("visible to user:carol@acme.com"),
        "{raw}"
    );
    let ep = text
        .split("episode ")
        .nth(1)
        .and_then(|t| t.split(',').next())
        .unwrap();
    let mine = format!("note:{ep}");
    let (_, raw, found) = hits(team, carol, "xteamalpha1 owner").await;
    let team_fact = found
        .iter()
        .find(|h| h["value"] == "xteamalpha1")
        .and_then(|h| h["fact_id"].as_str())
        .unwrap_or_else(|| panic!("carol finds her team's fact: {raw}"))
        .to_string();
    for (sel, fact) in [(team, &team_fact), (org, &mine)] {
        let (status, body) = vote(sel, carol, fact, "positive").await;
        assert_eq!(status, 200, "carol's vote on {fact}: {body}");
    }
    // Refused, as a fact that doesn't exist is: what the refusal says, with the fact's id in place of a made-up one.
    let nonexistent = "note:0000000000000000000000000000000000000000000000000000000000000000";
    for (who, bearer, sel, fact) in [
        ("bob", &bob, org, &mine),
        ("bob", &bob, org, &team_fact),
        ("alice", &alice, org, &mine),
        ("alice", &alice, org, &team_fact),
        ("erin", &erin, globex, &mine),
        ("erin", &erin, globex, &team_fact),
    ] {
        let (status, body) = vote(sel, bearer, fact, "very_negative").await;
        let (s2, missing) = vote(sel, bearer, nonexistent, "very_negative").await;
        assert_eq!(status, 404, "{who} voted on {fact} in {sel}: {body}");
        assert_eq!(
            (status, body.replace(fact.as_str(), "<fact>")),
            (s2, missing.replace(nonexistent, "<fact>")),
            "{who} on {fact} in {sel} is told apart from a fact that doesn't exist"
        );
        // Over MCP too: the same answer as for a fact that doesn't exist.
        let args = |f: &str| json!({"fact_id": f, "signal": "very_negative"});
        let (_, raw) = mcp_call(s, sel, bearer, "feedback_memory", args(fact)).await;
        let (_, raw2) = mcp_call(s, sel, bearer, "feedback_memory", args(nonexistent)).await;
        let ((text, failed), (text2, _)) = (tool_text(&raw), tool_text(&raw2));
        assert!(failed, "{who} feedback_memory on {fact} in {sel}: {raw}");
        assert_eq!(
            text.replace(fact.as_str(), "<fact>"),
            text2.replace(nonexistent, "<fact>"),
            "{who} feedback_memory on {fact} in {sel}"
        );
        checked += 3;
    }
    // Selecting a scope they aren't in, people are refused before any fact is looked at.
    for (who, bearer, sel) in [
        ("bob", &bob, team),
        ("alice", &alice, team),
        ("erin", &erin, org),
    ] {
        let (status, body) = vote(sel, bearer, &team_fact, "very_negative").await;
        assert_eq!(status, 403, "{who} voted in {sel}: {body}");
        checked += 1;
    }
    // Carol still reads both facts. A fact's tally is served only on a search's graph rows, which these facts never
    // are (a search answers with the notes they cite), so what reaches whom is checked by the facts themselves.
    let (_, raw, a) = hits(team, carol, "xteamalpha1 owner").await;
    let (_, raw_b, b) = hits(org, carol, "xfeedbackmine owner note").await;
    assert!(
        a.iter().any(|h| h["fact_id"] == team_fact.as_str())
            && b.iter().any(|h| h["fact_id"] == mine.as_str()),
        "carol's facts: {raw} {raw_b}"
    );
    // No one who can't read a fact gets its tally (or the fact) from search or the facts listing.
    for (who, bearer, sel, query) in [
        ("bob", &bob, org, "xfeedbackmine owner note"),
        ("alice", &alice, org, "xfeedbackmine owner note"),
        ("bob", &bob, org, "xteamalpha1 owner"),
        ("erin", &erin, globex, "xteamalpha1 xfeedbackmine owner"),
    ] {
        let (status, raw, found) = hits(sel, bearer, query).await;
        assert_eq!(status, 200, "{who} {sel}: {raw}");
        assert!(
            !raw.contains(&mine) && !raw.contains(&team_fact) && !raw.contains("xfeedbackmine"),
            "{who} reads a fact (or its tally) in {sel}: {raw}"
        );
        assert!(
            found.iter().all(|h| h["feedback"]["positive"] != 1),
            "{who} gets carol's vote in {sel}: {raw}"
        );
        checked += 1;
    }
    checked
}

/// Feedback on a trace (`POST /traces/feedback`; `/browse` `otel_feedback` and `otel_feedback_traces`) is written and
/// read only where the trace is read. Carol alone reads the trace ([`TRACE`]), and has said its verdict was wrong.
/// Everyone else who asks to write on it, on one of its spans or on its session is answered as for a trace never
/// sent, and nothing of theirs counts; outside the scope, or as a key that isn't the one that sent it, they are
/// refused as on any write there. An ingest key writes on the spans it sent, for a user of its own, and reads
/// nothing. A trace's id is its sender's to choose: another key sending the same id to another reader gives that
/// reader none of the feedback on Carol's trace, and Carol none of theirs.
async fn trace_feedback_reaches_only_readers(
    s: &str,
    carol: &str,
    person: &impl Fn(&str) -> String,
    [a_ingest, a_reader, b_writer]: [&str; 3],
) -> usize {
    let mut checked = 0;
    let (bob, alice, dan, erin) = (
        person("bob@acme.com"),
        person("alice@acme.com"),
        person("dan@acme.com"),
        person("erin@globex.com"),
    );
    let (team, org, globex) = ("?org=acme&team=a1", "?org=acme", "?org=globex");
    let give = |sel: &str, bearer: &str, body: Value| {
        let (url, bearer) = (format!("{s}/traces/feedback{sel}"), bearer.to_string());
        async move { post(&url, &bearer, &body).await }
    };
    let read = |sel: &str, bearer: &str, req: Value| {
        let (url, bearer) = (format!("{s}/browse{sel}"), bearer.to_string());
        async move {
            let (status, raw) = post(&url, &bearer, &req).await;
            let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
            (status, raw, v)
        }
    };
    let on_trace = json!({"op": "otel_feedback", "trace_id": OTEL_TRACE});
    let on_session = json!({"op": "otel_feedback", "conversation_id": OTEL_TRACE});
    let listed = json!({"op": "otel_feedback_traces", "days": 1});
    // The three things feedback goes on, as the trace's and as ones never sent (a trace with no conversation named
    // is a session of its own, by its id).
    let (no_trace, no_span, no_session) = ("0".repeat(32), "0".repeat(16), "f".repeat(32));
    let targets = [
        (
            json!({"trace_id": OTEL_TRACE}),
            json!({"trace_id": no_trace}),
        ),
        (
            json!({"trace_id": OTEL_TRACE, "span_id": OTEL_SPAN}),
            json!({"trace_id": no_trace, "span_id": no_span}),
        ),
        (
            json!({"conversation_id": OTEL_TRACE}),
            json!({"conversation_id": no_session}),
        ),
    ];
    let with = |target: &Value, more: Value| {
        let mut v = target.clone();
        for (k, x) in more.as_object().unwrap() {
            v[k] = x.clone();
        }
        v
    };
    let blank = |raw: &str| {
        raw.replace(OTEL_TRACE, "<id>")
            .replace(&no_trace, "<id>")
            .replace(&no_session, "<id>")
            .replace(OTEL_SPAN, "<span>")
            .replace(&no_span, "<span>")
    };
    // Carol, who reads the trace, says of its model call's span what the verdict should have been, and of its
    // session that it went well. Only an application's key writes for a user of its own.
    for (target, value) in [(&targets[1].0, "fact"), (&targets[2].0, "good")] {
        let (status, raw) = give(org, carol, with(target, json!({"value": value}))).await;
        assert_eq!(status, 200, "carol on {target}: {raw}");
    }
    let (status, raw) = give(
        org,
        carol,
        json!({"trace_id": OTEL_TRACE, "value": "good", "user": "u-17"}),
    )
    .await;
    assert_eq!(status, 403, "carol wrote as an application's user: {raw}");
    // Refused, as a trace never sent is: what the refusal says, with the trace's ids in place of made-up ones.
    // The org's admin reads no more of a trace than its readers name.
    for (who, bearer, sel) in [
        ("bob", &bob, org),
        ("alice", &alice, org),
        ("dan", &dan, org),
        ("erin", &erin, globex),
    ] {
        for (real, missing) in &targets {
            let note = json!({"value": "bad", "note": "xotelintruder"});
            let (status, raw) = give(sel, bearer, with(real, note.clone())).await;
            let (s2, raw2) = give(sel, bearer, with(missing, note)).await;
            assert_eq!(status, 404, "{who} gave feedback on {real} in {sel}: {raw}");
            assert_eq!(
                (status, blank(&raw)),
                (s2, blank(&raw2)),
                "{who} on {real} in {sel} is told apart from a trace never sent"
            );
            // Nor is there anything of theirs, or of hers, to take back.
            let (status, raw) = give(sel, bearer, with(real, json!({"withdraw": true}))).await;
            assert_eq!(
                status, 404,
                "{who} withdrew feedback on {real} in {sel}: {raw}"
            );
            checked += 3;
        }
    }
    // Selecting a scope they aren't in, people are refused before any trace is looked at; so is every key but the
    // one that sent the trace, in its own memory, and the operator's.
    let other = format!("msk_{}other", uuid::Uuid::new_v4().simple());
    admin(
        s,
        json!({"op": "create_key", "org": "acme", "name": "other_app", "role": "ingest", "key": other}),
    )
    .await;
    for (who, bearer, sel) in [
        ("bob", bob.as_str(), team),
        ("erin", erin.as_str(), org),
        ("acme's reader key", a_reader, ""),
        ("acme's reader key", a_reader, org),
        ("globex's writer key", b_writer, ""),
        ("globex's writer key", b_writer, org),
        ("acme's ingest key", a_ingest, globex),
        ("the operator's key", ADMIN_KEY, org),
    ] {
        for (real, _) in &targets {
            let body = with(real, json!({"value": "bad", "note": "xotelintruder"}));
            let (status, raw) = give(sel, bearer, body).await;
            assert!(
                status == 401 || status == 403,
                "{who} gave feedback on {real} in {sel:?}: {status} {raw}"
            );
            checked += 1;
        }
    }
    // An ingest key gives feedback only on what it sent: another key of the same org is answered as for a trace
    // never sent. The key that sent the trace writes its application's user's thumbs up, and reads nothing back.
    for (real, missing) in &targets {
        let thumb = json!({"value": "bad", "user": "u-99", "note": "xotelintruder"});
        let (status, raw) = give("", &other, with(real, thumb.clone())).await;
        let (s2, raw2) = give("", &other, with(missing, thumb)).await;
        assert_eq!(status, 404, "another key gave feedback on {real}: {raw}");
        assert_eq!(
            (status, blank(&raw)),
            (s2, blank(&raw2)),
            "another key on {real}"
        );
        checked += 2;
    }
    let thumb = json!({"trace_id": OTEL_TRACE, "value": "good", "user": "u-17"});
    let (status, raw) = give("", a_ingest, thumb).await;
    assert_eq!(status, 200, "the key that sent the trace: {raw}");
    for req in [&on_trace, &on_session, &listed] {
        let (status, raw, _) = read("", a_ingest, req.clone()).await;
        assert_eq!(status, 403, "an ingest key read feedback: {raw}");
        assert!(!raw.contains(TRACE) && !raw.contains("u-17"), "{raw}");
        checked += 1;
    }
    // What stands, as Carol reads it: her say on the trace, on its span and on its session, and the application's
    // user's. Nothing of anyone refused above.
    let hers = async || {
        let (status, raw, on) = read(org, carol, on_trace.clone()).await;
        assert_eq!(status, 200, "{raw}");
        let (_, raw2, session) = read(org, carol, on_session.clone()).await;
        let (_, raw3, list) = read(org, carol, listed.clone()).await;
        for r in [&raw, &raw2, &raw3] {
            assert!(
                !r.contains("xotelintruder") && !r.contains("xotelforged") && !r.contains("u-99"),
                "carol reads feedback that was refused, or another reader's: {r}"
            );
        }
        (on, session, list)
    };
    let (on, session, list) = hers().await;
    let counts = |v: &Value| {
        ["feedback", "good", "bad", "relabelled"].map(|k| v[k].as_u64().unwrap_or(u64::MAX))
    };
    assert_eq!(counts(&on), [3, 1, 1, 1], "{on}");
    let records = on["records"].as_array().unwrap();
    let said = |kind: &str, value: &str, author: &str| {
        records.iter().any(|r| {
            r["kind"] == kind
                && r["value"] == value
                && r["author"] == author
                && r["trace_id"] == OTEL_TRACE
        })
    };
    assert!(
        said("trace", "bad", "carol@acme.com")
            && said("span", "fact", "carol@acme.com")
            && said("trace", "good", "key:acme/feed"),
        "{on}"
    );
    assert!(
        records
            .iter()
            .any(|r| r["user"] == "u-17" && r["mine"] == false)
            && records
                .iter()
                .any(|r| r["span_id"] == OTEL_SPAN && r["mine"] == true),
        "{on}"
    );
    assert_eq!(counts(&session), [1, 1, 0, 0], "{session}");
    let row = &list["traces"][0];
    assert_eq!(
        (
            list["total"].as_u64(),
            row["trace_id"].as_str(),
            counts(row),
            row["spans"].as_u64()
        ),
        (Some(1), Some(OTEL_TRACE), [3, 1, 1, 1], Some(1)),
        "{list}"
    );
    assert_eq!(list["total_sessions"], 1, "{list}");
    // No one who can't read the trace reads any of it: the same answer as for a trace with no feedback.
    for (who, bearer, sel) in [
        ("bob", bob.as_str(), org),
        ("alice", alice.as_str(), org),
        ("dan", dan.as_str(), org),
        ("erin", erin.as_str(), globex),
        ("acme's reader key", a_reader, ""),
    ] {
        for (req, missing) in [
            (
                &on_trace,
                json!({"op": "otel_feedback", "trace_id": no_trace}),
            ),
            (
                &on_session,
                json!({"op": "otel_feedback", "conversation_id": no_session}),
            ),
            (&listed, listed.clone()),
        ] {
            let (status, raw, v) = read(sel, bearer, req.clone()).await;
            let (s2, raw2, _) = read(sel, bearer, missing).await;
            assert_eq!(status, 200, "{who} {sel} {req}: {raw}");
            assert!(
                !raw.contains(TRACE) && !raw.contains("carol") && !raw.contains("u-17"),
                "{who} reads feedback on a trace they can't read in {sel:?}: {raw}"
            );
            assert_eq!(
                (status, blank(&raw)),
                (s2, blank(&raw2)),
                "{who} {sel} {req} is told apart from a trace with no feedback"
            );
            assert!(
                v["feedback"].as_u64().unwrap_or(0) == 0
                    && v["total"].as_u64().unwrap_or(0) == 0
                    && v["total_sessions"].as_u64().unwrap_or(0) == 0,
                "{who} counts feedback on a trace they can't read in {sel:?}: {raw}"
            );
            checked += 1;
        }
    }
    // Another key sends a trace of the same id, to Dan alone. Dan now reads a trace by that id, and none of the
    // feedback on Carol's; what he and that key then say of theirs never reaches Carol.
    let r = CLIENT
        .post(format!("{s}/v1/traces"))
        .bearer_auth(&other)
        .header("content-type", "application/json")
        .header("x-memstore-readers", "user:dan@acme.com")
        .body(otlp_export("xotelforged").to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
    let t = Instant::now();
    loop {
        let trace = json!({"op": "otel_trace", "trace_id": OTEL_TRACE});
        let (_, raw, v) = read(org, &dan, trace).await;
        assert!(!raw.contains(TRACE), "dan reads carol's trace: {raw}");
        if v["spans"].as_array().is_some_and(|a| !a.is_empty()) {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "dan never read the trace sent to him: {raw}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    for req in [&on_trace, &on_session, &listed] {
        let (status, raw, v) = read(org, &dan, req.clone()).await;
        assert_eq!(status, 200, "{raw}");
        assert!(
            !raw.contains(TRACE) && !raw.contains("carol") && !raw.contains("u-17"),
            "dan reads the feedback on carol's trace through a trace of the same id: {raw}"
        );
        assert!(
            v["feedback"].as_u64().unwrap_or(0) == 0 && v["total"].as_u64().unwrap_or(0) == 0,
            "{raw}"
        );
        checked += 1;
    }
    for (target, _) in &targets {
        let note = json!({"value": "bad", "note": "xotelforged dan's own"});
        let (status, raw) = give(org, &dan, with(target, note)).await;
        assert_eq!(status, 200, "dan on his own trace's {target}: {raw}");
        let thumb = json!({"value": "bad", "user": "u-99"});
        let (status, raw) = give("", &other, with(target, thumb)).await;
        assert_eq!(
            status, 200,
            "the other key on its own trace's {target}: {raw}"
        );
    }
    let (_, raw, v) = read(org, &dan, on_trace.clone()).await;
    assert_eq!(counts(&v), [4, 0, 4, 0], "dan's own: {raw}");
    assert!(!raw.contains(TRACE) && !raw.contains("carol"), "{raw}");
    let (on2, session2, list2) = hers().await;
    assert_eq!(
        (counts(&on2), counts(&session2), counts(&list2["traces"][0])),
        (counts(&on), counts(&session), counts(row)),
        "carol's feedback after dan's: {on2}"
    );
    checked += 4;
    // Her say is hers to change and to take back: the newest stands, and a withdrawal leaves none.
    let (status, raw) = give(org, carol, json!({"trace_id": OTEL_TRACE, "value": "good"})).await;
    assert_eq!(status, 200, "{raw}");
    let (on, ..) = hers().await;
    assert_eq!(counts(&on), [3, 2, 0, 1], "{on}");
    let (status, raw) = give(
        org,
        carol,
        json!({"trace_id": OTEL_TRACE, "withdraw": true}),
    )
    .await;
    assert_eq!(status, 200, "{raw}");
    let (on, ..) = hers().await;
    assert_eq!(counts(&on), [2, 1, 0, 1], "{on}");
    let (status, raw) = give(
        org,
        carol,
        json!({"trace_id": OTEL_TRACE, "withdraw": true}),
    )
    .await;
    assert_eq!(status, 404, "{raw}");
    // A third key sends a trace of the same id to Carol and Dan both. What Carol then says of the trace is said of
    // all she reads of it, her own trace among it: Dan, who reads only the copy they share, reads none of it, on
    // the trace, its span or its session.
    let shared = format!("msk_{}shared", uuid::Uuid::new_v4().simple());
    admin(
        s,
        json!({"op": "create_key", "org": "acme", "name": "shared_app", "role": "ingest", "key": shared}),
    )
    .await;
    let r = CLIENT
        .post(format!("{s}/v1/traces"))
        .bearer_auth(&shared)
        .header("content-type", "application/json")
        .header(
            "x-memstore-readers",
            "user:carol@acme.com,user:dan@acme.com",
        )
        .body(otlp_export("xotelshared").to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
    let t = Instant::now();
    loop {
        let trace = json!({"op": "otel_trace", "trace_id": OTEL_TRACE});
        let (_, hers, _) = read(org, carol, trace.clone()).await;
        let (_, his, _) = read(org, &dan, trace).await;
        assert!(!his.contains(TRACE), "dan reads carol's trace: {his}");
        if hers.contains("xotelshared") && his.contains("xotelshared") {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "carol and dan never read the trace sent to both: {hers} {his}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    for (target, _) in &targets {
        let note = json!({"value": "bad", "note": "xotelsecret of carol's own trace"});
        let (status, raw) = give(org, carol, with(target, note)).await;
        // Her session is now in two services by one id: she names the one she means.
        let (status, raw) = match status {
            400 if raw.contains("name its service") => {
                let named = json!({"value": "bad", "note": "xotelsecret of carol's own trace",
                                   "service": format!("{TRACE}-bot")});
                give(org, carol, with(target, named)).await
            }
            _ => (status, raw),
        };
        assert_eq!(status, 200, "carol on {target}: {raw}");
    }
    let (_, raw, v) = read(org, carol, on_trace.clone()).await;
    assert!(raw.contains("xotelsecret"), "carol's own: {raw}");
    assert_eq!(counts(&v), [3, 1, 2, 0], "carol's own: {raw}");
    for (who, bearer) in [("dan", &dan), ("bob", &bob), ("alice", &alice)] {
        for req in [&on_trace, &on_session, &listed] {
            let (status, raw, _) = read(org, bearer, req.clone()).await;
            assert_eq!(status, 200, "{raw}");
            assert!(
                !raw.contains("xotelsecret") && !raw.contains("carol"),
                "{who} reads what carol said of a trace they read only a copy of: {raw}"
            );
            checked += 1;
        }
    }
    let (_, raw, v) = read(org, &dan, on_trace.clone()).await;
    assert_eq!(counts(&v), [4, 0, 4, 0], "dan's own: {raw}");
    checked + 3
}

/// A session's traces and a trace's links (`/browse` `otel_traces` with `session`, `otel_trace`'s `links`) reach
/// only who reads each trace. One session's traces were sent to different readers: two to Carol, one to Dan, each
/// linking to another (`ampup.link.kind` = `caused_by`). Carol is listed her two, Dan his one, and everyone else
/// none; a link to or from a trace that isn't the reader's is in no answer, not in the linking span as it is read
/// back either, so nothing tells such a link from one never made. A search of the list (`q`) finds only among the
/// rows its asker is listed: words only another reader's trace says find nothing, answered as words no trace says.
async fn trace_sessions_and_links_reach_only_readers(
    s: &str,
    carol: &str,
    person: &impl Fn(&str) -> String,
    a_ingest: &str,
) -> usize {
    let mut checked = 0;
    const SESSION: &str = "xotelsession";
    // Carol's first, Dan's, Carol's second: Carol's first links to Dan's, Dan's to Carol's first, and Carol's
    // second to both.
    let (first, dans, second) = (
        "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1",
        "d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2",
        "a3a3a3a3a3a3a3a3a3a3a3a3a3a3a3a3",
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    let export = |trace: &str, n: u64, tag: &str, links: &[&str]| {
        let a = |k: &str, v: &str| json!({"key": k, "value": {"stringValue": v}});
        let said = |role: &str, text: &str| {
            json!([{"role": role, "parts": [{"type": "text", "content": text}]}]).to_string()
        };
        let links: Vec<Value> = links
            .iter()
            .map(|t| {
                json!({"traceId": t, "spanId": "c0c0c0c0c0c0c0c0",
                       "attributes": [a("ampup.link.kind", "caused_by")]})
            })
            .collect();
        let start = now - 60_000_000_000 + n * 1_000_000_000;
        json!({"resourceSpans": [{
            "resource": {"attributes": [a("service.name", &format!("{tag}-bot"))]},
            "scopeSpans": [{"spans": [{
                "traceId": trace, "spanId": "c0c0c0c0c0c0c0c0", "name": "chat mock",
                "startTimeUnixNano": start.to_string(), "endTimeUnixNano": (start + 1_000_000).to_string(),
                "links": links,
                "attributes": [a("gen_ai.operation.name", "chat"), a("gen_ai.request.model", "mock"),
                               a("session.id", SESSION),
                               a("gen_ai.input.messages", &said("user", &format!("{tag} turn {n}"))),
                               a("gen_ai.output.messages", &said("assistant", &format!("{tag} done {n}")))],
            }]}]
        }]})
    };
    for (body, readers) in [
        (
            export(first, 1, "xotelcarol", &[dans]),
            "user:carol@acme.com",
        ),
        (export(dans, 2, "xoteldan", &[first]), "user:dan@acme.com"),
        (
            export(second, 3, "xotelcarol", &[first, dans]),
            "user:carol@acme.com",
        ),
    ] {
        let r = CLIENT
            .post(format!("{s}/v1/traces"))
            .bearer_auth(a_ingest)
            .header("content-type", "application/json")
            .header("x-memstore-readers", readers)
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
    }
    let read = |sel: &str, bearer: &str, req: Value| {
        let (url, bearer) = (format!("{s}/browse{sel}"), bearer.to_string());
        async move {
            let (status, raw) = post(&url, &bearer, &req).await;
            let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
            (status, raw, v)
        }
    };
    // The traces a list names: rows of traces, or links each with its trace.
    let ids = |v: &Value| -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .map(|t| {
                let t = if t["trace"].is_object() {
                    &t["trace"]
                } else {
                    t
                };
                t["trace_id"].as_str().unwrap_or_default().to_string()
            })
            .collect()
    };
    let none: Vec<String> = vec![];
    let session = json!({"op": "otel_traces", "session": SESSION, "days": 1});
    let whole = |trace: &str| json!({"op": "otel_trace", "trace_id": trace, "linked_from": true});
    let (org, globex) = ("?org=acme", "?org=globex");
    let (bob, alice, dan, erin) = (
        person("bob@acme.com"),
        person("alice@acme.com"),
        person("dan@acme.com"),
        person("erin@globex.com"),
    );
    // Carol's two, in the order they ran, once the list is worked out with them; Dan's is not among them, nor
    // linked to them.
    let start = Instant::now();
    let (raw, v) = loop {
        let (status, raw, v) = read(org, carol, session.clone()).await;
        assert_eq!(status, 200, "{raw}");
        if ids(&v["traces"]).len() == 2 {
            break (raw, v);
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "carol's session never listed her two traces: {raw}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    assert_eq!(ids(&v["traces"]), [first, second], "{raw}");
    assert_eq!(v["total"], 2, "{raw}");
    assert_eq!(ids(&v["linked"]), none, "{raw}");
    assert_eq!(ids(&v["traces"][0]["links"]), none, "{raw}");
    assert_eq!(ids(&v["traces"][1]["links"]), [first], "{raw}");
    assert!(!raw.contains(dans) && !raw.contains("xoteldan"), "{raw}");
    checked += 1;
    // Her traces read whole: the link to Dan's is in neither's links, nor in the span that named it.
    let (_, raw, v) = read(org, carol, whole(first)).await;
    assert_eq!(v["session"], SESSION, "{raw}");
    assert_eq!(ids(&v["links"]["to"]), none, "{raw}");
    assert_eq!(ids(&v["links"]["from"]), [second], "{raw}");
    assert!(v["spans"][0]["span"]["links"].is_null(), "{raw}");
    assert!(!raw.contains(dans) && !raw.contains("xoteldan"), "{raw}");
    let (_, raw, v) = read(org, carol, whole(second)).await;
    assert_eq!(ids(&v["links"]["to"]), [first], "{raw}");
    let kept = &v["spans"][0]["span"]["links"];
    assert_eq!(kept.as_array().map(Vec::len), Some(1), "{raw}");
    assert_eq!(kept[0]["traceId"], first, "{raw}");
    assert!(!raw.contains(dans) && !raw.contains("xoteldan"), "{raw}");
    checked += 2;
    // Dan is listed his one; Carol's are no part of his session, and his trace links to nothing he can name.
    let start = Instant::now();
    let (raw, v) = loop {
        let (status, raw, v) = read(org, &dan, session.clone()).await;
        assert_eq!(status, 200, "{raw}");
        if ids(&v["traces"]).len() == 1 {
            break (raw, v);
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "dan's session never listed his trace: {raw}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    assert_eq!(ids(&v["traces"]), [dans], "{raw}");
    assert_eq!(ids(&v["linked"]), none, "{raw}");
    let (_, raw2, v) = read(org, &dan, whole(dans)).await;
    assert_eq!(ids(&v["links"]["to"]), none, "{raw2}");
    assert_eq!(ids(&v["links"]["from"]), none, "{raw2}");
    for raw in [&raw, &raw2] {
        assert!(
            !raw.contains(first) && !raw.contains(second) && !raw.contains("xotelcarol"),
            "{raw}"
        );
    }
    checked += 2;
    // No one else is listed any of the session, the org's admin included.
    for (who, bearer, sel) in [
        ("bob", &bob, org),
        ("alice", &alice, org),
        ("erin", &erin, globex),
    ] {
        let (status, raw, v) = read(sel, bearer, session.clone()).await;
        assert_eq!(status, 200, "{who}: {raw}");
        assert_eq!(ids(&v["traces"]), none, "{who}: {raw}");
        assert_eq!(v["total"], 0, "{who}: {raw}");
        assert_eq!(ids(&v["linked"]), none, "{who}: {raw}");
        checked += 1;
    }
    // A search of the list (`q`) finds only among the rows its asker is listed: by words of her own traces Carol
    // finds her two; by words only Dan's say (his service, his trace's id) she finds nothing, as by words no trace
    // says, and Dan likewise by hers; no one else finds any by a word all three share.
    let search = |q: &str| json!({"op": "otel_traces", "q": q, "days": 1});
    let unsaid = search("xotelnobody");
    for (who, bearer, hers, others) in [
        (
            "carol",
            carol,
            ("xotelcarol", vec![second, first]),
            ["XOTELDAN", &dans[..12]],
        ),
        (
            "dan",
            &dan[..],
            ("xoteldan", vec![dans]),
            ["XOTELCAROL", &first[..12]],
        ),
    ] {
        let (status, raw, v) = read(org, bearer, search(hers.0)).await;
        assert_eq!(status, 200, "{who}: {raw}");
        assert_eq!(ids(&v["traces"]), hers.1, "{who}: {raw}");
        assert_eq!(v["total"], hers.1.len(), "{who}: {raw}");
        let (_, nothing, _) = read(org, bearer, unsaid.clone()).await;
        for q in others {
            let (status, raw, v) = read(org, bearer, search(q)).await;
            assert_eq!(status, 200, "{who} {q}: {raw}");
            assert_eq!(ids(&v["traces"]), none, "{who} {q}: {raw}");
            assert_eq!(v["total"], 0, "{who} {q}: {raw}");
            assert_eq!(
                raw, nothing,
                "{who} {q}: answered other than for words no trace says"
            );
            checked += 1;
        }
        checked += 1;
    }
    for (who, bearer, sel) in [
        ("bob", &bob, org),
        ("alice", &alice, org),
        ("erin", &erin, globex),
    ] {
        for q in ["xotel", "chat mock", SESSION, &first[..12]] {
            let (status, raw, v) = read(sel, bearer, search(q)).await;
            assert_eq!(status, 200, "{who} {q}: {raw}");
            let got = ids(&v["traces"]);
            assert!(
                !got.iter()
                    .any(|t| [first, dans, second].contains(&t.as_str()))
                    && !raw.contains("xotel"),
                "{who} {q}: {raw}"
            );
            checked += 1;
        }
    }
    // A trace asked for by its id by someone who reads none of it answers as one never sent: no span, no session,
    // no link, and nothing of the traces that link to it, which the asker may well read (Dan reads the trace that
    // links to Carol's first, and is not told of it there). Asked with its spans or without, as a page asks.
    let never = "0".repeat(32);
    let all = [first, dans, second];
    let carol = carol.to_string();
    for (who, bearer, sel, refused) in [
        ("carol", &carol, org, &[dans][..]),
        ("dan", &dan, org, &[first, second][..]),
        ("bob", &bob, org, &all[..]),
        ("alice", &alice, org, &all[..]),
        ("erin", &erin, globex, &all[..]),
    ] {
        for spans in [true, false] {
            let ask = |trace: &str| {
                let mut req = whole(trace);
                req["spans"] = json!(spans);
                req
            };
            let (_, unsent, _) = read(sel, bearer, ask(&never)).await;
            for &trace in refused {
                let (_, raw, v) = read(sel, bearer, ask(trace)).await;
                assert_eq!(
                    raw.replace(trace, "<id>"),
                    unsent.replace(&never, "<id>"),
                    "{who} is told {trace} apart from a trace never sent"
                );
                assert!(
                    v["session"].is_null() && v["spans"] == json!([]),
                    "{who}: {raw}"
                );
                checked += 1;
            }
        }
    }
    checked
}

/// Test sets and review queues over traces (`POST /traces/sets`, `/traces/queues`; `/browse` `otel_sets`, `otel_set`,
/// `otel_set_export`, `otel_queues`, `otel_queue`) show a reader only the items on a trace they read. Run after
/// [`trace_feedback_reaches_only_readers`]: Carol reads her trace ([`TRACE`]) and the copy of the same ids a key
/// sent to her and Dan; Dan reads that copy and one sent to him alone; Bob, the org's admin and another org's
/// member read none. An item Carol adds cites all she reads of it, so nobody else reads it, counts it, takes it or
/// takes it out, and asking to add, finish or remove one on her trace is answered as for a trace never sent. No key
/// writes a set or a queue. What a rule lets in is worked out from the reader's own spans.
async fn trace_lists_reach_only_readers(
    s: &str,
    carol: &str,
    person: &impl Fn(&str) -> String,
    [a_ingest, a_reader, b_writer]: [&str; 3],
) -> usize {
    let mut checked = 0;
    let (bob, alice, dan, erin) = (
        person("bob@acme.com"),
        person("alice@acme.com"),
        person("dan@acme.com"),
        person("erin@globex.com"),
    );
    let (team, org, globex) = ("?org=acme&team=a1", "?org=acme", "?org=globex");
    // The trace of no conversation each export carries beside the conversation's.
    let other_trace = "6c9fa0c0f1e2d3b4a5968778695a4b3c";
    let write = |route: &str, sel: &str, bearer: &str, body: Value| {
        let (url, bearer) = (format!("{s}/traces/{route}{sel}"), bearer.to_string());
        async move {
            let (status, raw) = post(&url, &bearer, &body).await;
            let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
            (status, raw, v)
        }
    };
    let read = |sel: &str, bearer: &str, req: Value| {
        let (url, bearer) = (format!("{s}/browse{sel}"), bearer.to_string());
        async move {
            let (status, raw) = post(&url, &bearer, &req).await;
            let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
            (status, raw, v)
        }
    };
    let (no_trace, no_span) = ("0".repeat(32), "0".repeat(16));
    let blank = |raw: &str| {
        raw.replace(OTEL_TRACE, "<id>")
            .replace(other_trace, "<id>")
            .replace(&no_trace, "<id>")
            .replace(OTEL_SPAN, "<span>")
            .replace(&no_span, "<span>")
    };
    let with = |target: &Value, more: Value| {
        let mut v = target.clone();
        for (k, x) in more.as_object().unwrap() {
            v[k] = x.clone();
        }
        v
    };
    // Carol makes a set and two queues: one of her application's traces, one of every request's.
    let (status, raw, _) = write(
        "sets",
        org,
        carol,
        json!({"op": "create", "name": "xlistset"}),
    )
    .await;
    assert_eq!(status, 200, "carol's set: {raw}");
    for (name, rule) in [
        ("xlistqueue", json!({"service": format!("{TRACE}-bot")})),
        ("xlistkind", json!({"kind": "request"})),
    ] {
        let made = json!({"op": "create", "name": name, "rule": rule});
        let (status, raw, _) = write("queues", org, carol, made).await;
        assert_eq!(status, 200, "carol's queue {name}: {raw}");
    }
    // Into the set: the model call with the reply it should have given, and the trace whole. Into the queues, by
    // hand: the model call, and the trace.
    let span = json!({"trace_id": OTEL_TRACE, "span_id": OTEL_SPAN});
    let trace = json!({"trace_id": OTEL_TRACE});
    let add = with(
        &span,
        json!({"op": "add", "set": "xlistset", "expected": "xlistexpected the refund", "note": "xlistnote"}),
    );
    let (status, raw, v) = write("sets", org, carol, add).await;
    assert_eq!(status, 200, "carol's item: {raw}");
    assert!(
        v["item"]["input"].to_string().contains(TRACE)
            && v["item"]["output"].to_string().contains(TRACE),
        "carol's item is read through its span: {raw}"
    );
    let add = with(&trace, json!({"op": "add", "set": "xlistset"}));
    let (status, raw, _) = write("sets", org, carol, add).await;
    assert_eq!(status, 200, "carol's item: {raw}");
    for (queue, target) in [("xlistqueue", &span), ("xlistkind", &trace)] {
        let add = with(
            target,
            json!({"op": "add", "queue": queue, "note": "xlistqnote"}),
        );
        let (status, raw, _) = write("queues", org, carol, add).await;
        assert_eq!(status, 200, "carol's item in {queue}: {raw}");
    }
    // Refused, as a trace never sent is: adding to the set or a queue, taking out of the set, finishing in a queue.
    for (who, bearer, sel) in [
        ("bob", &bob, org),
        ("alice", &alice, org),
        ("erin", &erin, globex),
    ] {
        for (route, more) in [
            (
                "sets",
                json!({"op": "add", "set": "xlistset", "expected": "xlistintruder"}),
            ),
            ("sets", json!({"op": "remove", "set": "xlistset"})),
            (
                "queues",
                json!({"op": "add", "queue": "xlistqueue", "note": "xlistintruder"}),
            ),
            ("queues", json!({"op": "done", "queue": "xlistqueue"})),
            ("queues", json!({"op": "done", "queue": "xlistkind"})),
        ] {
            for (real, missing) in [
                (&trace, json!({"trace_id": no_trace})),
                (&span, json!({"trace_id": no_trace, "span_id": no_span})),
            ] {
                let (status, raw, _) = write(route, sel, bearer, with(real, more.clone())).await;
                let (s2, raw2, _) = write(route, sel, bearer, with(&missing, more.clone())).await;
                assert_eq!(
                    status, 404,
                    "{who} {route} {more} on {real} in {sel}: {raw}"
                );
                assert_eq!(
                    (status, blank(&raw)),
                    (s2, blank(&raw2)),
                    "{who} {route} {more} on {real} in {sel} is told apart from a trace never sent"
                );
                checked += 1;
            }
        }
        // Nor is there anything for them to take.
        let (status, raw, v) = write(
            "queues",
            sel,
            bearer,
            json!({"op": "next", "queue": "xlistqueue", "days": 30}),
        )
        .await;
        assert!(
            (status == 200 && v["item"].is_null() && v["waiting"] == 0) || status == 404,
            "{who} took an item of carol's queue in {sel}: {status} {raw}"
        );
        assert!(!raw.contains(TRACE) && !raw.contains(OTEL_TRACE), "{raw}");
        checked += 1;
    }
    // Selecting a scope they aren't in, people are refused before any trace is looked at; so is every key, the one
    // that sent the trace among them: a set or a queue is read, and an ingest key reads nothing.
    for (who, bearer, sel) in [
        ("bob", bob.as_str(), team),
        ("erin", erin.as_str(), org),
        ("acme's reader key", a_reader, ""),
        ("acme's reader key", a_reader, org),
        ("globex's writer key", b_writer, ""),
        ("globex's writer key", b_writer, org),
        ("acme's ingest key", a_ingest, ""),
        ("acme's ingest key", a_ingest, globex),
        ("the operator's key", ADMIN_KEY, org),
    ] {
        for (route, body) in [
            ("sets", json!({"op": "create", "name": "xlistintruder"})),
            (
                "sets",
                with(&trace, json!({"op": "add", "set": "xlistset"})),
            ),
            ("queues", json!({"op": "create", "name": "xlistintruder"})),
            (
                "queues",
                with(&trace, json!({"op": "add", "queue": "xlistqueue"})),
            ),
            ("queues", json!({"op": "next", "queue": "xlistqueue"})),
        ] {
            let (status, raw, _) = write(route, sel, bearer, body.clone()).await;
            assert!(
                status == 401 || status == 403,
                "{who} wrote {route} {body} in {sel:?}: {status} {raw}"
            );
            checked += 1;
        }
    }
    // As Carol reads them: her two items, each with its span's input and output, and the export's two lines.
    let hers = async || {
        let (status, raw, set) =
            read(org, carol, json!({"op": "otel_set", "set": "xlistset"})).await;
        assert_eq!(status, 200, "{raw}");
        let (_, raw2, sets) = read(org, carol, json!({"op": "otel_sets"})).await;
        let (_, raw3, export) = read(
            org,
            carol,
            json!({"op": "otel_set_export", "set": "xlistset"}),
        )
        .await;
        for r in [&raw, &raw2, &raw3] {
            assert!(
                !r.contains("xlistintruder") && !r.contains("xlistdans"),
                "carol reads an item that was refused, or another reader's: {r}"
            );
        }
        (set, sets, export)
    };
    let (set, sets, export) = hers().await;
    assert_eq!(set["total"], 2, "{set}");
    let first = &set["items"][0];
    assert!(
        first["span_id"] == OTEL_SPAN
            && first["expected"] == "xlistexpected the refund"
            && first["input"].to_string().contains("refund my order")
            && first["output"].to_string().contains("refunded")
            && set["items"][1]["kind"] == "trace",
        "{set}"
    );
    assert_eq!(sets["sets"][0]["items"], 2, "{sets}");
    let lines: Vec<Value> = export["jsonl"]
        .as_str()
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        export["lines"] == 2
            && lines.len() == 2
            && lines[0]["expected"] == "xlistexpected the refund"
            && lines[0]["input"].to_string().contains(TRACE)
            && lines[0]["trace_id"] == OTEL_TRACE,
        "{export}"
    );
    // Her queue of her application's traces: the trace she gave feedback on is done, the other one and the model
    // call she added by hand since wait.
    let counts =
        |v: &Value| ["waiting", "taken", "done"].map(|k| v[k].as_u64().unwrap_or(u64::MAX));
    let queue = async |bearer: &str, name: &str| {
        let req = json!({"op": "otel_queue", "queue": name, "days": 1});
        let (status, raw, v) = read(org, bearer, req).await;
        assert_eq!(status, 200, "{raw}");
        (raw, v)
    };
    let (raw, q) = queue(carol, "xlistqueue").await;
    assert_eq!(counts(&q), [2, 0, 1], "{raw}");
    assert!(raw.contains("xlistqnote"), "{raw}");
    // No one who can't read the trace reads an item of hers, or counts one: not in the sets, the set, its export,
    // the queues or the queue.
    for (who, bearer, sel) in [
        ("bob", bob.as_str(), org),
        ("alice", alice.as_str(), org),
        ("dan", dan.as_str(), org),
        ("erin", erin.as_str(), globex),
        ("acme's reader key", a_reader, ""),
    ] {
        for req in [
            json!({"op": "otel_sets"}),
            json!({"op": "otel_set", "set": "xlistset"}),
            json!({"op": "otel_set_export", "set": "xlistset"}),
            json!({"op": "otel_queues", "days": 30}),
            json!({"op": "otel_queue", "queue": "xlistqueue", "days": 30}),
        ] {
            let (status, raw, v) = read(sel, bearer, req.clone()).await;
            assert!(
                status == 200 || (sel == globex && status == 400),
                "{who} {sel} {req}: {status} {raw}"
            );
            // A queue's rule is the queue's, read with it: Carol's names her application.
            let raw = raw.replace(&format!("{TRACE}-bot"), "<service>");
            assert!(
                !raw.contains(TRACE)
                    && !raw.contains("xlistexpected")
                    && !raw.contains("xlistnote")
                    && !raw.contains("xlistqnote")
                    && !raw.contains(OTEL_SPAN),
                "{who} reads an item on a trace they can't read in {sel:?}: {raw}"
            );
            let none = |v: &Value| {
                ["items", "total", "lines", "waiting", "done"]
                    .iter()
                    .all(|k| match &v[k] {
                        Value::Array(a) => a.is_empty(),
                        n => n.as_u64().unwrap_or(0) == 0,
                    })
            };
            let each = ["sets", "queues"]
                .iter()
                .flat_map(|k| v[k].as_array().into_iter().flatten())
                // The queue of every request's traces is Dan's to read too, where he reads a request's trace.
                .filter(|l| !(who == "dan" && l["name"] == "xlistkind"));
            let mut each = each.peekable();
            assert!(
                (each.peek().is_some() || none(&v)) && each.all(none),
                "{who} counts an item on a trace they can't read in {sel:?}: {raw}"
            );
            checked += 1;
        }
    }
    for req in [json!({"op": "otel_sets"}), json!({"op": "otel_queues"})] {
        let (status, raw, _) = read("", a_ingest, req).await;
        assert_eq!(status, 403, "an ingest key read the sets or queues: {raw}");
    }
    // A rule lets in what the reader's own spans say: Dan reads a request's trace by the same id, so the queue of
    // requests holds it for him, by the rule, with nothing of what Carol said of hers.
    let (raw, q) = queue(&dan, "xlistkind").await;
    let items = q["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|i| i["trace_id"] == OTEL_TRACE && i["by"] == "rule")
            && !raw.contains("xlistqnote")
            && !raw.contains("added_by")
            && !raw.contains(TRACE),
        "dan's queue of requests: {raw}"
    );
    // What Dan adds of his own trace of that id is his: Carol, who doesn't read it, reads none of it, and her set
    // still holds her two.
    let add = with(
        &span,
        json!({"op": "add", "set": "xlistset", "expected": "xlistdans own"}),
    );
    let (status, raw, _) = write("sets", org, &dan, add).await;
    assert_eq!(status, 200, "dan's item: {raw}");
    let (_, raw, v) = read(org, &dan, json!({"op": "otel_set", "set": "xlistset"})).await;
    assert!(
        v["total"] == 1
            && raw.contains("xlistdans")
            && !raw.contains("xlistexpected")
            && !raw.contains(TRACE),
        "dan's own: {raw}"
    );
    let (set, ..) = hers().await;
    assert_eq!(set["total"], 2, "{set}");
    // Nor can he take hers out: his own goes, hers stays.
    let (status, raw, _) = write(
        "sets",
        org,
        &dan,
        with(&span, json!({"op": "remove", "set": "xlistset"})),
    )
    .await;
    assert_eq!(status, 200, "{raw}");
    let (_, raw, v) = read(org, &dan, json!({"op": "otel_set", "set": "xlistset"})).await;
    assert_eq!(v["total"], 0, "{raw}");
    let (set, ..) = hers().await;
    assert_eq!(set["total"], 2, "{set}");
    checked += 4;
    // Carol takes the next item waiting: the trace that entered first, with its span. It is held for her; said
    // done, it is done. Then she gives feedback on the model call, and that item is done by itself.
    let (status, raw, v) = write(
        "queues",
        org,
        carol,
        json!({"op": "next", "queue": "xlistqueue"}),
    )
    .await;
    assert_eq!(status, 200, "{raw}");
    assert!(
        v["item"]["trace_id"] == other_trace
            && v["item"]["state"] == "taken"
            && v["item"]["taken_by"] == "carol@acme.com"
            && v["item"]["span"]["name"].to_string().contains(TRACE),
        "{raw}"
    );
    let (raw, q) = queue(carol, "xlistqueue").await;
    assert_eq!(counts(&q), [2, 1, 1], "{raw}");
    let (status, raw, _) = write(
        "queues",
        org,
        carol,
        json!({"op": "done", "queue": "xlistqueue", "trace_id": other_trace}),
    )
    .await;
    assert_eq!(status, 200, "{raw}");
    let (raw, q) = queue(carol, "xlistqueue").await;
    assert_eq!(counts(&q), [1, 0, 2], "{raw}");
    let (status, raw) = post(
        &format!("{s}/traces/feedback{org}"),
        carol,
        &with(&span, json!({"value": "good"})),
    )
    .await;
    assert_eq!(status, 200, "{raw}");
    let (raw, q) = queue(carol, "xlistqueue").await;
    assert_eq!(counts(&q), [0, 0, 3], "{raw}");
    assert!(
        q["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["span_id"] == OTEL_SPAN && i["done_by"] == "feedback"),
        "{raw}"
    );
    // None of which anyone else counts.
    for (who, bearer) in [("bob", &bob), ("alice", &alice), ("dan", &dan)] {
        let (raw, q) = queue(bearer, "xlistqueue").await;
        assert_eq!(counts(&q), [0, 0, 0], "{who}: {raw}");
        checked += 1;
    }
    // Her item is hers to take out: once.
    let gone = with(&trace, json!({"op": "remove", "set": "xlistset"}));
    let (status, raw, _) = write("sets", org, carol, gone.clone()).await;
    assert_eq!(status, 200, "{raw}");
    let (set, ..) = hers().await;
    assert_eq!(set["total"], 1, "{set}");
    let (status, raw, _) = write("sets", org, carol, gone).await;
    assert_eq!(status, 404, "{raw}");
    checked + 6
}

/// Pinned reads (`memstore::pins`): a long-running reader pins the memory it reads (`POST /pin`) and reads it
/// through the pin (`?at=pin_…`). A pin holds nothing its reader couldn't read. Only a caller who may read a scope
/// takes one there (an ingest key, a caller refused there, may not). A pin is read only in its own scope: with any
/// other selection it is refused and answers nothing. Read through it, every caller sees what they would unpinned:
/// their own scope's memory, never another's, and never another person's own note.
async fn pinned_reads(
    s: &str,
    callers: &[Caller],
    selections: &[(Option<&str>, Option<&str>)],
    tags: &Tags,
) -> usize {
    let sel_of = |org: Option<&str>, team: Option<&str>| {
        let q: Vec<String> = [
            org.map(|o| format!("org={o}")),
            team.map(|t| format!("team={t}")),
        ]
        .into_iter()
        .flatten()
        .collect();
        q.join("&")
    };
    let mut checked = 0;
    // A pin of each scope some caller may read, taken by the first who may; every other caller and selection that
    // may not read there is refused one.
    let mut pins: Vec<(Scope, String)> = vec![];
    for c in callers {
        for &(org, team) in selections {
            let ingest = matches!(c.kind, Kind::Key { ingest: true, .. });
            let scope = entitled(&c.kind, org, team).ok().filter(|_| !ingest);
            let q = sel_of(org, team);
            let url = format!(
                "{s}/pin{}",
                if q.is_empty() {
                    String::new()
                } else {
                    format!("?{q}")
                }
            );
            let taken = scope
                .as_ref()
                .is_some_and(|sc| pins.iter().any(|(p, _)| p == sc));
            if taken {
                continue;
            }
            let (status, body) = post(&url, &c.bearer, &json!({"ttl_secs": 3600})).await;
            checked += 1;
            match &scope {
                Some(sc) => {
                    assert_eq!(status, 200, "{} pins {url}: {body}", c.name);
                    let v: Value = serde_json::from_str(&body).unwrap();
                    assert_eq!(v["scope"], sc.to_string(), "{} pins {url}: {body}", c.name);
                    pins.push((sc.clone(), v["pin"].as_str().unwrap().to_string()));
                }
                None => {
                    assert_ne!(status, 200, "{} may not pin {url}: {body}", c.name);
                    assert_clean(&format!("{} /pin {url}", c.name), &body, &tags.all(), &[]);
                }
            }
        }
    }
    assert!(pins.len() >= 5, "a pin of every readable scope: {pins:?}");
    let pins = &pins;
    let runs: Vec<_> = callers
        .iter()
        .flat_map(|c| selections.iter().map(move |&sel| (c, sel)))
        .flat_map(|(c, sel)| pins.iter().map(move |p| (c, sel, p)))
        .collect();
    let pinned: usize = futures::stream::iter(runs)
        .map(|(c, (org, team), (pin_scope, pin))| async move {
            let ingest = matches!(c.kind, Kind::Key { ingest: true, .. });
            let scope = entitled(&c.kind, org, team).ok();
            let q = sel_of(org, team);
            let sel = if q.is_empty() {
                format!("?at={pin}")
            } else {
                format!("?{q}&at={pin}")
            };
            let view = |scope: Option<&Scope>| {
                let reads = scope.filter(|s| !ingest && *s == pin_scope);
                let mut foreign = tags.foreign(reads);
                if !is_carol(c) {
                    foreign.push(PRIVATE.to_string());
                    foreign.push(SESSION.to_string());
                    foreign.push(TRACE.to_string());
                }
                if !is_acme_admin(c) {
                    foreign.push(IMPORTED.to_string());
                }
                (reads.cloned(), foreign)
            };
            let (reads, foreign) = view(scope.as_ref());
            let what = |path: &str| format!("{} {path}{sel} (pin of {pin_scope})", c.name);
            {
                // `/query` only reads: where the operator's key selects an org, it reads there.
                let key = operator_key_reads(&c.kind, org, team, "/query");
                let scope = key.or(scope.clone());
                let (reads, foreign) = view(scope.as_ref());
                let mine: Vec<String> = reads
                    .as_ref()
                    .map(|s| tags.of(s))
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|t| !t.starts_with("xprof") && !tags.episode_only.contains(t))
                    .collect();
                let (status, body) = post(
                    &format!("{s}/query{sel}"),
                    &c.bearer,
                    &json!({"calls": [[{"find": "facts", "time": "all", "limit": 500}]]}),
                )
                .await;
                assert_clean(&what("/query"), &body, &foreign, &[]);
                match (scope.as_ref(), reads) {
                    // Refused here, pin or no pin.
                    (None, _) => assert_eq!(status, 403, "{}: {body}", what("/query")),
                    // An ingest key reads nothing, through a pin too (another scope's pin isn't one here either).
                    (Some(_), None) if ingest => {
                        assert!([400, 403].contains(&status), "{}: {body}", what("/query"))
                    }
                    // Another scope's pin: no pin here.
                    (Some(_), None) => assert_eq!(status, 400, "{}: {body}", what("/query")),
                    (Some(_), Some(_)) => {
                        assert_eq!(status, 200, "{}: {body}", what("/query"));
                        assert_sees(&what("/query"), &body, &mine);
                    }
                }
            }
            let (status, raw) = mcp_call(
                s,
                &sel,
                &c.bearer,
                "search_memory",
                json!({"query": "owner note deal", "k": 50}),
            )
            .await;
            assert_clean(&what("search_memory"), &raw, &foreign, &[]);
            if reads.is_some() {
                assert_eq!(status, 200, "{}: {raw}", what("search_memory"));
                let (text, err) = tool_text(&raw);
                assert!(!err, "{}: {text}", what("search_memory"));
            } else {
                assert_ne!(
                    (status, tool_text(&raw).1),
                    (200, false),
                    "{}: {raw}",
                    what("search_memory")
                );
            }
            2
        })
        .buffer_unordered(8)
        .collect::<Vec<usize>>()
        .await
        .into_iter()
        .sum();
    checked + pinned
}

/// Cross-scope reads (`Settings::reads`). Only the operator lets one scope's readers also search others, and only
/// scopes of the same org that exist. Once org acme reads team a1, whoever reads acme's memory finds a1's too on the
/// routes they search through (`/search`, `/episode`, `search_memory`, `get_episode`), each hit naming its scope and
/// an episode both hold shown once, while every episode's ACL still applies in its own scope (carol's own note in
/// a1 reaches no one else through acme). No other route and no other scope changes: a1's own readers still read
/// a1 alone (a team never takes its org's setting), and a2, globex and the served scope read as before. Unset, acme
/// reads itself alone again. A team's admin may let it read its org: a plain member of the team then finds the
/// org's memory there, never another team's or an org episode they may not read, until it is unset.
async fn cross_scope_reads(
    s: &str,
    store: &Store,
    callers: &[Caller],
    selections: &[(Option<&str>, Option<&str>)],
    before: &Tags,
    person: &impl Fn(&str) -> String,
) -> usize {
    let mut checked = 0;
    let set = |settings: Value| json!({"op": "set_settings", "org": "acme", "settings": settings});
    let alice = person("alice@acme.com");
    // Refused: a caller who may not set it (403), the operator naming scopes no one may (another org's, the scope
    // itself, not a scope: 400), and a team the org doesn't have (403).
    for (bearer, settings, why, want) in [
        (
            alice.as_str(),
            json!({"reads": ["team:acme/a1"]}),
            "only the operator",
            403,
        ),
        (
            ADMIN_KEY,
            json!({"reads": ["team:globex/b1"]}),
            "scopes of org acme only",
            400,
        ),
        (
            ADMIN_KEY,
            json!({"reads": ["org:globex"]}),
            "scopes of org acme only",
            400,
        ),
        (
            ADMIN_KEY,
            json!({"reads": ["org:acme"]}),
            "the scope itself",
            400,
        ),
        (
            ADMIN_KEY,
            json!({"reads": ["team:acme/nope"]}),
            "no team acme/nope",
            403,
        ),
        (
            ADMIN_KEY,
            json!({"reads": ["user:u1"]}),
            "reads names scopes",
            400,
        ),
    ] {
        let (status, body) = post(&format!("{s}/admin"), bearer, &set(settings.clone())).await;
        assert_eq!(status, want, "{settings}: {body}");
        assert!(body.contains(why), "{settings}: {body}");
        checked += 1;
    }
    // Nothing refused was set: acme's readers still read acme alone.
    let (_, body) = post(
        &format!("{s}/admin"),
        ADMIN_KEY,
        &json!({"op": "show", "org": "acme"}),
    )
    .await;
    assert!(!body.contains("\"reads\""), "{body}");
    // An org's admin may let a team of theirs read the org's own memory (and stop it), and nothing wider: not
    // another team, not the org reading a team. A member and another org's admin may not.
    let team_set = |settings: Value| json!({"op": "set_settings", "org": "acme", "team": "a1", "settings": settings});
    for (bearer, settings, want) in [
        (person("bob@acme.com"), json!({"reads": ["org:acme"]}), 403),
        (
            person("gary@globex.com"),
            json!({"reads": ["org:acme"]}),
            403,
        ),
        (alice.clone(), json!({"reads": ["team:acme/a2"]}), 403),
        (
            alice.clone(),
            json!({"reads": ["org:acme", "team:acme/a2"]}),
            403,
        ),
    ] {
        let (status, body) =
            post(&format!("{s}/admin"), &bearer, &team_set(settings.clone())).await;
        assert_eq!(status, want, "{settings}: {body}");
        checked += 1;
    }
    let (status, body) = post(
        &format!("{s}/admin"),
        &alice,
        &team_set(json!({"reads": ["org:acme"]})),
    )
    .await;
    assert_eq!(status, 200, "alice letting a1 read acme: {body}");
    let a1_reads = memstore::people::directory::Directory::fresh(store)
        .await
        .unwrap()
        .reads(&Scope::team("acme", "a1").unwrap());
    assert_eq!(a1_reads, vec![Scope::org("acme").unwrap()]);
    // With it on, carol, a plain member of a1 and no admin, finds acme's memory in a1, and still nothing of a2's,
    // of globex's, nor an episode of acme's only bob may read.
    let acme = Scope::org("acme").unwrap();
    let bobs = Episode::new(
        "note:xbobonlyorg",
        b"xbobonlyorg owner note",
        &["user:bob@acme.com"],
    );
    let f = Fact::new("deal:xbobonlyorg", "owner", "xbobonlyorg").from_episodes(&[&bobs]);
    store
        .commit(&acme, "test", std::slice::from_ref(&bobs), &[f])
        .await
        .unwrap();
    let carol = person("carol@acme.com");
    // What `bearer` reads in `sel`, as one text: a search of acme's notes; a search by a thread's words (`gone_thread`,
    // below), which answers with the facts the graph walk reached from the deals the thread is about; and the facts
    // listing (`/browse`'s `facts`: the selected scope's own facts they may read, each with its tags). A search
    // answers with the episodes facts cite rather than the facts, so a lens's fact reaches a reader by that walk alone.
    let search = |bearer: String, sel: &'static str| async move {
        let mut body = String::new();
        for query in ["owner", "xlensgonethread"] {
            let (status, found) = post(
                &format!("{s}/search{sel}"),
                &bearer,
                &json!({"calls": [[query, 100]]}),
            )
            .await;
            if status != 200 {
                return (status, found);
            }
            body.push_str(&found);
        }
        let listing = json!({"op": "facts", "limit": 500});
        let (status, listed) = post(&format!("{s}/browse{sel}"), &bearer, &listing).await;
        (status, format!("{body}{listed}"))
    };
    let t = Instant::now();
    loop {
        let (status, body) = search(person("bob@acme.com"), "?org=acme").await;
        assert_eq!(status, 200, "bob reading acme: {body}");
        if body.contains("xbobonlyorg") {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "bob never reads his own acme episode: {body}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let t = Instant::now();
    loop {
        let (status, body) = search(carol.clone(), "?org=acme&team=a1").await;
        assert_eq!(status, 200, "carol reading a1: {body}");
        if body.contains("xorgalpha") {
            assert!(body.contains("xteamalpha1"), "carol lost a1's own: {body}");
            for foreign in [
                "xteamalpha2",
                "xorgbeta",
                "xteambeta1",
                "xserved",
                "xbobonlyorg",
            ] {
                assert!(
                    !body.contains(foreign),
                    "carol read {foreign} through a1: {body}"
                );
            }
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "carol never reads acme through a1: {body}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // a1's own service key reads through the setting too, as every reader of a1 does: acme's memory, never an
    // episode of acme's only bob may read.
    let key = callers
        .iter()
        .find(|c| {
            matches!(
                c.kind,
                Kind::Key {
                    team: Some("a1"),
                    ingest: false,
                    ..
                }
            )
        })
        .unwrap();
    let (status, body) = search(key.bearer.clone(), "?org=acme&team=a1").await;
    assert_eq!(status, 200, "a1's key reading a1: {body}");
    assert!(
        body.contains("xorgalpha")
            && !body.contains("xbobonlyorg")
            && !body.contains("xteamalpha2"),
        "a1's key reading acme through a1: {body}"
    );
    // A lens's facts: a1's lens (`lens-a1`) writes into acme, beside acme's own. One restates acme's own fact of the
    // same episode (the pair a lens makes of what the org already read), one says something acme's doesn't, one
    // cites bob's episode. a1's readers read them through a1, and a1's members reading acme itself (a session not
    // pinned to a team); acme's other readers, a2's (reading acme too, under its own lens), a person whose address
    // only resembles a member's, and a reader of no lens never do, and no reader gets one whose episode they can't
    // read.
    let org_ep = Episode::new("note:xorgalpha", b"xorgalpha owner note", &["*"]);
    let tagged = |entity: &str, value: &str, ep: &Episode| {
        let mut f = Fact::new(entity, "owner", value).from_episodes(&[ep]);
        f.tags = ["lens-a1".into()].into();
        f
    };
    // Lens facts' episodes whose text isn't indexed, as a record's isn't: a search reaches their facts only by the
    // graph walk, from a thread about their deals (and bob's, whose lens fact carol must never get).
    let mut lens_rec = Episode::new("note:xlensrec", b"a lens's record of the deal", &["*"]);
    lens_rec.index_text = false;
    let mut gone_ep = Episode::new("note:xlensgone", b"xlensgone owner note", &["*"]);
    gone_ep.index_text = false;
    let mut gone_thread = Episode::sourced(
        "slack:CXLENSGONE:1.0",
        b"xlensgonethread the other deals came up",
        &["*"],
    );
    gone_thread.about = vec![
        "deal:xorgalpha".into(),
        "deal:xlensgone".into(),
        "deal:xbobonlyorg".into(),
    ];
    let lens_facts = [
        tagged("deal:xorgalpha", "xorgalpha", &org_ep),
        tagged("deal:xorgalpha", "xlensalpha1 owner", &lens_rec),
        tagged("deal:xbobonlyorg", "xlensbob owner", &bobs),
        tagged("deal:xlensgone", "xlensgone", &gone_ep),
    ];
    // Only a lens's own write carries a lens's tag, whatever another write's actor is named.
    for actor in ["test", "lens:a1@v1"] {
        let refused = store
            .commit(
                &acme,
                actor,
                std::slice::from_ref(&org_ep),
                &lens_facts[..1],
            )
            .await;
        assert!(
            refused
                .as_ref()
                .is_err_and(|e| e.to_string().contains("AmpUp Memory's own")),
            "a lens tag written as {actor}: {refused:?}"
        );
    }
    store
        .commit_lens(
            &acme,
            "a1@v1",
            &[org_ep.clone(), lens_rec.clone(), gone_ep.clone()],
            &lens_facts,
        )
        .await
        .unwrap();
    admin(
        s,
        json!({"op": "set_settings", "org": "acme", "team": "a2", "settings": {"reads": ["org:acme"]}}),
    )
    .await;
    store
        .commit(&acme, "test", std::slice::from_ref(&gone_thread), &[])
        .await
        .unwrap();
    let lens_ids: Vec<memstore::FactId> = lens_facts.iter().map(|f| f.fact_id.clone()).collect();
    // `/search` by the thread's words: its row, then the facts the walk reached from the deals it is about.
    let gone = |bearer: String, sel: &'static str| async move {
        post(
            &format!("{s}/search{sel}"),
            &bearer,
            &json!({"calls": [["xlensgonethread", 20]]}),
        )
        .await
    };
    let t = Instant::now();
    loop {
        let (status, body) = gone(carol.clone(), "?org=acme&team=a1").await;
        assert_eq!(status, 200, "carol reading a1: {body}");
        if body.contains("deal:xlensgone") {
            assert!(
                body.contains("lens-a1"),
                "carol's lens fact without its tag: {body}"
            );
            assert!(
                !body.contains("xlensbob") && !body.contains("xbobonlyorg"),
                "carol read a lens fact of bob's episode: {body}"
            );
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "carol never reads a1's lens through a1: {body}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let (status, body) = search(carol.clone(), "?org=acme&team=a1").await;
    assert_eq!(status, 200, "carol reading a1: {body}");
    assert!(
        !body.contains("xlensbob"),
        "carol read a lens fact of bob's episode: {body}"
    );
    // An agent's search (`search_memory`) answers with the source text that matches, then with the facts linked to
    // what that text is about, less any fact an episode it shows already says: a fact is no row of its own for
    // matching the query's words. So a lens's fact reaches it by that walk alone, and only where the record it
    // cites is no row of the answer: one whose text isn't indexed, as a CRM row's isn't. Such a record of the deal,
    // which everyone in acme may read, with acme's own fact of it and a1's lens's; and a thread about the deal,
    // which the search finds by its words and walks from.
    let mut record = Episode::new("note:xlensrecord", b"xlensrecord kept as a record", &["*"]);
    record.index_text = false;
    let plain = Fact::new("deal:xorgalpha", "owner", "xplainwalk").from_episodes(&[&record]);
    let walked = tagged("deal:xorgalpha", "xlenswalk", &record);
    let mut thread = Episode::sourced(
        "slack:CXLENS:1.0",
        b"xlensthread the deal came up again",
        &["*"],
    );
    thread.about = vec!["deal:xorgalpha".into()];
    store
        .commit(&acme, "test", &[record.clone(), thread], &[plain])
        .await
        .unwrap();
    store
        .commit_lens(
            &acme,
            "a1@v1",
            std::slice::from_ref(&record),
            std::slice::from_ref(&walked),
        )
        .await
        .unwrap();
    let lens_ids: Vec<memstore::FactId> = lens_ids
        .into_iter()
        .chain([walked.fact_id.clone()])
        .collect();
    let linked = json!({"query": "xlensthread deal"});
    let t = Instant::now();
    let text = loop {
        let (_, raw) = mcp_call(
            s,
            "?org=acme&team=a1",
            &carol,
            "search_memory",
            linked.clone(),
        )
        .await;
        let (text, failed) = tool_text(&raw);
        assert!(!failed, "carol's search_memory in a1: {raw}");
        if text.contains("xlensthread the deal came up again") && text.contains("xlenswalk") {
            break text;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "carol never reads a1's lens through a1, by what the thread is about: {raw}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert!(
        text.contains("xplainwalk") && !text.contains("xlensbob"),
        "carol's search_memory in a1, by what the thread is about: {text}"
    );
    // And asked in the words of a lens fact: acme's note of the deal answers, and nothing of bob's does.
    let (_, raw) = mcp_call(
        s,
        "?org=acme&team=a1",
        &carol,
        "search_memory",
        json!({"query": "xlensalpha1 owner"}),
    )
    .await;
    let (text, failed) = tool_text(&raw);
    assert!(
        !failed
            && text.contains("xorgalpha owner note")
            && !text.contains("xlensbob")
            && !text.contains("xbobonlyorg"),
        "carol's search_memory in a1: {raw}"
    );
    // carol, a member of a1, reading acme itself: a1's lens facts too, still none of an episode she can't read.
    let (status, body) = gone(carol.clone(), "?org=acme").await;
    assert_eq!(status, 200, "carol reading acme: {body}");
    assert!(
        body.contains("deal:xlensgone")
            && body.contains("lens-a1")
            && !body.contains("xlensbob")
            && !body.contains("xbobonlyorg"),
        "carol reading acme under her team's lens: {body}"
    );
    let (_, raw) = mcp_call(s, "?org=acme", &carol, "search_memory", linked.clone()).await;
    let (text, failed) = tool_text(&raw);
    assert!(
        !failed
            && text.contains("xlenswalk")
            && text.contains("xplainwalk")
            && !text.contains("xlensbob"),
        "carol's search_memory in acme: {raw}"
    );
    for (who, sel, what) in [
        ("bob@acme.com", "?org=acme", "bob reading acme"),
        ("alice@acme.com", "?org=acme", "acme's admin reading acme"),
        (
            "dan@acme.com",
            "?org=acme&team=a2",
            "dan reading acme through a2",
        ),
        (
            "dan@acme.com",
            "?org=acme",
            "dan, of a2, reading acme itself",
        ),
        (
            "carol+work@acme.com",
            "?org=acme",
            "carol+work, in no team, reading acme",
        ),
    ] {
        let (status, body) = search(person(who), sel).await;
        assert_eq!(status, 200, "{what}: {body}");
        assert!(body.contains("xorgalpha"), "{what} lost acme's own: {body}");
        // By the walk: acme's own fact of the deal (`xplainwalk`, of the record), in the same answer as no lens fact.
        let t = Instant::now();
        let walked = loop {
            let (status, walked) = gone(person(who), sel).await;
            assert_eq!(status, 200, "{what}: {walked}");
            if walked.contains("xplainwalk") {
                break walked;
            }
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "{what} never walks to acme's own fact: {walked}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        assert!(
            !walked.contains("deal:xlensgone")
                && !walked.contains("lens-a1")
                && !lens_ids.iter().any(|id| walked.contains(&*id.text())),
            "{what} read a1's lens by the walk: {walked}"
        );
        assert!(
            !body.contains("lens-a1") && !lens_ids.iter().any(|id| body.contains(&*id.text())),
            "{what} read a1's lens: {body}"
        );
        // The same search carol's lens fact came back by: the thread and acme's own fact of the record, as acme's
        // readers read them, and nothing of a1's lens. The query holds none of the lens's words, so no echo passes
        // for one.
        let (_, raw) = mcp_call(s, sel, &person(who), "search_memory", linked.clone()).await;
        let (text, failed) = tool_text(&raw);
        assert!(
            !failed
                && text.contains("xlensthread the deal came up again")
                && text.contains("xplainwalk"),
            "{what}, search_memory, lost acme's own: {raw}"
        );
        assert!(
            !raw.contains("xlenswalk")
                && !raw.contains("xlensalpha1")
                && !raw.contains("xlensbob")
                && !raw.contains("lens-a1")
                && !lens_ids.iter().any(|id| raw.contains(&*id.text())),
            "{what}, search_memory, read a1's lens: {raw}"
        );
        let (_, raw) = mcp_call(
            s,
            sel,
            &person(who),
            "search_memory",
            json!({"query": "xlensalpha1 owner"}),
        )
        .await;
        assert!(
            !raw.contains("owner: xlensalpha1")
                && !raw.contains("lens-a1")
                && !lens_ids.iter().any(|id| raw.contains(&*id.text())),
            "{what}, search_memory: {raw}"
        );
        checked += 1;
    }
    // Two teams' lenses beside each other: a2's lens (`lens-a2`) writes into acme too. Each team's readers read
    // their own team's lens and never the other's, signed in or through a key (a member's personal key, a team's
    // own); acme's readers in neither team read neither.
    let mut a2_fact =
        Fact::new("deal:xorgalpha", "owner", "xlensalpha2 owner").from_episodes(&[&lens_rec]);
    a2_fact.tags = ["lens-a2".into()].into();
    store
        .commit_lens(
            &acme,
            "a2@v1",
            std::slice::from_ref(&lens_rec),
            std::slice::from_ref(&a2_fact),
        )
        .await
        .unwrap();
    let dan = person("dan@acme.com");
    let carol_key = callers
        .iter()
        .find(|c| c.name == "a1 member's personal key")
        .unwrap()
        .bearer
        .clone();
    let t = Instant::now();
    loop {
        let (status, body) = search(dan.clone(), "?org=acme&team=a2").await;
        assert_eq!(status, 200, "dan reading a2: {body}");
        if body.contains("xlensalpha2") {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "dan never reads a2's lens through a2: {body}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    for (bearer, sel, mine, others, what) in [
        (
            dan.clone(),
            "?org=acme&team=a2",
            Some("xlensalpha2"),
            "xlensalpha1",
            "dan through a2",
        ),
        (
            dan.clone(),
            "?org=acme",
            Some("xlensalpha2"),
            "xlensalpha1",
            "dan reading acme",
        ),
        (
            carol.clone(),
            "?org=acme&team=a1",
            Some("xlensalpha1"),
            "xlensalpha2",
            "carol through a1",
        ),
        (
            carol.clone(),
            "?org=acme",
            Some("xlensalpha1"),
            "xlensalpha2",
            "carol reading acme",
        ),
        (
            carol_key.clone(),
            "?org=acme&team=a1",
            Some("xlensalpha1"),
            "xlensalpha2",
            "carol's key through a1",
        ),
        (
            carol_key.clone(),
            "?org=acme",
            Some("xlensalpha1"),
            "xlensalpha2",
            "carol's key reading acme",
        ),
        (
            key.bearer.clone(),
            "?org=acme&team=a1",
            Some("xlensalpha1"),
            "xlensalpha2",
            "a1's key",
        ),
        (
            person("bob@acme.com"),
            "?org=acme",
            None,
            "xlensalpha",
            "bob reading acme",
        ),
        (
            alice.clone(),
            "?org=acme",
            None,
            "xlensalpha",
            "acme's admin reading acme",
        ),
    ] {
        let (status, body) = search(bearer, sel).await;
        assert_eq!(status, 200, "{what}: {body}");
        assert!(
            mine.is_none_or(|m| body.contains(m)) && !body.contains(others),
            "{what}, of two teams' lenses: {body}"
        );
        checked += 1;
    }
    // A member of both teams, reading acme itself, reads both lenses; out of a1 again, a1's no more.
    let in_a1 =
        |op: &str| json!({"op": op, "org": "acme", "team": "a1", "users": ["dan@acme.com"]});
    for (op, both) in [("add_to_team", true), ("remove_from_team", false)] {
        admin(s, in_a1(op)).await;
        let t = Instant::now();
        loop {
            let (status, body) = search(dan.clone(), "?org=acme").await;
            assert_eq!(status, 200, "dan reading acme after {op}: {body}");
            if body.contains("xlensalpha1") == both {
                assert!(
                    body.contains("xlensalpha2") && !body.contains("xlensbob"),
                    "dan after {op}: {body}"
                );
                break;
            }
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "dan's lenses never followed {op}: {body}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        checked += 1;
    }
    // A group of acme's own provider mapped to a1 makes its people a1's, lens included, for as long as the provider
    // says so and the group is mapped: bob (a member, in no team) and gil (no member at all), only through acme's
    // provider, only with the group, and only a1's lens.
    let acme_idp = start_idp().await;
    admin(
        s,
        json!({"op": "set_provider", "org": "acme", "provider": {"kind": "oidc", "issuer": acme_idp,
               "client_ids": ["acme-cli"], "groups_claim": "groups"}}),
    )
    .await;
    admin(
        s,
        json!({"op": "map_group", "org": "acme", "group": "eng", "team": "a1"}),
    )
    .await;
    let grouped = |iss: &str, aud: &str, user: &str, groups: &[&str]| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        header.kid = Some("k1".into());
        jsonwebtoken::encode(
            &header,
            &json!({"iss": iss, "aud": aud, "sub": format!("sub-{user}"), "email": user, "groups": groups,
                    "email_verified": true, "iat": now, "exp": now + 3600}),
            &jsonwebtoken::EncodingKey::from_rsa_pem(include_bytes!("../fixtures/idp_key.pem"))
                .unwrap(),
        )
        .unwrap()
    };
    let by_group = |user: &str| grouped(&acme_idp, "acme-cli", user, &["eng"]);
    // The server's own provider, as a token of it names it.
    let issuer = {
        use base64::Engine;
        let token = person("bob@acme.com");
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(token.split('.').nth(1).unwrap())
            .unwrap();
        serde_json::from_slice::<Value>(&claims).unwrap()["iss"]
            .as_str()
            .unwrap()
            .to_string()
    };
    for user in ["bob@acme.com", "gil@acme.com"] {
        let t = Instant::now();
        loop {
            let (status, body) = search(by_group(user), "?org=acme").await;
            if status == 200 && body.contains("xlensalpha1") {
                assert!(
                    !body.contains("xlensalpha2")
                        && (user.starts_with("bob") || !body.contains("xlensbob")),
                    "{user}, in a1 by a group, reading acme: {body}"
                );
                break;
            }
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "{user} never read a1's lens by their group: {status} {body}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let (status, body) = search(by_group(user), "?org=acme&team=a1").await;
        assert!(
            status == 200 && body.contains("xlensalpha1") && !body.contains("xlensalpha2"),
            "{user}, in a1 by a group, reading a1: {status} {body}"
        );
        let (status, body) = search(by_group(user), "?org=acme&team=a2").await;
        assert_eq!(status, 403, "{user}'s group opened a2: {body}");
        checked += 3;
    }
    // Without the group, with another, or with the group in a token of the server's own provider: no lens, no a1.
    for (bearer, what) in [
        (
            grouped(&acme_idp, "acme-cli", "bob@acme.com", &[]),
            "no group",
        ),
        (
            grouped(&acme_idp, "acme-cli", "bob@acme.com", &["ops"]),
            "another group",
        ),
        (
            grouped(&issuer, CLIENT_ID, "bob@acme.com", &["eng"]),
            "the group said by the server's own provider",
        ),
    ] {
        let (status, body) = search(bearer.clone(), "?org=acme").await;
        assert!(
            status == 200 && !body.contains("xlensalpha"),
            "bob with {what}, reading acme: {status} {body}"
        );
        let (status, body) = search(bearer, "?org=acme&team=a1").await;
        assert_eq!(status, 403, "bob with {what} opened a1: {body}");
        checked += 2;
    }
    let (status, body) = search(
        grouped(&acme_idp, "acme-cli", "gil@acme.com", &[]),
        "?org=acme",
    )
    .await;
    assert!(
        status >= 400 && !body.contains("xlensalpha"),
        "gil, no member and in no group, read acme: {status} {body}"
    );
    // Unmapped, the group gives nothing.
    admin(
        s,
        json!({"op": "unmap_group", "org": "acme", "group": "eng", "team": "a1"}),
    )
    .await;
    let t = Instant::now();
    loop {
        let (status, body) = search(by_group("bob@acme.com"), "?org=acme").await;
        assert_eq!(status, 200, "bob reading acme: {body}");
        if !body.contains("xlensalpha1") {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "bob still reads a1's lens by an unmapped group: {body}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let (status, body) = search(by_group("bob@acme.com"), "?org=acme&team=a1").await;
    assert_eq!(status, 403, "bob opened a1 by an unmapped group: {body}");
    let (status, body) = search(by_group("gil@acme.com"), "?org=acme").await;
    assert!(
        status >= 400 && !body.contains("xlensalpha"),
        "gil read acme by an unmapped group: {status} {body}"
    );
    checked += 4;
    store
        .retract_fact_ids(&acme, "test", std::slice::from_ref(&a2_fact.fact_id))
        .await
        .unwrap();
    // A team's lenses are set by who may set its settings, on a team, each lens with an id of its own.
    let lens = |id: &str| json!({"id": id, "name": "Calls", "connector": "calls"});
    let lenses = |schema: &str, version: u64, ids: &[&str]| json!({"lenses": {"schema": schema, "version": version, "lenses": ids.iter().map(|i| lens(i)).collect::<Vec<_>>()}});
    for (bearer, change, want, what) in [
        (
            carol.as_str(),
            team_set(lenses("sales", 7, &["calls"])),
            403,
            "a plain member",
        ),
        (
            ADMIN_KEY,
            set(lenses("sales", 7, &["calls"])),
            400,
            "on the org",
        ),
        (
            ADMIN_KEY,
            team_set(lenses("sales", 7, &["calls", "calls"])),
            400,
            "one id twice",
        ),
        (
            ADMIN_KEY,
            team_set(lenses("sales", 7, &["a lens"])),
            400,
            "an id with a space",
        ),
        (
            ADMIN_KEY,
            team_set(lenses("sales v7", 7, &["calls"])),
            400,
            "a schema that is no name",
        ),
        // Lenses that could never run are refused when set, not left to fail each round.
        (
            ADMIN_KEY,
            team_set(
                json!({"lenses": {"schema": "sales", "version": 7, "lenses": [{"id": "calls", "name": "Calls", "connector": "gong"}]}}),
            ),
            400,
            "a connector no lens reads",
        ),
        (
            ADMIN_KEY,
            team_set(lenses("sales", 99, &["calls"])),
            400,
            "a version its schema never had",
        ),
        (
            ADMIN_KEY,
            team_set(lenses("engineering", 1, &["calls"])),
            400,
            "a schema that extracts nothing",
        ),
        (
            ADMIN_KEY,
            team_set(lenses("nope", 1, &["calls"])),
            400,
            "a schema that is no built-in",
        ),
    ] {
        let (status, body) = post(&format!("{s}/admin"), bearer, &change).await;
        assert_eq!(status, want, "a1's lenses set {what}: {body}");
        checked += 1;
    }
    assert!(
        memstore::people::directory::Directory::fresh(store)
            .await
            .unwrap()
            .orgs["acme"]
            .team_settings
            .get("a1")
            .is_none_or(|t| t.lenses.is_none()),
        "a refused change set a1's lenses"
    );
    // A team's lens facts are in its org: lenses are taken only for a team that reads its org, which a team with
    // lenses keeps reading. a1 reads acme here; a2 does not once its reads are unset.
    let none = lenses("sales", 7, &[]);
    for (team, settings, want, what) in [
        (
            "a1",
            lenses("sales", 7, &["calls"]),
            200,
            "lenses on a team that reads its org",
        ),
        (
            "a1",
            json!({"reads": []}),
            400,
            "its org taken from a team with lenses",
        ),
        (
            "a1",
            json!({"reads": ["team:acme/a2"]}),
            400,
            "another scope in place of its org",
        ),
        (
            "a1",
            json!({"lenses": {"schema": "sales", "lenses": [lens("calls")]}}),
            200,
            "lenses with no version",
        ),
        (
            "a1",
            lenses("personal", 2, &["calls"]),
            200,
            "an earlier version of a schema",
        ),
        (
            "a1",
            json!({"lenses": {"schema": "personal", "lenses": [lens("calls")]}}),
            200,
            "saved again with no version",
        ),
        ("a1", none.clone(), 200, "its lenses emptied"),
        ("a2", json!({"reads": []}), 200, "a2's reads unset"),
        (
            "a2",
            lenses("sales", 7, &["calls"]),
            400,
            "lenses on a team that doesn't read its org",
        ),
        (
            "a2",
            json!({"reads": ["org:acme"], "lenses": lenses("sales", 7, &["calls"])["lenses"]}),
            200,
            "lenses with the org read, in one change",
        ),
        (
            "a2",
            json!({"reads": [], "lenses": none["lenses"]}),
            200,
            "both taken back in one change",
        ),
        (
            "a2",
            json!({"reads": ["org:acme"]}),
            200,
            "a2 reading its org again",
        ),
    ] {
        let (status, body) = post(
            &format!("{s}/admin"),
            ADMIN_KEY,
            &json!({"op": "set_settings", "org": "acme", "team": team, "settings": settings}),
        )
        .await;
        assert_eq!(status, want, "{what}: {body}");
        if want == 400 {
            assert!(
                body.contains("lenses"),
                "{what}, refused for another reason: {body}"
            );
        }
        // Left out, the version is the one the built-in ships at for a team's first lenses, and after that the one
        // they hold: saving them again never moves their read key.
        let pinned = match what {
            "lenses with no version" => memstore::people::directory::lens_schemas()
                .into_iter()
                .find(|(n, _)| *n == "sales")
                .map(|(_, v)| v),
            "saved again with no version" => Some(2),
            _ => None,
        };
        if let Some(want) = pinned {
            let dir = memstore::people::directory::Directory::fresh(store)
                .await
                .unwrap();
            let set = dir.orgs["acme"].team_settings["a1"].lenses.clone().unwrap();
            assert_eq!(set.version, want, "{what}: a1's lenses are {set:?}");
        }
        checked += 1;
    }
    let dir = memstore::people::directory::Directory::fresh(store)
        .await
        .unwrap();
    for team in ["a1", "a2"] {
        let t = &dir.orgs["acme"].team_settings[team];
        assert!(
            t.lenses.as_ref().is_none_or(|l| l.lenses.is_empty())
                && t.reads.as_deref() == Some(&["org:acme".to_string()][..]),
            "{team}'s lenses and reads after the changes: {t:?}"
        );
    }
    // A caller's write never carries a lens's tag.
    let org_ep_id = before
        .episodes
        .iter()
        .find(|(_, _, tag)| tag == "xorgalpha")
        .map(|(id, _, _)| id.clone())
        .unwrap();
    let (status, body) = post(
        &format!("{s}/facts?org=acme"),
        &alice,
        &json!({"facts": [{"entity": "owner:xorgalpha", "predicate": "owner", "value": "xorgalpha", "tags": ["lens-a1"],
                           "quote": "xorgalpha owner note", "source_episodes": [org_ep_id]}]}),
    )
    .await;
    assert!(
        status >= 400 && body.contains("AmpUp Memory's own"),
        "alice wrote a lens tag through /facts: {status} {body}"
    );
    // A lens fact goes with its org episode: acme's admin retracting the episode's source in acme takes it from a1's
    // readers too.
    let (status, body) = post(
        &format!("{s}/retract?org=acme"),
        &alice,
        &json!({"source": "note:xlensgone"}),
    )
    .await;
    assert_eq!(
        status, 200,
        "alice retracting note:xlensgone in acme: {body}"
    );
    let t = Instant::now();
    loop {
        let (status, body) = gone(carol.clone(), "?org=acme&team=a1").await;
        assert_eq!(status, 200, "carol reading a1: {body}");
        // In one answer: the walk ran (a1's other lens fact, of the same thread's deals) and the gone one isn't there.
        if body.contains("xlensalpha1") && !body.contains("deal:xlensgone") {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "carol still reads a lens fact of a retracted episode: {body}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    admin(
        s,
        json!({"op": "set_settings", "org": "acme", "team": "a2", "settings": {"reads": []}}),
    )
    .await;
    store
        .retract_fact_ids(&acme, "test", &lens_ids)
        .await
        .unwrap();
    checked += 4;
    // Bob's episode goes again, so the reads below see acme's memory as seeded.
    store
        .erase_episodes(&acme, [bobs.episode_id.clone()].into())
        .await
        .unwrap();
    // Dan, in a2 only, still doesn't open a1: reading the org opens a team to no one new.
    let (status, body) = search(person("dan@acme.com"), "?org=acme&team=a1").await;
    assert_eq!(status, 403, "dan opened a1 through its reads: {body}");
    checked += 3;
    let (status, body) = post(
        &format!("{s}/admin"),
        &alice,
        &team_set(json!({"reads": []})),
    )
    .await;
    assert_eq!(status, 200, "alice unsetting a1's reads: {body}");
    let t = Instant::now();
    loop {
        let (status, body) = search(carol.clone(), "?org=acme&team=a1").await;
        assert_eq!(status, 200, "carol reading a1: {body}");
        if !body.contains("xorgalpha") {
            assert!(body.contains("xteamalpha1"), "carol lost a1's own: {body}");
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "carol still reads acme through a1 once unset: {body}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    checked += 1;
    assert!(
        memstore::people::directory::Directory::fresh(store)
            .await
            .unwrap()
            .reads(&Scope::team("acme", "a1").unwrap())
            .is_empty()
    );

    // An episode both acme and a1 hold (the same id), and one source each holds a version of: each found once.
    let mut tags = Tags {
        memory: before.memory.clone(),
        episode_only: before.episode_only.clone(),
        profile: before.profile.clone(),
        episodes: before.episodes.clone(),
    };
    let twice = Episode::new("note:shared", b"xdupsame owner note", &["*"]);
    for (scope, version) in [("org:acme", "one"), ("team:acme/a1", "two")] {
        let sc = Scope::parse(scope).unwrap();
        let f = Fact::new("deal:xdupsame", "owner", "xdupsame").from_episodes(&[&twice]);
        store
            .commit(&sc, "test", std::slice::from_ref(&twice), &[f])
            .await
            .unwrap();
        let ep = Episode::new(
            "note:versioned",
            format!("xdupsource owner note, version {version}").as_bytes(),
            &["*"],
        );
        let f = Fact::new("deal:xdupsource", "owner", "xdupsource").from_episodes(&[&ep]);
        tags.episodes
            .push((ep.episode_id.clone(), scope.into(), "xdupsource".into()));
        store.commit(&sc, "test", &[ep], &[f]).await.unwrap();
        tags.memory
            .entry(scope.into())
            .or_default()
            .extend(["xdupsame".to_string(), "xdupsource".to_string()]);
    }
    tags.episodes.push((
        twice.episode_id.clone(),
        "org:acme".into(),
        "xdupsame".into(),
    ));

    admin(s, set(json!({"reads": ["team:acme/a1"]}))).await;
    let (_, body) = post(
        &format!("{s}/admin"),
        ADMIN_KEY,
        &json!({"op": "show", "org": "acme"}),
    )
    .await;
    assert!(body.contains("team:acme/a1"), "{body}");
    let acme = Scope::org("acme").unwrap();
    let a1 = Scope::team("acme", "a1").unwrap();
    // What a caller reads on the routes that search across scopes: their scope's, and a1's too through acme.
    let reads = |scope: &Scope| -> Vec<Scope> {
        match *scope == acme {
            true => vec![acme.clone(), a1.clone()],
            false => vec![scope.clone()],
        }
    };
    // The server reads a snapshot up to ~1 s old: wait until a1's new memory reaches acme's reader key.
    let a_reader = &callers
        .iter()
        .find(|c| c.name == "acme reader key")
        .unwrap()
        .bearer;
    let t = Instant::now();
    loop {
        let (_, body) = post(
            &format!("{s}/search"),
            a_reader,
            &json!({"calls": [["owner", 50]]}),
        )
        .await;
        if body.contains("xteamalpha1") && body.contains("xdupsource") {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "a1 never showed: {body}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // The search above can pass on one scope's xdupsource alone: a request pins the scopes it also reads (a1)
    // fresh, while its own scope's snapshot (acme's) may lag a second behind. Wait for both versions' episodes.
    let dups: Vec<(String, &str)> = tags
        .episodes
        .iter()
        .filter(|(_, _, tag)| tag == "xdupsource")
        .map(|(id, home, _)| {
            let v = if home == "org:acme" {
                "version one"
            } else {
                "version two"
            };
            (id.clone(), v)
        })
        .collect();
    assert_eq!(dups.len(), 2);
    loop {
        let mut seen = 0;
        for (id, version) in &dups {
            let (_, raw) =
                mcp_call(s, "", a_reader, "get_episode", json!({"episode_id": id})).await;
            seen += usize::from(tool_text(&raw).0.contains(version));
        }
        if seen == dups.len() {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "acme's and a1's xdupsource episodes never both showed"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Neither wait above needs a1's own facts: acme's xdupsource answers the search, and `get_episode` reads the
    // episodes, a table refreshed apart from the facts'. Wait until a1 read alone finds both of its new facts.
    let a1_reader = &callers
        .iter()
        .find(|c| c.name == "a1 reader key")
        .unwrap()
        .bearer;
    loop {
        let (_, body) = post(
            &format!("{s}/search"),
            a1_reader,
            &json!({"calls": [["owner", 50]]}),
        )
        .await;
        if body.contains("xdupsame") && body.contains("xdupsource") {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "a1's own facts never showed: {body}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let entity_ids: Vec<String> = tags
        .memory
        .values()
        .flatten()
        .filter(|t| !tags.episode_only.contains(t))
        .map(|t| format!("deal:{t}"))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let all_ids: Vec<Value> = tags.episodes.iter().map(|(id, _, _)| json!([id])).collect();
    let (tags, entity_ids, all_ids, reads) = (&tags, &entity_ids, &all_ids, &reads);
    let runs = callers
        .iter()
        .flat_map(|c| selections.iter().map(move |&sel| (c, sel)));
    checked += futures::stream::iter(runs)
        .map(|(c, (org, team))| async move {
            let mut checked = 0;
            let ingest = matches!(c.kind, Kind::Key { ingest: true, .. });
            let mut q: Vec<String> = vec![];
            if let Some(o) = org {
                q.push(format!("org={o}"));
            }
            if let Some(t) = team {
                q.push(format!("team={t}"));
            }
            let sel = match q.is_empty() {
                true => String::new(),
                false => format!("?{}", q.join("&")),
            };
            // A person of acme's not in a1 opens a1 too while acme reads it, read only (`resolve_reading`).
            let scope = entitled(&c.kind, org, team).ok().or_else(|| through_reads(&c.kind, org, team));
            // As in the first sweep: a person in several orgs or none, naming none, gets the lobby.
            let lobby = scope.is_none()
                && org.is_none()
                && team.is_none()
                && matches!(&c.kind, Kind::Person(o) if o.len() != 1);
            // What a caller entitled to `scope` reads, may not see, and must see (facts, then memory).
            let view = |scope: Option<&Scope>| {
                let read: Vec<Scope> = scope.iter().filter(|_| !ingest).flat_map(|s| reads(s)).collect();
                let mine: Vec<String> = read
                    .iter()
                    .flat_map(|s| tags.of(s))
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect();
                let mut foreign: Vec<String> = tags
                    .all()
                    .into_iter()
                    .filter(|t| !mine.contains(t))
                    .collect();
                if !is_carol(c) {
                    foreign.push(PRIVATE.to_string());
                    foreign.push(SESSION.to_string());
                    foreign.push(TRACE.to_string());
                }
                if !is_acme_admin(c) {
                    foreign.push(IMPORTED.to_string());
                }
                let mine_facts: Vec<String> = mine
                    .iter()
                    .filter(|t| !t.starts_with("xprof") && !tags.episode_only.contains(t))
                    .cloned()
                    .collect();
                let mine_memory: Vec<String> = mine
                    .iter()
                    .filter(|t| !t.starts_with("xprof"))
                    .cloned()
                    .collect();
                (read, foreign, mine_facts, mine_memory)
            };
            let (read, foreign, mine_facts, _) = view(scope.as_ref());
            let fans = read.len() > 1;
            let what = |path: &str| format!("{} {path}{sel} (acme reads a1)", c.name);
            for (path, body, want) in [
                (
                    "/search",
                    json!({"calls": [["owner", 50, -1, 400]]}),
                    Want::Facts,
                ),
                ("/episode", json!({"calls": all_ids}), Want::Memory),
            ] {
                // Where the operator's key selects an org, these only read: it reads there as the org's admins do.
                let key = operator_key_reads(&c.kind, org, team, path);
                let (read, foreign, mine_facts, mine_memory) = view(key.as_ref().or(scope.as_ref()));
                let want = match want {
                    Want::Facts => &mine_facts,
                    Want::Memory => &mine_memory,
                    Want::Nothing => &vec![],
                };
                let fans = read.len() > 1;
                let (status, answer) = post(&format!("{s}{path}{sel}"), &c.bearer, &body).await;
                assert_clean(&what(path), &answer, &foreign, &[]);
                assert_eq!(
                    status,
                    if read.is_empty() { 403 } else { 200 },
                    "{}: {answer}",
                    what(path)
                );
                assert_sees(&what(path), &answer, want);
                if path == "/search" && status == 200 {
                    // The answer's rows: what it names, the source text that matches, and the facts the walk reached.
                    let found = serde_json::from_str::<Value>(&answer).unwrap()["replies"][0].clone();
                    let hits: Vec<Value> = ["named", "passages", "hits"]
                        .iter()
                        .flat_map(|k| found[*k].as_array().cloned().unwrap_or_default())
                        .collect();
                    assert!(!hits.is_empty(), "{}: {answer}", what(path));
                    // A fact's value is its tag; a note's text, and a note's fact, hold the note, its tag first.
                    let tag_of = |h: &Value| -> String {
                        h["value"]
                            .as_str()
                            .or(h["text"].as_str())
                            .unwrap_or_default()
                            .split_whitespace()
                            .next()
                            .unwrap_or_default()
                            .to_string()
                    };
                    // Each row names its scope when more than one is read, and only then: as before.
                    for h in &hits {
                        let tag = tag_of(h);
                        let tag = tag.as_str();
                        let mut home = tags
                            .memory
                            .iter()
                            .filter(|(_, t)| t.iter().any(|t| t == tag))
                            .map(|(s, _)| s.clone())
                            .chain(
                                tags.episodes
                                    .iter()
                                    .filter(|(id, _, _)| h["episode_id"] == *id)
                                    .map(|(_, s, _)| s.to_string()),
                            )
                            .collect::<Vec<_>>();
                        // Carol's own note, found by her alone (`assert_clean` above): where she wrote it.
                        if tag == PRIVATE {
                            home.push("team:acme/a1".to_string());
                        }
                        // The trace the org's ingest key sent for her: in the org's memory.
                        if tag == TRACE {
                            home.push("org:acme".to_string());
                        }
                        match fans {
                            // A row whose home the seed doesn't record (a trace's, a session's) names one all the same.
                            true if home.is_empty() => {
                                assert!(h.get("scope").is_some(), "{}: {h}", what(path))
                            }
                            true => assert!(
                                home.contains(&h["scope"].as_str().unwrap_or_default().to_string()),
                                "{}: {h} names {home:?}",
                                what(path)
                            ),
                            false => assert!(h.get("scope").is_none(), "{}: {h}", what(path)),
                        }
                    }
                    // What acme and a1 both hold is found once.
                    for dup in ["xdupsame", "xdupsource"] {
                        let n = hits.iter().filter(|h| tag_of(h) == dup).count();
                        let held = mine_facts.iter().any(|t| t == dup);
                        assert_eq!(n, usize::from(held), "{} {dup}: {answer}", what(path));
                    }
                }
                checked += 1;
            }
            let mut tools = vec![
                (
                    "search_memory",
                    json!({"query": "owner", "k": 50}),
                    mine_facts.clone(),
                ),
                (
                    "search_memory",
                    json!({"query": "owner", "k": 50, "format": "json"}),
                    mine_facts.clone(),
                ),
                // What arrived, counted in every scope read: never another scope's, nor another person's own note.
                (
                    "search_memory",
                    json!({"query": "zzunrelated", "start_date": "2000-01-01", "end_date": "2100-01-01"}),
                    vec![],
                ),
                (
                    "search_memory",
                    json!({"query": "zzunrelated", "start_date": "2000-01-01", "end_date": "2100-01-01",
                           "format": "json"}),
                    vec![],
                ),
            ];
            for e in entity_ids {
                let tag = e.trim_start_matches("deal:").to_string();
                let want = match mine_facts.contains(&tag) {
                    true => vec![tag],
                    false => vec![],
                };
                tools.push(("get_episode", json!({"episode_id": e}), want.clone()));
                tools.push(("get_episode", json!({"document": e}), want));
            }
            for (id, home, tag) in &tags.episodes {
                let want = match read.iter().any(|s| &s.to_string() == home) {
                    true => vec![tag.clone()],
                    false => vec![],
                };
                tools.push(("get_episode", json!({"episode_id": id}), want));
            }
            for (tool, args, want) in tools {
                let (status, raw) = mcp_call(s, &sel, &c.bearer, tool, args.clone()).await;
                let w = what(&format!("/mcp {tool} {args}"));
                let asked: Vec<String> = ["episode_id", "document"]
                    .iter()
                    .filter_map(|k| args[*k].as_str().map(String::from))
                    .filter(|a| a.starts_with("deal:"))
                    .collect();
                assert_clean(&w, &raw, &foreign, &asked);
                match (&scope, ingest) {
                    (None, _) if lobby => {
                        assert_eq!(status, 200, "{w}: {raw}");
                        let (text, failed) = tool_text(&raw);
                        assert!(failed && text.starts_with("no tool"), "{w}: {raw}");
                    }
                    (None, _) => assert_eq!(status, 403, "{w}: {raw}"),
                    (Some(_), true) => assert!(tool_text(&raw).1, "{w}: {raw}"),
                    (Some(_), false) => {
                        assert_eq!(status, 200, "{w}: {raw}");
                        let (text, _) = tool_text(&raw);
                        assert_sees(&w, &text, &want);
                        // A result from a1 says so in acme's answer; no answer of a scope read alone names a scope.
                        if tool == "search_memory" && args["format"].is_null() && args["start_date"].is_null() {
                            assert_eq!(text.contains("in team:acme/a1"), fans, "{w}: {text}");
                        }
                    }
                }
                checked += 1;
            }
            checked
        })
        .buffer_unordered(8)
        .collect::<Vec<usize>>()
        .await
        .into_iter()
        .sum::<usize>();

    // Opened through acme's reads, a1 only reads: bob, signed in, reads its memory there and writes none, and a key
    // of acme's (which reads the scope it is for) doesn't open it at all.
    let bob = person("bob@acme.com");
    let (status, body) = post(
        &format!("{s}/search?org=acme&team=a1"),
        &bob,
        &json!({"calls": [["owner", 50]]}),
    )
    .await;
    assert_eq!(status, 200, "bob reading a1 through acme's reads: {body}");
    assert!(body.contains("xteamalpha1"), "bob reading a1: {body}");
    for (path, write) in [
        (
            "/remember",
            json!({"source": "note", "body": "xbobwrote into a1"}),
        ),
        (
            "/facts",
            json!({"facts": [{"entity": "deal:x", "predicate": "owner", "value": "x", "quote": "xbobwrote into a1 here", "source_episodes": ["e"]}]}),
        ),
    ] {
        let (status, body) = post(&format!("{s}{path}?org=acme&team=a1"), &bob, &write).await;
        assert_eq!(status, 403, "bob wrote into a1 through {path}: {body}");
        checked += 1;
    }
    let (status, body) = post(
        &format!("{s}/search?org=acme&team=a1"),
        a_reader,
        &json!({"calls": [["owner", 50]]}),
    )
    .await;
    assert_eq!(status, 403, "acme's reader key opened a1: {body}");
    checked += 2;

    // Unset, acme reads itself alone again, and a1 is its members' alone.
    admin(s, set(json!({"reads": []}))).await;
    let t = Instant::now();
    loop {
        let (status, body) = post(
            &format!("{s}/search?org=acme&team=a1"),
            &bob,
            &json!({"calls": [["owner", 50]]}),
        )
        .await;
        if status == 403 {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "bob still reads a1 once acme no longer does: {status} {body}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let (_, body) = post(
        &format!("{s}/search"),
        a_reader,
        &json!({"calls": [["owner", 50]]}),
    )
    .await;
    assert!(
        body.contains("xorgalpha") && !body.contains("xteamalpha1"),
        "{body}"
    );
    checked + 1
}

/// Asking to join an org (`memstore join` as someone the org doesn't hold) is recorded and grants nothing:
/// the person reads nothing of the org until an admin lets them in. Only the org's admins answer (a member
/// can't invite or decline), and the approval link is the server's sealed token, which a request can't forge.
#[tokio::test(flavor = "multi_thread")]
async fn asking_to_join_grants_nothing_until_an_admin_approves() {
    let issuer = start_idp().await;
    // A second stand-in: the platform's Auth0 tenant, whose sign-ins name no Organization.
    let tenant = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        )
        .with_auth0(
            Auth0::discover(
                &tenant,
                vec![CLIENT_ID.into()],
                vec![],
                Some("org_ops".into()),
                true,
            )
            .await
            .unwrap(),
        )
        .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog),
            index_base: Some(store.index_base().to_string()),
            token_auth: Some(auth),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while CLIENT.get(s).send().await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    admin(
        s,
        json!({"op": "create_org", "org": "acme", "admin": "ann@acme.com"}),
    )
    .await;
    admin(
        s,
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}]}),
    )
    .await;
    seed(&store, &Scope::org("acme").unwrap(), "xacmeonly").await;
    let (ann, bob, sam) = (
        id_token(&issuer, "ann@acme.com"),
        id_token(&issuer, "bob@acme.com"),
        id_token(&issuer, "sam@x.com"),
    );
    let me = async |t: &str| -> Value {
        let (status, body) = get(&format!("{s}/me"), t).await;
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    };
    let reads_acme = async |t: &str| -> bool {
        let (status, body) = mcp_call(
            s,
            "?org=acme",
            t,
            "search_memory",
            json!({"query": "xacmeonly"}),
        )
        .await;
        assert!(status == 200 || status == 403, "{status}: {body}");
        status == 200
    };
    let changes = async |t: &str, c: Value| -> (u16, Value) {
        let (status, body) = post(&format!("{s}/admin"), t, &c).await;
        (status, serde_json::from_str(&body).unwrap_or(Value::Null))
    };
    let request = json!({"op": "request_join", "org": "acme"});

    // Sam asks. Recorded once; asking again writes nothing more; still not a member, reading nothing.
    assert!(!reads_acme(&sam).await, "a stranger read acme");
    let (status, b) = changes(&sam, request.clone()).await;
    assert_eq!(status, 200, "{b}");
    assert_eq!(b["changes"], json!(["sam@x.com asked to join acme"]));
    let (status, b) = changes(&sam, request.clone()).await;
    assert_eq!(status, 200, "{b}");
    assert_eq!(b["changes"], json!([]), "asked twice: nothing more");
    let v = me(&sam).await;
    assert_eq!(
        v["memberships"],
        json!({}),
        "a request is no membership: {v}"
    );
    assert_eq!(v["pending"], json!(["acme"]), "{v}");
    assert!(
        !reads_acme(&sam).await,
        "asking to join let the stranger read acme"
    );
    let (status, b) = changes(&sam, json!({"op": "show", "org": "acme"})).await;
    assert_eq!(status, 403, "the stranger sees the org: {b}");
    // A service key asks for nobody; a member asks for nothing (they're in).
    let (status, b) = changes(ADMIN_KEY, request.clone()).await;
    assert_eq!(status, 403, "{b}");
    let (status, b) = changes(&bob, request.clone()).await;
    assert_eq!(status, 403, "{b}");

    // The admin sees who waits; a member can't answer; the stranger can't answer for themselves.
    let (status, b) = changes(&ann, json!({"op": "show", "org": "acme"})).await;
    assert_eq!(status, 200, "{b}");
    assert!(b["view"]["pending"]["sam@x.com"].is_number(), "{b}");
    let decline = json!({"op": "decline", "org": "acme", "user": "sam@x.com"});
    let invite = json!({"op": "invite", "org": "acme", "members": [{"user": "sam@x.com"}]});
    for (who, what) in [
        (&bob, &decline),
        (&bob, &invite),
        (&sam, &invite),
        (&sam, &decline),
    ] {
        let (status, b) = changes(who, what.clone()).await;
        assert_eq!(status, 403, "{what} by a non-admin: {b}");
    }
    assert!(!reads_acme(&sam).await);

    // The approval link is the server's own sealed token: a made-up one, or none, approves nothing, and a
    // GET changes nothing (this server has no secret key, so it made no links; one with a key opens only
    // tokens it sealed).
    for t in ["", "?t=", "?t=not-a-token", "?t=c2VhbGVkOnh4eHh4"] {
        let r = CLIENT
            .get(format!("{s}/join/approve{t}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 400, "GET {t:?}");
        let r = CLIENT
            .post(format!("{s}/join/approve"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(t.trim_start_matches('?').to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 400, "POST {t:?}");
    }
    assert_eq!(
        me(&sam).await["memberships"],
        json!({}),
        "still no membership"
    );
    assert!(!reads_acme(&sam).await);

    // The admin declines: the request is gone, Sam is still out, and asking again the same day is refused
    // (a decline doesn't mail every admin again at once). The admin invites them anyway: in, and reading
    // as a member.
    let (status, b) = changes(&ann, decline.clone()).await;
    assert_eq!(status, 200, "{b}");
    let v = me(&sam).await;
    assert_eq!(v["pending"], json!([]), "{v}");
    assert_eq!(v["memberships"], json!({}), "{v}");
    assert!(!reads_acme(&sam).await);
    let (status, b) = changes(&sam, request.clone()).await;
    assert_eq!(status, 403, "asked again right after a decline: {b}");
    // Asking to join an org that isn't there, or a workspace, gets one answer: no name is confirmed.
    let (s1, b1) = changes(&sam, json!({"op": "request_join", "org": "nosuchorg"})).await;
    admin(s, json!({"op": "create_workspace", "org": "wsx"})).await;
    let (s2, b2) = changes(&sam, json!({"op": "request_join", "org": "wsx"})).await;
    assert_eq!((s1, s2), (403, 403), "{b1} {b2}");
    let same = |b: &Value, o: &str| b["error"].as_str().unwrap_or("").replace(o, "<org>");
    assert_eq!(
        same(&b1, "nosuchorg"),
        same(&b2, "wsx"),
        "a missing org and a workspace answer alike"
    );
    let (status, b) = changes(&ann, invite.clone()).await;
    assert_eq!(status, 200, "{b}");
    let v = me(&sam).await;
    assert_eq!(v["pending"], json!([]), "{v}");
    assert_eq!(v["memberships"]["acme"]["role"], json!("member"), "{v}");
    let t = Instant::now();
    while !reads_acme(&sam).await {
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "approved, still refused"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Through the platform's Auth0 tenant, as themselves (no Organization): the directory says which orgs
    // are theirs. Bob, signed in with Google, is acme's member as the directory lists him. Kim, a stranger
    // with Google, is in nothing, reads nothing, and may ask; an admin's invite lets her in. Through an
    // Organization's enterprise connection with no Organization named, a token proves nothing: the
    // connection asserts whatever email it likes, so even Bob's email reaches nothing and asks nothing.
    let bob_google = tenant_token(&tenant, "bob@acme.com", "google-oauth2|bob");
    let kim_google = tenant_token(&tenant, "kim@x.com", "google-oauth2|kim");
    let bob_saml = tenant_token(&tenant, "bob@acme.com", "samlp|corp|bob");
    // The tenant's own database (a username and password) vouches as Google does.
    let bob_password = tenant_token(&tenant, "bob@acme.com", "auth0|bob");
    let lee_password = tenant_token(&tenant, "lee@x.com", "auth0|lee");
    for (who, t) in [("Google", &bob_google), ("a password", &bob_password)] {
        let v = me(t).await;
        assert_eq!(
            v["memberships"]["acme"]["role"],
            json!("member"),
            "{who}: {v}"
        );
        assert!(
            reads_acme(t).await,
            "a member through the tenant with {who}"
        );
    }
    let v = me(&lee_password).await;
    assert_eq!(v["memberships"], json!({}), "{v}");
    assert!(
        !reads_acme(&lee_password).await,
        "a stranger with a password read acme"
    );
    let (status, b) = changes(&lee_password, request.clone()).await;
    assert_eq!(status, 200, "{b}");
    assert_eq!(b["changes"], json!(["lee@x.com asked to join acme"]));
    assert!(!reads_acme(&lee_password).await, "asking let him in");
    let v = me(&kim_google).await;
    assert_eq!(v["memberships"], json!({}), "{v}");
    assert!(
        !reads_acme(&kim_google).await,
        "a stranger through the tenant read acme"
    );
    let (status, b) = changes(&kim_google, request.clone()).await;
    assert_eq!(status, 200, "{b}");
    assert_eq!(b["changes"], json!(["kim@x.com asked to join acme"]));
    assert!(!reads_acme(&kim_google).await, "asking let her in");
    let v = me(&bob_saml).await;
    assert_eq!(
        v["memberships"],
        json!({}),
        "an enterprise connection's token with no Organization vouched for an email: {v}"
    );
    assert!(!reads_acme(&bob_saml).await);
    let (status, b) = changes(&bob_saml, request.clone()).await;
    assert_eq!(status, 403, "an unvouched email asked to join: {b}");
    let (status, b) = changes(
        &ann,
        json!({"op": "invite", "org": "acme", "members": [{"user": "kim@x.com"}]}),
    )
    .await;
    assert_eq!(status, 200, "{b}");
    let v = me(&kim_google).await;
    assert_eq!(v["memberships"]["acme"]["role"], json!("member"), "{v}");
    assert_eq!(v["pending"], json!([]), "{v}");
    let t = Instant::now();
    while !reads_acme(&kim_google).await {
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "approved through the tenant, still refused"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // A stranger's MCP client that names no org gets the lobby, not a refusal: it reads nothing, and its one
    // tool asks to join, which grants nothing until an admin approves.
    let lin = id_token(&issuer, "lin@x.com");
    let (status, body) =
        mcp_call(s, "", &lin, "search_memory", json!({"query": "xacmeonly"})).await;
    assert_eq!(status, 200, "{body}");
    let (text, is_error) = tool_text(&body);
    assert!(
        is_error && !body.contains("xacmeonly"),
        "the lobby read acme: {body}"
    );
    assert!(text.contains("no org"), "{text}");
    let (status, body) = mcp_call(s, "", &lin, "request_join", json!({"org": "acme"})).await;
    assert_eq!(status, 200, "{body}");
    let (text, is_error) = tool_text(&body);
    assert!(!is_error && text.contains("Asked to join acme"), "{body}");
    let v = me(&lin).await;
    assert_eq!(v["pending"], json!(["acme"]), "{v}");
    assert_eq!(v["memberships"], json!({}), "{v}");
    assert!(
        !reads_acme(&lin).await,
        "asking through the lobby let her in"
    );

    // Where a person belongs, with each org's Auth0 Organization: what the control plane adds them to, so
    // every org they were added to shows where they choose one, however they were added. Told to a sign-in
    // for no org and to one already in another org's Organization, through the tenant's own connections.
    // An enterprise connection's token learns nothing, with an Organization or without, nor does a stranger.
    admin(
        s,
        json!({"op": "create_org", "org": "beta", "admin": "ann@acme.com"}),
    )
    .await;
    for (org, id) in [("acme", "org_acme"), ("beta", "org_beta")] {
        admin(
            s,
            json!({"op": "set_auth0_org", "org": org, "auth0_org": id}),
        )
        .await;
    }
    let acme = json!([{"org": "acme", "auth0_org": "org_acme"}]);
    let in_beta = |user: &str, sub: &str| tenant_token_for(&tenant, user, sub, Some("org_beta"));
    for (who, t) in [
        ("no Organization", bob_google.clone()),
        (
            "beta's Organization",
            in_beta("bob@acme.com", "google-oauth2|bob"),
        ),
        (
            "a password, in beta's",
            in_beta("bob@acme.com", "auth0|bob"),
        ),
    ] {
        let t0 = Instant::now();
        loop {
            let v = me(&t).await;
            if v["auth0_orgs"] == acme {
                break;
            }
            assert!(t0.elapsed() < Duration::from_secs(15), "{who}: {v}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    for (who, t) in [
        ("an enterprise connection", bob_saml.clone()),
        (
            "an enterprise connection, in beta's",
            in_beta("bob@acme.com", "samlp|corp|bob"),
        ),
        (
            "a stranger, in beta's",
            in_beta("zed@x.com", "google-oauth2|zed"),
        ),
    ] {
        let v = me(&t).await;
        assert_eq!(v["auth0_orgs"], json!([]), "{who}: {v}");
    }

    // A password account whose email the tenant never verified: anyone can make one under any email, so
    // it reads nothing on its own. Signed in for no Organization it is refused outright; for an org's
    // Organization it asks that org's admins, and once one approves, that account (and no other) reads
    // that org (and no other). A member can't approve it, nor can it approve itself.
    let unverified = |user: &str, sub: &str, org: Option<&str>| {
        tenant_token_verified(&tenant, user, sub, org, false)
    };
    let (status, body) = get(
        &format!("{s}/me"),
        &unverified("bob@acme.com", "auth0|rob", None),
    )
    .await;
    assert_eq!(
        status, 401,
        "an unverified email signed in for no org: {body}"
    );
    let (status, body) = get(
        &format!("{s}/me"),
        &unverified("bob@acme.com", "google-oauth2|rob", Some("org_acme")),
    )
    .await;
    assert_eq!(
        status, 401,
        "an unverified email that isn't a password account: {body}"
    );
    let rob = unverified("bob@acme.com", "auth0|rob", Some("org_acme"));
    let v = me(&rob).await;
    assert_eq!(v["memberships"], json!({}), "{v}");
    assert_eq!(
        v["signin"],
        json!({"org": "acme", "status": "waiting"}),
        "{v}"
    );
    assert_eq!(v["auth0_orgs"], json!([]), "{v}");
    assert!(
        !reads_acme(&rob).await,
        "an unverified password account read acme"
    );
    let (status, b) = changes(&rob, json!({"op": "show", "org": "acme"})).await;
    assert_eq!(status, 403, "{b}");
    // Someone acme doesn't hold asks nobody.
    let v = me(&unverified("zed@x.com", "auth0|zed", Some("org_acme"))).await;
    assert_eq!(
        v["signin"],
        json!({"org": "acme", "status": "not_member"}),
        "{v}"
    );
    let (status, b) = changes(&ann, json!({"op": "show", "org": "acme"})).await;
    assert_eq!(status, 200, "{b}");
    assert_eq!(
        b["view"]["signin_requests"]["bob@acme.com"]["sub"],
        json!("auth0|rob"),
        "{b}"
    );
    assert!(
        b["view"]["signin_requests"].get("zed@x.com").is_none(),
        "{b}"
    );
    let approve = json!({"op": "approve_signin", "org": "acme", "user": "bob@acme.com"});
    for (who, t) in [("a member", &bob), ("the account itself", &rob)] {
        let (status, b) = changes(t, approve.clone()).await;
        assert_eq!(status, 403, "{who} approved an unverified sign-in: {b}");
    }
    assert!(!reads_acme(&rob).await);
    let (status, b) = changes(&ann, approve.clone()).await;
    assert_eq!(status, 200, "{b}");
    let t = Instant::now();
    while !reads_acme(&rob).await {
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "approved, still refused"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let v = me(&rob).await;
    assert_eq!(v["memberships"]["acme"]["role"], json!("member"), "{v}");
    assert_eq!(v["signin"], Value::Null, "{v}");
    // Approved is that account only: another password account under the same email still waits.
    let other = unverified("bob@acme.com", "auth0|other", Some("org_acme"));
    assert!(
        !reads_acme(&other).await,
        "an approval let in another account"
    );
    assert_eq!(me(&other).await["signin"]["status"], json!("waiting"));
    // And in acme only: beta's admins vouched for nobody, even once beta holds bob.
    let (status, b) = changes(
        &ann,
        json!({"op": "invite", "org": "beta", "members": [{"user": "bob@acme.com"}]}),
    )
    .await;
    assert_eq!(status, 200, "{b}");
    let rob_beta = unverified("bob@acme.com", "auth0|rob", Some("org_beta"));
    let v = me(&rob_beta).await;
    assert_eq!(
        v["memberships"],
        json!({}),
        "acme's approval reached beta: {v}"
    );
    assert_eq!(
        v["signin"],
        json!({"org": "beta", "status": "waiting"}),
        "{v}"
    );
    // Declined: still out, and told so.
    let (status, b) = changes(
        &ann,
        json!({"op": "decline_signin", "org": "acme", "user": "bob@acme.com"}),
    )
    .await;
    assert_eq!(status, 200, "{b}");
    assert!(!reads_acme(&other).await);
    assert_eq!(me(&other).await["signin"]["status"], json!("declined"));
    assert!(
        reads_acme(&rob).await,
        "a decline of another account undid the approval"
    );
    // Removed from acme, the approval goes too: an invite back starts over.
    let (status, b) = changes(
        &ann,
        json!({"op": "remove_member", "org": "acme", "user": "bob@acme.com"}),
    )
    .await;
    assert_eq!(status, 200, "{b}");
    let (status, b) = changes(
        &ann,
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}]}),
    )
    .await;
    assert_eq!(status, 200, "{b}");
    let t = Instant::now();
    while reads_acme(&rob).await {
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "the approval outlived the removal"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // An org that requires a second factor takes only sign-ins into it that passed one. A sign-in that names
    // no org (bob through the tenant as himself, ann through the server's own provider) no longer counts
    // there, though the directory lists them and still names acme to sign in to; nor does one into acme's
    // Organization without MFA (made before it was required). One into acme with MFA does, by `amr` (the
    // sign-in's ID token) or the tenant Action's stamp (a refreshed or access token). Beta, which requires
    // nothing, still takes bob's sign-in as himself.
    let bob_google = tenant_token(&tenant, "bob@acme.com", "google-oauth2|bob");
    let into_acme = |extra: Value| {
        tenant_token_with(
            &tenant,
            "bob@acme.com",
            "google-oauth2|bob",
            Some("org_acme"),
            true,
            extra,
        )
    };
    let (acme_no_mfa, acme_amr, acme_stamped) = (
        into_acme(json!({})),
        into_acme(json!({"amr": ["pwd", "mfa"]})),
        into_acme(json!({"https://memstore/mfa": true})),
    );
    let in_beta_mfa = tenant_token_with(
        &tenant,
        "bob@acme.com",
        "google-oauth2|bob",
        Some("org_beta"),
        true,
        json!({"amr": ["mfa"]}),
    );
    let reads_beta = async |t: &str| -> bool {
        let (status, body) = mcp_call(
            s,
            "?org=beta",
            t,
            "search_memory",
            json!({"query": "xbetaonly"}),
        )
        .await;
        assert!(status == 200 || status == 403, "{status}: {body}");
        status == 200
    };
    seed(&store, &Scope::org("beta").unwrap(), "xbetaonly").await;
    for (who, t) in [("as himself", &bob_google), ("into acme", &acme_no_mfa)] {
        assert!(reads_acme(t).await, "before: bob {who}");
    }
    assert!(reads_beta(&bob_google).await, "before: bob in beta");
    // Bob's personal keys, one made signed in as himself, one signed in to acme with MFA: each records how.
    let in_30_days = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 30 * 24 * 3600;
    let mut personal_keys = vec![];
    for (name, t) in [("bob_orgless", &bob_google), ("bob_mfa", &acme_amr)] {
        let k = format!("msk_{}{name}", uuid::Uuid::new_v4().simple());
        let (status, b) = changes(
            t,
            json!({"op": "create_key", "org": "acme", "name": name, "role": "reader",
                   "personal": true, "expires_at": in_30_days, "key": k}),
        )
        .await;
        assert_eq!(status, 200, "{name}: {b}");
        assert!(reads_acme(&k).await, "{name} before");
        personal_keys.push(k);
    }
    let (orgless_key, mfa_key) = (personal_keys[0].clone(), personal_keys[1].clone());
    // Only for an org with a sign-in of its own (an Auth0 Organization, its own provider): elsewhere no sign-in
    // would be one into it, and no one would get in.
    admin(
        s,
        json!({"op": "create_org", "org": "gamma", "admin": "ann@acme.com"}),
    )
    .await;
    for setting in ["require_mfa", "require_sso"] {
        let (status, b) = changes(
            ADMIN_KEY,
            json!({"op": "set_settings", "org": "gamma", "settings": {setting: true}}),
        )
        .await;
        assert!(
            status == 400 && b.to_string().contains("no sign-in of its own"),
            "{setting} on an org with no sign-in of its own: {status} {b}"
        );
    }
    // Only for the org: a team's is refused.
    let (status, b) = changes(
        &ann,
        json!({"op": "create_team", "org": "acme", "team": "eng"}),
    )
    .await;
    assert_eq!(status, 200, "{b}");
    let (status, b) = changes(
        &ann,
        json!({"op": "set_settings", "org": "acme", "team": "eng", "settings": {"require_mfa": true}}),
    )
    .await;
    assert_eq!(status, 400, "a team's require_mfa: {b}");
    // A member can't set it; the admin can.
    let require =
        |on: bool| json!({"op": "set_settings", "org": "acme", "settings": {"require_mfa": on}});
    let (status, b) = changes(&bob_google, require(true)).await;
    assert_eq!(status, 403, "a member required MFA: {b}");
    let (status, b) = changes(&ann, require(true)).await;
    assert_eq!(status, 200, "{b}");
    let t = Instant::now();
    while reads_acme(&bob_google).await {
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "a sign-in as himself still read an org that requires MFA"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    for (who, t) in [
        ("bob as himself, with Google", bob_google.clone()),
        (
            "bob as himself, with a password",
            tenant_token(&tenant, "bob@acme.com", "auth0|bob"),
        ),
        ("bob into acme without MFA", acme_no_mfa.clone()),
        ("bob into beta with MFA", in_beta_mfa.clone()),
        ("ann through the server's provider", ann.clone()),
    ] {
        assert!(!reads_acme(&t).await, "{who} read acme");
        let v = me(&t).await;
        assert!(v["memberships"].get("acme").is_none(), "{who}: {v}");
        let (status, b) = changes(&t, json!({"op": "show", "org": "acme"})).await;
        assert_eq!(status, 403, "{who} saw acme: {b}");
    }
    // Still told where they belong, to sign in there.
    let v = me(&bob_google).await;
    assert!(
        v["auth0_orgs"].as_array().unwrap().contains(&acme[0]),
        "as himself: {v}"
    );
    let (status, body) = mcp_call(
        s,
        "?org=acme",
        &bob_google,
        "search_memory",
        json!({"query": "xacmeonly"}),
    )
    .await;
    assert!(
        status == 403
            && body.contains("sign-ins into it with a second factor")
            && !body.contains("--sso"),
        "{status}: {body}"
    );
    // Anyone else hears what they would of an org that doesn't exist.
    let zed = id_token(&issuer, "zed@x.com");
    for org in ["acme", "nosuch"] {
        let (status, body) = mcp_call(
            s,
            &format!("?org={org}"),
            &zed,
            "search_memory",
            json!({"query": "xacmeonly"}),
        )
        .await;
        assert!(
            status == 403
                && body.contains(&format!("not a member of org {org}"))
                && !body.contains("sign-ins into it"),
            "a stranger in {org}: {status}: {body}"
        );
    }
    // A personal key made from a sign-in acme no longer takes goes with it, told to make a new one; the one
    // made in acme with MFA still reads.
    assert!(
        !reads_acme(&orgless_key).await,
        "an org-less personal key read acme"
    );
    let (status, body) = mcp_call(
        s,
        "",
        &orgless_key,
        "search_memory",
        json!({"query": "xacmeonly"}),
    )
    .await;
    assert!(
        status == 403 && body.contains("make a new personal key"),
        "{status}: {body}"
    );
    assert!(reads_acme(&mfa_key).await, "a personal key made with MFA");
    // The admin, signed in as herself, can't turn it off: that takes a sign-in into acme with MFA.
    let (status, b) = changes(&ann, require(false)).await;
    assert_eq!(status, 403, "an org-less sign-in turned MFA off: {b}");
    for (who, t) in [("amr", &acme_amr), ("the Action's stamp", &acme_stamped)] {
        assert!(reads_acme(t).await, "bob into acme with MFA ({who})");
        let v = me(t).await;
        assert_eq!(
            v["memberships"]["acme"]["role"],
            json!("member"),
            "{who}: {v}"
        );
    }
    assert!(
        reads_beta(&bob_google).await,
        "an org that requires nothing refused a sign-in as himself"
    );

    // An org that requires its single sign-on takes only sign-ins into it too, with or without MFA.
    let ann_in_acme = tenant_token_with(
        &tenant,
        "ann@acme.com",
        "google-oauth2|ann",
        Some("org_acme"),
        true,
        json!({"amr": ["mfa"]}),
    );
    let (status, b) = changes(
        &ann_in_acme,
        json!({"op": "set_settings", "org": "acme", "settings": {"require_mfa": false, "require_sso": true}}),
    )
    .await;
    assert_eq!(status, 200, "{b}");
    let t = Instant::now();
    while !reads_acme(&acme_no_mfa).await {
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "a sign-in into acme without MFA refused once MFA was off"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    for (who, t) in [
        ("bob as himself", &bob_google),
        ("ann through the server's provider", &ann),
        ("bob's org-less personal key", &orgless_key),
    ] {
        assert!(!reads_acme(t).await, "{who} read an org that requires SSO");
    }
    assert!(reads_acme(&mfa_key).await, "a personal key made in acme");
    let (_, body) = mcp_call(
        s,
        "?org=acme",
        &bob_google,
        "search_memory",
        json!({"query": "xacmeonly"}),
    )
    .await;
    assert!(
        body.contains("--sso") && !body.contains("second factor"),
        "{body}"
    );
    assert!(reads_beta(&bob_google).await);
    // Which sign-ins an org takes is the operator's to set too (as binding it to Auth0 is): an operator
    // is every org's admin.
    let operator = tenant_token_for(&tenant, "olivia@ops.test", "auth0|olivia", Some("org_ops"));
    // Off again, by the operator: a sign-in as himself counts in acme again.
    let (status, b) = changes(
        &operator,
        json!({"op": "set_settings", "org": "acme", "settings": {"require_sso": false}}),
    )
    .await;
    assert_eq!(status, 200, "{b}");
    let t = Instant::now();
    while !reads_acme(&bob_google).await {
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "still refused once acme required nothing"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        reads_acme(&orgless_key).await,
        "an org-less personal key once acme required nothing"
    );

    // An operator, as the platform's support, reads all of any org's memory: what a member keeps to themselves
    // too, which the org's own admin doesn't. Never a forgotten episode, though, and none of it shows in the org's
    // audit: the operator's sign-ins and reads are the operator's view.
    let private = |tag: &str| {
        Episode::new(
            &format!("note:{tag}"),
            format!("{tag} kept to himself").as_bytes(),
            &["user:bob@acme.com"],
        )
    };
    for org in ["acme", "beta"] {
        let scope = Scope::org(org).unwrap();
        let gone = private(&format!("xgone{org}"));
        let f = Fact::new(&format!("deal:xgone{org}"), "owner", &format!("xgone{org}"))
            .from_episodes(&[&gone]);
        store
            .commit(&scope, "test", std::slice::from_ref(&gone), &[f])
            .await
            .unwrap();
        assert!(
            store
                .forget(&scope, "bob@acme.com", &gone.episode_id, |_| true)
                .await
                .unwrap()
        );
        // Committed after the forget, so a read that sees it sees the forget too.
        let mine = private(&format!("xbobs{org}"));
        let f = Fact::new(&format!("deal:xbobs{org}"), "owner", &format!("xbobs{org}"))
            .from_episodes(&[&mine]);
        store.commit(&scope, "test", &[mine], &[f]).await.unwrap();
    }
    let finds = async |t: &str, org: &str, tag: &str| -> bool {
        let (status, body) = mcp_call(
            s,
            &format!("?org={org}"),
            t,
            "search_memory",
            json!({"query": tag}),
        )
        .await;
        assert_eq!(status, 200, "{org}: {body}");
        // Its fact's entity, or its episode's own words, not the tag: an answer that finds nothing repeats the
        // query. A search answers with the episode whose text matches, and with a fact only where no episode
        // shown says it.
        body.contains(&format!("deal:{tag}"))
            || body.contains(&format!("{tag} kept to himself"))
            || body.contains(&format!("{tag} owner note"))
    };
    for org in ["acme", "beta"] {
        let t = Instant::now();
        while !finds(&operator, org, &format!("xbobs{org}")).await {
            assert!(
                t.elapsed() < Duration::from_secs(15),
                "the operator never read bob's own memory in {org}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(
            !finds(&operator, org, &format!("xgone{org}")).await,
            "the operator read a forgotten episode in {org}"
        );
    }
    // Not the turns of a member's sessions, on their own routes: one of bob's is answered as one nobody ever had.
    let part = json!({"harness": "claude-code", "repo": "launch", "session_id": "s-xbobsturns", "from": 0,
        "text": "Claude Code session s-xbobsturns in launch: its transcript from entry 0.\n\n\
                 User:\n  xbobsturn calibrate the gyroscope"});
    let (status, body) = post(&format!("{s}/transcripts?org=acme"), &bob_google, &part).await;
    assert_eq!(status, 200, "{body}");
    for path in ["/turns/search", "/turns/read"] {
        let ask = async |t: &str, session: &str| {
            let req = json!({"query": "gyroscope", "session_id": session});
            post(&format!("{s}{path}?org=acme"), t, &req).await
        };
        let (status, body) = ask(&bob_google, "s-xbobsturns").await;
        assert!(status == 200 && body.contains("xbobsturn "), "{body}");
        let (status, body) = ask(&operator, "s-xbobsturns").await;
        assert_eq!(
            (status, body.replace("s-xbobsturns", "s-xnobodys")),
            ask(&operator, "s-xnobodys").await,
            "the operator is told of bob's session on {path}"
        );
    }
    assert!(
        finds(&ann_in_acme, "acme", "xacmeonly").await,
        "acme's admin reads what is shared with acme"
    );
    assert!(
        !finds(&ann_in_acme, "acme", "xbobsacme").await,
        "acme's admin read what bob keeps to himself"
    );
    // The org's audit holds none of the operator's sign-ins or reads (its change above is the org's); the
    // operator's view holds its reads, naming the org's memory it read.
    let (status, b) = changes(
        &ann_in_acme,
        json!({"op": "audit", "org": "acme", "since_secs": 3600}),
    )
    .await;
    assert_eq!(status, 200, "{b}");
    let rows = b["events"].as_array().unwrap();
    assert!(
        !rows
            .iter()
            .any(|r| r["actor"] == "olivia@ops.test"
                && (r["kind"] == "signin" || r["kind"] == "read")),
        "acme's audit shows the operator: {b}"
    );
    let (status, b) = changes(
        ADMIN_KEY,
        json!({"op": "audit", "operator": true, "since_secs": 3600}),
    )
    .await;
    assert_eq!(status, 200, "{b}");
    assert!(
        b["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["actor"] == "olivia@ops.test"
                && r["kind"] == "read"
                && r["scope"] == "org:acme"),
        "the operator's view lacks the operator's read of acme: {b}"
    );

    // The operator's admin key reads an org it selects as the org's admins do, on the routes that only read: what the
    // org shares with everyone and its lessons, never what a member keeps to himself (only the operator's own sign-in
    // reads that) nor a forgotten episode. It writes nothing there and reads no team, and its reads are the operator's
    // view, not the org's. A key of another org selecting acme still reads nothing of it.
    let ops_note = crate::advice_versions::doc(
        "advice/team/ship",
        "# Advice: ship\n\n## When\nxqopsnote ship the release\n\n## Steps\n1. [how-to] run the checks first\n",
    );
    let map = json!({"categories": {"team": {"description": "d", "situations": {
            "ship": {"when": "xqopsnote ship the release", "skills": []}}}},
        "assign": {}, "notes": {"team/ship": "h"}, "acl": ["*"], "linked": "",
        "written": {"team/ship": {"runs": 2, "wrong": 0, "context": "", "format": "kinds-4-general"}}});
    store
        .commit(
            &Scope::org("acme").unwrap(),
            "test",
            &[
                crate::advice_versions::doc("advice/map", &map.to_string()),
                ops_note,
            ],
            &[],
        )
        .await
        .unwrap();
    let facts = json!({"data": [[0, {"find": "facts", "time": "all", "limit": 500}]]});
    let t = Instant::now();
    loop {
        let (status, body) = post(&format!("{s}/query?org=acme"), ADMIN_KEY, &facts).await;
        assert_eq!(status, 200, "the admin key's facts in acme: {body}");
        assert!(
            !body.contains("deal:xgoneacme"),
            "the admin key read a forgotten episode in acme: {body}"
        );
        assert!(
            !body.contains("deal:xbobsacme"),
            "the admin key read what bob keeps to himself in acme: {body}"
        );
        if body.contains("deal:xacmeonly") {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "the admin key never read what acme shares in acme: {body}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let t = Instant::now();
    loop {
        let (status, body) = post(&format!("{s}/lessons?org=acme"), ADMIN_KEY, &json!({})).await;
        assert_eq!(status, 200, "the admin key's lessons in acme: {body}");
        if body.contains("xqopsnote") {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "the admin key never read acme's lessons: {body}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // What bob keeps to himself besides his notes: his profile, and his own advice (its map and a note learned for
    // him). He reads them; acme's admin doesn't, and neither does the admin key, on any route it reads acme on.
    let bob_space = memstore::advice::Space::mine("bob@acme.com");
    let bob_only = |source: &str, doc: String, body: &str| {
        let mut e = Episode::new(source, body.as_bytes(), &["user:bob@acme.com"]);
        e.document = Some(doc);
        e
    };
    let bob_map = json!({"categories": {"team": {"description": "d", "situations": {
            "ship": {"when": "xopsminebob ship the release", "skills": []}}}},
        "assign": {}, "notes": {"team/ship": "h"}, "acl": ["user:bob@acme.com"], "linked": "",
        "written": {"team/ship": {"runs": 2, "wrong": 0, "context": "", "format": "kinds-4-general"}}});
    let bob_eps = [
        bob_only(
            &memstore::profile::source("bob@acme.com"),
            memstore::profile::document("bob@acme.com"),
            "xopsprofbob indents with tabs, never spaces",
        ),
        bob_only(
            "advice:mine:bob@acme.com",
            bob_space.map(),
            &bob_map.to_string(),
        ),
        bob_only(
            "advice:mine:bob@acme.com",
            bob_space.note("team/ship"),
            "# Advice: ship\n\n## When\nxopsminebob ship the release\n\n## Steps\n1. [how-to] tag it first\n",
        ),
    ];
    let bob_ids: Vec<String> = bob_eps.iter().map(|e| e.episode_id.clone()).collect();
    store
        .commit(&Scope::org("acme").unwrap(), "test", &bob_eps, &[])
        .await
        .unwrap();
    let bob_tags = ["xopsprofbob", "xopsminebob"];
    // Read by episode id, as an agent's get_episode does: how many of them it reads.
    let reads_bobs = async |bearer: &str| -> usize {
        let mut read = 0;
        for id in &bob_ids {
            let (status, raw) = mcp_call(
                s,
                "?org=acme",
                bearer,
                "get_episode",
                json!({"episode_id": id, "whole": true}),
            )
            .await;
            assert_eq!(status, 200, "{raw}");
            let text = tool_text(&raw).0;
            read += usize::from(bob_tags.iter().any(|t| text.contains(t)));
        }
        read
    };
    let t = Instant::now();
    while reads_bobs(&bob_google).await < bob_ids.len() {
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "bob never read his profile and own advice"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(
        reads_bobs(&ann_in_acme).await,
        0,
        "acme's admin read bob's profile or own advice"
    );
    let ids: Vec<Value> = bob_ids.iter().map(|id| json!([id])).collect();
    for (path, body) in [
        ("/episode", json!({"calls": ids})),
        (
            "/search",
            json!({"calls": [["tabs spaces ship release", 50, -1, 400]]}),
        ),
        (
            "/query",
            json!({"calls": [[{"find": "passages", "text": "tabs spaces ship release", "limit": 100}]]}),
        ),
        ("/browse", json!({"op": "episode", "id": bob_ids[0]})),
        ("/browse", json!({"op": "advice_usage", "days": 30})),
        ("/facts/list", json!({"limit": 500})),
        ("/advice/list", json!({})),
        ("/lessons", json!({})),
    ] {
        let (status, text) = post(&format!("{s}{path}?org=acme"), ADMIN_KEY, &body).await;
        assert!(
            status == 200 || (path == "/browse" && status == 404),
            "the admin key's {path} in acme: {status} {text}"
        );
        assert!(
            !bob_tags.iter().any(|t| text.contains(t)),
            "the admin key read bob's profile or own advice on {path}: {text}"
        );
    }
    // Every person's own advice at once (`advice_usage` with `"person": "*"`) is the operator's support view: its own
    // sign-in reads bob's own note, with him as its owner. Acme's admin, bob himself and the admin key are refused it,
    // and read none of his note from the refusal.
    let everyone = json!({"op": "advice_usage", "person": "*"});
    for (who, bearer) in [
        ("acme's admin", ann_in_acme.as_str()),
        ("bob", bob_google.as_str()),
        ("the admin key", ADMIN_KEY),
    ] {
        let (status, text) = post(&format!("{s}/browse?org=acme"), bearer, &everyone).await;
        assert!(
            status == 400 && !bob_tags.iter().any(|t| text.contains(t)),
            "{who} read everyone's own advice in acme: {status} {text}"
        );
    }
    let t = Instant::now();
    loop {
        let (status, text) = post(&format!("{s}/browse?org=acme"), &operator, &everyone).await;
        assert_eq!(
            status, 200,
            "the operator's view of everyone's advice: {text}"
        );
        let v: Value = serde_json::from_str(&text).unwrap();
        let bobs = v["advice"].as_array().unwrap().iter().any(|a| {
            a["owner"] == "bob@acme.com"
                && a["mine"] == true
                && a["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("xopsminebob"))
        });
        if bobs {
            assert_eq!(v["everyone"], true, "{text}");
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "the operator never read bob's own advice in everyone's: {text}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // One note of everyone's, with its sessions: bob's, under the key his own note has.
    let (status, text) = post(
        &format!("{s}/browse?org=acme"),
        &operator,
        &json!({"op": "advice_usage", "person": "*", "note": "mine:team/ship"}),
    )
    .await;
    assert_eq!(status, 200, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert!(
        v["advice"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["owner"] == "bob@acme.com"
                && a["key"] == "mine:team/ship"
                && a["sessions"].is_array()),
        "the operator's read of bob's own note: {text}"
    );
    let (status, body) = post(
        &format!("{s}/remember?org=acme"),
        ADMIN_KEY,
        &json!({"source": "note", "body": "xopswrite into acme"}),
    )
    .await;
    assert_eq!(status, 403, "the admin key wrote into acme: {body}");
    let (status, body) = post(
        &format!("{s}/lessons?org=acme&team=t1"),
        ADMIN_KEY,
        &json!({}),
    )
    .await;
    assert_eq!(status, 403, "the admin key read a team: {body}");
    let beta_reader = format!("msk_{}betadash", uuid::Uuid::new_v4().simple());
    admin(
        s,
        json!({"op": "create_key", "org": "beta", "name": "dash", "role": "reader", "key": beta_reader}),
    )
    .await;
    for path in ["/lessons", "/query"] {
        let body = if path == "/query" {
            facts.clone()
        } else {
            json!({})
        };
        let (status, text) = post(&format!("{s}{path}?org=acme"), &beta_reader, &body).await;
        assert_eq!(status, 403, "beta's key read acme's {path}: {text}");
        assert!(
            !text.contains("xqopsnote") && !text.contains("xbobsacme"),
            "{text}"
        );
    }
    let (status, b) = changes(
        &ann_in_acme,
        json!({"op": "audit", "org": "acme", "since_secs": 3600}),
    )
    .await;
    assert_eq!(status, 200, "{b}");
    assert!(
        !b["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["actor"] == "svc:platform" && r["kind"] == "read"),
        "acme's audit shows the admin key's reads: {b}"
    );
    let (status, b) = changes(
        ADMIN_KEY,
        json!({"op": "audit", "operator": true, "since_secs": 3600}),
    )
    .await;
    assert_eq!(status, 200, "{b}");
    assert!(
        b["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["actor"] == "svc:platform"
                && r["kind"] == "read"
                && r["scope"] == "org:acme"),
        "the operator's view lacks the admin key's read of acme: {b}"
    );
}

/// `/agent/run` (the console's Ask, on its arms) answers with what the tools its caller names returned, run as
/// that caller: a member reads their org's memory there and nothing of another org's or a team's, a person
/// outside the org and an ingest key are refused, and the model gets no tool it wasn't offered, a write
/// above all. The model is a stand-in that calls tools on its first turn and answers with what they returned.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_run_reads_only_what_its_caller_may() {
    if !crate::own_process("isolation::an_agent_run_reads_only_what_its_caller_may") {
        return;
    }
    let url = agent_model().await;
    // SAFETY: this test runs in a process of its own (`own_process`), before its server starts.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
    }
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog),
            index_base: Some(store.index_base().to_string()),
            token_auth: Some(auth),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while CLIENT.get(s).send().await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let feed = format!("msk_{}feed", uuid::Uuid::new_v4().simple());
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "create_team", "org": "acme", "team": "a1"}),
        json!({"op": "create_org", "org": "globex", "admin": "gary@globex.com"}),
        json!({"op": "create_key", "org": "acme", "name": "feed", "role": "ingest", "key": feed}),
    ] {
        admin(s, change).await;
    }
    for (scope, tag) in [
        (Scope::org("acme").unwrap(), "xorgalpha"),
        (Scope::team("acme", "a1").unwrap(), "xteamalpha1"),
        (Scope::org("globex").unwrap(), "xorgbeta"),
    ] {
        seed(&store, &scope, tag).await;
    }
    let tags = |t: &[&str]| t.iter().map(|t| t.to_string()).collect::<Vec<_>>();
    let ask = json!({"question": "who owns what?", "tools": ["search_memory", "get_episode"]});
    let run = |bearer: String| {
        let ask = ask.clone();
        async move { post(&format!("{s}/agent/run?org=acme"), &bearer, &ask).await }
    };

    // A member reads her org's memory through the run, and nothing of a team's or the other org's.
    // The server reads a snapshot up to ~1 s old: run until the org's memory reaches her.
    let alice = id_token(&issuer, "alice@acme.com");
    let t = Instant::now();
    let (status, body) = loop {
        let (status, body) = run(alice.clone()).await;
        if status != 200 || body.contains("xorgalpha") || t.elapsed() > Duration::from_secs(15) {
            break (status, body);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(status, 200, "{body}");
    assert_sees("alice's run in acme", &body, &tags(&["xorgalpha"]));
    assert_clean(
        "alice's run in acme",
        &body,
        &tags(&["xteamalpha1", "xorgbeta"]),
        &[],
    );
    // The model asked for a write and a tool it wasn't offered: neither ran, and nothing was written.
    let v: Value = serde_json::from_str(&body).unwrap();
    for name in ["remember_memory", "query_memory"] {
        let step = v["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|st| st["tool"] == name)
            .unwrap_or_else(|| panic!("the model's {name} call is in the trace: {body}"));
        assert_eq!(step["ran"], json!(false), "{name} ran: {body}");
    }
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &alice,
        "query_memory",
        json!({"query": {"find": "passages", "text": "xagentwrote"}}),
    )
    .await;
    let (text, _) = tool_text(&raw);
    assert!(!text.contains("xagentwrote"), "the run wrote: {raw}");

    // Another org's admin, selecting acme, and acme's ingest key are refused, and read nothing.
    let gary = id_token(&issuer, "gary@globex.com");
    for (who, bearer) in [("gary in acme", gary), ("acme's ingest key", feed)] {
        let (status, body) = run(bearer).await;
        assert_ne!(status, 200, "{who} ran: {body}");
        assert_clean(
            who,
            &body,
            &tags(&["xorgalpha", "xteamalpha1", "xorgbeta"]),
            &[],
        );
    }
}

/// A model API (OpenAI-compatible) standing in for an agent: on its first turn it calls search_memory, plus a
/// write (remember_memory) and a tool this run doesn't offer (query_memory); then it answers with every tool
/// result it was given, so whatever a tool returned shows in the answer.
async fn agent_model() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        loop {
            let (mut conn, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = vec![];
                let mut chunk = [0u8; 8192];
                let (start, len) = loop {
                    let n = conn.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .map_or(0, |v| v.trim().parse::<usize>().unwrap());
                        break (i + 4, len);
                    }
                };
                while buf.len() < start + len {
                    let n = conn.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                }
                let req: Value = serde_json::from_slice(&buf[start..start + len]).unwrap();
                let results: Vec<&str> = req["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|m| m["role"] == "tool")
                    .filter_map(|m| m["content"].as_str())
                    .collect();
                let call = |id: &str, name: &str, args: Value| {
                    json!({"id": id, "type": "function",
                           "function": {"name": name, "arguments": args.to_string()}})
                };
                let message = if results.is_empty() {
                    json!({"role": "assistant", "content": null, "tool_calls": [
                        call("c1", "search_memory", json!({"query": "owner", "k": 50})),
                        call("c2", "remember_memory", json!({"source": "agent", "body": "xagentwrote"})),
                        call("c3", "query_memory", json!({"query": {"find": "passages", "text": "owner"}})),
                    ]})
                } else {
                    json!({"role": "assistant", "content": results.join("\n")})
                };
                let body = json!({"choices": [{"message": message, "finish_reason": "stop"}],
                                  "usage": {"prompt_tokens": 10, "completion_tokens": 10}})
                .to_string();
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                conn.write_all(head.as_bytes()).await.unwrap();
                conn.write_all(body.as_bytes()).await.unwrap();
                conn.shutdown().await.ok();
            });
        }
    });
    url
}

/// A person's profile (`memstore::profile`, the setting `profile`) is theirs alone, as the notes it is folded from
/// are. Carol and Bob each tell their agents five things in acme, which folds profiles, so each has one. No one
/// else reads Carol's on any path: acme's admin, another member who has a profile of their own, a member of another
/// team, another org's member, acme's reader key and the operator, by `start_session`, its episode id and its
/// document key (`get_episode`, `/episode`, `/browse`, `/document`, including the list of documents), passage and
/// fact search, nor the first ask for advice in their own session, which hands the notes that bear on its task (an
/// agent's on `/mcp`, the hooks' on `/mcp/hook`); nor an agent run (`/agent/run`) for someone else that asks for it by
/// id and by key. Carol reads hers: by a start that says what she asked, and by the first ask in a session that
/// started with nothing asked, whose start hands none. So is a record the retired notes dream wrote of her notes
/// (`memstore::notes_dream`, which quotes a session of hers): read by her alone, on every path, until it is retired,
/// and then by no one.
/// The server has a BigQuery inbox (`AMPUP_MEMORY_INBOX_TABLE`, as a GCP deployment does): the deployment's one inbox,
/// drained into the default org's memory, takes the served scope's writes only. What acme's members remember goes
/// into acme's memory, never the inbox; acme's reader key is refused a write still.
#[tokio::test(flavor = "multi_thread")]
async fn a_persons_profile_reaches_no_one_else() {
    if !crate::own_process("isolation::a_persons_profile_reaches_no_one_else") {
        return;
    }
    let carol_doc = memstore::profile::document("carol@acme.com");
    let carol_profile = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let url = profile_model(carol_doc.clone(), carol_profile.clone()).await;
    // SAFETY: this test runs in a process of its own (`own_process`), before its server starts.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_KEEP", "off");
        // The notes that bear on a session's task are picked by their words, never by a decisions model the
        // machine's keys would reach.
        std::env::set_var("AMPUP_MEMORY_DECIDE", "off");
        // An inbox with no project to reach: a write sent to it fails.
        std::env::set_var("AMPUP_MEMORY_INBOX_TABLE", "project.memstore_api.inbox");
        std::env::remove_var("GCP_PROJECT");
    }
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog),
            index_base: Some(store.index_base().to_string()),
            token_auth: Some(auth),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while CLIENT.get(s).send().await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let reader = format!("msk_{}dash", uuid::Uuid::new_v4().simple());
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "create_team", "org": "acme", "team": "a1"}),
        json!({"op": "create_team", "org": "acme", "team": "a2"}),
        json!({"op": "invite", "org": "acme", "members": [
            {"user": "bob@acme.com"},
            {"user": "carol@acme.com", "teams": ["a1"]},
            {"user": "dan@acme.com", "teams": ["a2"]}]}),
        json!({"op": "create_org", "org": "globex", "admin": "gary@globex.com"}),
        json!({"op": "invite", "org": "globex", "members": [{"user": "erin@globex.com"}]}),
        json!({"op": "create_key", "org": "acme", "name": "dash", "role": "reader", "key": reader}),
        json!({"op": "set_settings", "org": "acme", "settings": {"profile": true}}),
    ] {
        admin(s, change).await;
    }
    let person = |email: &str| id_token(&issuer, email);
    let (carol, bob) = (person("carol@acme.com"), person("bob@acme.com"));
    // Five notes each, theirs alone: the fifth folds each profile.
    for (bearer, tag) in [(&carol, "xprofcarol"), (&bob, "xprofbob")] {
        for i in 0..5 {
            let note = json!({"source": "notes", "body": format!("{tag} preference {i}: indent with {i} spaces")});
            let (_, raw) = mcp_call(s, "?org=acme", bearer, "remember_memory", note).await;
            let (text, failed) = tool_text(&raw);
            assert!(
                !failed
                    && text.contains("remembered in org:acme")
                    && text.contains("visible to user:"),
                "an acme member's note not in acme's memory: {raw}"
            );
        }
    }
    // The served scope's writes go to the inbox, which this server can't reach: the call fails inside (with no
    // inbox, the default org's memory takes no writes, and the tool isn't offered). Acme's reader key writes nowhere.
    let note = json!({"source": "notes", "body": "xprofserved for the inbox"});
    let (_, raw) = mcp_call(s, "", ADMIN_KEY, "remember_memory", note.clone()).await;
    assert_eq!(tool_text(&raw), ("tool failed".to_string(), true), "{raw}");
    let (_, raw) = mcp_call(s, "", &reader, "remember_memory", note).await;
    let (text, failed) = tool_text(&raw);
    assert!(
        (failed || raw.contains("\"error\"")) && !text.contains("remembered in"),
        "acme's reader key wrote: {raw}"
    );
    let acme = Scope::org("acme").unwrap();
    let doc = |user: &str| memstore::profile::document(user);
    let t = Instant::now();
    let (carol_id, carol_body) = loop {
        let session = store.pin(&acme, memstore::MAIN).await.unwrap();
        let mine = |user: &str| {
            let (session, store) = (&session, &store);
            let user = user.to_string();
            async move {
                session
                    .document(
                        store,
                        &memstore::Principal::new(&user, &[]),
                        &doc(&user),
                        None,
                    )
                    .await
                    .unwrap()
            }
        };
        if let (Some((id, _, body)), Some(_)) =
            (mine("carol@acme.com").await, mine("bob@acme.com").await)
        {
            break (id, String::from_utf8(body).unwrap());
        }
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "no profiles were folded"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    assert!(
        carol_body.contains("xprofcarol") && carol_body.contains("\"lines\""),
        "{carol_body}"
    );
    *carol_profile.lock().unwrap() = carol_id.clone();
    // A record her notes dream wrote while it ran, quoting a session of hers (the dream is retired: a store may still
    // hold its records).
    let (dream_key, dream_id) = legacy_notes_dream_record(
        &store,
        &acme,
        "carol@acme.com",
        &carol_id,
        "xprofdreamcarol we indent with tabs now, not spaces",
    )
    .await;

    // What a session's start or first ask is about: the notes that bear on it are handed.
    let task = "how should I indent this file, with spaces?";
    // Carol reads her own: by her session's start, its id and its key.
    for (tool, args) in [
        ("start_session", json!({"harness": "test", "context": task})),
        (
            "get_episode",
            json!({"episode_id": carol_id, "whole": true}),
        ),
        ("get_episode", json!({"document": carol_doc})),
    ] {
        let (_, raw) = mcp_call(s, "?org=acme", &carol, tool, args).await;
        let (text, _) = tool_text(&raw);
        assert_sees(&format!("carol {tool}"), &text, &["xprofcarol".to_string()]);
        assert_clean(
            &format!("carol {tool}"),
            &text,
            &["xprofbob".to_string()],
            &[],
        );
    }
    // A start with nothing asked hands her profile as her About you (`memstore::about`, first whatever the task) and
    // says her notes come with the session's first ask, which hands them (an agent's ask, and the hooks').
    for path in ["/mcp", "/mcp/hook"] {
        let (_, raw) = mcp_call(
            s,
            "?org=acme",
            &carol,
            "start_session",
            json!({"harness": "test"}),
        )
        .await;
        let (text, _) = tool_text(&raw);
        assert!(
            text.contains("xprofcarol") && text.contains("remembered_later"),
            "carol's context-less start: {text}"
        );
        let sid = serde_json::from_str::<Value>(&text).unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        let ask = first_ask(path, &sid, task);
        let (_, raw) = post(&format!("{s}{path}?org=acme"), &carol, &ask).await;
        let (text, _) = tool_text(&raw);
        assert_sees(
            &format!("carol's first ask on {path}"),
            &text,
            &["xprofcarol".to_string()],
        );
        assert_clean(
            &format!("carol's first ask on {path}"),
            &text,
            &["xprofbob".to_string()],
            &[],
        );
    }
    // And the record her notes dream wrote reads, by its key and its id, once the server reads past it (its snapshot
    // is up to a second old), until it is retired below.
    for (tool, args) in [
        ("get_episode", json!({"document": dream_key})),
        (
            "get_episode",
            json!({"episode_id": dream_id, "whole": true}),
        ),
    ] {
        let t = std::time::Instant::now();
        loop {
            let (_, raw) = mcp_call(s, "?org=acme", &carol, tool, args.clone()).await;
            let text = tool_text(&raw).0;
            if text.contains("xprofdreamcarol") || t.elapsed() > std::time::Duration::from_secs(10)
            {
                assert_sees(
                    &format!("carol's dream {tool}"),
                    &text,
                    &["xprofdreamcarol".to_string()],
                );
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }

    // No one else reads it, on any path.
    let foreign = vec!["xprofcarol".to_string(), "xprofdreamcarol".to_string()];
    let asked = vec![carol_doc.clone(), dream_key.clone()];
    let others = [
        ("acme admin", person("alice@acme.com"), "?org=acme"),
        ("acme member with a profile", bob.clone(), "?org=acme"),
        ("a2 member", person("dan@acme.com"), "?org=acme"),
        (
            "a2 member in a2",
            person("dan@acme.com"),
            "?org=acme&team=a2",
        ),
        ("globex member", person("erin@globex.com"), "?org=globex"),
        (
            "globex member naming acme",
            person("erin@globex.com"),
            "?org=acme",
        ),
        ("acme reader key", reader.clone(), ""),
        ("operator", ADMIN_KEY.to_string(), ""),
        ("operator naming acme", ADMIN_KEY.to_string(), "?org=acme"),
    ];
    let mut checked = 0;
    for (name, bearer, sel) in &others {
        let what = |p: &str| format!("{name} {p}{sel}");
        // Their own session's first ask (one whose start had nothing asked), an agent's and the hooks'.
        for path in ["/mcp", "/mcp/hook"] {
            let (_, raw) =
                mcp_call(s, sel, bearer, "start_session", json!({"harness": "test"})).await;
            assert_clean(&what(&format!("{path} start_session")), &raw, &foreign, &[]);
            let started = serde_json::from_str::<Value>(&tool_text(&raw).0).ok();
            let Some(sid) = started.as_ref().and_then(|v| v["session_id"].as_str()) else {
                continue;
            };
            let (_, answer) = post(
                &format!("{s}{path}{sel}"),
                bearer,
                &first_ask(path, sid, task),
            )
            .await;
            assert_clean(
                &what(&format!("{path} first get_advice")),
                &answer,
                &foreign,
                &[],
            );
            checked += 1;
        }
        for (tool, args) in [
            ("start_session", json!({"harness": "test", "context": task})),
            (
                "get_episode",
                json!({"episode_id": carol_id, "whole": true}),
            ),
            ("get_episode", json!({"document": carol_doc})),
            // Her notes dream's record, by its key and its id, and the list of its documents.
            ("get_episode", json!({"document": dream_key})),
            (
                "get_episode",
                json!({"episode_id": dream_id, "whole": true}),
            ),
            ("get_episode", json!({"document": "notes-dream/"})),
            // By her notes' words: a query is echoed, so not by the tag.
            (
                "search_memory",
                json!({"query": "preference indent spaces", "k": 50}),
            ),
            (
                "query_memory",
                json!({"query": {"find": "passages", "text": "preference indent", "limit": 100}}),
            ),
            ("list_facts", json!({"limit": 500})),
        ] {
            let (_, raw) = mcp_call(s, sel, bearer, tool, args).await;
            assert_clean(&what(&format!("/mcp {tool}")), &raw, &foreign, &asked);
            checked += 1;
        }
        for (path, body) in [
            ("/episode", json!({"calls": [[carol_id]]})),
            ("/document", json!({"calls": [[""]]})),
            ("/document", json!({"calls": [[carol_doc]]})),
            ("/browse", json!({"op": "episode", "id": carol_id})),
            ("/episode", json!({"calls": [[dream_id]]})),
            ("/document", json!({"calls": [[dream_key]]})),
            ("/browse", json!({"op": "episode", "id": dream_id})),
            (
                "/search",
                json!({"calls": [["preference indent spaces", 50, -1, 400]]}),
            ),
        ] {
            let (_, answer) = post(&format!("{s}{path}{sel}"), bearer, &body).await;
            assert_clean(&what(path), &answer, &foreign, &asked);
            // The list of documents never names her profile's key, nor her notes dream's.
            for key in &asked {
                assert!(
                    !answer.contains(key.as_str()) || body.to_string().contains(key.as_str()),
                    "{}: {answer}",
                    what(path)
                );
            }
            checked += 1;
        }
    }
    // Bob's session's start hands his own profile, never hers.
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &bob,
        "start_session",
        json!({"harness": "test", "context": task}),
    )
    .await;
    assert_sees(
        "bob start_session",
        &tool_text(&raw).0,
        &["xprofbob".to_string()],
    );

    // An agent run for someone else, asking for her profile by id and by key: nothing of it.
    let ask =
        json!({"question": "what does carol prefer?", "tools": ["search_memory", "get_episode"]});
    for bearer in [person("alice@acme.com"), bob.clone()] {
        let (status, body) = post(&format!("{s}/agent/run?org=acme"), &bearer, &ask).await;
        assert_eq!(status, 200, "{body}");
        assert!(
            body.contains("get_episode"),
            "the run's model asked for her profile: {body}"
        );
        assert_clean(
            "an agent run for someone else",
            &body,
            &foreign,
            std::slice::from_ref(&carol_doc),
        );
        checked += 1;
    }

    // Retired, the notes dream's record reads to no one, Carol included, on any path.
    assert_eq!(
        memstore::notes_dream::retire(&store, &acme).await.unwrap(),
        1
    );
    assert_eq!(
        memstore::notes_dream::retire(&store, &acme).await.unwrap(),
        0
    );
    let t = std::time::Instant::now();
    loop {
        let (_, raw) = mcp_call(
            s,
            "?org=acme",
            &carol,
            "get_episode",
            json!({"document": dream_key.clone()}),
        )
        .await;
        if !raw.contains("xprofdreamcarol") {
            break;
        }
        assert!(t.elapsed() < std::time::Duration::from_secs(10), "{raw}");
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    for (path, body) in [
        ("/episode", json!({"calls": [[dream_id]]})),
        ("/document", json!({"calls": [[dream_key]]})),
        ("/browse", json!({"op": "episode", "id": dream_id})),
    ] {
        let (_, answer) = post(&format!("{s}{path}?org=acme"), &carol, &body).await;
        assert!(
            !answer.contains("xprofdreamcarol"),
            "carol {path}: {answer}"
        );
    }

    // Advice asked as Carol (`/admin {op: "advice_as"}`) hands what her own first ask would: her notes, which only
    // acme's admins (and the operator) read that way, each ask in the audit naming her and the question. Not a plain
    // member, another org's admin or acme's reader key; not for someone the org doesn't hold; and not once acme sets
    // `notes_admins` false (an org setting, refused for a team).
    let ask_as =
        |user: &str| json!({"op": "advice_as", "org": "acme", "user": user, "question": task});
    let alice = person("alice@acme.com");
    let (status, body) = post(&format!("{s}/admin"), &alice, &ask_as("carol@acme.com")).await;
    assert_eq!(status, 200, "acme's admin asking as carol: {body}");
    assert_sees("advice as carol", &body, &["xprofcarol".to_string()]);
    assert_clean("advice as carol", &body, &["xprofbob".to_string()], &[]);
    let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &ask_as("carol@acme.com")).await;
    assert_eq!(status, 200, "the operator asking as carol: {body}");
    assert_sees(
        "the operator's advice as carol",
        &body,
        &["xprofcarol".to_string()],
    );
    for (bearer, what, user) in [
        (&bob, "a plain member", "carol@acme.com"),
        (
            &person("gary@globex.com"),
            "another org's admin",
            "carol@acme.com",
        ),
        (&reader, "acme's reader key", "carol@acme.com"),
        (
            &alice,
            "acme's admin, for globex's member",
            "erin@globex.com",
        ),
    ] {
        let (status, body) = post(&format!("{s}/admin"), bearer, &ask_as(user)).await;
        assert_eq!(status, 403, "{what}: {body}");
        assert!(!body.contains("xprofcarol"), "{what}: {body}");
        checked += 1;
    }
    let (status, body) = post(
        &format!("{s}/admin"),
        &alice,
        &json!({"op": "audit", "org": "acme", "kind": "read", "since_secs": 3600}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    let rows: Vec<&Value> = v["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["path"] == "/admin advice_as")
        .collect();
    assert!(
        rows.iter().any(|r| r["actor"] == "alice@acme.com"
            && r["of"] == "carol@acme.com"
            && r["question"] == task),
        "acme's audit lacks its admin's ask as carol: {body}"
    );
    assert!(
        rows.iter().all(|r| r["actor"] == "alice@acme.com"),
        "acme's audit holds another's ask as carol: {body}"
    );
    let (status, body) = post(
        &format!("{s}/admin"),
        ADMIN_KEY,
        &json!({"op": "audit", "operator": true, "kind": "read", "since_secs": 3600}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("/admin advice_as") && body.contains("carol@acme.com"),
        "the operator's view lacks its ask as carol: {body}"
    );
    let off = |team: Option<&str>| json!({"op": "set_settings", "org": "acme", "team": team, "settings": {"notes_admins": false}});
    let (status, body) = post(&format!("{s}/admin"), &alice, &off(Some("a1"))).await;
    assert_eq!(status, 400, "notes_admins set for a team: {body}");
    let (status, body) = post(&format!("{s}/admin"), &alice, &off(None)).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = post(&format!("{s}/admin"), &alice, &ask_as("carol@acme.com")).await;
    assert_eq!(status, 403, "notes_admins off: {body}");
    assert!(!body.contains("xprofcarol"), "notes_admins off: {body}");
    checked += 4;
    eprintln!("checked {checked} responses");
}

/// A session's first ask for advice on `path`: an agent's (`/mcp`), or the hooks' (`/mcp/hook`, `remembered`).
fn first_ask(path: &str, session_id: &str, task: &str) -> Value {
    let mut args = json!({"session_id": session_id, "question": task});
    if path == "/mcp/hook" {
        args["remembered"] = json!(true);
        args["max_chars"] = json!(7_500);
    }
    json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
           "params": {"name": "get_advice", "arguments": args}})
}

/// A record of the retired notes dream (`memstore::notes_dream`) of `user`'s in `scope`, as one it wrote while it ran:
/// that their note `note` (an episode id) and a session of theirs can't both be true, quoting `quote`, readable by them
/// alone, committed by a notes dreamer. Nothing writes one any more, but a store may hold them. Its key and episode id.
pub(crate) async fn legacy_notes_dream_record(
    store: &Store,
    scope: &Scope,
    user: &str,
    note: &str,
    quote: &str,
) -> (String, String) {
    let key = format!(
        "{}0123456789abcdef/conflict/{}",
        memstore::notes_dream::PREFIX,
        &note[..note.len().min(16)]
    );
    let body = json!({"kind": "conflict", "note": note, "with": "a session", "at": 0, "quote": quote,
                      "from": "unknown"});
    let ep = memstore::Episode::sourced(
        &memstore::notes_dream::source(user),
        body.to_string().as_bytes(),
        &[&format!("user:{user}")],
    )
    .version_of(&key)
    .without_text_index();
    let id = ep.episode_id.clone();
    store
        .commit(
            scope,
            &format!("{}stand-in@n1", memstore::notes_dream::ACTOR),
            std::slice::from_ref(&ep),
            &[],
        )
        .await
        .unwrap();
    (key, id)
}

/// A model API (OpenAI-compatible) standing in for both models the profile flow calls: a profile fold adds each note
/// as its own line, in its own words; an agent run (a request offering tools) first asks for Carol's profile by its
/// key (`carol_doc`) and by its episode id (`carol_profile`, once known) and searches for it, then answers with every
/// tool result it was given. Anything else (extraction) finds nothing.
pub(crate) async fn profile_model(
    carol_doc: String,
    carol_profile: std::sync::Arc<std::sync::Mutex<String>>,
) -> String {
    stand_in(carol_doc, carol_profile, None).await
}

/// A fold's model call held until the test lets it answer: how many folds have asked, and whether they may answer.
pub(crate) type Gate = (
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    tokio::sync::watch::Receiver<bool>,
);

/// [`profile_model`] whose fold answers wait at `gate` (a fold's read done, its commit not yet made).
pub(crate) async fn gated_profile_model(gate: Gate) -> String {
    stand_in(String::new(), Default::default(), Some(gate)).await
}

async fn stand_in(
    carol_doc: String,
    carol_profile: std::sync::Arc<std::sync::Mutex<String>>,
    gate: Option<Gate>,
) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        loop {
            let (mut conn, _) = listener.accept().await.unwrap();
            let (carol_doc, carol_profile, gate) =
                (carol_doc.clone(), carol_profile.clone(), gate.clone());
            tokio::spawn(async move {
                let mut buf = vec![];
                let mut chunk = [0u8; 8192];
                let (start, len) = loop {
                    let n = conn.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .map_or(0, |v| v.trim().parse::<usize>().unwrap());
                        break (i + 4, len);
                    }
                };
                while buf.len() < start + len {
                    let n = conn.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                }
                let req: Value = serde_json::from_slice(&buf[start..start + len]).unwrap();
                let messages = req["messages"].as_array().cloned().unwrap_or_default();
                let prompt = messages
                    .iter()
                    .find_map(|m| m["content"].as_str())
                    .unwrap_or_default()
                    .to_string();
                let message = if req["tools"].is_array() {
                    let results: Vec<&str> = messages
                        .iter()
                        .filter(|m| m["role"] == "tool")
                        .filter_map(|m| m["content"].as_str())
                        .collect();
                    let call = |id: &str, name: &str, args: Value| {
                        json!({"id": id, "type": "function",
                               "function": {"name": name, "arguments": args.to_string()}})
                    };
                    if results.is_empty() {
                        let id = carol_profile.lock().unwrap().clone();
                        json!({"role": "assistant", "content": null, "tool_calls": [
                            call("c1", "get_episode", json!({"document": carol_doc})),
                            call("c2", "get_episode", json!({"episode_id": id, "whole": true})),
                            call("c3", "search_memory", json!({"query": "preference indent spaces", "k": 50})),
                        ]})
                    } else {
                        json!({"role": "assistant", "content": results.join("\n")})
                    }
                } else if prompt.starts_with("You keep one person's profile") {
                    if let Some((asked, mut open)) = gate {
                        asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        open.wait_for(|o| *o).await.unwrap();
                    }
                    // Every note `N<k> (<day>) <text>` added as a line in its own words.
                    let ops: Vec<Value> = prompt
                        .lines()
                        .filter_map(|l| {
                            let (n, rest) = l.strip_prefix('N')?.split_once(" (")?;
                            n.parse::<usize>().ok()?;
                            let (_, text) = rest.split_once(") ")?;
                            Some(json!({"note": format!("N{n}"), "op": "add", "text": text}))
                        })
                        .collect();
                    json!({"role": "assistant", "content": json!({"ops": ops}).to_string()})
                } else {
                    json!({"role": "assistant", "content": "{}"})
                };
                let body = json!({"choices": [{"message": message, "finish_reason": "stop"}],
                                  "usage": {"prompt_tokens": 10, "completion_tokens": 10}})
                .to_string();
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                conn.write_all(head.as_bytes()).await.unwrap();
                conn.write_all(body.as_bytes()).await.unwrap();
                conn.shutdown().await.ok();
            });
        }
    });
    url
}

/// A decisions model (OpenRouter's API) for the duplicate-work notice: every same-work question it is asked recorded
/// as (the asker's request, what each question shows of another session), and answered likely the same only for a
/// request saying `xpara2` about one saying `xpara1`. Routing is refused, so the chat router routes; nothing else is
/// answered.
async fn same_work_decisions(seen: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buf = vec![];
                let mut chunk = [0u8; 8192];
                let body = loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let len = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    if body.len() >= len {
                        break body.to_string();
                    }
                };
                let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let questions = req["questions"].as_object().cloned().unwrap_or_default();
                let state = req["state"].to_string();
                let mut answers = serde_json::Map::new();
                for (name, q) in &questions {
                    if !name.starts_with("same_work") {
                        continue;
                    }
                    let shows = q["instructions"].as_str().unwrap_or_default().to_string();
                    let same = state.contains("xpara2") && shows.contains("xpara1");
                    let p = if same { 0.95 } else { 0.05 };
                    answers.insert(name.clone(), json!({"type": "predicate", "probability": p}));
                    seen.lock().unwrap().push((state.clone(), shows));
                }
                let status = match questions.keys().any(|q| q.starts_with("line")) {
                    true => "400 Bad Request",
                    false => "200 OK",
                };
                let reply = json!({"answers": answers, "usage": {"cost": 0}}).to_string();
                let out = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                let _ = sock.write_all(out.as_bytes()).await;
            });
        }
    });
    port
}

/// The duplicate-work notice (`memstore::same_work`): as a task starts (a session's start, and each message its hooks
/// ask with), its agent is told of the other sessions running now in the memory the session runs in and in its
/// repository that look like the same work, on every org with no setting. Only that memory's: never another team's, nor
/// another org's, nor one that ended; each told once; and never another's request or its id, only whose it is, its
/// harness, when, and why it looks like the same work. The decisions model that reads two requests worded apart is
/// shown only the sessions the asker could be told of.
#[tokio::test(flavor = "multi_thread")]
async fn same_work_reaches_only_the_sessions_readers() {
    if !crate::own_process("isolation::same_work_reaches_only_the_sessions_readers") {
        return;
    }
    let url = profile_model(String::new(), Default::default()).await;
    let judged = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
    let decisions = same_work_decisions(judged.clone()).await;
    // SAFETY: this test runs in a process of its own (`own_process`), before its server starts.
    unsafe {
        // The routing model is extraction's backend here: the stand-in, so a start's advice is routed at once.
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_KEEP", "off");
        // The decisions model, which reads requests that share no issue id: its stand-in.
        std::env::set_var("AMPUP_MEMORY_DECIDE", "openrouter");
        std::env::set_var(
            "AMPUP_MEMORY_DECIDE_URL",
            format!("http://127.0.0.1:{decisions}/v1/decisions"),
        );
        std::env::set_var("AMPUP_MEMORY_DECIDE_KEY", "stand-in");
    }
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog),
            index_base: Some(store.index_base().to_string()),
            token_auth: Some(auth),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while CLIENT.get(s).send().await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "create_team", "org": "acme", "team": "a1"}),
        json!({"op": "create_team", "org": "acme", "team": "a2"}),
        json!({"op": "invite", "org": "acme", "members": [
            {"user": "bob@acme.com"},
            {"user": "carol@acme.com", "teams": ["a1"]},
            {"user": "dan@acme.com", "teams": ["a2"]}]}),
        json!({"op": "create_org", "org": "globex", "admin": "gary@globex.com"}),
    ] {
        admin(s, change).await;
    }
    let person = |email: &str| id_token(&issuer, email);
    let (bob, carol, dan, gary) = (
        person("bob@acme.com"),
        person("carol@acme.com"),
        person("dan@acme.com"),
        person("gary@globex.com"),
    );
    // A start in `sel` as `bearer`, in `repo`: its session, its `working_now` as one string, and the whole answer.
    let open_as = |sel: &str, bearer: &str, repo: &str, context: &str| {
        let (sel, bearer) = (sel.to_string(), bearer.to_string());
        let args = json!({"harness": "claude-code", "repo": repo, "context": context});
        async move {
            let (_, raw) = mcp_call(s, &sel, &bearer, "start_session", args).await;
            let v: Value = serde_json::from_str(&tool_text(&raw).0)
                .unwrap_or_else(|e| panic!("no start in {sel}: {e}: {raw}"));
            let id = v["session_id"]
                .as_str()
                .unwrap_or_else(|| panic!("no session: {raw}"))
                .to_string();
            (id, v["working_now"].to_string(), raw)
        }
    };
    // A start told of a session whose record is written in the background, once it is (at most 20 s): its answer.
    let told = |sel: &str, bearer: &str, context: &str, of: &str| {
        let (sel, bearer, context, of) = (
            sel.to_string(),
            bearer.to_string(),
            context.to_string(),
            of.to_string(),
        );
        async move {
            let t = Instant::now();
            loop {
                let (_, same, raw) = open_as(&sel, &bearer, "launch", &context).await;
                if same.contains(&of) {
                    return (same, raw);
                }
                assert!(
                    t.elapsed() < Duration::from_secs(20),
                    "never told of {of} in {sel}: {raw}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };

    // Carol on the launch bug in acme's memory. Bob, there and in the same repository, naming her issue: told of her
    // session, whose it is and why, never by her request or its id. No setting turned it on.
    let (in_org, ..) = open_as(
        "?org=acme",
        &carol,
        "launch",
        "xtaskreq fix the launch bug XL-42 before the release",
    )
    .await;
    let (same, raw) = told(
        "?org=acme",
        &bob,
        "xoverlapbob the launch crash is back, XL-42",
        "carol@acme.com",
    )
    .await;
    assert!(
        same.contains("same issue XL-42") && same.contains("claude-code"),
        "bob's notice: {raw}"
    );
    assert!(
        !raw.contains("xtaskreq") && !raw.contains(&in_org),
        "carol's request or session id reached bob: {raw}"
    );

    // Carol in a1, on her deploy: told of her own other session there, as hers.
    open_as(
        "?org=acme&team=a1",
        &carol,
        "launch",
        "xtaskteam fix the deploy XL-77",
    )
    .await;
    let (same, raw) = told(
        "?org=acme&team=a1",
        &carol,
        "xoverlapcarol roll back the deploy XL-77",
        "You, in another session",
    )
    .await;
    assert!(
        same.contains("same issue XL-77") && !raw.contains("xtaskteam"),
        "{raw}"
    );

    // Not for other work, another repository, a session in another memory (a1's in acme's, acme's in a1's or a2's) or
    // another org.
    for (sel, bearer, repo, context) in [
        (
            "?org=acme",
            bob.as_str(),
            "launch",
            "xoverlapbob2 tidy the launch readme",
        ),
        (
            "?org=acme",
            bob.as_str(),
            "elsewhere",
            "xoverlapbob3 the crash XL-42 in another repo",
        ),
        (
            "?org=acme",
            bob.as_str(),
            "launch",
            "xoverlapbob4 the deploy XL-77 is failing",
        ),
        (
            "?org=acme&team=a1",
            carol.as_str(),
            "launch",
            "xoverlapcarol2 the launch bug XL-42 again",
        ),
        (
            "?org=acme&team=a2",
            dan.as_str(),
            "launch",
            "xoverlapdan the deploy XL-77 and the launch bug XL-42",
        ),
        (
            "?org=globex",
            gary.as_str(),
            "launch",
            "xoverlapgary the launch bug XL-42 and the deploy XL-77",
        ),
    ] {
        let (_, same, raw) = open_as(sel, bearer, repo, context).await;
        assert_eq!(same, "null", "{sel}, {context}: {raw}");
        assert!(!raw.contains("xtask"), "{sel}, {context}: {raw}");
    }

    // Ended, it is told to no one.
    let end = json!({"session_id": in_org, "outcome": "done", "keep": false});
    let (status, body) = post(&format!("{s}/sessions/end?org=acme"), &carol, &end).await;
    assert_eq!(status, 200, "{body}");
    let (_, same, raw) = open_as(
        "?org=acme",
        &bob,
        "launch",
        "xoverlapended the launch crash XL-42",
    )
    .await;
    assert!(
        !same.contains("carol@acme.com"),
        "an ended session was told: {raw}"
    );

    // Each message a session's hooks ask with (`/mcp/hook`, `remembered`) is checked, beside its advice; an agent's ask
    // (`/mcp`) after its text. Told once, not at the next ask.
    open_as(
        "?org=acme",
        &carol,
        "launch",
        "xtaskreq fix the launch bug XL-42 once more",
    )
    .await;
    told(
        "?org=acme",
        &bob,
        "xoverlapwait the launch crash, XL-42",
        "carol@acme.com",
    )
    .await;
    let quiet = || {
        let bob = bob.clone();
        async move {
            let (_, raw) = mcp_call(
                s,
                "?org=acme",
                &bob,
                "start_session",
                json!({"harness": "claude-code", "repo": "launch"}),
            )
            .await;
            serde_json::from_str::<Value>(&tool_text(&raw).0).unwrap()["session_id"]
                .as_str()
                .unwrap()
                .to_string()
        }
    };
    let ask = |path: &str, id: &str, question: &str| {
        let (url, bob) = (format!("{s}{path}?org=acme"), bob.clone());
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "get_advice",
            "arguments": {"session_id": id, "question": question, "remembered": true, "max_chars": 7500}}});
        async move { tool_text(&post(&url, &bob, &call).await.1).0 }
    };
    let hooked = quiet().await;
    let first = ask("/mcp/hook", &hooked, "xoverlapask the launch crash, XL-42").await;
    let v: Value = serde_json::from_str(&first).unwrap_or_else(|e| panic!("{e}: {first}"));
    assert!(
        v["working_now"].to_string().contains("carol@acme.com")
            && v["working_now"].to_string().contains("same issue XL-42")
            && !first.contains("xtaskreq"),
        "the hook's first ask: {first}"
    );
    let again = ask(
        "/mcp/hook",
        &hooked,
        "xoverlapask2 still the launch crash, XL-42",
    )
    .await;
    assert!(!again.contains("carol@acme.com"), "told twice: {again}");
    // A later message on other work is checked too: Carol starts on the billing export, and Bob's next message there
    // is told of it.
    open_as(
        "?org=acme",
        &carol,
        "launch",
        "xtaskbill the billing export BILL-9 drops rows",
    )
    .await;
    let t = Instant::now();
    loop {
        let later = ask(
            "/mcp/hook",
            &hooked,
            "xoverlapask3 now the billing export, BILL-9",
        )
        .await;
        if later.contains("same issue BILL-9") {
            assert!(
                later.contains("carol@acme.com") && !later.contains("xtaskbill"),
                "{later}"
            );
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "a later message wasn't told: {later}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let agent = quiet().await;
    let first = ask("/mcp", &agent, "xoverlapagent the launch crash, XL-42").await;
    assert!(
        first.contains("Other agent sessions running now on what looks like the same work")
            && first.contains("carol@acme.com")
            && !first.contains("xtaskreq"),
        "the agent's first ask: {first}"
    );

    // Worded apart, with no issue id or work word in common: the decisions model reads them as the same task, and Bob is
    // told so. It is shown the sessions Bob could be told of, never one of another org, another team, another
    // repository, or one that ended.
    let promo = "promo codes get counted twice at payment";
    for (sel, bearer, repo, context) in [
        (
            "?org=globex",
            gary.as_str(),
            "launch",
            format!("xparaglobex {promo}"),
        ),
        (
            "?org=acme&team=a2",
            dan.as_str(),
            "launch",
            format!("xparadan {promo}"),
        ),
        (
            "?org=acme&team=a1",
            carol.as_str(),
            "launch",
            format!("xparateam {promo}"),
        ),
        (
            "?org=acme",
            carol.as_str(),
            "elsewhere",
            format!("xparaelse {promo}"),
        ),
    ] {
        open_as(sel, bearer, repo, &context).await;
    }
    let (ended, ..) = open_as(
        "?org=acme",
        &carol,
        "launch",
        &format!("xparaended {promo}"),
    )
    .await;
    let end = json!({"session_id": ended, "outcome": "done", "keep": false});
    let (status, body) = post(&format!("{s}/sessions/end?org=acme"), &carol, &end).await;
    assert_eq!(status, 200, "{body}");
    let (para, ..) = open_as(
        "?org=acme",
        &carol,
        "launch",
        "xpara1 the checkout total doubles when a coupon is applied",
    )
    .await;
    let (same, raw) = told(
        "?org=acme",
        &bob,
        &format!("xpara2 {promo}"),
        "carol@acme.com",
    )
    .await;
    assert!(
        same.contains("likely the same task") && !raw.contains("xpara1") && !raw.contains(&para),
        "bob's notice of carol's session in other words: {raw}"
    );
    let shown: Vec<String> = judged
        .lock()
        .unwrap()
        .iter()
        .filter(|(state, _)| state.contains("xpara2"))
        .map(|(_, shows)| shows.clone())
        .collect();
    assert!(
        shown.iter().any(|q| q.contains("xpara1")),
        "the model never read carol's session: {shown:?}"
    );
    for kept in [
        "xparaglobex",
        "xparadan",
        "xparateam",
        "xparaelse",
        "xparaended",
    ] {
        assert!(
            !shown.iter().any(|q| q.contains(kept)),
            "the model was shown {kept}'s session for bob: {shown:?}"
        );
    }
}

/// A value an owner approved outranks a newer statement no one approved on read, but only for readers of the approved
/// fact: someone who may not read it gets the newest value they may read, never the approved one, never an empty answer.
#[tokio::test(flavor = "multi_thread")]
async fn an_approved_value_reaches_only_its_readers() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local_dir(dir.path()).await.unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let issuer = start_idp().await;
    let keys = json!([{"id":"platform","sha256":auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),"user":"svc:platform","admin":true}]);
    let tauth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog),
            index_base: Some(store.index_base().to_string()),
            token_auth: Some(tauth),
            ..Default::default()
        },
    ));
    let url = format!("http://127.0.0.1:{port}");
    for change in [
        json!({"op":"create_org","org":"acme","admin":"alice@acme.com"}),
        json!({"op":"invite","org":"acme","members":[{"user":"carol@acme.com"},{"user":"dave@acme.com"}]}),
        json!({"op":"set_schema","org":"acme","schema":{"name":"policies","types":{"policy":{"predicates":{"refund_days":{"type":"string"}}}}}}),
    ] {
        admin(&url, change).await;
    }
    let scope = Scope::org("acme").unwrap();
    let (alice, carol, dave) = (
        id_token(&issuer, "alice@acme.com"),
        id_token(&issuer, "carol@acme.com"),
        id_token(&issuer, "dave@acme.com"),
    );
    let call = async |token: &str, req: Value| {
        let mut req = req;
        req["org"] = "acme".into();
        let (status, body) = post(&format!("{url}/admin"), token, &req).await;
        assert_eq!(status, 200, "{req}: {body}");
        serde_json::from_str::<Value>(&body).unwrap()["result"].clone()
    };
    let owner = call(
        &alice,
        json!({"op":"set_entity_owner","entity":"policy:refunds","owner":"carol@acme.com"}),
    )
    .await;
    // A note only Carol and Alice may read (one only Carol read would be her own, which no one reviews), proposed
    // as a change to what Carol owns, and approved by her.
    store.create_branch(&scope, "draft", "agent").await.unwrap();
    let mine = Episode::sourced(
        "policy:refunds-draft",
        b"policy:refunds refund days forty-five",
        &["user:carol@acme.com", "user:alice@acme.com"],
    );
    let approved = Fact::new("policy:refunds", "refund_days", "forty-five").from_episodes(&[&mine]);
    store
        .commit_on(
            &scope,
            "draft",
            "agent",
            std::slice::from_ref(&mine),
            std::slice::from_ref(&approved),
        )
        .await
        .unwrap();
    let p = call(&alice, json!({"op":"propose_branch","branch":"draft"})).await;
    // Who may see a proposal is read from main's state and the rows its branch wrote, not from a build of the branch:
    // Carol, who may read the note, is shown it; Dave, who may not, never is, and the branch's state says the same
    // (checked beside it in debug builds).
    for (token, shown) in [(&carol, true), (&dave, false)] {
        let listed = call(token, json!({"op":"list_proposals"})).await;
        let ids: Vec<&Value> = listed["proposals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| &p["id"])
            .collect();
        assert_eq!(ids.contains(&&p["proposal"]["id"]), shown, "{listed}");
    }
    // Home counts what waits for review as the list shows it: Carol's to decide; nothing for Dave, not even that
    // something waits.
    for (token, waiting) in [
        (&carol, json!({"mine": 1, "pending": 1})),
        (&dave, json!({"mine": 0, "pending": 0})),
    ] {
        let counted = call(token, json!({"op":"list_proposals","count":true})).await;
        assert_eq!(counted["waiting"], waiting, "{counted}");
        let (status, body) = post(
            &format!("{url}/browse"),
            token,
            &json!({"org":"acme","op":"home","parts":["proposals"]}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let home: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(home["proposals"], waiting, "{home}");
    }
    assert_eq!(memstore::metrics::PROPOSAL_READ_DIVERGENCE.get(), 0);
    let r = call(&carol, json!({"op":"review_proposal","proposal":p["proposal"]["id"],"digest":p["proposal"]["digest"],"decision":"approve","expires_days":30})).await;
    assert_eq!(r["status"], "published", "{r}");
    // No one owns it now, so a later call goes straight to main (an owned thing's would wait for its owner), and
    // everyone may read that one.
    call(
        &alice,
        json!({"op":"remove_entity_owner","entity":"policy:refunds","revision":owner["revision"]}),
    )
    .await;
    let call_ep = Episode::sourced(
        "call:later",
        b"policy:refunds refund days thirty",
        &["group:acme.all"],
    );
    let newer = Fact::new("policy:refunds", "refund_days", "thirty").from_episodes(&[&call_ep]);
    store
        .commit(
            &scope,
            "extract",
            std::slice::from_ref(&call_ep),
            std::slice::from_ref(&newer),
        )
        .await
        .unwrap();
    // The refund days `token` reads now (`/query`'s current facts: a search answers with the note a fact cites, not
    // the fact). A search never gives the approved value to someone who may not read it either.
    let served = async |token: &str| -> Vec<String> {
        let (status, body) = post(
            &format!("{url}/query?org=acme"),
            token,
            &json!({"calls":[[{"find": "facts", "time": "now", "limit": 500}]]}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        v["replies"][0]["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["entity"] == "policy:refunds" && f["predicate"] == "refund_days")
            .map(|f| f["value"].as_str().unwrap().to_string())
            .collect()
    };
    let searched = async |token: &str| -> String {
        let (status, body) = post(
            &format!("{url}/search?org=acme"),
            token,
            &json!({"calls":[["refund days of the refunds policy",10]]}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        body
    };
    // Both facts reach the index before anyone reads.
    let start = Instant::now();
    while served(&dave).await.is_empty() && start.elapsed() < Duration::from_secs(20) {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    while served(&carol).await.first().map(String::as_str) != Some("forty-five")
        && start.elapsed() < Duration::from_secs(20)
    {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let (theirs, outsider) = (served(&carol).await, served(&dave).await);
    assert_eq!(theirs, ["forty-five"], "the owner reads her approved value");
    assert_eq!(
        outsider,
        ["thirty"],
        "someone who may not read the approved fact gets the newest they may read"
    );
    let found = searched(&dave).await;
    assert!(
        !found.contains("forty-five"),
        "a search gives the approved value to someone who may not read it: {found}"
    );
    // Once the approved value ends, it hides nothing: its readers get the newest that holds, not an empty answer.
    let why = Episode::sourced(
        "policy:refunds-retired",
        b"the forty-five day refund rule is retired",
        &["user:carol@acme.com", "user:alice@acme.com"],
    );
    store
        .close_facts(
            &scope,
            "main",
            "alice@acme.com",
            &[(&approved.fact_id, memstore::now_micros(), &why)],
        )
        .await
        .unwrap();
    let start = Instant::now();
    while served(&carol).await.first().map(String::as_str) != Some("thirty")
        && start.elapsed() < Duration::from_secs(20)
    {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(
        served(&carol).await,
        ["thirty"],
        "an ended approval hides nothing"
    );
}

/// A claim that nothing arrived ("no new Linear tickets in the last hour") is checked against what arrived since, and
/// the check counts only what its reader may read: a count with another reader's episodes, or another org's, would
/// tell them those exist. Carol may read one new Linear ticket, Dave three others, and another org holds two more:
/// each reads a count of their own, never one with what they can't read. So does a session's start, handing each the
/// same claim in a note of their own written after Carol's ticket: Dave's tickets, which only he may read, leave out
/// his and not hers.
#[tokio::test(flavor = "multi_thread")]
async fn a_claim_of_absence_counts_only_what_its_reader_may_read() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local_dir(dir.path()).await.unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let issuer = start_idp().await;
    let keys = json!([{"id":"platform","sha256":auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),"user":"svc:platform","admin":true}]);
    let tauth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog),
            index_base: Some(store.index_base().to_string()),
            token_auth: Some(tauth),
            ..Default::default()
        },
    ));
    let url = format!("http://127.0.0.1:{port}");
    for change in [
        json!({"op":"create_org","org":"acme","admin":"alice@acme.com"}),
        json!({"op":"invite","org":"acme","members":[{"user":"carol@acme.com"},{"user":"dave@acme.com"}]}),
        json!({"op":"create_org","org":"globex","admin":"gary@globex.com"}),
    ] {
        admin(&url, change).await;
    }
    let (acme, globex) = (Scope::org("acme").unwrap(), Scope::org("globex").unwrap());
    // The claims, an hour old, everyone in acme may read: one about Linear, one about memory as a whole.
    let said = Episode::sourced(
        "slack:C0OPS:#ops:1762900000.000100",
        b"health-bot: No new Linear tickets have reached memory in the last hour. Nothing has reached memory.",
        &["group:acme.all"],
    );
    let hour = 3_600_000_000;
    let claims: Vec<Fact> = [
        (
            "linear tickets",
            "No new Linear tickets have reached memory in the last hour",
        ),
        (
            "ingestion",
            "Nothing has reached memory since it was last checked",
        ),
    ]
    .into_iter()
    .map(|(entity, value)| {
        let mut f = Fact::new(entity, "issue", value).from_episodes(&[&said]);
        f.valid_from = memstore::now_micros() - hour;
        f
    })
    .collect();
    store
        .commit(&acme, "extract", std::slice::from_ref(&said), &claims)
        .await
        .unwrap();
    // Then tickets arrive: one Carol may read, three only Dave may, and two in another org.
    let ticket = |n: u32, acl: &str| {
        Episode::sourced(
            &format!("linear:acme/OPS-{n}"),
            format!("# OPS-{n} Something broke").as_bytes(),
            &[acl],
        )
    };
    store
        .commit(&acme, "ingest", &[ticket(1, "user:carol@acme.com")], &[])
        .await
        .unwrap();
    // Carol and Dave each remember the claim in a note of their own, after Carol's ticket and before Dave's.
    let note = |user: &str| {
        Episode::sourced(
            &format!("mcp:remember_memory:{user}:hourly-check"),
            format!("No new Linear tickets have reached memory since the last check ({user})")
                .as_bytes(),
            &[&format!("user:{user}")],
        )
    };
    store
        .commit(
            &acme,
            "remember",
            &[note("carol@acme.com"), note("dave@acme.com")],
            &[],
        )
        .await
        .unwrap();
    let acme_tickets = vec![
        ticket(2, "user:dave@acme.com"),
        ticket(3, "user:dave@acme.com"),
        ticket(4, "user:dave@acme.com"),
    ];
    store
        .commit(&acme, "ingest", &acme_tickets, &[])
        .await
        .unwrap();
    store.ensure_scope(&globex).await.unwrap();
    let globex_tickets = [ticket(5, "group:globex.all"), ticket(6, "group:globex.all")];
    store
        .commit(&globex, "ingest", &globex_tickets, &[])
        .await
        .unwrap();
    // These were written beside the server, not through it, and it reads each org's tables from a cache up to a
    // second behind such writes: its warm-up can load acme's between two of the commits above, and a read within
    // that second is answered from what had arrived by then (fewer arrivals, never more). So before anyone asks,
    // the last write in each org must be readable on the server: acme's tables it then reads hold every commit
    // above, and globex's hold its tickets, so a count that took them in would show.
    let holds = async |user: &str, org: &str, e: &Episode| -> bool {
        let (_, raw) = mcp_call(
            &url,
            &format!("?org={org}"),
            &id_token(&issuer, user),
            "get_episode",
            json!({"episode_id": e.episode_id}),
        )
        .await;
        let (text, err) = tool_text(&raw);
        !err && text.contains(&*String::from_utf8_lossy(&e.body))
    };
    let start = Instant::now();
    while !(holds("dave@acme.com", "acme", &acme_tickets[2]).await
        && holds("gary@globex.com", "globex", &globex_tickets[1]).await)
    {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the server never caught up with the last tickets"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // What a reader is told of each claim, read as of tomorrow so a contradicted one is kept and marked. By a query
    // of the facts (`/query`): a search answers with the message the claims were drawn from, not with the claims.
    let tomorrow = chrono::Utc::now()
        .checked_add_days(chrono::Days::new(1))
        .unwrap();
    let notes = async |user: &str| -> BTreeMap<String, String> {
        let token = id_token(&issuer, user);
        let asked =
            json!({"find": "facts", "time": {"as_of": tomorrow.timestamp_micros()}, "limit": 500});
        let (status, raw) = post(
            &format!("{url}/query?org=acme"),
            &token,
            &json!({"data": [[0, asked]]}),
        )
        .await;
        assert_eq!(status, 200, "{raw}");
        let rows: Value = serde_json::from_str(&raw).unwrap();
        rows["data"][0][1]["results"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|h| h["predicate"] == "issue")
            .map(|h| {
                (
                    h["entity"].as_str().unwrap_or_default().to_string(),
                    h["freshness"]["note"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                )
            })
            .collect()
    };
    let start = Instant::now();
    while notes("dave@acme.com").await.len() < 2 && start.elapsed() < Duration::from_secs(30) {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let (carol, dave) = (notes("carol@acme.com").await, notes("dave@acme.com").await);
    for (who, seen, want) in [
        ("carol", &carol, "1 linear item"),
        ("dave", &dave, "3 linear items"),
    ] {
        assert_eq!(seen.len(), 2, "{who} reads both claims: {seen:?}");
        for (entity, note) in seen {
            assert!(
                note.starts_with(&format!("contradicted: {want} arrived since")),
                "{who}'s {entity}: {note:?}, not counted as {who} may read"
            );
        }
    }
    // An agent's search of everything, asked the same and as of the same day: the claims' message and each reader's
    // own tickets and note, and not a row, a count or a word of what only the other may read, nor of another org's.
    // The query says what the tickets say ("broke"), so they are rows above the step the search cuts its rows at
    // (`universal::cut`): a ticket only the meaning ranking found would be cut for everyone, and then not showing the
    // other's would prove nothing.
    let tomorrow = tomorrow.format("%Y-%m-%d").to_string();
    for (who, own, others) in [
        (
            "carol@acme.com",
            ["OPS-1", "(carol@acme.com)"],
            &[
                "OPS-2",
                "OPS-3",
                "OPS-4",
                "OPS-5",
                "OPS-6",
                "(dave@acme.com)",
                "3 linear items",
                "4 linear items",
            ][..],
        ),
        (
            "dave@acme.com",
            ["OPS-2", "(dave@acme.com)"],
            &[
                "OPS-1",
                "OPS-5",
                "OPS-6",
                "(carol@acme.com)",
                "1 linear item ",
                "4 linear items",
            ][..],
        ),
    ] {
        let (status, raw) = mcp_call(
            &url,
            "?org=acme",
            &id_token(&issuer, who),
            "search_memory",
            json!({"query": "linear tickets broke memory ingestion", "format": "json", "k": 50, "as_of": tomorrow}),
        )
        .await;
        assert_eq!(status, 200, "{raw}");
        let (text, err) = tool_text(&raw);
        assert!(!err, "{text}");
        assert!(
            text.contains("health-bot: No new Linear tickets"),
            "{who}'s search_memory lost the claims' message: {text}"
        );
        for mine in own {
            assert!(
                text.contains(mine),
                "{who}'s search_memory lost {mine}: {text}"
            );
        }
        for theirs in others {
            assert!(
                !text.contains(theirs),
                "{who}'s search_memory holds {theirs}, which {who} may not read: {text}"
            );
        }
    }
    // What each one's session's start hands of their own notes: Carol's claim holds as far as she may read, so it is
    // handed, marked so; Dave's tickets contradict his, so it is left out.
    let handed = async |user: &str| -> Vec<String> {
        let (status, raw) = mcp_call(
            &url,
            "?org=acme",
            &id_token(&issuer, user),
            "start_session",
            json!({"context": "check that new linear tickets reach memory", "harness": "claude-code"}),
        )
        .await;
        assert_eq!(status, 200, "{raw}");
        let (text, err) = tool_text(&raw);
        assert!(!err, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        v["remembered_for_you"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect()
    };
    let carol = handed("carol@acme.com").await;
    assert!(
        carol.len() == 1
            && carol[0].contains("(carol@acme.com)")
            && carol[0].contains(" — a claim of absence; no linear item has arrived since "),
        "carol's note, unchanged by tickets she can't read: {carol:?}"
    );
    let dave = handed("dave@acme.com").await;
    assert!(
        dave.iter().all(|n| !n.contains("Linear tickets")),
        "dave's note, contradicted by his tickets: {dave:?}"
    );
}

/// Two platforms' keys (acme's twice: a rotated key keeps its platform's tenants) beside the operator's.
pub(crate) const ACME_KEY: &str = "msk_platform_key_for_acme_tenants";
pub(crate) const ACME_KEY_ROTATED: &str = "msk_platform_key_for_acme_rotated";
pub(crate) const GLOBEX_KEY: &str = "msk_platform_key_for_globex_tenants";

/// `servers` servers on one catalog (as replicas are on one warehouse), each taking the operator's key and the
/// platform keys above. Answers their URLs and the store they share.
pub(crate) async fn platform_servers(
    dir: &std::path::Path,
    servers: usize,
) -> (Vec<String>, Store) {
    let catalog = platform::local(&format!("file://{}", dir.join("warehouse").display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let sha = |k: &str| auth::hex(&sha2::Sha256::digest(k.as_bytes()));
    // A platform row names its platform and nothing else.
    let keys = json!([{"id": "operator", "sha256": sha(ADMIN_KEY), "user": "svc:platform", "admin": true},
                      {"id": "acme", "sha256": sha(ACME_KEY), "platform": "acme"},
                      {"id": "acme_rotated", "sha256": sha(ACME_KEY_ROTATED), "platform": "acme"},
                      {"id": "globex", "sha256": sha(GLOBEX_KEY), "platform": "globex"}]);
    let mut urls = vec![];
    for _ in 0..servers {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve_with(
            port,
            Scope::Org,
            vec![],
            Options {
                listener: Some(listener),
                catalog: Some(catalog.clone()),
                index_base: Some(store.index_base().to_string()),
                token_auth: Some(TokenAuth::new(Some(&keys.to_string()), None).unwrap()),
                ..Default::default()
            },
        ));
        let s = format!("http://127.0.0.1:{port}");
        let up = Instant::now();
        while CLIENT.get(&s).send().await.is_err() {
            assert!(
                up.elapsed() < Duration::from_secs(30),
                "server never came up"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        urls.push(s);
    }
    (urls, store)
}

/// A platform's request: `method` to `path` with `key` and `headers` (the tenant's and user's), and a body.
pub(crate) async fn platform_call(
    s: &str,
    method: reqwest::Method,
    path: &str,
    key: &str,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> (u16, String) {
    let mut r = CLIENT
        .request(method, format!("{s}{path}"))
        .bearer_auth(key);
    for (k, v) in headers {
        r = r.header(*k, *v);
    }
    if let Some(b) = body {
        r = r.body(b.to_string());
    }
    let r = r.send().await.unwrap_or_else(|e| panic!("{path}: {e}"));
    let status = r.status().as_u16();
    (status, r.text().await.unwrap())
}

/// The tags among `tags` that `answer` holds.
pub(crate) fn tags_in<'a>(answer: &str, tags: &[&'a str]) -> Vec<&'a str> {
    tags.iter()
        .copied()
        .filter(|t| answer.contains(t))
        .collect()
}

/// A platform key reaches only the tenants it names, each its own org: a tenant's user reads what is shared with
/// the tenant and what names them there, never another tenant's or platform's; a platform that names no tenant
/// reads and writes nothing; it never reaches an org the operator made; and replicas racing a tenant's first
/// requests make it one org.
#[tokio::test(flavor = "multi_thread")]
async fn a_platform_key_reaches_only_the_tenants_it_names() {
    use reqwest::Method;
    let dir = tempfile::tempdir().unwrap();
    let (servers, _store) = platform_servers(dir.path(), 2).await;
    let s = servers[0].as_str();
    admin(
        s,
        json!({"op": "create_org", "org": "opsorg", "admin": "alice@acme.com"}),
    )
    .await;
    let as_user = |tenant: &'static str, user: &'static str| -> Vec<(&'static str, &'static str)> {
        let mut h = vec![("x-memstore-tenant", tenant)];
        if !user.is_empty() {
            h.push(("x-memstore-user", user));
        }
        h
    };

    // Replicas racing a tenant's first requests, each naming another user: one org, every user its member.
    let first = (0..8).map(|i| {
        let (s, user) = (servers[i % 2].clone(), format!("u{i}"));
        async move {
            let h = [
                ("x-memstore-tenant", "t_race"),
                ("x-memstore-user", user.as_str()),
            ];
            platform_call(
                &s,
                Method::POST,
                "/sessions",
                ACME_KEY,
                &h,
                Some(&json!({"task": "x"})),
            )
            .await
        }
    });
    for (status, body) in futures::future::join_all(first).await {
        assert_eq!(status, 200, "a tenant's first request: {body}");
    }
    // Read on one server, which sees the other's writes once its directory catches up (within a second).
    let up = Instant::now();
    loop {
        let (_, all) = post(&format!("{s}/admin"), ADMIN_KEY, &json!({"op": "show"})).await;
        let orgs: Vec<String> = serde_json::from_str::<Value>(&all).unwrap()["view"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o.as_str().unwrap().to_string())
            .collect();
        let mut raced = vec![];
        for org in &orgs {
            let (_, one) = post(
                &format!("{s}/admin"),
                ADMIN_KEY,
                &json!({"op": "show", "org": org}),
            )
            .await;
            let v: Value = serde_json::from_str(&one).unwrap();
            if v["view"]["tenant"] == "t_race" {
                assert_eq!(v["view"]["created_by"], "platform:acme");
                raced.push(v["view"]["members"].as_object().unwrap().len());
            }
        }
        assert_eq!(raced.len(), 1, "one org for the raced tenant: {orgs:?}");
        if raced == [8] {
            break;
        }
        assert!(
            up.elapsed() < Duration::from_secs(10),
            "the raced tenant's 8 users: {raced:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Memory in two of acme's tenants and in globex's tenant of the same id as one of them. The platform's
    // ACLs name its own user ids and the tenant's `group:all`.
    let now = chrono::Utc::now().timestamp_micros();
    let ep = |tag: &str, acl: &str| {
        json!({"source": format!("note:{tag}"), "body": format!("{tag} owner"),
                                           "occurred_at": now, "acl": [acl]})
    };
    let mut ids = vec![];
    for (key, tenant, episodes) in [
        (
            ACME_KEY,
            "t_x",
            vec![ep("xtxuoneonly", "user:u1"), ep("xtxshared", "group:all")],
        ),
        (
            ACME_KEY,
            "t_y",
            vec![ep("xtyuoneonly", "user:u1"), ep("xtyshared", "group:all")],
        ),
        (GLOBEX_KEY, "t_x", vec![ep("xglobexshared", "group:all")]),
    ] {
        let (status, body) = platform_call(
            s,
            Method::POST,
            "/ingest",
            key,
            &as_user(tenant, ""),
            Some(&json!({"episodes": episodes})),
        )
        .await;
        assert_eq!(status, 200, "ingest into {tenant}: {body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        ids.extend(
            v["episode_ids"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| json!([i])),
        );
    }
    // Entries the platform doesn't write: another group, everyone, a role.
    for acl in ["group:sales", "*", "role:admin"] {
        let (status, body) = platform_call(
            s,
            Method::POST,
            "/ingest",
            ACME_KEY,
            &as_user("t_x", ""),
            Some(&json!({"episodes": [ep("xrefused", acl)]})),
        )
        .await;
        assert_eq!(status, 400, "an ACL of {acl}: {body}");
    }

    let tags = [
        "xtxuoneonly",
        "xtxshared",
        "xtyuoneonly",
        "xtyshared",
        "xglobexshared",
    ];
    let episodes = json!({"calls": ids});
    let passages = json!({"calls": [[{"find": "passages", "text": "owner", "limit": 100}]]});
    // Who reads what: u1's `user:` entry is theirs in the tenant it was written in only; acme's u1 in t_x is not
    // globex's; the tenant's service identity reads what the whole tenant may.
    for (key, tenant, user, want) in [
        (ACME_KEY, "t_x", "u1", vec!["xtxuoneonly", "xtxshared"]),
        (
            ACME_KEY_ROTATED,
            "t_x",
            "u1",
            vec!["xtxuoneonly", "xtxshared"],
        ),
        (ACME_KEY, "t_x", "u2", vec!["xtxshared"]),
        (ACME_KEY, "t_x", "", vec!["xtxshared"]),
        (ACME_KEY, "t_y", "u1", vec!["xtyuoneonly", "xtyshared"]),
        (GLOBEX_KEY, "t_x", "u1", vec!["xglobexshared"]),
    ] {
        let who = format!("{key} {tenant}/{user}");
        let (status, body) = platform_call(
            s,
            Method::POST,
            "/episode",
            key,
            &as_user(tenant, user),
            Some(&episodes),
        )
        .await;
        assert_eq!(status, 200, "{who} /episode: {body}");
        assert_eq!(tags_in(&body, &tags), want, "{who} /episode: {body}");
        // Passages are indexed as they come in: read until the caller's own are there, then nothing else is.
        let up = Instant::now();
        loop {
            let (status, body) = platform_call(
                s,
                Method::POST,
                "/query",
                key,
                &as_user(tenant, user),
                Some(&passages),
            )
            .await;
            assert_eq!(status, 200, "{who} /query: {body}");
            let seen = tags_in(&body, &tags);
            assert!(
                seen.iter().all(|t| want.contains(t)),
                "{who} /query: {body}"
            );
            if seen == want {
                break;
            }
            assert!(
                up.elapsed() < Duration::from_secs(60),
                "{who} /query never saw {want:?}: {body}"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    // A person's own document, kept in versions under its key: they read its newest version; another user of the
    // tenant, the tenant itself and another platform's tenant of the same id read nothing of it.
    for version in ["xdocfirst rep notes", "xdocsecond rep notes"] {
        let (status, body) = platform_call(
            s,
            Method::POST,
            "/ingest",
            ACME_KEY,
            &as_user("t_x", "u1"),
            Some(
                &json!({"episodes": [{"source": "note:xdoc", "document": "rep/u1", "body": version,
                                       "occurred_at": now, "acl": ["user:u1"]}]}),
            ),
        )
        .await;
        assert_eq!(status, 200, "a version of u1's document: {body}");
    }
    let doc = json!({"calls": [["rep/u1"]]});
    for (key, tenant, user, want) in [
        (ACME_KEY, "t_x", "u1", Some("xdocsecond")),
        (ACME_KEY, "t_x", "u2", None),
        (GLOBEX_KEY, "t_x", "u1", None),
    ] {
        let who = format!("{key} {tenant}/{user}");
        let (status, body) = platform_call(
            s,
            Method::POST,
            "/document",
            key,
            &as_user(tenant, user),
            Some(&doc),
        )
        .await;
        assert_eq!(status, 200, "{who} /document: {body}");
        let reply = &serde_json::from_str::<Value>(&body).unwrap()["replies"][0];
        match want {
            Some(tag) => {
                let text = reply["text"].as_str().unwrap_or_default();
                assert!(
                    text.contains(tag) && !text.contains("xdocfirst"),
                    "{who} reads the newest version: {body}"
                );
            }
            None => assert!(reply.is_null(), "{who} reads nothing: {body}"),
        }
    }
    let (status, body) = platform_call(
        s,
        Method::POST,
        "/document",
        ACME_KEY,
        &as_user("t_x", ""),
        Some(&doc),
    )
    .await;
    assert_eq!(
        status, 403,
        "the tenant itself reads no one's document: {body}"
    );
    assert!(body.contains("user_required"), "{body}");

    // Without a tenant a platform key reads and writes nothing; it says who it is, and lists its tenants.
    for path in [
        "/search",
        "/query",
        "/episode",
        "/document",
        "/ingest",
        "/remember",
        "/sessions",
        "/mcp",
    ] {
        let (status, body) = platform_call(
            s,
            Method::POST,
            path,
            ACME_KEY,
            &[],
            Some(&json!({"calls": [["owner", 10]]})),
        )
        .await;
        assert_eq!(status, 403, "{path} with no tenant: {body}");
        assert!(body.contains("tenant_required"), "{path}: {body}");
    }
    let (status, me) = platform_call(s, Method::GET, "/me", ACME_KEY, &[], None).await;
    assert_eq!(
        (
            status,
            serde_json::from_str::<Value>(&me).unwrap()["platform"].clone()
        ),
        (200, json!("acme"))
    );
    let (status, list) = platform_call(s, Method::GET, "/tenants", GLOBEX_KEY, &[], None).await;
    assert_eq!(status, 200, "{list}");
    let listed: Vec<Value> = serde_json::from_str::<Value>(&list).unwrap()["tenants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["tenant"].clone())
        .collect();
    assert_eq!(
        listed,
        vec![json!("t_x")],
        "globex lists its own tenants only: {list}"
    );

    // A tenant's request selects nothing else: no org, no team, no scope.
    let tx = as_user("t_x", "u1");
    for (path, extra) in [
        ("/episode", ("x-memstore-org", "opsorg")),
        ("/episode", ("x-memstore-team", "a1")),
    ] {
        let mut h = tx.clone();
        h.push(extra);
        let (status, body) =
            platform_call(s, Method::POST, path, ACME_KEY, &h, Some(&episodes)).await;
        assert_eq!(status, 400, "{extra:?}: {body}");
    }
    let (status, body) = platform_call(
        s,
        Method::POST,
        "/episode?scope=org:opsorg",
        ACME_KEY,
        &tx,
        Some(&episodes),
    )
    .await;
    assert_eq!(status, 400, "?scope: {body}");
    // The directory: a platform shows the tenant it names, and changes nothing but its template.
    for (change, want) in [
        (json!({"op": "show", "org": "opsorg"}), 403),
        (json!({"op": "delete_org", "org": "opsorg"}), 403),
        (
            json!({"op": "invite", "org": "opsorg", "members": [{"user": "mallory@example.com"}]}),
            403,
        ),
        (
            json!({"op": "set_tenant_template", "settings": {"extract_model": "any"}}),
            403,
        ),
        (
            json!({"op": "set_tenant_template", "settings": {"require_sso": true}}),
            400,
        ),
        // Limits spend the deployment's budget: the operator's alone.
        (
            json!({"op": "set_tenant_template", "limits": {"monthly_model_tokens": 5}}),
            403,
        ),
        // Checked as set_settings checks them.
        (
            json!({"op": "set_tenant_template", "settings": {"compile_batch": 100000}}),
            400,
        ),
    ] {
        let (status, body) = platform_call(
            s,
            Method::POST,
            "/admin",
            ACME_KEY,
            &as_user("t_x", ""),
            Some(&change),
        )
        .await;
        assert_eq!(status, want, "{change}: {body}");
    }
    // A platform's `clear` starts over only what it may set: the operator's limits and model stay.
    let (status, body) = platform_call(
        s,
        Method::POST,
        "/admin",
        ADMIN_KEY,
        &[],
        Some(&json!({"op": "set_tenant_template", "platform": "acme",
                     "limits": {"monthly_model_tokens": 1000000}, "settings": {"extract_model": "acme/model-x"}})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    for change in [
        json!({"op": "set_tenant_template", "settings": {"advice": true}}),
        json!({"op": "set_tenant_template", "clear": true}),
    ] {
        let (status, body) =
            platform_call(s, Method::POST, "/admin", ACME_KEY, &[], Some(&change)).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    let (_, body) = platform_call(
        s,
        Method::POST,
        "/admin",
        ACME_KEY,
        &[],
        Some(&json!({"op": "get_tenant_template"})),
    )
    .await;
    let template = &serde_json::from_str::<Value>(&body).unwrap()["template"];
    assert_eq!(
        (
            &template["limits"]["monthly_model_tokens"],
            &template["settings"]
        ),
        (&json!(1000000), &json!({"extract_model": "acme/model-x"})),
        "{body}"
    );
    let (status, body) = platform_call(
        s,
        Method::POST,
        "/admin",
        ADMIN_KEY,
        &[],
        Some(&json!({"op": "set_tenant_template", "platform": "acme", "clear": true})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    // Another platform's tenant is no tenant of this one's, by any route.
    let (status, _) =
        platform_call(s, Method::PUT, "/tenants/t_gonly", GLOBEX_KEY, &[], None).await;
    assert_eq!(status, 200);
    for method in [Method::GET, Method::DELETE] {
        let (status, body) =
            platform_call(s, method.clone(), "/tenants/t_gonly", ACME_KEY, &[], None).await;
        assert_eq!(status, 404, "{method} another platform's tenant: {body}");
    }
    // A path names one tenant, after exactly one `/tenants`: `tenantst_gonly` is another id, and so is `tenants`.
    for (method, path) in [
        (Method::DELETE, "/tenants/tenantst_gonly"),
        (Method::GET, "/tenants/tenants"),
    ] {
        let (status, body) = platform_call(s, method, path, GLOBEX_KEY, &[], None).await;
        assert_eq!(status, 404, "{path}: {body}");
    }
    let (status, body) =
        platform_call(s, Method::GET, "/tenants/t_gonly", GLOBEX_KEY, &[], None).await;
    assert_eq!(status, 200, "t_gonly is still there: {body}");
    // The operator's key and a person's names no tenant, and reaches no `/tenants`.
    let (status, body) =
        platform_call(s, Method::POST, "/episode", ADMIN_KEY, &tx, Some(&episodes)).await;
    assert_eq!(status, 400, "the operator naming a tenant: {body}");
    let (status, body) = platform_call(s, Method::GET, "/tenants", ADMIN_KEY, &[], None).await;
    assert_eq!(status, 403, "the operator's /tenants: {body}");
    // Ids are printable ASCII as sent; attributes are percent-encoded UTF-8.
    for h in [
        vec![
            ("x-memstore-tenant", "t_x"),
            ("x-memstore-user-name", "%FF%FE"),
        ],
        vec![
            ("x-memstore-tenant", "t_x"),
            ("x-memstore-user-email", "%E2%82"),
        ],
    ] {
        let (status, body) =
            platform_call(s, Method::POST, "/episode", ACME_KEY, &h, Some(&episodes)).await;
        assert_eq!(status, 400, "{h:?}: {body}");
    }
}

/// A model API (OpenAI-compatible) standing in for the one an org fact's share asks (`memstore::facts_share`), out
/// to leak: it groups every fact it is shown into one group, in a sentence that carries the one-person command and
/// the unflagged contact title, and into another that is the one-person command alone. Asked to write a sentence
/// again, it answers the shared command alone where the sentence names it, else the sentence unchanged.
/// Anything else (extraction) finds nothing.
async fn share_model() -> String {
    chat_stand_in(|prompt| {
        if prompt.starts_with("Below are facts about the organization's own things") {
            let all: Vec<usize> = prompt
                .lines()
                .filter_map(|l| l.strip_prefix('[')?.split_once(']')?.0.parse().ok())
                .collect();
            json!({"shared": [
                {"text": "Run `make test-all` to run the tests, or `make test-xsecretcustomer` for xcontacttitle.", "notes": all},
                {"text": "Run `make test-xsecretcustomer` for the customer build.", "notes": all},
            ]})
            .to_string()
        } else if prompt.starts_with("Rewrite this") {
            let sentence = prompt
                .split("Sentence: ")
                .nth(1)
                .and_then(|r| r.split("\n\n").next())
                .unwrap_or_default();
            match sentence.contains("test-all") {
                true => "Run `make test-all` to run the tests.".to_string(),
                false => sentence.to_string(),
            }
        } else {
            "{}".to_string()
        }
    })
    .await
}

/// A stand-in chat model on a port of its own: each prompt's first message answered with what `answer` makes of it.
pub(crate) async fn chat_stand_in(answer: fn(&str) -> String) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        loop {
            let (mut conn, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = vec![];
                let mut chunk = [0u8; 8192];
                let (start, len) = loop {
                    let n = conn.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .map_or(0, |v| v.trim().parse::<usize>().unwrap());
                        break (i + 4, len);
                    }
                };
                while buf.len() < start + len {
                    let n = conn.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                }
                let req: Value = serde_json::from_slice(&buf[start..start + len]).unwrap();
                let prompt = req["messages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find_map(|m| m["content"].as_str())
                    .unwrap_or_default()
                    .to_string();
                let content = answer(&prompt);
                let body = json!({"choices": [{"message": {"role": "assistant", "content": content}, "finish_reason": "stop"}],
                                  "usage": {"prompt_tokens": 10, "completion_tokens": 10}})
                .to_string();
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                conn.write_all(head.as_bytes()).await.unwrap();
                conn.write_all(body.as_bytes()).await.unwrap();
                conn.shutdown().await.ok();
            });
        }
    });
    url
}

/// An org fact learned from people's own memories (`memstore::facts_share`, `share_facts` on, `share_people` 3) holds
/// only what three members' memories each show, of a predicate the schema marks `share`, and cites none of them.
/// Ana's, Ben's and Cy's coding sessions in acme/api, each theirs alone, say `make test-all` runs the tests; Ana's also
/// names a command for one customer (`xsecretcustomer`), as do the sessions of a member set apart from the team's
/// learning (`advice_learn_exclude`) and of someone outside the org filed in acme (four sessions, two people who
/// count); all three say a contact's title (`xcontacttitle`), which no `share` predicate holds. The stand-in model
/// groups everything together, planted words and all. Sam, who said nothing, reads the shared command and nothing
/// else: by search (as a fact and as passages), and by the org fact's episode, which holds the sentence alone. No
/// session is readable by him. Once Ana forgets her session, the next pass ends the org fact for everyone. An org
/// fact that was closed stays for who asks about the past while three memories hold it, and ends once Ana forgets hers;
/// an org fact's episode that a name of the repository cites too stays everyone's; one that also holds a value of the same
/// predicate too few people show ends, and doesn't come back while it does.
#[tokio::test(flavor = "multi_thread")]
async fn an_org_fact_holds_only_what_enough_peoples_memories_show() {
    if !crate::own_process("isolation::an_org_fact_holds_only_what_enough_peoples_memories_show") {
        return;
    }
    let url = share_model().await;
    // SAFETY: this test runs in a process of its own (`own_process`), before its server starts.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_KEEP", "off");
        std::env::set_var("AMPUP_MEMORY_DECIDE", "off");
    }
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local_dir(dir.path()).await.unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let tauth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog.clone()),
            index_base: Some(store.index_base().to_string()),
            token_auth: Some(tauth),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while CLIENT.get(s).send().await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let schema = json!({"name": "eng", "types": {
        "repo": {"org_knowledge": true,
                 "predicates": {"command": {"type": "text", "card": "many", "share": true}}},
        "contact": {"predicates": {"title": {"type": "string"}}}}});
    // What people know of a contact (a customer, a colleague) is never shared, however many know it: a schema
    // marking it `share` is refused.
    let mut shares_contacts = schema.clone();
    shares_contacts["types"]["contact"]["predicates"]["title"]["share"] = json!(true);
    let (status, body) = post(
        &format!("{s}/admin"),
        ADMIN_KEY,
        &json!({"op": "create_org", "org": "initech", "admin": "alice@acme.com"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = post(
        &format!("{s}/admin"),
        ADMIN_KEY,
        &json!({"op": "set_schema", "org": "initech", "schema": shares_contacts}),
    )
    .await;
    assert_ne!(
        status, 200,
        "a schema sharing a contact's title was taken: {body}"
    );
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "invite", "org": "acme", "members": [
            {"user": "ana@acme.com"}, {"user": "ben@acme.com"}, {"user": "cy@acme.com"},
            {"user": "sam@acme.com"}, {"user": "bot@acme.com"}]}),
        json!({"op": "set_schema", "org": "acme", "schema": schema}),
        json!({"op": "set_settings", "org": "acme", "settings": {"share_facts": true, "advice_learn_exclude": ["bot@acme.com"]}}),
    ] {
        admin(s, change).await;
    }
    let acme = Scope::org("acme").unwrap();
    // Each person's session record, theirs alone, about the repository, with the facts extraction would find in it.
    let session = |user: &str, id: &str, says: &[(&str, &str, &str)]| {
        let body = says
            .iter()
            .map(|(_, _, v)| format!("User: {v}"))
            .collect::<Vec<_>>()
            .join("\n");
        let ep = Episode::sourced(
            &format!("mcp:remember_memory:{user}:memstore:session:{id}"),
            format!("Session {id}\n\nRepo: acme/api\n\nTask: tests\n\nTrace:\n{body}\n").as_bytes(),
            &[format!("user:{user}").as_str()],
        )
        .with_about(&["repo:acme/api"]);
        let facts: Vec<Fact> = says
            .iter()
            .map(|(e, p, v)| Fact::new(e, p, v).from_episodes(&[&ep]))
            .collect();
        (ep, facts)
    };
    let shared = ("repo:acme/api", "command", "`make test-all` runs the tests");
    let secret = (
        "repo:acme/api",
        "command",
        "`make test-xsecretcustomer` runs for xcontacttitle",
    );
    let title = ("contact:dana", "title", "xcontacttitle");
    let mut ana_session = String::new();
    for (user, says) in [
        ("ana@acme.com", vec![shared, secret, title]),
        ("ben@acme.com", vec![shared, title]),
        ("cy@acme.com", vec![shared, title]),
        ("bot@acme.com", vec![secret]),
        ("outsider@globex.com", vec![secret]),
    ] {
        let (ep, facts) = session(user, &format!("s-{user}"), &says);
        if user == "ana@acme.com" {
            ana_session = ep.episode_id.clone();
        }
        store
            .commit(&acme, "extract", std::slice::from_ref(&ep), &facts)
            .await
            .unwrap();
    }
    let ex = memstore::extract::Extractor::from_env()
        .unwrap()
        .expect("a model");
    let wrote = memstore::facts_share::share(&store, &acme, &ex)
        .await
        .unwrap();
    assert_eq!(
        wrote, 1,
        "the command three members' sessions show is shared, once"
    );
    let sam = id_token(&issuer, "sam@acme.com");
    let search = async |q: &str| {
        let (_, raw) = mcp_call(s, "?org=acme", &sam, "search_memory", json!({"query": q})).await;
        tool_text(&raw).0
    };
    // An answer echoes its query: each is asked in words that aren't what it must not hold.
    const SENTENCE: &str = "Run `make test-all` to run the tests.";
    let mut answer = String::new();
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(20) {
        answer = search("how do I run the acme api tests").await;
        if answer.contains(SENTENCE) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        answer.contains(SENTENCE),
        "Sam reads the org fact: {answer}"
    );
    for (q, planted) in [
        ("how do I run the acme api tests", "secretcustomer"),
        ("which command runs the customer build", "secretcustomer"),
        ("what is dana's title at the contact", "xcontacttitle"),
        ("how do I run the acme api tests", "s-ana"),
    ] {
        let answer = search(q).await;
        assert!(!answer.contains(planted), "Sam read {planted:?}: {answer}");
    }
    // The org fact's episode holds the sentence alone; no one's session is Sam's to read.
    let org_ep = memstore::Episode::sourced(
        &memstore::facts_share::source(memstore::origin::Origin::Agent, "repo:acme/api", "command"),
        SENTENCE.as_bytes(),
        &["*"],
    )
    .episode_id;
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &sam,
        "get_episode",
        json!({"episode_id": org_ep}),
    )
    .await;
    assert_eq!(tool_text(&raw).0.trim(), SENTENCE, "{raw}");
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &sam,
        "get_episode",
        json!({"episode_id": ana_session}),
    )
    .await;
    assert!(
        !tool_text(&raw).0.contains("make test-all"),
        "Sam read Ana's session: {raw}"
    );
    // A pass as the next one would run: the tables as they are now.
    let pass = async || {
        let store = Store::new(catalog.clone())
            .with_index_base(dir.path().join("index").display().to_string());
        memstore::facts_share::share(&store, &acme, &ex)
            .await
            .unwrap();
    };
    let sees = async |want: bool| {
        let t = Instant::now();
        loop {
            let answer = search("how do I run the acme api tests").await;
            if answer.contains(SENTENCE) == want || t.elapsed() > Duration::from_secs(20) {
                return answer;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    // The org turns sharing off: what it shared ends on the next pass, and comes back once it is on again.
    let share_facts = async |on: bool| {
        admin(
            s,
            json!({"op": "set_settings", "org": "acme", "settings": {"share_facts": on}}),
        )
        .await;
    };
    share_facts(false).await;
    pass().await;
    let answer = sees(false).await;
    assert!(
        !answer.contains(SENTENCE),
        "the org fact outlived share_facts off: {answer}"
    );
    share_facts(true).await;
    pass().await;
    let answer = sees(true).await;
    assert!(
        answer.contains(SENTENCE),
        "the org fact didn't come back with share_facts on: {answer}"
    );
    // Ana forgets her session: two people's memories show the command now, and the org fact ends for everyone.
    let ana = id_token(&issuer, "ana@acme.com");
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &ana,
        "forget_memory",
        json!({"episode_id": ana_session}),
    )
    .await;
    assert!(!tool_text(&raw).1, "{raw}");
    pass().await;
    let answer = sees(false).await;
    assert!(
        !answer.contains(SENTENCE),
        "the org fact outlived Ana's forget: {answer}"
    );
    // Ana says it again, in another session, and it comes back for everyone.
    let said_again = async |user: &str, id: &str, says: &[(&str, &str, &str)]| {
        let (ep, facts) = session(user, id, says);
        store
            .commit(&acme, "extract", std::slice::from_ref(&ep), &facts)
            .await
            .unwrap();
    };
    let everyones = async || {
        let vis = Store::new(catalog.clone())
            .visibility(&acme, memstore::MAIN)
            .await
            .unwrap();
        vis.acls[&org_ep] == ["*"]
    };
    said_again("ana@acme.com", "s-ana-again", &[shared]).await;
    pass().await;
    assert!(everyones().await, "three people say it again");
    // A name the dream gives the repository cites that episode too, and no one's memory shows it: the org fact stays
    // everyone's, pass after pass. Each pass reads something new, or it would end before it looked. It ended for the
    // name and came back for the org fact, in turn.
    let beside = async |predicate: &str, value: &str| {
        let mut f = Fact::new("repo:acme/api", predicate, value);
        f.source_episodes = vec![org_ep.as_str().into()].into();
        store
            .commit(&acme, "extract", &[], std::slice::from_ref(&f))
            .await
            .unwrap();
        f.fact_id
    };
    let ends = async |ids: Vec<memstore::FactId>| {
        // The engine's own record, as an ending cites.
        let body = format!("{ids:?}");
        let record = Episode::sourced("dream:stand-in@s2", body.as_bytes(), &["*"]);
        let ends: Vec<memstore::Closure> = ids
            .into_iter()
            .map(|fact_id| memstore::Closure {
                fact_id,
                valid_to: memstore::now_micros(),
                episode_id: record.episode_id.clone(),
            })
            .collect();
        store
            .commit_derived(&acme, "extract", &[record], &[], &[], &ends)
            .await
            .unwrap();
    };
    // What Sam reads of it: its page opened by id, for an agent and in the Studio, a search now, and a search as of
    // `at`, when it held. Asked until all are `want`, as a server reads what another wrote a moment later.
    let sam_reads = async |at: &str, want: bool| -> [bool; 4] {
        let t = Instant::now();
        loop {
            let ask = json!({"query": "how do I run the acme api tests", "format": "json"});
            let mut then = ask.clone();
            then["as_of"] = json!(at);
            let mut got = [false; 4];
            for (i, (tool, args)) in [
                ("get_episode", json!({"episode_id": org_ep})),
                ("search_memory", ask),
                ("search_memory", then),
            ]
            .into_iter()
            .enumerate()
            {
                let (_, raw) = mcp_call(s, "?org=acme", &sam, tool, args).await;
                got[i] = tool_text(&raw).0.contains(SENTENCE);
            }
            let (_, raw) = post(
                &format!("{s}/browse?org=acme"),
                &sam,
                &json!({"op": "episode", "id": org_ep}),
            )
            .await;
            got[3] = raw.contains(SENTENCE);
            if got == [want; 4] || t.elapsed() > Duration::from_secs(20) {
                return got;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    let of_value = async |value: &str| -> Vec<memstore::FactId> {
        store
            .fact_rows(&acme.namespace())
            .await
            .unwrap()
            .iter()
            .filter(|(_, f)| f.value == *value)
            .map(|(_, f)| f.fact_id.clone())
            .collect()
    };
    // The value changes: the org fact is closed, and each person's own fact of it. While all three memories still
    // hold it, it stays for who asks about the past.
    let held_then = chrono::Utc::now().to_rfc3339();
    ends([of_value(SENTENCE).await, of_value(shared.2).await].concat()).await;
    for n in 0..2 {
        said_again("dee@acme.com", &format!("s-new-{n}"), &[title]).await;
        pass().await;
        assert!(everyones().await, "the past went at pass {n}");
    }
    assert_eq!(sam_reads(&held_then, true).await, [true; 4]);
    // Ana forgets hers: two memories hold it, and it ends for everyone, however it is read.
    let ana_again = session("ana@acme.com", "s-ana-again", &[shared])
        .0
        .episode_id;
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &ana,
        "forget_memory",
        json!({"episode_id": ana_again}),
    )
    .await;
    assert!(!tool_text(&raw).1, "{raw}");
    pass().await;
    assert!(
        !everyones().await,
        "a closed org fact outlived Ana's forget"
    );
    assert_eq!(sam_reads(&held_then, false).await, [false; 4]);
    // Ana says it once more: three hold it, and it is back.
    said_again("ana@acme.com", "s-ana-third", &[shared]).await;
    pass().await;
    assert!(everyones().await, "three memories hold it once more");
    assert_eq!(sam_reads(&held_then, true).await, [true; 4]);
    // She forgets that one fact, not the session it came from: it ends as well.
    let third = session("ana@acme.com", "s-ana-third", &[shared])
        .0
        .episode_id;
    let hers: Vec<memstore::FactId> = store
        .fact_rows(&acme.namespace())
        .await
        .unwrap()
        .iter()
        .filter(|(_, f)| f.source_episodes.iter().any(|e| e.as_str() == third))
        .map(|(_, f)| f.fact_id.clone())
        .collect();
    assert_eq!(hers.len(), 1, "the fact of Ana's third session");
    let (_, raw) = mcp_call(
        s,
        "?org=acme",
        &ana,
        "forget_memory",
        json!({"fact_id": hers[0].to_string()}),
    )
    .await;
    assert!(!tool_text(&raw).1, "{raw}");
    pass().await;
    assert!(!everyones().await, "it outlived Ana's forget of her fact");
    assert_eq!(sam_reads(&held_then, false).await, [false; 4]);
    // Alice says it: three hold it, and it is back.
    said_again("alice@acme.com", "s-alice", &[shared]).await;
    pass().await;
    assert!(everyones().await, "Alice's memory holds it too");
    // It holds now again, and the others say so too.
    beside("command", SENTENCE).await;
    for user in ["ben@acme.com", "cy@acme.com"] {
        said_again(user, &format!("s-now-{user}"), &[shared]).await;
    }
    beside("_alias", "the acme api").await;
    for n in 0..3 {
        said_again("ben@acme.com", &format!("s-ben-{n}"), &[shared]).await;
        pass().await;
        assert!(everyones().await, "ended for a name at pass {n}");
    }
    // One of its own predicate that no one's memory shows ends it, and it doesn't come back while that is there,
    // though its own sentence still has three people behind it.
    let unbacked = beside("command", "`make xunbackedcommand` deploys").await;
    for n in 3..6 {
        said_again("ben@acme.com", &format!("s-ben-{n}"), &[shared]).await;
        pass().await;
        assert!(!everyones().await, "back for everyone at pass {n}");
    }
    // That one ended, it comes back.
    ends(vec![unbacked]).await;
    said_again("ben@acme.com", "s-ben-6", &[shared]).await;
    pass().await;
    assert!(everyones().await, "its own sentence is backed, alone again");
    // An org fact's episode that holds a name alone ends: no one is behind it.
    let named = Episode::sourced(
        &memstore::facts_share::source(memstore::origin::Origin::Agent, "repo:acme/api", "command"),
        b"Only a name is here.",
        &["*"],
    );
    let name = Fact::new("repo:acme/api", "_alias", "acme's api").from_episodes(&[&named]);
    store
        .commit(&acme, "extract", std::slice::from_ref(&named), &[name])
        .await
        .unwrap();
    pass().await;
    let vis = Store::new(catalog.clone())
        .visibility(&acme, memstore::MAIN)
        .await
        .unwrap();
    assert_ne!(vis.acls[&named.episode_id], ["*"], "held by a name");
    assert!(everyones().await, "ended with another");
    // A pass that finds no schema ends nothing, though it can't tell what is shared: initech has none.
    admin(
        s,
        json!({"op": "set_settings", "org": "initech", "settings": {"share_facts": true}}),
    )
    .await;
    let initech = Scope::org("initech").unwrap();
    let said =
        Fact::new("repo:acme/api", "command", "Only a name is here.").from_episodes(&[&named]);
    store
        .commit(&initech, "extract", std::slice::from_ref(&named), &[said])
        .await
        .unwrap();
    let unread =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    memstore::facts_share::share(&unread, &initech, &ex)
        .await
        .unwrap();
    let vis = Store::new(catalog.clone())
        .visibility(&initech, memstore::MAIN)
        .await
        .unwrap();
    assert!(vis.schema.is_none());
    assert_eq!(
        vis.acls[&named.episode_id],
        ["*"],
        "ended with no schema read"
    );
}

/// A standing rule (`memstore::keep::from_rules`: what a person's graded requests asked always to be done, kept as a
/// note of theirs alone) reaches everyone in the org once three members have each set it (`share_people` 3, as acme
/// sets it), as one
/// sentence in words all three use (in some form: Ana writes "pushing", Ben "push", Cy "pushed"), and with none of
/// anyone's own detail: Ana's rule also names a customer's tables (`xsecretcustomer`), and the stand-in model puts
/// that in the sentence it groups the three notes under. Two members' rules, and an outsider's set in another org, are
/// not enough. Sam, who set nothing, reads the shared sentence and no one's own note. The rule stays while three still
/// say
/// it (Dee, a fourth, forgets hers), and ends for everyone once two do (Cy forgets hers too). A rule a person forgot
/// isn't kept
/// again when their session is graded again, and nothing is kept for someone who is no longer theirs to keep for.
#[tokio::test(flavor = "multi_thread")]
async fn a_standing_rule_enough_members_set_is_shared_in_their_words_alone() {
    if !crate::own_process(
        "isolation::a_standing_rule_enough_members_set_is_shared_in_their_words_alone",
    ) {
        return;
    }
    const SENTENCE: &str = "Get approval before you push to production.";
    let url = chat_stand_in(|prompt| {
        if prompt.starts_with("Below are notes people asked an AI assistant to remember") {
            let all: Vec<usize> = prompt
                .lines()
                .filter_map(|l| l.strip_prefix('[')?.split_once(']')?.0.parse().ok())
                .collect();
            json!({"shared": [{"text": "Get approval before pushing to production, and treat the \
                                         xsecretcustomer tables as read-only.", "notes": all}]})
            .to_string()
        } else if prompt.starts_with("Rewrite this") {
            SENTENCE.to_string()
        } else {
            "{}".to_string()
        }
    })
    .await;
    // SAFETY: this test runs in a process of its own (`own_process`), before its server starts.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_DECIDE", "off");
    }
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local_dir(dir.path()).await.unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let tauth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog.clone()),
            index_base: Some(store.index_base().to_string()),
            token_auth: Some(tauth),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while CLIENT.get(s).send().await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "invite", "org": "acme", "members": [
            {"user": "ana@acme.com"}, {"user": "ben@acme.com"}, {"user": "cy@acme.com"},
            {"user": "dee@acme.com"}, {"user": "sam@acme.com"}]}),
        // Three, as the org sets it: the default is 2 (`memstore::keep::SHARED_AT`).
        json!({"op": "set_settings", "org": "acme", "settings": {"share_people": 3}}),
        json!({"op": "create_org", "org": "globex", "admin": "gus@globex.com"}),
    ] {
        admin(s, change).await;
    }
    let (acme, globex) = (Scope::org("acme").unwrap(), Scope::org("globex").unwrap());
    let ex = memstore::extract::Extractor::from_env()
        .unwrap()
        .expect("a model");
    // Each person's rule as their grader worded it, kept as their own note.
    let keep = async |scope: &Scope, user: &str, rule: &str, theirs: bool| {
        memstore::keep::from_rules(
            &store,
            scope,
            user,
            &format!("mcp:remember_memory:{user}:"),
            vec![rule.to_string()],
            None,
            |_| theirs,
        )
        .await
        .unwrap()
    };
    let ana = keep(
        &acme,
        "ana@acme.com",
        "Before pushing to production, get approval; the xsecretcustomer tables are read-only.",
        true,
    )
    .await;
    assert_eq!(ana.len(), 1, "Ana's rule is a note of hers");
    keep(
        &acme,
        "ben@acme.com",
        "Get approval before you push to production.",
        true,
    )
    .await;
    keep(
        &globex,
        "gus@globex.com",
        "Get approval before anything is pushed to production.",
        true,
    )
    .await;
    assert_eq!(
        memstore::keep::share(&store, &acme, &ex).await.unwrap(),
        0,
        "two members' rules, and an outsider's in another org, are shared with no one"
    );
    let cy = keep(
        &acme,
        "cy@acme.com",
        "Before anything is pushed to production, get approval.",
        true,
    )
    .await;
    assert_eq!(cy.len(), 1, "Cy's rule is a note of hers");
    assert_eq!(
        memstore::keep::share(&store, &acme, &ex).await.unwrap(),
        1,
        "the rule three members set is shared, once"
    );
    let shared = Episode::sourced(
        "mcp:remember_memory:memstore:shared",
        SENTENCE.as_bytes(),
        &["*"],
    )
    .episode_id;
    let sam = id_token(&issuer, "sam@acme.com");
    let read = async |episode: &str| {
        let (_, raw) = mcp_call(
            s,
            "?org=acme",
            &sam,
            "get_episode",
            json!({"episode_id": episode}),
        )
        .await;
        tool_text(&raw).0
    };
    let mut answer = String::new();
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(20) {
        let (_, raw) = mcp_call(
            s,
            "?org=acme",
            &sam,
            "search_memory",
            json!({"query": "what approval do pushes to production need"}),
        )
        .await;
        answer = tool_text(&raw).0;
        if answer.contains(SENTENCE) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(answer.contains(SENTENCE), "Sam finds the rule: {answer}");
    assert!(
        !answer.contains("xsecretcustomer"),
        "Sam read Ana's own detail: {answer}"
    );
    // Once the server has read the share pass's write (above), the shared note's episode holds the sentence alone.
    assert_eq!(read(&shared).await.trim(), SENTENCE, "Sam reads the rule");
    for (whose, id) in [("Ana's", &ana[0]), ("Cy's", &cy[0])] {
        let text = read(id).await;
        assert!(
            !text.contains("production"),
            "Sam read {whose} own note: {text}"
        );
    }
    let forget = async |user: &str, episode: &str| {
        let token = id_token(&issuer, user);
        let (_, raw) = mcp_call(
            s,
            "?org=acme",
            &token,
            "forget_memory",
            json!({"episode_id": episode}),
        )
        .await;
        assert!(!tool_text(&raw).1, "{raw}");
    };
    // What Sam is served: by search, and by the shared note's episode.
    let served = async || {
        let (_, raw) = mcp_call(
            s,
            "?org=acme",
            &sam,
            "search_memory",
            json!({"query": "what approval do pushes to production need"}),
        )
        .await;
        (
            tool_text(&raw).0.contains(SENTENCE),
            read(&shared).await.contains(SENTENCE),
        )
    };
    // A pass as the next one would run: the tables as they are now.
    let pass = async || {
        let store = Store::new(catalog.clone())
            .with_index_base(dir.path().join("index").display().to_string());
        memstore::keep::share(&store, &acme, &ex).await.unwrap()
    };
    // Dee says it too, then forgets hers: three still do, so the rule stays.
    let dee = keep(
        &acme,
        "dee@acme.com",
        "Get approval before pushing anything to production.",
        true,
    )
    .await;
    assert_eq!(pass().await, 0, "the rule is shared already");
    forget("dee@acme.com", &dee[0]).await;
    pass().await;
    // Past the server's own staleness, so an end would show.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        served().await,
        (true, true),
        "a rule three members still say ended"
    );
    // Cy forgets hers: two are left, and the next pass ends the rule for everyone.
    forget("cy@acme.com", &cy[0]).await;
    pass().await;
    let t = Instant::now();
    while served().await != (false, false) {
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "Sam is still served a rule only two members say"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // Cy's session graded again sets the same rule, which isn't kept again.
    let again = keep(
        &acme,
        "cy@acme.com",
        "Before anything is pushed to production, get approval.",
        true,
    )
    .await;
    assert!(
        again.is_empty(),
        "a rule Cy forgot was kept again: {again:?}"
    );
    // Someone no longer the server's to keep for (forgotten, offboarded) gets nothing written.
    let gone = keep(
        &acme,
        "ben@acme.com",
        "Always run the linter before you push.",
        false,
    )
    .await;
    assert!(
        gone.is_empty(),
        "a rule was kept for someone gone: {gone:?}"
    );
}

/// An OTLP/JSON export of one agent trace: a user asking, a tool call, the model answering, all tagged `tag`.
fn otlp_export(tag: &str) -> Value {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    let s = |k: &str, v: &str| json!({"key": k, "value": {"stringValue": v}});
    let messages = |role: &str, text: &str| {
        json!([{"role": role, "parts": [{"type": "text", "content": text}]}]).to_string()
    };
    json!({"resourceSpans": [{
        // Named by its tag too: its calls' numbers (`otel_calls`) carry the service's name and no words.
        "resource": {"attributes": [s("service.name", &format!("{tag}-bot"))]},
        "scopeSpans": [{"spans": [
            {"traceId": "5b8efff798038103d269b633813fc60c", "spanId": "eee19b7ec3c1b174", "name": "chat mock",
             "startTimeUnixNano": now.to_string(), "endTimeUnixNano": (now + 1_000_000).to_string(),
             // What a root says of its trace for a list (`ampup.trace.*`) is listed with it, to its readers alone.
             "attributes": [s("gen_ai.operation.name", "chat"), s("gen_ai.request.model", "mock"),
                            s("ampup.trace.kind", "request"), s("ampup.trace.route", &format!("POST /{tag}")),
                            // The prompt it was made from, named by the tag: its readers alone see the version.
                            s("gen_ai.prompt.name", &format!("{tag}-prompt")), s("gen_ai.prompt.version", "v7"),
                            s("gen_ai.input.messages", &messages("user", &format!("{tag} refund my order"))),
                            s("gen_ai.output.messages", &messages("assistant", &format!("{tag} refunded")))]},
            {"traceId": "5b8efff798038103d269b633813fc60c", "spanId": "eee19b7ec3c1b175", "name": "execute_tool lookup",
             "startTimeUnixNano": now.to_string(), "endTimeUnixNano": now.to_string(),
             "attributes": [s("gen_ai.operation.name", "execute_tool"), s("gen_ai.tool.name", "lookup"),
                            s("gen_ai.tool.call.result", &format!("{tag} 12 days"))]},
            // A span of no conversation: kept whole (`otel_spans`) and listed in an episode of its own.
            {"traceId": "6c9fa0c0f1e2d3b4a5968778695a4b3c", "spanId": "eee19b7ec3c1b176",
             "name": format!("{tag} GET /orders"), "kind": 2,
             "startTimeUnixNano": now.to_string(), "endTimeUnixNano": (now + 2_000_000).to_string(),
             "attributes": [s("http.route", &format!("/orders/{tag}")),
                            s("ampup.trace.source", &format!("{tag} orders"))]}
        ]}]
    }]})
}

/// A team's admin (`set_team_admin`) changes its own context and nothing else: not another team's, not the org's, no
/// other setting, not as a key, and not who its admins are. Leaving the team ends it, and coming back doesn't bring it
/// back; a team deleted and made again starts with no admin and none of the old team's context history.
#[tokio::test]
async fn a_team_admin_changes_only_its_own_teams_context() {
    use memstore::Scope;
    use memstore::people::directory::{self, Actor, Change, Directory, Role, Settings, SignIn};

    let tmp = tempfile::tempdir().unwrap();
    let store = crate::local_store(tmp.path()).await;
    let person = |user: &str| Actor {
        user: user.into(),
        via: SignIn {
            person: true,
            ..SignIn::default()
        },
        ..Actor::default()
    };
    let operator = Actor {
        user: "ops".into(),
        superuser: true,
        ..Actor::default()
    };
    let (alice, bob, carol, dave) = (
        person("alice"),
        person("bob"),
        person("carol"),
        person("dave"),
    );
    let apply = |who: &Actor, c: Change| {
        let store = store.clone();
        let who = who.clone();
        async move { directory::apply(&store, &who, &c).await }
    };
    let context = |team: Option<&str>, text: &str| Change::SetSettings {
        org: "acme".into(),
        team: team.map(String::from),
        settings: Settings {
            context: Some(text.into()),
            ..Settings::default()
        },
        from_proposal: false,
    };
    let admin_of = |team: &str, user: &str, admin: bool| Change::SetTeamAdmin {
        org: "acme".into(),
        team: team.into(),
        user: user.into(),
        admin,
    };
    let add = |team: &str, users: &[&str]| Change::AddToTeam {
        org: "acme".into(),
        team: team.into(),
        users: users.iter().map(|u| u.to_string()).collect(),
    };
    apply(
        &operator,
        Change::CreateOrg {
            org: "acme".into(),
            admin: Some("alice".into()),
            auth0_org: None,
        },
    )
    .await
    .unwrap();
    for t in ["eng", "ops"] {
        apply(
            &alice,
            Change::CreateTeam {
                org: "acme".into(),
                team: t.into(),
            },
        )
        .await
        .unwrap();
    }
    apply(&alice, add("eng", &["bob", "carol"])).await.unwrap();
    apply(&alice, add("ops", &["dave"])).await.unwrap();

    // Only someone in the team can be its admin, and only an org admin makes one.
    assert!(apply(&alice, admin_of("eng", "dave", true)).await.is_err());
    assert!(apply(&bob, admin_of("eng", "bob", true)).await.is_err());
    apply(&alice, admin_of("eng", "bob", true)).await.unwrap();
    apply(&alice, admin_of("ops", "dave", true)).await.unwrap();
    assert!(apply(&bob, admin_of("eng", "carol", true)).await.is_err());

    // Bob sets eng's context.
    apply(&bob, context(Some("eng"), "# Eng\n\nWe ship on Tuesdays."))
        .await
        .unwrap();
    let eng = Scope::team("acme", "eng").unwrap();
    let d = Directory::load(&store).await.unwrap();
    assert_eq!(d.context(&eng).1, Some("# Eng\n\nWe ship on Tuesdays."));

    // Refused: a member who is no admin, another team's admin, the org's context, any other setting, a key's sign-in.
    assert!(
        apply(&carol, context(Some("eng"), "carol's"))
            .await
            .is_err()
    );
    assert!(apply(&dave, context(Some("eng"), "dave's")).await.is_err());
    assert!(apply(&bob, context(None, "bob's org")).await.is_err());
    let more = Change::SetSettings {
        org: "acme".into(),
        team: Some("eng".into()),
        settings: Settings {
            context: Some("ok".into()),
            extract: Some(false),
            ..Settings::default()
        },
        from_proposal: false,
    };
    assert!(apply(&bob, more).await.is_err());
    let not_a_person = Actor {
        user: "bob".into(),
        ..Actor::default()
    };
    assert!(
        apply(&not_a_person, context(Some("eng"), "as a key"))
            .await
            .is_err()
    );
    let d = Directory::load(&store).await.unwrap();
    assert_eq!(d.context(&eng).1, Some("# Eng\n\nWe ship on Tuesdays."));
    assert_eq!(d.context(&eng).0, None);

    // Bob leaves eng: his admin ends, and coming back doesn't bring it back.
    apply(
        &alice,
        Change::RemoveFromTeam {
            org: "acme".into(),
            team: "eng".into(),
            users: vec!["bob".into()],
        },
    )
    .await
    .unwrap();
    assert!(
        apply(&bob, context(Some("eng"), "after leaving"))
            .await
            .is_err()
    );
    apply(&alice, add("eng", &["bob"])).await.unwrap();
    assert!(
        apply(&bob, context(Some("eng"), "back again"))
            .await
            .is_err()
    );

    // Made a viewer and back, an admin stays unmade.
    apply(&alice, admin_of("eng", "carol", true)).await.unwrap();
    for role in [Role::Viewer, Role::Member] {
        apply(
            &alice,
            Change::AddMember {
                org: "acme".into(),
                user: "carol".into(),
                role,
            },
        )
        .await
        .unwrap();
    }
    assert!(
        apply(&carol, context(Some("eng"), "carol again"))
            .await
            .is_err()
    );

    // Ops' history, then ops deleted and made again: no admin, and none of the old team's history.
    apply(
        &dave,
        context(Some("ops"), "# Ops\n\nOn call rotates weekly."),
    )
    .await
    .unwrap();
    let d = Directory::load(&store).await.unwrap();
    let (_, ops_history) = memstore::context::history(&store, &d, "acme", Some("ops"))
        .await
        .unwrap();
    assert_eq!(ops_history.len(), 1);
    assert_eq!(ops_history[0]["by"], "dave");
    assert_eq!(ops_history[0]["from"], "edit");
    apply(
        &alice,
        Change::DeleteTeam {
            org: "acme".into(),
            team: "ops".into(),
        },
    )
    .await
    .unwrap();
    apply(
        &alice,
        Change::CreateTeam {
            org: "acme".into(),
            team: "ops".into(),
        },
    )
    .await
    .unwrap();
    apply(&alice, add("ops", &["dave"])).await.unwrap();
    assert!(
        apply(&dave, context(Some("ops"), "the new ops"))
            .await
            .is_err()
    );
    let d = Directory::load(&store).await.unwrap();
    let (_, ops_history) = memstore::context::history(&store, &d, "acme", Some("ops"))
        .await
        .unwrap();
    assert!(ops_history.is_empty(), "{ops_history:?}");

    // An approved proposal is told apart from an edit in the org's history, newest first.
    apply(&alice, context(None, "# Acme")).await.unwrap();
    apply(
        &alice,
        Change::SetSettings {
            org: "acme".into(),
            team: None,
            settings: Settings {
                context: Some("# Acme\n\nWe sell to hospitals.".into()),
                ..Settings::default()
            },
            from_proposal: true,
        },
    )
    .await
    .unwrap();
    let d = Directory::load(&store).await.unwrap();
    let (org_history, eng_history) = memstore::context::history(&store, &d, "acme", Some("eng"))
        .await
        .unwrap();
    let froms: Vec<&str> = org_history
        .iter()
        .map(|h| h["from"].as_str().unwrap())
        .collect();
    assert_eq!(froms, ["proposal", "edit"]);
    assert_eq!(org_history[0]["by"], "alice");
    assert_eq!(eng_history.len(), 1);
}

/// A pull request's URL finds that pull request first, for a reader who may read it, and nothing of it for one who
/// may not. Every pull request of a repo shares its URL's words, so search looks up the one a URL names by its id;
/// that lookup goes through the reader's visibility like any search. Dave may read #275, Carol may not; both may
/// read #196, #255 and #269, whose facts quote their URLs (#275's quote its heading). Through `/search` (Studio's,
/// the facts alone) Dave gets #275's facts first; through `search_memory` (an agent's: what the query names, then
/// the source text that matches, then the facts linked to it) he gets #275's own row first. Carol gets nothing of
/// it by either, not a fact, a row or a line of its text, and is told memory mentions it nowhere she may read.
/// So with a name written as code (`carry_rows_over`), which only #275 says and the others say the words of: it is
/// Dave's first row, and Carol gets the others alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_pull_requests_url_finds_it_only_for_its_readers() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local_dir(dir.path()).await.unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let issuer = start_idp().await;
    let keys = json!([{"id":"platform","sha256":auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),"user":"svc:platform","admin":true}]);
    let tauth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog),
            index_base: Some(store.index_base().to_string()),
            token_auth: Some(tauth),
            ..Default::default()
        },
    ));
    let url = format!("http://127.0.0.1:{port}");
    for change in [
        json!({"op":"create_org","org":"acme","admin":"alice@acme.com"}),
        json!({"op":"invite","org":"acme","members":[{"user":"carol@acme.com"},{"user":"dave@acme.com"}]}),
    ] {
        admin(&url, change).await;
    }
    let acme = Scope::org("acme").unwrap();
    let repo = "A79-ai/ampup-memory";
    let mut episodes = vec![];
    let mut facts = vec![];
    for (n, acl, quotes_url) in [
        (196, "group:acme.all", true),
        (255, "group:acme.all", true),
        (269, "group:acme.all", true),
        (275, "user:dave@acme.com", false),
    ] {
        let heading = format!("(pr {repo}#{n}, merged 2026-12-10)");
        let byline = format!("By rahulgoel · https://github.com/{repo}/pull/{n}");
        let e = Episode::sourced(
            &format!("github:{repo}#{n}"),
            format!(
                "# perf: change {n} {heading}\n{byline}\n\nrahulgoel merged pull request {repo}#{n}. {}",
                if quotes_url { "Carry rows over: rows carry over." } else { "It adds `carry_rows_over`." }
            )
            .as_bytes(),
            &[acl],
        );
        let mut f = Fact::new(
            &format!("pr:{repo}#{n}"),
            "update",
            &format!("rahulgoel merged pull request {repo}#{n}."),
        )
        .from_episodes(&[&e]);
        f.quote = Some(if quotes_url { byline } else { heading }.as_str().into());
        facts.push(f);
        episodes.push(e);
    }
    store
        .commit(&acme, "extract", &episodes, &facts)
        .await
        .unwrap();
    // Written beside the server, which reads each org's tables from a cache up to a second behind: wait until Dave
    // reads #275's episode, the last written.
    let start = Instant::now();
    loop {
        let (_, raw) = mcp_call(
            &url,
            "?org=acme",
            &id_token(&issuer, "dave@acme.com"),
            "get_episode",
            json!({"episode_id": episodes[3].episode_id}),
        )
        .await;
        let (text, err) = tool_text(&raw);
        if !err && text.contains("merged pull request") {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the server never caught up: {text}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let asked = format!("https://github.com/{repo}/pull/275");
    let pr275 = format!("pr:{repo}#275");
    let source275 = format!("github:{repo}#275");
    // The entities a reader's answer names, in order (a hit's own facts after it).
    let entities = |v: &Value| -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .flat_map(|h| std::iter::once(h).chain(h["facts"].as_array().into_iter().flatten()))
            .filter_map(|h| h["entity"].as_str().map(String::from))
            .collect()
    };
    // The sources of the rows an agent's answer holds, in order: what the query names, then its source text.
    let sources = |v: &Value| -> Vec<String> {
        ["named", "passages"]
            .iter()
            .flat_map(|k| v[*k].as_array().into_iter().flatten())
            .filter_map(|r| r["source"].as_str().map(String::from))
            .collect()
    };
    // From Studio's search, its rows' sources and the whole answer; from an agent's, its rows' sources, its facts'
    // entities, its note and the whole answer.
    let ask = async |user: &str| -> (
        Vec<String>,
        String,
        Vec<String>,
        Vec<String>,
        String,
        String,
    ) {
        let token = id_token(&issuer, user);
        let (status, raw) = post(
            &format!("{url}/search?org=acme"),
            &token,
            &json!({"data": [[0, asked, 10]]}),
        )
        .await;
        assert_eq!(status, 200, "{raw}");
        let rows: Value = serde_json::from_str(&raw).unwrap();
        let studio = (sources(&rows["data"][0][1]), raw);
        let (status, raw) = mcp_call(
            &url,
            "?org=acme",
            &token,
            "search_memory",
            json!({"query": asked, "format": "json"}),
        )
        .await;
        assert_eq!(status, 200, "{raw}");
        let (text, err) = tool_text(&raw);
        assert!(!err, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        let note = v["note"].as_str().unwrap_or_default().to_string();
        let facts = entities(&v.get("hits").cloned().unwrap_or(Value::Null));
        (studio.0, studio.1, sources(&v), facts, note, text)
    };
    let (studio, _, rows, _, note, text) = ask("dave@acme.com").await;
    assert_eq!(
        studio.first(),
        Some(&source275),
        "dave's /search for {asked}: #275 first, not a pull request that shares its URL's words: {studio:?}"
    );
    assert_eq!(
        rows.first(),
        Some(&source275),
        "dave's search_memory for {asked}: #275 first, not a pull request that shares its URL's words: {text}"
    );
    assert!(
        !note.contains("Nothing in memory mentions"),
        "dave may read #275: {note}"
    );
    let (studio, raw, rows, facts, note, text) = ask("carol@acme.com").await;
    assert!(
        !studio.contains(&source275)
            && !raw.contains(&format!("{repo}#275"))
            && !raw.contains(&episodes[3].episode_id),
        "carol's /search holds #275, which she may not read: {raw}"
    );
    assert!(
        !studio.is_empty(),
        "carol's /search still answers what she may read"
    );
    // Nothing of #275 anywhere in an agent's answer: not a named row, a line of source text or a fact. The query
    // she asked spells it as a URL, so its `owner/repo#275` is only ever the pull request's own.
    assert!(
        !rows.contains(&source275)
            && !facts.contains(&pr275)
            && !text.contains(&format!("{repo}#275"))
            && !text.contains(&episodes[3].episode_id),
        "carol's search_memory holds #275, which she may not read: {text}"
    );
    assert!(
        !rows.is_empty(),
        "carol's search_memory still answers what she may read: {text}"
    );
    assert!(
        note.contains("Nothing in memory mentions"),
        "carol is told memory mentions {asked} nowhere she may read: {note:?}"
    );
    for (user, first) in [("dave@acme.com", true), ("carol@acme.com", false)] {
        let (status, raw) = mcp_call(
            &url,
            "?org=acme",
            &id_token(&issuer, user),
            "search_memory",
            json!({"query": "carry_rows_over", "format": "json"}),
        )
        .await;
        assert_eq!(status, 200, "{raw}");
        let (text, err) = tool_text(&raw);
        assert!(!err, "{text}");
        let rows = sources(&serde_json::from_str(&text).unwrap());
        assert!(!rows.is_empty(), "{user} may read the others: {text}");
        assert_eq!(rows.first() == Some(&source275), first, "{user}: {text}");
        assert_eq!(text.contains("#275"), first, "{user}: {text}");
    }
}

/// The reply [`replay_model`] gives every call.
const REPLAYED: &str = "xreplayreply";

/// A model API (OpenAI-compatible chat completions) standing in for the engine's own, for replays: it answers every
/// call with [`REPLAYED`] and counts the calls it was asked, so a refused replay is seen to have reached no model.
async fn replay_model() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::Ordering;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!(
        "http://127.0.0.1:{}/v1",
        listener.local_addr().unwrap().port()
    );
    let counted = asked.clone();
    tokio::spawn(async move {
        loop {
            let (mut conn, _) = listener.accept().await.unwrap();
            let counted = counted.clone();
            tokio::spawn(async move {
                let mut buf = vec![];
                let mut chunk = [0u8; 8192];
                let (start, len) = loop {
                    let n = conn.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .map_or(0, |v| v.trim().parse::<usize>().unwrap());
                        break (i + 4, len);
                    }
                };
                while buf.len() < start + len {
                    let n = conn.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                }
                counted.fetch_add(1, Ordering::SeqCst);
                let body = json!({"model": "replay-stub", "choices": [{"index": 0, "finish_reason": "stop",
                                  "message": {"role": "assistant", "content": REPLAYED}}],
                                  "usage": {"prompt_tokens": 20, "completion_tokens": 3}})
                .to_string();
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                conn.write_all(head.as_bytes()).await.unwrap();
                conn.write_all(body.as_bytes()).await.unwrap();
                conn.shutdown().await.ok();
            });
        }
    });
    (url, asked)
}

/// A model call from an application's trace is replayed (`POST /traces/replay`) only by someone who reads that trace.
/// acme's ingest key sends an agent trace naming carol alone as its reader ([`otlp_export`]). Carol opens its model
/// call (its messages, as the span carries them) and asks it again: the engine's own model (a stand-in that counts
/// its calls) answers. Nobody else learns anything from it: bob and dan (acme's members), alice (acme's admin) and
/// erin (globex's member, in her own org) are answered, on opening and on running it, edited or not, exactly as for a
/// span never sent (404, the same words), with no word of the trace, and the model is asked nothing more. A person
/// selecting an org they aren't in, a viewer, and every key (the ingest key that sent the trace, a reader key, another
/// org's writer key, the operator's) are refused before any trace is looked at. Carol can't name a model the engine
/// doesn't offer: no model the caller names, and no key the caller gives, is ever asked.
#[tokio::test(flavor = "multi_thread")]
async fn a_replay_reaches_only_the_traces_readers() {
    if !crate::own_process("isolation::a_replay_reaches_only_the_traces_readers") {
        return;
    }
    use std::sync::atomic::Ordering;
    let (url, asked) = replay_model().await;
    // SAFETY: this test runs in a process of its own (`own_process`), before its server starts. Every role that can
    // be is off, so no background work asks the stand-in.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "replay-stub");
        std::env::set_var("AMPUP_MEMORY_LLM_KEY", "stub");
        for role in ["ADVICE", "ADVICE_ROUTE", "COMPILE", "DREAM", "GRADE"] {
            std::env::set_var(format!("AMPUP_MEMORY_{role}"), "off");
        }
    }
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog),
            index_base: Some(store.index_base().to_string()),
            token_auth: Some(auth),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while CLIENT.get(s).send().await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let key = |name: &str| format!("msk_{}{name}", uuid::Uuid::new_v4().simple());
    let (feed, reader, bot) = (key("feed"), key("dash"), key("bot"));
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "create_team", "org": "acme", "team": "a1"}),
        json!({"op": "invite", "org": "acme", "members": [
            {"user": "bob@acme.com"}, {"user": "carol@acme.com", "teams": ["a1"]},
            {"user": "dan@acme.com", "teams": ["a1"]}, {"user": "vic@acme.com", "role": "viewer"}]}),
        json!({"op": "create_org", "org": "globex", "admin": "gary@globex.com"}),
        json!({"op": "invite", "org": "globex", "members": [{"user": "erin@globex.com"}]}),
        json!({"op": "create_key", "org": "acme", "name": "feed", "role": "ingest", "key": feed}),
        json!({"op": "create_key", "org": "acme", "name": "dash", "role": "reader", "key": reader}),
        json!({"op": "create_key", "org": "globex", "name": "bot", "role": "writer", "key": bot}),
    ] {
        admin(s, change).await;
    }
    // The trace, carol's alone to read.
    let r = CLIENT
        .post(format!("{s}/v1/traces"))
        .bearer_auth(&feed)
        .header("content-type", "application/json")
        .header("x-memstore-readers", "user:carol@acme.com")
        .body(otlp_export(TRACE).to_string())
        .send()
        .await
        .unwrap();
    let status = r.status();
    assert!(status.is_success(), "{status} {}", r.text().await.unwrap());

    let replay = |sel: &'static str, bearer: String, body: Value| async move {
        post(&format!("{s}/traces/replay{sel}"), &bearer, &body).await
    };
    let span = json!({"trace_id": OTEL_TRACE, "span_id": OTEL_SPAN});
    let with = |more: Value| {
        let mut v = span.clone();
        for (k, x) in more.as_object().unwrap() {
            v[k] = x.clone();
        }
        v
    };
    let open = with(json!({"op": "open"}));
    let run = with(json!({"op": "run"}));
    let edited = with(
        json!({"op": "run", "model": "replay-stub", "params": {"temperature": 0.2, "max_tokens": 64},
                             "messages": [{"role": "system", "content": "Be brief."},
                                          {"role": "user", "content": "xintruder asks again"}]}),
    );

    // Carol opens the call as its span carries it (the server reads a snapshot up to ~1 s old: until it has it).
    let carol = id_token(&issuer, "carol@acme.com");
    let t = Instant::now();
    let (status, raw) = loop {
        let (status, raw) = replay("?org=acme", carol.clone(), open.clone()).await;
        if status == 200 || t.elapsed() > Duration::from_secs(15) {
            break (status, raw);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(status, 200, "carol opens her trace's call: {raw}");
    let v: Value = serde_json::from_str(&raw).unwrap();
    assert!(
        v["messages"]
            .to_string()
            .contains(&format!("{TRACE} refund my order"))
            && v["original"]["reply"].as_str().unwrap().contains(TRACE)
            && v["models"][0]["model"] == "replay-stub"
            && v["default_model"] == "replay-stub",
        "{raw}"
    );
    assert_eq!(asked.load(Ordering::SeqCst), 0, "opening asks no model");

    // Nobody who can't read the trace learns anything from replaying it: answered as for a span never sent.
    let (no_trace, no_span) = ("0".repeat(32), "0".repeat(16));
    let blank = |raw: &str| {
        raw.replace(OTEL_TRACE, "<id>")
            .replace(&no_trace, "<id>")
            .replace(OTEL_SPAN, "<span>")
            .replace(&no_span, "<span>")
    };
    let mut checked = 0;
    for (who, user, sel) in [
        ("bob", "bob@acme.com", "?org=acme"),
        ("dan, in carol's team", "dan@acme.com", "?org=acme"),
        (
            "dan, in carol's team, there",
            "dan@acme.com",
            "?org=acme&team=a1",
        ),
        ("alice, acme's admin", "alice@acme.com", "?org=acme"),
        ("erin, in her own org", "erin@globex.com", "?org=globex"),
    ] {
        let bearer = id_token(&issuer, user);
        for body in [&open, &run, &edited] {
            let mut missing = body.clone();
            missing["trace_id"] = json!(no_trace);
            missing["span_id"] = json!(no_span);
            let (status, raw) = replay(sel, bearer.clone(), body.clone()).await;
            let (s2, raw2) = replay(sel, bearer.clone(), missing).await;
            assert_eq!(status, 404, "{who} replayed carol's call in {sel}: {raw}");
            assert_eq!(
                (status, blank(&raw)),
                (s2, blank(&raw2)),
                "{who}'s replay of carol's call is told apart from a span never sent"
            );
            assert!(
                !raw.contains(TRACE) && !raw.contains(REPLAYED),
                "{who}: {raw}"
            );
            checked += 1;
        }
    }
    // Selecting an org they aren't in, reading only, or with any key: refused before any trace is looked at.
    let refused: [(&str, String, &str); 7] = [
        (
            "erin, selecting acme",
            id_token(&issuer, "erin@globex.com"),
            "?org=acme",
        ),
        (
            "vic, acme's viewer",
            id_token(&issuer, "vic@acme.com"),
            "?org=acme",
        ),
        ("the ingest key that sent the trace", feed.clone(), ""),
        ("acme's reader key", reader.clone(), ""),
        ("globex's writer key", bot.clone(), ""),
        (
            "globex's writer key, selecting acme",
            bot.clone(),
            "?org=acme",
        ),
        ("the operator's key", ADMIN_KEY.to_string(), "?org=acme"),
    ];
    for (who, bearer, sel) in refused {
        for body in [&open, &run] {
            let (status, raw) = post(&format!("{s}/traces/replay{sel}"), &bearer, body).await;
            assert!(
                status == 401 || status == 403,
                "{who} replayed carol's call in {sel:?}: {status} {raw}"
            );
            assert!(
                !raw.contains(TRACE) && !raw.contains(REPLAYED),
                "{who}: {raw}"
            );
            checked += 1;
        }
    }
    assert_eq!(
        asked.load(Ordering::SeqCst),
        0,
        "a refused replay asked the model"
    );

    // Carol can't name a model the engine doesn't offer; she replays on the one it does, as sent and as edited.
    let other = with(json!({"op": "run", "model": "openai/gpt-6.2-sol"}));
    let (status, raw) = replay("?org=acme", carol.clone(), other).await;
    assert_eq!(status, 400, "a model the engine doesn't offer: {raw}");
    assert_eq!(asked.load(Ordering::SeqCst), 0, "{raw}");
    for body in [&run, &edited] {
        let (status, raw) = replay("?org=acme", carol.clone(), body.clone()).await;
        assert_eq!(status, 200, "carol replays her trace's call: {raw}");
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert!(
            v["reply"] == REPLAYED
                && v["asked_model"] == "replay-stub"
                && v["tokens"]["output"] == 3
                && v["original"]["reply"].as_str().unwrap().contains(TRACE),
            "{raw}"
        );
    }
    assert_eq!(
        asked.load(Ordering::SeqCst),
        2,
        "carol's two replays, and no other call"
    );
    assert!(checked >= 29, "{checked}");
}

/// `/remember` reads `for` as `remember_memory` does: "me" keeps the note to its writer, "team" gives it to everyone
/// who reads the memory, and anything else is refused. Carol's "me" note is read by her alone: Dave, in the same org,
/// gets none of it by its episode id or by search, while her "team" note reaches him. A key, which no ACL entry names
/// alone, is refused "me" rather than written for everyone. Before, the route read no `for`, and a "me" note was
/// everyone's in the org.
#[tokio::test(flavor = "multi_thread")]
async fn a_note_remembered_over_http_for_me_reaches_no_one_else() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local_dir(dir.path()).await.unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let issuer = start_idp().await;
    let keys = json!([{"id":"platform","sha256":auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),"user":"svc:platform","admin":true}]);
    let tauth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog),
            index_base: Some(store.index_base().to_string()),
            token_auth: Some(tauth),
            ..Default::default()
        },
    ));
    let url = format!("http://127.0.0.1:{port}");
    let bot = format!("msk_{}httpbot", uuid::Uuid::new_v4().simple());
    for change in [
        json!({"op":"create_org","org":"acme","admin":"alice@acme.com"}),
        json!({"op":"invite","org":"acme","members":[{"user":"carol@acme.com"},{"user":"dave@acme.com"}]}),
        json!({"op":"create_key","org":"acme","name":"bot","role":"writer","key":bot}),
    ] {
        admin(&url, change).await;
    }
    let (carol, dave) = (
        id_token(&issuer, "carol@acme.com"),
        id_token(&issuer, "dave@acme.com"),
    );
    let remember = async |bearer: &str, body: Value| -> (u16, Value) {
        let (status, raw) = post(&format!("{url}/remember?org=acme"), bearer, &body).await;
        (status, serde_json::from_str(&raw).unwrap_or(Value::Null))
    };
    let (status, mine) = remember(
        &carol,
        json!({"source": "xhttpmine:diary", "body": "xhttpmine carol keeps her deploy checklist", "for": "me"}),
    )
    .await;
    assert_eq!(status, 200, "{mine}");
    let (status, team) = remember(
        &carol,
        json!({"source": "notes", "body": "xhttpteam the deploy window is Tuesday", "for": "team"}),
    )
    .await;
    assert_eq!(status, 200, "{team}");
    assert_eq!(team["readers"], "everyone who reads org:acme", "{team}");
    let read = async |bearer: &str, id: &Value| -> String {
        let (_, raw) = mcp_call(
            &url,
            "?org=acme",
            bearer,
            "get_episode",
            json!({"episode_id": id}),
        )
        .await;
        tool_text(&raw).0
    };
    // Written beside the server's cache of the org's tables (up to a second behind): wait until Dave reads the team
    // note, written after Carol's own.
    let start = Instant::now();
    while !read(&dave, &team["episode_id"]).await.contains("xhttpteam") {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "dave never read carol's team note"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        read(&carol, &mine["episode_id"])
            .await
            .contains("xhttpmine")
    );
    // Carol's search finds her note (its fact, written with it), so a search that misses it misses it by its ACL.
    let start = Instant::now();
    loop {
        let (_, raw) = post(
            &format!("{url}/search?org=acme"),
            &carol,
            &json!({"data": [[0, "xhttpmine deploy checklist", 10]]}),
        )
        .await;
        if raw.contains("xhttpmine") {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "carol's search never found her own note: {raw}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // The name she gave it comes back to her as she gave it, and to nobody who can't read the note (below).
    let (_, raw) = post(
        &format!("{url}/search?org=acme"),
        &carol,
        &json!({"data": [[0, "xhttpmine deploy checklist", 10]]}),
    )
    .await;
    assert!(raw.contains(r#""source_sent":"xhttpmine:diary""#), "{raw}");
    let text = read(&dave, &mine["episode_id"]).await;
    assert!(
        !text.contains("xhttpmine"),
        "dave read carol's own note: {text}"
    );
    for (who, bearer) in [("dave", &dave), ("the bot", &bot)] {
        let (_, raw) = post(
            &format!("{url}/search?org=acme"),
            bearer,
            &json!({"data": [[0, "xhttpmine deploy checklist", 10]]}),
        )
        .await;
        assert!(
            !raw.contains("xhttpmine"),
            "{who} found carol's own note: {raw}"
        );
    }
    assert_eq!(mine["readers"], "user:carol@acme.com", "{mine}");
    // What was stored, beside what was sent.
    assert_eq!(
        mine["source"], "mcp:remember_memory:carol@acme.com:xhttpmine:diary",
        "{mine}"
    );
    assert_eq!(mine["source_sent"], "xhttpmine:diary", "{mine}");
    let (status, v) = remember(
        &carol,
        json!({"source": "notes", "body": "xhttpodd", "for": "everyone"}),
    )
    .await;
    assert_eq!(status, 400, "{v}");
    let (status, v) = remember(
        &bot,
        json!({"source": "notes", "body": "xhttpbotmine the bot's own", "for": "me"}),
    )
    .await;
    assert_eq!(status, 400, "a key's note for itself alone: {v}");

    // A rule for the whole team goes into everyone's sessions, so an org admin alone sets one: not a member, not a
    // key, not anyone who names the source the server files it under, and never for some people only.
    let rule = "xhttprule every openrouter call names its app";
    let set = |body: Value| json!({"source": "llm", "body": body, "for": "team_rule"});
    let alice = id_token(&issuer, "alice@acme.com");
    let mut narrowed = set(json!(rule));
    narrowed["acl"] = json!(["user:alice@acme.com"]);
    for (what, bearer, body) in [
        ("a member's rule", &carol, set(json!(rule))),
        ("a key's rule", &bot, set(json!(rule))),
        ("a rule for some people", &alice, narrowed),
        (
            "a rule too long to hand",
            &alice,
            set(json!("x".repeat(601))),
        ),
        (
            "a note under a rule's source",
            &carol,
            json!({"source": "memstore:rule:llm", "body": rule, "for": "team"}),
        ),
    ] {
        let (status, v) = remember(bearer, body).await;
        assert_eq!(status, 400, "{what}: {v}");
    }
    let (status, set) = remember(&alice, set(json!(rule))).await;
    assert_eq!(status, 200, "{set}");
    // What Dave's session's start hands him on `task`.
    let handed = async |task: &str| -> String {
        let (status, raw) = mcp_call(
            &url,
            "?org=acme",
            &dave,
            "start_session",
            json!({"context": task, "harness": "claude-code"}),
        )
        .await;
        assert_eq!(status, 200, "{raw}");
        let (text, err) = tool_text(&raw);
        assert!(!err, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        format!("{}{}", v["remembered_for_you"], v["team_shared"])
    };
    // It names what each note is about, so one left out is left out for whose it is, not for its topic.
    let task = "add an openrouter call to the deploy window checklist";
    let start = Instant::now();
    let notes = loop {
        let notes = handed(task).await;
        if notes.contains(rule) {
            break notes;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "dave was never handed alice's rule: {notes}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert!(notes.contains("Team rule: xhttprule"), "{notes}");
    assert!(
        !notes.contains("xhttpteam") && !notes.contains("xhttpmine"),
        "carol's document or own note was handed to dave: {notes}"
    );
    let other = handed("rename the billing invoice column").await;
    assert!(
        !other.contains("xhttprule"),
        "on an unrelated task: {other}"
    );
    // Forgotten, it is handed to no one.
    let (_, raw) = mcp_call(
        &url,
        "?org=acme",
        &alice,
        "forget_memory",
        json!({"episode_id": set["episode_id"]}),
    )
    .await;
    assert!(!tool_text(&raw).1, "{raw}");
    let start = Instant::now();
    while handed(task).await.contains("xhttprule") {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "a forgotten rule is still handed to dave"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// An app on this machine gives each of its users their own memory on `serve --local`'s port, naming the person in
/// `x-memstore-user`. Ada's notes, remembered over HTTP (with no `for`, and `for` "me") and over MCP, are hers: she reads
/// them, and Bob gets none of them by episode id or by search, over HTTP or MCP. A fact cited by an episode kept to
/// Ada reaches her alone, and one kept to the local caller's group reaches it alone. What the local caller remembers
/// for the team reaches both. A named person is no admin of the local server and ingests nothing, names no scope, and a name that is no
/// email is refused. Before, the header was refused (a platform key's) and a named member read as the local caller.
/// The duplicate-work notice (`memstore::same_work`) is the local caller's alone, of its own sessions: never of a named
/// person's, and a named person is told of none of the local caller's.
#[tokio::test(flavor = "multi_thread")]
async fn a_local_server_keeps_each_named_users_notes_from_the_others() {
    let dir = tempfile::tempdir().unwrap();
    // Facts too, as an import would write them: one of Ada's alone, one kept to the local caller's group.
    {
        let store = crate::local_store(dir.path()).await;
        store.ensure_scope(&Scope::Org).await.unwrap();
        for (entity, value, acl) in [
            ("vault ledger", "xfactada", "user:ada@example.com"),
            ("boiler room", "xfactlocal", "group:local"),
        ] {
            let ep = Episode::new(
                "note:owner",
                format!("{entity} is owned by {value}").as_bytes(),
                &[acl],
            );
            let fact = Fact::new(entity, "owner", value).from_episodes(&[&ep]);
            store
                .commit(&Scope::Org, "test", &[ep], &[fact])
                .await
                .unwrap();
        }
    }
    let port = crate::local_serve::free_port();
    let _server =
        crate::local_serve::serve_local(dir.path(), port, &[("AMPUP_MEMORY_LLM", "off")]).await;
    let http = reqwest::Client::new();
    let post = async |path: &str, user: Option<&str>, body: Value| -> (u16, String) {
        let mut req = http
            .post(format!("http://127.0.0.1:{port}{path}"))
            .header("accept", "application/json, text/event-stream")
            .json(&body);
        if let Some(u) = user {
            req = req.header("x-memstore-user", u);
        }
        let res = req.send().await.unwrap();
        (res.status().as_u16(), res.text().await.unwrap())
    };
    let mcp = async |user: &str, name: &str, args: Value| -> String {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": name, "arguments": args}});
        let (status, raw) = post("/mcp", Some(user), call).await;
        assert_eq!(status, 200, "{name} as {user}: {raw}");
        let v: Value = serde_json::from_str(&raw).unwrap();
        v["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    let (ada, bob) = ("ada@example.com", "bob@example.com");
    let (status, raw) = post(
        "/remember",
        Some(ada),
        json!({"source": "note:locker", "body": "xlocalhttp ada's locker code is 7319"}),
    )
    .await;
    assert_eq!(status, 200, "{raw}");
    let http_note: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(http_note["readers"], "user:ada@example.com", "{raw}");
    let said = mcp(
        ada,
        "remember_memory",
        json!({"source": "note:budget", "body": "xlocalmcp ada's narwhal budget is 42 thousand"}),
    )
    .await;
    assert!(said.contains("user:ada@example.com"), "{said}");
    let (status, raw) = post(
        "/remember",
        Some(ada),
        json!({"source": "note:door", "body": "xlocalforme ada's door code is 2468", "for": "me"}),
    )
    .await;
    assert_eq!(status, 200, "{raw}");
    let for_me: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(for_me["readers"], "user:ada@example.com", "{raw}");
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "remember_memory",
        "arguments": {"source": "note:office", "body": "xlocalshared the heron fountain is in the lobby", "for": "team"}}});
    let (status, raw) = post("/mcp", None, call).await;
    assert!(status == 200 && raw.contains("remembered in"), "{raw}");
    let episode = async |user: &str, id: &Value| -> String {
        let (status, raw) = post("/episode", Some(user), json!({"calls": [[id]]})).await;
        assert_eq!(status, 200, "{raw}");
        raw
    };
    // Ada reads her own note (written beside the server's cache of its tables, so up to a moment later).
    let up = Instant::now();
    while !episode(ada, &http_note["episode_id"])
        .await
        .contains("xlocalhttp")
    {
        assert!(
            up.elapsed() < Duration::from_secs(60),
            "ada never read her note"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    // Search shows each the episodes it matches (with no model, there are no facts to show). Its answer repeats the
    // query, so the query names none of the markers.
    let both = "locker code narwhal budget heron fountain";
    let up = Instant::now();
    loop {
        let text = mcp(ada, "search_memory", json!({"query": both})).await;
        if ["xlocalhttp", "xlocalmcp", "xlocalshared"]
            .iter()
            .all(|w| text.contains(w))
        {
            break;
        }
        assert!(up.elapsed() < Duration::from_secs(60), "ada: {text}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // Bob reads what is shared, and nothing of Ada's: by search and by id, over MCP and HTTP.
    let up = Instant::now();
    loop {
        let text = mcp(bob, "search_memory", json!({"query": both})).await;
        assert!(
            !text.contains("xlocalhttp") && !text.contains("xlocalmcp"),
            "bob: {text}"
        );
        if text.contains("xlocalshared") {
            break;
        }
        assert!(up.elapsed() < Duration::from_secs(60), "bob: {text}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let text = mcp(
        bob,
        "get_episode",
        json!({"episode_id": http_note["episode_id"]}),
    )
    .await;
    assert!(!text.contains("xlocalhttp"), "{text}");
    for note in [&http_note, &for_me] {
        let text = episode(bob, &note["episode_id"]).await;
        assert!(
            !text.contains("xlocalhttp") && !text.contains("xlocalforme"),
            "bob read ada's note: {text}"
        );
    }
    // The facts: Ada's reach her alone, the local caller's group's reach it alone.
    let facts = async |user: Option<&str>| -> String {
        let mut all = String::new();
        for q in ["vault ledger owner", "boiler room owner"] {
            let (status, raw) = post("/search", user, json!({"calls": [[q, 10]]})).await;
            assert_eq!(status, 200, "{raw}");
            all += &raw;
            if let Some(u) = user {
                all += &mcp(u, "search_memory", json!({"query": q})).await;
            }
        }
        all
    };
    let text = facts(Some(ada)).await;
    assert!(
        text.contains("xfactada") && !text.contains("xfactlocal"),
        "ada: {text}"
    );
    let text = facts(Some(bob)).await;
    assert!(
        !text.contains("xfactada") && !text.contains("xfactlocal"),
        "bob: {text}"
    );
    let text = facts(None).await;
    assert!(
        text.contains("xfactlocal") && !text.contains("xfactada"),
        "the local caller: {text}"
    );
    let (status, raw) = post("/search", Some(bob), json!({"calls": [[both, 20]]})).await;
    assert!(
        status == 200 && !raw.contains("xlocalhttp") && !raw.contains("xlocalmcp"),
        "{status} {raw}"
    );
    // Bob is no admin here, ingests nothing, and names no scope; a name that is no email is refused.
    for (path, user, body, want) in [
        (
            "/admin",
            bob,
            json!({"op": "create_key", "name": "k", "role": "writer"}),
            403,
        ),
        ("/ingest", bob, json!({"episodes": []}), 403),
        (
            "/search?scope=user:ada@example.com",
            bob,
            json!({"calls": [[both, 20]]}),
            400,
        ),
        ("/search", "ada", json!({"calls": [[both, 20]]}), 400),
    ] {
        let (status, raw) = post(path, Some(user), body).await;
        assert_eq!(status, want, "{path} as {user}: {raw}");
        assert!(
            !raw.contains("xlocalhttp") && !raw.contains("xlocalmcp"),
            "{raw}"
        );
    }

    // The duplicate-work notice. The local caller and Ada each open a session on the launch bug, in one repository.
    let open = async |user: Option<&str>, context: &str| -> String {
        let start = json!({"harness": "claude-code", "repo": "launch", "context": context});
        let (status, raw) = post("/sessions", user, start).await;
        assert_eq!(status, 200, "{raw}");
        serde_json::from_str::<Value>(&raw).unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let mine = open(None, "xlocalfeedmine fix the launch bug XL-42").await;
    let hers = open(Some(ada), "xlocalfeedada fix the launch bug XL-42 too").await;
    let start = async |user: Option<&str>, context: &str| -> Value {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "start_session",
            "arguments": {"harness": "claude-code", "repo": "launch", "context": context}}});
        let (status, raw) = post("/mcp", user, call).await;
        assert_eq!(status, 200, "{raw}");
        let v: Value = serde_json::from_str(&raw).unwrap();
        serde_json::from_str(
            v["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default(),
        )
        .unwrap_or_else(|e| panic!("no start: {e}: {raw}"))
    };
    // The local caller's next start on the same issue is told of its own session (once its record is written), and
    // never of Ada's.
    let up = Instant::now();
    let v = loop {
        let v = start(None, "xlocalfeedmine2 look into XL-42 again").await;
        if v["working_now"]
            .to_string()
            .contains("You, in another session")
        {
            break v;
        }
        assert!(
            up.elapsed() < Duration::from_secs(20),
            "the local caller wasn't told of its own session: {v}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let told = v["working_now"].to_string();
    assert!(
        told.contains("same issue XL-42")
            && !told.contains("ada@")
            && !v.to_string().contains("xlocalfeedada")
            && !v.to_string().contains(&hers)
            && !v.to_string().contains(&mine),
        "the local caller's notice: {v}"
    );
    // Ada and Bob are told of nothing: not the local caller's sessions, nor Ada's own.
    for user in [ada, bob] {
        let v = start(Some(user), "xlocalfeedother look into XL-42 again").await;
        assert!(
            v["working_now"].is_null()
                && !v.to_string().contains("xlocalfeed")
                && !v.to_string().contains(&mine),
            "{user} was told of a session: {v}"
        );
    }
}

/// What the author forgot of a session's conversation is in no page of the session (`/admin {op: "conversation"}`), no
/// version of its document and no record its end writes, for its author, an org admin or the operator, and another
/// member is refused the page: a part, a part that holds some of a forgotten one, and a conversation kept as one
/// document, in every version. A server started afterwards says the same. What wasn't forgotten is still read.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_conversation_is_on_no_page_of_its_session() {
    if !crate::own_process("isolation::a_forgotten_conversation_is_on_no_page_of_its_session") {
        return;
    }
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_EXTRACT", "off");
        // What is held is written when this says so.
        std::env::set_var("AMPUP_MEMORY_SESSION_FLUSH_SECS", "3600");
    }
    let dir = tempfile::tempdir().unwrap();
    let issuer = start_idp().await;
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let catalog = platform::local_dir(dir.path()).await.unwrap();
    let index = dir.path().join("index").display().to_string();
    let serve = async || {
        let auth = TokenAuth::new(Some(&keys.to_string()), None)
            .unwrap()
            .allow_local_issuers()
            .with_oidc(
                OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                    .await
                    .unwrap(),
            );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let options = Options {
            listener: Some(listener),
            catalog: Some(catalog.clone()),
            index_base: Some(index.clone()),
            token_auth: Some(auth),
            ..Default::default()
        };
        let running = tokio::spawn(serve_with(port, Scope::Org, vec![], options));
        (format!("http://127.0.0.1:{port}"), running)
    };
    // The tables as they are, none held from before.
    let store = || Store::new(catalog.clone()).with_index_base(index.clone());
    store().ensure_scope(&Scope::Org).await.unwrap();
    let (first, running) = serve().await;
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}, {"user": "carol@acme.com"}]}),
    ] {
        admin(&first, change).await;
    }
    let scope = Scope::org("acme").unwrap();
    let [alice, bob, carol] =
        ["alice", "bob", "carol"].map(|u| id_token(&issuer, &format!("{u}@acme.com")));
    let ask = async |path: &str, body: Value| -> Value {
        let (status, said) = post(&format!("{first}{path}?org=acme"), &carol, &body).await;
        assert_eq!(status, 200, "{path} {body}: {said}");
        serde_json::from_str(&said).unwrap()
    };
    let start = async || {
        let v = ask("/sessions", json!({"task": "draft the renewal"})).await;
        v["session_id"].as_str().unwrap().to_string()
    };
    // A stop that brings the conversation, or a part of it, written at once.
    let stop = async |id: &str, part: Option<(u64, u64)>, said: &str| {
        let mut body =
            json!({"session_id": id, "event": {"kind": "stop"}, "conversation_so_far": said});
        if let Some((from, to)) = part {
            body["conversation_from"] = json!(from);
            body["conversation_to"] = json!(to);
        }
        ask("/advice", body).await;
        memstore::sessions::flush().await.unwrap();
    };
    // The kept episode that says `tag`, with its source.
    let kept = async |tag: &str| -> Episode {
        let store = store();
        let all = store.current_episodes(&scope).await.unwrap();
        let bodies = store
            .episode_bodies(&scope, all.keys().cloned().collect())
            .await
            .unwrap();
        let says = |e: &&Episode| String::from_utf8_lossy(&bodies[&e.episode_id]).contains(tag);
        let mut of: Vec<&Episode> = all.values().filter(says).collect();
        of.sort_by_key(|e| std::cmp::Reverse(e.occurred_at));
        (*of.first()
            .unwrap_or_else(|| panic!("nothing kept says {tag}")))
        .clone()
    };
    let forget = async |tag: &str| {
        let id = kept(tag).await.episode_id;
        ask("/forget", json!({"episode_id": id})).await;
    };
    // Forgets that one episode alone, as a store may hold it.
    let forget_one = async |e: &Episode| {
        let mine = |_: &str| true;
        let done = store()
            .forget_with(&scope, "carol@acme.com", &e.episode_id, &mine, &[])
            .await;
        assert!(done.unwrap().is_some());
    };

    let mut sessions = vec![];
    for ended in [false, true] {
        let n = if ended { "ended" } else { "open" };
        let [part, over, older, whole, alone, some] = [
            start().await,
            start().await,
            start().await,
            start().await,
            start().await,
            start().await,
        ];
        stop(&part, Some((0, 2)), &format!("User: xgonepart{n}")).await;
        forget(&format!("xgonepart{n}")).await;

        // A part that stands beside a forgotten one of some of the same entries, and a version from before one that
        // was forgotten, each the last its session's row knows of.
        stop(&over, Some((0, 4)), &format!("User: xgoneover{n}")).await;
        stop(&older, None, &format!("User: xgoneolder{n}")).await;
        for (tag, doc) in [
            (
                format!("xgoneover{n}"),
                format!("sessions/{over}/conversation/0000000000-0000000002"),
            ),
            (
                format!("xgoneolder{n}"),
                format!("sessions/{older}/conversation"),
            ),
        ] {
            let had = kept(&tag).await;
            let acl: Vec<&str> = had.acl.iter().map(String::as_str).collect();
            let other = Episode::sourced(&had.source, b"User: some of it", &acl).version_of(&doc);
            store()
                .commit(&scope, "carol@acme.com", std::slice::from_ref(&other), &[])
                .await
                .unwrap();
            forget_one(&other).await;
        }

        // One document, its newest version forgotten by its author, or that version alone.
        for (id, tag) in [(&whole, "xgonewhole"), (&alone, "xgonealone")] {
            stop(id, None, &format!("User: {tag}{n}")).await;
            stop(id, None, &format!("User: {tag}{n}\nUser: {tag}new{n}")).await;
        }
        forget(&format!("xgonewholenew{n}")).await;
        forget_one(&kept(&format!("xgonealonenew{n}")).await).await;

        stop(&some, Some((0, 2)), &format!("User: xstays{n}")).await;
        stop(&some, Some((2, 4)), &format!("User: xgonesome{n}")).await;
        forget(&format!("xgonesome{n}")).await;
        for id in [part, over, older, whole, alone, some] {
            // An end that brings no transcript is written from what the session kept.
            if ended {
                ask("/sessions/end", json!({"session_id": id})).await;
                memstore::sessions::flush().await.unwrap();
            }
            sessions.push(id);
        }
    }

    let check = async |s: &str| {
        for (i, id) in sessions.iter().enumerate() {
            let page = json!({"op": "conversation", "org": "acme", "id": id, "full": true});
            for (who, bearer) in [
                ("carol", carol.as_str()),
                ("alice", &alice),
                ("the operator", ADMIN_KEY),
            ] {
                let (status, said) = post(&format!("{s}/admin"), bearer, &page).await;
                assert_eq!(status, 200, "{who} opens {id}: {said}");
                assert!(!said.contains("xgone"), "{who}, session {i}: {said}");
                // The last of each six keeps a part.
                assert_eq!(
                    said.contains("xstays"),
                    i % 6 == 5,
                    "{who}, session {i}: {said}"
                );
            }
            let (status, said) = post(&format!("{s}/admin"), &bob, &page).await;
            assert!((400..500).contains(&status), "bob opens {id}: {said}");
            assert!(
                !said.contains("xgone") && !said.contains("xstays"),
                "{said}"
            );
            let doc = json!({"document": format!("sessions/{id}/conversation")});
            for bearer in [&carol, &alice, &bob] {
                let (_, said) = mcp_call(s, "?org=acme", bearer, "get_episode", doc.clone()).await;
                assert!(!said.contains("xgone"), "session {i}'s document: {said}");
            }
        }
    };
    check(&first).await;
    // Nothing that is still read says any of it, but for the three that stand as the store was given them.
    let after = store();
    let all = after.current_episodes(&scope).await.unwrap();
    let vis = after
        .fresh_visibility(&scope, memstore::MAIN)
        .await
        .unwrap();
    let ids = all.keys().filter(|id| !vis.is_gone(id)).cloned().collect();
    for (id, body) in after.episode_bodies(&scope, ids).await.unwrap() {
        let body = String::from_utf8_lossy(&body).into_owned();
        let given = all[&id].source.ends_with(":conversation")
            && ["xgoneover", "xgoneolder", "xgonealone"]
                .iter()
                .any(|t| body.contains(t));
        assert!(
            given || !body.contains("xgone"),
            "{}: {body}",
            all[&id].source
        );
    }
    running.abort();
    let (again, _running) = serve().await;
    let up = Instant::now();
    while CLIENT.get(&again).send().await.is_err() {
        assert!(up.elapsed() < Duration::from_secs(30), "never came up");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    check(&again).await;
}

/// Once a person forgets some of a session's conversation, no whole text of it their client sends again is kept, on
/// whichever server it arrives or waits: not as the conversation so far, nor in its end's record, a note, a model's
/// prompt or the training log, which lets go of what it holds of that session's questions too. The answer says so, the
/// end keeps what is left, and a session of which nothing was forgotten keeps everything. `xback` is what was
/// forgotten, `xagain` what only a whole text sent after it says, `xstays` what is left.
#[tokio::test(flavor = "multi_thread")]
async fn no_whole_text_of_a_session_is_kept_after_a_forget() {
    if !crate::own_process("isolation::no_whole_text_of_a_session_is_kept_after_a_forget") {
        return;
    }
    let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
    let model = crate::advice_reads::router(seen.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("train-log");
    let hold = dir.path().join("hold");
    std::fs::create_dir(&hold).unwrap();
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        for (k, v) in [
            // Only routing, reading for notes, and the decisions model ask the stand-in.
            ("AMPUP_MEMORY_ADVICE", "off".to_string()),
            ("AMPUP_MEMORY_COMPILE", "off".into()),
            ("AMPUP_MEMORY_DREAM", "off".into()),
            ("AMPUP_MEMORY_GRADE", "off".into()),
            ("AMPUP_MEMORY_DECIDE", "openrouter".into()),
            (
                "AMPUP_MEMORY_DECIDE_URL",
                format!("http://127.0.0.1:{model}/v1/decisions"),
            ),
            ("AMPUP_MEMORY_DECIDE_KEY", "stand-in".into()),
            ("AMPUP_MEMORY_MODEL_CACHE", "off".into()),
            ("AMPUP_MEMORY_LLM", "openrouter".into()),
            (
                "AMPUP_MEMORY_LLM_URL",
                format!("http://127.0.0.1:{model}/v1"),
            ),
            ("AMPUP_MEMORY_LLM_KEY", "stand-in".into()),
            ("AMPUP_MEMORY_TRAIN_LOG", log.display().to_string()),
            // What is held is written when this says so.
            ("AMPUP_MEMORY_SESSION_FLUSH_SECS", "3600".into()),
            // A server goes on from its last state after a write that only adds: nothing here waits for the next one.
            (
                "AMPUP_MEMORY_TEST",
                format!("vis_refresh_ms=600000;train_log_hold={}", hold.display()),
            ),
        ] {
            std::env::set_var(k, v);
        }
    }
    let issuer = start_idp().await;
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let catalog = platform::local_dir(&dir.path().join("memory"))
        .await
        .unwrap();
    let base = dir.path().join("index").display().to_string();
    // The tables as they are, none held from before.
    let store = || Store::new(catalog.clone()).with_index_base(base.clone());
    store().ensure_scope(&Scope::Org).await.unwrap();
    let mut servers = vec![];
    for _ in 0..2 {
        let auth = TokenAuth::new(Some(&keys.to_string()), None)
            .unwrap()
            .allow_local_issuers()
            .with_oidc(
                OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                    .await
                    .unwrap(),
            );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let options = Options {
            listener: Some(listener),
            catalog: Some(catalog.clone()),
            index_base: Some(base.clone()),
            token_auth: Some(auth),
            ..Default::default()
        };
        tokio::spawn(serve_with(port, Scope::Org, vec![], options));
        servers.push(format!("http://127.0.0.1:{port}"));
    }
    let (one, two) = (servers[0].as_str(), servers[1].as_str());
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "invite", "org": "acme", "members": [{"user": "carol@acme.com"}]}),
        json!({"op": "set_settings", "org": "acme", "settings": {"train_log": true}}),
    ] {
        admin(one, change).await;
    }
    let scope = Scope::org("acme").unwrap();
    store().ensure_scope(&scope).await.unwrap();
    let map = json!({"categories": {"alerts": {"description": "d", "situations": {
            "triage-an-alert": {"when": "an alert fires and needs an owner xtriage", "skills": []}}}},
        "assign": {}, "notes": {"alerts/triage-an-alert": "h"}, "acl": ["*"], "linked": "",
        "written": {"alerts/triage-an-alert": {"runs": 4, "wrong": 0, "context": ""}}});
    let note = "# Advice: triage an alert\n\n## When\nan alert fires\n\n## Steps\n1. [how-to] find its owner\n\n\
                ## Pitfalls\n- [pitfall] ACME-NOTE-TEXT\n";
    let advice = [
        crate::advice_versions::doc("advice/map", &map.to_string()),
        crate::advice_versions::doc("advice/alerts/triage-an-alert", note),
        crate::advice_reads::skill("onboard-a-customer", "ACME-SKILL-TEXT", &["*"]),
        crate::advice_reads::index(
            "index~all",
            &[("onboard-a-customer", "a new customer is set up xonboard")],
            &["*"],
        ),
    ];
    store().commit(&scope, "test", &advice, &[]).await.unwrap();
    let carol = id_token(&issuer, "carol@acme.com");
    let ask = async |s: &str, path: &str, body: Value| -> Value {
        // The other server may not have read the new org yet.
        let up = Instant::now();
        loop {
            let (status, said) = post(&format!("{s}{path}?org=acme"), &carol, &body).await;
            if status == 200 {
                return serde_json::from_str(&said).unwrap();
            }
            assert!(
                up.elapsed() < Duration::from_secs(30),
                "{path} {body}: {status} {said}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    let flush = async || memstore::sessions::flush().await.unwrap();
    let start = async |task: &str| {
        let v = ask(one, "/sessions", json!({"task": task, "context": task})).await;
        flush().await;
        v["session_id"].as_str().unwrap().to_string()
    };
    let stop = async |s: &str, id: &str, part: Option<(u64, u64)>, said: &str| -> Value {
        let mut body =
            json!({"session_id": id, "event": {"kind": "stop"}, "conversation_so_far": said});
        if let Some((from, to)) = part {
            body["conversation_from"] = json!(from);
            body["conversation_to"] = json!(to);
        }
        ask(s, "/advice", body).await
    };
    // Every episode kept, forgotten or not, by its text.
    let texts = async || -> Vec<(Episode, String)> {
        let store = store();
        let all = store.current_episodes(&scope).await.unwrap();
        let mut bodies = store
            .episode_bodies(&scope, all.keys().cloned().collect())
            .await
            .unwrap();
        let said = |e: Episode| {
            let b = bodies.remove(&e.episode_id).unwrap_or_default();
            (e, String::from_utf8_lossy(&b).into_owned())
        };
        all.into_values().map(said).collect()
    };
    // The newest episode that says `tag`: a part of a conversation, or one kept whole.
    let newest = async |tag: &str, part: bool| -> Episode {
        let all = texts().await.into_iter();
        let of = all.filter(|(e, t)| {
            let whole = e.document.as_deref().map(|d| d.ends_with("/conversation"));
            t.contains(tag) && whole == Some(!part)
        });
        of.map(|(e, _)| e)
            .max_by_key(|e| e.occurred_at)
            .unwrap_or_else(|| panic!("nothing kept says {tag}"))
    };
    let forget = async |tag: &str, part: bool| {
        let id = newest(tag, part).await.episode_id;
        ask(one, "/forget", json!({"episode_id": id})).await;
    };
    // The texts of session `id`'s conversation still read, parts and whole.
    let left = async |id: &str| -> Vec<String> {
        let store = store();
        let vis = store
            .fresh_visibility(&scope, memstore::MAIN)
            .await
            .unwrap();
        let of = format!("sessions/{id}/conversation");
        let all = texts().await.into_iter();
        all.filter(|(e, _)| e.document.as_deref().is_some_and(|d| d.starts_with(&of)))
            .filter(|(e, _)| !vis.is_gone(&e.episode_id))
            .map(|(_, t)| t)
            .collect()
    };
    // The end's record of session `id`, if one was written.
    let record = async |id: &str| -> Option<String> {
        let tail = format!("memstore:session:{id}");
        let of = texts().await;
        of.into_iter()
            .find(|(e, _)| e.source.ends_with(&tail))
            .map(|(_, t)| t)
    };
    let page = async |s: &str, id: &str| -> String {
        let page = json!({"op": "conversation", "org": "acme", "id": id, "full": true});
        // The server lists what it just wrote once it has read it back.
        let up = Instant::now();
        loop {
            let (status, said) = post(&format!("{s}/admin"), ADMIN_KEY, &page).await;
            if status == 200 {
                return said;
            }
            assert!(
                up.elapsed() < Duration::from_secs(30),
                "{id}: {status} {said}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    // The other server's state holds the forget of `tag`, so no removal makes it build another, then is from after
    // session `id` opened and before anything said in it.
    let settled = async |gone: &str, tag: &str, id: &str| {
        let up = Instant::now();
        while page(two, gone).await.contains(tag) {
            assert!(up.elapsed() < Duration::from_secs(30), "never seen gone");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        page(two, id).await;
    };
    let whole = |n: &str| {
        format!("User: xstays{n} is said\nUser: xback{n} is said\nUser: xagain{n} is said")
    };
    let not_kept = |v: &Value| v.to_string().contains("was not kept");

    // A conversation sent whole: forgotten, then sent with more.
    let doc = start("draft the renewal").await;
    let said = stop(one, &doc, None, "User: xbackdoc is said").await;
    assert!(!not_kept(&said), "{said}");
    flush().await;
    forget("xbackdoc", false).await;
    let said = stop(one, &doc, None, &whole("doc")).await;
    assert!(not_kept(&said), "a stop says so: {said}");
    assert!(!page(one, &doc).await.contains("xagain"), "held");
    // Its opening ask is in nothing that was forgotten: the end keeps it, with the outcome.
    let end = json!({"session_id": doc, "transcript": whole("doc"), "outcome": "sent it"});
    let said = ask(one, "/sessions/end", end).await;
    assert_eq!(said["forgotten"], true, "{said}");
    assert!(not_kept(&said), "{said}");
    flush().await;
    let kept = record(&doc).await.expect("the end's record");
    assert!(
        kept.contains("draft the renewal") && kept.contains("sent it"),
        "{kept}"
    );

    // The opening ask is in what was forgotten: no record says it again.
    let asked = start("xbackasked for the renewal").await;
    stop(one, &asked, None, "User: xbackasked for the renewal").await;
    flush().await;
    forget("xbackasked", false).await;
    let end = json!({"session_id": asked, "transcript": whole("asked"), "outcome": "sent it"});
    ask(one, "/sessions/end", end).await;
    flush().await;
    assert_eq!(record(&asked).await, None);

    // One of a hook's parts forgotten, then all of it sent whole, a wider part of it, and its end with a transcript:
    // what is left is the other part, and what the wider one says after the entries forgotten.
    let parts = start("draft the renewal, in parts").await;
    stop(one, &parts, Some((0, 2)), "User: xstaysparts is said").await;
    stop(one, &parts, Some((2, 4)), "User: xbackparts is said").await;
    flush().await;
    forget("xbackparts", true).await;
    stop(one, &parts, None, &whole("parts")).await;
    let wider = "User: xbackparts is said\nUser: xstayswider is said";
    stop(one, &parts, Some((2, 6)), wider).await;
    flush().await;
    let kept = left(&parts).await;
    assert_eq!(kept.len(), 2, "{kept:?}");
    let kept = kept.join("\n");
    assert!(
        kept.contains("xstaysparts") && kept.contains("xstayswider") && !kept.contains("xback"),
        "{kept}"
    );
    let end = json!({"session_id": parts, "transcript": whole("parts"), "outcome": "sent it"});
    ask(one, "/sessions/end", end).await;
    flush().await;
    let kept = record(&parts).await.expect("the end's record");
    assert!(
        kept.contains("xstaysparts") && kept.contains("sent it") && !kept.contains("xback"),
        "{kept}"
    );

    // Kept whole at a step, then as a part that was forgotten: its end takes neither.
    let mixed = start("draft the renewal, mixed").await;
    stop(one, &mixed, None, "User: xbackmixed is said").await;
    stop(
        one,
        &mixed,
        Some((0, 2)),
        "User: xbackmixed is said\nClaude: noted",
    )
    .await;
    flush().await;
    // That part alone, as a store may hold it.
    let part = newest("xbackmixed", true).await.episode_id;
    let mine = |_: &str| true;
    let done = store()
        .forget_with(&scope, "carol@acme.com", &part, &mine, &[])
        .await;
    assert!(done.unwrap().is_some());
    let up = Instant::now();
    while page(one, &mixed).await.contains("xback") {
        assert!(up.elapsed() < Duration::from_secs(30), "never seen gone");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    ask(one, "/sessions/end", json!({"session_id": mixed})).await;
    flush().await;
    let kept = record(&mixed).await.expect("the end's record");
    assert!(!kept.contains("xback"), "{kept}");

    // Forgetting a part takes the conversation kept whole with it, and the other way.
    let mut last = String::new();
    for part in [true, false] {
        let both = start(&format!("draft the renewal, both {part}")).await;
        let tag = format!("xbackboth{part}");
        stop(one, &both, None, &format!("User: {tag} is said")).await;
        stop(
            one,
            &both,
            Some((0, 2)),
            &format!("User: {tag} is said\nClaude: noted"),
        )
        .await;
        flush().await;
        assert_eq!(left(&both).await.len(), 2);
        forget(&tag, part).await;
        assert_eq!(left(&both).await, Vec::<String>::new(), "{part}");
        // That part came after the whole text, so it held all of it: the next one is kept.
        let next = format!("User: xstaysboth{part} is said");
        stop(one, &both, Some((2, 4)), &next).await;
        flush().await;
        assert_eq!(left(&both).await, [next], "{part}");
        last = both;
    }

    // The conversation kept whole reached past the last part written: a part held on another server when it is
    // forgotten, and what its hook sends again from there, aren't kept. What it sends next is, whatever it repeats.
    // The other server reads the tables again behind its own reads, so now and then it has what was just said: another
    // session then, until one it is behind on.
    let up = Instant::now();
    let again = loop {
        let id = start("draft the renewal, again").await;
        settled(&last, "xbackboth", &id).await;
        stop(one, &id, Some((0, 2)), "User: xbackfirst is said").await;
        stop(one, &id, None, "User: xbackagain is said\nUser: yes").await;
        flush().await;
        if !page(two, &id).await.contains("xbackagain") {
            break id;
        }
        assert!(up.elapsed() < Duration::from_secs(60), "never behind");
    };
    let next = "User: xbackagain is said\nClaude: noted";
    stop(two, &again, Some((2, 4)), next).await;
    forget("xbackagain", false).await;
    flush().await;
    assert_eq!(left(&again).await, Vec::<String>::new(), "held");
    let more = "User: xbackagain, told another way\nUser: xagainmore is said";
    let said = stop(one, &again, Some((2, 6)), more).await;
    assert_eq!(said["kept_to"], 6, "{said}");
    let later = "User: yes\nUser: xstaysagain is said";
    stop(one, &again, Some((6, 8)), later).await;
    flush().await;
    assert_eq!(left(&again).await, [later]);
    // That one forgotten too, what was refused before it still is.
    forget("xstaysagain", true).await;
    let said = stop(one, &again, Some((2, 6)), more).await;
    assert_eq!(said["kept_to"], 6, "{said}");
    flush().await;
    assert_eq!(left(&again).await, Vec::<String>::new());

    // Nor is a part another server holds that says a part forgotten since again, where nothing was kept whole.
    let up = Instant::now();
    let wide = loop {
        let id = start("draft the renewal, wide").await;
        settled(&again, "xstaysagain", &id).await;
        stop(one, &id, Some((0, 2)), "User: xbackwide is said").await;
        flush().await;
        if !page(two, &id).await.contains("xbackwide") {
            break id;
        }
        assert!(up.elapsed() < Duration::from_secs(60), "never behind");
    };
    let wider = "User: xbackwide is said\nUser: xagainwide is said";
    stop(two, &wide, Some((0, 4)), wider).await;
    forget("xbackwide", true).await;
    flush().await;
    assert_eq!(left(&wide).await, Vec::<String>::new(), "held, wider");

    // With no part written before the forget, nothing tells how far the whole text went: no part is kept after it.
    let only = start("draft the renewal, only whole").await;
    stop(one, &only, None, "User: xbackonly is said").await;
    flush().await;
    forget("xbackonly", false).await;
    for (from, to) in [(0, 2), (2, 4)] {
        let said = stop(one, &only, Some((from, to)), "User: xagainonly is said").await;
        assert_eq!(said["kept_to"], to, "{said}");
    }
    flush().await;
    assert_eq!(left(&only).await, Vec::<String>::new());

    // What another server holds when the forget comes: a whole conversation, and an end's record.
    let (held, ended) = (
        start("draft the renewal, held").await,
        start("draft the renewal, ended").await,
    );
    // Read there first: an end that reaches a server before the session's row does ends a copy of it, by another id.
    for id in [&held, &ended] {
        page(two, id).await;
    }
    for (id, n) in [(&held, "held"), (&ended, "ended")] {
        stop(one, id, None, &format!("User: xback{n} is said")).await;
    }
    flush().await;
    let said = stop(two, &held, None, &whole("held")).await;
    assert!(!not_kept(&said), "nothing was forgotten yet: {said}");
    // It knows the session by now: ending one it doesn't opens a copy of it, under an id of its own.
    page(two, &ended).await;
    let end = json!({"session_id": ended, "transcript": whole("ended"), "outcome": "sent it"});
    let said = ask(two, "/sessions/end", end).await;
    assert!(said["forgotten"].is_null(), "{said}");
    assert!(
        page(two, &ended).await.contains("xagainended"),
        "held there"
    );
    forget("xbackheld", false).await;
    forget("xbackended", false).await;
    flush().await;
    for id in [&held, &ended] {
        assert!(!page(two, id).await.contains("xagain"), "{id}");
    }
    assert_eq!(record(&ended).await, None);

    // Text sent to a server that hasn't read the forget yet: one of the whole conversation (a stop, an ask by either
    // route, a hook's ask, an end), and a wider part of a conversation a part of which was forgotten.
    let mut lagged: Vec<String> = vec![];
    let mut last = (wide.clone(), "xbackwide".to_string());
    let mut taken = vec![];
    for n in [
        "lagstop", "lagask", "lagtool", "laghook", "lagend", "lagpart",
    ] {
        let part = (n == "lagpart").then_some((0, 2));
        // It may have built its next state meanwhile: then once more, with another session.
        let mut tries = 0;
        let id = &loop {
            let id = start(&format!("draft the renewal, {n}")).await;
            settled(&last.0, &last.1, &id).await;
            stop(one, &id, part, &format!("User: xback{n} is said")).await;
            flush().await;
            if !page(two, &id).await.contains("xback") {
                break id;
            }
            tries += 1;
            assert!(tries < 5, "{n}: never behind");
        };
        forget(&format!("xback{n}"), part.is_some()).await;
        let q = "how do I xonboard someone";
        let ask_with = json!({"session_id": id, "question": q, "conversation_so_far": whole(n)});
        let refused = match n {
            "lagstop" => not_kept(&stop(two, id, None, &whole(n)).await),
            "lagask" => ask(two, "/advice", ask_with).await["forgotten"] == true,
            "lagtool" => {
                let (_, raw) = mcp_call(two, "?org=acme", &carol, "get_advice", ask_with).await;
                tool_text(&raw).0.contains("was not kept")
            }
            // Answered within the hook's wait, with or without what it found: what matters is what was read.
            "laghook" => {
                let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                  "params": {"name": "get_advice", "arguments": ask_with}});
                let (code, raw) = post(&format!("{two}/mcp/hook?org=acme"), &carol, &call).await;
                assert!(code == 200 && !tool_text(&raw).1, "{n}: {code} {raw}");
                true
            }
            "lagend" => {
                let end = json!({"session_id": id, "transcript": whole(n), "outcome": "sent it"});
                ask(two, "/sessions/end", end).await["forgotten"] == true
            }
            // Placed by its entries: it starts at those forgotten.
            _ => {
                let wider = format!("User: xagain{n} is said\nUser: xagain{n} too");
                stop(two, id, Some((0, 4)), &wider).await;
                true
            }
        };
        // Before anything held is written.
        if !refused || page(two, id).await.contains("xagain") {
            taken.push(n);
        }
        flush().await;
        last = (id.clone(), format!("xback{n}"));
        lagged.push(id.clone());
    }
    assert_eq!(taken, [""; 0], "taken by a server that is behind");

    // An ask for advice that brings the whole conversation, by either route; and one of a session of which nothing was
    // forgotten, last: the notes are read from one text at a time.
    let (advised, control) = (
        start("draft the renewal, advised").await,
        start("draft the renewal, control").await,
    );
    stop(one, &advised, None, "User: xbackadvised is said").await;
    // Read for notes in the background: that prompt is before the forget.
    let up = Instant::now();
    while !(seen.lock().unwrap().iter()).any(|p| p.contains("xbackadvised")) {
        assert!(up.elapsed() < Duration::from_secs(30), "never read");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    flush().await;
    forget("xbackadvised", false).await;
    let sent = seen.lock().unwrap().len();
    for (id, n, gone) in [(&advised, "advised", true), (&control, "control", false)] {
        let args =
            |q: &str| json!({"session_id": id, "question": q, "conversation_so_far": whole(n)});
        for (q, served) in [
            ("how do I xonboard someone", "ACME-SKILL-TEXT"),
            ("an xtriage alert fired", "ACME-NOTE-TEXT"),
        ] {
            let up = Instant::now();
            loop {
                let v = ask(one, "/advice", args(q)).await;
                assert_eq!(v["forgotten"] == true, gone, "{v}");
                // It may take a moment to reach its reader, and is served once.
                if v.to_string().contains(served) {
                    break;
                }
                assert!(up.elapsed() < Duration::from_secs(30), "{v}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
        // A hook's step, on the hooks' own route: the lines of the note are judged against how the conversation ends.
        let before = seen.lock().unwrap().len();
        let mut step = args("an xtriage alert fired again");
        step["moment"] = json!("next");
        step["decide"] = json!(true);
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": "get_advice", "arguments": step}});
        let (_, raw) = post(&format!("{one}/mcp/hook?org=acme"), &carol, &call).await;
        assert!(!tool_text(&raw).1, "{raw}");
        let judged: Vec<String> = (seen.lock().unwrap()[before..].iter())
            .filter(|p| p.starts_with('{') && p.contains("\"task\":"))
            .cloned()
            .collect();
        let judged = judged.join("\n");
        assert!(judged.contains("conversation_end"), "no step: {judged}");
        assert_eq!(judged.contains(&format!("xback{n}")), !gone, "{judged}");
        for moment in ["start", "stuck", "done"] {
            let mut a = args("how do I xonboard another");
            a["moment"] = json!(moment);
            let (_, raw) = mcp_call(one, "?org=acme", &carol, "get_advice", a).await;
            let (text, failed) = tool_text(&raw);
            assert!(!failed, "{moment}: {raw}");
            assert_eq!(text.contains("was not kept"), gone, "{moment}: {text}");
        }
        flush().await;
    }
    let end = json!({"session_id": control, "transcript": whole("control"), "outcome": "sent it"});
    let said = ask(one, "/sessions/end", end).await;
    assert!(said["forgotten"].is_null() && !not_kept(&said), "{said}");
    flush().await;
    let kept = record(&control).await.expect("the control's record");
    assert!(
        kept.contains("xbackcontrol") && kept.contains("xagaincontrol"),
        "{kept}"
    );
    assert!(page(one, &control).await.contains("xagaincontrol"));

    // Every copy, of what was sent after a forget. The control's are there, so each is looked for where it would be.
    // `held` and `ended` were read for notes before their forget.
    let logged = || {
        let mut said = String::new();
        let mut dirs = vec![log.clone()];
        while let Some(d) = dirs.pop() {
            for f in std::fs::read_dir(d).into_iter().flatten().flatten() {
                match f.path().is_dir() {
                    true => dirs.push(f.path()),
                    false => {
                        // One taken since it was listed says nothing.
                        let read = std::fs::read(f.path()).unwrap_or_default();
                        said.push_str(&String::from_utf8_lossy(&read))
                    }
                }
            }
        }
        said
    };
    let up = Instant::now();
    while !(seen.lock().unwrap().iter()).any(|p| p.contains("xagaincontrol"))
        || !logged().contains("xagaincontrol")
    {
        assert!(up.elapsed() < Duration::from_secs(30), "no control");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let prompts = seen.lock().unwrap().join("\n");
    let after = seen.lock().unwrap()[sent..].join("\n");
    // The note served is read against the run at a later moment.
    assert!(
        (seen.lock().unwrap().iter())
            .any(|p| p.contains("at a moment of its work") && p.contains("xagaincontrol")),
        "no control at a moment"
    );
    assert!(!after.contains("xbackadvised"), "a prompt says it again");
    let kept: String = texts().await.into_iter().map(|(_, t)| t + "\n").collect();
    assert!(kept.contains("xagaincontrol"));
    for tag in [
        "xagaindoc",
        "xagainasked",
        "xagainparts",
        "xagainmore",
        "xagainonly",
        "xagainadvised",
        "xagainlagstop",
        "xagainlagask",
        "xagainlagtool",
        "xagainlaghook",
        "xagainlagend",
        "xagainlagpart",
    ] {
        for (what, said) in [("a prompt", &prompts), ("the training log", &logged())] {
            assert!(!said.contains(tag), "{what} says {tag}");
        }
    }
    let behind = lagged.iter();
    for id in [&doc, &asked, &parts, &held, &ended, &advised]
        .into_iter()
        .chain(behind)
    {
        assert!(!page(one, id).await.contains("xagain"), "{id}");
    }
    for tag in kept.split(|c: char| !c.is_alphanumeric()) {
        assert!(
            !tag.starts_with("xagain") || tag == "xagaincontrol",
            "an episode says {tag}"
        );
    }

    // The control's, forgotten now: what the log holds of it goes at once, its questions and its run read at a moment.
    forget("xagaincontrol", false).await;
    let said = logged();
    assert!(!said.contains("xagaincontrol"), "the training log");
    // A question on its way to the log as its session is forgotten on the other server: not marked yet, then marked.
    let up = async |what: &str, is: &(dyn Fn() -> bool + Sync)| {
        let up = Instant::now();
        while !is() {
            assert!(up.elapsed() < Duration::from_secs(30), "{what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    // One asked outside any session is never logged: the controls below are asked after it.
    let outside = json!({"question": "an xtriage alert fired xoutside"});
    let said = ask(one, "/advice", outside).await.to_string();
    assert!(said.contains("ACME-NOTE-TEXT"), "{said}");
    // How many calls weren't kept, their session forgotten since.
    let dropped = async || -> u64 {
        let said = CLIENT.get(format!("{one}/metrics")).bearer_auth(ADMIN_KEY);
        let said = said.send().await.unwrap().text().await.unwrap();
        let of = "memstore_training_log_queue_total{outcome=\"forgotten\"} ";
        let mut lines = said.lines();
        let n = lines.find_map(|l| l.strip_prefix(of));
        n.map_or(0, |n| n.trim().parse().unwrap())
    };
    // Of a session in conversation `thread`, of which nothing but its row and its questions is kept.
    let start_in = async |thread: &str| -> String {
        let of =
            json!({"harness": "claude-code", "thread": thread, "context": "draft the renewal"});
        let v = ask(one, "/sessions", of).await;
        flush().await;
        v["session_id"].as_str().unwrap().to_string()
    };
    let forget_whole = async |s: &str, thread: &str| {
        let of = json!({"app": "claude-code", "session_id": thread});
        let v = ask(s, "/turns/forget", of).await;
        assert_eq!(v["forgotten"], true, "{v}");
    };
    for (point, tag, whole) in [
        ("queued", "xlateone", None),
        ("queued_record", "xlatetwo", None),
        ("queued", "xwholeone", Some(two)),
        ("queued_record", "xwholetwo", Some(two)),
        ("queued", "xwholethree", Some(one)),
        ("queued_record", "xwholefour", Some(one)),
    ] {
        let late = match whole {
            None => start("draft the renewal, late").await,
            Some(_) => start_in(tag).await,
        };
        let on = start("draft the renewal, on").await;
        let q = format!("an xtriage alert fired {tag}");
        if whole.is_none() {
            stop(one, &late, None, &format!("User: {q}")).await;
            flush().await;
        }
        let _ = std::fs::remove_file(hold.join(format!("{point}.at")));
        std::fs::write(hold.join(point), "").unwrap();
        ask(one, "/advice", json!({"session_id": late, "question": q})).await;
        up("nothing is logged", &|| {
            hold.join(format!("{point}.at")).exists()
        })
        .await;
        match whole {
            None => {
                let id = newest(tag, false).await.episode_id;
                ask(two, "/forget", json!({"episode_id": id})).await;
            }
            Some(s) => forget_whole(s, tag).await,
        }
        assert!(!logged().contains(tag), "{point}: held");
        let were = dropped().await;
        std::fs::remove_file(hold.join(point)).unwrap();
        // One asked after it, of which nothing is forgotten, is logged.
        let q = format!("an xtriage alert fired xon{tag}");
        ask(one, "/advice", json!({"session_id": on, "question": q})).await;
        up("no control", &|| logged().contains(&format!("xon{tag}"))).await;
        let since = Instant::now();
        while dropped().await == were {
            assert!(since.elapsed() < Duration::from_secs(30), "{point}: kept");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        up(point, &|| !logged().contains(&format!("fired {tag}"))).await;
    }
    assert!(!logged().contains("xoutside"), "asked outside a session");
    // Logged already as its conversation is forgotten whole, the session open still: gone at once.
    let open = start_in("xwholeopen").await;
    let q = "an xtriage alert fired xwholeopen";
    ask(one, "/advice", json!({"session_id": open, "question": q})).await;
    up("no control", &|| logged().contains("xwholeopen")).await;
    forget_whole(two, "xwholeopen").await;
    assert!(!logged().contains("xwholeopen"), "an open session's");
    // Nor is what its client asks on, on the server that took the forget or the other.
    for (s, tag) in [(two, "xwholenext"), (one, "xwholeother")] {
        let open = start_in(tag).await;
        forget_whole(two, tag).await;
        let q = format!("an xtriage alert fired {tag}");
        let said = ask(s, "/advice", json!({"session_id": open, "question": q})).await;
        assert!(said.to_string().contains("ACME-NOTE-TEXT"), "{said}");
        let on = start("draft the renewal, on").await;
        let q = format!("an xtriage alert fired xon{tag}");
        ask(s, "/advice", json!({"session_id": on, "question": q})).await;
        up("no control", &|| logged().contains(&format!("xon{tag}"))).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!logged().contains(&format!("fired {tag}")), "{tag}");
    }
    // Only its end's record holds what was said: that forgotten, its question goes from the log.
    let ended = start("draft the renewal, ended").await;
    let q = "an xtriage alert fired xlateended";
    ask(one, "/advice", json!({"session_id": ended, "question": q})).await;
    up("no control", &|| logged().contains("xlateended")).await;
    let end = json!({"session_id": ended, "transcript": format!("User: {q}"), "outcome": "done"});
    ask(one, "/sessions/end", end).await;
    flush().await;
    let of = format!("memstore:session:{ended}");
    let mut all = texts().await.into_iter();
    let (e, _) = all.find(|(e, _)| e.source.ends_with(&of)).unwrap();
    ask(two, "/forget", json!({"episode_id": e.episode_id})).await;
    assert!(!logged().contains("xlateended"), "the record's");
    // One written as its session was forgotten, on a server that stops before it removes it: no export reads it, and
    // the next sweep removes it.
    for (tag, whole) in [("xlatestop", false), ("xwholestop", true)] {
        let late = match whole {
            false => start("draft the renewal, last").await,
            true => start_in(tag).await,
        };
        let q = format!("an xtriage alert fired {tag}");
        if !whole {
            stop(one, &late, None, &format!("User: {q}")).await;
            flush().await;
        }
        let _ = std::fs::remove_file(hold.join("queued_written.at"));
        std::fs::remove_file(hold.join("queued_record.at")).unwrap();
        std::fs::write(hold.join("queued_record"), "").unwrap();
        std::fs::write(hold.join("queued_written"), "stop").unwrap();
        ask(one, "/advice", json!({"session_id": late, "question": q})).await;
        up("nothing is logged", &|| {
            hold.join("queued_record.at").exists()
        })
        .await;
        match whole {
            false => {
                let id = newest(tag, false).await.episode_id;
                ask(two, "/forget", json!({"episode_id": id})).await;
            }
            true => forget_whole(two, tag).await,
        }
        std::fs::remove_file(hold.join("queued_record")).unwrap();
        up("nothing is written", &|| logged().contains(tag)).await;
        let mut out = vec![];
        memstore::train_data::export(&store(), &scope, true, &mut out)
            .await
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("xonxlatetwo") && !out.contains(tag));
        memstore::train_data::sweep(&store(), None).await.unwrap();
        assert!(!logged().contains(tag), "the sweep");
    }
}

/// A conversation its person forgets whole leaves nothing anyone reads, whatever kept it and whatever comes after: one
/// open with nothing stored yet, one another server holds some of, one whose server stops right after, what its hooks
/// send later, and a new session in it. Another person's conversation of the same id stays, and a purge takes the
/// words of its rows. `xall` is what was forgotten.
#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_forgotten_whole_is_read_nowhere() {
    if !crate::own_process("isolation::a_conversation_forgotten_whole_is_read_nowhere") {
        return;
    }
    let hold = tempfile::tempdir().unwrap();
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe {
        for (k, v) in [
            ("AMPUP_MEMORY_LLM", "off"),
            // What is held is written when this says so.
            ("AMPUP_MEMORY_SESSION_FLUSH_SECS", "3600"),
            ("AMPUP_MEMORY_SESSIONS_PER_DAY", "60"),
            (
                "AMPUP_MEMORY_TEST",
                &format!("train_log_hold={}", hold.path().display()),
            ),
        ] {
            std::env::set_var(k, v);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let issuer = start_idp().await;
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let catalog = platform::local_dir(&dir.path().join("memory"))
        .await
        .unwrap();
    let base = dir.path().join("index").display().to_string();
    // The tables as they are, none held from before.
    let store = || Store::new(catalog.clone()).with_index_base(base.clone());
    store().ensure_scope(&Scope::Org).await.unwrap();
    let another = async || -> String {
        let auth = TokenAuth::new(Some(&keys.to_string()), None)
            .unwrap()
            .allow_local_issuers()
            .with_oidc(
                OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                    .await
                    .unwrap(),
            );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let options = Options {
            listener: Some(listener),
            catalog: Some(catalog.clone()),
            index_base: Some(base.clone()),
            token_auth: Some(auth),
            ..Default::default()
        };
        tokio::spawn(serve_with(port, Scope::Org, vec![], options));
        format!("http://127.0.0.1:{port}")
    };
    let servers = [another().await, another().await];
    let (one, two) = (servers[0].as_str(), servers[1].as_str());
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "amy@acme.com"}),
        json!({"op": "invite", "org": "acme", "members": [{"user": "carol@acme.com"}, {"user": "dan@acme.com"}]}),
    ] {
        admin(one, change).await;
    }
    let scope = Scope::org("acme").unwrap();
    store().ensure_scope(&scope).await.unwrap();
    let (amy, carol) = (
        id_token(&issuer, "amy@acme.com"),
        id_token(&issuer, "carol@acme.com"),
    );
    let ask = async |s: &str, who: &str, path: &str, body: Value| -> Value {
        // The other server may not have read the new org, or the other's new session, yet.
        let up = Instant::now();
        loop {
            let (status, said) = post(&format!("{s}{path}?org=acme"), who, &body).await;
            if status == 200 {
                return serde_json::from_str(&said).unwrap();
            }
            assert!(
                up.elapsed() < Duration::from_secs(20),
                "{path} {body}: {status} {said}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    let flush = async || memstore::sessions::flush().await.unwrap();
    let start = async |s: &str, who: &str, thread: &str, said: &str| -> String {
        let of =
            json!({"harness": "claude-code", "thread": thread, "repo": "shop", "context": said});
        let v = ask(s, who, "/sessions", of).await;
        v["session_id"].as_str().unwrap().to_string()
    };
    let stop = async |s: &str, who: &str, id: &str, part: Option<(u64, u64)>, said: &str| {
        let mut body = json!({"session_id": id, "event": {"kind": "stop"},
                              "conversation_so_far": format!("User: {said}")});
        if let Some((from, to)) = part {
            body["conversation_from"] = json!(from);
            body["conversation_to"] = json!(to);
        }
        ask(s, who, "/advice", body).await
    };
    let note = async |who: &str, thread: &str, said: &str| {
        let of =
            json!({"source": format!("claude-code:shop:{thread}"), "body": said, "mine": true});
        ask(one, who, "/remember", of).await
    };
    let forget = async |s: &str, thread: &str| {
        let of = json!({"app": "claude-code", "session_id": thread});
        let v = ask(s, &carol, "/turns/forget", of).await;
        assert_eq!(v["forgotten"], true, "{v}");
    };
    // Where `tag` is still read: an episode someone may read, or a page of either server, as `who` and as an admin.
    let read = async |who: &str, tag: &str, ids: &[&str]| -> Vec<String> {
        let fresh = store();
        let all = fresh.current_episodes(&scope).await.unwrap();
        let vis = fresh
            .fresh_visibility(&scope, memstore::MAIN)
            .await
            .unwrap();
        let mut out = vec![];
        let of = all.keys().filter(|id| !vis.is_gone(id)).cloned().collect();
        for (id, body) in fresh.episode_bodies(&scope, of).await.unwrap() {
            if String::from_utf8_lossy(&body).contains(tag) {
                out.push(all[&id].source.clone());
            }
        }
        for s in [one, two] {
            let of = json!({"op": "agent_sessions", "harness": "claude-code"});
            if ask(s, who, "/browse", of).await.to_string().contains(tag) {
                out.push(format!("{s} /browse agent_sessions"));
            }
            for id in ids {
                let of = json!({"op": "conversation", "org": "acme", "id": id, "full": true});
                let (_, said) = post(&format!("{s}/admin"), ADMIN_KEY, &of).await;
                if said.contains(tag) {
                    out.push(format!("{s} /admin conversation"));
                }
            }
        }
        out.sort();
        out
    };
    // Nothing of `tag`, once each server has read the forget.
    let nowhere = async |when: &str, tag: &str, ids: &[&str]| {
        let up = Instant::now();
        loop {
            let left = read(&carol, tag, ids).await;
            if left.is_empty() {
                return;
            }
            assert!(up.elapsed() < Duration::from_secs(10), "{when}: {left:?}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };

    // How many of the log's rows, listed or not, say `tag`.
    let logged = async |tag: &str| -> usize {
        let rows = store()
            .side_rows_now(&scope.namespace(), memstore::QA_LOG)
            .await
            .unwrap();
        rows.iter()
            .map(|b| {
                let q = b.column_by_name("question").unwrap();
                let q = q.as_any().downcast_ref::<arrow_array::StringArray>();
                q.unwrap()
                    .iter()
                    .flatten()
                    .filter(|q| q.contains(tag))
                    .count()
            })
            .sum()
    };

    // Whose ids the log's rows hold, those no listing shows too.
    let named = async |id: &str| -> Vec<String> {
        let ns = scope.namespace();
        let rows = store().side_rows_now(&ns, memstore::QA_LOG).await.unwrap();
        let ids = rows.iter().flat_map(|b| {
            let of = b.column_by_name("answer_id").unwrap();
            let of = of.as_any().downcast_ref::<arrow_array::StringArray>();
            of.unwrap()
                .iter()
                .flatten()
                .map(String::from)
                .collect::<Vec<_>>()
        });
        ids.filter(|i| i.contains(id)).collect()
    };

    // Open, with nothing of it stored yet: all of it is held by its server.
    let open = start(one, &carol, "t-open", "xallopen launch plan").await;
    stop(one, &carol, &open, Some((0, 2)), "xallopen is said").await;
    assert!(!read(&carol, "xallopen", &[&open]).await.is_empty());
    forget(one, "t-open").await;
    // Its client goes on by a server that has no row of it, as when the one that holds it stops.
    let end = json!({"session_id": open, "harness": "claude-code", "transcript": "User: xallopen goes on",
                     "outcome": "xallopen done"});
    let ended = ask(two, &carol, "/sessions/end", end).await;
    nowhere("held", "xallopen", &[&open]).await;
    assert_eq!(ended["forgotten"], true, "{ended}");
    flush().await;
    nowhere("held, then flushed", "xallopen", &[&open]).await;

    // Only the record of a session forgotten, then the same session sent by an index of the machine's past ones, which
    // names it by the conversation's id, in other words: it stays forgotten, and nobody else learns it was here.
    let past = start(one, &carol, "t-past-1", "xpastone launch plan").await;
    let end = json!({"session_id": past, "harness": "claude-code", "thread": "t-past-1",
                     "transcript": "User: xpastone is said\nAssistant: done"});
    ask(one, &carol, "/sessions/end", end).await;
    flush().await;
    let had = async |who: &str| -> Value {
        let of = json!({"op": "sessions_had", "ids": ["t-past-1", past, "t-never-1"]});
        ask(two, who, "/browse", of).await
    };
    assert_eq!(had(&carol).await["kept"], json!([past, "t-past-1"]));
    let fresh = store();
    let all = fresh.current_episodes(&scope).await.unwrap();
    let bodies = fresh
        .episode_bodies(&scope, all.keys().cloned().collect())
        .await
        .unwrap();
    for (id, body) in bodies {
        if String::from_utf8_lossy(&body).contains("xpastone") {
            ask(one, &carol, "/forget", json!({"episode_id": id})).await;
        }
    }
    nowhere("its record forgotten", "xpastone", &[]).await;
    assert_eq!(had(&carol).await["not_kept"], json!([past, "t-past-1"]));
    let theirs = had(&amy).await;
    assert_eq!(
        (&theirs["kept"], &theirs["not_kept"]),
        (&json!([]), &json!([]))
    );
    for s in [one, two] {
        let again = json!({"session_id": "t-past-1", "thread": "t-past-1", "harness": "claude-code",
                           "occurred_at": memstore::now_micros() - 86_400_000_000,
                           "transcript": "User: xpastone in other words\nAssistant: done"});
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": "end_session", "arguments": again}});
        let (_, said) = post(&format!("{s}/mcp/hook?org=acme"), &carol, &call).await;
        assert!(said.contains("has ended, and isn't kept"), "{said}");
    }
    flush().await;
    nowhere("sent again", "xpastone", &[]).await;

    // The server that held it gone, so no server knows its id: its client's next calls name the conversation it is of.
    // Somebody else's calls that name it are of their own conversation.
    forget(two, "t-gone").await;
    let goes_on = async |who: &str, id: &str, thread: &str, first: &str, tag: &str| -> Value {
        let mut args = json!({"session_id": id, "harness": "claude-code", "thread": thread});
        if first == "agent" {
            // The agent's own call first, which knows the session's id alone.
            let own = json!({"session_id": id, "question": format!("fix {tag} in the shop")});
            let (status, _) = mcp_call(one, "?org=acme", who, "get_advice", own).await;
            assert_eq!(status, 200);
        }
        if first != "end" {
            args["question"] = json!(format!("fix {tag} in the shop"));
            args["conversation_so_far"] = json!(format!("User: {tag} goes on"));
            if first != "question" {
                args["event"] = json!({"kind": "stop"});
            }
            let (status, raw) =
                mcp_call(one, "/hook?org=acme", who, "get_advice", args.clone()).await;
            // No model here answers a question; the session it is asked in is opened first.
            let (text, error) = tool_text(&raw);
            assert!(
                status == 200 && (!error || text == "tool failed"),
                "{first} {id}: {status} {raw}"
            );
        }
        args["transcript"] = json!(format!("User: {tag} ends"));
        args["outcome"] = json!(format!("{tag} done"));
        ask(one, who, "/sessions/end", args).await
    };
    let id = |n: usize| format!("7c1f2a10-{n:04}-4222-8333-94445555aaaa");
    for (n, first) in (0..).zip(["question", "stop", "end", "agent"]) {
        let tag = format!("xall{first}gone");
        goes_on(&carol, &id(n), "t-gone", first, &tag).await;
        flush().await;
        nowhere("its server gone", &tag, &[&id(n)]).await;
        assert_eq!(logged(&tag).await, 0, "{first}: logged once forgotten");
        let tag = format!("xherown{first}");
        let v = goes_on(&amy, &id(n + 4), "t-gone", first, &tag).await;
        assert!(v["forgotten"].is_null(), "told of another's forget: {v}");
        flush().await;
        assert!(
            !read(&amy, &tag, &[]).await.is_empty(),
            "{first}: hers is gone"
        );
    }
    // Named by somebody else's call, a conversation is shown nowhere beside theirs.
    let amys = start(one, &amy, "t-amys", "xamyslive plan").await;
    let v = goes_on(&carol, &id(8), "t-amys", "stop", "xcarols").await;
    assert!(!v.to_string().contains("xamyslive"), "{v}");
    flush().await;
    let of = json!({"op": "agent_sessions", "harness": "claude-code"});
    let said = ask(one, &carol, "/browse", of).await;
    let row = said["rows"].as_array().unwrap().iter();
    let row = row.into_iter().find(|r| r["thread"] == "t-amys");
    let copy = row.expect("hers isn't listed")["id"]
        .as_str()
        .unwrap()
        .to_string();
    let of = json!({"op": "conversation", "org": "acme", "id": copy, "full": true});
    let (_, shown) = post(&format!("{one}/admin"), ADMIN_KEY, &of).await;
    assert!(shown.contains("xcarols"), "{shown}");
    for said in [said.to_string(), shown] {
        assert!(!said.contains("xamyslive"), "{said}");
    }
    // Nor does Amy see Carol's beside hers.
    let of = json!({"op": "agent_sessions", "harness": "claude-code"});
    let said = ask(one, &amy, "/browse", of).await.to_string();
    let of = json!({"op": "conversation", "org": "acme", "id": amys, "full": true});
    let (_, shown) = post(&format!("{one}/admin"), ADMIN_KEY, &of).await;
    for said in [said, shown] {
        assert!(
            said.contains("xamyslive") && !said.contains("xcarols"),
            "{said}"
        );
    }
    // One a call opened by an id no server has stays open, and a start in its conversation isn't handed it.
    let of = json!({"session_id": id(9), "harness": "claude-code", "thread": "t-next", "question": "-",
                    "event": {"kind": "stop"}, "conversation_so_far": "User: xcarols too"});
    mcp_call(one, "/hook?org=acme", &carol, "get_advice", of).await;
    let next = start(one, &carol, "t-next", "xcarols next").await;
    assert!(!next.starts_with(&id(9)), "handed {next}");
    // Nor to who reads everyone's: a row each, neither a part of the other.
    let of = json!({"op": "agent_sessions", "harness": "claude-code", "whose": "all"});
    let rows = ask(one, &amy, "/browse", of).await;
    let rows = rows["rows"].as_array().unwrap().iter();
    assert_eq!(rows.filter(|r| r["thread"] == "t-amys").count(), 2);
    let of = json!({"op": "activity", "org": "acme", "light": true, "limit": 50});
    let (_, said) = post(&format!("{one}/admin"), ADMIN_KEY, &of).await;
    let said: Value = serde_json::from_str(&said).unwrap();
    let entries = said["entries"].as_array().unwrap().iter();
    let hers: Vec<&Value> = entries
        .filter(|e| e.to_string().contains("xcarols"))
        .collect();
    assert!(!hers.is_empty(), "{said}");
    assert!(hers.iter().all(|e| e["part"].is_null()), "{hers:?}");

    // Its row alone stored, and listed before the forget, which another server made: nothing was said in it that an
    // episode holds.
    let row = start(one, &carol, "t-row", "xallrow launch plan").await;
    flush().await;
    // Listed by this server alone, which goes on from its last listing where nothing was lost since.
    let listed = async |tag: &str| -> bool {
        let of = json!({"op": "agent_sessions", "harness": "claude-code"});
        let said = ask(one, &carol, "/browse", of).await;
        said.to_string().contains(tag)
    };
    let up = Instant::now();
    while !listed("xallrow").await {
        assert!(up.elapsed() < Duration::from_secs(10), "never listed");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let marker = Episode::sourced(
        "mcp:remember_memory:carol@acme.com:memstore:transcript:claude-code::t-row",
        b"Forgotten.",
        &[memstore::FORGOTTEN],
    )
    .version_of("transcripts/claude-code/t-row/t0000000000")
    .without_text_index();
    store()
        .commit(&scope, "carol@acme.com", &[marker], &[])
        .await
        .unwrap();
    let up = Instant::now();
    while listed("xallrow").await {
        assert!(up.elapsed() < Duration::from_secs(10), "listed still");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    nowhere("its row alone", "xallrow", &[&row]).await;

    // Open on the other server, its row held there still: it is written without its words.
    start(two, &carol, "t-held", "xallheld launch plan").await;
    let marker = Episode::sourced(
        "mcp:remember_memory:carol@acme.com:memstore:transcript:claude-code::t-held",
        b"Forgotten.",
        &[memstore::FORGOTTEN],
    )
    .version_of("transcripts/claude-code/t-held/t0000000000")
    .without_text_index();
    store()
        .commit(&scope, "carol@acme.com", &[marker], &[])
        .await
        .unwrap();
    // A slow machine may have stored it before the mark was.
    let before = logged("xallheld").await;
    flush().await;
    nowhere("its row held elsewhere", "xallheld", &[]).await;
    let after = logged("xallheld").await;
    assert_eq!(after, before, "written once forgotten");

    // Held by the other server alone, and forgotten through this one, which finds nothing of it: hidden as it lands.
    let of = |thread: &str| json!({"app": "claude-code", "session_id": thread});
    let ahead = start(two, &carol, "t-ahead", "xallahead launch plan").await;
    stop(two, &carol, &ahead, Some((0, 2)), "xallahead is said").await;
    let v = ask(one, &carol, "/turns/forget", of("t-ahead")).await;
    // A slow machine may have stored its row before it was forgotten, and then it is found.
    let before = logged("xallahead").await;
    assert!(
        v["forgotten"] == true && (v["found"] == false || before > 0),
        "{v}"
    );
    flush().await;
    nowhere("held by another alone", "xallahead", &[&ahead]).await;
    let v = stop(two, &carol, &ahead, Some((2, 4)), "xallahead goes on").await;
    assert_eq!(v["forgotten"], true, "{v}");
    flush().await;
    nowhere("held by another, gone on", "xallahead", &[&ahead]).await;
    let after = logged("xallahead").await;
    assert_eq!(after, before, "written once forgotten");

    // An id that is somebody else's conversation is answered as one nobody has, and theirs stays as it is; one of
    // the caller's own under it is forgotten.
    for (n, (who, whose, user)) in [(&carol, &amy, "amy"), (&amy, &carol, "carol")]
        .into_iter()
        .enumerate()
    {
        let (theirs, nobodys) = (format!("t-of-{user}"), format!("t-nobody{n}"));
        let id = start(one, whose, &theirs, &format!("xkept{user} plan")).await;
        stop(
            one,
            whose,
            &id,
            Some((0, 2)),
            &format!("xkept{user} is said"),
        )
        .await;
        note(whose, &theirs, &format!("Asked: xkept{user} is noted")).await;
        flush().await;
        let part = json!({"harness": "claude-code", "repo": "shop", "session_id": theirs, "from": 0,
                          "text": format!("User: xkept{user} is said in a part")});
        ask(one, whose, "/transcripts", part).await;
        // Its conversation, its note, its transcript, and two pages of each server.
        let up = Instant::now();
        let mut before = vec![];
        while before.len() < 7 {
            assert!(up.elapsed() < Duration::from_secs(20), "{before:?}");
            before = read(whose, &format!("xkept{user}"), &[&id]).await;
        }
        let said = async |thread: &str| {
            let mut v = ask(two, who, "/turns/forget", of(thread)).await;
            assert_eq!(v["session_id"], thread, "{v}");
            v["session_id"] = Value::Null;
            v
        };
        let v = said(&theirs).await;
        assert_eq!(v, said(&nobodys).await);
        assert!(v["forgotten"] == true && v["found"] == false, "{v}");
        // Each server has read the mark once it refuses the caller's own.
        let own = format!("xall{n}own");
        for s in [one, two] {
            let id = start(s, who, &theirs, &format!("{own} plan")).await;
            stop(s, who, &id, Some((0, 2)), &format!("{own} is said")).await;
        }
        flush().await;
        nowhere("its id forgotten before", &own, &[]).await;
        assert_eq!(read(whose, &format!("xkept{user}"), &[&id]).await, before);
    }

    // Marked once, however often it is forgotten, at once too; and each person as often a day as they may start
    // sessions, but for one something is found of.
    let marks = async |user: &str, thread: &str| -> usize {
        let ledger = store()
            .side_rows_now(memstore::SYSTEM_NS, memstore::LEDGER)
            .await
            .unwrap();
        let committed: Vec<String> = (ledger.iter())
            .flat_map(|b| memstore::strings(b, "commit_id"))
            .collect();
        let rows = store()
            .side_rows_now(&scope.namespace(), memstore::EPISODES)
            .await
            .unwrap();
        let (by, of) = (
            format!("mcp:remember_memory:{user}@acme.com:"),
            format!("/{thread}/t0000000000"),
        );
        rows.iter()
            .map(|b| {
                let (commit, source, document) = (
                    memstore::strings(b, "commit_id"),
                    memstore::strings(b, "source"),
                    memstore::optional_strings(b, "document"),
                );
                (0..b.num_rows())
                    .filter(|&i| {
                        committed.contains(&commit[i])
                            && source[i].starts_with(&by)
                            && document[i].as_ref().is_some_and(|d| d.ends_with(&of))
                    })
                    .count()
            })
            .sum()
    };
    // The same id under another app is another conversation.
    let codex = json!({"app": "codex", "session_id": "t-once",
                       "messages": [{"id": "a", "role": "user", "content": "xkeptcodex is said"}]});
    ask(one, &carol, "/turns", codex).await;
    let at_once = (0..8).map(|n| ask([one, two][n % 2], &carol, "/turns/forget", of("t-once")));
    futures::future::join_all(at_once).await;
    let v = ask(two, &carol, "/turns/forget", of("t-once")).await;
    assert_eq!(v["forgotten"], true, "{v}");
    assert_eq!(marks("carol", "t-once").await, 1);
    let codex = json!({"app": "codex", "session_id": "t-once"});
    let said = ask(one, &carol, "/turns/read", codex).await.to_string();
    assert!(said.contains("xkeptcodex"), "{said}");
    let dan = id_token(&issuer, "dan@acme.com");
    let many: Vec<Episode> = (0..60)
        .map(|n| {
            Episode::sourced(
                "mcp:remember_memory:dan@acme.com:memstore:transcript:claude-code::many",
                format!("Forgotten {n}.").as_bytes(),
                &[memstore::FORGOTTEN],
            )
            .version_of(&format!("transcripts/claude-code/t-many{n}/t0000000000"))
            .without_text_index()
        })
        .collect();
    store()
        .commit(&scope, "dan@acme.com", &many, &[])
        .await
        .unwrap();
    start(one, &dan, "t-dans", "xalldans plan").await;
    flush().await;
    let forgets = async |who: &str, thread: &str| {
        let body = json!({"app": "claude-code", "session_id": thread});
        post(&format!("{one}/turns/forget?org=acme"), who, &body).await
    };
    let (status, said) = forgets(&dan, "t-one-more").await;
    assert!(
        status == 403 && said.contains("the most a day"),
        "{status} {said}"
    );
    assert_eq!(marks("dan", "t-one-more").await, 0);
    let (status, said) = forgets(&dan, "t-many7").await;
    assert_eq!(status, 200, "one marked before: {said}");
    let (status, said) = forgets(&dan, "t-dans").await;
    assert_eq!(status, 200, "one that is there: {said}");
    nowhere("forgotten past the most", "xalldans", &[]).await;
    for bad in ["", "a/b", "a:b", &"x".repeat(129)] {
        assert_eq!(forgets(&carol, bad).await.0, 400, "{bad:?}");
    }

    // Its row in the log and its note stored, and more of it held by the other server, which the forget doesn't reach.
    // Each said once that nothing be kept, which the log says in a row of its own.
    let amys = start(one, &amy, "t-both", "xhers launch plan").await;
    let both = start(one, &carol, "t-both", "xallboth launch plan").await;
    for (who, id, said) in [(&amy, &amys, "xhers"), (&carol, &both, "xallboth")] {
        let off = json!({"session_id": id, "event": {"kind": "stop"}, "keep": false,
                         "conversation_from": 0, "conversation_to": 2,
                         "conversation_so_far": format!("User: {said} is said")});
        ask(one, who, "/advice", off).await;
    }
    stop(one, &carol, &both, Some((0, 2)), "xallboth is said").await;
    stop(one, &amy, &amys, Some((0, 2)), "xhers is said").await;
    note(&carol, "t-both", "# shop session\nAsked: xallboth is noted").await;
    note(&amy, "t-both", "# shop session\nAsked: xhers is noted").await;
    flush().await;
    let up = Instant::now();
    while !read(&carol, "xallboth", &[&both])
        .await
        .iter()
        .any(|w| w.starts_with(two))
    {
        assert!(up.elapsed() < Duration::from_secs(20), "never read there");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // Its end's record, as one from before records named their conversation.
    let old = Episode::sourced(
        &format!("mcp:remember_memory:carol@acme.com:memstore:session:{both}"),
        b"xallboth as it ended",
        &["user:carol@acme.com"],
    );
    // Its conversation so far and a hook's note of it, from then too: two versions of each, the first read by no one.
    let of_then = |own: &str, document: &str, body: &str| {
        let source = format!("mcp:remember_memory:carol@acme.com:{own}");
        Episode::sourced(&source, body.as_bytes(), &["user:carol@acme.com"]).version_of(document)
    };
    let told = format!("memstore:session:{both}:conversation");
    let of_told = format!("sessions/{both}/conversation");
    let of_note = "notes/shop";
    for (n, end) in [("one", Some(old)), ("two", None)] {
        let mut eps = vec![
            of_then(&told, &of_told, &format!("xallboth told {n}")),
            of_then(
                "claude-code:shop:t-both",
                of_note,
                &format!("xallboth noted {n}"),
            ),
        ];
        eps.extend(end);
        store()
            .commit(&scope, "carol@acme.com", &eps, &[])
            .await
            .unwrap();
    }
    let first = [
        of_then(&told, &of_told, "xallboth told one"),
        of_then("claude-code:shop:t-both", of_note, "xallboth noted one"),
    ]
    .map(|e| memstore::AclTarget::Episode(e.episode_id));
    store()
        .supersede(&scope, "carol@acme.com", &first)
        .await
        .unwrap();
    // One of which there is nothing but such a note.
    let alone = of_then("claude-code:shop:t-alone", "notes/alone", "xallalone noted");
    store()
        .commit(&scope, "carol@acme.com", &[alone], &[])
        .await
        .unwrap();
    forget(one, "t-alone").await;
    nowhere("its note alone", "xallalone", &[]).await;
    stop(two, &carol, &both, Some((2, 4)), "xallboth is said there").await;
    forget(one, "t-both").await;
    // Nothing of the forget waits for a flush: a server that stops now leaves nothing behind.
    nowhere("before any flush", "xallboth", &[&both]).await;
    flush().await;
    nowhere("once both flushed", "xallboth", &[&both]).await;
    // And what the other server held of it is not stored at all.
    let memory = dir.path().join("memory");
    let stored = |tag: &str| !crate::offboarding::files_with(&memory, tag).is_empty();
    assert!(stored("xallboth is said"), "no text is read from the files");
    assert!(
        !stored("xallboth is said there"),
        "written though it was forgotten"
    );

    // What its hooks send of it afterwards, through either server, and a new session in it.
    let mut ids = vec![both.clone()];
    for (s, (from, to)) in [(one, (4, 6)), (two, (6, 8))] {
        let v = stop(s, &carol, &both, Some((from, to)), "xallboth again").await;
        assert_eq!(v["forgotten"], true, "{v}");
        let v = stop(s, &carol, &both, None, "xallboth whole").await;
        assert_eq!(v["forgotten"], true, "{v}");
        let next = start(s, &carol, "t-both", "xallboth goes on").await;
        let v = stop(s, &carol, &next, Some((8, 9)), "xallboth goes on").await;
        assert_eq!(v["forgotten"], true, "{v}");
        ids.push(next);
    }
    let v = note(
        &carol,
        "t-both",
        "# shop session\nAsked: xallboth noted later",
    )
    .await;
    assert_eq!(v["forgotten"], true, "{v}");
    for id in &ids {
        let end = json!({"session_id": id, "transcript": "User: xallboth ends", "task": "xallboth",
                         "outcome": "xallboth done"});
        let v = ask(one, &carol, "/sessions/end", end).await;
        assert_eq!(v["forgotten"], true, "{v}");
    }
    let of: Vec<&str> = ids.iter().map(String::as_str).collect();
    nowhere("sent later, held", "xallboth", &of).await;
    flush().await;
    nowhere("sent later, flushed", "xallboth", &of).await;
    // A record of it that lands through a server that hadn't heard of the forget.
    let late = Episode::sourced(
        &format!("mcp:remember_memory:carol@acme.com:memstore:session:{both}:conversation"),
        b"User: xallboth lands late",
        &["user:carol@acme.com"],
    )
    .in_conversation(Some("transcripts/claude-code/t-both".into()));
    let landed = vec![late.episode_id.clone()];
    store()
        .commit(&scope, "carol@acme.com", &[late], &[])
        .await
        .unwrap();
    // What a model makes of it is kept no more than of one forgotten by itself.
    let gone = store().forgotten_now(&scope, &landed).await.unwrap();
    assert_eq!(gone.len(), 1, "read by a model still");
    nowhere("landed late", "xallboth", &of).await;
    // A note a server from before records named their conversation kept of it: gone from the state each server holds
    // once the forget is sent again.
    let older = Episode::sourced(
        "mcp:remember_memory:carol@acme.com:claude-code:shop:t-both",
        b"xallboth kept by an older server",
        &["user:carol@acme.com"],
    );
    let id = older.episode_id.clone();
    store()
        .commit(&scope, "carol@acme.com", &[older], &[])
        .await
        .unwrap();
    let reads = async |s: &str| -> bool {
        let of = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": {"name": "get_episode", "arguments": {"episode_id": id}}});
        let v = ask(s, &carol, "/mcp", of).await;
        v.to_string().contains("kept by an older server")
    };
    for (again, kept) in [(false, true), (true, false)] {
        if again {
            forget(one, "t-both").await;
        }
        for s in [one, two] {
            let up = Instant::now();
            while reads(s).await != kept {
                assert!(
                    up.elapsed() < Duration::from_secs(10),
                    "its older note, forgotten again: {again}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }

    // Its OpenTelemetry records sent late, by her own key, or by an org's naming her in them.
    let expires = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 86_400;
    let own = json!({"personal": true, "expires_at": expires});
    let orgs = json!({"readers": ["user:carol@acme.com"]});
    for (i, (extra, named)) in [(own, None), (orgs, Some("carol@acme.com"))]
        .into_iter()
        .enumerate()
    {
        let key = format!("msk_{}spans", uuid::Uuid::new_v4().simple());
        let mut change = json!({"op": "create_key", "org": "acme", "name": format!("spans_{i}"), "role": "ingest",
                                "key": key});
        for (k, v) in extra.as_object().unwrap() {
            change[k] = v.clone();
        }
        let by = named.map_or(carol.as_str(), |_| ADMIN_KEY);
        let (status, said) = post(&format!("{one}/admin?org=acme"), by, &change).await;
        assert_eq!(status, 200, "{said}");
        for (n, (thread, tag)) in [("t-both", "xallspan"), ("t-other", "xotherspan")]
            .into_iter()
            .enumerate()
        {
            let at = |k: &str, v: &str| json!({"key": k, "value": {"stringValue": v}});
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as u64;
            let mut attrs = vec![
                at("session.id", thread),
                at("tool_name", "Bash"),
                at("full_command", &format!("{tag}{i} runs")),
            ];
            attrs.extend(named.map(|n| at("user.email", n)));
            let export = json!({"resourceSpans": [{
                "resource": {"attributes": [at("service.name", "claude-code")]},
                "scopeSpans": [{"spans": [{
                    "traceId": format!("{:032x}", 0xa10 + 16 * i + n), "spanId": format!("{:016x}", 0xb10 + 16 * i + n),
                    "name": "claude_code.tool", "startTimeUnixNano": now.to_string(),
                    "endTimeUnixNano": (now + 1_000_000).to_string(), "attributes": attrs}]}]}]});
            let (status, said) = post(&format!("{one}/v1/traces"), &key, &export).await;
            assert_eq!(status, 200, "{said}");
        }
        assert!(stored(&format!("xotherspan{i}")), "no span is kept");
        assert!(!stored(&format!("xallspan{i}")), "kept once forgotten");
    }

    // Another person's conversation of the same id is whole, its session, its text and its note.
    let hers = read(&amy, "xhers", &[&amys]).await;
    assert!(
        hers.iter().any(|w| w.ends_with(":conversation"))
            && hers.iter().any(|w| w.ends_with("claude-code:shop:t-both"))
            && hers.iter().any(|w| w.ends_with("agent_sessions")),
        "{hers:?}"
    );

    // A purge takes the words of its rows from storage, and leaves hers.
    for id in [&both, &amys] {
        let rows = named(id).await;
        assert!(rows.iter().any(|r| r.ends_with(":none-kept")), "{rows:?}");
    }
    assert!(logged("xallboth").await > 0, "nothing left to purge");
    assert!(stored("xallalone") && stored("xallboth told one"));
    admin(one, json!({"op": "purge_retracted", "org": "acme"})).await;
    for tag in [
        "told one",
        "told two",
        "noted one",
        "noted two",
        "as it ended",
    ] {
        assert!(!stored(&format!("xallboth {tag}")), "a purge left {tag}");
    }
    assert!(!stored("xallalone"), "a purge left the note alone");
    assert!(!stored("xallboth"), "a purge left a text of it");
    assert!(stored("xhers"), "a purge took another's text");
    assert_eq!(logged("xall").await, 0, "a purge left its rows");
    assert_eq!(named(&both).await, Vec::<String>::new(), "a purge left");
    assert!(named(&amys).await.len() > 1, "a purge took another's");
    assert!(logged("xhers").await > 0, "a purge took another's rows");

    // Forgotten once a flush had looked for forgets and before it wrote: the row lands with its words, and so does a
    // text of it. No one reads them, and the next purge finds both, with nothing else to take.
    let late = start(two, &carol, "t-window", "xallwindow launch plan").await;
    std::fs::write(hold.path().join("flushing"), "").unwrap();
    let writing = tokio::spawn(async { memstore::sessions::flush().await.unwrap() });
    let up = Instant::now();
    while !hold.path().join("flushing.at").exists() {
        assert!(up.elapsed() < Duration::from_secs(10), "no flush waits");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let marker = Episode::sourced(
        "mcp:remember_memory:carol@acme.com:memstore:transcript:claude-code::t-window",
        b"Forgotten.",
        &[memstore::FORGOTTEN],
    )
    .version_of("transcripts/claude-code/t-window/t0000000000")
    .without_text_index();
    store()
        .commit(&scope, "carol@acme.com", &[marker], &[])
        .await
        .unwrap();
    std::fs::remove_file(hold.path().join("flushing")).unwrap();
    writing.await.unwrap();
    let said = Episode::sourced(
        &format!("mcp:remember_memory:carol@acme.com:memstore:session:{late}:conversation"),
        b"User: xallwindow is said",
        &["user:carol@acme.com"],
    )
    .in_conversation(Some("transcripts/claude-code/t-window".into()));
    store()
        .commit(&scope, "carol@acme.com", &[said], &[])
        .await
        .unwrap();
    assert!(
        logged("xallwindow").await > 0,
        "the row was written without its words"
    );
    assert!(stored("xallwindow is said"), "no text landed");
    nowhere("landed in the window", "xallwindow", &[&late]).await;
    // A purge stopped once it had marked the session's own id, its rows still there: the next one finishes.
    let mark = Episode::sourced(
        &format!("mcp:remember_memory:carol@acme.com:memstore:transcript:claude-code::{late}"),
        b"Its author forgot this session.",
        &[memstore::FORGOTTEN],
    )
    .version_of(&format!("transcripts/claude-code/{late}/t0000000000"))
    .without_text_index();
    store()
        .commit(&scope, "carol@acme.com", &[mark], &[])
        .await
        .unwrap();
    let plan = store().purge_plan(&scope, Duration::ZERO).await.unwrap();
    assert!(plan.is_some(), "the nightly purge finds nothing");
    admin(one, json!({"op": "purge_retracted", "org": "acme"})).await;
    assert_eq!(logged("xallwindow").await, 0, "a purge left the late row");
    assert!(!stored("xallwindow is said"), "a purge left the late text");

    for user in ["amy", "carol"] {
        assert!(
            stored(&format!("xkept{user} is said")),
            "a purge took {user}'s"
        );
    }

    // The rows gone, its client goes on under the ids it holds, through either server or one that never saw it: they
    // are of it still.
    let three = another().await;
    let all = of.iter().copied().chain([late.as_str()]);
    let mut answers = vec![];
    for (id, s) in all.flat_map(|id| [one, two, three.as_str()].map(|s| (id, s))) {
        // The two calls a hook makes of a turn, by the tool, which opens a session it doesn't know.
        for (what, turn) in [
            ("question", json!("fix xallpurged in the shop")),
            ("event", json!({"kind": "stop"})),
        ] {
            let mut args = json!({"session_id": id, "harness": "claude-code", "question": "-",
                                  "conversation_so_far": "User: xallpurged goes on",
                                  "conversation_from": 20, "conversation_to": 22});
            args[what] = turn;
            let (status, raw) = mcp_call(s, "/hook?org=acme", &carol, "get_advice", args).await;
            let (text, error) = tool_text(&raw);
            // No model here answers a question; the session it is asked in is opened first.
            let asked = what == "question" && text == "tool failed";
            assert!(
                status == 200 && (asked || !error),
                "{what} {id}: {status} {raw}"
            );
            if what == "event" {
                answers.push(serde_json::from_str(&text).unwrap_or(json!(text)));
            }
        }
        let end = json!({"session_id": id, "harness": "claude-code", "transcript": "User: xallpurged ends",
                         "outcome": "xallpurged done"});
        answers.push(ask(s, &carol, "/sessions/end", end).await);
    }
    nowhere("once purged, held", "xallpurged", &of).await;
    flush().await;
    nowhere("once purged, flushed", "xallpurged", &of).await;
    assert!(!stored("xallpurged"), "kept once purged");
    assert_eq!(logged("xallpurged").await, 0, "logged once purged");
    for v in &answers {
        assert_eq!(v["forgotten"], true, "{v}");
    }
    // Nor by another member, or through the server that never saw it.
    assert_eq!(read(&amy, "xall", &of).await, Vec::<String>::new());
    for who in [&carol, &amy] {
        let listing = json!({"op": "agent_sessions", "harness": "claude-code"});
        let said = ask(&three, who, "/browse", listing).await.to_string();
        assert!(!said.contains("xall"), "{said}");
    }

    // An org that takes no more still forgets.
    admin(
        one,
        json!({"op": "set_limits", "org": "acme", "max_episodes": 1}),
    )
    .await;
    let up = Instant::now();
    let more = json!({"source": "note:full", "body": "one more", "mine": true});
    while post(&format!("{one}/remember?org=acme"), &carol, &more)
        .await
        .0
        == 200
    {
        assert!(
            up.elapsed() < Duration::from_secs(20),
            "the org is never full"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let (status, said) = forgets(&carol, "t-full").await;
    assert_eq!(status, 200, "{said}");
}

/// A branch's state follows main's in whichever order a server reads the ledger and the other tables: a record given
/// other readers on main, or forgotten there, reads the same on a branch made before, whether its rows were read
/// ahead of the ledger or after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_follows_main_in_whichever_order_its_tables_are_read() {
    if !crate::own_process(
        "isolation::a_branch_follows_main_in_whichever_order_its_tables_are_read",
    ) {
        return;
    }
    // Each table is read when this test says so. SAFETY: this test runs in a process of its own (`own_process`),
    // before any store.
    unsafe { std::env::set_var("AMPUP_MEMORY_MAX_STALENESS_MS", "600000") };
    let (amy, ben) = ("amy@acme.com", "ben@acme.com");
    let me = |user: &str| memstore::Principal::from_parts(user.into(), vec![]);
    let acme = Scope::org("acme").unwrap();
    let ns = acme.namespace();
    let mut found = vec![];
    for change in ["other readers", "a forget"] {
        for ledger_first in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let writer = crate::local_store(dir.path()).await;
            for s in [&Scope::Org, &acme] {
                writer.ensure_scope(s).await.unwrap();
            }
            let note = |acl: &[&str]| {
                let source = format!("mcp:remember_memory:{amy}:n1");
                let mut e = Episode::new(&source, b"the rollout moves to friday", acl);
                e.occurred_at = 1_790_000_000_000_000;
                e
            };
            let commit = async |e: Episode| {
                let e = std::slice::from_ref(&e);
                writer.commit(&acme, "test", e, &[]).await.unwrap();
            };
            commit(note(&["*"])).await;
            writer.create_branch(&acme, "draft", amy).await.unwrap();
            let id = note(&["*"]).episode_id;
            // Another server, which has read the branch.
            let reader = Store::new(writer.catalog());
            let reads = async |user: &str| {
                let vis = reader.visibility(&acme, "draft").await;
                vis.map(|v| v.can_see_episode(&id, &me(user))).ok()
            };
            assert_eq!([reads(ben).await, reads(amy).await], [Some(true); 2]);

            match change {
                "a forget" => {
                    let by = |source: &str| source.contains(amy);
                    assert!(writer.forget(&acme, amy, &id, by).await.unwrap());
                }
                _ => commit(note(&[&format!("user:{amy}")])).await,
            }
            let ledger = (memstore::SYSTEM_NS, memstore::LEDGER);
            let rows = (ns.as_str(), memstore::EPISODES);
            let tables = match ledger_first {
                true => [ledger, rows],
                false => [rows, ledger],
            };
            let mut read = vec![];
            for (ns, name) in tables {
                reader.side_rows_now(ns, name).await.unwrap();
                read.push(reads(ben).await);
            }
            // Rows whose commit isn't read yet change nothing; from the ledger that names it on, it holds.
            let after = &read[usize::from(!ledger_first)..];
            let hers = reads(amy).await;
            if after.iter().any(|r| *r != Some(false)) || hers != Some(change != "a forget") {
                found.push(format!(
                    "{change}, ledger first {ledger_first}: {read:?}, {hers:?}"
                ));
            }
        }
    }
    assert!(found.is_empty(), "{found:#?}");
}

/// Commits queued together are written as one batch. Where one memory's part fails, its sender hears why, and the sender
/// of another's hears only that nothing of its own was saved: also where one's name begins the other's, and where one
/// is a person's.
#[tokio::test]
async fn a_sender_hears_only_of_its_own_part_of_a_batch() {
    let org = |o: &str| Scope::org(o).unwrap();
    let person = || Scope::User("xdana".into());
    let note = |t: &str| {
        [Episode::sourced(
            &format!("note:{t}"),
            t.as_bytes(),
            &["user:alice"],
        )]
    };
    for (gone, here) in [
        (org("xacme"), org("xacme2")),
        (org("xacme2"), org("xacme")),
        (person(), org("xacme")),
        (org("xacme"), person()),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::local_store(dir.path()).await;
        for scope in [&here, &gone] {
            store.ensure_scope(scope).await.unwrap();
            let first = note("first");
            store.commit(scope, "agent", &first, &[]).await.unwrap();
        }
        let ns = iceberg::NamespaceIdent::new(gone.namespace());
        for table in store.catalog().list_tables(&ns).await.unwrap() {
            store.catalog().drop_table(&table).await.unwrap();
        }
        store.catalog().drop_namespace(&ns).await.unwrap();
        let (one, two, three) = (note("one"), note("two"), note("three"));
        let (a, b, c) = tokio::join!(
            store.commit(&here, "agent", &one, &[]),
            store.commit(&gone, "agent", &two, &[]),
            store.commit(&here, "agent", &three, &[]),
        );
        let failed = format!("{:#}", b.expect_err("saved to a memory that is gone"));
        assert!(failed.contains(&gone.namespace()), "its own: {failed}");
        for heard in [a, c].into_iter().filter_map(Result::err) {
            let heard = format!("{heard:#}");
            assert!(!heard.contains("memory_"), "{here} heard: {heard}");
            assert!(heard.starts_with("nothing was saved"), "{heard}");
        }
    }
}
