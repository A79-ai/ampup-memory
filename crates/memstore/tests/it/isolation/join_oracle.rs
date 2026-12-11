//! An oracle for joining an org: generated histories of asking, declining, inviting and removing, by admins,
//! members and strangers across two orgs, run against a real server and against a model that is nothing but
//! each org's roles, who waits and who was turned away. After every step the server must agree with the
//! model on everything a person can observe.
//!
//! The law: a person reads an org's memory only while they are one of its members, and only an admin of that
//! org changes who is. The scripted flow beside this (`asking_to_join_grants_nothing_until_an_admin_approves`)
//! walks the orderings someone thought of; this walks the ones nobody did.
//!
//! A failure prints its seed and the history up to the step that broke. Run one again with
//! `AMPUP_MEMORY_TEST_ORACLE_SEED=<seed>` (and `AMPUP_MEMORY_TEST_ORACLE_STEPS=<n>` for a longer walk).
//! Not covered: the mailed approval link (no mail reaches a test) and asking again a day after a decline.

use std::collections::{BTreeMap, BTreeSet};

use super::*;

const ORGS: [&str; 2] = ["acme", "beta"];
/// Each org's admin first, then three people neither org holds.
const PEOPLE: [&str; 5] = [
    "ann@acme.com",
    "bea@beta.com",
    "sam@x.com",
    "kim@x.com",
    "lee@x.com",
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    Ask,
    Decline,
    Invite,
    Remove,
}

/// One step: `actor` does `op` in `org`, to `target` (asking is always for oneself).
#[derive(Clone, Copy, Debug)]
struct Step {
    actor: usize,
    op: Op,
    org: usize,
    target: usize,
}

impl std::fmt::Display for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (a, o, t) = (PEOPLE[self.actor], ORGS[self.org], PEOPLE[self.target]);
        match self.op {
            Op::Ask => write!(f, "{a} asks to join {o}"),
            Op::Decline => write!(f, "{a} declines {t} in {o}"),
            Op::Invite => write!(f, "{a} invites {t} to {o}"),
            Op::Remove => write!(f, "{a} removes {t} from {o}"),
        }
    }
}

/// What an org is, as far as joining goes. Deliberately not the directory's event log.
#[derive(Default)]
struct OrgModel {
    /// Who is in, and whether as an admin.
    admin: BTreeMap<usize, bool>,
    pending: BTreeSet<usize>,
    /// Turned away (a day hasn't passed in a test): asking again is refused until an invite.
    declined: BTreeSet<usize>,
}

#[derive(Default)]
struct Model {
    orgs: [OrgModel; 2],
}

impl Model {
    fn new() -> Self {
        let mut m = Model::default();
        m.orgs[0].admin.insert(0, true);
        m.orgs[1].admin.insert(1, true);
        m
    }

    /// Apply a step: whether the server must accept it.
    fn step(&mut self, s: Step) -> bool {
        let o = &mut self.orgs[s.org];
        let is_admin = o.admin.get(&s.actor) == Some(&true);
        match s.op {
            Op::Ask => {
                if o.admin.contains_key(&s.actor) || o.declined.contains(&s.actor) {
                    return false;
                }
                o.pending.insert(s.actor);
            }
            Op::Decline => {
                if !is_admin || !o.pending.remove(&s.target) {
                    return false;
                }
                o.declined.insert(s.target);
            }
            Op::Invite => {
                if !is_admin {
                    return false;
                }
                o.admin.entry(s.target).or_insert(false);
                o.pending.remove(&s.target);
                o.declined.remove(&s.target);
            }
            Op::Remove => {
                // An admin doesn't remove themselves.
                if !is_admin || s.actor == s.target || o.admin.remove(&s.target).is_none() {
                    return false;
                }
            }
        }
        true
    }
}

/// splitmix64: a history is its seed.
pub(super) struct Rng(pub(super) u64);

impl Rng {
    pub(super) fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
}

fn history(seed: u64, steps: usize) -> Vec<Step> {
    let mut r = Rng(seed);
    // Each walk dwells on one outsider and one org: an ordering such as declined, invited, removed, asking
    // again needs several steps about the same person in the same org, which an even spread rarely strings
    // together.
    let (focus, home) = (2 + r.below(3), r.below(ORGS.len()));
    (0..steps)
        .map(|_| {
            let someone = |r: &mut Rng| match r.below(8) {
                0..4 => focus,
                4..7 => 2 + r.below(3),
                _ => r.below(2),
            };
            let actor = someone(&mut r);
            let org = if r.below(3) > 0 {
                home
            } else {
                r.below(ORGS.len())
            };
            let op = [Op::Ask, Op::Ask, Op::Invite, Op::Decline, Op::Remove][r.below(5)];
            // Three steps in four are an admin's, so most answers are real ones.
            let actor = if op != Op::Ask && r.below(4) > 0 {
                org
            } else {
                actor
            };
            let target = if op == Op::Ask {
                actor
            } else {
                someone(&mut r)
            };
            Step {
                actor,
                op,
                org,
                target,
            }
        })
        .collect()
}

/// A server of its own on a fresh local store, with the stand-in identity provider people sign in through:
/// the store's directory (kept while the server runs), the store, the provider and the server's address.
pub(super) async fn start() -> (tempfile::TempDir, Store, String, String) {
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
    let up = Instant::now();
    while CLIENT.get(&s).send().await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (dir, store, issuer, s)
}

