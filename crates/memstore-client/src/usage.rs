//! What the person's coding agents used, worked out on this machine and sent to their org's memory as totals by day
//! (`POST /usage/local`), while the org's `local_usage` setting is on: the agents the hooks don't record, the type of
//! work, the skills loaded, and what each agent's plan says is left.
//!
//! The agents' logs are read by [`COLLECTOR`] (clients/usage-collector: CodeBurn's parser and a page of adding up),
//! which this binary carries and Node runs. A session's start sets it off at most every [`EVERY`], in a detached copy
//! of this process, at the machine's lowest priority; no hook waits for it. First it asks the memory whether the org
//! takes it at all, so nothing is fetched or read where it doesn't. Then:
//!
//! - **Node** is this client's own copy, fetched once from nodejs.org and refused unless its sha256 is the one pinned
//!   here ([`dist`]). The person's own, if they have one, is neither used nor changed.
//! - **It can't send anything.** It runs under Node's permission model: no network, no child processes, no workers,
//!   and one folder it may write (its cache). Its environment holds where the agents keep their logs and nothing else:
//!   no key or token.
//! - **What it prints is not passed on as it is.** [`day`] and [`plan`] rebuild it from the fields the server takes, so
//!   nothing else leaves the machine whatever it prints: no prompt, path, session or account.
//! - **A repository is named only where the memory already knows the person works in it** ([`Repos`]): it answers with
//!   the names their own sessions gave it, and use anywhere else is sent as naming none. So no project of theirs is
//!   named that a session of theirs hasn't.
//!
//! A day already sent as it is isn't sent again. `AMPUP_MEMORY_USAGE=off` turns it off here, whatever the org says, as
//! do `AMPUP_MEMORY_CAPTURE=off` and personal mode.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::Digest;

use crate::hook::Client;

/// The build of clients/usage-collector.
const COLLECTOR: &str = include_str!("../assets/usage-collector.mjs");

const NODE: &str = "26.15.1";
/// How often at most a session's start asks and collects.
const EVERY: Duration = Duration::from_secs(6 * 3600);
/// How long it is left alone after it failed here (no Node for this machine, logs too large to read): a scan that
/// can't finish isn't worth starting at every session.
const AFTER_FAILURE: u64 = 3 * 86_400;
/// How long a first scan may take: it reads every log of the window; later ones read what is new.
const SCAN_MAX: Duration = Duration::from_secs(20 * 60);
/// How far back the first send goes: the pages show 30 days beside the 30 before.
const FIRST_DAYS: i64 = 60;
/// The days sent in one request.
const BATCH: usize = 10;

/// Whether this machine may send any.
fn on() -> bool {
    !crate::hook::hooks_off()
        && crate::settings::USAGE.get()
        && crate::settings::CAPTURE.get()
        && !crate::local::personal()
}

fn dir() -> PathBuf {
    crate::client::config_dir().join("usage")
}

