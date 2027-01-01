//! `ampup-memory-client` (once `memstore-client`, still a link to it): what a person's machine runs to reach a
//! team's memory, without the store and server that make `ampup-memory` hundreds of MB. Its commands are
//! `ampup-memory`'s own, at the same names: `join` to sign in, `hooks install` to register the hooks in a
//! coding agent, `hook` for a coding agent's hooks, `mcp` for the server's MCP endpoint over stdio, `aider` to run Aider with
//! the memory, `doctor` to check it all.

use anyhow::Result;
use clap::{Parser, Subcommand};
use memstore_client::{admin, client, hook, hook_install, local, naming, skills, update, usage};

/// The release this was built as (`v0.1.35`, from the release workflow), else where a checkout's release build is
/// since the client's last one (`v0.1.35-2-g1a2b3c4`), else the crate's version: the plugin compares it with the
/// latest release to keep the client current, and takes none but a release's for one.
const VERSION: &str = naming::CLIENT_VERSION;

#[derive(Parser)]
#[command(
    name = "ampup-memory-client",
    bin_name = "ampup-memory-client",
    version = VERSION,
    about = "Reach a team's AmpUp Memory from this machine"
)]
struct Cli {
    /// Use this context for one command (also AMPUP_MEMORY_CONTEXT)
    #[arg(long, global = true)]
    context: Option<String>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Sign in to a server as yourself and add a context for an org (and team) there: the one you're in, or
    /// one you choose; in none yet, name the org to ask to join (its admins are emailed to approve).
    ///
    /// Browser sign-in also signs you in to AmpUp Gateway if its plugin has started here and your org uses it.
    Join {
        /// The memory's server, or an org's page on its console (`…/o/<org>`, which names the org too). Unnamed:
        /// AMPUP_MEMORY_URL, else the plugin's own
        server: Option<String>,
        #[arg(long)]
        org: Option<String>,
        #[arg(long)]
        team: Option<String>,
        #[arg(long)]
        no_browser: bool,
        /// Sign in to the org's own Auth0 Organization (its enterprise connection) rather than as yourself
        #[arg(long)]
        sso: bool,
        /// In no org yet: make your own, where the server offers sign-up, without asking first
        #[arg(long)]
        create_org: bool,
        /// Sign in with your personal API key (msk_…) instead of a browser: a cloud agent's machine, CI
        #[arg(long, env = memstore_client::settings::API_KEY.name(), hide_env_values = true)]
        api_key: Option<String>,
    },
    /// Register AmpUp Memory's hooks and MCP server in a coding agent's user config: `hooks install --harness
    /// <agent>`, `hooks uninstall --harness <agent>`. The agents: codex, gemini, cursor, copilot, droid, qwen,
    /// hermes, kiro, devin, cline, opencode, amp, kilo and openhands; continue, zed and goose get the MCP server and
    /// skills alone (Claude Code and Grok Bot install a plugin instead; Aider runs through `aider`). The user's own entries are kept, each file
    /// is backed up before its first change, and installing twice changes nothing
    Hooks {
        /// install or uninstall
        action: String,
        /// The agent: codex, gemini, cursor, copilot, droid, qwen, hermes, kiro, devin, cline, opencode, amp, kilo,
        /// openhands, continue, zed or goose
        #[arg(long)]
        harness: String,
        /// The server, written into the hooks and the MCP entry (else AMPUP_MEMORY_URL, else the context `join`
        /// made, read when they run)
        #[arg(long)]
        url: Option<String>,
        /// The org whose memory the MCP entry reaches (else AMPUP_MEMORY_ORG, else the context's)
        #[arg(long)]
        org: Option<String>,
        /// Say what would change, and change nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Pick up, in this agent, a session you ran in another (Claude Code, Codex, ...): prints what it first asked and
    /// its last turns, as the memory keeps them after each turn, for the agent to carry on from. Your newest session in
    /// this repository that another agent ran, unless you name one
    Resume {
        /// The agent asking, whose own sessions are passed over: claude-code, codex, gemini, ...
        #[arg(long, default_value = "claude-code")]
        harness: String,
        /// Only a session this agent ran (this one's own too: a session from another machine)
        #[arg(long)]
        from: Option<String>,
        /// One session, by its id (`search_sessions` lists yours)
        #[arg(long)]
        session: Option<String>,
        /// The session asking, never the one resumed (else CLAUDE_CODE_SESSION_ID)
        #[arg(long)]
        this_session: Option<String>,
        /// How much of its end to print, in bytes: 24000 unless said, at most 96000
        #[arg(long)]
        bytes: Option<u64>,
        /// Read the session named itself: not the one the work was last taken up in, where it was carried from
        /// agent to agent
        #[arg(long)]
        exact: bool,
        /// Read from stdin what a person typed after the command: an agent's name, or a session's id
        #[arg(long)]
        stdin: bool,
        /// An agent's name (as --from), or a session's id (as --session)
        words: Vec<String>,
    },
    /// A coding agent's hook: session-start, prompt, stop, session-end or status, reading the hook's JSON on stdin;
    /// `outcome good|bad [why]` rates the session's run, and `checkpoint` sends its transcript now, for `resume`.
    /// Never fails the session: errors go to stderr and it exits 0
    Hook {
        event: String,
        /// outcome: good or bad, then why
        args: Vec<String>,
        /// The agent it runs in: claude-code, codex, gemini, cursor, copilot, grok, droid, qwen, hermes, kiro,
        /// devin, cline, opencode, amp, kilo or openhands
        #[arg(long, default_value = "claude-code")]
        harness: String,
        /// outcome: the session to rate (else CLAUDE_CODE_SESSION_ID, else the one last active in this repo);
        /// checkpoint: the session to send
        #[arg(long)]
        session: Option<String>,
    },
    /// The server's MCP endpoint over stdio, signed in as `join` left you. AMPUP_MEMORY_URL and AMPUP_MEMORY_TOKEN override
    Mcp {
        /// sessions: the agent's hooks open and close its sessions (as AMPUP_MEMORY_HOOKS)
        #[arg(long)]
        hooks: Option<String>,
    },
    /// Aider with the team memory: `ampup-memory-client aider [Aider's arguments]` opens a session and recalls
    /// (for `--message`, the advice and facts for the task) into a file Aider reads, runs `aider`
    /// (AMPUP_MEMORY_AIDER names another command), then ends the session with what Aider added to its chat history
    Aider {
        /// Aider's own arguments, passed on as they are
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Your year with Claude Code as a story page (Claude Code Wrapped): asks you to sign in first where nobody is,
    /// then reads this machine's Claude Code files and writes the page beside the client's config, readable by you
    /// alone. None of your history is sent anywhere
    Wrapped {
        /// The calendar year (default: this one)
        #[arg(long)]
        year: Option<i64>,
        /// The name the cover greets (default: the first word of git's user.name)
        #[arg(long)]
        name: Option<String>,
        /// Write the page without opening it
        #[arg(long)]
        no_open: bool,
        /// The email to mail a code to, where the client can't ask for it (a Claude app)
        #[arg(long)]
        email: Option<String>,
        /// The code that was emailed
        #[arg(long)]
        code: Option<String>,
        /// No longer used: Wrapped asks for an email, not a sign-in
        #[arg(long, hide = true)]
        no_browser: bool,
    },
    /// Whether this machine's memory works: the server, who is signed in, the org and how the last hook went
    Doctor,
    /// Set up AmpUp Memory here in one go: sign in, install the plugin in Claude Code and Codex, send Claude Code's
    /// OpenTelemetry to the same org, show every change as a diff and ask first, then check one session arrives
    Init {
        /// The memory's server (else the signed-in one, else the plugin's own)
        server: Option<String>,
        #[arg(long)]
        org: Option<String>,
        /// Only these agents: claude-code, codex (comma-separated)
        #[arg(long)]
        harness: Vec<String>,
        /// Yes to every question
        #[arg(long, short)]
        yes: bool,
        /// Show the changes, and change nothing
        #[arg(long)]
        dry_run: bool,
        /// Take out everything init put in (and revoke its ingest key)
        #[arg(long)]
        remove: bool,
        /// Set up the agents under this home directory instead of yours
        #[arg(long)]
        path: Option<std::path::PathBuf>,
        /// Leave Claude Code's OpenTelemetry export off
        #[arg(long)]
        no_otel: bool,
        /// Don't run the check session
        #[arg(long)]
        no_verify: bool,
    },
    /// Claude Code's OpenTelemetry export to your org: whether it is on and what turning it on would change; `on` or
    /// `off` switches it
    Telemetry {
        #[arg(value_enum)]
        switch: Option<memstore_client::init::telemetry::Switch>,
        /// With `on`: only the numbers (models, tools, tokens, cost, timings), never prompts, answers or what tools
        /// were given and returned
        #[arg(long)]
        numbers_only: bool,
    },
    /// The settings that set AmpUp Memory up for everyone in a company, to paste into Claude Code's managed settings
    /// (claude.ai: Organization settings > Claude Code > Managed settings): the plugin, your org, and Claude Code's
    /// OpenTelemetry sent as each person once they have signed in
    ManagedSettings {
        /// Leave Claude Code's OpenTelemetry export out
        #[arg(long)]
        no_telemetry: bool,
        /// Send only its numbers (models, tools, tokens, cost, timings), never prompts, answers or what tools were
        /// given and returned
        #[arg(long, conflicts_with = "no_telemetry")]
        numbers_only: bool,
    },
    /// The headers Claude Code's OpenTelemetry export sends (its `otelHeadersHelper`, as `init` sets it): your
    /// personal ingest key for the org, as JSON
    #[command(hide = true)]
    OtelHeaders {
        server: String,
        #[arg(long)]
        org: String,
        /// Set for everyone by an administrator: makes the person's key when they have none, and says nothing while
        /// nobody is signed in
        #[arg(long)]
        managed: bool,
    },
    /// One of the memory's named metrics as JSON, answered as you see the memory (AMPUP_MEMORY_URL, AMPUP_MEMORY_TOKEN
    /// and AMPUP_MEMORY_ORG sign a service in)
    Metric {
        name: String,
        /// Cite each number: the facts behind it, with their quotes and source episodes
        #[arg(long)]
        evidence: bool,
        /// At most this many cited facts (or counted members) a row
        #[arg(long)]
        limit: Option<u64>,
        /// Filters, as the query language's where clauses (JSON): `[{"attr": "owner", "eq": "rep:ann"}]`
        #[arg(long = "where")]
        filters: Option<String>,
        /// Answer it anew: without it, the answer kept since it was last computed (`computed_at`), however
        /// many facts came since
        #[arg(long)]
        refresh: bool,
    },
    /// Index the Claude Code sessions on this machine that started in the last N days: send the ones the memory
    /// doesn't have yet to it, as the hooks would have at their end, and work out Memory Replay: what your sessions
    /// went back for again (files, commands, errors, lookups) and what that cost, and the connectors they read most.
    /// At a terminal it says where they go, by repository, and asks before it sends.
    /// With --open (or --report-only) it also writes the Memory Replay page, with the fact tables that would keep
    /// those connectors' answers and advice from your own corrections, written by Claude on the memory's server or
    /// through your own Claude Code (--notes-with); without, no model is asked
    Index {
        /// How far back, in days: Claude Code keeps 30 by default, so the default reads all it has
        #[arg(long, default_value_t = 30)]
        days: u64,
        /// Write the Memory Replay page only: send nothing to the memory (its advice and fact tables only with
        /// --notes-with claude, as nothing goes to the memory's server)
        #[arg(long)]
        report_only: bool,
        /// 0: ask no model, even with --open, so the page has no advice, fact table or connector question. Any other
        /// number asks one where the page is written; it once capped the notes on the repeats, which are no longer
        /// written
        #[arg(long, default_value_t = 12)]
        notes: usize,
        /// The model that writes the advice, the fact tables and the connector questions (`haiku` or `sonnet` on the
        /// memory's server; any model your Claude Code takes with --notes-with claude)
        #[arg(long, default_value = "sonnet")]
        model: String,
        /// Whose model writes them, where the page is written (--open, --report-only): `memory` (the memory's server,
        /// on its own account: nothing to set up) or `claude` (Claude Code here, `claude -p`, on your sign-in or
        /// CLAUDE_CODE_OAUTH_TOKEN from `claude setup-token`)
        #[arg(long, value_enum, default_value = "memory")]
        notes_with: hook::index::NotesWith,
        /// Say how many sessions it would send and the tokens it would take (a model's only with --open or
        /// --report-only), and do nothing
        #[arg(long)]
        estimate: bool,
        /// With --estimate: tell the console nothing, and ask the memory only which sessions it had
        #[arg(long, hide = true, requires = "estimate")]
        local: bool,
        /// Your own skills (~/.claude/skills) to import, by folder name, comma-separated (`all`: every one, those the
        /// memory has already too); none unless named. --share says who reads them
        #[arg(long, value_delimiter = ',')]
        personal_skills: Vec<String>,
        /// Import the skills in your projects' .claude/skills too, read by whom this says: `me` (you alone), `org`, or
        /// `group:<name>`. Without it none is imported
        #[arg(long, value_name = "WHO", value_parser = who_reads)]
        project_skills: Option<String>,
        /// Repositories to leave out, their sessions and their skills, comma-separated, as `--estimate` names them
        #[arg(long, value_delimiter = ',')]
        skip_repos: Vec<String>,
        /// Who reads the skills --personal-skills imports: `me` (you alone, the default), `org`, or `group:<name>`
        #[arg(long, default_value = "me", value_parser = who_reads)]
        share: String,
        /// Also write the Memory Replay page and open it in the browser, asking a model for its advice and fact
        /// tables (only then: they show nowhere else). Its counts show in the org's console either way
        #[arg(long)]
        open: bool,
        /// Accepted from older plugins, and the default now: nothing is opened
        #[arg(long, hide = true)]
        no_open: bool,
    },
    /// Administer a self-hosted server with its admin key, no console needed. The console's pages by name
    /// (`overview`, `advice`, `facts`, `traces`, `review`, ...), with `login`, `status`, `keys`, `settings`, and `api`
    /// for any other op
    Admin {
        /// Print JSON (also whenever the output isn't a terminal)
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        what: admin::AdminCmd,
    },
    /// The facts you may read, newest first, one a line (`/ampup-memory:facts`)
    Facts {
        /// Words the fact's value or quote holds
        text: Vec<String>,
        /// How many (at most 500)
        #[arg(long, default_value_t = 20)]
        limit: u64,
        /// Only facts from notes remembered in conversations
        #[arg(long)]
        mine: bool,
    },
    /// The advice you may read: your own and the team's, one situation a line (`/ampup-memory:advises`)
    Advice {
        /// Words the situation or its note holds
        text: Vec<String>,
        /// How many (at most 200)
        #[arg(long, default_value_t = 20)]
        limit: u64,
        /// mine, team or all
        #[arg(long, default_value = "all")]
        space: String,
    },
    /// What the memory holds and what it learned and served this week (`/ampup-memory:stats`)
    Stats,
    /// The team memory's skills: `skills push <PATH>...` imports every SKILL.md under each path (a folder such as
    /// .claude/skills, or one file), read by you alone unless `--share` says whom; run it again to send what changed
    Skills {
        #[command(subcommand)]
        what: SkillsCmd,
    },
    /// Write the memory out: `export obsidian <DIR>`, an Obsidian vault of a note per entity with its facts and the
    /// source episodes they cite, linked; run again into the same DIR to bring it up to date
    Export {
        #[command(subcommand)]
        what: hook::obsidian::ExportCmd,
    },
    /// Whether the memory answers for you when Claude asks you something (a question, or an offer to go on): `on`,
    /// `off` or `shadow` (the default: it answers to itself and is scored against what you answered); `away <minutes>`
    /// has Claude go ahead with what it offered once you haven't replied for that long (`away off` stops it); then where
    /// it stands (`/ampup-memory:autoanswer`)
    Autoanswer {
        /// on, off, shadow, status, or away (then the minutes, or off)
        mode: Option<String>,
        /// With away: the minutes without a reply after which Claude goes ahead with what it offered, or off
        minutes: Option<String>,
    },
    /// Install the newest release over this binary, if it is newer (a session's start runs this in the background)
    #[command(hide = true)]
    Update,
    /// Work out what the coding agents on this machine used, by day, and send the totals where your org takes them
    /// (a session's start runs this in the background, at most every 6 hours)
    #[command(hide = true)]
    Usage,
}

#[derive(Subcommand)]
enum SkillsCmd {
    /// Import the SKILL.md files under each path (default .claude/skills): named by their frontmatter's `name`, else
    /// their folder's; one the memory holds in the same words already is left as it is
    Push {
        /// Folders to search for SKILL.md files, or SKILL.md files
        #[arg(default_value = ".claude/skills")]
        paths: Vec<std::path::PathBuf>,
        /// List what would be imported, and send nothing
        #[arg(long)]
        dry_run: bool,
        /// Import a skill the memory already has from a connected repository, or compiled, as a copy anyway (by
        /// default it is skipped, naming the one there to use instead)
        #[arg(long)]
        allow_duplicates: bool,
        /// Who reads them: `me` (you alone, the default), `org` (everyone in it, their agents load them too) or
        /// `group:<name>` (a group of the org you are in, and you). Pushing again with another changes who reads
        /// every version of them
        #[arg(long, default_value = "me")]
        share: String,
    },
}

/// Who reads what `index` imports, refused before anything is sent where it is none the memory takes.
fn who_reads(s: &str) -> Result<String, String> {
    match s.trim() {
        who @ ("me" | "org") => Ok(who.into()),
        who if who.strip_prefix("group:").is_some_and(|g| !g.is_empty()) => Ok(who.into()),
        _ => Err("me, org or group:<name>".into()),
    }
}

fn main() -> Result<()> {
    // The old names (MEMSTORE_*, ~/.memstore) read as the new ones, before anything reads them.
    // SAFETY: first in main, before the runtime: no other thread runs yet.
    unsafe { naming::startup() };
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    if let Some(c) = &cli.context {
        client::override_context(c);
    }
    match cli.command {
        Cmd::Join {
            server,
            org,
            team,
            no_browser,
            sso,
            create_org,
            api_key,
        } => {
            if local::personal() {
                eprintln!(
                    "personal mode is on: the hooks and the MCP server use the local server ({}) whatever sign-in \
                     is saved; this one is kept for when it is off ({}=0, or no {} in {})",
                    local::url(),
                    memstore_client::settings::PERSONAL.name(),
                    local::PERSONAL_FILE,
                    local::data_dir().display()
                );
            }
            let (server, org) = client::join_target(server.as_deref(), org)?;
            let server = client::served_by(&server, org.as_deref()).await;
            if let Some(key) = api_key {
                return client::join_with_key(&server, org.as_deref(), team.as_deref(), &key).await;
            }
            update::before_sign_in(VERSION).await;
            client::join(
                &server,
                org.as_deref(),
                team.as_deref(),
                no_browser,
                sso,
                create_org,
            )
            .await
        }
        Cmd::Init {
            server,
            org,
            harness,
            yes,
            dry_run,
            remove,
            path,
            no_otel,
            no_verify,
        } => {
            memstore_client::init::run(memstore_client::init::Options {
                server,
                org,
                harness,
                yes,
                dry_run,
                remove,
                path,
                no_otel,
                no_verify,
            })
            .await
        }
        Cmd::Telemetry {
            switch,
            numbers_only,
        } => memstore_client::init::telemetry::run(switch, numbers_only).await,
        Cmd::ManagedSettings {
            no_telemetry,
            numbers_only,
        } => memstore_client::init::telemetry::managed_settings(!no_telemetry, numbers_only),
        Cmd::OtelHeaders {
            server,
            org,
            managed: true,
        } => memstore_client::init::telemetry::managed_headers(&server, &org).await,
        Cmd::OtelHeaders { server, org, .. } => {
            memstore_client::init::otel_headers(&server, &org).await
        }
        Cmd::Hook {
            event,
            args,
            harness,
            session,
        } => {
            // Hooks off: nothing at all, not even the update check a session's start runs.
            if event != "status" && hook::hooks_off() {
                return Ok(());
            }
            if event == "session-start" && std::env::var_os("AMPUP_MEMORY_HOOK_DETACHED").is_none()
            {
                update::in_background(VERSION);
                usage::in_background();
                // Another agent's hooks run where Codex's may not (Windows).
                #[cfg(windows)]
                let _ = hook_install::repair_codex_hooks();
            }
            let r = match hook::Harness::parse(&harness) {
                Ok(_) if event == "outcome" => hook::outcome(session.as_deref(), &args).await,
                Ok(_) if event == "checkpoint" => hook::checkpoint(session.as_deref()).await,
                Ok(h) => hook::run_in(&event, h).await,
                Err(e) => Err(e),
            };
            if let Err(e) = r {
                eprintln!("{} hook {event}: {e:#}", naming::CLIENT_BIN);
            }
            Ok(())
        }
        Cmd::Hooks {
            action,
            harness,
            url,
            org,
            dry_run,
        } => hook_install::cli(
            naming::CLIENT_BIN,
            &action,
            &harness,
            url.as_deref(),
            org.as_deref(),
            dry_run,
        ),
        Cmd::Resume {
            harness,
            mut from,
            mut session,
            this_session,
            bytes,
            mut exact,
            stdin,
            mut words,
        } => {
            if stdin {
                let mut typed = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut typed)?;
                words.extend(typed.split_whitespace().map(String::from));
            }
            // What was typed bare: an agent's name, else a session's id. `--from codex` typed after the command too.
            let mut words = words.into_iter();
            while let Some(w) = words.next() {
                match w.as_str() {
                    "--from" => from = words.next().or(from),
                    "--session" => session = words.next().or(session),
                    "--exact" => exact = true,
                    w if hook::Harness::parse(w).is_ok() => from = Some(w.into()),
                    w => session = Some(w.into()),
                }
            }
            hook::resume(hook::Resume {
                harness: hook::Harness::parse(&harness)?,
                from: from.as_deref(),
                session: session.as_deref(),
                this: this_session.as_deref(),
                bytes,
                exact,
            })
            .await
        }
        Cmd::Mcp { hooks } => {
            // Codex starts this at its own start, which runs where its hooks don't: the update they'd start, and
            // (Windows) hooks an older install wrote that its shell won't run.
            update::in_background(VERSION);
            usage::signed_in();
            usage::in_background();
            #[cfg(windows)]
            let _ = hook_install::repair_codex_hooks();
            hook::bridge(hooks.as_deref()).await
        }
        Cmd::Aider { args } => std::process::exit(hook::aider::run(&args)?),
        Cmd::Index {
            days,
            report_only,
            notes,
            model,
            notes_with,
            estimate,
            local,
            personal_skills,
            project_skills,
            skip_repos,
            share,
            open,
            no_open,
        } => {
            let named = |l: Vec<String>| -> Vec<String> {
                l.into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            };
            hook::index::run(hook::index::Options {
                days,
                send: !report_only,
                notes,
                model,
                notes_with,
                estimate,
                local,
                personal_skills: named(personal_skills),
                project_skills,
                skip_repos: named(skip_repos),
                share,
                open: open && !no_open,
            })
            .await
        }
        Cmd::Wrapped {
            year,
            name,
            no_open,
            email,
            code,
            no_browser: _,
        } => {
            hook::wrapped::run(hook::wrapped::Options {
                year,
                name,
                open: !no_open,
                email,
                code,
            })
            .await
        }
        Cmd::Doctor => hook::doctor().await,
        Cmd::Metric {
            name,
            evidence,
            limit,
            filters,
            refresh,
        } => hook::metric(&name, evidence, limit, filters.as_deref(), refresh).await,
        Cmd::Facts { text, limit, mine } => {
            let t = text.join(" ");
            hook::facts(Some(&t), limit, mine).await
        }
        Cmd::Advice { text, limit, space } => {
            let t = text.join(" ");
            hook::advice(Some(&t), limit, &space).await
        }
        Cmd::Stats => hook::stats().await,
        Cmd::Admin { json, what } => std::process::exit(admin::run(what, json).await),
        Cmd::Skills {
            what:
                SkillsCmd::Push {
                    paths,
                    dry_run,
                    allow_duplicates,
                    share,
                },
        } => skills::push(&paths, dry_run, allow_duplicates, &share).await,
        Cmd::Export { what } => hook::obsidian::run(&what).await,
        Cmd::Autoanswer { mode, minutes } => {
            hook::answer::cli(mode.as_deref(), minutes.as_deref()).await
        }
        Cmd::Update => {
            update::now(VERSION).await;
            memstore_client::plugin_update::check().await;
            Ok(())
        }
        Cmd::Usage => usage::run().await,
    }
}
