//! `ampup-memory-client admin`: a self-hosted server's administration without the console, signed in with the
//! server's admin key (`serve --local`'s first start writes it to `<data dir>/admin.key`) on its keyed port.
//!
//! Every command prints a table at a terminal and JSON with `--json`. Exit codes: 0 done, 1 refused or failed,
//! 2 bad usage, 3 the key is refused, 4 not found, 5 the server can't be reached.

use std::collections::BTreeMap;
use std::io::IsTerminal;

use anyhow::{Context, Result};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::client::{config_dir, write_private};
use crate::settings::{self, Row as _};

/// The admin's saved servers, beside the client's other config (mode 0600: it holds keys).
mod pages;
mod saved;

const FILE: &str = "admin.json";

#[derive(Subcommand)]
pub enum AdminCmd {
    /// Save a server and its admin key, checked against the server first
    Login {
        /// The server's keyed address, as the admin reaches it: https://<host>, or http://127.0.0.1:8090 on its machine
        #[arg(long)]
        url: String,
        /// Send the key over plain http to a host that isn't this machine (it travels unencrypted)
        #[arg(long)]
        allow_http: bool,
        /// A file holding the admin key: the data folder's admin.key, copied here (read once, not kept)
        #[arg(long, conflicts_with = "key_stdin")]
        key_file: Option<std::path::PathBuf>,
        /// Read the admin key from standard input
        #[arg(long)]
        key_stdin: bool,
        /// The name to save it under (default: default)
        #[arg(long, default_value = "default")]
        name: String,
    },
    /// Forget a saved server and its key
    Logout {
        #[arg(long, default_value = "default")]
        name: String,
    },
    /// The server: reachable, signed in as its admin, its keys and usage, and this client's version
    Status,
    /// Any /admin or /browse op, its JSON answer printed as it comes: `admin api browse facts '{"limit":5}'`
    Api {
        /// admin or browse
        area: String,
        /// The op: show, activity, facts, advice_usage, agent_sessions, otel_traces, list_conflicts, ...
        op: String,
        /// The op's other fields as a JSON object, or @file to read them from a file
        body: Option<String>,
    },
    /// The server's keys: list, create, revoke
    Keys {
        #[command(subcommand)]
        what: Option<KeysCmd>,
    },
    /// What the memory holds, what its sessions came to, and what waits for you
    Overview(pages::Overview),
    /// Add files or public pages to the memory
    Import(pages::Import),
    /// Search the memory as an agent does (no model is asked)
    Search(pages::Search),
    /// The advice the memory learned: list, show, edit, hold, release, ratify
    Advice {
        #[command(subcommand)]
        what: Option<pages::AdviceCmd>,
    },
    /// The skills agents load, how their sessions went, and revisions proposed: list, show, review, approve, undo
    Skills {
        #[command(subcommand)]
        what: Option<pages::SkillsCmd>,
    },
    /// What the memory knows: list, entities, show, add, retract
    Facts {
        #[command(subcommand)]
        what: Option<pages::FactsCmd>,
    },
    /// The source records it was given: list, show
    Episodes {
        #[command(subcommand)]
        what: Option<pages::EpisodesCmd>,
    },
    /// Agents' sessions and model-call traces: list, show, review
    Traces {
        #[command(subcommand)]
        what: Option<pages::TracesCmd>,
    },
    /// The agent sessions open right now
    Feed,
    /// What waits for a decision: conflicts, dream, proposals
    Review {
        #[command(subcommand)]
        what: Option<pages::ReviewCmd>,
    },
    /// Who you are, read by the models before they learn: show, edit, history, approve, reject
    Context {
        #[command(subcommand)]
        what: Option<pages::ContextCmd>,
    },
    /// The model each job uses: list, set, reset
    Models {
        #[command(subcommand)]
        what: Option<pages::ModelsCmd>,
    },
    /// The types of things facts are about, and what may be said of each
    Ontology,
    /// What agents are told about you at the start of a session (on a local server, every key's agents): show, set,
    /// add, forget
    About {
        #[command(subcommand)]
        what: Option<pages::AboutCmd>,
    },
    /// The server's settings: get, set, apply, diff, edit, keys
    Settings {
        #[command(subcommand)]
        what: Option<SettingsCmd>,
    },
    /// Forget what was learned from a source: `forget source <prefix>`
    Forget {
        #[command(subcommand)]
        what: ForgetCmd,
    },
}

