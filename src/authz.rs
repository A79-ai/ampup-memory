//! Authorization: who a caller is and which episodes they may read, fast.
//!
//! The hierarchy (org chart, teams, roles, account teams, Slack channel membership) lives in the
//! customer's systems. It reaches the engine already flattened into a caller's **closure**: the
//! `groups` on their `Principal`. Episodes carry only a short flat ACL (1-3 entries), never an
//! expanded member list, so a membership change rewrites one caller's closure and no episode.
//!
//! [`AclIndex`] answers "may this closure read this episode" with roaring bitmaps: one bitmap of
//! episode ordinals per ACL entry, and a caller's visible set is the OR of the bitmaps of the
//! entries their closure can match. The result is cached per closure, so after the first request
//! a visibility test is one bit test.
//!
//! Callers are authenticated by [`TokenAuth`]: per-org API keys (service callers) or signed JWTs
//! (a user's identity and groups, passed on by the app).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use roaring::RoaringBitmap;
use serde::Deserialize;
use sha2::Digest;

/// The ACL entries a caller can match: `*`, `user:<id>`, `group:<g>`, `role:<r>`. A closure entry
/// `role:<r>` is a held role and never matches a `group:` entry (mirrors `Principal::can_see`).
pub fn tokens_of(user: &str, groups: &[String]) -> Vec<String> {
    let mut t = Vec::with_capacity(groups.len() + 2);
    t.push("*".to_string());
    t.push(format!("user:{user}"));
    for g in groups {
        match g.strip_prefix("role:") {
            Some(r) => t.push(format!("role:{r}")),
            None => t.push(format!("group:{g}")),
        }
    }
    t.sort_unstable();
    t.dedup();
    t
}

/// Cap on cached per-closure bitmaps (a dense one is ~100 KB at 1M episodes); a full cache is dropped whole (they rebuild in microseconds).
const CACHE_MAX: usize = 512;

static NEXT_INDEX: AtomicU64 = AtomicU64::new(1);

/// Episode ordinals and, per ACL entry, the bitmap of episodes it grants. Built once per ledger
/// state (it lives inside the branch's visibility snapshot).
pub struct AclIndex {
    id: u64,
    ordinal: HashMap<String, u32>,
    by_entry: HashMap<String, RoaringBitmap>,
    cache: Mutex<HashMap<Vec<String>, Arc<RoaringBitmap>>>,
}

impl AclIndex {
    pub fn build(acls: &HashMap<String, Vec<String>>) -> Self {
        let mut ordinal = HashMap::with_capacity(acls.len());
        let mut by_entry: HashMap<String, RoaringBitmap> = HashMap::new();
        for (i, (episode, acl)) in acls.iter().enumerate() {
            let o = i as u32;
            ordinal.insert(episode.clone(), o);
            for entry in acl {
                by_entry.entry(entry.clone()).or_default().insert(o);
            }
        }
        AclIndex {
            id: NEXT_INDEX.fetch_add(1, Ordering::Relaxed),
            ordinal,
            by_entry,
            cache: Mutex::default(),
        }
    }

    /// Identifies this snapshot, so a caller can memoize its visible set per snapshot.
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn ordinal(&self, episode: &str) -> Option<u32> {
        self.ordinal.get(episode).copied()
    }

    /// The episodes a closure may read, given as its sorted [`tokens_of`].
    pub fn visible(&self, tokens: &[String]) -> Arc<RoaringBitmap> {
        if let Some(b) = self.cache.lock().unwrap().get(tokens) {
            return b.clone();
        }
        let mut seen = RoaringBitmap::new();
        for t in tokens {
            if let Some(b) = self.by_entry.get(t) {
                seen |= b;
            }
        }
        let seen = Arc::new(seen);
        let mut cache = self.cache.lock().unwrap();
        if cache.len() >= CACHE_MAX {
            cache.clear();
        }
        cache.insert(tokens.to_vec(), seen.clone());
        seen
    }

    /// Episodes in the index.
    pub fn len(&self) -> usize {
        self.ordinal.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ordinal.is_empty()
    }
}

/// Membership changes pushed by the customer's systems (IdP/SCIM, account-team, Slack join/leave
/// events), applied on top of whatever groups a caller's token carries. Changes take effect on the
/// caller's next request: no token re-minting, no re-indexing.
#[derive(Default)]
pub struct ClosureStore {
    edits: Mutex<HashMap<String, Edit>>,
    generation: AtomicU64,
}

#[derive(Default, Clone, Debug, PartialEq)]
struct Edit {
    add: Vec<String>,
    remove: Vec<String>,
}

