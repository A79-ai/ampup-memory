//! Complete a browser sign-in for the Gateway plugin, when it has saved a session.
use super::{
    Config, Credentials, challenge, now, random, secure_url, sign_in_http, write_private_in,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::{File, Metadata};
use std::io::Write;
use std::path::{Path, PathBuf};
use tokio::time::{Duration, Instant, timeout_at};

const LIMIT: Duration = Duration::from_secs(5);
const SESSION: &str = "session.json";

#[derive(Default, Deserialize, Serialize)]
struct Session {
    url: String,
    client_id: String,
    identity: Option<String>,
    expires: u64,
    device_code: Option<String>,
    access_token: Option<String>,
    refresh_token: Option<String>,
    #[serde(flatten)]
    extra: serde_json::Map<String, Value>,
}

impl Credentials {
    /// Complete a saved browser sign-in. Only join has already checked membership.
    pub async fn login_gateway(&self, joined: Option<&str>) {
        let Some(signup) = &self.signup else { return };
        let message = match exchange(self, signup, joined).await {
            Ok(None) => return,
            Ok(Some(line)) => line,
            Err(_) => "Couldn't sign in to AmpUp Gateway. Run the sign-in again to retry.",
        };
        let _ = writeln!(std::io::stderr(), "{message}");
    }
}

fn check(m: &Metadata, directory: bool) -> Result<()> {
    ensure!(
        if directory { m.is_dir() } else { m.is_file() },
        "file type"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid takes no arguments and has no preconditions.
        let uid = unsafe { libc::geteuid() };
        ensure!(m.uid() == uid && m.mode() & 0o022 == 0, "owner");
        ensure!(directory || m.nlink() == 1, "shared file");
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(m.file_attributes() & 0x400 == 0, "reparse point");
    }
    Ok(())
}

fn open(path: &Path, lock: bool) -> Result<File> {
    let mut opts = File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    opts.read(true).write(lock).create(lock).truncate(false);
    let f = opts.open(path)?;
    check(&f.metadata()?, false)?;
    Ok(f)
}

async fn response(mut r: reqwest::Response) -> Result<Value> {
    ensure!(r.status().is_success(), "request refused");
    let mut body = Vec::new();
    while let Some(chunk) = r.chunk().await? {
        ensure!(body.len() + chunk.len() <= 65536, "oversized response");
        body.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&body)?)
}

fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("missing field")
}

/// How Gateway names a person: the S256 digest of this JSON pair.
fn identity(org: &str, user: &str) -> String {
    challenge(&json!([org, user.to_lowercase()]).to_string())
}

/// Whether `who` is `user` in an org this machine has used on `server`.
fn known(who: Option<&str>, user: &str, server: &str) -> bool {
    Config::load().is_ok_and(|config| {
        config
            .contexts
            .values()
            .filter(|c| c.get("server") == Some(server))
            .filter_map(|c| c.get("org"))
            .any(|o| who == Some(&identity(o, user)))
    })
}

fn sign_out_here(dir: &Path, url: String) -> Result<()> {
    let out = Session {
        url,
        ..Default::default()
    };
    write_private_in(dir, SESSION, &serde_json::to_string(&out)?)
}

pub(super) const STUCK: &str =
    "Couldn't sign out of AmpUp Gateway. To do it by hand, delete ~/.ampup/gateway/session.json.";

/// Memory sign-ins to `server` that are `gone` take the Gateway sign-in that came with them; whether there was one.
pub(super) async fn logout(server: &str, gone: &[Credentials]) -> Result<bool> {
    let server = server.split('#').next().unwrap_or_default();
    let Some((dir, _lock, session)) = saved(Instant::now() + LIMIT).await? else {
        return Ok(false);
    };
    let who = session.identity.as_deref();
    let ours = who.is_some()
        && gone
            .iter()
            .any(|c| c.gateway.as_deref() == who || known(who, &c.user, server));
    if ours {
        sign_out_here(&dir, session.url)?;
    }
    Ok(ours)
}

/// The Gateway plugin's saved session, with the lock its client also takes, if it has started here.
async fn saved(deadline: Instant) -> Result<Option<(PathBuf, File, Session)>> {
    let Some(home) = std::env::home_dir().filter(|p| p.is_absolute()) else {
        return Ok(None);
    };
    let base = home.join(".ampup");
    let dir = base.join("gateway");
    let path = dir.join(SESSION);
    for p in [&base, &dir, &path] {
        match p.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            m => check(&m?, p != &path)?,
        }
    }

    // The Gateway rotates refresh tokens under this same lock. Read only after acquiring
    // it, and poll instead of leaving a blocking task behind when the deadline passes.
    let lock = open(&dir.join("auth.lock"), true)?;
    let lock = timeout_at(deadline, super::lock_file(lock)).await??;
    let file = open(&path, false)?;
    ensure!(file.metadata()?.len() <= 65536, "session size");
    let session = serde_json::from_reader(std::io::BufReader::new(file))?;
    Ok(Some((dir, lock, session)))
}

