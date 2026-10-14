//! How a caller proves who they are: API keys (service callers), signed JWTs (a user's identity and
//! groups, passed on by the app) and, through [`OidcConfig`], an identity provider's ID tokens.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::Deserialize;
use sha2::Digest;

use super::oidc::{provider_http, token_issuer};
use super::{OidcConfig, OrgProvider};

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
    issuer: String,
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
            issuer: issuer.trim_end_matches('/').to_string(),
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
        anyhow::ensure!(
            c.org.as_deref() == Some(&self.org),
            "token is for another org"
        );
        let user = c
            .email
            .clone()
            .filter(|e| !e.is_empty())
            .unwrap_or(c.sub.clone());
        anyhow::ensure!(!user.is_empty(), "token names no user");
        // Everything the token calls this person: disabling any of them locks them out.
        let aliases = [Some(c.sub), c.email]
            .into_iter()
            .flatten()
            .filter(|a| !a.is_empty())
            .collect();
        Ok(Caller {
            user,
            groups: c.groups,
            aliases,
            ..Default::default()
        })
    }
}

/// Who a token or key proves the caller is.
#[derive(Default)]
pub struct Caller {
    /// The id requests run as.
    pub user: String,
    pub groups: Vec<String>,
    pub admin: bool,
    /// Every id the credential names them by (a JWT's `sub` and email, `key:<id>` for an API key).
    pub aliases: Vec<String>,
    /// Signed in through an identity provider (a person).
    pub person: bool,
    /// Signed in through these orgs' own provider: it vouches for them in these orgs only.
    pub orgs: Option<std::collections::BTreeSet<String>>,
    /// The groups their org's provider says they're in.
    pub idp_groups: Vec<String>,
    /// The provider said, in so many words, that the email is verified (some leave it out, and some
    /// let people set an email they don't own).
    pub email_verified: bool,
}

fn says_verified(claims: &serde_json::Value) -> bool {
    claims["email_verified"] == true || claims["email_verified"] == "true"
}

/// What is known of an org's provider: its keys, or that reading them failed (and when).
enum Issuer {
    Ready(Arc<OidcConfig>),
    Failed(std::time::Instant),
}

/// A provider that couldn't be read isn't asked again for this long: tokens naming it can't make the
/// server fetch on every request.
const ISSUER_RETRY: std::time::Duration = std::time::Duration::from_secs(60);