impl ClosureStore {
    /// Groups to add and remove for `user`; a later call replaces the earlier one.
    pub fn set(&self, user: &str, add: Vec<String>, remove: Vec<String>) {
        let mut e = self.edits.lock().unwrap();
        if add.is_empty() && remove.is_empty() {
            e.remove(user);
        } else {
            e.insert(user.to_string(), Edit { add, remove });
        }
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// Bumps whenever any caller's closure was edited; a cached principal is only good for the
    /// generation it was made in.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn apply(&self, user: &str, groups: Vec<String>) -> Vec<String> {
        let edits = self.edits.lock().unwrap();
        match edits.get(user) {
            None => groups,
            Some(e) => {
                let mut g: Vec<String> = groups
                    .into_iter()
                    .filter(|g| !e.remove.contains(g))
                    .collect();
                for a in &e.add {
                    if !g.contains(a) {
                        g.push(a.clone());
                    }
                }
                g
            }
        }
    }
}

/// Slack episodes. An episode's ACL names its channel, never its members; membership lives in each
/// member's closure (`closure_entry`), so a join or leave touches one caller and no episode.
pub mod slack {
    /// ACL entries for an episode from a Slack channel. Public channels are readable by the whole
    /// org; private channels, DMs and group DMs by whoever holds that channel in their closure.
    /// The org prefix keeps tenants' channel ids from colliding.
    pub fn episode_acl(org: &str, channel_id: &str, is_private: bool) -> Vec<String> {
        if is_private {
            vec![format!("group:{}", closure_entry(org, channel_id))]
        } else {
            vec![format!("group:{org}")]
        }
    }

    /// The closure entry that holds a member's access to a channel's history.
    pub fn closure_entry(org: &str, channel_id: &str) -> String {
        format!("{org}.slack.{channel_id}")
    }
}

#[derive(Deserialize)]
struct ApiKeyRow {
    id: String,
    /// sha256 of the key, hex. The key itself is never stored.
    sha256: String,
    user: String,
    #[serde(default)]
    groups: Vec<String>,
    /// May push closure changes (`/closure`).
    #[serde(default)]
    admin: bool,
}

/// A verified API key's caller.
pub struct KeyCaller {
    pub id: String,
    pub user: String,
    pub groups: Vec<String>,
    pub admin: bool,
}

#[derive(Deserialize)]
struct Claims {
    sub: String,
    email: Option<String>,
    org: Option<String>,
    #[serde(default)]
    groups: Vec<String>,
}

/// How signed tokens are checked.
pub struct JwtConfig {
    key: jsonwebtoken::DecodingKey,
    validation: jsonwebtoken::Validation,
    /// Tokens must carry this `org` claim: a deployment serves one org's data.
    org: String,
}

impl JwtConfig {
    /// `secret` signs HS256 tokens; `public_pem` verifies RS256 ones. One of them is required.
    pub fn new(
        secret: Option<&str>,
        public_pem: Option<&str>,
        issuer: &str,
        audience: &str,
        org: &str,
    ) -> Result<Self> {
        use jsonwebtoken::{Algorithm, DecodingKey, Validation};
        let (key, alg) = match (secret, public_pem) {
            (Some(s), None) => {
                anyhow::ensure!(s.len() >= 32, "MEMSTORE_JWT_SECRET needs 32+ chars");
                (DecodingKey::from_secret(s.as_bytes()), Algorithm::HS256)
            }
            (None, Some(p)) => (
                DecodingKey::from_rsa_pem(p.as_bytes()).context("MEMSTORE_JWT_PUBLIC_KEY")?,
                Algorithm::RS256,
            ),
            _ => anyhow::bail!("set exactly one of MEMSTORE_JWT_SECRET, MEMSTORE_JWT_PUBLIC_KEY"),
        };
        let mut validation = Validation::new(alg);
        validation.set_issuer(&[issuer]);
        validation.set_audience(&[audience]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        Ok(JwtConfig {
            key,
            validation,
            org: org.to_string(),
        })
    }

    /// The caller a valid token names: (user, groups). Expired, mis-issued, other-org and
    /// unsigned tokens are refused.
    pub fn verify(&self, token: &str) -> Result<(String, Vec<String>)> {
        let c = jsonwebtoken::decode::<Claims>(token, &self.key, &self.validation)
            .context("invalid token")?
            .claims;
        anyhow::ensure!(c.org.as_deref() == Some(&self.org), "token is for another org");
        let user = c.email.filter(|e| !e.is_empty()).unwrap_or(c.sub);
        anyhow::ensure!(!user.is_empty(), "token names no user");
        Ok((user, c.groups))
    }
}

/// API keys and signed tokens: how a caller proves who they are.
pub struct TokenAuth {
    keys: Vec<ApiKeyRow>,
    jwt: Option<JwtConfig>,
}

/// API keys start with this, so a bearer is told from a JWT without trying both.
pub const KEY_PREFIX: &str = "msk_";

impl TokenAuth {
    pub fn new(keys_json: Option<&str>, jwt: Option<JwtConfig>) -> Result<Self> {
        let keys: Vec<ApiKeyRow> = match keys_json {
            Some(j) => serde_json::from_str(j).context("MEMSTORE_API_KEYS")?,
            None => vec![],
        };
        anyhow::ensure!(
            !keys.is_empty() || jwt.is_some(),
            "token auth needs MEMSTORE_API_KEYS or a JWT key"
        );
        let mut seen = HashSet::new();
        for k in &keys {
            anyhow::ensure!(
                k.sha256.len() == 64 && k.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
                "api key {}: sha256 must be 64 hex chars",
                k.id
            );
            anyhow::ensure!(seen.insert(&k.id), "duplicate api key id {}", k.id);
        }
        Ok(TokenAuth { keys, jwt })
    }