/// Written when a session's start sets a collection off: the next is [`EVERY`] later.
fn tried() -> PathBuf {
    dir().join("tried")
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// At a session's start: a detached copy of this binary collects and sends (`usage`), and the hook goes on at once.
pub fn in_background() {
    if !on() {
        return;
    }
    let tried = tried();
    let fresh = std::fs::metadata(&tried)
        .and_then(|m| m.modified())
        .is_ok_and(|t| SystemTime::now().duration_since(t).unwrap_or_default() < EVERY);
    if fresh || std::fs::create_dir_all(dir()).is_err() || std::fs::write(&tried, b"").is_err() {
        return;
    }
    if let Ok(exe) = std::env::current_exe() {
        let _ = crate::hook::spawn_detached(
            Command::new(exe)
                .arg("usage")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        );
    }
}

/// What is known of one org's memory: whether it takes usage, and each day as it was last sent (its hash).
struct State {
    file: PathBuf,
    v: Value,
}

impl State {
    async fn of(client: &Client) -> Self {
        let (server, org) = client.place();
        // Two people of one org may share a machine: what one sent says nothing of the other's.
        let who = client.signed_in_user().await.unwrap_or_default();
        let key = hex(&sha2::Sha256::digest(
            format!("{server}\n{}\n{who}", org.unwrap_or_default()).as_bytes(),
        ));
        let file = dir().join(format!("sent-{}.json", &key[..16]));
        let v = std::fs::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        Self { file, v }
    }

    fn save(&self) -> Result<()> {
        let tmp = self.file.with_extension("tmp");
        std::fs::write(&tmp, self.v.to_string())?;
        std::fs::rename(&tmp, &self.file)?;
        Ok(())
    }
}

/// Whether this org's memory takes this machine's usage, as it last said: for `status`.
pub(crate) async fn sending(client: &Client) -> bool {
    on() && State::of(client).await.v["on"] == true
}

/// One collection: `ampup-memory-client usage`, which a session's start runs in the background.
pub async fn run() -> Result<()> {
    if !on() {
        return Ok(());
    }
    std::fs::create_dir_all(dir())?;
    // One at a time on this machine, whatever started it.
    let lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir().join("lock"))?;
    if lock.try_lock().is_err() {
        return Ok(());
    }
    let client = Client::from_env(Duration::from_secs(60));
    if !client.has_server() {
        return Ok(());
    }
    let mut state = State::of(&client).await;
    let mut repos = Repos::default();
    let mut by_agent = false;
    // Asked first: where the org doesn't take it (or its server is from before this), nothing is fetched or read.
    let asked = client.post("/usage/local", &json!({"check": true})).await;
    if asked.is_err() {
        // One not answered, or refused, leaves the next start to ask: a program here with a key that only reads
        // would otherwise use up every turn of the person's own sign-in.
        let _ = std::fs::remove_file(tried());
    }
    let takes = match asked {
        Ok(v) => {
            repos = Repos::of(&v["repos"]);
            by_agent = v["by_agent"] == true;
            v["local_usage"] == true
        }
        // Not reached, or signed out: that says nothing of what the org takes.
        Err(e) if crate::hook::worth_retrying(&e) || crate::hook::signed_out(&e) => return Err(e),
        Err(_) => false,
    };
    if state.v["on"] != takes {
        state.v["on"] = json!(takes);
        state.save()?;
    }
    if !takes || state.v["not_before"].as_u64().is_some_and(|t| t > now()) {
        return Ok(());
    }
    // One known only since the last send names use sent before it was: those days are worked out again.
    let told = Repos::of(&state.v["repos"]);
    if repos.0.iter().any(|r| !told.0.contains(r)) {
        state.v["last_day"] = Value::Null;
    }
    // So are those sent before the memory kept which agent each kind of work and skill was in.
    if by_agent && state.v["by_agent"] != true {
        state.v["last_day"] = Value::Null;
    }
    let found = match collect(&state).await {
        Ok(v) => v,
        Err(e) => {
            // A network that dropped is tried again at the next turn.
            if !e.chain().any(|c| c.is::<reqwest::Error>()) {
                state.v["not_before"] = json!(now() + AFTER_FAILURE);
                state.save()?;
            }
            return Err(e);
        }
    };
    state.v["repos"] = json!(repos.0);
    state.v["by_agent"] = json!(by_agent);
    send(&client, &mut state, &found, &repos, by_agent).await
}

/// Runs the collector over the days not sent yet, and the two before the last send, which may have gone on since.
async fn collect(state: &State) -> Result<Value> {
    let today = (now() / 86_400) as i64;
    let first = state.v["last_day"]
        .as_i64()
        .map_or(today - FIRST_DAYS + 1, |d| {
            (d - 2).max(today - FIRST_DAYS + 1)
        });
    let node = node().await?;
    let dir = dir();
    let cache = dir.join("cache");
    std::fs::create_dir_all(&cache)?;
    let script = dir.join("collector.mjs");
    if std::fs::read(&script).ok().as_deref() != Some(COLLECTOR.as_bytes()) {
        std::fs::write(&script, COLLECTOR)?;
    }
    let out = dir.join("found.json");
    let mut cmd = lowest_priority(&node);
    cmd.args(["--no-warnings", "--max-old-space-size=1536", "--permission"])
        .arg("--allow-fs-read=*")
        .arg(format!("--allow-fs-write={}", cache.display()))
        .arg(&script)
        .arg(date(first))
        .env_clear()
        .env("CODEBURN_CACHE_DIR", &cache)
        .env("CODEBURN_PRICING_SNAPSHOT_ONLY", "1")
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(&out)?)
        .stderr(Stdio::null());
    #[cfg(unix)]
    cmd.env("PATH", "/usr/bin:/bin");
    // Where a home and the agents' own folders are, and what a program needs to start on Windows.
    for k in [
        "HOME",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "APPDATA",
        "LOCALAPPDATA",
        "PROGRAMDATA",
        "SYSTEMROOT",
        "TEMP",
        "TMP",
        "TMPDIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "HERMES_HOME",
    ] {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
    let mut child = cmd.spawn().context("start the usage collector")?;
    let began = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if began.elapsed() > SCAN_MAX {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "the usage collector took over {} minutes",
                SCAN_MAX.as_secs() / 60
            );
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    let text = std::fs::read(&out);
    let _ = std::fs::remove_file(&out);
    if !status.success() {
        bail!("the usage collector failed ({status})");
    }
    serde_json::from_slice(&text?).context("read what the usage collector found")
}

