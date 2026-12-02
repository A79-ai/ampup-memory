//! The pages a browser sees: the pairing code while the person approves on their Mac, a message (no window open, a
//! bad request, finished), and a refusal with a link back to the app. No scripts, nothing loaded from anywhere, never
//! framed or cached.

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

use super::check::{Url, html};
use super::store::Pending;

const STYLE: &str = "body{font:16px/1.5 -apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif;margin:0;\
background:#f6f6f4;color:#1d1d1b}main{max-width:34rem;margin:8vh auto;padding:0 16px}h1{font-size:1.4rem;\
margin:0 0 1rem}.code{font:700 2.6rem/1.2 ui-monospace,SFMono-Regular,Menlo,monospace;letter-spacing:.3em;\
background:#fff;border:1px solid #d8d8d2;border-radius:10px;padding:1rem;text-align:center;margin:1.2rem 0}\
.meta{color:#5b5b55;font-size:.92rem}a.back{display:inline-block;margin-top:.4rem;padding:.5rem .9rem;\
border:1px solid #d8d8d2;border-radius:8px;background:#fff;color:inherit;text-decoration:none}.warn{background:#fff6e0;border:1px solid #e8cf8a;border-radius:8px;\
padding:.6rem .8rem;font-size:.92rem}code{font-family:ui-monospace,Menlo,monospace;font-size:.92em}\
@media (prefers-color-scheme:dark){body{background:#161615;color:#ececea}.code{background:#222220;\
border-color:#3a3a37}.meta{color:#a6a6a0}a.back{background:#222220;border-color:#3a3a37}.warn{background:#2c2614;border-color:#6b5a26}}";

fn respond(status: StatusCode, title: &str, body: &str, refresh: Option<&str>) -> Response {
    let refresh = refresh
        .map(|u| format!(r#"<meta http-equiv="refresh" content="2;url={}">"#, html(u)))
        .unwrap_or_default();
    let page = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" \
         content=\"width=device-width,initial-scale=1\"><meta name=\"referrer\" content=\"no-referrer\">{refresh}\
         <title>{}</title><style>{STYLE}</style></head><body><main>{body}</main></body></html>",
        html(title)
    );
    let mut r = (status, page).into_response();
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
        ),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    r
}

/// A page that says something and offers nothing to do.
pub fn message(status: StatusCode, title: &str, text: &str) -> Response {
    respond(
        status,
        title,
        &format!("<h1>{}</h1><p>{}</p>", html(title), html(text)),
        None,
    )
}

/// A refused authorization request, with a link back to the app's redirect URI that the person follows or not. The
/// browser is never sent there by itself: a request nobody approved must not turn this server into a redirector
/// for whatever URI an app registered (RFC 9700 §4.11.2). `to` is the full redirect (error, state, iss); the page
/// shows where it leads.
pub fn refused(why: &str, to: &str) -> Response {
    let host = Url::parse(to).map(|u| u.authority()).unwrap_or_default();
    let body = format!(
        "<h1>The app's request was refused</h1><p>{}</p>\
         <p class=\"meta\">If you started this from an app, you can go back to it and tell it so. The link leads to \
         <code>{}</code>.</p><p><a class=\"back\" href=\"{}\" rel=\"noreferrer\">Return to {}</a></p>",
        html(why),
        html(&host),
        html(to),
        html(&host),
    );
    respond(StatusCode::BAD_REQUEST, "Request refused", &body, None)
}

/// The pairing page: the code to type into `connect` on the Mac, who is asking, and where the browser goes after.
/// It reloads itself every two seconds (`wait`) until the request is approved or refused.
pub fn pending(p: &Pending, wait: &str) -> Response {
    let client = match Url::parse(&p.client_id) {
        Some(u) if p.client_id.starts_with("https://") => {
            format!("identified by <code>{}</code>", html(&u.authority()))
        }
        _ => "registered with this server just now".to_string(),
    };
    let back = Url::parse(&p.redirect_uri)
        .map(|u| u.authority())
        .unwrap_or_default();
    let loopback = Url::parse(&p.redirect_uri).is_some_and(|u| u.is_loopback());
    let warn = if loopback {
        "<p class=\"warn\">This app returns to a program on the device you're using now (<code>localhost</code>), \
         not to a website. Approve only if you started this from an app on this device.</p>"
    } else {
        ""
    };
    let code = format!("{} {}", &p.code[..3], &p.code[3..]);
    let body = format!(
        "<h1>Connect {name} to your memory</h1>\
         <p>On your Mac, in the terminal running <code>ampup-memory connect</code>, type this code:</p>\
         <div class=\"code\" aria-label=\"pairing code\">{code}</div>\
         <p class=\"meta\">{name} is {client}. After you approve, this page returns you to <code>{back}</code>. \
         It can read your memory, not change it.</p>{warn}\
         <p class=\"meta\">Didn't start this? Do nothing: it expires in ten minutes.</p>",
        name = html(&p.client_name),
        code = html(&code),
        client = client,
        back = html(&back),
    );
    respond(StatusCode::OK, "Connect to your memory", &body, Some(wait))
}
