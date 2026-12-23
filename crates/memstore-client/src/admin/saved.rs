//! Advice and traces as a page: `--html FILE` writes one file, `--web` serves the same file to this machine's browser.
//!
//! The page is the Studio's own (`clients/studio/src/saved.tsx`), built whole into one file and embedded in the
//! server, which gives it empty at [`PAGE`]: it is always the build that reads that server's answers. What is read
//! here with the admin key goes in its slot, so the file needs no server, key or network, and changes nothing.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use clap::Args;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

use super::{Exit, Server, call, op};

/// The empty page, on the server.
pub(super) const PAGE: &str = "/studio/saved.html";
/// Where the data goes in it.
const SLOT: &str = r#"<script type="application/json" id="saved">null</script>"#;

#[derive(Args, Default)]
pub struct Page {
    /// Save it as one HTML file to read in any browser, with no server (- prints the page)
    #[arg(long, value_name = "FILE")]
    html: Option<PathBuf>,
    /// Open the same page in this machine's browser, served on 127.0.0.1 until Ctrl-C
    #[arg(long, conflicts_with = "html")]
    web: bool,
    /// The port --web serves on (default: any free one)
    #[arg(long, requires = "web")]
    port: Option<u16>,
}

impl Page {
    pub(super) fn asked(&self) -> bool {
        self.html.is_some() || self.web
    }

    /// Writes or serves the page with `data` in it.
    pub(super) async fn give(&self, s: &Server, mut data: Value) -> Result<(), Exit> {
        data["at"] = json!(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_micros() as u64)
        );
        let page = match call(s, PAGE, &Value::Null).await {
            Ok(Value::String(p)) if p.contains(SLOT) => p,
            Ok(_) | Err(Exit(4, _)) => {
                return Err(Exit(
                    1,
                    "this server has no page to save into: it is older than --html, or was built without the Studio".into(),
                ));
            }
            Err(e) => return Err(e),
        };
        let page = fill(&page, &data);
        match &self.html {
            Some(f) if f.as_os_str() == "-" => std::io::stdout()
                .write_all(page.as_bytes())
                .context("write the page")?,
            Some(f) => {
                write(f, &page).with_context(|| format!("write {}", f.display()))?;
                eprintln!("Saved {}", f.display());
            }
            None => serve(page, self.port.unwrap_or(0)).await?,
        }
        Ok(())
    }
}

/// The page with `data` in its slot. What is saved is other people's text, so no `<` of it is left to end the
/// script it sits in or begin a comment.
fn fill(page: &str, data: &Value) -> String {
    let json = data.to_string().replace('<', "\\u003c");
    page.replacen(
        SLOT,
        &format!(r#"<script type="application/json" id="saved">{json}</script>"#),
        1,
    )
}

/// Writes the file for its owner alone: it holds what people asked their agents.
fn write(path: &Path, page: &str) -> std::io::Result<()> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(path)?;
    // One already there keeps the mode it had: it is this page's now.
    #[cfg(unix)]
    if f.metadata()?.is_file() {
        f.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    }
    f.write_all(page.as_bytes())
}

/// Serves the page on this machine alone until Ctrl-C, at an address no one can guess: another account here reaches
/// the port too.
async fn serve(page: String, port: u16) -> Result<(), Exit> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .with_context(|| format!("listen on 127.0.0.1:{port}"))?;
    let port = listener
        .local_addr()
        .context("read the port it listens on")?
        .port();
    let path = format!("/{}", uuid::Uuid::new_v4().simple());
    let url = format!("http://127.0.0.1:{port}{path}");
    println!("{url}\nCtrl-C stops it.");
    crate::client::open_browser(&url);
    let page = std::sync::Arc::new(page);
    loop {
        let conn = tokio::select! {
            c = listener.accept() => c,
            _ = tokio::signal::ctrl_c() => return Ok(()),
        };
        let Ok((conn, _)) = conn else { continue };
        let (page, path) = (page.clone(), path.clone());
        tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(60), answer(conn, &path, &page)).await;
        });
    }
}