/// Node at the machine's lowest priority: a scan never slows the person's own work.
fn lowest_priority(node: &Path) -> Command {
    #[cfg(unix)]
    {
        let mut c = Command::new("nice");
        c.args(["-n", "19"]).arg(node);
        c
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const IDLE_PRIORITY_CLASS: u32 = 0x0000_0040;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut c = Command::new(node);
        c.creation_flags(IDLE_PRIORITY_CLASS | CREATE_NO_WINDOW);
        c
    }
    #[cfg(not(any(unix, windows)))]
    Command::new(node)
}

async fn send(
    client: &Client,
    state: &mut State,
    found: &Value,
    repos: &Repos,
    by_agent: bool,
) -> Result<()> {
    let id = machine()?;
    let mut days: Vec<(String, Value, String)> = vec![];
    for v in found["days"].as_array().into_iter().flatten() {
        let Some((name, body)) = day(v, repos, by_agent) else {
            continue;
        };
        let hash = hex(&sha2::Sha256::digest(body.to_string().as_bytes()))[..16].to_string();
        if state.v["days"][&name] != hash {
            days.push((name, body, hash));
        }
    }
    let plans: Vec<Value> = found["plans"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(plan)
        .take(8)
        .collect();
    if days.is_empty() && plans.is_empty() {
        state.v["last_day"] = json!((now() / 86_400) as i64);
        return state.save();
    }
    let mut batches: Vec<&[(String, Value, String)]> = days.chunks(BATCH).collect();
    if batches.is_empty() {
        batches.push(&[]);
    }
    for (i, batch) in batches.iter().enumerate() {
        let mut body =
            json!({"machine": id, "days": batch.iter().map(|d| &d.1).collect::<Vec<_>>()});
        if i == 0 {
            body["plans"] = json!(plans);
        }
        let v = client.post("/usage/local", &body).await?;
        if v["local_usage"] != true {
            state.v["on"] = json!(false);
            return state.save();
        }
        if !state.v["days"].is_object() {
            state.v["days"] = json!({});
        }
        for (name, _, hash) in batch.iter() {
            state.v["days"][name] = json!(hash);
        }
        state.save()?;
    }
    let today = (now() / 86_400) as i64;
    // A day no longer collected needs no hash.
    let oldest = date(today - FIRST_DAYS);
    if let Some(d) = state.v["days"].as_object_mut() {
        d.retain(|k, _| *k >= oldest);
    }
    state.v["last_day"] = json!(today);
    state.save()
}

/* ---------- What may leave the machine ---------- */

fn name(v: &Value, max: usize, more: &str) -> Option<String> {
    v.as_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= max
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || more.contains(c))
        })
        .map(String::from)
}

/// A model's name: the last part of its id, as an id may start with a path on this machine (a local model's file) or
/// an account's name. One that still holds what no model's name does, an account's twelve digits among it, is `other`.
fn model(v: &Value) -> String {
    let id = v.as_str().unwrap_or_default();
    let last = id.rsplit(['/', '\\']).next().unwrap_or_default();
    let digits = last
        .split(|c: char| !c.is_ascii_digit())
        .map(str::len)
        .max();
    name(&json!(last), 100, "-_.:@[]")
        .filter(|_| digits < Some(12))
        .unwrap_or_else(|| "other".into())
}

fn count(v: &Value) -> u64 {
    v.as_u64().unwrap_or(0).min(1 << 40)
}

/// The repositories the person's own sessions already named to the memory, as it answered (none from a server from
/// before): the only ones a send names.
#[derive(Default)]
struct Repos(Vec<String>);

impl Repos {
    fn of(v: &Value) -> Self {
        let mut names: Vec<String> = v
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|n| name(n, 100, "-_."))
            .collect();
        names.sort();
        names.dedup();
        Self(names)
    }

    /// The memory's name for the repository a machine calls `v`, where it knows it.
    fn known(&self, v: &Value) -> Option<&String> {
        let v = v.as_str()?;
        self.0.iter().find(|n| n.eq_ignore_ascii_case(v))
    }
}

/// The rows of a day's use one request may hold.
const USE_ROWS: usize = 100;

