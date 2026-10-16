//! A deployment's identity with its control plane.
//!
//! Enrollment: our operator mints a one-time token for a new deployment (`memstore control-plane
//! enroll`); the customer's install runs `memstore deployment enroll <url> <token>`, which makes an
//! Ed25519 key here, sends only its public half, and gets the deployment's id back. The private key
//! never leaves the customer's account, and the control plane holds nothing that can act as the
//! deployment or reach into it: every connection is the deployment's, outbound.
//!
//! Every later request is signed: method, path, a timestamp and the body's sha256, so a captured
//! request can't be replayed outside a few minutes or with another body. `rotate` swaps the key
//! (signed with the old one); the control plane can revoke a deployment, after which its signatures
//! are refused.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use ed25519_dalek::{Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::telemetry::DeploymentId;

/// The headers a signed request carries.
pub const ID_HEADER: &str = "x-memstore-deployment";
pub const TS_HEADER: &str = "x-memstore-timestamp";
pub const SIG_HEADER: &str = "x-memstore-signature";

/// How far a signed request's timestamp may be from the receiver's clock.
pub const SKEW_SECS: i64 = 300;

/// What a deployment keeps: where its control plane is, its id, and its private key.
#[derive(Serialize, Deserialize)]
pub struct Credential {
    pub control_plane: String,
    pub deployment: DeploymentId,
    /// The Ed25519 private key, base64.
    secret_key: String,
}

impl Credential {
    /// `MEMSTORE_DEPLOYMENT_CREDENTIAL`, else `~/.memstore/deployment.json`.
    pub fn default_path() -> PathBuf {
        if let Ok(p) = std::env::var("MEMSTORE_DEPLOYMENT_CREDENTIAL") {
            return p.into();
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        Path::new(&home).join(".memstore").join("deployment.json")
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("deployment credential {}", path.display()))?;
        let c: Credential = serde_json::from_str(&text)
            .with_context(|| format!("deployment credential {}", path.display()))?;
        c.key()?;
        Ok(c)
    }

    /// Written readable by its owner only, through a temporary file so a crash leaves the old one.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("tmp");
        {
            use std::io::Write;
            let mut f = open_private(&tmp)?;
            f.write_all(serde_json::to_string_pretty(self)?.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    fn key(&self) -> Result<SigningKey> {
        let bytes: [u8; 32] = B64
            .decode(&self.secret_key)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("a deployment key is 32 bytes"))?;
        Ok(SigningKey::from_bytes(&bytes))
    }

    /// The headers that sign a request: `method` and `path` as sent, `body` as sent.
    pub fn sign(
        &self,
        method: &str,
        path: &str,
        body: &[u8],
    ) -> Result<Vec<(&'static str, String)>> {
        let ts = chrono::Utc::now().timestamp();
        let sig = self
            .key()?
            .sign(signed_text(method, path, ts, body).as_bytes());
        Ok(vec![
            (ID_HEADER, String::from(self.deployment.clone())),
            (TS_HEADER, ts.to_string()),
            (SIG_HEADER, B64.encode(sig.to_bytes())),
        ])
    }

    /// A signed request to the control plane: its status and JSON answer.
    pub async fn call(
        &self,
        method: &str,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<(u16, serde_json::Value)> {
        let bytes = serde_json::to_vec(body)?;
        let url = format!("{}{path}", self.control_plane.trim_end_matches('/'));
        let mut req = reqwest::Client::new()
            .request(method.parse()?, &url)
            .header("content-type", "application/json")
            .body(bytes.clone());
        for (k, v) in self.sign(method, path, &bytes)? {
            req = req.header(k, v);
        }
        let resp = req.send().await.with_context(|| url.clone())?;
        let status = resp.status().as_u16();
        Ok((status, resp.json().await.unwrap_or_default()))
    }
}

fn open_private(path: &Path) -> Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    Ok(o.open(path)?)
}

/// What a signature covers.
fn signed_text(method: &str, path: &str, ts: i64, body: &[u8]) -> String {
    format!("{method}\n{path}\n{ts}\n{}", hex(&Sha256::digest(body)))
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A fresh key pair: the private half to keep, the public half (base64) to send.
pub fn new_key() -> (String, String) {
    let k = SigningKey::generate(&mut rand::rngs::OsRng);
    (
        B64.encode(k.to_bytes()),
        B64.encode(k.verifying_key().to_bytes()),
    )
}

/// A base64 public key, checked.
pub fn public_key(b64: &str) -> Result<VerifyingKey> {
    let bytes: [u8; 32] = B64
        .decode(b64)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("a public key is 32 bytes"))?;
    Ok(VerifyingKey::from_bytes(&bytes)?)
}

/// Check a signed request's signature with `key` (base64), at `now` (unix seconds).
pub fn verify(
    key: &str,
    method: &str,
    path: &str,
    ts: &str,
    sig: &str,
    body: &[u8],
    now: i64,
) -> Result<()> {
    let ts: i64 = ts.parse().context("timestamp")?;
    anyhow::ensure!(
        (now - ts).abs() <= SKEW_SECS,
        "timestamp outside {SKEW_SECS}s"
    );
    let sig: [u8; 64] = B64
        .decode(sig)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("a signature is 64 bytes"))?;
    public_key(key)?
        .verify(
            signed_text(method, path, ts, body).as_bytes(),
            &ed25519_dalek::Signature::from_bytes(&sig),
        )
        .map_err(|_| anyhow::anyhow!("bad signature"))
}

/// `memstore deployment enroll`: trade a one-time token for an id, keeping the new private key in `out`.
pub async fn enroll(control_plane: &str, token: &str, out: &Path) -> Result<Credential> {
    anyhow::ensure!(
        !out.exists(),
        "{} exists: this install is enrolled already (remove it to enroll again)",
        out.display()
    );
    let (secret, public) = new_key();
    let url = format!("{}/v1/enroll", control_plane.trim_end_matches('/'));
    let resp = reqwest::Client::new()
        .post(&url)
        .json(&serde_json::json!({"token": token, "public_key": public}))
        .send()
        .await
        .with_context(|| url.clone())?;
    let status = resp.status();
    let body: serde_json::Value = resp.json().await.unwrap_or_default();
    anyhow::ensure!(
        status.is_success(),
        "enroll refused ({status}): {}",
        body["error"]
    );
    let id = body["deployment"]
        .as_str()
        .context("no deployment in the answer")?;
    let c = Credential {
        control_plane: control_plane.trim_end_matches('/').into(),
        deployment: DeploymentId::try_from(id.to_string())?,
        secret_key: secret,
    };
    c.save(out)?;
    Ok(c)
}

/// `memstore deployment rotate`: a new key, registered with a request the old one signs.
pub async fn rotate(path: &Path) -> Result<()> {
    let mut c = Credential::load(path)?;
    let (secret, public) = new_key();
    let (status, body) = c
        .call(
            "POST",
            "/v1/rotate",
            &serde_json::json!({"public_key": public}),
        )
        .await?;
    anyhow::ensure!(
        status == 200,
        "rotate refused ({status}): {}",
        body["error"]
    );
    c.secret_key = secret;
    c.save(path)
}