    /// A key's caller, if `token` is one of ours.
    pub fn key_caller(&self, token: &str) -> Option<KeyCaller> {
        let digest = hex(&sha2::Sha256::digest(token.as_bytes()));
        // Every key is compared, in constant time, so timing doesn't say how close a guess was.
        let mut found = None;
        for k in &self.keys {
            if constant_eq(k.sha256.to_ascii_lowercase().as_bytes(), digest.as_bytes()) {
                found = Some(KeyCaller {
                    id: k.id.clone(),
                    user: k.user.clone(),
                    groups: k.groups.clone(),
                    admin: k.admin,
                });
            }
        }
        found
    }

    /// The caller a bearer token proves: (user, groups, admin).
    pub fn authenticate(&self, token: &str) -> Result<(String, Vec<String>, bool)> {
        if token.starts_with(KEY_PREFIX) {
            let k = self
                .key_caller(token)
                .ok_or_else(|| anyhow::anyhow!("unknown api key"))?;
            return Ok((k.user, k.groups, k.admin));
        }
        let jwt = self
            .jwt
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("signed tokens aren't accepted here"))?;
        let (user, groups) = jwt.verify(token)?;
        Ok((user, groups, false))
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Principal;

    fn acls() -> HashMap<String, Vec<String>> {
        let mut m = HashMap::new();
        let mut put = |id: &str, acl: &[&str]| {
            m.insert(id.to_string(), acl.iter().map(|s| s.to_string()).collect());
        };
        put("e_all", &["*"]);
        put("e_alice", &["user:ALICE"]);
        put("e_acme", &["group:o1.acct.acme"]);
        put("e_role", &["role:SALES"]);
        put("e_two", &["user:bob", "group:eng"]);
        put("e_none", &[]);
        put("e_bogus", &["bogus", "role:", "user:"]);
        m
    }

    /// The bitmap index grants exactly what `Principal::can_see` does, for every closure shape.
    #[test]
    fn bitmaps_agree_with_principal_can_see() {
        let acls = acls();
        let idx = AclIndex::build(&acls);
        let closures: Vec<(&str, Vec<&str>)> = vec![
            ("ALICE", vec![]),
            ("alice", vec![]),
            ("bob", vec!["eng"]),
            ("carol", vec!["o1.acct.acme", "role:SALES"]),
            ("dave", vec!["role:sales", "SALES", "group:eng"]),
            ("", vec![]),
            ("x", vec!["role:"]),
            ("y", vec!["role:SALES", "o1.acct.acme", "eng"]),
        ];
        for (user, groups) in closures {
            let who = Principal::new(user, &groups);
            let tokens = tokens_of(who.user(), who.groups());
            let seen = idx.visible(&tokens);
            for (id, acl) in &acls {
                let o = idx.ordinal(id).unwrap();
                assert_eq!(
                    seen.contains(o),
                    who.can_see(acl),
                    "{user} {groups:?} on {id} {acl:?}"
                );
            }
        }
    }

    #[test]
    fn closure_edit_changes_one_caller_without_touching_episodes() {
        let store = ClosureStore::default();
        let base = vec!["eng".to_string()];
        assert_eq!(store.apply("bob", base.clone()), base);
        let g0 = store.generation();
        // joins a private Slack channel, leaves eng
        store.set(
            "bob",
            vec![slack::closure_entry("o1", "C09")],
            vec!["eng".into()],
        );
        assert!(store.generation() > g0);
        assert_eq!(store.apply("bob", base.clone()), vec!["o1.slack.C09"]);
        assert_eq!(store.apply("carol", base.clone()), base);
        store.set("bob", vec![], vec![]);
        assert_eq!(store.apply("bob", base.clone()), base);
    }