/// A day's use, by agent, model and repository: a repository not known to the memory is none, and where there are
/// more rows than a request holds, the smallest give up their repository, never their tokens.
fn uses(v: &Value, repos: &Repos) -> Vec<Value> {
    const COUNTS: [&str; 6] = [
        "input",
        "cache_write",
        "cache_write_1h",
        "cache_read",
        "output",
        "calls",
    ];
    type Key = (String, String, Option<String>);
    let mut by: std::collections::BTreeMap<Key, [u64; 6]> = Default::default();
    for u in v.as_array().into_iter().flatten() {
        let Some(agent) = name(&u["agent"], 40, "-_") else {
            continue;
        };
        let e = by
            .entry((agent, model(&u["model"]), repos.known(&u["repo"]).cloned()))
            .or_default();
        for (n, k) in e.iter_mut().zip(COUNTS) {
            *n = n.saturating_add(count(&u[k])).min(1 << 40);
        }
    }
    while by.len() > USE_ROWS {
        // Tokens alone: the last count is the calls, and the third a part of the second.
        let size = |n: &[u64; 6]| n[0] + n[1] + n[3] + n[4];
        let Some(least) = by
            .iter()
            .filter(|((_, _, repo), _)| repo.is_some())
            .min_by_key(|(_, n)| size(n))
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        let n = by.remove(&least).unwrap_or_default();
        let e = by.entry((least.0, least.1, None)).or_default();
        for (a, b) in e.iter_mut().zip(n) {
            *a = a.saturating_add(b).min(1 << 40);
        }
    }
    by.into_iter()
        .take(USE_ROWS)
        .map(|((agent, model, repo), n)| {
            let mut o = json!({"agent": agent, "model": model});
            if let Some(r) = repo {
                o["repo"] = json!(r);
            }
            for (n, k) in n.iter().zip(COUNTS) {
                o[k] = json!(n);
            }
            o
        })
        .collect()
}

/// A day's rows of `list`, added up by their name (`key`) and, where the memory takes it (`by_agent`), the agent they
/// were in: a memory from before refuses a row that names one.
fn named_rows<const N: usize>(
    v: &Value,
    list: &str,
    (key, max, more): (&str, usize, &str),
    counts: [&str; N],
    by_agent: bool,
) -> Vec<Value> {
    let mut by: std::collections::BTreeMap<(Option<String>, String), [u64; N]> = Default::default();
    for r in v[list].as_array().into_iter().flatten() {
        let Some(n) = name(&r[key], max, more) else {
            continue;
        };
        let agent = name(&r["agent"], 40, "-_").filter(|_| by_agent);
        let e = by.entry((agent, n)).or_insert([0; N]);
        for (a, k) in e.iter_mut().zip(counts) {
            *a = a.saturating_add(count(&r[k])).min(1 << 40);
        }
    }
    by.into_iter()
        .take(100)
        .map(|((agent, n), sums)| {
            let mut o = json!({ key: n });
            if let Some(a) = agent {
                o["agent"] = json!(a);
            }
            for (k, n) in counts.iter().zip(sums) {
                o[*k] = json!(n);
            }
            o
        })
        .collect()
}

/// One day as the server takes it, built from the fields it names: its date, and the body to send.
fn day(v: &Value, repos: &Repos, by_agent: bool) -> Option<(String, Value)> {
    let date = name(&v["day"], 10, "-").filter(|d| d.len() == 10)?;
    let used = uses(&v["use"], repos);
    // A kind of work is a lower-case word or two; the server knows which there are.
    let work = named_rows(v, "work", ("kind", 20, "/"), ["turns", "tokens"], by_agent);
    let skills = named_rows(v, "skills", ("name", 80, "-_.:"), ["turns"], by_agent);
    let body = json!({"day": date, "use": used, "work": work, "skills": skills});
    Some((date, body))
}

/// An agent's plan as the server takes it.
fn plan(v: &Value) -> Option<Value> {
    let windows: Vec<Value> = v["windows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| {
            let mut o = json!({"minutes": count(&w["minutes"]).min(100_000),
                               "used_percent": w["used_percent"].as_f64()?.clamp(0.0, 1000.0)});
            if let Some(t) = w["resets_at"].as_i64() {
                o["resets_at"] = json!(t);
            }
            Some(o)
        })
        .take(4)
        .collect();
    let mut o =
        json!({"agent": name(&v["agent"], 40, "-_")?, "windows": windows, "at": v["at"].as_i64()?});
    if let Some(p) = name(&v["plan"], 40, " -_.") {
        o["plan"] = json!(p);
    }
    Some(o)
}

