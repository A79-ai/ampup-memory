//! How a caller proves who they are: API keys (service callers), signed JWTs (a user's identity and
//! groups, passed on by the app) and, through [`OidcConfig`], an identity provider's ID tokens.

use std::collections::HashSet;

use anyhow::{Context, Result};
use serde::Deserialize;
use sha2::Digest;

use super::OidcConfig;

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
