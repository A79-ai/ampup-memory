//! Joining an org by asking: a person signed in through an identity provider, whom the directory doesn't
//! hold in the org they want (`memstore join`, the plugin's `/memstore:login`), asks to join it (`/admin`
//! op `request_join`: [`crate::people::directory::Change::RequestJoin`]). The request is recorded in the
//! directory (`pending`, granting nothing), and each admin of the org is emailed ([`crate::mail`]) a link
//! that approves it: the person becomes a member, as `memstore invite` makes them. `memstore requests`
//! lists what waits; `memstore invite` and `memstore decline` answer from a terminal.
//!
//! The link is a token this server sealed under its `MEMSTORE_SECRET_KEY`: the org, the person, the admin
//! it was sent to and when it expires ([`APPROVE_DAYS`]). It opens a page that asks before anything changes
//! (a GET changes nothing); the page's POST approves, as that admin, through the directory's own checks:
//! an admin removed since, or a request answered since, approves nothing. Without a secret key, or a
//! public URL, the mail names the commands instead.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Context, Result};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use serde::{Deserialize, Serialize};

use super::State;
use crate::mail;
use crate::people::directory::{
    Actor, Change, Directory, Role, SignIn, SyncMember, apply, user_id,
};

/// How long an approval link works.
pub const APPROVE_DAYS: i64 = 7;
/// The path the link opens, under the server's public URL.
pub(super) const APPROVE_PATH: &str = "/join/approve";
const CONTEXT: &str = "join-approve";