/// Run one history against a server of its own.
async fn walk(seed: u64, steps: usize) {
    let (_dir, store, issuer, s) = start().await;
    let s = s.as_str();
    for (o, org) in ORGS.iter().enumerate() {
        admin(
            s,
            json!({"op": "create_org", "org": org, "admin": PEOPLE[o]}),
        )
        .await;
        super::seed(&store, &Scope::org(org).unwrap(), &format!("x{org}only")).await;
    }
    let tokens: Vec<String> = PEOPLE.iter().map(|p| id_token(&issuer, p)).collect();

    let hist = history(seed, steps);
    let mut model = Model::new();
    // How many of each step the model took and refused: a walk that only refuses checks little.
    let mut done: BTreeMap<(String, bool), usize> = BTreeMap::new();
    for (i, step) in hist.iter().enumerate() {
        let told = || {
            let lines: Vec<String> = hist[..=i]
                .iter()
                .enumerate()
                .map(|(n, h)| format!("  {n:>3}. {h}"))
                .collect();
            format!(
                "seed {seed}, step {i} ({step}); AMPUP_MEMORY_TEST_ORACLE_SEED={seed} runs it again:\n{}",
                lines.join("\n")
            )
        };
        let (org, target) = (ORGS[step.org], PEOPLE[step.target]);
        let change = match step.op {
            Op::Ask => json!({"op": "request_join", "org": org}),
            Op::Decline => json!({"op": "decline", "org": org, "user": target}),
            Op::Invite => json!({"op": "invite", "org": org, "members": [{"user": target}]}),
            Op::Remove => json!({"op": "remove_member", "org": org, "user": target}),
        };
        let accepts = model.step(*step);
        *done.entry((format!("{:?}", step.op), accepts)).or_default() += 1;
        let (status, body) = post(&format!("{s}/admin"), &tokens[step.actor], &change).await;
        assert_eq!(
            status,
            if accepts { 200 } else { 403 },
            "the server {} what the model {}: {body}\n{}",
            if status == 200 { "took" } else { "refused" },
            if accepts { "takes" } else { "refuses" },
            told()
        );

        // What each person sees of themselves, and what they read, is what the model says.
        for (p, person) in PEOPLE.iter().enumerate() {
            let (status, body) = get(&format!("{s}/me"), &tokens[p]).await;
            assert_eq!(status, 200, "{person}'s /me: {body}\n{}", told());
            let me: Value = serde_json::from_str(&body).unwrap();
            let want_roles: BTreeMap<&str, &str> = (0..ORGS.len())
                .filter_map(|o| {
                    let a = model.orgs[o].admin.get(&p)?;
                    Some((ORGS[o], if *a { "admin" } else { "member" }))
                })
                .collect();
            let got_roles: BTreeMap<&str, &str> = me["memberships"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .map(|(o, v)| (o.as_str(), v["role"].as_str().unwrap_or("?")))
                        .collect()
                })
                .unwrap_or_default();
            assert_eq!(got_roles, want_roles, "{person}'s memberships\n{}", told());
            let want_pending: BTreeSet<&str> = (0..ORGS.len())
                .filter(|o| model.orgs[*o].pending.contains(&p))
                .map(|o| ORGS[o])
                .collect();
            let got_pending: BTreeSet<&str> = me["pending"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            assert_eq!(
                got_pending,
                want_pending,
                "{person}'s pending requests\n{}",
                told()
            );
            for (o, org) in ORGS.iter().enumerate() {
                let member = model.orgs[o].admin.contains_key(&p);
                let tag = format!("x{org}only");
                // The server's view of the directory catches up within moments, either way.
                let t = Instant::now();
                loop {
                    let (status, body) = mcp_call(
                        s,
                        &format!("?org={org}"),
                        &tokens[p],
                        "search_memory",
                        json!({"query": tag}),
                    )
                    .await;
                    assert!(
                        status == 200 || status == 403,
                        "{person} searching {org}: {status} {body}\n{}",
                        told()
                    );
                    let read = status == 200 && body.contains(&tag);
                    if read == member {
                        break;
                    }
                    assert!(
                        t.elapsed() < Duration::from_secs(15),
                        "{person} {} {org}'s memory, and the model says they {}\n{}",
                        if read { "reads" } else { "can't read" },
                        if member { "are in" } else { "are out" },
                        told()
                    );
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }
    let tally: Vec<String> = done
        .iter()
        .map(|((op, ok), n)| format!("{op} {} {n}", if *ok { "taken" } else { "refused" }))
        .collect();
    println!("join oracle, seed {seed}: {}", tally.join(", "));
}

/// Every history of joining leaves each person reading exactly the orgs the model says they are in.
#[tokio::test(flavor = "multi_thread")]
async fn joining_follows_the_model_whatever_the_order() {
    let var = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
    let steps = var("AMPUP_MEMORY_TEST_ORACLE_STEPS").unwrap_or(120) as usize;
    let seeds = match var("AMPUP_MEMORY_TEST_ORACLE_SEED") {
        Some(s) => vec![s],
        None => vec![1, 2, 3],
    };
    for seed in seeds {
        walk(seed, steps).await;
    }
}