    #[test]
    fn slack_private_channel_is_visible_only_to_members() {
        let mut acls = HashMap::new();
        acls.insert("pub".into(), slack::episode_acl("o1", "C01", false));
        acls.insert("priv".into(), slack::episode_acl("o1", "C09", true));
        acls.insert("other".into(), slack::episode_acl("o2", "C09", true));
        let idx = AclIndex::build(&acls);
        let member = Principal::new("amy", &["o1", "o1.slack.C09"]);
        let outsider = Principal::new("ben", &["o1"]);
        let see = |p: &Principal, e: &str| {
            idx.visible(&tokens_of(p.user(), p.groups()))
                .contains(idx.ordinal(e).unwrap())
        };
        assert!(see(&member, "pub") && see(&member, "priv"));
        assert!(see(&outsider, "pub") && !see(&outsider, "priv"));
        // the same channel id in another org is a different channel
        assert!(!see(&member, "other"));
    }

    #[test]
    fn api_keys_and_jwts() {
        use jsonwebtoken::{EncodingKey, Header, encode};
        let key = "msk_test_key_value";
        let row = format!(
            r#"[{{"id":"webapp","sha256":"{}","user":"svc:webapp","groups":["o1"],"admin":true}}]"#,
            hex(&sha2::Sha256::digest(key.as_bytes()))
        );
        let secret = "0123456789abcdef0123456789abcdef";
        let jwt = JwtConfig::new(Some(secret), None, "ampup", "memstore", "o1").unwrap();
        let auth = TokenAuth::new(Some(&row), Some(jwt)).unwrap();
        let (u, g, admin) = auth.authenticate(key).unwrap();
        assert_eq!((u.as_str(), g, admin), ("svc:webapp", vec!["o1".to_string()], true));
        assert!(auth.authenticate("msk_wrong").is_err());

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mint = |exp: u64, org: &str, iss: &str, secret: &str| {
            encode(
                &Header::default(),
                &serde_json::json!({"sub":"u1","email":"a@x.com","org":org,"iss":iss,
                    "aud":"memstore","exp":exp,"groups":["o1","t7"]}),
                &EncodingKey::from_secret(secret.as_bytes()),
            )
            .unwrap()
        };
        let ok = mint(now + 60, "o1", "ampup", secret);
        let (u, g, admin) = auth.authenticate(&ok).unwrap();
        assert_eq!((u.as_str(), g, admin), ("a@x.com", vec!["o1".into(), "t7".into()], false));
        assert!(auth.authenticate(&mint(now - 600, "o1", "ampup", secret)).is_err(), "expired");
        assert!(auth.authenticate(&mint(now + 60, "o2", "ampup", secret)).is_err(), "other org");
        assert!(auth.authenticate(&mint(now + 60, "o1", "evil", secret)).is_err(), "issuer");
        assert!(
            auth.authenticate(&mint(now + 60, "o1", "ampup", "ffffffffffffffffffffffffffffffff"))
                .is_err(),
            "signature"
        );
        assert!(auth.authenticate("not.a.token").is_err());
    }

    #[test]
    fn lookups_are_fast_at_enterprise_scale() {
        // 200k episodes over 5k accounts and 2k channels; a VP's closure holds 800 accounts.
        let mut acls = HashMap::new();
        for i in 0..200_000u32 {
            let acl = if i % 4 == 0 {
                format!("group:o1.slack.C{}", i % 2000)
            } else {
                format!("group:o1.acct.a{}", i % 5000)
            };
            acls.insert(format!("e{i}"), vec![acl]);
        }
        let idx = AclIndex::build(&acls);
        let mut groups: Vec<String> = (0..800).map(|a| format!("o1.acct.a{a}")).collect();
        groups.push("o1.slack.C7".into());
        let tokens = tokens_of("vp", &groups);
        let t0 = std::time::Instant::now();
        let seen = idx.visible(&tokens);
        let build = t0.elapsed();
        let t1 = std::time::Instant::now();
        let mut hits = 0u32;
        for i in 0..200_000u32 {
            let o = idx.ordinal(&format!("e{i}")).unwrap();
            hits += seen.contains(o) as u32;
        }
        let tests = t1.elapsed();
        let t2 = std::time::Instant::now();
        for _ in 0..1000 {
            std::hint::black_box(idx.visible(&tokens));
        }
        let cached = t2.elapsed() / 1000;
        eprintln!(
            "closure of 801: first OR {build:?}; 200k tests {tests:?}; cached lookup {cached:?}; {hits} visible"
        );
        assert!(hits > 0);
        assert!(cached < std::time::Duration::from_millis(1));
    }
}
