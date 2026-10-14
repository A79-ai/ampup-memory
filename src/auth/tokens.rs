//! How a caller proves who they are: API keys (service callers), signed JWTs (a user's identity and
//! groups, passed on by the app) and, through [`OidcConfig`], an identity provider's ID tokens.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use serde::Deserialize;
use sha2::Digest;

use super::OidcConfig;
use super::acl::is_acl_id;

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
        self.authenticate(token).await
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
