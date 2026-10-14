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

/// What an ACL id may be made of. Group names from an IdP that don't fit (a space, a colon, a comma) can never
/// match an ACL entry, and a colon would let a group pose as another kind of entry (`role:`), so they are dropped.
pub fn is_acl_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.@$".contains(&b))
}

/// An id as compared. Emails (anything with an `@`) are case-insensitive, so an IdP's `Amy@X.com` and a
/// writer's `amy@x.com` are one person; every other id (a Snowflake user, a role) stays exact. Only ASCII
/// letters fold: a Unicode lower-casing would make a Kelvin sign (`K`) in someone else's address equal to `k`.
pub fn norm_id(id: &str) -> String {
    if id.contains('@') {
        id.to_ascii_lowercase()
    } else {
        id.to_string()
    }
}

/// An ACL entry as compared: the ids of `user:` and `group:` entries (a Google group is an email) go through
/// [`norm_id`].
pub fn norm_entry(entry: &str) -> String {
    match entry.split_once(':') {
        Some((kind @ ("user" | "group"), id)) => format!("{kind}:{}", norm_id(id)),
        _ => entry.to_string(),
    }
}

/// The ACL entries a caller can match: `*`, `user:<id>`, `group:<g>`, `role:<r>`. A closure entry
/// `role:<r>` is a held role and never matches a `group:` entry (mirrors `Principal::can_see`).
pub fn tokens_of(user: &str, groups: &[String]) -> Vec<String> {
    let mut t = Vec::with_capacity(groups.len() + 2);
    t.push("*".to_string());
    t.push(format!("user:{}", norm_id(user)));
    for g in groups {
        match g.strip_prefix("role:") {
            Some(r) => t.push(format!("role:{r}")),
            None => t.push(format!("group:{}", norm_id(g))),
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
    /// Episode ids by ordinal.
    ids: Vec<String>,
    by_entry: HashMap<String, RoaringBitmap>,
    cache: Mutex<HashMap<Vec<String>, Arc<RoaringBitmap>>>,
}

impl AclIndex {
    pub fn build(acls: &HashMap<String, Vec<String>>) -> Self {
        let mut ordinal = HashMap::with_capacity(acls.len());
        let mut ids = Vec::with_capacity(acls.len());
        let mut by_entry: HashMap<String, RoaringBitmap> = HashMap::new();
        for (i, (episode, acl)) in acls.iter().enumerate() {
            let o = i as u32;
            ordinal.insert(episode.clone(), o);
            ids.push(episode.clone());
            for entry in acl {
                by_entry.entry(norm_entry(entry)).or_default().insert(o);
            }
        }
        AclIndex {
            id: NEXT_INDEX.fetch_add(1, Ordering::Relaxed),
            ordinal,
            ids,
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

    /// The ids of the episodes in `seen`, when there are at most `max` of them: a narrow reader's whole
    /// visible set, small enough to hand to the search index as a prefilter. `None` for a wide one.
    pub fn ids_if_narrow(&self, seen: &RoaringBitmap, max: usize) -> Option<Vec<String>> {
        (seen.len() <= max as u64)
            .then(|| seen.iter().map(|o| self.ids[o as usize].clone()).collect())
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
    /// The pilot team csv's closures by email (`crate::team`), under every caller's token groups and
    /// the edits; replaced whole when the csv is reloaded.
    team: Mutex<HashMap<String, Vec<String>>>,
    edits: Mutex<HashMap<String, Edit>>,
    generation: AtomicU64,
    /// Users refused outright (lower-cased: an IdP's casing of an email must not slip past), and the file
    /// they are kept in so a restart doesn't let them back in.
    disabled: Mutex<std::collections::BTreeSet<String>>,
    disabled_file: Option<std::path::PathBuf>,
}

#[derive(Default, Clone, Debug, PartialEq)]
struct Edit {
    add: Vec<String>,
    remove: Vec<String>,
}

impl ClosureStore {
    /// A store whose disabled users are kept in `path` (a JSON list), read now and rewritten on every
    /// change. A file that exists but can't be read is an error: starting without it would let disabled users in.
    pub fn with_disabled_file(path: std::path::PathBuf) -> Result<Self> {
        let disabled = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str::<Vec<String>>(&text)
                .with_context(|| format!("disabled users file {}", path.display()))?
                .into_iter()
                .map(|u| u.to_ascii_lowercase())
                .collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        Ok(ClosureStore {
            disabled: Mutex::new(disabled),
            disabled_file: Some(path),
            ..Default::default()
        })
    }

    /// Whether any of a caller's ids is disabled.
    pub fn any_disabled(&self, ids: &[String]) -> bool {
        let set = self.disabled.lock().unwrap();
        ids.iter().any(|id| set.contains(&id.to_ascii_lowercase()))
    }

    /// Refuse (or let back in) every request made as `user`. Kept on disk first when there is a file: a
    /// disable that couldn't be saved is an error, not a silent loss at the next restart.
    pub fn set_disabled(&self, user: &str, disabled: bool) -> Result<()> {
        let mut set = self.disabled.lock().unwrap();
        let mut next = set.clone();
        if disabled {
            next.insert(user.to_ascii_lowercase());
        } else {
            next.remove(&user.to_ascii_lowercase());
        }
        if let Some(path) = &self.disabled_file {
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, serde_json::to_string(&next)?)
                .and_then(|_| std::fs::rename(&tmp, path))
                .with_context(|| format!("save {}", path.display()))?;
        }
        *set = next;
        self.generation.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Groups to add and remove for `user`; a later call replaces the earlier one.
    pub fn set(&self, user: &str, add: Vec<String>, remove: Vec<String>) {
        let mut e = self.edits.lock().unwrap();
        if add.is_empty() && remove.is_empty() {
            e.remove(&norm_id(user));
        } else {
            e.insert(norm_id(user), Edit { add, remove });
        }
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// Replace the team csv's closures (emails already normalized).
    pub fn set_team(&self, closures: HashMap<String, Vec<String>>) {
        *self.team.lock().unwrap() = closures;
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// Bumps whenever any caller's closure was edited; a cached principal is only good for the
    /// generation it was made in.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn apply(&self, user: &str, mut groups: Vec<String>) -> Vec<String> {
        if let Some(team) = self.team.lock().unwrap().get(&norm_id(user)) {
            for g in team {
                if !groups.contains(g) {
                    groups.push(g.clone());
                }
            }
        }
        let edits = self.edits.lock().unwrap();
        match edits.get(&norm_id(user)) {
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

/// Where the keys that verify tokens come from.
pub enum KeySource {
    /// An HS256 shared secret (32+ characters).
    Secret(String),
    /// One RS256 public key, as PEM.
    Pem(String),
    /// An issuer's JWKS URL (Okta, Entra, Auth0, Google): RS256 keys found by the token's `kid`, fetched on
    /// first use and refetched when a token names a key we don't hold, or the keys are an hour old.
    Jwks(String),
}

/// What tokens must carry and where their claims live. Defaults fit a token minted by AmpUp's own auth;
/// Okta, Entra and Google name things differently.
pub struct JwtOptions {
    pub issuer: String,
    pub audience: String,
    /// The org claim and the org this deployment serves. `None` for an issuer with no such claim (Okta's
    /// defaults): the deployment is then bound to its issuer and audience alone.
    pub org: Option<(String, String)>,
    /// The claim holding the caller's groups: a list, or one comma- or space-separated string.
    pub groups_claim: String,
    /// Claims tried in order for the id requests run as; the first one present wins.
    pub user_claims: Vec<String>,
    /// Refuse a token whose `email_verified` is false (an absent claim passes).
    pub require_verified_email: bool,
    /// JWKS only: the least time between refetches triggered by a token naming an unknown key.
    pub jwks_min_refetch: std::time::Duration,
}

impl JwtOptions {
    pub fn new(issuer: &str, audience: &str) -> Self {
        JwtOptions {
            issuer: issuer.into(),
            audience: audience.into(),
            org: None,
            groups_claim: "groups".into(),
            user_claims: vec!["email".into(), "sub".into()],
            require_verified_email: true,
            jwks_min_refetch: JWKS_MIN_REFETCH,
        }
    }

    pub fn with_org(mut self, claim: &str, org: &str) -> Self {
        self.org = Some((claim.into(), org.into()));
        self
    }
}

/// An issuer's published keys, by `kid`.
struct Jwks {
    url: String,
    http: reqwest::Client,
    keys: std::sync::RwLock<HashMap<String, jsonwebtoken::DecodingKey>>,
    min_refetch: std::time::Duration,
    /// When we last asked the issuer, and the lock that keeps concurrent misses to one request.
    last_fetch: tokio::sync::Mutex<Option<std::time::Instant>>,
}

/// Keys this old are refetched on the next token, so a retired key stops verifying.
const JWKS_TTL: std::time::Duration = std::time::Duration::from_secs(3600);
/// A token naming a key we don't hold triggers a refetch, but not more often than this, so a flood of bad
/// tokens can't turn into a flood of requests to the issuer.
const JWKS_MIN_REFETCH: std::time::Duration = std::time::Duration::from_secs(30);

impl Jwks {
    /// Refetch if the keys are old, or (`missing`) if a token named a key we lack and the last fetch wasn't
    /// just now. A failed fetch keeps the keys we have.
    async fn refresh(&self, missing: bool) {
        let mut last = self.last_fetch.lock().await;
        let age = last.map(|t| t.elapsed());
        let due = match age {
            None => true,
            Some(a) => a >= JWKS_TTL || (missing && a >= self.min_refetch),
        };
        if !due {
            return;
        }
        // Stamped before the request so a failing issuer is retried at the same pace, not every token.
        *last = Some(std::time::Instant::now());
        match self.fetch().await {
            Ok(keys) => *self.keys.write().unwrap() = keys,
            Err(e) => eprintln!("jwks {}: {e:#} (keeping the keys we have)", self.url),
        }
    }

    async fn fetch(&self) -> Result<HashMap<String, jsonwebtoken::DecodingKey>> {
        let set: jsonwebtoken::jwk::JwkSet = self
            .http
            .get(&self.url)
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let mut keys = HashMap::new();
        for jwk in &set.keys {
            // Signing RSA keys with an id only: anything else can't verify an RS256 token.
            let signing = jwk
                .common
                .public_key_use
                .as_ref()
                .is_none_or(|u| matches!(u, jsonwebtoken::jwk::PublicKeyUse::Signature));
            if let (Some(kid), true, jsonwebtoken::jwk::AlgorithmParameters::RSA(_)) =
                (&jwk.common.key_id, signing, &jwk.algorithm)
            {
                keys.insert(kid.clone(), jsonwebtoken::DecodingKey::from_jwk(jwk)?);
            }
        }
        anyhow::ensure!(!keys.is_empty(), "no usable RSA signing keys");
        Ok(keys)
    }
}

enum Keys {
    Fixed(jsonwebtoken::DecodingKey),
    Jwks(Jwks),
}

/// How signed tokens are checked.
pub struct JwtConfig {
    keys: Keys,
    validation: jsonwebtoken::Validation,
    opts: JwtOptions,
}

impl JwtConfig {
    pub fn new(keys: KeySource, opts: JwtOptions) -> Result<Self> {
        use jsonwebtoken::{Algorithm, DecodingKey, Validation};
        // The algorithm is pinned by the key source, never read from the token: a token can't pick HS256 and
        // be "verified" with a public key as the secret.
        let (keys, alg) = match keys {
            KeySource::Secret(s) => {
                anyhow::ensure!(s.len() >= 32, "MEMSTORE_JWT_SECRET needs 32+ chars");
                (
                    Keys::Fixed(DecodingKey::from_secret(s.as_bytes())),
                    Algorithm::HS256,
                )
            }
            KeySource::Pem(p) => (
                Keys::Fixed(
                    DecodingKey::from_rsa_pem(p.as_bytes()).context("MEMSTORE_JWT_PUBLIC_KEY")?,
                ),
                Algorithm::RS256,
            ),
            KeySource::Jwks(url) => {
                anyhow::ensure!(
                    url.starts_with("https://") || url.starts_with("http://"),
                    "jwks url"
                );
                (
                    Keys::Jwks(Jwks {
                        url,
                        min_refetch: opts.jwks_min_refetch,
                        http: reqwest::Client::new(),
                        keys: Default::default(),
                        last_fetch: Default::default(),
                    }),
                    Algorithm::RS256,
                )
            }
        };
        let mut validation = Validation::new(alg);
        validation.set_issuer(&[opts.issuer.as_str()]);
        validation.set_audience(&[opts.audience.as_str()]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        Ok(JwtConfig {
            keys,
            validation,
            opts,
        })
    }

    /// The caller a valid token names. Expired, mis-issued, other-org, unverified-email and unsigned tokens
    /// are refused.
    pub async fn verify(&self, token: &str) -> Result<Caller> {
        let claims = match &self.keys {
            Keys::Fixed(k) => jsonwebtoken::decode::<serde_json::Value>(token, k, &self.validation),
            Keys::Jwks(j) => {
                let kid = jsonwebtoken::decode_header(token)
                    .context("invalid token")?
                    .kid
                    .ok_or_else(|| anyhow::anyhow!("token names no key id"))?;
                j.refresh(false).await;
                let mut key = j.keys.read().unwrap().get(&kid).cloned();
                if key.is_none() {
                    j.refresh(true).await;
                    key = j.keys.read().unwrap().get(&kid).cloned();
                }
                let key =
                    key.ok_or_else(|| anyhow::anyhow!("token is signed by an unknown key"))?;
                jsonwebtoken::decode::<serde_json::Value>(token, &key, &self.validation)
            }
        }
        .context("invalid token")?
        .claims;
        self.caller(&claims)
    }

    fn caller(&self, claims: &serde_json::Value) -> Result<Caller> {
        let text = |k: &str| {
            claims[k]
                .as_str()
                .filter(|v| !v.is_empty())
                .map(String::from)
        };
        if let Some((claim, org)) = &self.opts.org {
            anyhow::ensure!(
                text(claim).as_deref() == Some(org.as_str()),
                "token is for another org"
            );
        }
        anyhow::ensure!(
            !(self.opts.require_verified_email
                && claims["email_verified"] == serde_json::Value::Bool(false)),
            "token's email is not verified"
        );
        let user = self
            .opts
            .user_claims
            .iter()
            .find_map(|c| text(c))
            .ok_or_else(|| anyhow::anyhow!("token names no user"))?;
        // Everything the token calls this person: disabling any of them locks them out.
        let mut aliases: Vec<String> = self
            .opts
            .user_claims
            .iter()
            .filter_map(|c| text(c))
            .collect();
        aliases.extend(text("sub"));
        aliases.extend(text("email"));
        aliases.sort();
        aliases.dedup();
        let groups: Vec<String> = match &claims[self.opts.groups_claim.as_str()] {
            serde_json::Value::Array(a) => a
                .iter()
                .filter_map(|g| g.as_str().map(String::from))
                .collect(),
            serde_json::Value::String(s) => s
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|g| !g.is_empty())
                .map(String::from)
                .collect(),
            // No groups claim (an Entra token over its group limit, a Google ID token): no groups, so
            // fewer rights, never more.
            _ => vec![],
        };
        // Only groups an ACL entry can name: an IdP admin's group called `role:SALES` is not the role.
        let groups = groups.into_iter().filter(|g| is_acl_id(g)).collect();
        Ok(Caller {
            user,
            groups,
            admin: false,
            aliases,
        })
    }
}

/// Who a token or key proves the caller is.
pub struct Caller {
    /// The id requests run as.
    pub user: String,
    pub groups: Vec<String>,
    pub admin: bool,
    /// Every id the credential names them by (a JWT's `sub` and email, `key:<id>` for an API key).
    pub aliases: Vec<String>,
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

    /// The caller a bearer token proves.
    pub async fn authenticate(&self, token: &str) -> Result<Caller> {
        if token.starts_with(KEY_PREFIX) {
            let k = self
                .key_caller(token)
                .ok_or_else(|| anyhow::anyhow!("unknown api key"))?;
            return Ok(Caller {
                aliases: vec![k.user.clone(), format!("key:{}", k.id)],
                user: k.user,
                groups: k.groups,
                admin: k.admin,
            });
        }
        let jwt = self
            .jwt
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("signed tokens aren't accepted here"))?;
        jwt.verify(token).await
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