/// One request answered: the page at its address, nothing anywhere else.
async fn answer(mut conn: tokio::net::TcpStream, path: &str, page: &str) -> std::io::Result<()> {
    use tokio::io::AsyncReadExt as _;
    let mut head = tokio::io::BufReader::new(&mut conn).take(16 * 1024);
    let mut first = String::new();
    head.read_line(&mut first).await?;
    let mut line = String::new();
    while head.read_line(&mut line).await? > 2 {
        line.clear();
    }
    let (status, body) = match first.strip_prefix("GET ").and_then(|r| r.split(' ').next()) {
        Some(p) if p == path => ("200 OK", page),
        _ => ("404 Not Found", ""),
    };
    conn.write_all(
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .as_bytes(),
    )
    .await?;
    conn.write_all(body.as_bytes()).await?;
    conn.shutdown().await
}

/// `/browse {op: "lessons"}` as the Advice page reads it, every page of it, over `days` (all of them, none).
async fn lessons(s: &Server, key: Option<&Value>, days: Option<u32>) -> Result<Value, Exit> {
    let mut body = json!({"as_usage": true, "limit": 200});
    if let Some(d) = days {
        body["days"] = json!(d);
    }
    if let Some(k) = key {
        body["key"] = k.clone();
    }
    let mut all = op(s, "browse", "lessons", body.clone()).await?;
    while let Some(next) = all["next"].as_str().map(String::from) {
        body["after"] = json!(next);
        let more = op(s, "browse", "lessons", body.clone()).await?;
        all["next"] = match more["next"] == next.as_str() {
            true => Value::Null,
            false => more["next"].clone(),
        };
        if let (Some(had), Some(new)) = (all["lessons"].as_array_mut(), more["lessons"].as_array())
        {
            had.extend(new.iter().cloned());
        }
    }
    Ok(all)
}

/// The notes over `days`, and over the 30 days a note's activity is drawn for.
async fn windows(s: &Server, key: Option<&Value>, days: Option<u32>) -> Result<Value, Exit> {
    let mut by = Map::new();
    let name = days.map_or("all".to_string(), |d| d.to_string());
    by.insert(name, lessons(s, key, days).await?);
    if days != Some(30) {
        by.insert("30".into(), lessons(s, key, Some(30)).await?);
    }
    Ok(Value::Object(by))
}

pub(super) async fn advice_list(s: &Server, days: Option<u32>) -> Result<Value, Exit> {
    Ok(json!({"page": "advice", "days": days, "lessons": windows(s, None, days).await?}))
}

/// One note, with the text of each of its versions.
pub(super) async fn advice_note(s: &Server, note: &Value) -> Result<Value, Exit> {
    let (category, situation) = (&note["category"], &note["situation"]);
    let whose = if note["space"] == "mine" {
        "mine"
    } else {
        "team"
    };
    let name = format!(
        "{}/{}",
        category.as_str().unwrap_or_default(),
        situation.as_str().unwrap_or_default()
    );
    let mut data = json!({
        "page": "advice",
        "days": null,
        "one": name,
        "lessons": windows(s, Some(&note["key"]), None).await?,
    });
    // One the server names no versions of is shown without that tab.
    let path = json!({"path": ["advice", whose, category, situation]});
    if let Ok(v) = op(s, "browse", "ls", path).await {
        for id in v["history"].as_array().into_iter().flatten() {
            let id = id["episode_id"].as_str().unwrap_or_default();
            if let Ok(e) = op(s, "browse", "episode", json!({"id": id})).await {
                data["episodes"][id] = e;
            }
        }
        data["versions"][&name] = v;
    }
    Ok(data)
}

/// Reads session `id` into `into`, and the other sessions of its conversation: its page shows them as one.
async fn conversation(s: &Server, id: &str, into: &mut Map<String, Value>) -> Result<(), Exit> {
    let mut wanted = vec![id.to_string()];
    while let Some(next) = wanted.pop() {
        if into.contains_key(&next) {
            continue;
        }
        let v = match op(s, "admin", "conversation", json!({"id": next})).await {
            Ok(v) => v,
            Err(e) if next == id => return Err(e),
            // A part that can't be read is said on the page, beside those that can.
            Err(_) => continue,
        };
        for p in v["thread_sessions"].as_array().into_iter().flatten() {
            wanted.extend(p["id"].as_str().map(String::from));
        }
        into.insert(next, v);
    }
    Ok(())
}

