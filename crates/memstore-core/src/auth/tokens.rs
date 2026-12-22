//! How a caller proves who they are: API keys (service callers), signed JWTs (a user's identity and
//! groups, passed on by the app) and, through [`OidcConfig`], an identity provider's ID tokens.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::Deserialize;
use sha2::Digest;

use super::acl::is_acl_id;
use super::fetch::FetchPolicy;
use super::oidc::token_issuer;
use super::{OidcConfig, OrgProvider};

#[derive(Deserialize)]
struct ApiKeyRow {
    id: String,
    /// sha256 of the key, hex. The key itself is never stored.
    sha256: String,
    /// Whose key it is. A platform key's is its platform (`platform:<name>`), so its row needs none.
    #[serde(default)]
    user: String,
    #[serde(default)]
    groups: Vec<String>,
    /// May push closure changes (`/closure`).
    #[serde(default)]
    admin: bool,
    /// A provisioner key: a sign-up service's. It reaches `/admin` alone, and there only creates orgs, binds a
    /// new one to its Auth0 Organization, makes a new one's ingest key, sets orgs' limits, lets members into an org
    /// that opens its traces and reads back the orgs it created (`directory::provisioner_may`). Never an admin key too.
    #[serde(default)]
    provisioner: bool,
    /// A platform key: one service serving many tenants, named by the platform it is (`"platform": "<name>"`, the
    /// name `[a-z0-9_]`, at most 24 characters). It reaches only the orgs made for that platform's tenants, each
    /// request naming one (`x-memstore-tenant`). The name is its identity: a key rotated under the same name keeps
    /// its tenants. Never an admin or provisioner key too.
    #[serde(default)]
    platform: Option<String>,
}

/// A verified API key's caller.
#[derive(Clone, Debug)]
pub struct KeyCaller {
    pub id: String,
    pub user: String,
    pub groups: Vec<String>,
    pub admin: bool,
    /// A provisioner key ([`ApiKeyRow::provisioner`]).
    pub provisioner: bool,
    /// A platform key's platform ([`ApiKeyRow::platform`]).
    pub platform: Option<String>,
    /// The key's sha256, hex.
    pub sha256: String,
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
    /// A line saying how tokens are checked, having fetched the JWKS if that is the key source (so a wrong
    /// URL or an unreachable issuer shows up before a user does).
    pub async fn probe(&self) -> Result<String> {
        let keys = match &self.keys {
            Keys::Fixed(_) => format!("{:?} key", self.validation.algorithms[0]),
            Keys::Jwks(j) => format!("{} RS256 keys at {}", j.fetch().await?.len(), j.url),
        };
        Ok(format!(
            "{keys}; issuer {}, audience {}, user from {}, groups from `{}`{}",
            self.opts.issuer,
            self.opts.audience,
            self.opts.user_claims.join("|"),
            self.opts.groups_claim,
            match &self.opts.org {
                Some((claim, org)) => format!(", `{claim}` must be {org}"),
                None => ", no org claim".to_string(),
            }
        ))
    }