/// API keys and signed tokens: how a caller proves who they are.
pub struct TokenAuth {
    keys: Vec<ApiKeyRow>,
    jwt: Option<JwtConfig>,
    oidc: Option<OidcConfig>,
    /// Orgs' own providers, by issuer, discovered when their first token arrives.
    org_issuers: std::sync::Mutex<HashMap<String, Issuer>>,
    /// Orgs' providers may be served over http from this machine (a provider running locally, in tests).
    local_issuers: bool,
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
            org_issuers: Default::default(),
            local_issuers: false,
        })
    }

    /// Also accept people's ID tokens from an identity provider.
    pub fn with_oidc(mut self, oidc: OidcConfig) -> Self {
        self.oidc = Some(oidc);
        self
    }

    /// Let orgs connect providers served over http on this machine (`MEMSTORE_ALLOW_LOCAL_ISSUERS`): for
    /// a provider run locally. Otherwise an org's provider and its keys must be https.
    pub fn allow_local_issuers(mut self) -> Self {
        self.local_issuers = true;
        self
    }

    /// An org admin names the provider, and the server fetches from it: only https (or, when allowed,
    /// http on this machine).
    fn fetchable(&self, url: &str) -> Result<()> {
        let u = reqwest::Url::parse(url).with_context(|| format!("{url} is not a URL"))?;
        let local = matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
        anyhow::ensure!(
            u.scheme() == "https" || (self.local_issuers && u.scheme() == "http" && local),
            "{url}: an org's identity provider must be served over https"
        );
        Ok(())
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
                ..Default::default()
            });
        }
        let jwt = self
            .jwt
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("signed tokens aren't accepted here"))?;
        jwt.verify(token)
    }

    /// Whether `token` may be an org's own provider's: a JWT from an issuer neither this server's
    /// provider nor the app's tokens use. Only then does the caller need the directory's providers.
    pub fn wants_org_providers(&self, token: &str) -> bool {
        if token.starts_with(KEY_PREFIX) {
            return false;
        }
        match token_issuer(token) {
            Some(iss) => {
                !self.oidc.as_ref().is_some_and(|o| o.issuer == iss)
                    && !self.jwt.as_ref().is_some_and(|j| j.issuer == iss)
            }
            None => false,
        }
    }

    /// [`Self::authenticate`], also accepting ID tokens from this server's identity provider and from
    /// orgs' own (`providers`). People hold no groups of their own: what they may read comes from the
    /// scope they select. One signed in through an org's provider is bound to that org.
    pub async fn authenticate_any(&self, token: &str, providers: &[OrgProvider]) -> Result<Caller> {
        if token.starts_with(KEY_PREFIX) {
            return self.authenticate(token);
        }
        let iss = token_issuer(token).unwrap_or_default();
        let mine: Vec<&OrgProvider> = providers
            .iter()
            .filter(|p| p.issuer.trim_end_matches('/') == iss)
            .collect();
        if let Some(o) = &self.oidc
            && o.issuer == iss
        {
            // The server's provider; an org may use the same issuer with its own client.
            match o.verify_for(token, &o.audiences).await {
                Ok((user, claims)) => {
                    return Ok(Caller {
                        aliases: vec![user.clone()],
                        user,
                        person: true,
                        email_verified: says_verified(&claims),
                        ..Default::default()
                    });
                }
                Err(e) if mine.is_empty() => return Err(e),
                Err(_) => {}
            }
        }
        if mine.is_empty() {
            return self.authenticate(token);
        }
        let config = self.org_issuer(&iss).await?;
        let audiences: Vec<String> = mine
            .iter()
            .flat_map(|p| p.client_ids.iter().cloned())
            .collect();
        let (user, claims) = config.verify_for(token, &audiences).await?;
        let aud: Vec<&str> = match &claims["aud"] {
            serde_json::Value::String(a) => vec![a.as_str()],
            serde_json::Value::Array(a) => a.iter().filter_map(|v| v.as_str()).collect(),
            _ => vec![],
        };
        let mine: Vec<&&OrgProvider> = mine
            .iter()
            .filter(|p| p.client_ids.iter().any(|c| aud.contains(&c.as_str())))
            .collect();
        let mut idp_groups: Vec<String> = mine
            .iter()
            .flat_map(|p| {
                claims[p.groups_claim.as_str()]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .filter_map(|g| g.as_str().map(String::from))
            .collect();
        idp_groups.sort();
        idp_groups.dedup();
        Ok(Caller {
            aliases: vec![user.clone()],
            user,
            person: true,
            email_verified: says_verified(&claims),
            orgs: Some(mine.iter().map(|p| p.org.clone()).collect()),
            idp_groups,
            ..Default::default()
        })
    }

    /// An org provider's keys, read once per issuer.
    async fn org_issuer(&self, issuer: &str) -> Result<Arc<OidcConfig>> {
        match self.org_issuers.lock().unwrap().get(issuer) {
            Some(Issuer::Ready(c)) => return Ok(c.clone()),
            Some(Issuer::Failed(at)) if at.elapsed() < ISSUER_RETRY => {
                anyhow::bail!("{issuer} couldn't be read lately")
            }
            _ => {}
        }
        // Read without holding the lock: one slow provider doesn't hold up the others.
        let read = async {
            self.fetchable(issuer)?;
            let c = OidcConfig::discover_issuer(issuer, vec![]).await?;
            self.fetchable(&c.jwks_uri)?;
            anyhow::Ok(Arc::new(c))
        }
        .await;
        let entry = match &read {
            Ok(c) => Issuer::Ready(c.clone()),
            Err(_) => Issuer::Failed(std::time::Instant::now()),
        };
        self.org_issuers
            .lock()
            .unwrap()
            .insert(issuer.to_string(), entry);
        read
    }

    /// Check that an org's provider can be used: its discovery document and keys are readable.
    pub async fn check_issuer(&self, issuer: &str) -> Result<()> {
        self.fetchable(issuer)?;
        let c = OidcConfig::discover_issuer(issuer, vec![]).await?;
        self.fetchable(&c.jwks_uri)?;
        provider_http()
            .get(&c.jwks_uri)
            .send()
            .await?
            .error_for_status()?
            .json::<jsonwebtoken::jwk::JwkSet>()
            .await
            .context("the issuer's signing keys")?;
        self.org_issuers
            .lock()
            .unwrap()
            .insert(c.issuer.clone(), Issuer::Ready(Arc::new(c)));
        Ok(())
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
