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
                by_entry.entry(entry.clone()).or_default().insert(o);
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
                .map(|u| u.to_lowercase())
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
        ids.iter().any(|id| set.contains(&id.to_lowercase()))
    }

    /// Refuse (or let back in) every request made as `user`. Kept on disk first when there is a file: a
    /// disable that couldn't be saved is an error, not a silent loss at the next restart.
    pub fn set_disabled(&self, user: &str, disabled: bool) -> Result<()> {
        let mut set = self.disabled.lock().unwrap();
        let mut next = set.clone();
        if disabled {
            next.insert(user.to_lowercase());
        } else {
            next.remove(&user.to_lowercase());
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

    /// The caller a valid token names. Expired, mis-issued, other-org and unsigned tokens are refused.
    pub fn verify(&self, token: &str) -> Result<Caller> {
        let c = jsonwebtoken::decode::<Claims>(token, &self.key, &self.validation)
            .context("invalid token")?
            .claims;
        anyhow::ensure!(c.org.as_deref() == Some(&self.org), "token is for another org");
        let user = c.email.clone().filter(|e| !e.is_empty()).unwrap_or(c.sub.clone());
        anyhow::ensure!(!user.is_empty(), "token names no user");
        // Everything the token calls this person: disabling any of them locks them out.
        let aliases = [Some(c.sub), c.email].into_iter().flatten().filter(|a| !a.is_empty()).collect();
        Ok(Caller {
            user,
            groups: c.groups,
            admin: false,
            aliases,
        })
    }
}

/// An identity provider's ID tokens (OpenID Connect): what people sign in with, through
/// `memstore auth login` or an MCP client's OAuth flow. The provider's signing keys come from its
/// discovery document and are re-read when a token names a key not seen yet (keys rotate).
pub struct OidcConfig {
    pub issuer: String,
    /// The client ids tokens may be issued to (the CLI's, Claude's, ...).
    pub audiences: Vec<String>,
    jwks_uri: String,
    keys: tokio::sync::RwLock<(Option<std::time::Instant>, jsonwebtoken::jwk::JwkSet)>,
}

/// The keys of an issuer are re-read at most this often, so unknown-key tokens can't hammer it.
const JWKS_MIN_REFRESH: std::time::Duration = std::time::Duration::from_secs(60);

impl OidcConfig {
    /// Reads `<issuer>/.well-known/openid-configuration`.
    pub async fn discover(issuer: &str, audiences: Vec<String>) -> Result<Self> {
        let issuer = issuer.trim_end_matches('/').to_string();
        anyhow::ensure!(!audiences.is_empty(), "an OIDC issuer needs its client ids (MEMSTORE_OIDC_AUDIENCE)");
        let doc: serde_json::Value = reqwest::Client::new()
            .get(format!("{issuer}/.well-known/openid-configuration"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
            .context("OIDC discovery document")?;
        let jwks_uri = doc["jwks_uri"]
            .as_str()
            .context("discovery document has no jwks_uri")?
            .to_string();
        Ok(OidcConfig {
            issuer,
            audiences,
            jwks_uri,
            keys: tokio::sync::RwLock::new((None, jsonwebtoken::jwk::JwkSet { keys: vec![] })),
        })
    }

    /// Whether `token` claims to come from this issuer (unverified: picks the checker, nothing more).
    pub fn claims_issuer(&self, token: &str) -> bool {
        jsonwebtoken::dangerous::insecure_decode::<serde_json::Value>(token)
            .ok()
            .and_then(|t| t.claims["iss"].as_str().map(|i| i.trim_end_matches('/') == self.issuer))
            .unwrap_or(false)
    }

    async fn key(&self, kid: &str) -> Result<jsonwebtoken::DecodingKey> {
        {
            let k = self.keys.read().await;
            if let Some(j) = k.1.find(kid) {
                return Ok(jsonwebtoken::DecodingKey::from_jwk(j)?);
            }
            if k.0.is_some_and(|at| at.elapsed() < JWKS_MIN_REFRESH) {
                anyhow::bail!("unknown signing key {kid}");
            }
        }
        let set: jsonwebtoken::jwk::JwkSet = reqwest::Client::new()
            .get(&self.jwks_uri)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
            .context("issuer's signing keys")?;
        let mut k = self.keys.write().await;
        *k = (Some(std::time::Instant::now()), set);
        let j = k.1.find(kid).with_context(|| format!("unknown signing key {kid}"))?;
        Ok(jsonwebtoken::DecodingKey::from_jwk(j)?)
    }

    /// The user an ID token proves: its verified email.
    /// Signature, issuer, audience and expiry are checked; only asymmetric algorithms are accepted.
    pub async fn verify(&self, token: &str) -> Result<String> {
        use jsonwebtoken::Algorithm::*;
        let header = jsonwebtoken::decode_header(token).context("invalid token")?;
        anyhow::ensure!(
            matches!(header.alg, RS256 | RS384 | RS512 | ES256 | ES384 | PS256 | EdDSA),
            "token signed with {:?}, not an identity provider's key",
            header.alg
        );
        let key = self.key(header.kid.as_deref().unwrap_or_default()).await?;
        let mut v = jsonwebtoken::Validation::new(header.alg);
        v.set_issuer(&[&self.issuer, &format!("{}/", self.issuer)]);
        v.set_audience(&self.audiences);
        v.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        let c = jsonwebtoken::decode::<serde_json::Value>(token, &key, &v)
            .context("invalid token")?
            .claims;
        // People are known by their verified email, which is what the directory names. A subject id is
        // never used instead: some providers let it look like an email, which would let it pose as one.
        let email = c["email"]
            .as_str()
            .filter(|e| !e.is_empty())
            .context("the token carries no email (ask the provider for the email scope)")?;
        anyhow::ensure!(
            c["email_verified"] != false && c["email_verified"] != "false",
            "the token's email is not verified"
        );
        Ok(email.to_lowercase())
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
    oidc: Option<OidcConfig>,
}

/// API keys start with this, so a bearer is told from a JWT without trying both.
pub const KEY_PREFIX: &str = "msk_";

impl TokenAuth {
    pub fn new(keys_json: Option<&str>, jwt: Option<JwtConfig>) -> Result<Self> {
        let keys: Vec<ApiKeyRow> = match keys_json {
            Some(j) => serde_json::from_str(j).context("MEMSTORE_API_KEYS")?,
            None => vec![],
        };
        let mut seen = HashSet::new();
        for k in &keys {
            anyhow::ensure!(
                k.sha256.len() == 64 && k.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
                "api key {}: sha256 must be 64 hex chars",
                k.id
            );
            anyhow::ensure!(seen.insert(&k.id), "duplicate api key id {}", k.id);
        }
        Ok(TokenAuth {
            keys,
            jwt,
            oidc: None,
        })
    }

    /// Also accept people's ID tokens from an identity provider.
    pub fn with_oidc(mut self, oidc: OidcConfig) -> Self {
        self.oidc = Some(oidc);
        self
    }

    /// Whether any caller could authenticate.
    pub fn has_credentials(&self) -> bool {
        !self.keys.is_empty() || self.jwt.is_some() || self.oidc.is_some()
    }

    /// The identity provider people sign in with, if any.
    pub fn oidc(&self) -> Option<&OidcConfig> {
        self.oidc.as_ref()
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
    pub fn authenticate(&self, token: &str) -> Result<Caller> {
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
        jwt.verify(token)
    }

    /// [`Self::authenticate`], also accepting an identity provider's ID tokens (their callers hold no
    /// groups of their own: what they may read comes from the scope they select).
    pub async fn authenticate_any(&self, token: &str) -> Result<Caller> {
        if let Some(o) = &self.oidc
            && !token.starts_with(KEY_PREFIX)
            && o.claims_issuer(token)
        {
            let user = o.verify(token).await?;
            return Ok(Caller {
                aliases: vec![user.clone()],
                user,
                groups: vec![],
                admin: false,
            });
        }
        self.authenticate(token)
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