    pub fn new(keys: KeySource, opts: JwtOptions) -> Result<Self> {
        use jsonwebtoken::{Algorithm, DecodingKey, Validation};
        // The algorithm is pinned by the key source, never read from the token: a token can't pick HS256 and
        // be "verified" with a public key as the secret.
        let (keys, alg) = match keys {
            KeySource::Secret(s) => {
                anyhow::ensure!(s.len() >= 32, "AMPUP_MEMORY_JWT_SECRET needs 32+ chars");
                (
                    Keys::Fixed(DecodingKey::from_secret(s.as_bytes())),
                    Algorithm::HS256,
                )
            }
            KeySource::Pem(p) => (
                Keys::Fixed(
                    DecodingKey::from_rsa_pem(p.as_bytes())
                        .context("AMPUP_MEMORY_JWT_PUBLIC_KEY")?,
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
    /// Holds a provisioner key ([`KeyCaller::provisioner`]).
    pub provisioner: bool,
    /// Holds a platform key: its platform ([`KeyCaller::platform`]).
    pub platform: Option<String>,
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
    /// An org's service key (`memstore apikey create`): bound to that org, and to its team if it has one.
    pub key: Option<OrgKey>,
    /// Signed in through the platform's Auth0 tenant.
    pub auth0: bool,
    /// The Auth0 Organization that token was issued for (its `org_id`), if any.
    pub auth0_org: Option<String>,
    /// That sign-in passed a second factor, as the token says ([`passed_mfa`]).
    pub mfa: bool,
    /// Signed in through the platform's Auth0 tenant for the operators' Organization.
    pub operator: bool,
    /// Signed in through the platform's Auth0 tenant, by one of its own connections with a verified email, as a
    /// person the server lists as a super admin ([`listed_super_admin`]).
    pub super_admin: bool,
    /// Signed in through the platform's Auth0 tenant with a password account (`auth0|…`) whose email it
    /// hasn't verified, for an Organization: that account's `sub`. It reaches only an org whose admins
    /// approved that account ([`crate::people::directory::Directory::access`]).
    pub unverified: Option<String>,
}

/// A service account's key as the server matches bearers against it, read from the directory.
#[derive(Clone, Debug, serde::Serialize)]
pub struct OrgKey {
    pub org: String,
    pub name: String,
    pub team: Option<String>,
    /// Reads its scope (`reader`), reads and writes it (`writer`), or only writes it (`ingest`).
    pub role: crate::people::directory::KeyRole,
    /// Seconds since the epoch.
    pub expires_at: Option<i64>,
    /// An ingest key writes and retracts only sources starting with one of these; none: any.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    /// An ingest key's readers: who reads the traces it sends when an export names none, and the most one may name.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub readers: Vec<String>,
    /// A personal key's member: requests made with it run as them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// A held reader key (`ServiceKey::held`): its writes wait for its local server's approval.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held: bool,
    #[serde(skip)]
    pub sha256: String,
}

impl OrgKey {
    /// Whether this key may write `source`: it is under one of its prefixes, or it has none.
    pub fn may_write_source(&self, source: &str) -> bool {
        self.sources.is_empty() || self.sources.iter().any(|p| source.starts_with(p.as_str()))
    }

    /// The key's own id (`key:<org>/<name>`), as the audit and refusals name it. A personal key's requests
    /// run as its owner ([`org_key_caller`]).
    pub fn user(&self) -> String {
        format!("key:{}/{}", self.org, self.name)
    }
}

/// The caller an org's service key proves: one of `keys` (compared in constant time, every one), and
/// not expired.
pub fn org_key_caller(token: &str, keys: &[OrgKey]) -> Result<Caller> {
    let digest = hex(&sha2::Sha256::digest(token.as_bytes()));
    let mut found = vec![];
    for k in keys {
        if constant_eq(k.sha256.as_bytes(), digest.as_bytes()) {
            found.push(k);
        }
    }
    // A bearer is exactly one caller: two keys with one hash (made on two servers at once) name
    // neither, rather than whichever comes last.
    anyhow::ensure!(found.len() <= 1, "api key names {} keys", found.len());
    let k = found
        .pop()
        .ok_or_else(|| anyhow::anyhow!("unknown api key"))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    if k.expires_at.is_some_and(|t| now >= t) {
        crate::metrics::EXPIRED_KEY_REFUSALS.inc();
    }
    anyhow::ensure!(
        k.expires_at.is_none_or(|t| now < t),
        "api key {} expired",
        k.user()
    );
    // A personal key's requests are its member's: their id, so disabling them refuses it too.
    let user = k.owner.clone().unwrap_or_else(|| k.user());
    Ok(Caller {
        aliases: vec![user.clone()],
        user,
        orgs: Some([k.org.clone()].into()),
        key: Some(k.clone()),
        ..Default::default()
    })
}

fn says_verified(claims: &serde_json::Value) -> bool {
    claims["email_verified"] == true || claims["email_verified"] == "true"
}

/// The platform's Auth0 tenant (`AMPUP_MEMORY_AUTH0_ISSUER`): one issuer whose ID tokens sign people in to
/// many orgs, each token to the org bound to the Auth0 Organization it was issued for (its `org_id`).
pub struct Auth0 {
    /// Its keys and issuer; `audiences` are the memstore Auth0 application's client ids.
    oidc: OidcConfig,
    /// This deployment as a resource (`<public url>/mcp`): an access token the tenant issued for it, to
    /// any client registered there (an MCP client's, through dynamic registration), also signs in.
    resources: Vec<String>,
    /// The Auth0 Organization whose members are operators (`AMPUP_MEMORY_AUTH0_OPERATORS_ORG`).
    operators: Option<String>,
}

impl Auth0 {
    /// Reads `<issuer>.well-known/openid-configuration` and its keys, vetted as an org's provider is (https
    /// on a public address, pinned; this machine too with `local`). The document is asked for again for a while
    /// if it can't be read ([`OidcConfig::discover_patiently`]). Keys that can't be read now don't stop the
    /// server: a token's check reads them when it holds none ([`OidcConfig::key`], at most once a minute), and
    /// refuses every token until they are read.
    pub async fn discover(
        issuer: &str,
        client_ids: Vec<String>,
        resources: Vec<String>,
        operators: Option<String>,
        local: bool,
    ) -> Result<Self> {
        anyhow::ensure!(
            !client_ids.is_empty(),
            "AMPUP_MEMORY_AUTH0_ISSUER needs the AmpUp Memory application's client ids (AMPUP_MEMORY_AUTH0_CLIENT_IDS)"
        );
        if let Some(o) = &operators {
            anyhow::ensure!(
                crate::people::directory::valid_auth0_org(o),
                "AMPUP_MEMORY_AUTH0_OPERATORS_ORG {o:?} is not an Auth0 organization id (org_…)"
            );
        }
        let fetch = FetchPolicy::Vetted {
            allow_loopback: local,
            private: None,
            org: None,
        };
        let what = "AMPUP_MEMORY_AUTH0_ISSUER";
        let oidc = OidcConfig::discover_patiently(issuer, client_ids, fetch, what)
            .await
            .context(what)?;
        if let Err(e) = oidc.fetch_keys().await {
            eprintln!(
                "{what}'s keys: {e:#}: serving without them; a sign-in with the tenant's tokens reads them, and is \
                 refused until they are read"
            );
        }
        Ok(Auth0 {
            oidc,
            resources,
            operators,
        })
    }

    /// Reads its signing keys now; how many there are (`memstore identity check`).
    pub async fn fetch_keys(&self) -> Result<usize> {
        self.oidc.fetch_keys().await
    }

    /// Its client ids and this deployment's resources: what a token of the tenant's may be issued to.
    fn audiences(&self) -> Vec<String> {
        let mut a = self.oidc.audiences.clone();
        a.extend(self.resources.iter().cloned());
        a
    }

    /// Who an access token for this deployment is: the tenant's userinfo endpoint says, as the token
    /// itself carries no email (unless the tenant's Action stamped one, [`STAMPED_EMAIL`]).
    async fn userinfo(&self, token: &str) -> Result<serde_json::Value> {
        reqwest::Client::new()
            .get(format!("{}/userinfo", self.oidc.issuer))
            .bearer_auth(token)
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .context("the tenant's userinfo endpoint")?
            .error_for_status()
            .context("the tenant's userinfo endpoint")?
            .json()
            .await
            .context("the tenant's userinfo answer")
    }

    pub fn issuer(&self) -> &str {
        &self.oidc.issuer
    }

    pub fn client_ids(&self) -> &[String] {
        &self.oidc.audiences
    }

    pub fn operators(&self) -> Option<&str> {
        self.operators.as_deref()
    }

    /// Whether `token` names one of its client ids among its audiences (unverified: picks the checker).
    fn names_client(&self, token: &str) -> bool {
        let Ok(t) = jsonwebtoken::dangerous::insecure_decode::<serde_json::Value>(token) else {
            return false;
        };
        let ids = self.audiences();
        audiences_of(&t.claims).iter().any(|a| ids.contains(a))
    }

    /// The person a token proves: RS256 only, issued by the tenant to one of the client ids, unexpired,
    /// its email verified in so many words. Bound to the org `bound` (org, Auth0 Organization) says its
    /// `org_id` is, if exactly one. A token naming no Organization, issued through one of the platform's own
    /// connections (Google, the tenant's database, passwordless), signs its holder in as the directory's
    /// member wherever it lists them: people sign in first and the directory says which orgs are theirs
    /// (`memstore join`, the plugin's `/ampup-memory:login`). One naming an Organization no org is bound to
    /// is a person bound to no org: they sign in, and reach nothing.
    async fn caller(&self, token: &str, bound: &[(String, String)]) -> Result<Caller> {
        let mut claims = self
            .oidc
            .verify_claims(token, &self.audiences(), &[jsonwebtoken::Algorithm::RS256])
            .await?;
        // An ID token names its person; an access token for this deployment (an MCP client's) doesn't,
        // and the tenant says who holds it. Only the token's signature, issuer, audience and expiry
        // vouch for that answer, so it is asked of the tenant, never read off the token's own claims.
        let for_resource = audiences_of(&claims)
            .iter()
            .any(|a| self.resources.contains(a));
        if claims["email"].as_str().is_none_or(str::is_empty) && for_resource {
            // Auth0 issues third-party (dynamically registered) clients no OIDC scopes, so their tokens
            // can't call userinfo: the tenant's post-login Action stamps the email on them instead, under
            // the tenant's own signature. Tokens without the stamp ask the tenant.
            if claims[STAMPED_EMAIL]
                .as_str()
                .is_some_and(|e| !e.is_empty())
            {
                claims["email"] = claims[STAMPED_EMAIL].clone();
                claims["email_verified"] = claims[STAMPED_EMAIL_VERIFIED].clone();
            } else {
                let info = self.userinfo(token).await?;
                for k in ["email", "email_verified"] {
                    claims[k] = info[k].clone();
                }
            }
        }
        let org_id = claims["org_id"]
            .as_str()
            .filter(|o| !o.is_empty())
            .map(String::from);
        // The provider check lets an absent claim pass; here only an email said to be verified signs in as
        // that email. Except a password account (the tenant's database: `auth0|`) signing in to an
        // Organization, not the operators': it signs in marked unverified, and reaches only an org whose
        // admins approved that very account (the directory's `signin_approved`), so it can ask them to.
        let unverified = match says_verified(&claims) {
            true => None,
            false => {
                let sub = claims["sub"].as_str().unwrap_or_default();
                anyhow::ensure!(
                    sub.starts_with("auth0|")
                        && sub.len() > "auth0|".len()
                        && !for_resource
                        && org_id.is_some()
                        && org_id.as_deref() != self.operators.as_deref(),
                    "the token's email is not verified"
                );
                Some(sub.to_string())
            }
        };
        let user = match unverified {
            None => super::oidc::email_of(&claims)?,
            Some(_) => super::oidc::claimed_email(&claims)?,
        };
        let orgs: Vec<&String> = bound
            .iter()
            .filter(|(_, id)| Some(id) == org_id.as_ref())
            .map(|(org, _)| org)
            .collect();
        let orgs = match orgs.as_slice() {
            [one] => [(*one).clone()].into(),
            _ => Default::default(),
        };
        let operator = org_id.is_some() && org_id.as_deref() == self.operators.as_deref();
        // The operators' Organization signs in to no org through its binding, even one bound to it past the server's
        // check (another replica's settings, the catalog owner's CLI): an operator is every org's admin instead,
        // without being its member ([`crate::people::directory::Directory::access`]).
        let orgs = if operator { Default::default() } else { orgs };
        // The tenant vouches for the email itself only through the connections the platform runs: its own
        // database, passwordless email and the social providers. An Organization's enterprise connection
        // (SAML, OIDC, Okta, Azure AD) is the customer's, and asserts whatever email it likes: it signs its
        // people in to its org, and vouches for no one beyond it (no own memory, `?scope=mine`).
        let platform = claims["sub"].as_str().is_some_and(|s| {
            PLATFORM_CONNECTIONS
                .iter()
                .any(|c| s.split_once('|').is_some_and(|(k, _)| k == *c))
        });
        // A token naming no Organization (an MCP client's access token: the client asks the tenant for
        // none; the CLI's ID token: `memstore join` signs in first and asks the directory which orgs are
        // theirs). When the tenant itself vouches for the email, its holder is the directory's member
        // wherever it lists them, as one signed in through the server's own provider is. An enterprise
        // connection's holder stays bound to the Organization the token names (the CLI's `--sso`), like
        // any other Auth0 sign-in: such a connection asserts whatever email it likes.
        let by_directory = org_id.is_none() && platform;
        // A super admin's email is the tenant's own to vouch for: one of its connections, verified. An
        // Organization's enterprise connection asserts whatever email it likes, so it never makes one.
        let super_admin = platform && unverified.is_none() && listed_super_admin(&user);
        Ok(Caller {
            aliases: vec![user.clone()],
            user,
            person: true,
            email_verified: platform && unverified.is_none(),
            orgs: if by_directory { None } else { Some(orgs) },
            auth0: !by_directory,
            auth0_org: org_id,
            mfa: passed_mfa(&claims),
            operator,
            super_admin,
            unverified,
            ..Default::default()
        })
    }
}

/// A token's audiences, one or many.
fn audiences_of(claims: &serde_json::Value) -> Vec<String> {
    match &claims["aud"] {
        serde_json::Value::String(a) => vec![a.clone()],
        serde_json::Value::Array(a) => a
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        _ => vec![],
    }
}

/// The Auth0 connections whose emails the platform's tenant vouches for, by the strategy a user id (`sub`)
/// begins with: its database (`auth0|`), passwordless email, and social providers that verify the address.
/// The claims the tenant's post-login Action stamps on an access token for this deployment: the
/// holder's email and whether the tenant verified it (third-party clients get no OIDC scopes).
const STAMPED_EMAIL: &str = "https://memstore/email";
/// The tenant's post-login Action stamps this (`true`) on a sign-in that passed a second factor, on its ID and
/// access tokens and on those a refresh issues: Auth0 names `mfa` in `amr` only on the ID token of the sign-in
/// itself, never on an access token or a refreshed ID token.
const STAMPED_MFA: &str = "https://memstore/mfa";

/// Whether a token from the tenant says its sign-in passed a second factor: `amr` names `mfa` (what Auth0 sets),
/// or the tenant's Action stamped [`STAMPED_MFA`]. Read only from a token whose signature checked out.
fn passed_mfa(claims: &serde_json::Value) -> bool {
    claims["amr"]
        .as_array()
        .is_some_and(|a| a.iter().any(|m| m == "mfa"))
        || claims[STAMPED_MFA] == serde_json::Value::Bool(true)
}
const STAMPED_EMAIL_VERIFIED: &str = "https://memstore/email_verified";

const PLATFORM_CONNECTIONS: [&str; 6] = [
    "auth0",
    "email",
    "google-oauth2",
    "github",
    "windowslive",
    "apple",
];

/// What is known of an org's provider: its keys, or that reading them failed (and when).
enum Issuer {
    Ready(Arc<OidcConfig>),
    Failed(std::time::Instant),
}

/// A provider that couldn't be read isn't asked again for this long: tokens naming it can't make the
/// server fetch on every request.
const ISSUER_RETRY: std::time::Duration = std::time::Duration::from_secs(60);

/// How often a keys file is looked at for changes, unless [`TokenAuth::reload_every`] says otherwise.
pub const KEYS_FILE_POLL: std::time::Duration = std::time::Duration::from_secs(2);

/// A keys file the server reads again when it changes.
struct KeysFile {
    path: std::path::PathBuf,
    every: std::time::Duration,
    /// sha256 of its contents as last read, and the error they gave (none: they took effect).
    seen: std::sync::Mutex<([u8; 32], Option<String>)>,
}

/// A keys file's rows, checked: every sha256 64 hex characters, no id twice.
fn parse_keys(json: &str) -> Result<Vec<ApiKeyRow>> {
    let mut keys: Vec<ApiKeyRow> = serde_json::from_str(json).context("AMPUP_MEMORY_API_KEYS")?;
    for k in keys.iter_mut().filter(|k| k.user.is_empty()) {
        if let Some(p) = &k.platform {
            k.user = crate::people::tenants::service_user(p);
        }
    }
    let mut seen = HashSet::new();
    for k in &keys {
        anyhow::ensure!(!k.user.is_empty(), "api key {}: missing field `user`", k.id);
        anyhow::ensure!(
            k.sha256.len() == 64 && k.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
            "api key {}: sha256 must be 64 hex chars",
            k.id
        );
        anyhow::ensure!(seen.insert(&k.id), "duplicate api key id {}", k.id);
        anyhow::ensure!(
            !(k.admin && k.provisioner),
            "api key {}: a key is an admin key or a provisioner key, not both",
            k.id
        );
        if let Some(p) = &k.platform {
            anyhow::ensure!(
                crate::people::tenants::valid_platform(p),
                "api key {}: platform {p:?} is lower-case letters, digits and _, at most 24 characters",
                k.id
            );
            anyhow::ensure!(
                !k.admin && !k.provisioner,
                "api key {}: a platform key is neither an admin nor a provisioner key",
                k.id
            );
        }
    }
    Ok(keys)
}

/// API keys and signed tokens: how a caller proves who they are.
pub struct TokenAuth {
    /// The keys file's rows as last read: swapped whole when the file changes ([`Self::reload_keys_file`]).
    keys: std::sync::RwLock<Arc<Vec<ApiKeyRow>>>,
    /// Where they were read from, if a file: read again when it changes.
    keys_file: Option<KeysFile>,
    jwt: Option<JwtConfig>,
    oidc: Option<OidcConfig>,
    auth0: Option<Auth0>,
    /// Orgs' own providers, by issuer, discovered when their first token arrives.
    org_issuers: std::sync::Mutex<HashMap<String, Issuer>>,
    /// Orgs' providers may be on this machine, over http too (a provider running locally, in tests).
    /// Never on the private network, link-local (the cloud's metadata service) and the like.
    local_issuers: bool,
    /// Hosts on the customer's network the operator lets orgs' providers be on
    /// (`AMPUP_MEMORY_PRIVATE_ISSUER_HOSTS`): never anything an org admin sets.
    private_issuers: Option<Arc<super::fetch::PrivateIssuers>>,
    /// How the keys file reads ([`Self::reload_keys_file`]), for the server's `/metrics`: this one's alone.
    keys_file_metrics: crate::metrics::KeysFileMetrics,
}

pub use memstore_client::KEY_PREFIX;

impl TokenAuth {
    pub fn new(keys_json: Option<&str>, jwt: Option<JwtConfig>) -> Result<Self> {
        let keys = match keys_json {
            Some(j) => parse_keys(j)?,
            None => vec![],
        };
        Ok(TokenAuth {
            keys: std::sync::RwLock::new(Arc::new(keys)),
            keys_file: None,
            jwt,
            oidc: None,
            auth0: None,
            org_issuers: Default::default(),
            local_issuers: false,
            private_issuers: None,
            keys_file_metrics: Default::default(),
        })
    }

    /// [`Self::new`] with the keys read from the keys file at `path` (`AMPUP_MEMORY_API_KEYS`), which the server
    /// reads again whenever it changes ([`Self::reload_keys_file`]): a key taken out of the file stops working
    /// within the poll interval ([`KEYS_FILE_POLL`], [`Self::reload_every`]), on every server reading it, with no restart.
    pub fn from_keys_file(path: &std::path::Path, jwt: Option<JwtConfig>) -> Result<Self> {
        let text = std::fs::read(path)
            .with_context(|| format!("AMPUP_MEMORY_API_KEYS {}", path.display()))?;
        let keys = parse_keys(std::str::from_utf8(&text).context("AMPUP_MEMORY_API_KEYS")?)?;
        let mut auth = Self::new(None, jwt)?;
        *auth.keys.write().unwrap() = Arc::new(keys);
        auth.keys_file = Some(KeysFile {
            path: path.to_path_buf(),
            every: KEYS_FILE_POLL,
            seen: std::sync::Mutex::new((sha2::Sha256::digest(&text).into(), None)),
        });
        Ok(auth)
    }

    /// How often the keys file is looked at for changes ([`KEYS_FILE_POLL`] unless set).
    pub fn reload_every(mut self, every: std::time::Duration) -> Self {
        if let Some(f) = &mut self.keys_file {
            f.every = every;
        }
        self
    }

    /// Its keys file's metrics (`memstore_keys_file_failing`, `memstore_keys_file_reloads_total`), for the server
    /// reading it to serve: at 0 while it has none.
    pub fn keys_file_metrics(&self) -> &crate::metrics::KeysFileMetrics {
        &self.keys_file_metrics
    }

    /// The keys file and how often it is looked at, if the keys came from one.
    pub fn keys_file(&self) -> Option<(&std::path::Path, std::time::Duration)> {
        self.keys_file.as_ref().map(|f| (f.path.as_path(), f.every))
    }

    /// Read the keys file again: if it changed and parses, its keys replace the ones held, all at once (a
    /// request sees the old set or the new one, never a mix), so a key taken out of it stops working. If
    /// it can't be read or doesn't parse, the keys held stay (a half-written file never locks everyone
    /// out), `memstore_keys_file_failing` is 1 until it reads again, and the error is returned (the same
    /// error once: `Ok(None)` after that). `Ok(Some((keys, admin keys)))`: the new set took effect;
    /// `Ok(None)`: nothing changed.
    pub fn reload_keys_file(&self) -> Result<Option<(usize, usize)>> {
        let Some(f) = &self.keys_file else {
            return Ok(None);
        };
        let read = std::fs::read(&f.path)
            .with_context(|| format!("AMPUP_MEMORY_API_KEYS {}", f.path.display()))
            .map(|text| {
                let digest: [u8; 32] = sha2::Sha256::digest(&text).into();
                (digest, text)
            });
        let mut seen = f.seen.lock().unwrap();
        let failed = |seen: &mut ([u8; 32], Option<String>), e: anyhow::Error| {
            self.keys_file_metrics.failing.set(1);
            let said = format!("{e:#}");
            let again = seen.1.as_deref() == Some(said.as_str());
            seen.1 = Some(said);
            match again {
                true => Ok(None),
                false => Err(e.context("the keys file (the keys last read are kept)")),
            }
        };
        let (digest, text) = match read {
            Ok(r) => r,
            Err(e) => return failed(&mut seen, e),
        };
        if digest == seen.0 && seen.1.is_none() {
            return Ok(None);
        }
        let keys = match std::str::from_utf8(&text)
            .context("AMPUP_MEMORY_API_KEYS is not UTF-8")
            .and_then(parse_keys)
        {
            Ok(k) => k,
            Err(e) => {
                seen.0 = digest;
                return failed(&mut seen, e);
            }
        };
        let counts = (keys.len(), keys.iter().filter(|k| k.admin).count());
        *self.keys.write().unwrap() = Arc::new(keys);
        *seen = (digest, None);
        self.keys_file_metrics.failing.set(0);
        self.keys_file_metrics.reloads.inc();
        Ok(Some(counts))
    }

    /// The keys file's rows as held now.
    fn file_keys(&self) -> Arc<Vec<ApiKeyRow>> {
        self.keys.read().unwrap().clone()
    }

    /// Every key the keys file holds now, as the caller each proves (its sha256 lower-case): what a server
    /// reports and imports of them (`memstore serve`'s file-key retirement), never the key itself.
    pub fn file_key_callers(&self) -> Vec<KeyCaller> {
        self.file_keys()
            .iter()
            .map(|k| KeyCaller {
                id: k.id.clone(),
                user: k.user.clone(),
                groups: k.groups.clone(),
                admin: k.admin,
                provisioner: k.provisioner,
                platform: k.platform.clone(),
                sha256: k.sha256.to_ascii_lowercase(),
            })
            .collect()
    }

    /// sha256 (hex, lower-case) of every key the keys file holds now.
    pub fn file_key_hashes(&self) -> std::collections::BTreeSet<String> {
        self.file_keys()
            .iter()
            .map(|k| k.sha256.to_ascii_lowercase())
            .collect()
    }

    /// Also accept people's ID tokens from an identity provider.
    pub fn with_oidc(mut self, oidc: OidcConfig) -> Self {
        self.oidc = Some(oidc);
        self
    }

    /// Also accept ID tokens from the platform's Auth0 tenant, each for the org its Auth0 Organization is
    /// bound to. Set after the server's provider and the JWT key. The tenant is never the server's own
    /// provider: a token from it for the server's client would be bound to no Organization, so one
    /// Organization's connection (which says what the email is) could sign people in to every org. The
    /// app JWT may share its issuer, never one of its client ids.
    pub fn with_auth0(mut self, auth0: Auth0) -> Result<Self> {
        let iss = auth0.issuer();
        let ids = auth0.client_ids();
        if let Some(o) = &self.oidc
            && o.issuer == iss
        {
            anyhow::bail!(
                "AMPUP_MEMORY_OIDC_ISSUER is the Auth0 tenant ({iss}): the tenant signs people in through AMPUP_MEMORY_AUTH0_ISSUER only, bound to their organization; give the server's own sign-in another issuer, or leave it unset"
            );
        }
        if let Some(j) = &self.jwt
            && j.opts.issuer.trim_end_matches('/') == iss
            && ids.contains(&j.opts.audience)
        {
            anyhow::bail!(
                "AMPUP_MEMORY_JWT_AUDIENCE {} of {iss} is one of AMPUP_MEMORY_AUTH0_CLIENT_IDS",
                j.opts.audience
            );
        }
        self.auth0 = Some(auth0);
        Ok(self)
    }

    /// The platform's Auth0 tenant, if its tokens are taken.
    pub fn auth0(&self) -> Option<&Auth0> {
        self.auth0.as_ref()
    }

    /// Whether `token` is the Auth0 tenant's to check: from its issuer, and issued to one of its clients
    /// (or to anyone, if no other source takes that issuer's tokens). Such a token is checked by it alone,
    /// never by the server's provider or an org's.
    pub fn is_auth0(&self, token: &str) -> bool {
        let Some(a) = &self.auth0 else {
            return false;
        };
        if token_issuer(token).as_deref() != Some(a.issuer()) {
            return false;
        }
        let shared = self
            .jwt
            .as_ref()
            .is_some_and(|j| j.opts.issuer.trim_end_matches('/') == a.issuer());
        !shared || a.names_client(token)
    }

    /// Let orgs connect providers on this machine (`AMPUP_MEMORY_ALLOW_LOCAL_ISSUERS`), over http too: for a
    /// provider run locally. Otherwise an org's provider and its keys must be https on a public address.
    pub fn allow_local_issuers(mut self) -> Self {
        self.local_issuers = true;
        self
    }

    /// Let orgs' providers be on the hosts the operator listed in the customer's own network, which may resolve
    /// to private addresses (https still; link-local and the metadata service never): see
    /// [`super::fetch::PrivateIssuers`].
    pub fn allow_private_issuers(mut self, private: super::fetch::PrivateIssuers) -> Self {
        self.private_issuers = (!private.is_empty()).then(|| Arc::new(private));
        self
    }

    /// An org admin names the provider, and the server fetches from it: vetted (see [`super::fetch`]), as
    /// `org`'s provider (a private host listed for other orgs alone is refused it).
    fn org_fetch(&self, org: &str) -> FetchPolicy {
        FetchPolicy::Vetted {
            allow_loopback: self.local_issuers,
            private: self.private_issuers.clone(),
            org: Some(org.to_string()),
        }
    }

    /// Whether any caller could authenticate.
    pub fn has_credentials(&self) -> bool {
        !self.file_keys().is_empty()
            || self.jwt.is_some()
            || self.oidc.is_some()
            || self.auth0.is_some()
    }

    /// The identity provider people sign in with, if any.
    pub fn oidc(&self) -> Option<&OidcConfig> {
        self.oidc.as_ref()
    }

    /// How many API keys there are, and how many of them are deployment keys (admin or provisioner), which read
    /// no scope of their own.
    pub fn key_counts(&self) -> (usize, usize) {
        let keys = self.file_keys();
        (
            keys.len(),
            keys.iter()
                .filter(|k| k.admin || k.provisioner || k.platform.is_some())
                .count(),
        )
    }

    /// Whether a bearer is one this source takes: an API key, or a JWT from its JWT or OIDC issuer. Used to
    /// tell its tokens from a platform's (Google's) when both are accepted.
    pub fn issues(&self, token: &str) -> bool {
        if token.starts_with(KEY_PREFIX) || self.is_auth0(token) {
            return true;
        }
        match token_issuer(token) {
            Some(iss) => {
                self.oidc.as_ref().is_some_and(|o| o.issuer == iss)
                    || self
                        .jwt
                        .as_ref()
                        .is_some_and(|j| j.opts.issuer.trim_end_matches('/') == iss)
            }
            None => false,
        }
    }

    pub fn jwt(&self) -> Option<&JwtConfig> {
        self.jwt.as_ref()
    }

    /// A key's caller, if `token` is one of ours.
    pub fn key_caller(&self, token: &str) -> Option<KeyCaller> {
        self.file_key(&hex(&sha2::Sha256::digest(token.as_bytes())))
    }

    /// The file key whose sha256 (hex) is `digest`, if this server holds one.
    pub fn file_key(&self, digest: &str) -> Option<KeyCaller> {
        let digest = digest.to_ascii_lowercase();
        // Every key is compared, in constant time, so timing doesn't say how close a guess was.
        let mut found = None;
        for k in self.file_keys().iter() {
            if constant_eq(k.sha256.to_ascii_lowercase().as_bytes(), digest.as_bytes()) {
                found = Some(KeyCaller {
                    id: k.id.clone(),
                    user: k.user.clone(),
                    groups: k.groups.clone(),
                    admin: k.admin,
                    provisioner: k.provisioner,
                    platform: k.platform.clone(),
                    sha256: digest.clone(),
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
                provisioner: k.provisioner,
                platform: k.platform,
                ..Default::default()
            });
        }
        let jwt = self
            .jwt
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("signed tokens aren't accepted here"))?;
        jwt.verify(token).await
    }

    /// Whether checking `token` needs the directory: an Auth0 tenant's token (which org its Organization
    /// is bound to), or one that may be an org's own provider's, a JWT from an issuer neither this
    /// server's provider nor the app's tokens use.
    pub fn wants_org_providers(&self, token: &str) -> bool {
        if token.starts_with(KEY_PREFIX) {
            return false;
        }
        if self.is_auth0(token) {
            return true;
        }
        match token_issuer(token) {
            Some(iss) => {
                !self.oidc.as_ref().is_some_and(|o| o.issuer == iss)
                    && !self
                        .jwt
                        .as_ref()
                        .is_some_and(|j| j.opts.issuer.trim_end_matches('/') == iss)
            }
            None => false,
        }
    }

    /// [`Self::authenticate`], also accepting ID tokens from this server's identity provider, from orgs'
    /// own (`providers`) and from the platform's Auth0 tenant (`auth0_orgs`: each org bound to an Auth0
    /// Organization, with that Organization's id). People hold no groups of their own: what they may read
    /// comes from the scope they select. One signed in through an org's provider, or through Auth0, is
    /// bound to that org.
    pub async fn authenticate_any(
        &self,
        token: &str,
        providers: &[OrgProvider],
        auth0_orgs: &[(String, String)],
    ) -> Result<Caller> {
        if token.starts_with(KEY_PREFIX) {
            return self.authenticate(token).await;
        }
        if let Some(a) = &self.auth0
            && self.is_auth0(token)
        {
            return a.caller(token, auth0_orgs).await;
        }
        let iss = token_issuer(token).unwrap_or_default();
        // The Auth0 tenant is the platform's: an org's provider naming it (connected before the tenant
        // was configured) vouches for no one.
        let mine: Vec<&OrgProvider> = providers
            .iter()
            .filter(|p| p.issuer.trim_end_matches('/') == iss)
            .filter(|_| self.auth0.as_ref().is_none_or(|a| a.issuer() != iss))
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
            return self.authenticate(token).await;
        }
        // Read and checked as each org's provider: an org whose read is refused (a private host listed for other
        // orgs alone, for the document or the keys) vouches for no one, even when another org's read of the same
        // issuer worked. Each org's keys are read, and read again, under its own permission.
        let mut orgs: Vec<&str> = mine.iter().map(|p| p.org.as_str()).collect();
        orgs.dedup();
        let mut verified = None;
        let mut vouching: Vec<&str> = vec![];
        let mut failed = None;
        for org in orgs {
            if vouching.contains(&org) {
                continue;
            }
            let audiences: Vec<String> = mine
                .iter()
                .filter(|p| p.org == org)
                .flat_map(|p| p.client_ids.iter().cloned())
                .collect();
            let checked = match self.org_issuer(&iss, org).await {
                Ok(config) => config.verify_for(token, &audiences).await,
                Err(e) => Err(e),
            };
            match checked {
                Ok(v) => {
                    verified.get_or_insert(v);
                    vouching.push(org);
                }
                Err(e) => failed = Some(e),
            }
        }
        let Some((user, claims)) = verified else {
            return Err(failed.unwrap_or_else(|| anyhow::anyhow!("{iss} couldn't be read")));
        };
        let mine: Vec<&OrgProvider> = mine
            .into_iter()
            .filter(|p| vouching.contains(&p.org.as_str()))
            .collect();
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

    /// An org provider's keys, read once per org and issuer: as that org's provider, which a private host listed for
    /// other orgs alone refuses ([`Self::org_fetch`]).
    async fn org_issuer(&self, issuer: &str, org: &str) -> Result<Arc<OidcConfig>> {
        let cached = issuer_key(org, issuer);
        match self.org_issuers.lock().unwrap().get(&cached) {
            Some(Issuer::Ready(c)) => return Ok(c.clone()),
            Some(Issuer::Failed(at)) if at.elapsed() < ISSUER_RETRY => {
                anyhow::bail!("{issuer} couldn't be read lately")
            }
            _ => {}
        }
        // Read without holding the lock: one slow provider doesn't hold up the others.
        let read = OidcConfig::discover_issuer(issuer, vec![], self.org_fetch(org))
            .await
            .map(Arc::new);
        let entry = match &read {
            Ok(c) => Issuer::Ready(c.clone()),
            Err(_) => Issuer::Failed(std::time::Instant::now()),
        };
        self.org_issuers.lock().unwrap().insert(cached, entry);
        read
    }

    /// Check that an org's provider can be used: its discovery document and keys are readable. What
    /// went wrong is logged; the error says only [`super::fetch::UNREADABLE`].
    pub async fn check_issuer(&self, issuer: &str, org: &str) -> Result<()> {
        let c = OidcConfig::discover_issuer(issuer, vec![], self.org_fetch(org)).await?;
        c.read_keys().await?;
        self.org_issuers
            .lock()
            .unwrap()
            .insert(issuer_key(org, &c.issuer), Issuer::Ready(Arc::new(c)));
        Ok(())
    }
}

/// [`TokenAuth::org_issuers`]' key: an issuer as one org's provider reads it.
fn issuer_key(org: &str, issuer: &str) -> String {
    format!("{org}\n{issuer}")
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The people the server makes super admins (`AMPUP_MEMORY_SUPER_ADMINS`, comma-separated emails): the platform's own
/// engineers, for debugging. Signed in as themselves through the platform's Auth0 tenant (one of its own connections,
/// the email verified), each is an admin of every org and reads all of the memory of an org they select, what its
/// people keep to themselves too, while staying the member they are where they are one (their teams, their own
/// memory). Never a key made from that sign-in. Empty by default.
pub fn listed_super_admin(email: &str) -> bool {
    static LISTED: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
        super_admins_in(&std::env::var("AMPUP_MEMORY_SUPER_ADMINS").unwrap_or_default())
    });
    let email = email.trim().to_ascii_lowercase();
    !email.is_empty() && LISTED.contains(&email)
}

/// The emails a `AMPUP_MEMORY_SUPER_ADMINS` value lists, lowercased.
fn super_admins_in(v: &str) -> Vec<String> {
    v.split(',')
        .map(|e| e.trim().to_ascii_lowercase())
        .filter(|e| e.contains('@'))
        .collect()
}