/// What an approval link carries.
#[derive(Serialize, Deserialize)]
struct Approval {
    org: String,
    user: String,
    /// The admin the link was mailed to: the approval is theirs.
    admin: String,
    /// When the person asked (the directory's `pending` time): the link answers that request, not a later one.
    at: i64,
    /// Seconds since the epoch.
    exp: i64,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// A sealed token as a URL carries it (base64's `+/=` would need escaping).
fn to_url(sealed: &str) -> String {
    sealed
        .trim_start_matches("sealed:")
        .replace('+', "-")
        .replace('/', "_")
        .trim_end_matches('=')
        .to_string()
}

fn from_url(t: &str) -> String {
    let mut s = t.replace('-', "+").replace('_', "/");
    while !s.len().is_multiple_of(4) {
        s.push('=');
    }
    format!("sealed:{s}")
}

/// The link that lets `admin` approve `user` joining `org`, if this server can make one.
fn approve_link(state: &State, org: &str, user: &str, at: i64, admin: &str) -> Option<String> {
    let key = state.secret_key.as_ref()?;
    let base = std::env::var("MEMSTORE_PUBLIC_URL")
        .ok()
        .filter(|u| !u.trim().is_empty())?;
    let a = Approval {
        org: org.to_string(),
        user: user.to_string(),
        admin: admin.to_string(),
        at,
        exp: now() + APPROVE_DAYS * 86_400,
    };
    let sealed = key.seal(CONTEXT, &serde_json::to_string(&a).ok()?);
    Some(format!(
        "{}{APPROVE_PATH}?t={}",
        base.trim_end_matches('/'),
        to_url(&sealed)
    ))
}

/// What a link says, if it is one this server made and it hasn't expired.
fn open_link(state: &State, t: &str) -> Result<Approval> {
    let key = state
        .secret_key
        .as_ref()
        .context("this server has no MEMSTORE_SECRET_KEY: it made no approval links")?;
    let plain = key.unseal(CONTEXT, &from_url(t))?;
    let a: Approval = serde_json::from_str(&plain)?;
    anyhow::ensure!(a.exp > now(), "expired");
    Ok(a)
}

/// What a link that doesn't open is told: the same whatever the reason (the log has it).
const BAD_LINK: &str = "<p>This link doesn't work: it isn't one this server made, or it has expired (a link works for 7 days). Ask the person to request again, or approve from a terminal: <code>memstore requests</code>, then <code>memstore invite</code>.</p>";

/// Tell `org`'s admins that `user` asked to join: one mail each, with a link that is that admin's to
/// use. Runs in the background after the request is recorded; a failure is logged, and the request stays
/// (`memstore requests --org {org}`).
pub(super) async fn notify(state: Arc<State>, org: String, user: String) {
    let store = state.store.read().unwrap().clone();
    let dir = match Directory::load(&store).await {
        Ok(d) => d,
        Err(e) => {
            eprintln!(
                "join request: {user} asked to join {org}, but the directory can't be read to tell its admins: {e:#}"
            );
            return;
        }
    };
    let Some(at) = dir
        .orgs
        .get(&org)
        .and_then(|o| o.pending.get(&user).copied())
    else {
        eprintln!(
            "join request: {user} asked to join {org}, and was answered before its admins were told"
        );
        return;
    };
    // Its admins with an email, less anyone disabled (`user.disable`): no link goes to someone locked out.
    let admins: Vec<String> = dir
        .orgs
        .get(&org)
        .map(|o| {
            o.members
                .iter()
                .filter(|(u, r)| **r == Role::Admin && u.contains('@'))
                .map(|(u, _)| u.clone())
                .filter(|u| {
                    !dir.disabled
                        .get(&crate::auth::acl::disabled_id(u))
                        .copied()
                        .unwrap_or(false)
                        && !state.closures.any_disabled(std::slice::from_ref(u))
                })
                .collect()
        })
        .unwrap_or_default();
    let how = format!(
        "memstore invite --org {org} --email {user} (or memstore decline --org {org} --email {user})"
    );
    if admins.is_empty() {
        eprintln!(
            "join request: {user} asked to join {org}, which has no admin with an email address to tell: {how}"
        );
        return;
    }
    let Some(mailer) = mail::from_env() else {
        eprintln!(
            "join request: {user} asked to join {org}; no mail is configured (MEMSTORE_MAIL_FROM with RESEND_API_KEY or MAILERSEND_API_KEY), so its admins ({}) weren't emailed: {how}",
            admins.join(", ")
        );
        return;
    };
    let server = std::env::var("MEMSTORE_PUBLIC_URL").unwrap_or_else(|_| "memstore".into());
    let subject = format!("{user} asked to join {org} on memstore");
    for admin in admins {
        let link = approve_link(&state, &org, &user, at, &admin);
        let text = match &link {
            Some(l) => format!(
                "{user} asked to join {org} on memstore ({server}).\n\nApprove (they become a member, and sign in with /memstore:login or memstore join):\n{l}\n\nOr from a terminal, signed in as an admin of {org}:\n  {how}\n\nThe link works for {APPROVE_DAYS} days, for this request only, and only for you. Approve people you know."
            ),
            None => format!(
                "{user} asked to join {org} on memstore ({server}).\n\nFrom a terminal, signed in as an admin of {org}:\n  {how}\n\nApprove people you know."
            ),
        };
        let html = match &link {
            Some(l) => format!(
                "<p><b>{}</b> asked to join <b>{}</b> on memstore ({}).</p><p><a href=\"{}\">Approve: let {} join {}</a></p><p>Or from a terminal, signed in as an admin of {}:</p><pre>{}</pre><p>The link works for {APPROVE_DAYS} days, for this request only, and only for you. Approve people you know.</p>",
                mail::esc(&user),
                mail::esc(&org),
                mail::esc(&server),
                mail::esc(l),
                mail::esc(&user),
                mail::esc(&org),
                mail::esc(&org),
                mail::esc(&how)
            ),
            None => format!(
                "<p><b>{}</b> asked to join <b>{}</b> on memstore ({}).</p><p>From a terminal, signed in as an admin of {}:</p><pre>{}</pre><p>Approve people you know.</p>",
                mail::esc(&user),
                mail::esc(&org),
                mail::esc(&server),
                mail::esc(&org),
                mail::esc(&how)
            ),
        };
        match mailer.send(&admin, &subject, &text, &html).await {
            Ok(()) => eprintln!(
                "join request: {user} asked to join {org}; told {admin} by {}",
                mailer.provider()
            ),
            Err(e) => eprintln!(
                "join request: {user} asked to join {org}; mail to {admin} failed: {e:#} ({how})"
            ),
        }
    }
}

/// `GET` or `POST /join/approve`: the page that asks, or the approval.
///
/// Boxed before the caller sees it: a debug build reserves a temporary's room in the caller's poll frame
/// even for a future it boxes at once, and the server's request frames sit at what a test thread's stack
/// takes (`advice_never_blocks_agents` overflowed on CI with the future inline).
pub(super) fn route(
    state: Arc<State>,
    req: hyper::Request<hyper::body::Incoming>,
    query: String,
) -> Pin<Box<dyn Future<Output = hyper::Response<Full<Bytes>>> + Send>> {
    Box::pin(serve(state, req, query))
}

async fn serve(
    state: Arc<State>,
    req: hyper::Request<hyper::body::Incoming>,
    query: String,
) -> hyper::Response<Full<Bytes>> {
    let html = |s: Shown| {
        hyper::Response::builder()
            .status(s.status)
            .header("content-type", "text/html; charset=utf-8")
            .header("cache-control", "no-store")
            .body(Full::new(Bytes::from(s.html)))
            .unwrap()
    };
    match *req.method() {
        hyper::Method::GET => html(ask(&state, token_in(&query).as_deref())),
        hyper::Method::POST => {
            // The token is a few hundred bytes; the route is reached before any sign-in.
            let form = http_body_util::Limited::new(req.into_body(), 4 << 10)
                .collect()
                .await
                .map(|b| String::from_utf8_lossy(&b.to_bytes()).into_owned())
                .unwrap_or_default();
            html(approve(&state, token_in(&form).as_deref()).await)
        }
        _ => hyper::Response::builder()
            .status(405)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(
                serde_json::json!({"error": "GET or POST"}).to_string(),
            )))
            .unwrap(),
    }
}