/// A session's full transcript, every page of it as one; none where the server keeps none.
async fn transcript(s: &Server, id: &str) -> Result<Option<Value>, Exit> {
    let mut whole: Option<Value> = None;
    let mut from = 0;
    loop {
        let v = op(
            s,
            "admin",
            "conversation",
            json!({"id": id, "full": true, "from": from}),
        )
        .await?;
        let page = &v["full_transcript"];
        if page.is_null() {
            return Ok(whole);
        }
        let w = match whole.take() {
            None => page.clone(),
            Some(mut w) => {
                w["text"] = json!(format!(
                    "{}\n\n{}",
                    w["text"].as_str().unwrap_or_default(),
                    page["text"].as_str().unwrap_or_default()
                ));
                w
            }
        };
        let w = whole.insert(w);
        w["next_from"] = Value::Null;
        match page["next_from"].as_u64() {
            Some(n) if n > from => from = n,
            _ => return Ok(whole),
        }
    }
}

pub(super) async fn session(s: &Server, id: &str) -> Result<Value, Exit> {
    let mut sessions = Map::new();
    conversation(s, id, &mut sessions).await?;
    let mut data = json!({"page": "traces", "days": null, "one": id, "sessions": sessions});
    if let Some(t) = transcript(s, id).await? {
        data["transcripts"][id] = t;
    }
    Ok(data)
}

/// A model-call trace's three reads, as its page makes them: its links and feedback are left out where refused.
async fn model(s: &Server, id: &str) -> Result<Value, Exit> {
    let trace = op(s, "browse", "otel_trace", json!({"trace_id": id})).await?;
    let links = json!({"trace_id": id, "linked_from": true, "spans": false});
    Ok(json!({
        "trace": trace,
        "links": op(s, "browse", "otel_trace", links).await.ok(),
        "feedback": op(s, "browse", "otel_feedback", json!({"trace_id": id})).await.ok(),
    }))
}

pub(super) async fn model_trace(s: &Server, id: &str) -> Result<Value, Exit> {
    let mut data = json!({"page": "traces", "days": null, "one": format!("otel:{id}")});
    data["model"][id] = model(s, id).await?;
    Ok(data)
}

/// The traces listed (whether each is a model-call trace, and its row as the server answered it), each with what its
/// own page shows. Their full transcripts are left out: `traces show` saves one's.
pub(super) async fn trace_list(
    s: &Server,
    rows: Vec<(bool, Value)>,
    days: u32,
    cut: bool,
) -> Result<Value, Exit> {
    let (mut sessions, mut models) = (Map::new(), Map::new());
    let mut listed = json!({"sessions": [], "model": []});
    let of = rows.len();
    for (n, (is_model, row)) in rows.into_iter().enumerate() {
        if n > 0 && n % 25 == 0 {
            eprintln!("Read {n} of {of} traces");
        }
        let id = row[if is_model { "trace_id" } else { "id" }]
            .as_str()
            .unwrap_or_default();
        // One gone since it was listed stays a row, and its page says so.
        match is_model {
            true => {
                if let Some(v) = skip_gone(model(s, id).await)? {
                    models.insert(id.into(), v);
                }
            }
            false => {
                skip_gone(conversation(s, id, &mut sessions).await)?;
            }
        }
        let kind = if is_model { "model" } else { "sessions" };
        if let Some(l) = listed[kind].as_array_mut() {
            l.push(row);
        }
    }
    Ok(
        json!({"page": "traces", "days": days, "rows": listed, "cut": cut, "sessions": sessions, "model": models}),
    )
}

/// What was read, or none where the server refused that one item; a server that can't be reached ends the command.
fn skip_gone<T>(r: Result<T, Exit>) -> Result<Option<T>, Exit> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.0 == 5 => Err(e),
        Err(_) => Ok(None),
    }
}