async fn exchange(
    creds: &Credentials,
    signup: &reqwest::Url,
    joined: Option<&str>,
) -> Result<Option<&'static str>> {
    let deadline = Instant::now() + LIMIT;
    let Some((dir, _lock, mut session)) = saved(deadline).await? else {
        return Ok(None);
    };
    let url = session.url.clone();
    let gateway = secure_url(&url).context("gateway URL")?;
    ensure!(
        gateway.query().is_none() && gateway.fragment().is_none() && !url.ends_with('/'),
        "invalid session"
    );

    let bearer = creds.id_token.as_deref().context("missing ID token")?;
    ensure!(!bearer.is_empty(), "empty ID token");
    let server = creds.server.split('#').next().unwrap_or_default();
    let org = if let Some(org) = joined {
        org.to_owned()
    } else {
        let me = timeout_at(
            deadline,
            super::call_as(server, Some(creds), None, None, "GET", "/me", None, LIMIT),
        )
        .await??;
        if let Some(o) = creds.for_org.as_deref().or(creds.org()) {
            super::member_org(&me, o).context("not a member")?
        } else {
            let orgs = me["memberships"].as_object().context("memberships")?;
            match orgs.len() {
                0 => return Ok(None),
                1 => orgs.keys().next().unwrap().clone(),
                _ => {
                    return Ok(Some(
                        "To sign in to AmpUp Gateway, name one org with --org.",
                    ));
                }
            }
        }
    };

    // A later login may have won while we waited for Gateway. Never send its token.
    let current = || -> Result<bool> {
        Ok(Credentials::load_for(server, Some(&org))?
            .is_some_and(|c| c.server == creds.server && c.id_token == creds.id_token))
    };
    ensure!(current()?, "sign-in changed");
    let identity = identity(&org, &creds.user);
    let previous = session.identity.clone();
    let same = previous.as_ref() == Some(&identity);
    let verifier = random();
    let register = reqwest::Client::builder()
        .timeout(LIMIT)
        .build()?
        .post(format!("{url}/oauth/register"))
        .json(&json!({"client_name":"AmpUp Gateway"}));
    let http = sign_in_http(LIMIT)?;
    let result = async {
        let registration =
            timeout_at(deadline, async { response(register.send().await?).await }).await??;
        let client_id = field(&registration, "client_id")?;
        let mut proof =
            json!({"org":org, "client_id":client_id, "code_challenge":challenge(&verifier)});
        if let Some(name) = hostname::get()
            .ok()
            .and_then(|s| s.into_string().ok())
            .filter(|s| !s.is_empty() && s.len() <= 256)
        {
            proof["device_name"] = name.into();
        }
        let sign_in = http
            .post(signup.join("/gateway/sign-ins")?)
            .bearer_auth(bearer)
            .json(&proof);
        let reply = timeout_at(deadline, sign_in.send()).await??;
        if reply.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let grant = timeout_at(deadline, response(reply)).await??;
        ensure!(field(&grant, "gateway")? == url, "different gateway");
        // No Memory writer takes auth.lock. Keep a later login from overtaking this
        // one while spending the single-use code and saving the reply.
        let _memory = timeout_at(deadline, super::renewal_lock()).await??;
        ensure!(current()?, "sign-in changed");
        // The exchange gets its own request timeout and is never retried.
        let tokens = response(
            http.post(format!("{url}/oauth/token"))
                .form(&[
                    ("grant_type", "authorization_code"),
                    ("code", field(&grant, "code")?),
                    ("client_id", client_id),
                    ("code_verifier", &verifier),
                ])
                .send()
                .await?,
        )
        .await?;
        ensure!(
            field(&tokens, "identity")? == identity,
            "different identity"
        );
        let ttl = tokens["expires_in"]
            .as_u64()
            .filter(|n| *n > 0)
            .context("lifetime")?;
        if !same {
            session.extra.clear();
        }
        session.client_id = client_id.into();
        // Kept beside the sign-in it came from, so that ending that one ends this.
        let mut all = super::credential_file()?;
        if let Some(c) = all.get_mut(&creds.server) {
            c.gateway = Some(identity.clone());
            super::write_private("credentials.json", &serde_json::to_string_pretty(&all)?)?;
        }
        session.identity = Some(identity);
        session.expires = now().checked_add(ttl).context("expiry")?;
        session.device_code = None;
        session.access_token = Some(field(&tokens, "access_token")?.into());
        session.refresh_token = Some(field(&tokens, "refresh_token")?.into());
        write_private_in(&dir, SESSION, &serde_json::to_string(&session)?)?;
        Ok(Some("Signed in to AmpUp Gateway too."))
    }
    .await;
    // Whoever was signed in to Gateway before doesn't stay so under another person's memory. The same person
    // may move to an org without Gateway and keep it for the org that has it.
    let ended = match &result {
        Ok(Some(_)) => false,
        Ok(None) => previous.is_some() && !known(previous.as_deref(), &creds.user, server),
        Err(_) => !same,
    };
    if ended {
        sign_out_here(&dir, url)?;
    }
    result
}