/// A page: the server's own, plain, with no script.
fn page(title: &str, body: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{}</title><style>body{{font:16px/1.5 system-ui,sans-serif;max-width:40rem;margin:4rem auto;padding:0 1rem;color:#111}}button{{font:inherit;padding:.5rem 1rem;border-radius:.4rem;border:1px solid #333;background:#fff;cursor:pointer}}code{{background:#f3f3f3;padding:.1rem .3rem}}</style></head><body>{}</body></html>",
        mail::esc(title),
        body
    )
}

/// The reply to a link: the page (`GET`, the question) or the outcome (`POST`, the approval).
pub(super) struct Shown {
    pub(super) status: u16,
    pub(super) html: String,
}

fn shown(status: u16, title: &str, body: &str) -> Shown {
    Shown {
        status,
        html: page(title, body),
    }
}

/// The token in a link's query or a form's body (`t=…`).
pub(super) fn token_in(query_or_form: &str) -> Option<String> {
    query_or_form
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == "t")
        .map(|(_, v)| v.to_string())
        .filter(|v| {
            !v.is_empty()
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

/// `GET /join/approve?t=…`: what the link would do, and a button that does it. Nothing changes here.
pub(super) fn ask(state: &State, token: Option<&str>) -> Shown {
    let Some(t) = token else {
        return shown(400, "memstore", "<p>This isn't an approval link.</p>");
    };
    match open_link(state, t) {
        Ok(a) => shown(
            200,
            "Approve joining memstore",
            &format!(
                "<p><b>{}</b> asked to join <b>{}</b> on memstore.</p><p>Approving makes them a member: they read and write {}'s memory as its members do. Approve people you know.</p><form method=\"post\" action=\"{APPROVE_PATH}\"><input type=\"hidden\" name=\"t\" value=\"{}\"><button type=\"submit\">Approve, as {}</button></form><p>To turn them away instead, from a terminal: <code>memstore decline --org {} --email {}</code>.</p>",
                mail::esc(&a.user),
                mail::esc(&a.org),
                mail::esc(&a.org),
                mail::esc(t),
                mail::esc(&a.admin),
                mail::esc(&a.org),
                mail::esc(&a.user)
            ),
        ),
        Err(e) => {
            eprintln!("join request: an approval link didn't open: {e:#}");
            shown(400, "memstore", BAD_LINK)
        }
    }
}

/// `POST /join/approve` (`t=…`): approve, as the admin the link was sent to, through the directory's checks.
pub(super) async fn approve(state: &State, token: Option<&str>) -> Shown {
    let Some(t) = token else {
        return shown(400, "memstore", "<p>This isn't an approval link.</p>");
    };
    let a = match open_link(state, t) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("join request: an approval link didn't open: {e:#}");
            return shown(400, "memstore", BAD_LINK);
        }
    };
    // A link mailed to an admin disabled since (`user.disable`, which a bearer sign-in would meet at
    // authentication): locked out here too.
    if state.closures.any_disabled(std::slice::from_ref(&a.admin)) {
        eprintln!(
            "join request: approval of {} in {} refused: {} is disabled",
            a.user, a.org, a.admin
        );
        return shown(
            403,
            "memstore",
            "<p>Not approved: this account is disabled.</p>",
        );
    }
    let store = state.store.read().unwrap().clone();
    // Answered since (invited, or turned away, or asked again after that): the link is spent. Read fresh,
    // not from this server's cache: a decline a moment ago counts.
    let fresh = Directory::fresh(&store).await.ok();
    // Disabled in the directory's own log too (this server's closures may lag another server's disable).
    if fresh.as_ref().is_some_and(|d| {
        d.disabled
            .get(&crate::auth::acl::disabled_id(&a.admin))
            .copied()
            .unwrap_or(false)
    }) {
        eprintln!(
            "join request: approval of {} in {} refused: {} is disabled",
            a.user, a.org, a.admin
        );
        return shown(
            403,
            "memstore",
            "<p>Not approved: this account is disabled.</p>",
        );
    }
    let waiting = fresh
        .as_ref()
        .and_then(|d| {
            d.orgs
                .get(&a.org)
                .map(|o| o.pending.get(&user_id(&a.user)) == Some(&a.at))
        })
        .unwrap_or(false);
    if !waiting {
        return shown(
            409,
            "memstore",
            &format!(
                "<p>This request was answered already: {} is a member of {}, or was turned away.</p>",
                mail::esc(&a.user),
                mail::esc(&a.org)
            ),
        );
    }
    let actor = Actor {
        user: a.admin.clone(),
        superuser: false,
        via: SignIn {
            person: true,
            verified_email: true,
            ..Default::default()
        },
        owner: false,
        vouched_keys: Default::default(),
    };
    let change = Change::Invite {
        org: a.org.clone(),
        members: vec![SyncMember {
            user: a.user.clone(),
            role: Role::Member,
            teams: vec![],
        }],
    };
    match apply(&store, &actor, &change).await {
        Ok(events) => {
            for e in &events {
                eprintln!(
                    "join request: {} approved by link: {}",
                    a.admin,
                    e.describe()
                );
            }
            *state.providers.lock().unwrap() = None;
            shown(
                200,
                "Approved",
                &format!(
                    "<p>Done: <b>{}</b> is a member of <b>{}</b>. They sign in with <code>/memstore:login</code> (or <code>memstore join</code>) and memory is on from their next session.</p>",
                    mail::esc(&a.user),
                    mail::esc(&a.org)
                ),
            )
        }
        Err(e) => {
            eprintln!(
                "join request: approval of {} in {} by {} refused: {e:#}",
                a.user, a.org, a.admin
            );
            shown(
                403,
                "memstore",
                &format!("<p>Not approved: {}.</p>", mail::esc(&format!("{e:#}"))),
            )
        }
    }
}