#[derive(Subcommand)]
pub enum SettingsCmd {
    /// The settings the server has set (the rest are defaults): as JSON with --json
    Get,
    /// Set one or more: `settings set extract=true advice_holdout=0.1` (values are JSON, else text)
    Set {
        pairs: Vec<String>,
        /// Check and show the change without making it
        #[arg(long)]
        dry_run: bool,
    },
    /// Set what a JSON file says (an object, as `settings get --json` writes it); only what differs is sent. A setting
    /// left out of the file keeps its value: apply sets, it never unsets
    Apply {
        #[arg(short = 'f', long)]
        file: std::path::PathBuf,
        #[arg(long)]
        dry_run: bool,
    },
    /// What `apply -f FILE` would change
    Diff {
        #[arg(short = 'f', long)]
        file: std::path::PathBuf,
    },
    /// Open the settings in $EDITOR, then apply what changed
    Edit {
        #[arg(long)]
        yes: bool,
    },
    /// Every setting the server takes, with its type
    Keys,
}

#[derive(Subcommand)]
pub enum ForgetCmd {
    /// Everything learned from sources starting with PREFIX (`slack:acme:`, `doc:policy/`): never files added with
    /// `import` or agents' notes
    Source {
        prefix: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum KeysCmd {
    /// Every key: its role, when it was made and last used
    List,
    /// Make a key and print it once: reader, writer or admin
    Create {
        #[arg(long)]
        name: String,
        #[arg(long, default_value = "writer")]
        role: String,
    },
    /// Revoke a key: it stops working at once
    Revoke {
        name: String,
        /// Don't ask first
        #[arg(long)]
        yes: bool,
    },
}

/// Why a command failed, and the exit code it ends with.
struct Exit(i32, String);

impl From<anyhow::Error> for Exit {
    fn from(e: anyhow::Error) -> Self {
        Exit(1, format!("{e:#}"))
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    current: Option<String>,
    #[serde(default)]
    servers: BTreeMap<String, Server>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Server {
    url: String,
    key: String,
    /// Plain http to another machine, as `login --allow-http` said.
    #[serde(default)]
    allow_http: bool,
}

fn load() -> Result<Saved> {
    match std::fs::read(config_dir().join(FILE)) {
        Ok(b) => serde_json::from_slice(&b).context("read admin.json"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Saved::default()),
        Err(e) => Err(e).context("read admin.json"),
    }
}

fn save(s: &Saved) -> Result<()> {
    write_private(FILE, &serde_json::to_string_pretty(s)?)
}

/// The server to administer: AMPUP_MEMORY_ADMIN_URL with AMPUP_MEMORY_ADMIN_KEY, else the saved one.
fn server() -> Result<Server, Exit> {
    if let (Some(url), Some(key)) = (settings::ADMIN_URL.given(), settings::ADMIN_KEY.given()) {
        if let Some(wrong) = settings::ADMIN_ALLOW_HTTP.wrong() {
            return Err(Exit(2, wrong));
        }
        let allow = settings::ADMIN_ALLOW_HTTP.get();
        let url = check_url(&url, allow)?;
        return Ok(Server {
            url,
            key,
            allow_http: allow,
        });
    }
    let s = load()?;
    let name = s.current.clone().unwrap_or_else(|| "default".into());
    let saved = s.servers.get(&name).cloned().ok_or_else(|| {
        Exit(
            3,
            "not signed in as a server's admin: ampup-memory-client admin login --url http://127.0.0.1:8090 --key-file admin.key".into(),
        )
    })?;
    // admin.json may have been edited since login: the same rule holds.
    check_url(&saved.url, saved.allow_http)?;
    Ok(saved)
}

/// The admin key goes over https, or plain http to this machine alone, unless the admin says otherwise.
fn check_url(url: &str, allow_http: bool) -> Result<String, Exit> {
    let u = reqwest::Url::parse(url)
        .map_err(|e| Exit(2, format!("{url} isn't a server address: {e}")))?;
    let url = u.as_str().trim_end_matches('/').to_string();
    match u.scheme() {
        "https" => Ok(url),
        "http" if allow_http || crate::local::loopback(&url) => Ok(url),
        "http" => Err(Exit(
            2,
            format!(
                "{url} is plain http to another machine, so the admin key would travel unencrypted: use https, an ssh tunnel to 127.0.0.1, or --allow-http (AMPUP_MEMORY_ADMIN_ALLOW_HTTP=1)"
            ),
        )),
        other => Err(Exit(2, format!("{url}: {other} isn't http or https"))),
    }
}

/// Text from a server, safe to print on a terminal: control and bidi-override characters become spaces.
fn printable(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect()
}

async fn call(s: &Server, route: &str, body: &Value) -> Result<Value, Exit> {
    let url = format!("{}{route}", s.url.trim_end_matches('/'));
    let mut http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(120));
    // Plain http was allowed for this machine alone: no proxy carries it elsewhere.
    if crate::local::loopback(&s.url) {
        http = http.no_proxy();
    }
    let http = http.build().map_err(anyhow::Error::from)?;
    let req = match route {
        "/me" | saved::PAGE => http.get(&url),
        _ => http.post(&url).json(body),
    };
    let r = req
        .bearer_auth(&s.key)
        .send()
        .await
        .map_err(|e| Exit(5, format!("can't reach {}: {e}", s.url)))?;
    let status = r.status();
    let text = r.text().await.unwrap_or_default();
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::String(text));
    if status.is_success() {
        return Ok(v);
    }
    let msg = v["error"]
        .as_str()
        .map(String::from)
        .unwrap_or(v.to_string());
    let code = match status.as_u16() {
        401 | 403 => 3,
        404 => 4,
        400 => 2,
        _ => 1,
    };
    Err(Exit(code, format!("{route}: {status}: {msg}")))
}

async fn op(s: &Server, area: &str, op: &str, mut body: Value) -> Result<Value, Exit> {
    body["op"] = json!(op);
    call(s, &format!("/{area}"), &body).await
}

/// Runs an admin command: its exit code.
pub async fn run(cmd: AdminCmd, as_json: bool) -> i32 {
    match go(cmd, as_json).await {
        Ok(()) => 0,
        Err(Exit(code, msg)) => {
            eprintln!("ampup-memory-client admin: {}", printable(&msg));
            code
        }
    }
}

/// JSON is asked for, or nobody is reading: the output isn't a terminal.
fn is_json(asked: bool) -> bool {
    asked || !std::io::stdout().is_terminal()
}

async fn go(cmd: AdminCmd, as_json: bool) -> Result<(), Exit> {
    let out = |v: &Value, table: &dyn Fn(&Value)| {
        if is_json(as_json) {
            println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
        } else {
            table(v);
        }
    };
    match cmd {
        AdminCmd::Login {
            url,
            allow_http,
            key_file,
            key_stdin,
            name,
        } => {
            let key = match (key_file, key_stdin) {
                (Some(f), _) => {
                    std::fs::read_to_string(&f).with_context(|| format!("read {}", f.display()))?
                }
                (None, true) => {
                    let mut k = String::new();
                    std::io::Read::read_to_string(&mut std::io::stdin(), &mut k)
                        .context("read the key from standard input")?;
                    k
                }
                (None, false) => {
                    return Err(Exit(
                        2,
                        "give the admin key: --key-file FILE or --key-stdin".into(),
                    ));
                }
            };
            let url = check_url(&url, allow_http)?;
            let key = key.trim().to_string();
            if !key.starts_with(crate::KEY_PREFIX) {
                return Err(Exit(2, "that isn't an AmpUp Memory key (msk_…)".into()));
            }
            let s = Server {
                url,
                key,
                allow_http,
            };
            // A key the server takes for its admin: `show` is an admin's op alone.
            op(&s, "admin", "show", json!({})).await?;
            let mut saved = load()?;
            saved.servers.insert(name.clone(), s.clone());
            saved.current = Some(name.clone());
            save(&saved)?;
            eprintln!("Signed in to {} as its admin (saved as {name}).", s.url);
        }
        AdminCmd::Logout { name } => {
            let mut saved = load()?;
            if saved.servers.remove(&name).is_none() {
                return Err(Exit(4, format!("no saved server {name}")));
            }
            if saved.current.as_deref() == Some(name.as_str()) {
                saved.current = saved.servers.keys().next().cloned();
            }
            save(&saved)?;
            eprintln!("Forgot {name}.");
        }
        AdminCmd::Status => {
            let s = server()?;
            let me = call(&s, "/me", &json!({})).await?;
            let show = op(&s, "admin", "show", json!({})).await?;
            let v = json!({
                "server": s.url,
                "admin": true,
                "client_version": crate::naming::CLIENT_VERSION,
                "me": me,
                "keys": show["view"]["keys"].as_object().map_or(0, |k| k.len()),
                "usage": show["usage"],
            });
            out(&v, &|v| {
                println!(
                    "Server          {}",
                    v["server"].as_str().unwrap_or_default()
                );
                println!("Signed in as    admin");
                println!(
                    "Client version  {}",
                    v["client_version"].as_str().unwrap_or_default()
                );
                println!("Keys            {}", v["keys"]);
                println!("Episodes        {}", v["usage"]["episodes"]);
                println!(
                    "Model tokens    {} ({})",
                    v["usage"]["model_tokens"],
                    v["usage"]["month"].as_str().unwrap_or_default()
                );
            });
        }
        AdminCmd::Api { area, op: o, body } => {
            if !matches!(area.as_str(), "admin" | "browse") {
                return Err(Exit(2, "the area is admin or browse".into()));
            }
            let body = match body.as_deref() {
                None => json!({}),
                Some(b) => {
                    let text = match b.strip_prefix('@') {
                        Some(f) => {
                            std::fs::read_to_string(f).with_context(|| format!("read {f}"))?
                        }
                        None => b.to_string(),
                    };
                    let v: Value = serde_json::from_str(&text)
                        .map_err(|e| Exit(2, format!("the body isn't JSON: {e}")))?;
                    if !v.is_object() {
                        return Err(Exit(2, "the body is a JSON object".into()));
                    }
                    v
                }
            };
            let s = server()?;
            let v = op(&s, &area, &o, body).await?;
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        }
        AdminCmd::Keys { what } => {
            let s = server()?;
            match what.unwrap_or(KeysCmd::List) {
                KeysCmd::List => {
                    let show = op(&s, "admin", "show", json!({})).await?;
                    let rows: Vec<Value> = show["view"]["keys"]
                        .as_object()
                        .map(|m| {
                            m.iter()
                                .map(|(name, k)| {
                                    let mut r = k.clone();
                                    r["name"] = json!(name);
                                    r
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let v = Value::Array(rows);
                    out(&v, &|v| {
                        table(
                            v,
                            &["name", "role", "created_at", "last_used_at", "expires_at"],
                        )
                    });
                }
                KeysCmd::Create { name, role } => {
                    if !matches!(role.as_str(), "reader" | "writer" | "admin") {
                        return Err(Exit(2, "a key's role is reader, writer or admin".into()));
                    }
                    // 256 random bits, made here: the server keeps only its hash.
                    let key = format!(
                        "{}{}{}",
                        crate::KEY_PREFIX,
                        uuid::Uuid::new_v4().simple(),
                        uuid::Uuid::new_v4().simple()
                    );
                    op(
                        &s,
                        "admin",
                        "create_key",
                        json!({"name": name, "role": role, "key": key}),
                    )
                    .await?;
                    let v = json!({"name": name, "role": role, "key": key});
                    out(&v, &|_| {
                        eprintln!("Made {role} key {name}. It is shown this once:");
                        println!("{key}");
                    });
                }
                KeysCmd::Revoke { name, yes } => {
                    confirm(
                        yes,
                        &format!("Revoke key {name}? It stops working at once."),
                    )?;
                    op(&s, "admin", "revoke_key", json!({"name": name})).await?;
                    eprintln!("Revoked {name}.");
                }
            }
        }
        AdminCmd::Overview(o) => pages::overview(o, as_json).await?,
        AdminCmd::Import(i) => pages::import(i, as_json).await?,
        AdminCmd::Search(q) => pages::search(q, as_json).await?,
        AdminCmd::Advice { what } => pages::advice(what, as_json).await?,
        AdminCmd::Skills { what } => pages::skills(what, as_json).await?,
        AdminCmd::Facts { what } => pages::facts(what, as_json).await?,
        AdminCmd::Episodes { what } => pages::episodes(what, as_json).await?,
        AdminCmd::Traces { what } => pages::traces(what, as_json).await?,
        AdminCmd::Feed => pages::feed(as_json).await?,
        AdminCmd::Review { what } => pages::review(what, as_json).await?,
        AdminCmd::Context { what } => pages::context(what, as_json).await?,
        AdminCmd::Models { what } => pages::models(what, as_json).await?,
        AdminCmd::Ontology => pages::ontology(as_json).await?,
        AdminCmd::About { what } => pages::about(what, as_json).await?,
        AdminCmd::Settings { what } => settings(what.unwrap_or(SettingsCmd::Get), as_json).await?,
        AdminCmd::Forget {
            what:
                ForgetCmd::Source {
                    prefix,
                    dry_run,
                    yes,
                },
        } => {
            if !dry_run {
                confirm(
                    yes,
                    &format!(
                        "Forget everything learned from sources starting with {prefix:?}? This can't be undone."
                    ),
                )?;
            }
            let s = server()?;
            let v = op(
                &s,
                "admin",
                "forget_source",
                json!({"source_prefix": prefix, "dry_run": dry_run}),
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        }
    }
    Ok(())
}

/// Opens `text` in $VISUAL or $EDITOR (vi if neither) in a private file, and answers what was saved.
fn in_editor(name: &str, text: &str) -> Result<String, Exit> {
    let file = format!("{}.{name}", std::process::id());
    write_private(&file, text)?;
    let path = config_dir().join(&file);
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".into());
    let parts = shlex::split(&editor).unwrap_or_else(|| vec![editor.clone()]);
    let status = std::process::Command::new(&parts[0])
        .args(&parts[1..])
        .arg(&path)
        .status();
    let result = match status {
        Ok(st) if st.success() => std::fs::read_to_string(&path)
            .map_err(|e| Exit(1, format!("read {}: {e}", path.display()))),
        Ok(_) => Err(Exit(1, "the editor failed: nothing changed".into())),
        Err(e) => Err(Exit(1, format!("can't run {editor}: {e}"))),
    };
    let _ = std::fs::remove_file(&path);
    result
}

/// The settings the server has set: none set reads as an empty object.
async fn current_settings(s: &Server) -> Result<serde_json::Map<String, Value>, Exit> {
    let v = op(s, "admin", "show", json!({"fields": ["settings"]})).await?;
    let found = [&v["settings"], &v["view"]["settings"]]
        .into_iter()
        .find(|x| x.is_object())
        .cloned()
        .unwrap_or(json!({}));
    Ok(found
        .as_object()
        .map(|m| {
            m.iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default())
}

/// What differs between the settings now and those wanted: the keys to send, with their new values.
fn changed(
    now: &serde_json::Map<String, Value>,
    want: &serde_json::Map<String, Value>,
) -> serde_json::Map<String, Value> {
    want.iter()
        .filter(|(k, v)| now.get(*k) != Some(*v))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// The settings set now that a file leaves out: apply keeps them as they are.
fn print_kept(now: &serde_json::Map<String, Value>, want: &serde_json::Map<String, Value>) {
    for k in now.keys().filter(|k| !want.contains_key(*k)) {
        eprintln!(
            "{k}: kept as {} (left out of the file; apply never unsets)",
            now[k]
        );
    }
}

fn print_diff(now: &serde_json::Map<String, Value>, change: &serde_json::Map<String, Value>) {
    if change.is_empty() {
        println!("No change.");
    }
    for (k, v) in change {
        let was = now
            .get(k)
            .map_or("(default)".to_string(), |w| w.to_string());
        println!("{k}: {was} -> {v}");
    }
}

fn read_settings_file(path: &std::path::Path) -> Result<serde_json::Map<String, Value>, Exit> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(Exit(
            2,
            format!("{} is not a JSON object of settings", path.display()),
        )),
        Err(e) => Err(Exit(2, format!("{} is not JSON: {e}", path.display()))),
    }
}

/// Every setting the server takes, with its type: it lists them when asked to set none.
async fn setting_keys(s: &Server) -> Result<Vec<(String, String)>, Exit> {
    let msg = match send_settings(s, serde_json::Map::new(), true).await {
        Err(Exit(_, m)) => m,
        Ok(_) => return Err(Exit(1, "the server didn't list its settings".into())),
    };
    let Some(start) = msg.find("settings: {") else {
        return Err(Exit(1, msg));
    };
    let body = &msg[start + "settings: {".len()..];
    let (mut depth, mut cur, mut parts) = (0i32, String::new(), Vec::new());
    for c in body.chars() {
        match c {
            '{' | '[' => depth += 1,
            '}' | ']' if depth == 0 => break,
            '}' | ']' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    parts.push(cur);
    let mut out = Vec::new();
    for p in parts.iter().map(|p| p.trim()).filter(|p| !p.is_empty()) {
        let (names, ty) = p.split_once(':').unwrap_or((p, ""));
        // `"a" | "b": "<model>"` names several settings of one type.
        for n in names.split('|') {
            out.push((
                n.trim().trim_matches('"').to_string(),
                ty.trim().to_string(),
            ));
        }
    }
    Ok(out)
}

/// Refuses a setting the server doesn't take: it would drop it without a word.
async fn check_keys(s: &Server, change: &serde_json::Map<String, Value>) -> Result<(), Exit> {
    let known: Vec<String> = setting_keys(s).await?.into_iter().map(|(n, _)| n).collect();
    let unknown: Vec<&String> = change.keys().filter(|k| !known.contains(k)).collect();
    if !unknown.is_empty() {
        return Err(Exit(
            2,
            format!(
                "no such setting: {} (`admin settings keys` lists them)",
                unknown
                    .iter()
                    .map(|k| k.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    Ok(())
}

async fn send_settings(
    s: &Server,
    change: serde_json::Map<String, Value>,
    dry_run: bool,
) -> Result<Value, Exit> {
    op(
        s,
        "admin",
        "set_settings",
        json!({"settings": change, "dry_run": dry_run}),
    )
    .await
}

async fn settings(cmd: SettingsCmd, as_json: bool) -> Result<(), Exit> {
    let s = server()?;
    match cmd {
        SettingsCmd::Get => {
            let now = current_settings(&s).await?;
            let v = Value::Object(now);
            if as_json || !std::io::stdout().is_terminal() {
                println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            } else if v.as_object().is_some_and(|m| m.is_empty()) {
                println!("Every setting is its default (`settings keys` lists them).");
            } else {
                for (k, x) in v.as_object().into_iter().flatten() {
                    println!("{k}: {x}");
                }
            }
        }
        SettingsCmd::Set { pairs, dry_run } => {
            if pairs.is_empty() {
                return Err(Exit(2, "name what to set: key=value ...".into()));
            }
            let mut change = serde_json::Map::new();
            for p in pairs {
                let Some((k, v)) = p.split_once('=') else {
                    return Err(Exit(2, format!("{p:?} is not key=value")));
                };
                let v = serde_json::from_str(v).unwrap_or_else(|_| Value::String(v.to_string()));
                change.insert(k.trim().to_string(), v);
            }
            check_keys(&s, &change).await?;
            let now = current_settings(&s).await?;
            let change = changed(&now, &change);
            print_diff(&now, &change);
            if !change.is_empty() {
                send_settings(&s, change, dry_run).await?;
                eprintln!(
                    "{}",
                    if dry_run {
                        "Checked; nothing changed (--dry-run)."
                    } else {
                        "Set."
                    }
                );
            }
        }
        SettingsCmd::Apply { file, dry_run } => {
            let want = read_settings_file(&file)?;
            check_keys(&s, &want).await?;
            let now = current_settings(&s).await?;
            let change = changed(&now, &want);
            print_diff(&now, &change);
            print_kept(&now, &want);
            if !change.is_empty() {
                send_settings(&s, change, dry_run).await?;
                eprintln!(
                    "{}",
                    if dry_run {
                        "Checked; nothing changed (--dry-run)."
                    } else {
                        "Applied."
                    }
                );
            }
        }
        SettingsCmd::Diff { file } => {
            let want = read_settings_file(&file)?;
            check_keys(&s, &want).await?;
            let now = current_settings(&s).await?;
            print_diff(&now, &changed(&now, &want));
            print_kept(&now, &want);
        }
        SettingsCmd::Edit { yes } => {
            let now = current_settings(&s).await?;
            let text = in_editor(
                "settings.json",
                &serde_json::to_string_pretty(&Value::Object(now.clone())).unwrap_or_default(),
            )?;
            let want = match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(m)) => m,
                Ok(_) => {
                    return Err(Exit(
                        2,
                        "the settings are not a JSON object: nothing changed".into(),
                    ));
                }
                Err(e) => {
                    return Err(Exit(
                        2,
                        format!("the settings are not JSON ({e}): nothing changed"),
                    ));
                }
            };
            check_keys(&s, &want).await?;
            let change = changed(&now, &want);
            print_diff(&now, &change);
            print_kept(&now, &want);
            if !change.is_empty() {
                send_settings(&s, change.clone(), true).await?;
                confirm(yes, "Apply these changes?")?;
                send_settings(&s, change, false).await?;
                eprintln!("Applied.");
            }
        }
        SettingsCmd::Keys => {
            for (name, ty) in setting_keys(&s).await? {
                println!("{name:<28} {ty}");
            }
        }
    }
    Ok(())
}

/// Asks before a change that can't be undone; `--yes` skips it, and with no terminal to ask at it is refused.
fn confirm(yes: bool, question: &str) -> Result<(), Exit> {
    if yes {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        return Err(Exit(
            2,
            format!("{question} Pass --yes to go ahead without a terminal."),
        ));
    }
    eprint!("{question} [y/N] ");
    let mut a = String::new();
    std::io::stdin()
        .read_line(&mut a)
        .context("read the answer")?;
    match a.trim().eq_ignore_ascii_case("y") || a.trim().eq_ignore_ascii_case("yes") {
        true => Ok(()),
        false => Err(Exit(1, "not done".into())),
    }
}

/// Rows as a table: the columns named, else the first six whose values are plain.
fn table(rows: &Value, cols: &[&str]) {
    let Some(rows) = rows.as_array() else {
        println!("{}", serde_json::to_string_pretty(rows).unwrap_or_default());
        return;
    };
    if rows.is_empty() {
        println!("(none)");
        return;
    }
    let cols: Vec<String> = match cols.is_empty() {
        false => cols.iter().map(|c| c.to_string()).collect(),
        true => rows[0]
            .as_object()
            .map(|m| {
                m.iter()
                    .filter(|(_, v)| !v.is_object() && !v.is_array())
                    .take(6)
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default(),
    };
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|r| cols.iter().map(|c| cell(c, &r[c.as_str()])).collect())
        .collect();
    let widths: Vec<usize> = cols
        .iter()
        .enumerate()
        .map(|(i, c)| {
            cells
                .iter()
                .map(|r| r[i].chars().count())
                .max()
                .unwrap_or(0)
                .max(c.len())
        })
        .collect();
    let line = |vals: Vec<String>| {
        let s: Vec<String> = vals
            .iter()
            .zip(&widths)
            .map(|(v, w)| format!("{v:<w$}"))
            .collect();
        println!("{}", s.join("  ").trim_end());
    };
    line(cols.iter().map(|c| c.to_uppercase()).collect());
    for r in cells {
        line(r);
    }
}

/// One cell: a time in microseconds as a UTC date, text on one line and at most 60 characters, an id whole.
fn cell(col: &str, v: &Value) -> String {
    let s = match v {
        Value::Null => "-".to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n)
            if (col.ends_with("_at")
                || matches!(col, "at" | "day" | "valid_from" | "valid_to"))
                && n.as_i64().is_some_and(|t| t > 1_000_000_000_000_000) =>
        {
            utc(n.as_i64().unwrap_or_default() / 1_000_000)
        }
        other => other.to_string(),
    };
    let s = printable(&s);
    // What a command takes is never cut: an id, a note's name.
    let whole = matches!(col, "id" | "name") || col.ends_with("_id");
    match !whole && s.chars().count() > 60 {
        true => format!("{}…", s.chars().take(59).collect::<String>()),
        false => s,
    }
}

/// Seconds since 1970 as `YYYY-MM-DD HH:MM` UTC (civil-from-days, no time library).
fn utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        rem / 3_600,
        rem % 3_600 / 60
    )
}