/// This machine, as the memory tells it from the person's others: a random id that says nothing of it.
fn machine() -> Result<String> {
    let file = dir().join("machine");
    if let Ok(id) = std::fs::read_to_string(&file)
        && uuid::Uuid::parse_str(id.trim()).is_ok()
    {
        return Ok(id.trim().to_string());
    }
    let id = uuid::Uuid::new_v4().to_string();
    std::fs::write(&file, &id)?;
    Ok(id)
}

/* ---------- Node ---------- */

/// A platform's Node: its file under `https://nodejs.org/dist/v<NODE>/`, and that file's sha256 as nodejs.org's own
/// SHASUMS256.txt lists it.
struct Dist {
    file: &'static str,
    sha256: &'static str,
}

/// This machine's; none where nodejs.org builds none.
fn dist() -> Option<Dist> {
    let (file, sha256) = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => (
            "node-v26.15.1-darwin-arm64.tar.gz",
            "61736b6519adcc3142aba5a7cffe0763cd750f96b58a27ea4c95f109d9fe6515",
        ),
        ("macos", "x86_64") => (
            "node-v26.15.1-darwin-x64.tar.gz",
            "e03baed9ebdf74d98987bff133984d3546458ace517fe6669c6e995ff0c61a32",
        ),
        ("linux", "aarch64") => (
            "node-v26.15.1-linux-arm64.tar.gz",
            "445cbe20f8dd106dabd470c81bcb0f7758684dac81dc2b68dffcb8af6de927b5",
        ),
        ("linux", "x86_64") => (
            "node-v26.15.1-linux-x64.tar.gz",
            "1866b4e5a0116e006cdffd40c32980429760613406df18fa5e8900efd0a662cd",
        ),
        // The x64 build of this client runs emulated on Windows on Arm, and so does this.
        ("windows", _) => (
            "win-x64/node.exe",
            "b1ace379282a421fdd144e7b4b6870bec23daba268f8919e3405b307d7c5500e",
        ),
        _ => return None,
    };
    Some(Dist { file, sha256 })
}

/// This client's own Node, fetched first if it isn't here.
async fn node() -> Result<PathBuf> {
    let home = dir().join(format!("node-{NODE}"));
    let bin = home.join(format!("node{}", std::env::consts::EXE_SUFFIX));
    if bin.is_file() {
        return Ok(bin);
    }
    let d = dist().context("nodejs.org has no Node for this machine")?;
    let url = format!("https://nodejs.org/dist/v{NODE}/{}", d.file);
    let bytes = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(900))
        .user_agent(crate::naming::CLIENT_BIN)
        .build()?
        .get(&url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await
        .with_context(|| format!("download {url}"))?;
    let got = hex(&sha2::Sha256::digest(&bytes));
    if got != d.sha256 {
        bail!("{url} has sha256 {got}, not {}: refused", d.sha256);
    }
    let staging = dir().join(format!("node-{NODE}.{}", std::process::id()));
    let placed = unpack(&bytes, &d, &staging, &bin);
    let _ = std::fs::remove_dir_all(&staging);
    placed?;
    // The Node of an older client, which nothing uses now.
    for e in std::fs::read_dir(dir())?.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if n.starts_with("node-") && n != format!("node-{NODE}") {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
    Ok(bin)
}

/// The program alone, out of the archive (nothing else in it is used), moved into place whole.
fn unpack(bytes: &[u8], d: &Dist, staging: &Path, bin: &Path) -> Result<()> {
    std::fs::create_dir_all(staging)?;
    let program = match d.file.strip_suffix(".tar.gz") {
        None => {
            let p = staging.join("node.exe");
            std::fs::write(&p, bytes)?;
            p
        }
        Some(top) => {
            let packed = staging.join("node.tar.gz");
            std::fs::write(&packed, bytes)?;
            let member = format!("{top}/bin/node");
            let done = Command::new("tar")
                .arg("-xzf")
                .arg(&packed)
                .arg("-C")
                .arg(staging)
                .arg(&member)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()?;
            anyhow::ensure!(done.success(), "unpack {}", d.file);
            staging.join(member)
        }
    };
    std::fs::create_dir_all(bin.parent().context("no folder for Node")?)?;
    std::fs::rename(program, bin)?;
    Ok(())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A day of the epoch as `YYYY-MM-DD` (the proleptic Gregorian calendar, by Howard Hinnant's `civil_from_days`).
fn date(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (
        doy - (153 * mp + 2) / 5 + 1,
        if mp < 10 { mp + 3 } else { mp - 9 },
    );
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}
