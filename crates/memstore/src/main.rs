// The CLI's async commands nest deep (a digest awaits the whole store), past the default 128.
#![recursion_limit = "256"]

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use memstore::harness::corpus;
use memstore::{Episode, Fact, Principal, Scope, Store, platform, smoke};

/// Adaptive Memory Store: facts in the customer's Iceberg catalog, read and written through a
/// ledger.
///
/// The catalog comes from AMPUP_MEMORY_PLATFORM (local | rest | gcp | snowflake | databricks; see the
/// README). A scope is `org`, `org:<org>`, `team:<id>`, `team:<org>/<team>` or `user:<id>`. A reader
/// is `user` or `user:group,...`.
///
/// The release this was built as (`v0.2.23`, from the release workflow), else where a checkout's release build is
/// since the last one (`v0.2.23-4-g1a2b3c4`), else the crate's version.
const VERSION: &str = memstore::naming::SERVER_VERSION;

/// People and orgs: `create-org`, `org init`, `create-team`, `invite`, `requests`, `decline`, `join`, `use`. Signed in to a
/// server they go to it as you; otherwise (or with --direct) they reach the catalog as its owner.
/// Contexts (server, org, team) live in ~/.ampup-memory, like kubectl's.
#[derive(Parser)]
// Named outright, not from argv[0]: run as `memstore` (the link kept from before the rename), it says the same.
#[command(name = "ampup-memory", bin_name = "ampup-memory", version = VERSION, propagate_version = true)]
struct Cli {
    /// Directory commands go to the catalog (as its owner) even when signed in to a server
    #[arg(long, global = true)]
    direct: bool,
    /// Use this context for one command (also AMPUP_MEMORY_CONTEXT)
    #[arg(long, global = true)]
    context: Option<String>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Cmd {
    /// Record and launch one scheduled fact-dreaming pass, then exit (for a Kubernetes CronJob).
    DreamSchedule {
        #[arg(long)]
        scope: String,
        #[arg(long, env = "AMPUP_MEMORY_DREAM_SCHEDULE_TICK")]
        tick: String,
        #[arg(long, default_value_t = 600)]
        budget_seconds: u64,
        #[arg(long)]
        compact: bool,
    },
    /// Execute one approved dream in a Kubernetes Job; opens only the shared catalog and worker.
    DreamJob {
        #[arg(long)]
        scope: String,
        #[arg(long)]
        id: String,
        #[arg(long)]
        owner: String,
        #[arg(long)]
        execution: String,
    },
    /// Write and read back a small fixture, checking visibility, as-of reads and branches
    Smoke { scope: String },
    /// Record one fact as its own episode
    Put {
        scope: String,
        /// Who may read it: `*`, `user:<id>`, `group:<id>`, comma-separated
        acl: String,
        entity: String,
        predicate: String,
        value: String,
    },
    /// Record one episode (no facts)
    Ingest {
        scope: String,
        source: String,
        acl: String,
        body: String,
    },
    /// End a fact at a time; the reason is the closure's evidence, its own episode readable by `acl`
    /// (readers who can't see it still see the fact as it was)
    Close {
        scope: String,
        fact_id: String,
        /// When the fact stopped being true (RFC 3339 or YYYY-MM-DD)
        when: String,
        acl: String,
        #[arg(required = true, num_args = 1..)]
        reason: Vec<String>,
    },
    /// Every fact a reader can see, tab-separated: entity, predicate, value, fact id
    Get {
        scope: String,
        user: String,
        /// The reader's groups (each may be a comma-separated list)
        groups: Vec<String>,
    },
    /// Read latency, then how soon a write is visible to another warm reader
    Bench {
        scope: String,
        #[arg(default_value_t = 10)]
        reads: usize,
        #[arg(default_value_t = 0)]
        gap_ms: u64,
    },
    /// Generate a synthetic corpus with gold questions (`-` only counts and hashes)
    Gen {
        seed: u64,
        episodes: usize,
        dir: String,
    },
    /// Every fact and gold answer in a corpus cites an existing episode
    VerifyCorpus { dir: PathBuf },
    /// Load a corpus directory (episodes.jsonl, facts.jsonl)
    Load {
        dir: PathBuf,
        #[arg(default_value_t = 5000)]
        episodes_per_commit: usize,
        /// Load only this scope, or `questions` for the scopes the gold questions use
        only: Option<String>,
        /// Into this workspace: the corpus's `org` scope becomes the workspace's, `team:<t>` its team `t`
        #[arg(long)]
        workspace: Option<String>,
        /// Commit on this branch (it must exist) instead of main
        #[arg(long, default_value = memstore::MAIN)]
        branch: String,
        /// Refuse unless every scope it writes to (every scope of --workspace) is empty
        #[arg(long)]
        fresh: bool,
        /// A `serve --local` directory, instead of the catalog the environment names (stop the server first)
        #[arg(long)]
        local: Option<PathBuf>,
    },
    /// How sure the served-fact checks' model is that each case's conversation shows each of its facts wrong
    /// (`served_checks::judge`, the decisions model the environment names): one JSON line a case
    #[command(hide = true)]
    FactChecksEval {
        /// JSON lines, each `{id, facts: [{about, attribute, value}], conversation: [{person|agent: text}] |
        /// transcript: "User: ...\nClaude: ..."}`; other fields are passed through
        cases: PathBuf,
    },
    /// Replay a person's answered questions through `crate::answer`'s decider, in time order, each with only the
    /// earlier ones as their past answers: one JSON line a case, then a summary by threshold (`crate::answer::replay`)
    #[command(hide = true)]
    AnswerReplay {
        /// JSON lines, each `{at, kind: ask|offer, answer: {questions|message, tail}, chosen, recommended}`
        cases: PathBuf,
        /// The person's notes, one a line (what they asked to be remembered)
        #[arg(long)]
        notes: Option<PathBuf>,
    },
    /// Answer a corpus's gold questions through the fact-key API
    Eval {
        dir: PathBuf,
        /// Only this scope, `questions`, or `all`
        scope: Option<String>,
        /// Answer everything once untimed first, so latency is measured warm
        #[arg(long)]
        warm: bool,
    },
    /// Bring a scope's fact and passage indexes up to date (`index <scope>`), or wait for them, check,
    /// rebuild, verify, list and drop them
    Index(IndexArgs),
    /// Schemas: list the built-in ones, read or set a scope's
    #[command(subcommand)]
    Schema(SchemaCmd),
    /// The episode types (sales_call, slack_thread, email, crm_update, incident, chat_history, doc): their catalogs and how they cite
    #[command(subcommand)]
    EpisodeType(EpisodeTypeCmd),
    /// What a deployment may send its control plane (the telemetry contract)
    #[command(subcommand)]
    Telemetry(TelemetryCmd),
    /// This install's identity with its control plane: enroll, rotate its key, check it
    #[command(subcommand)]
    Deployment(DeploymentCmd),
    /// The deployment agent: a process apart from the engine that applies the control plane's signed
    /// desired state (image, flags) to the engine's workload and runs its allowlisted actions
    Agent(Box<AgentArgs>),
    /// Set up this install with the onboarding wizard: print a pairing code; once paired and planned, create
    /// (or adopt) what the plan lists in your cloud and enroll
    #[cfg(feature = "control-plane")]
    Init(memstore::onboard::InitArgs),
    /// Run a typed query (JSON, or @file)
    Query {
        scope: String,
        user: String,
        query: String,
    },
    /// Text search over facts
    Search {
        scope: String,
        user: String,
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
    },
    /// Many searches in one warm process (benchmarks): JSON lines in, JSON lines out
    SearchBatch { input: PathBuf, output: PathBuf },
    /// Read service: POST /query, /search, /episode and /mcp
    Serve {
        /// org, org:<org>, team:<id>, team:<org>/<team> or user:<id>; a number here is the port
        /// (`serve --local 18999`)
        #[arg(default_value = "org")]
        scope: String,
        /// The port [default: 8080]
        port: Option<u16>,
        /// Groups every caller reads as when the service does not identify callers
        groups: Option<String>,
        /// Run on this machine with no cloud and no Docker: tables, index and catalog under DIR
        /// (default ~/.ampup-memory), one caller, MCP at /mcp, bound to 127.0.0.1
        #[arg(long, value_name = "DIR", num_args = 0..=1, default_missing_value = "~/.ampup-memory")]
        local: Option<String>,
        /// Also serve every workspace side by side, each selected with x-memstore-org or ?org= (also
        /// AMPUP_MEMORY_SERVE_WORKSPACES=1)
        #[arg(long)]
        workspaces: bool,
        /// With --local: start it detached (output to DIR/logs/serve.log) and return once it is ready; nothing to do
        /// where an AmpUp Memory server already answers on the port
        #[arg(long, requires = "local")]
        background: bool,
        /// With --local: also listen on 127.0.0.1:PORT for callers with one of the org's reader or writer keys only
        /// (`apikey create --local-server`), never as this machine's admin and never without a key: for a front
        /// proxy on this machine to forward to. The Studio and /admin are not served there
        #[arg(
            long,
            value_name = "PORT",
            env = "AMPUP_MEMORY_KEYED_PORT",
            requires = "local"
        )]
        keyed_port: Option<u16>,
        /// The port, as PORT names it
        #[arg(long = "port", value_name = "PORT", conflicts_with = "port")]
        port_flag: Option<u16>,
    },
    /// What `serve --local` reads by itself, with the credentials already on this machine (no account, no webhook):
    /// `add github OWNER/REPO [--since DATE]` (its issues and pull requests, through GITHUB_TOKEN or `gh auth
    /// token`; 30 days back by default), `remove github OWNER/REPO`, `list`. A running server picks a change up
    /// within a minute and reads each source every 10 minutes
    #[command(subcommand)]
    Sources(SourcesCmd),
    /// Keep `serve --local` running in the background, started at login and again if it stops: a LaunchAgent on
    /// macOS, a systemd user unit on Linux, logging to DIR/logs/serve.log. `install [DIR] [--port p]` (again: rewrites
    /// it for this binary and restarts it), `uninstall` (stops it; the data stays), `status`, `restart`,
    /// `logs [-f] [-n lines]`
    #[command(subcommand)]
    Service(ServiceCmd),
    /// What the local server's held keys (apps paired to it from elsewhere) wrote, waiting for your approval before it
    /// joins the memory: `list`, `approve ID`, `reject ID`. Unapproved, each is dropped after AMPUP_MEMORY_HELD_DAYS
    /// (default 14) days
    #[command(subcommand)]
    Held(HeldCmd),
    /// Import ChatGPT, claude.ai or Gemini conversations, or a folder of notes, into a local memory, so it starts
    /// out knowing you
    #[command(
        long_about = "Import what you already have into a local memory (`serve --local`), so it starts out knowing you:
  chatgpt  ChatGPT's data export (Settings > Data controls > Export data): the zip, its folder, or conversations.json
  claude   claude.ai's data export (Settings > Privacy > Export data): the zip(s), their folder, or conversations.json
  gemini   Gemini Apps activity from Google Takeout (My Activity, only Gemini Apps, as JSON): the zip, its folder,
           or MyActivity.json
  folder   A folder of Markdown or text notes, such as an Obsidian vault

Each conversation (or note) becomes one episode, dated when it happened, under a stable source
(chatgpt:<conversation id>, claude:<uuid>, gemini:<chat id>, file:<folder>/<path>), so importing the same export
again adds nothing, and a conversation that grew since replaces its older text. Attachments are kept as references
by name. Where a server owns the directory, they go to it (on --port, else AMPUP_MEMORY_LOCAL_PORT, else personal
mode's port, else 8080), which keeps serving; where none does, they are written to the directory itself.

Learning from them (extraction) happens in the server afterwards, in the background, with the model saved in
<dir>/llm.json: the import says roughly what that costs, and with a paid provider asks before a big import (--yes
doesn't ask)."
    )]
    Import {
        /// What to import
        #[arg(value_enum)]
        kind: memstore::import::Kind,
        /// The export (zip, folder or JSON file), or the folder of notes
        path: PathBuf,
        /// The `serve --local` directory [default: ~/.ampup-memory]
        #[arg(long)]
        dir: Option<PathBuf>,
        /// The port the server that owns the directory serves on
        #[arg(long)]
        port: Option<u16>,
        /// Say what would be imported and what learning from it would cost; change nothing
        #[arg(long)]
        dry_run: bool,
        /// Only what happened on or after this date (2024-03-14)
        #[arg(long, value_name = "DATE")]
        since: Option<String>,
        /// At most this many conversations or notes, the newest first
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// Don't ask before a big import with a paid model
        #[arg(long, short = 'y')]
        yes: bool,
        /// Your model's price, <input>,<output> in dollars per million tokens, for the cost estimate
        #[arg(long, value_name = "IN,OUT")]
        price: Option<String>,
    },
    /// The front: a personal memory's public door (TLS or Tailscale, OAuth for cloud apps, rate limits), a process of
    /// its own in front of `serve --local --keyed-port`, which it keeps running
    #[command(long_about = memstore_front::FRONT_ABOUT)]
    Front(memstore_front::FrontFlags),
    /// Connect a cloud app to your memory through the front: open a pairing window, print the URL to add to the app,
    /// and approve it with the code its browser page shows
    #[command(long_about = memstore_front::CONNECT_ABOUT)]
    Connect(memstore_front::ConnectArgs),
    /// The apps and laptops that reach your memory through the front: `list`, `revoke NAME`, `add --laptop NAME`
    #[command(subcommand)]
    Devices(memstore_front::DevicesCmd),
    /// The front's local CA for the home network: `ca init` once, `ca export` for each device
    #[command(subcommand)]
    Ca(memstore_front::CaCmd),
    /// Personal mode, one person's memory on their own machine: `init` sets it up and starts the engine, `status`
    /// and `doctor` say how it is, `backup` and `restore` keep it, `origins` lets a browser extension in
    #[cfg(feature = "personal")]
    #[command(subcommand, long_about = memstore_front::PERSONAL_ABOUT)]
    Personal(memstore_front::PersonalCmd),
    /// Open the Studio, the web page for looking at your memory, in a browser: the local server's
    /// (`serve --local` or the service) at http://127.0.0.1:<port>/studio/
    Studio {
        /// The local server's port (else the service's, else 8080)
        #[arg(long)]
        port: Option<u16>,
    },
    /// Expire all but the last `keep` Iceberg snapshots of the system tables and a scope's tables, and delete the
    /// metadata only they named (every commit does this as it goes, and serve on a timer)
    Maintain {
        scope: String,
        #[arg(default_value_t = 10)]
        keep: usize,
        /// A `serve --local` directory, instead of the catalog the environment names (stop the server first)
        #[arg(long)]
        local: Option<PathBuf>,
    },
    /// Rewrite the system ledger into one data file, keeping every row, in one commit, then expire every older
    /// snapshot and delete the files only they referenced, so a cold read of it reads a few files instead of one
    /// per commit. Servers keep running and never wait: ledger commits landing meanwhile are carried over. Prints
    /// the rows and a checksum as read, as carried over and as committed, and commits nothing unless the new files
    /// hold exactly the rows read. Run again after an interrupted run: it finishes that one's deletes first.
    /// Logs each step (read, write, catch-up, swap, sweep) with its time to stderr. `serve` does this in its
    /// nightly maintenance window up to AMPUP_MEMORY_LEDGER_COMPACT_MAX_FILES data files; past that, run this once
    CompactLedger {
        /// Report the ledger's files now and what a compaction would leave, writing nothing
        #[arg(long)]
        dry_run: bool,
        /// A `serve --local` directory, instead of the catalog the environment names (stop the server first)
        #[arg(long)]
        local: Option<PathBuf>,
    },
    /// Register memstore's hooks and MCP server in a coding agent: `ampup-memory hooks install --harness codex`
    /// (codex, gemini, cursor, copilot, droid, qwen, hermes, kiro, devin, cline, opencode, amp, kilo or openhands;
    /// continue, zed and goose get the MCP server and skills alone; Claude Code and Grok Bot install a plugin; Aider runs through `ampup-memory aider`). `uninstall` takes them out. `ampup-memory-client hooks` is the same
    Hooks {
        /// install or uninstall
        action: String,
        #[arg(long)]
        harness: String,
        /// The memstore server, written into the hooks and MCP entry (AMPUP_MEMORY_URL otherwise, read when they run)
        #[arg(long)]
        url: Option<String>,
        /// The org whose memory the MCP entry reaches (else AMPUP_MEMORY_ORG, else the context's)
        #[arg(long)]
        org: Option<String>,
        /// Say what would change, and change nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// AmpUp Memory's skills, for an agent that reaches the memory over MCP: `ampup-memory skills export --app
    /// cursor --dir .` writes them where the agent reads skills or rules in that project (no `--dir`: prints them).
    /// `hooks install` puts them in the agent's user config itself. `skills list` names the apps
    Skills {
        /// export, list, or generate (the Claude Code and Grok plugins' skills in this checkout, from the template)
        action: String,
        /// export: the agent (`skills list` names them)
        #[arg(long)]
        app: Option<String>,
        /// export: the project to write into (else print); generate: the checkout (else the current directory)
        #[arg(long)]
        dir: Option<PathBuf>,
        /// generate: change nothing, and fail if a plugin's skills differ from the template's
        #[arg(long)]
        check: bool,
    },
    /// A coding agent's hook (`ampup-memory hooks install` registers them; the Claude Code plugin too):
    /// session-start, prompt, stop, session-end or status, reading the hook's JSON on stdin and talking to
    /// AMPUP_MEMORY_URL; `outcome good|bad [why]` rates the session's run (`/ampup-memory:outcome`). Never fails the
    /// session: errors go to stderr and it exits 0
    Hook {
        event: String,
        /// outcome: good or bad, then why
        args: Vec<String>,
        /// The agent it runs in: claude-code, codex, gemini, cursor, copilot, grok, droid, qwen, hermes, kiro,
        /// devin, cline, opencode, amp, kilo or openhands
        #[arg(long, default_value = "claude-code")]
        harness: String,
        /// outcome: the session to rate (else CLAUDE_CODE_SESSION_ID, else the one last active in this repo)
        #[arg(long)]
        session: Option<String>,
    },
    /// The server's MCP endpoint over stdio, signed in as the CLI is (`ampup-memory join`): for MCP clients
    /// that start a command, such as the Claude Code plugin. AMPUP_MEMORY_URL and AMPUP_MEMORY_TOKEN override
    Mcp {
        /// sessions: the agent's hooks open and close its sessions (as AMPUP_MEMORY_HOOKS)
        #[arg(long)]
        hooks: Option<String>,
    },
    /// Aider with the team memory: `ampup-memory aider [Aider's arguments]` opens a session and recalls (for
    /// `--message`, the advice and facts for the task) into a file Aider reads, runs `aider` (AMPUP_MEMORY_AIDER
    /// names another command), then ends the session with what Aider added to its chat history
    Aider {
        /// Aider's own arguments, passed on as they are
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Write the memory out, as the CLI reads it (the server and sign-in the hooks use): `export obsidian <DIR>`, an
    /// Obsidian vault of a note per entity with its facts and the source episodes they cite, linked. Run again into
    /// the same DIR to bring it up to date: only its own notes are rewritten or removed
    Export {
        #[command(subcommand)]
        what: memstore::hook::obsidian::ExportCmd,
    },
    /// Whether this machine's memory works: the server and whether it's up, who is signed in and until when, the
    /// org, what the memory runs there (extraction, compiling, advice and its evidence bar), and how the last hook
    /// went. Exits non-zero when the server can't be used
    Doctor,
    /// Whether a cloud project is ready for memstore, before anything is created in it: read-only checks of
    /// tools, sign-in, billing, APIs, org policies, quotas, names, egress and permissions, each PASS, WARN or FAIL
    /// with its fix. Exit 0 all pass, 1 warnings, 2 failures, 3 couldn't run
    #[command(subcommand)]
    Preflight(PreflightCmd),
    /// A support bundle for a ticket, made here and written to a directory, never sent: the engine's health,
    /// telemetry, metrics, index status and config as the agent's diagnostics read them (counts and closed
    /// sets, no memory), and a redacted summary of its logs (counts by severity, the error and warning lines
    /// with addresses, keys and emails blanked)
    SupportBundle {
        /// The engine (AMPUP_MEMORY_URL otherwise)
        #[arg(long, env = "AMPUP_MEMORY_URL")]
        engine: String,
        /// The operator's admin key, in a file (the agent's AMPUP_MEMORY_AGENT_ADMIN_KEY_FILE)
        #[arg(long, value_name = "FILE")]
        admin_key_file: Option<PathBuf>,
        /// Where to write it (default ./ampup-memory-bundle-<time>)
        #[arg(long, value_name = "DIR")]
        out: Option<PathBuf>,
        /// Read the engine's Cloud Run logs with gcloud: the project, with --region and --service
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "us-central1", requires = "project")]
        region: String,
        /// The Cloud Run service (default <name>-engine)
        #[arg(long, default_value = "memstore-engine", requires = "project")]
        service: String,
        /// Or the engine's log lines from a file (`kubectl logs … > engine.log`)
        #[arg(long, value_name = "FILE", conflicts_with = "project")]
        logs_file: Option<PathBuf>,
        /// How far back to read logs (minutes)
        #[arg(long, default_value_t = 60)]
        since_minutes: u32,
    },
    /// Read the episodes the scope schema's `extract` section names that it hasn't read yet, and commit the
    /// facts found; the rest too unless the scope's `extract` setting is false or AMPUP_MEMORY_EXTRACT_GOAL_BLIND=0.
    /// AMPUP_MEMORY_EXTRACT picks the backend (default OpenRouter, Claude Haiku 5.5)
    Extract {
        #[arg(default_value = "org")]
        scope: String,
        /// Most episodes to read in this run
        #[arg(long, default_value_t = 1000)]
        limit: usize,
        /// Print what the run would add and end, one JSON line per episode, and commit nothing
        #[arg(long)]
        dry_run: bool,
        /// Extract with this branch's schema (a workspace branch an arm's schema is set on), committing the
        /// facts there; goal-blind extraction runs on main only
        #[arg(long, default_value = memstore::MAIN)]
        branch: String,
        /// A `serve --local` directory, instead of the catalog the environment names (stop the server first)
        #[arg(long)]
        local: Option<PathBuf>,
    },
    /// Dream over the scope's open facts: end values a newer fact replaced, link facts that say the same thing and
    /// link names of one thing as aliases, per shared audience, weighing only what came in since the last pass.
    /// Writes only new rows (records, closures, links, aliases), all withdrawable as one actor. AMPUP_MEMORY_DREAM
    /// picks the backend (else AMPUP_MEMORY_EXTRACT's; default OpenRouter, Claude Haiku 5.5)
    Dream {
        #[arg(default_value = "org")]
        scope: String,
        /// Print every decision (what it would end, link and alias, with the facts and the model's reason) as
        /// JSON lines, and commit nothing
        #[arg(long)]
        dry_run: bool,
        /// Most model calls this pass (else AMPUP_MEMORY_DREAM_CALLS, default 100)
        #[arg(long)]
        calls: Option<usize>,
        /// Plan the prune instead: what memory holds twice and is no one's content (older versions of a session's
        /// note that a newer one holds whole, and passages another source holds word for word for the same readers),
        /// as JSON, with sizes and ids and no text. Needs --dry-run
        #[arg(long, requires = "dry_run")]
        prune: bool,
        /// Run no pass: print what became of the newest passes' decisions (applied at once or left waiting, then
        /// undone, dismissed or applied by a person, still waiting or released) and the rate undone and
        /// dismissed, per kind. Reads only
        #[arg(long, conflicts_with_all = ["dry_run", "prune", "calls"])]
        report: bool,
        /// How many passes --report covers, newest first (1 to 100)
        #[arg(long, default_value_t = 10, requires = "report")]
        passes: usize,
        /// Dream over the scope's skills instead: revise each imported or repository skill with new evidence from
        /// the sessions that used it, as the nightly window does (`AMPUP_MEMORY_ADVICE` picks the learning model).
        /// With --dry-run, print each revision as a JSON line and keep nothing
        #[arg(long, conflicts_with_all = ["prune", "report", "calls"])]
        skills: bool,
        /// A `serve --local` directory, instead of the catalog the environment names (stop the server first)
        #[arg(long)]
        local: Option<PathBuf>,
    },
    /// Compile the scope's skill library and their AIP step graphs (which subsumes corpus-to-skill) from the
    /// compile sources it hasn't yet, on a branch; `ampup-memory serve` does this on its own as sources come in.
    /// Uses AMPUP_MEMORY_COMPILE (or AMPUP_MEMORY_EXTRACT; default OpenRouter, Claude Opus 5.5)
    Compile {
        scope: String,
        /// Source prefixes to compile (`kb:,file:`), or `*` for every source; else the scope's
        /// `compile_sources` setting, else AMPUP_MEMORY_COMPILE_SOURCES
        #[arg(long)]
        sources: Option<String>,
        #[arg(long, default_value = memstore::MAIN)]
        branch: String,
        /// At most this many sources this time
        #[arg(long, default_value_t = 100_000)]
        limit: usize,
        /// What the sources are, over the scope's compile_kind and compile_kinds settings (else
        /// AMPUP_MEMORY_COMPILE_KIND): errors (error reports), changes (pull requests, tickets, commits: one skill
        /// per procedure they repeat, not one per change), or conversations (meetings, chat threads, email: one
        /// skill per procedure that recurs in them). Switching a library to changes or conversations compiles it
        /// again from the sources
        #[arg(long)]
        kind: Option<String>,
        /// Compile nothing: list the skills an older prompt compiled whose sources the current compile has
        /// read since (folded into the current skills, or no procedure at all), and the documents compiled
        /// under goals/ before skills were per scope. With --apply, retire them on main (every version,
        /// kept in the ledger, gone for readers) and write their audiences' indexes again
        #[arg(long)]
        retire: bool,
        /// With --retire: retire what it lists
        #[arg(long, requires = "retire")]
        apply: bool,
        /// With --retire: a file of the skills to keep, one slug per line (`#` comments): every other skill is
        /// retired too, whatever prompt compiled it, and every skill it names stays
        #[arg(long, requires = "retire")]
        keep: Option<PathBuf>,
        /// A `serve --local` directory, instead of the catalog the environment names (stop the server first)
        #[arg(long)]
        local: Option<PathBuf>,
    },
    /// Run a team's lenses over the org (docs/PLAN_TEAM_LENSES.md): each reads the org episodes it selects with the
    /// team schema and writes its facts into the org scope, tagged `lens-<team>`, read only through the team.
    /// Lenses run in the file's order; an episode an earlier one read is not read again. A lens reads all it selects,
    /// unless named with --judge-lens: then an episode its filter doesn't keep is read only if the relevance judge
    /// (the decisions model on extraction's route) finds it relevant; one it skips is recorded, one it doesn't answer
    /// for stays undecided. Resumable; a second run reads
    /// nothing. Uses AMPUP_MEMORY_EXTRACT; AMPUP_MEMORY_EXTRACT_PRICE turns tokens into dollars
    LensRun {
        /// The org scope the lenses read (`org:<org>`)
        scope: String,
        /// The team the lenses are for
        #[arg(long)]
        team: String,
        /// A JSON file of lenses: one, a list, or the console's team (`GET /orgs/:org/teams/:team`)
        #[arg(long)]
        lenses: PathBuf,
        /// The team schema: a built-in's name or a JSON file. Default: the team scope's schema
        #[arg(long)]
        schema: Option<String>,
        /// At most this many episodes per lens this run
        #[arg(long, default_value_t = 100)]
        max_episodes: usize,
        /// Stop a lens once this many dollars are spent (needs AMPUP_MEMORY_EXTRACT_PRICE)
        #[arg(long)]
        max_usd: Option<f64>,
        /// Judge relevance for this lens (its id; repeatable). Judge only where most of what a lens selects is
        /// off-team: a wrong skip loses facts (docs/PLAN_TEAM_LENSES.md, step 3)
        #[arg(long = "judge-lens")]
        judge_lens: Vec<String>,
        /// A `serve --local` directory, instead of the catalog the environment names (stop the server first)
        #[arg(long)]
        local: Option<PathBuf>,
    },
    /// Count what a team's lenses would read in the org (docs/PLAN_TEAM_LENSES.md): the org episodes each lens's
    /// connector names, those its team schema reads, those already decided under the lens's key, those its filter
    /// keeps and those left to judge, with tokens and dollars estimated from a sample of bodies. Reads and writes
    /// nothing else. Uses AMPUP_MEMORY_EXTRACT (for the prompts) and AMPUP_MEMORY_EXTRACT_PRICE
    LensDryRun {
        /// The org scope the lenses read (`org:<org>`)
        scope: String,
        /// The team the lenses are for
        #[arg(long)]
        team: String,
        /// A JSON file of lenses: one, a list, or the console's team (`GET /orgs/:org/teams/:team`)
        #[arg(long)]
        lenses: PathBuf,
        /// The team schema: a built-in's name or a JSON file. Default: the team scope's schema
        #[arg(long)]
        schema: Option<String>,
        /// Bodies read per lens to estimate tokens
        #[arg(long, default_value_t = 200)]
        sample: usize,
        /// Ask the relevance judge about this many of each --judge-lens lens's episodes left to judge (writes nothing
        /// to the store)
        #[arg(long, default_value_t = 0, requires = "judge_lens")]
        judge: usize,
        /// A lens to judge a sample of (its id; repeatable)
        #[arg(long = "judge-lens")]
        judge_lens: Vec<String>,
        /// With --judge: a directory for each lens's judged episodes, `<lens>.label.jsonl` (id, source, the text the
        /// judge read: to label blind) and `<lens>.scores.jsonl` (id, likelihood)
        #[arg(long, requires = "judge")]
        judge_out: Option<PathBuf>,
        /// A `serve --local` directory, instead of the catalog the environment names
        #[arg(long)]
        local: Option<PathBuf>,
    },
    /// Read the history the scope schema's `extract` section names with what the schema offers now: episodes
    /// no version of it read are read whole, those an earlier version read are asked only what was added since.
    /// Newest first, resumable; a second run reads nothing. Uses AMPUP_MEMORY_EXTRACT;
    /// AMPUP_MEMORY_EXTRACT_PRICE=<$/M in>,<$/M out> turns tokens into dollars
    Backfill {
        scope: String,
        /// Count the episodes and estimate tokens and dollars; read nothing
        #[arg(long)]
        dry_run: bool,
        /// At most this many episodes this run
        #[arg(long, default_value_t = 1000)]
        max_episodes: usize,
        /// Stop once this many dollars are spent (needs AMPUP_MEMORY_EXTRACT_PRICE)
        #[arg(long)]
        max_usd: Option<f64>,
        /// A `serve --local` directory, instead of the catalog the environment names (stop the server first)
        #[arg(long)]
        local: Option<PathBuf>,
    },
    /// Learn advice from the scope's rewarded runs (`record_run`, `reward_run`): sort them into situations,
    /// then write a note per situation with enough runs that went wrong, served by `get_advice`
    Advice {
        scope: String,
        /// Who may read the advice, as ACL entries (`*`: everyone in the scope)
        #[arg(long, value_delimiter = ',', default_value = "*")]
        acl: Vec<String>,
        /// Runs that went wrong a situation needs before it gets a note
        #[arg(long, default_value_t = 2)]
        min_wrong: usize,
        /// A `serve --local` directory, instead of the catalog the environment names (stop the server first)
        #[arg(long)]
        local: Option<PathBuf>,
    },
    /// A dry run of aggressive advice merging over an export of a map's situations (a JSON list of
    /// `{key, when, note?, seeded?, pinned?, conversation?, runs?, repo?}`): the candidate pairs, the confirming
    /// model's verdicts, the groups and each merged note's items, printed as JSON; nothing is written anywhere. For a
    /// deployment that doesn't run this engine yet; one that does answers `/admin {op: "merge_advice"}`
    AdviceMergePlan {
        input: PathBuf,
        /// Ask no model: the candidate pairs alone
        #[arg(long)]
        no_ask: bool,
    },
    /// Runs for advice to learn from: `runs load` records a file of them, scored or not, in one batch
    #[command(subcommand)]
    Runs(RunsCmd),
    /// The weekly digest each active person is mailed: `preview` renders one without sending it, `send` sends a
    /// week's now (each person's once, as `serve` does from Monday on)
    #[command(subcommand)]
    Digest(DigestCmd),
    /// The training log (`AMPUP_MEMORY_TRAIN_LOG`): every model call kept whole, so a smaller model can be trained on
    /// it. `sweep` removes what the memory has since forgotten; `export` writes training examples
    #[command(subcommand)]
    TrainLog(TrainLogCmd),
    /// The answer log: what agents asked this memory and the facts their answers cited (`log_answer`), newest
    /// first, as JSON lines
    QaLog {
        scope: String,
        /// A `serve --local` directory, instead of the catalog the environment names (stop the server first)
        #[arg(long)]
        local: Option<PathBuf>,
    },
    /// Take back facts, for every reader: one by id, or every commit an extractor made so far (an actor prefix
    /// from the ledger, such as extract:<model>@g1/schema:<name>@v2, or a dreamer's, dream:<model>@s2). A withdrawn
    /// extractor's episodes are read again by the next extraction, summaries citing its facts are redone by the next
    /// aggregation, and a withdrawn dreamer's endings, links and aliases are gone. Many facts by id: --facts-file,
    /// one id a line
    RetractFacts {
        scope: String,
        #[arg(
            long,
            conflicts_with_all = ["extractor", "facts_file"],
            required_unless_present_any = ["extractor", "facts_file"]
        )]
        fact: Option<String>,
        /// A file of fact ids, one a line: each is retracted, and only it, a thousand to a commit
        #[arg(long, value_name = "FILE", conflicts_with = "extractor")]
        facts_file: Option<PathBuf>,
        #[arg(long)]
        extractor: Option<String>,
        /// A `serve --local` directory, retracted with its server stopped (an extractor's commits need that)
        #[arg(long, conflicts_with = "local_server")]
        local: Option<PathBuf>,
        /// A running local server, on its own port (default, when the environment names no catalog: this
        /// machine's, http://127.0.0.1:8080 or AMPUP_MEMORY_LOCAL_PORT); it keeps serving, and stops serving the fact
        #[arg(long, value_name = "URL")]
        local_server: Option<String>,
    },
    /// Merge one subject into another, for every reader: its facts move under the survivor with their sources,
    /// refs to it now name the survivor, its name becomes the survivor's alias, and the old rows are retracted.
    /// One pair on the command line, or many from a file of `from<TAB>into` lines
    MergeSubjects {
        scope: String,
        /// The subject that goes (topic:avatar_voice_ui)
        #[arg(required_unless_present = "plan", conflicts_with = "plan")]
        from: Option<String>,
        /// The subject that stays (topic:avatar_voice_selector)
        #[arg(required_unless_present = "plan", conflicts_with = "plan")]
        into: Option<String>,
        /// A file of `from<TAB>into` lines, merged in order
        #[arg(long)]
        plan: Option<PathBuf>,
        /// A `serve --local` directory, instead of the catalog the environment names (stop the server first)
        #[arg(long)]
        local: Option<PathBuf>,
    },
    /// Summarise what the schema's extracted facts add up to, per subject (item statuses, element scores,
    /// flags), as its `extract.aggregates` says
    Aggregate {
        #[arg(default_value = "org")]
        scope: String,
        /// Every subject now, not only those with a full batch or a long wait
        #[arg(long)]
        now: bool,
        /// Only this subject (deal:hs-1234567890)
        #[arg(long)]
        subject: Option<String>,
        /// Print what the run would write, one JSON line per subject, and commit nothing
        #[arg(long)]
        dry_run: bool,
        /// A `serve --local` directory, instead of the catalog the environment names (stop the server first)
        #[arg(long)]
        local: Option<PathBuf>,
    },
    /// Fill missing fact quotes from their source episodes
    BackfillQuotes {
        scope: String,
        /// Recompute quotes that are already there
        #[arg(long, env = "AMPUP_MEMORY_BACKFILL_REDO")]
        redo: bool,
    },
    /// Load the embedding model and embed some text: checks an image's baked-in model, and fetches the local
    /// model ahead of going offline (`ampup-memory embed warmup`)
    Embed {
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
    },
    /// Datasets in GCS (AMPUP_MEMORY_DATASETS): list, fetch on demand, publish
    #[command(subcommand)]
    Dataset(DatasetCmd),
    /// Engine checks (spec M7)
    #[command(subcommand)]
    Check(CheckCmd),
    /// Workspaces: isolated, disposable memories, served side by side and read pinned to a snapshot
    #[command(subcommand)]
    Workspace(WorkspaceCmd),
    #[command(flatten)]
    People(memstore::people::cli::PeopleCmd),
    /// The control plane's API: orgs, deployments, desired versions, members, audit, releases (docs/cloud-cli.md)
    #[cfg(feature = "control-plane")]
    Cloud(memstore::cloud::CloudArgs),
}

#[derive(Subcommand)]
enum PreflightCmd {
    /// A GCP project: run it as the project's admin, from Cloud Shell or any shell with gcloud signed in
    Gcp {
        /// The project memstore will run in
        #[arg(long)]
        project: String,
        /// The region
        #[arg(long, default_value = "us-central1")]
        region: String,
        /// Which IAM template you will apply: byoc (the vendor builds the network) or byovpc (you bring a subnet)
        #[arg(long, value_enum, default_value = "byoc")]
        variant: memstore::preflight::Variant,
        /// Where the engine runs
        #[arg(long, value_enum, default_value = "cloud-run")]
        runtime: memstore::preflight::Runtime,
        /// The templates' `name`: the prefix of every resource
        #[arg(long, default_value = memstore::provision::NAME)]
        name: String,
        /// The memory bucket the template will create (default <project>-memstore)
        #[arg(long)]
        bucket: Option<String>,
        /// The vendor's GCP customer id (C0…), from the guide, for the domain-restricted-sharing check
        #[arg(long, value_name = "C0...")]
        vendor_customer_id: Option<String>,
        /// The control plane the agent will reach, for the egress check
        #[arg(long, env = "AMPUP_MEMORY_CONTROL_PLANE_URL")]
        control_plane: Option<String>,
        /// The image registry host the nodes will pull from, for the egress check
        #[arg(long, value_name = "HOST")]
        image_registry: Option<String>,
        /// Check the running install instead: the engine, its IAM, health, image signature, the data stores
        /// and the enrollment
        #[arg(long)]
        installed: bool,
        /// With --installed: the vendor's cosign public key (PEM), to verify the running image's signature
        #[arg(long, value_name = "FILE", requires = "installed")]
        cosign_key: Option<PathBuf>,
        /// With --installed: the deployment credential (default ~/.ampup-memory/deployment.json)
        #[arg(long, value_name = "FILE", requires = "installed")]
        credential: Option<PathBuf>,
        /// With --installed: where the image signatures live when not beside the image (the agent's
        /// AMPUP_MEMORY_AGENT_SIGNATURE_REPOSITORY)
        #[arg(long, value_name = "REPOSITORY", requires = "cosign_key")]
        signature_repository: Option<String>,
        /// With --installed: verify this image (repository@sha256:…) instead of the one the engine runs
        #[arg(long, value_name = "REPO@DIGEST", requires = "cosign_key")]
        image: Option<String>,
        /// One JSON object on stdout instead of the report (commands aren't echoed)
        #[arg(long)]
        json: bool,
        /// Print what each check reads, when it fails and its fix, as Markdown, and check nothing
        #[arg(long)]
        explain: bool,
    },
}

#[derive(Subcommand)]
enum EpisodeTypeCmd {
    /// Every episode type: its format, the sources it claims, its catalog's size
    List,
    /// One type's catalog (checked like a schema), its item types and the predicates the engine writes
    Show { name: String },
    /// Split a body file into the units a model reads and facts cite; with --quote, the unit a quote cites
    Units {
        /// The episode type, or `auto` to pick it from --source
        name: String,
        file: String,
        /// The episode's source (used by `auto`)
        #[arg(long, default_value = "")]
        source: String,
        #[arg(long)]
        quote: Option<String>,
    },
}

#[derive(clap::Subcommand)]
enum SchemaCmd {
    /// The built-in schemas
    List,
    /// A scope's schema on a branch
    Get {
        scope: String,
        #[arg(long, default_value = memstore::MAIN)]
        branch: String,
        /// A `serve --local` directory, instead of the catalog the environment names (stop the server first)
        #[arg(long)]
        local: Option<PathBuf>,
    },
    /// Commit a scope's schema (a built-in name or a JSON file), its `extract` section included
    Set {
        scope: String,
        schema: String,
        #[arg(long, default_value = memstore::MAIN)]
        branch: String,
        /// Allow a breaking change on main (the version must also be higher), or in a proposal (`--propose`)
        #[arg(long)]
        breaking: bool,
        /// Make every check the set would (the breaking-change check too) and commit nothing
        #[arg(long)]
        dry_run: bool,
        /// For a scope whose entities have owners: stage it on `--branch` (else `schema/<name>-v<version>`) and
        /// propose it to them; their approval, or an org admin's, publishes it to main
        #[arg(long)]
        propose: bool,
        /// A `serve --local` directory, instead of the catalog the environment names (stop the server first)
        #[arg(long)]
        local: Option<PathBuf>,
    },
    /// Check a schema (a built-in name or a JSON file) without a catalog; prints its summary
    Check { schema: String },
}

/// `ampup-memory service`: the local server kept running in the background.
#[derive(Subcommand)]
enum ServiceCmd {
    /// Install the service and start it (again: rewrite it for this binary and restart it). The model it learns
    /// with is this environment's key (OPENROUTER_API_KEY, ANTHROPIC_API_KEY, OPENAI_API_KEY or AMPUP_MEMORY_LLM*),
    /// kept in DIR/llm.json, readable by you alone, never in the service's file; at a terminal with none set and
    /// none chosen before, it asks
    Install {
        /// Where the memory lives
        #[arg(value_name = "DIR", default_value = "~/.ampup-memory")]
        dir: String,
        /// The port it serves on, on 127.0.0.1 (the hooks call 8080 unless AMPUP_MEMORY_URL says otherwise)
        #[arg(long, default_value_t = memstore::service::PORT)]
        port: u16,
    },
    /// Save the model this environment names in DIR/llm.json, as `install` does, without installing the service:
    /// a key (OPENROUTER_API_KEY, ANTHROPIC_API_KEY, OPENAI_API_KEY) or AMPUP_MEMORY_LLM*. `serve --local`, the
    /// service and the server a coding agent's session starts all learn with it. Prints what it saved (never the
    /// key); nothing where the environment names no model
    SaveModel {
        /// Where the memory lives
        #[arg(value_name = "DIR", default_value = "~/.ampup-memory")]
        dir: String,
    },
    /// Stop the service and remove it. The data stays
    Uninstall,
    /// Whether it is installed and running: its pid, port, data, log, and whether it answers. Exits non-zero
    /// when it isn't installed or doesn't answer
    Status,
    /// Restart it (after changing DIR/llm.json, say)
    Restart,
    /// Its log (DIR/logs/serve.log)
    Logs {
        /// Keep printing what it writes
        #[arg(short, long)]
        follow: bool,
        /// How many lines to print first
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: usize,
    },
}

#[derive(Subcommand)]
enum DeploymentCmd {
    /// Trade a one-time enrollment token for this install's id; the new private key stays here
    Enroll {
        control_plane: String,
        token: String,
        /// Where to keep the credential (AMPUP_MEMORY_DEPLOYMENT_CREDENTIAL, else ~/.ampup-memory/deployment.json)
        #[arg(long)]
        credential: Option<PathBuf>,
    },
    /// Replace the key, registering the new one with a request the old one signs
    Rotate {
        #[arg(long)]
        credential: Option<PathBuf>,
    },
    /// Send payloads (JSON lines, `-` for stdin; what `GET /telemetry` shows) to the control plane, signed
    Send {
        file: String,
        #[arg(long)]
        credential: Option<PathBuf>,
    },
    /// Ask the control plane who this install is (a signed request)
    Whoami {
        #[arg(long)]
        credential: Option<PathBuf>,
    },
    /// Tell the control plane this install is being removed: it revokes the deployment, whose
    /// credential then stops working (a CloudFormation stack's delete runs this)
    Retire {
        #[arg(long)]
        credential: Option<PathBuf>,
    },
}

#[derive(clap::Args)]
struct AgentArgs {
    /// The deployment credential (AMPUP_MEMORY_DEPLOYMENT_CREDENTIAL, else ~/.ampup-memory/deployment.json)
    #[arg(long)]
    credential: Option<PathBuf>,
    /// Where the agent keeps the generation it applied and the actions it ran (default: beside the
    /// telemetry spool, `agent.state.json`)
    #[arg(long, env = "AMPUP_MEMORY_AGENT_STATE")]
    state: Option<PathBuf>,
    /// The Kubernetes Secret the credential is mounted from, read-only (an AWS stack's memstore-deployment):
    /// rotate_key keeps the new key beside the state file, then writes it to this Secret. Unset: the credential
    /// file is rotated in place
    #[arg(long, env = "AMPUP_MEMORY_AGENT_CREDENTIAL_SECRET")]
    credential_secret: Option<String>,
    /// The engine's telemetry mirror, on a volume shared with it: lets drain_spool and clear_spool act
    #[arg(long, env = "AMPUP_MEMORY_TELEMETRY_MIRROR")]
    telemetry_mirror: Option<PathBuf>,
    /// The control plane's public key (base64), when the credential doesn't pin it
    #[arg(long, env = "AMPUP_MEMORY_CONTROL_PLANE_KEY")]
    control_plane_key: Option<String>,
    /// With no key pinned (credential or --control-plane-key), trust the one /v1/whoami gives on first
    /// use and keep it; its fingerprint is logged for you to check
    #[arg(long, env = "AMPUP_MEMORY_AGENT_TOFU", action = clap::ArgAction::SetTrue,
          value_parser = clap::builder::BoolishValueParser::new())]
    trust_control_plane_key_on_first_use: bool,
    /// Where the engine runs: kubernetes (cloud-run and snowflake are not built yet)
    #[arg(long, env = "AMPUP_MEMORY_AGENT_TARGET", default_value = "kubernetes")]
    target: String,
    /// The image repository the engine runs from; the control plane names only a tag and a digest
    #[arg(long, env = "AMPUP_MEMORY_AGENT_IMAGE_REPOSITORY")]
    image_repository: String,
    /// The embeddings backends the control plane may switch the engine to (comma-separated: local, openai,
    /// openrouter). None by default: a switch to an API sends the deployment's text to that vendor
    #[arg(
        long,
        env = "AMPUP_MEMORY_AGENT_EMBED_PROVIDERS",
        value_delimiter = ','
    )]
    embed_providers: Vec<String>,
    /// Report workload drift, or repair it within maintenance windows (a local operator choice)
    #[arg(
        long,
        env = "AMPUP_MEMORY_AGENT_DRIFT_MODE",
        value_enum,
        default_value = "report"
    )]
    drift_mode: memstore::agent::DriftMode,
    /// The engine's namespace (default: the agent's own)
    #[arg(long, env = "AMPUP_MEMORY_AGENT_NAMESPACE")]
    namespace: Option<String>,
    /// The engine's Deployment
    #[arg(
        long,
        env = "AMPUP_MEMORY_AGENT_DEPLOYMENT",
        default_value = "memstore"
    )]
    deployment: String,
    /// The engine's container in it
    #[arg(long, env = "AMPUP_MEMORY_AGENT_CONTAINER", default_value = "memstore")]
    container: String,
    /// More Deployments running the same engine (cells), given the same version and flags (comma-separated)
    #[arg(
        long,
        env = "AMPUP_MEMORY_AGENT_ALSO_DEPLOYMENTS",
        value_delimiter = ','
    )]
    also_deployments: Vec<String>,
    /// The Kubernetes API, instead of the in-cluster one (https, or http to this machine only)
    #[arg(long, env = "AMPUP_MEMORY_AGENT_KUBE_API", hide = true)]
    kube_api: Option<String>,
    /// The engine's health: `/healthz`, or `/telemetry` with --health-token-file (default:
    /// http://<deployment>.<namespace>.svc:8080/healthz)
    #[arg(long, env = "AMPUP_MEMORY_AGENT_HEALTH_URL")]
    health_url: Option<String>,
    /// An admin key for --health-url, read from this file
    #[arg(long, env = "AMPUP_MEMORY_AGENT_HEALTH_TOKEN_FILE")]
    health_token_file: Option<PathBuf>,
    /// The engine, for support diagnostics (default: the origin of --health-url)
    #[arg(long, env = "AMPUP_MEMORY_AGENT_ENGINE_URL")]
    engine_url: Option<String>,
    /// The operator's admin key for the engine, read from this file: support diagnostics read
    /// /telemetry and /metrics with it, and support sessions are written to the engine's audit with it
    #[arg(long, env = "AMPUP_MEMORY_AGENT_ADMIN_KEY_FILE")]
    admin_key_file: Option<PathBuf>,
    /// Seconds between looks at an open support session
    #[arg(
        long,
        env = "AMPUP_MEMORY_AGENT_SUPPORT_POLL_SECONDS",
        default_value_t = 5
    )]
    support_poll_seconds: u64,
    /// Seconds between rounds (each give or take a fifth)
    #[arg(long, env = "AMPUP_MEMORY_AGENT_POLL_SECONDS", default_value_t = 30)]
    poll_seconds: u64,
    /// Seconds a rollout may take before it is rolled back. Longer than a rollout Kubernetes still counts as
    /// progressing (`progressDeadlineSeconds`, e.g. 900): an engine is ready only once the ledger has
    /// loaded (minutes cold) and the required serving data has warmed, and
    /// a stall is caught as `rollout_stalled` anyway
    #[arg(
        long,
        env = "AMPUP_MEMORY_AGENT_ROLLOUT_TIMEOUT_SECONDS",
        default_value_t = 1200
    )]
    rollout_timeout_seconds: u64,
    /// Seconds a rolled-out engine has to answer healthy before it is rolled back
    #[arg(
        long,
        env = "AMPUP_MEMORY_AGENT_HEALTH_TIMEOUT_SECONDS",
        default_value_t = 120
    )]
    health_timeout_seconds: u64,
    /// The PEM public key (P-256) an image's cosign signature must verify with before it is run
    #[arg(long, env = "AMPUP_MEMORY_AGENT_COSIGN_KEY")]
    cosign_key: Option<PathBuf>,
    /// With no --cosign-key, run images with no signature check (warned of at start and each upgrade).
    /// Without either, no upgrade is applied
    #[arg(long, env = "AMPUP_MEMORY_AGENT_ALLOW_UNSIGNED", action = clap::ArgAction::SetTrue,
          value_parser = clap::builder::BoolishValueParser::new())]
    allow_unsigned_images: bool,
    /// How signatures are read from the registry: gcp-metadata, ecr, anonymous or none (default:
    /// gcp-metadata for *-docker.pkg.dev and gcr.io, ecr for *.dkr.ecr.<region>.amazonaws.com, else anonymous)
    #[arg(long, env = "AMPUP_MEMORY_AGENT_REGISTRY_AUTH")]
    registry_auth: Option<String>,
    /// The registry's API, instead of https://<the repository's host> (https, or http to this machine)
    #[arg(long, env = "AMPUP_MEMORY_AGENT_REGISTRY_URL", hide = true)]
    registry_url: Option<String>,
    /// The GCE metadata server's host
    #[arg(long, env = "GCE_METADATA_HOST", hide = true)]
    metadata_host: Option<String>,
    /// The repository the images' cosign signatures are in, when they were signed with
    /// COSIGN_REPOSITORY (default: the image repository)
    #[arg(long, env = "AMPUP_MEMORY_AGENT_SIGNATURE_REPOSITORY")]
    signature_repository: Option<String>,
    /// One round, then exit
    #[arg(long)]
    once: bool,
}

#[derive(Subcommand)]
enum HeldCmd {
    /// What waits for approval, oldest first
    List {
        /// The local server, on its own port (default: this machine's, http://127.0.0.1:8080 or
        /// AMPUP_MEMORY_LOCAL_PORT)
        #[arg(long, value_name = "URL")]
        local_server: Option<String>,
        /// As JSON
        #[arg(long)]
        json: bool,
    },
    /// Write it into the memory, as if you had, dated when the app sent it and naming the app
    Approve {
        id: String,
        #[arg(long, value_name = "URL")]
        local_server: Option<String>,
    },
    /// Drop it unwritten
    Reject {
        id: String,
        #[arg(long, value_name = "URL")]
        local_server: Option<String>,
    },
    /// Approve an app's writes automatically, each checked first (none: show which apps' are)
    Auto {
        /// on or off
        #[arg(value_parser = ["on", "off"])]
        state: Option<String>,
        /// The app: its held key's name, with or without `oauth_` (default: every app)
        #[arg(long, value_name = "NAME")]
        app: Option<String>,
        #[arg(long, value_name = "URL")]
        local_server: Option<String>,
    },
}

#[derive(Subcommand)]
enum SourcesCmd {
    /// Read a source from now on
    Add {
        /// What kind of source
        #[arg(value_parser = clap::builder::PossibleValuesParser::new(memstore::sources::KINDS))]
        kind: String,
        /// What to read: OWNER/REPO for github
        target: String,
        /// Read what changed since this date (YYYY-MM-DD or RFC 3339; default 30 days back)
        #[arg(long)]
        since: Option<String>,
        /// The `serve --local` directory
        #[arg(long, default_value = "~/.ampup-memory")]
        dir: String,
    },
    /// Stop reading a source (what it wrote stays in memory)
    Remove {
        #[arg(value_parser = clap::builder::PossibleValuesParser::new(memstore::sources::KINDS))]
        kind: String,
        target: String,
        #[arg(long, default_value = "~/.ampup-memory")]
        dir: String,
    },
    /// The sources read, how many records each has sent, when it was last read and any error
    List {
        #[arg(long, default_value = "~/.ampup-memory")]
        dir: String,
    },
}

#[derive(Subcommand)]
enum TelemetryCmd {
    /// The contract's JSON schema: every field a payload may hold
    Schema,
    /// Check payloads (JSON lines, `-` for stdin) against the contract: refuses any field it lacks
    Check { file: String },
}

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
struct IndexArgs {
    #[command(subcommand)]
    cmd: Option<IndexCmd>,
    /// The scope to bring up to date
    scope: Option<String>,
    /// Don't update: wait until the indexes cover the head (as a server updates them)
    #[arg(long)]
    wait: bool,
    /// With --wait: this branch's head only
    #[arg(long)]
    branch: Option<String>,
    /// With --wait: give up after this many seconds
    #[arg(long, default_value_t = 600)]
    timeout: u64,
    /// A `serve --local` directory, instead of the catalog the environment names (stop the server first)
    #[arg(long)]
    local: Option<PathBuf>,
}

#[derive(Subcommand)]
enum IndexCmd {
    /// The heads each index covers, the scope's heads, the tail not indexed yet, and the configuration
    Status { scope: String },
    /// Build the indexes from the tables into an empty location
    Rebuild {
        scope: String,
        #[arg(long)]
        to: String,
    },
    /// Compare the incremental indexes with a rebuild (into a temporary location, unless --against one);
    /// fails on any difference
    Verify {
        scope: String,
        #[arg(long)]
        against: Option<String>,
    },
    /// Every index of the scope in the index location, with its configuration and size
    List { scope: String },
    /// Delete an index of another configuration (a directory `index list` shows)
    Drop { scope: String, dir: String },
}

#[derive(Clone, Subcommand)]
enum DigestCmd {
    /// Print a person's digest of a week (its subject and text), sending nothing; `--html` writes the HTML part
    Preview {
        /// The person, by email
        #[arg(long)]
        person: String,
        /// The org (from the directory); without it, a `serve --local` store's own scope
        #[arg(long)]
        org: Option<String>,
        /// `last`, `this`, an ISO week (2026-W46) or any day in it (2026-11-12)
        #[arg(long, default_value = "last")]
        week: String,
        /// Without --org, the groups the person reads as (a `serve --local` caller's: local)
        #[arg(long, value_delimiter = ',', default_value = "local")]
        groups: Vec<String>,
        /// Write the HTML part to this file
        #[arg(long)]
        html: Option<PathBuf>,
        /// Print what the digest holds as JSON instead
        #[arg(long)]
        json: bool,
        /// Ask this running server (its `/digest/preview`; `AMPUP_MEMORY_TOKEN` as the bearer, if set): a
        /// `serve --local` one previews anyone's, another the caller's own or, for an org admin, a member's
        #[arg(long, conflicts_with = "local")]
        server: Option<String>,
        /// A `serve --local` directory (stopped), instead of the catalog the environment names
        #[arg(long)]
        local: Option<PathBuf>,
    },
    /// Send a week's digests now through the mail the environment configures: each active, subscribed person's,
    /// once (a digest already sent isn't sent again)
    Send {
        #[arg(long)]
        org: Option<String>,
        #[arg(long, default_value = "last")]
        week: String,
        /// Only this person's
        #[arg(long)]
        person: Option<String>,
        #[arg(long, value_delimiter = ',', default_value = "local")]
        groups: Vec<String>,
        /// A `serve --local` directory (stop the server first)
        #[arg(long)]
        local: Option<PathBuf>,
    },
}

impl DigestCmd {
    fn local(&self) -> Option<&PathBuf> {
        match self {
            DigestCmd::Preview { local, .. } | DigestCmd::Send { local, .. } => local.as_ref(),
        }
    }
}

/// A digest preview as `/digest/preview` answers it, printed (or its JSON), its HTML written to `html`.
fn show_digest(
    v: &serde_json::Value,
    week: memstore::digest::Week,
    json: bool,
    html: Option<&std::path::Path>,
) -> Result<()> {
    let (d, r, unsubscribed, sent) = memstore::digest::Preview::from_json(v)?;
    let person = d["person"].as_str().unwrap_or_default();
    let active = d["sessions"].as_u64().unwrap_or(0) + d["runs"].as_u64().unwrap_or(0) > 0;
    if json {
        println!("{}", serde_json::to_string_pretty(&d)?);
    } else if !active {
        println!(
            "No digest: {person} had no sessions or runs in {} ({}), so none is sent.",
            week.label(),
            week.span()
        );
    } else {
        if unsubscribed {
            println!("({person} unsubscribed: none is sent.)\n");
        }
        if let Some(s) = &sent {
            println!("(This week's digest: {s}.)\n");
        }
        println!("Subject: {}\n\n{}", r.subject, r.text);
    }
    if let Some(f) = html {
        std::fs::write(f, &r.html)?;
        eprintln!("HTML part written to {}", f.display());
    }
    Ok(())
}

/// `memstore digest preview --server`: the preview a running server renders.
async fn digest_from_server(c: &DigestCmd) -> Result<()> {
    let DigestCmd::Preview {
        person,
        org,
        week,
        html,
        json,
        server: Some(server),
        ..
    } = c
    else {
        anyhow::bail!("not a server preview");
    };
    let w = memstore::digest::Week::parse(week, memstore::now_micros())?;
    let mut req = reqwest::Client::new()
        .post(format!("{}/digest/preview", server.trim_end_matches('/')))
        .json(&serde_json::json!({"person": person, "week": week}));
    if let Ok(t) = std::env::var("AMPUP_MEMORY_TOKEN")
        && !t.trim().is_empty()
    {
        req = req.bearer_auth(t.trim());
    }
    if let Some(o) = org {
        req = req.header("x-memstore-org", o);
    }
    let r = req.send().await?;
    let status = r.status();
    let v: serde_json::Value = r.json().await?;
    anyhow::ensure!(
        status.is_success(),
        "{server} answered {status}: {}",
        v["error"].as_str().unwrap_or_default()
    );
    show_digest(&v, w, *json, html.as_deref())
}

/// `memstore digest`.
async fn digest(store: &Store, c: &DigestCmd) -> Result<()> {
    use memstore::digest::{self, Week};
    match c {
        DigestCmd::Preview {
            person,
            org,
            week,
            groups,
            html,
            json,
            ..
        } => {
            let week = Week::parse(week, memstore::now_micros())?;
            let p = digest::preview(store, org.as_deref(), person, week, groups).await?;
            show_digest(&p.json(), week, *json, html.as_deref())?;
        }
        DigestCmd::Send {
            org,
            week,
            person,
            groups,
            ..
        } => {
            let week = Week::parse(week, memstore::now_micros())?;
            let r =
                digest::send_now(store, org.as_deref(), week, groups, person.as_deref()).await?;
            println!("{}", serde_json::to_string(&r)?);
        }
    }
    Ok(())
}

#[derive(Clone, Subcommand)]
enum RunsCmd {
    /// Record runs from a JSON-lines file, one `{task, trace, used?, outcome?, advice?, reward?, reason?}` a line
    /// (the items `POST /runs {runs: [...]}` takes; a `goal` is accepted and ignored), as one batch: every line
    /// is checked before any is written, then the traces go in one commit and the answer-log entries, with their
    /// rewards, in another.
    /// Prints the run ids in the file's order. The way to load historical runs whose outcomes are known
    Load {
        scope: String,
        file: PathBuf,
        /// The person the runs are, `user` (or `user:group,...`, the groups the facts they used are read as):
        /// their traces are readable by them alone. Needed unless --local, whose runs are by default its one
        /// caller's, as `serve --local` records them
        #[arg(long = "as", value_name = "USER")]
        as_user: Option<String>,
        /// With --local and no --as: the groups `serve --local` was given (default `local`)
        #[arg(long, value_delimiter = ',')]
        groups: Vec<String>,
        /// Import the runs as the org's, graded elsewhere, under this label (`import:<label>`) instead of as a
        /// person: each line comes with its reward, and loading the file again records nothing new
        #[arg(long, value_name = "LABEL", conflicts_with = "as_user")]
        import: Option<String>,
        /// With --import: who reads the imported traces (`user:<id>`, `group:<group>`; never `*`). Needed unless
        /// --local, whose imports are kept to its groups
        #[arg(long, value_delimiter = ',', requires = "import")]
        acl: Vec<String>,
        /// A `serve --local` directory, instead of the catalog the environment names (stop the server first)
        #[arg(long)]
        local: Option<PathBuf>,
    },
}

#[derive(Clone, Subcommand)]
enum TrainLogCmd {
    /// Remove from the log the calls that read an episode or a run the memory has since forgotten (offboarded,
    /// retained out, retracted, its ACL narrowed to no one). A server does this on a timer; this is the same, now
    Sweep {
        /// Only this org's calls (every org's by default)
        #[arg(long)]
        org: Option<String>,
        /// A `serve --local` directory, instead of the catalog the environment names (stop the server first)
        #[arg(long)]
        local: Option<PathBuf>,
    },
    /// Write a scope's logged calls as JSON-lines training examples: the prompt and the reply to learn, what the
    /// call read, its outcomes, what later came of it (a note's served runs' rewards), and a train/dev/test split
    /// by what it read. Only calls whose reply was whole and parsed, whose work did not error and whose sources
    /// are still there; and only episodes shared with `*`, unless --include-restricted
    Export {
        scope: String,
        /// The file to write
        #[arg(long)]
        out: PathBuf,
        /// Also calls that read what not every reader of the org may read (an episode with a narrower ACL, a
        /// run's trace, a session): for a model only those readers will use
        #[arg(long)]
        include_restricted: bool,
        /// A `serve --local` directory, instead of the catalog the environment names (stop the server first)
        #[arg(long)]
        local: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum WorkspaceCmd {
    /// A new workspace: an org of its own, with its scope's tables, its schema (if given) and its limits
    Create {
        ws: String,
        /// A built-in schema's name or a JSON file, committed on main
        #[arg(long)]
        schema: Option<String>,
        /// Delete it with `workspace gc` after this long (30m, 12h, 7d); it isn't served after it
        #[arg(long)]
        ttl: Option<String>,
        #[arg(long)]
        max_episodes: Option<u64>,
        #[arg(long)]
        max_facts: Option<u64>,
        #[arg(long)]
        max_index_bytes: Option<u64>,
    },
    /// Every workspace
    List,
    /// A workspace's scopes, branches, row counts, index and snapshots
    Show { ws: String },
    /// A branch of the workspace from main as it is now (an arm that shares main's sources)
    Branch { ws: String, branch: String },
    /// Record the heads of every scope and branch; prints the snapshot id reads pin to (at=)
    Snapshot {
        ws: String,
        #[arg(long)]
        label: Option<String>,
        /// The branch reads pinned to this snapshot read unless they name another
        #[arg(long, default_value = memstore::MAIN)]
        branch: String,
    },
    /// Delete a workspace for good: its tables, ledger rows, search indexes and snapshots
    Delete {
        ws: String,
        /// Repeat the name
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Delete every workspace past its time to live
    Gc,
}

#[derive(Subcommand)]
enum DatasetCmd {
    /// Every dataset and its latest version
    List,
    /// Fetch `name` or `name@version`; files already present with the right hash are kept
    Get {
        spec: String,
        /// Where to put it (default corpora/<name>)
        dir: Option<PathBuf>,
    },
    /// Upload a directory as a new version and make it the latest
    Put {
        name: String,
        dir: PathBuf,
        /// Default: the current UTC time, YYYYMMDD-HHMM
        #[arg(long)]
        version: Option<String>,
        #[arg(long, default_value = "")]
        description: String,
    },
}

#[derive(Subcommand, Clone)]
enum CheckCmd {
    /// Many writers commit at once: no lost or double commits, one ledger chain
    Concurrent {
        scope: String,
        writers: usize,
        commits: usize,
        /// Writers share one catalog client
        #[arg(long)]
        shared: bool,
    },
    /// A pinned session's reads don't change while writers commit
    Pinning { scope: String, writes: usize },
    /// Seeded crashes before the ledger append leave nothing visible
    Crash {
        scope: String,
        crashes: usize,
        seed: u64,
    },
    /// Random branch and merge sequences match an in-memory model
    Model {
        sequences: usize,
        ops: usize,
        seed: u64,
    },
    /// Writers with skewed clocks keep recorded time increasing along the ledger
    Skew {
        scope: String,
        writers: usize,
        commits: usize,
        skew_secs: u64,
    },
    /// Episodes written by more than one source (the same text remembered twice before PR 53): each one's
    /// rows, so an operator can re-ACL any that a later copy widened
    Collisions {
        #[arg(default_value = "org")]
        scope: String,
        /// A `serve --local` directory, instead of the catalog the environment names
        #[arg(long)]
        local: Option<PathBuf>,
    },
    /// A write becomes visible to another warm reader within NFR-3's 5 minutes
    Freshness { scope: String, samples: usize },
    /// Commits per second and facts per second
    Throughput {
        scope: String,
        writers: usize,
        commits: usize,
        facts: usize,
        #[arg(long)]
        shared: bool,
    },
    /// An index updated batch by batch equals a full rebuild
    IndexEquivalence {
        scope: String,
        batches: usize,
        per_batch: usize,
        seed: u64,
    },
    /// Sampled facts are visible exactly to the principals that may see their sources
    SourceAcl {
        dir: PathBuf,
        sample: usize,
        seed: u64,
    },
}

/// jemalloc, not glibc's malloc: glibc keeps freed memory in its per-thread arenas (one deployment's server held
/// 0.7 to 1 GB "free but held" with `malloc_trim` every 5 minutes), where jemalloc returns it as it decays.
/// Not in a dylib build: the dependencies' dylib allocates with the system allocator, and memory one allocator
/// hands out and the other frees aborts the process at startup.
#[cfg(not(feature = "dylib"))]
mod heap_profile;

#[cfg(not(feature = "dylib"))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// jemalloc's settings, read before the environment's (`_RJEM_MALLOC_CONF`, which overrides any of them): a
/// background thread returns freed pages to the system as they decay. Without it an arena returns them only when
/// its own threads next allocate or free, so the arenas of threads gone quiet (a burst's blocking threads, mostly)
/// kept what they last freed: a large deployment's server held 0.4 to 0.8 GB freed but resident between bursts.
/// Linux with glibc only: jemalloc has no background threads elsewhere.
#[cfg(all(not(feature = "dylib"), target_os = "linux", target_env = "gnu"))]
#[allow(non_upper_case_globals)]
#[unsafe(export_name = "_rjem_malloc_conf")]
pub static malloc_conf: &[u8] = b"background_thread:true\0";

/// jemalloc's counters for the memory log: what is allocated, what its pages hold resident, and the
/// difference, the freed memory it hasn't returned yet.
/// jemalloc's bytes allocated now, for the memory log's jumps.
#[cfg(not(feature = "dylib"))]
fn jemalloc_allocated() -> Option<usize> {
    use tikv_jemalloc_ctl::{epoch, stats};
    epoch::advance().ok()?;
    stats::allocated::read().ok()
}

#[cfg(not(feature = "dylib"))]
fn jemalloc_stats() -> String {
    use tikv_jemalloc_ctl::{epoch, stats};
    let _ = epoch::advance();
    let (Ok(allocated), Ok(resident), Ok(retained)) = (
        stats::allocated::read(),
        stats::resident::read(),
        stats::retained::read(),
    ) else {
        return ", jemalloc stats unreadable".into();
    };
    // SAFETY: background_thread is a bool.
    let purging = unsafe { tikv_jemalloc_ctl::raw::read::<bool>(b"background_thread\0") };
    format!(
        ", jemalloc allocated {} MB, resident {} MB, free but held {} MB, retained (unmapped) {} MB, background purge {}",
        allocated >> 20,
        resident >> 20,
        resident.saturating_sub(allocated) >> 20,
        retained >> 20,
        match purging {
            Ok(true) => "on",
            Ok(false) => "off",
            Err(_) => "unsupported",
        }
    )
}

/// `hook` and `mcp`, what an agent runs, are the client's commands: a release of this binary hands them to the
/// `ampup-memory-client` installed beside it (install.sh puts both in one directory), the same code, which updates
/// itself to each client release (memstore_client's `update`), where this binary never updates. Hooks installed by
/// this binary (`ampup-memory hooks install`) name it, so they would otherwise run the release they were installed
/// with for good. Not a build that isn't a release, a pinned `AMPUP_MEMORY_VERSION` or `AMPUP_MEMORY_CLIENT_UPDATE=off`;
/// without the client beside it, or if it can't be run, this binary runs the command itself.
fn client_runs_agents() {
    let mut args = std::env::args_os().skip(1);
    if !matches!(
        args.next().as_deref().and_then(|a| a.to_str()),
        Some("hook" | "mcp")
    ) {
        return;
    }
    let v = memstore::naming::SERVER_VERSION;
    if !v.starts_with('v')
        || v.contains('-')
        || std::env::var_os("AMPUP_MEMORY_VERSION").is_some()
        || std::env::var("AMPUP_MEMORY_CLIENT_UPDATE").as_deref() == Ok("off")
    {
        return;
    }
    let Ok(me) = std::env::current_exe().and_then(|p| p.canonicalize()) else {
        return;
    };
    let Some(client) = me
        .parent()
        .map(|d| {
            d.join(format!(
                "{}{}",
                memstore::naming::CLIENT_BIN,
                std::env::consts::EXE_SUFFIX
            ))
        })
        .filter(|c| c.is_file() && c.canonicalize().is_ok_and(|c| c != me))
    else {
        return;
    };
    let mut cmd = std::process::Command::new(client);
    cmd.args(std::env::args_os().skip(1));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let _ = cmd.exec();
    }
    #[cfg(not(unix))]
    if let Ok(s) = cmd.status() {
        std::process::exit(s.code().unwrap_or(0));
    }
}

fn main() -> Result<()> {
    // A document read for the server in a process of its own (`memstore::doc_text::isolated`): before anything starts.
    let mut args = std::env::args();
    if args.nth(1).as_deref() == Some(memstore::doc_text::CHILD_ARG) {
        memstore::doc_text::child_main(&args.next().unwrap_or_default());
    }
    // Under the background service (or `serve --local --background`): this process writes its own log, capped.
    // SAFETY: first in main: no other thread runs yet.
    unsafe { memstore::service::own_log_from_env() };
    // The old names (MEMSTORE_*, ~/.memstore) read as the new ones, before anything reads them.
    // SAFETY: first in main: no other thread runs yet.
    unsafe { memstore::naming::startup() };
    // An agent's hooks and MCP server run by this binary run the client beside it, which keeps itself current.
    client_runs_agents();
    // A slim build asked to reach cloud storage runs the cloud build in its place (src/cloud_build.rs).
    #[cfg(not(feature = "cloud"))]
    memstore::cloud_build::exec_if_needed();
    // Lance scores every index search (keyword, vector, fact and passage lists) on one pool of the CPUs it counts
    // less 2 it holds back for I/O (`LANCE_IO_CORE_RESERVATION`), which memstore's I/O, on its own runtime, doesn't
    // use: 2 threads in a pod limited to 3.5 CPUs, 1 in a smaller one. A search's four to six lists queued for
    // them, so its vector lists took as long as its slowest keyword list, about 2 s, while the pod used 2 of its
    // CPUs, unthrottled. The pool gets every CPU the process may use, unless either is set.
    if std::env::var_os("LANCE_CPU_THREADS").is_none()
        && std::env::var_os("LANCE_IO_CORE_RESERVATION").is_none()
    {
        // SAFETY: nothing else runs yet (the runtime and every thread start below), so no read races this write.
        unsafe { std::env::set_var("LANCE_IO_CORE_RESERVATION", "0") };
    }
    // Storage request signing's crypto, before any command opens storage.
    memstore_core::install_crypto();
    #[cfg(not(feature = "dylib"))]
    let _ = memstore::metrics::ALLOCATOR_STATS.set(jemalloc_stats);
    #[cfg(not(feature = "dylib"))]
    let _ = memstore::metrics::ALLOCATED.set(jemalloc_allocated);
    #[cfg(not(feature = "dylib"))]
    heap_profile::start();
    let mut cli = Cli::parse();
    serve_port(&mut cli.command)?;
    let cli = match front_command(cli) {
        Ok(cli) => cli,
        Err(done) => return done,
    };
    if let Some(c) = &cli.context {
        memstore::people::client::override_context(c);
    }
    // Errors to Sentry from the long-running processes, when the environment says so (src/report.rs); kept for the
    // process's life, flushing on the way out.
    let _sentry = match cli.command {
        Cmd::Serve { .. } | Cmd::Agent(_) => memstore::report::init(),
        _ => None,
    };
    // Debug builds poll deep futures (nested query sub-queries over Lance scans, the MCP handler's tool calls) with
    // large frames; tokio's default 2 MiB worker stacks are too small for them, and in a debug build 8 MiB is too:
    // a session tool's first call overflowed it. Reserved, not committed, so the debug size costs nothing idle.
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    if matches!(cli.command, Cmd::Serve { .. }) {
        memstore::server::configure_runtime(&mut builder)?;
    }
    let rt = builder
        .enable_all()
        .worker_threads(worker_threads())
        .thread_stack_size(if cfg!(debug_assertions) {
            32 << 20
        } else {
            8 << 20
        })
        .build()?;
    // The command itself is polled by the thread that blocks on it, not a worker: in a debug build its frames (the
    // command's own, then a compile's reading the catalog) outgrow the 8 MiB a process's main thread gets, and
    // `goal compile` overflowed it. So it blocks on a thread of its own, with room to spare.
    let done = std::thread::scope(|s| {
        std::thread::Builder::new()
            .name("main".into())
            .stack_size(64 << 20)
            .spawn_scoped(s, || {
                rt.block_on(Box::pin(async {
                    let done = run(cli.command, cli.direct).await;
                    // The answers servers share, purged for what the command removed (done or not), before exiting.
                    memstore::shared_answers::settled(std::time::Duration::from_secs(60)).await;
                    done
                }))
            })
            .map(|t| t.join())
    });
    let done = match done {
        Ok(Ok(done)) => done,
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(e) => Err(anyhow::Error::from(e).context("a thread for the command")),
    };
    // Dropping the runtime would wait for every blocking thread still running, however long: a command that is
    // done (a server told to stop) must not be kept alive by work no one waits for. Ten seconds lets a short
    // one (a file write) finish. What the shutdown cuts may panic on its way out; those aren't reported (report.rs).
    memstore::report::stopping();
    rt.shutdown_timeout(std::time::Duration::from_secs(10));
    // A server or agent that stops on an error (a bad setting at start, say) is a failure too.
    if let Err(e) = &done {
        memstore::report::failure("exit", e);
    }
    done
}

/// `serve`'s port, from PORT, --port, or a number where a first-time user puts one: `serve --local 18999` (which
/// --local would take as its directory) and `serve --local --background 18999` (which would be the scope; no scope
/// is a number). Afterwards `port` is always set.
fn serve_port(cmd: &mut Cmd) -> Result<()> {
    let Cmd::Serve {
        scope,
        port,
        port_flag,
        local,
        ..
    } = cmd
    else {
        return Ok(());
    };
    let mut named = port.or(*port_flag);
    let mut take = |n: &str| -> Result<()> {
        let p: u16 = n.parse()?;
        anyhow::ensure!(
            named.is_none(),
            "{n} is taken as the port, and a port is named already"
        );
        named = Some(p);
        Ok(())
    };
    if let Some(dir) = local.as_deref()
        && dir.parse::<u16>().is_ok()
        && !std::path::Path::new(dir).is_dir()
    {
        take(dir)?;
        *local = Some("~/.ampup-memory".into());
    }
    if scope.parse::<u16>().is_ok() {
        take(scope)?;
        *scope = "org".into();
    }
    *port = Some(named.unwrap_or(8080));
    Ok(())
}

/// The front and its commands (`front`, `connect`, `devices`, `ca`, `personal`): a process of their own that reaches the engine
/// over loopback HTTP alone, with its own runtime (the front's), no catalog, no context and no Sentry. Any other
/// command is handed back.
fn front_command(cli: Cli) -> std::result::Result<Cli, Result<()>> {
    let done = match cli.command {
        Cmd::Front(f) => memstore_front::front(f),
        Cmd::Connect(a) => memstore_front::connect(a),
        Cmd::Devices(d) => memstore_front::devices(d),
        Cmd::Ca(c) => memstore_front::ca(c),
        #[cfg(feature = "personal")]
        Cmd::Personal(p) => memstore_front::personal::run(p),
        _ => return Ok(cli),
    };
    Err(match done {
        Ok(true) => Ok(()),
        // Said why already (a pairing window that closed with nothing approved).
        Ok(false) => std::process::exit(1),
        Err(e) => Err(e),
    })
}

/// What to say when no model is configured for extraction (and, through it, aggregation and compiling).
const NO_MODEL: &str = "set OPENROUTER_API_KEY for the default, OpenRouter with Claude Haiku 5.5 (or the model \
AMPUP_MEMORY_EXTRACT_MODEL names), AMPUP_MEMORY_LLM=ollama for a local Ollama, or AMPUP_MEMORY_EXTRACT (openrouter, \
openrouter-batch, openai, ollama, anthropic, bedrock, vertex or cortex)";

/// `memstore qa-log`: the answer log, as JSON lines.
/// `memstore advice`.
/// `memstore schema get`: the scope's schema on `branch`.
async fn schema_get(store: &Store, scope: &str, branch: &str) -> Result<()> {
    match store.schema(&Scope::parse(scope)?, branch).await? {
        Some(s) => println!("{}", serde_json::to_string_pretty(&*s)?),
        None => println!("{scope} has no schema (untyped)"),
    }
    Ok(())
}

/// How `schema set` commits.
struct SchemaSet<'a> {
    breaking: bool,
    dry_run: bool,
    propose: bool,
    local: Option<&'a std::path::Path>,
}

/// `memstore schema set`: commit `schema` (a built-in name or a file) as the scope's on `branch`, made from main if
/// it isn't there; with `propose`, stage it on a branch and propose it to the scope's owners; with `dry_run`, make
/// the same checks and commit nothing.
async fn schema_set(
    store: &Store,
    scope: &str,
    schema: &str,
    branch: &str,
    how: SchemaSet<'_>,
) -> Result<()> {
    use memstore::schema_change;
    let s = memstore::query::schema::Schema::load(schema)?;
    let sc = Scope::parse(scope)?;
    let named = |w: &memstore::query::schema::Schema| format!("{} v{}", w.name, w.version);
    if how.propose {
        let branch = match branch {
            memstore::MAIN => schema_change::branch_for(&s),
            b => b.to_string(),
        };
        if how.dry_run {
            anyhow::ensure!(
                schema_change::owned(store, &sc).await?,
                "no entity of {scope} has an owner, so there is no one to review its schema: set it on main"
            );
            let was = store
                .check_schema(&sc, memstore::MAIN, &s, how.breaking)
                .await?;
            let was = was.map_or(String::new(), |w| format!(" (main is at {})", named(&w)));
            println!(
                "would: stage {} on branch {branch} of {scope} and propose it to its owners{was}",
                named(&s)
            );
            return Ok(());
        }
        let who = memstore::Principal::new("cli", &[]);
        let (made, review) =
            schema_change::propose(store, &sc, &branch, &who, &s, how.breaking).await?;
        let p = &review.proposal;
        let owners: Vec<&str> = p.required_owners.iter().map(String::as_str).collect();
        println!(
            "{scope}: schema {} staged on branch {branch}{} and proposed to {}",
            named(&s),
            if made { " (made from main)" } else { "" },
            owners.join(", ")
        );
        println!("proposal {} ({}), digest {}", p.id, review.status, p.digest);
        println!(
            "An owner approves it in the Studio (Review), or with POST /admin {{\"op\": \"review_proposal\", \
             \"proposal\": \"{}\", \"digest\": \"{}\", \"decision\": \"approve\"}}; an org admin's approval \
             decides for every owner. The last approval publishes it to main.",
            p.id, p.digest
        );
        return Ok(());
    }
    if branch == memstore::MAIN {
        // A schema change needs every owner in the scope: main refuses it, so say how it goes through them.
        if schema_change::owned(store, &sc).await? {
            let local = how
                .local
                .map_or(String::new(), |d| format!(" --local {}", d.display()));
            anyhow::bail!(
                "entities in {scope} have owners, and a schema change needs their approval, so main takes it only \
                 through a proposal. Stage it on a branch and propose it:\n  ampup-memory schema set {scope} {schema} \
                 --propose{}{local}\nthen an owner approves it in the Studio (Review) or with POST /admin \
                 review_proposal; an org admin's approval decides for all of them, and publishes it.",
                if how.breaking { " --breaking" } else { "" }
            );
        }
        if how.dry_run {
            let was = store.check_schema(&sc, branch, &s, how.breaking).await?;
            let was = was.map_or(String::new(), |w| format!(" (was {})", named(&w)));
            println!("would: {scope} on {branch} uses schema {}{was}", named(&s));
            return Ok(());
        }
        let id = store
            .set_schema(&sc, branch, "cli", &s, how.breaking)
            .await?;
        println!(
            "{scope} on {branch} now uses schema {} (commit {id})",
            named(&s)
        );
        return Ok(());
    }
    let exists = store.branch_heads(&sc).await?.contains_key(branch);
    if how.dry_run {
        let was = match exists {
            true => store.check_schema(&sc, branch, &s, how.breaking).await?,
            false => {
                s.check()?;
                None
            }
        };
        let was = was.map_or(String::new(), |w| format!(" (was {})", named(&w)));
        let made = if exists { "" } else { " (made from main)" };
        println!(
            "would: {scope} on {branch}{made} uses schema {}{was}",
            named(&s)
        );
        return Ok(());
    }
    let (id, made) = schema_change::stage(store, &sc, branch, "cli", &s).await?;
    println!(
        "{scope} on {branch}{} now uses schema {} (commit {id})",
        if made { " (made from main)" } else { "" },
        named(&s)
    );
    // A branch takes any change; main's rules apply at the merge. Say so now rather than after an approval.
    if let Err(e) = store.check_schema(&sc, memstore::MAIN, &s, true).await {
        println!("main would refuse it as it stands: {e:#}");
    }
    if schema_change::owned(store, &sc).await? {
        println!(
            "Entities in {scope} have owners: propose it to them with POST /admin {{\"op\": \"propose_branch\", \
             \"branch\": \"{branch}\"}}, or run this again adding --propose."
        );
    }
    Ok(())
}

/// How `memstore compile` runs beyond its scope, sources, branch and limit.
struct CompileHow<'a> {
    /// `--kind`: what the sources are, over the scope's setting.
    kind: Option<&'a str>,
    /// `--retire`: list (with `apply`, retire) what the current compile no longer stands behind, compiling nothing.
    retire: bool,
    apply: bool,
    /// `--keep`: with `retire`, the file of the skills to keep; every other one is retired.
    keep: Option<&'a std::path::Path>,
}

/// `memstore compile`: the scope's skill library from `sources` (else the scope's own compile sources) on `branch`.
async fn compile(
    store: &Store,
    scope: &str,
    sources: Option<&str>,
    branch: &str,
    limit: usize,
    how: CompileHow<'_>,
) -> Result<()> {
    let cx = memstore::extract::Extractor::compile_from_env()?.ok_or_else(|| {
        anyhow::anyhow!(
            "no compile model: {}",
            NO_MODEL.replacen(
                "set AMPUP_MEMORY_EXTRACT (",
                "set AMPUP_MEMORY_COMPILE or AMPUP_MEMORY_EXTRACT (",
                1
            )
        )
    })?;
    let scope_ = Scope::parse(scope)?;
    let dir = memstore::people::directory::Directory::load(store)
        .await
        .ok();
    // The models its org (or team) names, as `serve` compiles it: the same compiler ids.
    let cx = memstore::compile::scoped_models(&cx, dir.as_ref(), &scope_);
    let sources = match sources {
        Some(s) => memstore::compile::parse_sources(s),
        None => memstore::compile::sources_for(dir.as_ref(), &scope_),
    };
    anyhow::ensure!(
        !sources.is_empty(),
        "{scope} has no compile sources: pass --sources kb:,file: (or * for every source), or set the org's \
         compile_sources"
    );
    // The scope's batch size and what its sources are, as its settings say, as `serve` compiles it: a group of
    // sources per prompt. `--kind` names what they are for this run.
    let kind = match how.kind {
        Some(k) => Some(memstore::compile::Kind::parse(k).ok_or_else(|| {
            anyhow::anyhow!("--kind is errors, changes or conversations, not {k:?}")
        })?),
        None => None,
    };
    let mut groups = memstore::compile::plan(dir.as_ref(), &scope_, &sources);
    if kind.is_some() {
        for (_, opts) in &mut groups {
            opts.kind = kind;
        }
    }
    if how.retire {
        anyhow::ensure!(
            branch == memstore::MAIN,
            "--retire retires on main, for every branch: drop --branch"
        );
        // Only a group whose skills fold many sources (changes, conversations) rebuilds, so only its old skills are
        // retired.
        let ids: Vec<(Vec<String>, String)> = groups
            .iter()
            .filter(|(_, o)| o.kind.is_some_and(memstore::compile::Kind::folds))
            .map(|(s, o)| (s.clone(), memstore::compile::compiler_id_with(s, &cx, o)))
            .collect();
        let keep = match how.keep {
            Some(path) => {
                let text = std::fs::read_to_string(path)
                    .map_err(|e| anyhow::anyhow!("read {}: {e}", path.display()))?;
                let slugs: std::collections::BTreeSet<String> = text
                    .lines()
                    .map(|l| l.split('#').next().unwrap_or("").trim())
                    .filter(|l| !l.is_empty())
                    .map(String::from)
                    .collect();
                // An empty list would retire every skill.
                anyhow::ensure!(
                    !slugs.is_empty(),
                    "{} names no skill to keep: --keep retires every skill it doesn't name",
                    path.display()
                );
                Some(slugs)
            }
            None => None,
        };
        let r = memstore::compile::retire(store, &scope_, &ids, keep.as_ref(), how.apply).await?;
        for slug in &r.unknown {
            println!("  {slug}: in the keep list, but no skill has it");
        }
        if keep.is_some() {
            println!("{scope}: keeping {} skills the keep list names", r.kept);
        }
        for (slug, into) in &r.skills {
            if into.is_empty() {
                println!("  {slug}: no skill that stays cites its sources");
            } else {
                println!("  {slug}: folded into {}", into.join(", "));
            }
        }
        let verb = if how.apply { "retired" } else { "would retire" };
        let which = if keep.is_some() {
            "skills the keep list doesn't name"
        } else {
            "skills an older prompt compiled"
        };
        println!(
            "{scope}: {verb} {} {which} ({} more wait for the current compile to read their sources), {} skill candidates no compile reads again and {} versions of documents compiled under goals/",
            r.skills.len(),
            r.waiting,
            r.candidates,
            r.goal_versions
        );
        if r.held_for_owners {
            println!(
                "nothing retired: facts on owned entities cite these versions, so their owners must approve"
            );
        } else if how.apply {
            println!(
                "{} episodes retired (kept in the ledger), {} audience indexes written again",
                r.retired, r.indexes
            );
        } else if !r.skills.is_empty() || r.candidates > 0 || r.goal_versions > 0 {
            println!("run again with --apply to retire them");
        }
        return Ok(());
    }
    let mut down = 0;
    for (sources, opts) in groups {
        let id = memstore::compile::compiler_id_with(&sources, &cx, &opts);
        let r = memstore::compile::run_with(store, &scope_, branch, &sources, &cx, &opts, limit)
            .await?;
        println!(
            "{scope} on {branch}: {} as {}: {} sources compiled ({} not compile sources), {} skills ({} candidates) and {} AIP graphs written, {} dropped, {} failed ({} with the API down); {}",
            sources.join(","),
            id,
            r.episodes,
            r.skipped,
            r.skills,
            r.candidates,
            r.aip,
            r.dropped,
            r.failed,
            r.unavailable,
            cx.calls()
        );
        down += r.unavailable;
    }
    anyhow::ensure!(
        down == 0,
        "the compile API was down for {down} sources; run again"
    );
    Ok(())
}

async fn advice(store: &Store, scope: &str, acl: &[String], min_wrong: usize) -> Result<()> {
    let cx = memstore::extract::Extractor::advice_from_env()?.ok_or_else(|| {
        anyhow::anyhow!(
            "no model to learn advice with: set AMPUP_MEMORY_ADVICE_MODEL (or OPENROUTER_API_KEY)"
        )
    })?;
    let done = memstore::advice::learn(store, &Scope::parse(scope)?, &cx, acl, min_wrong).await?;
    let (tin, tout) = cx.usage();
    let calls = cx.calls();
    // Tokens paid for, and those of the replies the model-call cache gave (paid for once, by an earlier build).
    println!(
        "{}",
        serde_json::json!({"learned": done,
            "tokens": {"in": tin, "out": tout, "cached": {"in": calls.cached_in, "out": calls.cached_out}},
            "calls": {"paid": calls.paid, "cached": calls.cached}})
    );
    Ok(())
}

/// `memstore runs load`: the file as one batch ([`memstore::runs::load`]); a refused line is named by its number.
async fn runs(store: &Store, cmd: RunsCmd) -> Result<()> {
    let RunsCmd::Load {
        scope,
        file,
        as_user,
        groups,
        import,
        acl,
        local,
    } = cmd;
    let person = match (&as_user, &local, &import) {
        (Some(u), _, _) => Some(principal(u)),
        (None, Some(_), _) | (None, None, Some(_)) => None,
        (None, None, None) => anyhow::bail!(
            "runs are a person's: name whose with --as <user>, or import them as the org's with --import <label> \
             (only a --local store has a caller of its own)"
        ),
    };
    let groups = if groups.is_empty() {
        vec!["local".to_string()]
    } else {
        groups
    };
    // An import's traces: kept to the ACL named, else on a --local store to its groups, as its runs are.
    let acl = match (&import, acl.is_empty(), &local) {
        (None, _, _) => vec![],
        (Some(_), false, _) => acl,
        (Some(_), true, Some(_)) => groups.iter().map(|g| format!("group:{g}")).collect(),
        (Some(_), true, None) => anyhow::bail!(
            "an import's traces are kept to who --acl names (the org's admins, `user:<id>,...`): name them"
        ),
    };
    let text =
        std::fs::read_to_string(&file).map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
    let (mut items, mut lines) = (vec![], vec![]);
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(line)
            .map_err(|e| anyhow::anyhow!("{} line {}: not JSON: {e}", file.display(), n + 1))?;
        anyhow::ensure!(
            v.is_object(),
            "{} line {}: a run is a JSON object",
            file.display(),
            n + 1
        );
        items.push(v);
        lines.push(n + 1);
    }
    anyhow::ensure!(!items.is_empty(), "{}: no runs", file.display());
    let t = std::time::Instant::now();
    let rewarded = items.iter().filter(|v| !v["reward"].is_null()).count();
    let loaded = match &import {
        Some(label) => {
            memstore::runs::load_import(store, &Scope::parse(&scope)?, label, &acl, &items).await
        }
        None => memstore::runs::load(
            store,
            &Scope::parse(&scope)?,
            person.as_ref(),
            &groups,
            &items,
        )
        .await
        .map(|ids| memstore::runs::Imported {
            recorded: ids.len(),
            ids,
        }),
    };
    let done = loaded.map_err(|e| match e.downcast_ref::<memstore::runs::Refused>() {
        Some(r) => {
            let at =
                r.0.strip_prefix("runs[")
                    .and_then(|rest| rest.split_once(']'))
                    .and_then(|(i, _)| i.parse::<usize>().ok())
                    .and_then(|i| lines.get(i));
            match at {
                Some(n) => anyhow::anyhow!("{} line {n}: {}", file.display(), r.reason()),
                None => anyhow::anyhow!("{r}"),
            }
        }
        None => e,
    })?;
    for id in &done.ids {
        println!("{id}");
    }
    match &import {
        Some(label) => eprintln!(
            "imported {} new of {} runs as import:{label} in {scope} in {:.1}s ({} imported before)",
            done.recorded,
            done.ids.len(),
            t.elapsed().as_secs_f64(),
            done.ids.len() - done.recorded
        ),
        None => eprintln!(
            "recorded {} runs ({rewarded} with rewards) in {scope} in {:.1}s",
            done.ids.len(),
            t.elapsed().as_secs_f64()
        ),
    }
    Ok(())
}

async fn maintain(store: &Store, scope: &str, keep: usize) -> Result<()> {
    for (table, before, after) in store.maintain(&Scope::parse(scope)?, keep).await? {
        println!("{table}: {before} -> {after} snapshots");
    }
    Ok(())
}

async fn train_log(store: &Store, cmd: TrainLogCmd) -> Result<()> {
    match cmd {
        TrainLogCmd::Sweep { org, .. } => {
            let done = memstore::train_data::sweep(store, org.as_deref()).await?;
            println!("{}", serde_json::to_string(&done)?);
        }
        TrainLogCmd::Export {
            scope,
            out,
            include_restricted,
            ..
        } => {
            let file = std::fs::File::create(&out)?;
            let mut file = std::io::BufWriter::new(file);
            let done = memstore::train_data::export(
                store,
                &Scope::parse(&scope)?,
                include_restricted,
                &mut file,
            )
            .await?;
            std::io::Write::flush(&mut file)?;
            println!("{}", serde_json::to_string(&done)?);
        }
    }
    Ok(())
}

async fn qa_log(store: &Store, scope: &str) -> Result<()> {
    for l in memstore::qa_log::list(store, &Scope::parse(scope)?, None).await? {
        println!("{}", serde_json::to_string(&*l)?);
    }
    Ok(())
}

/// AMPUP_MEMORY_EXTRACT_PRICE: dollars per million input and output tokens (`3,15`), if set.
fn extract_price() -> Result<Option<(f64, f64)>> {
    match std::env::var("AMPUP_MEMORY_EXTRACT_PRICE") {
        Ok(p) if !p.trim().is_empty() => {
            let (i, o) = p.split_once(',').ok_or_else(|| {
                anyhow::anyhow!("AMPUP_MEMORY_EXTRACT_PRICE is <$ per M input>,<$ per M output>")
            })?;
            Ok(Some((i.trim().parse::<f64>()?, o.trim().parse::<f64>()?)))
        }
        _ => Ok(None),
    }
}

/// `memstore compact-ledger`: each step on stderr as it goes; the rows and their checksum before and after, and the
/// summary `serve`'s timer logs (counts only), on stdout. `--dry-run`: the ledger's files now and what a compaction
/// would leave, nothing written.
async fn compact_ledger(store: &Store, dry_run: bool) -> Result<()> {
    let started = std::time::Instant::now();
    let (table, nothing) = ("memory_system.ledger", "no ledger to compact");
    let status = async || store.ledger_status().await;
    let Some(before) = status().await? else {
        println!("{nothing}");
        return Ok(());
    };
    let interrupted = if before.unswept {
        "an earlier compaction committed and wasn't swept: this run finishes it first"
    } else if before.pending > 0 {
        "a pass of an earlier run never landed (or one is running now): its files go with a sweep once it is an \
         hour old"
    } else {
        "none"
    };
    if dry_run {
        let after_files = before.data_files_after();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "dry_run": true,
                "rows": before.rows,
                "bytes": before.bytes,
                "snapshots": before.snapshots,
                "data_files_now": before.data_files,
                "data_files_after": after_files,
                "metadata_files_now": before.metadata_files(),
                // One manifest of the new files, one manifest list, and the table's metadata files.
                "metadata_files_after": u64::from(after_files > 0) + 1 + before.metadata_logs as u64,
                "last_compacted": before.compacted_at_ms.map(|ms| memstore::audit::rfc3339(ms * 1000)),
                "interrupted_run": interrupted,
            }))?
        );
        println!(
            "would rewrite {} rows from {} data files into {}, then expire {} snapshots and delete the files only \
             they referenced; nothing was written",
            before.rows,
            before.data_files,
            before.data_files_after(),
            before.snapshots
        );
        return Ok(());
    }
    if interrupted != "none" {
        eprintln!("interrupted run: {interrupted}");
    }
    let progress = |step: &str| eprintln!("{step}");
    let compacted = store.compact_ledger(&progress).await?;
    let Some(c) = compacted else {
        println!("{nothing}");
        return Ok(());
    };
    let took = started.elapsed();
    let after = status().await?.unwrap_or_default();
    println!(
        "before: {} in {} data files, {} snapshots",
        c.before, c.files_before, c.snapshots_before
    );
    println!("committed meanwhile: {}", c.late);
    println!("after:  {} in {} data files", c.after, c.files_after);
    if c.removed > 0 {
        println!("dropped: {} rows no reader is served", c.removed);
    }
    println!(
        "{}",
        serde_json::json!({
            "result": "ok",
            "rows": c.after.rows,
            "rows_dropped": c.removed,
            "rows_carried_over": c.late.rows,
            "data_files_before": before.data_files,
            "data_files_after": after.data_files,
            "metadata_files_before": before.metadata_files(),
            "metadata_files_after": after.metadata_files(),
            "bytes_before": before.bytes,
            "bytes_after": after.bytes,
            "duration_ms": took.as_millis() as u64,
            "swap_tries": c.swap_tries,
            "restarts": c.restarts,
        })
    );
    println!("compacted {table} in {:.1}s", took.as_secs_f64());
    Ok(())
}

/// `memstore retract-facts`: as the catalog's owner.
async fn retract_facts(
    store: &Store,
    scope: &str,
    fact: Option<&str>,
    extractor: Option<&str>,
) -> Result<()> {
    let actor = memstore::people::cli::owner().user;
    let n = store
        .retract_facts(
            &Scope::parse(scope)?,
            &actor,
            fact.map(memstore::FactId::from).as_ref(),
            extractor,
        )
        .await?;
    println!("{scope}: {n} facts no reader sees any more");
    Ok(())
}

/// `memstore retract-facts --facts-file`: as the catalog's owner, each id in `file` (one a line), and only it, a
/// thousand to a commit. An id already retracted or not on main is counted and writes nothing.
async fn retract_fact_file(store: &Store, scope: &str, file: &std::path::Path) -> Result<()> {
    let actor = memstore::people::cli::owner().user;
    let scope = Scope::parse(scope)?;
    let ids: Vec<memstore::FactId> = std::fs::read_to_string(file)
        .map_err(|e| anyhow::anyhow!("--facts-file {}: {e}", file.display()))?
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(memstore::FactId::from)
        .collect();
    anyhow::ensure!(!ids.is_empty(), "{}: no fact ids", file.display());
    let (mut retracted, mut gone, mut unknown) = (0, 0, 0);
    for chunk in ids.chunks(1000) {
        let done = store.retract_fact_ids(&scope, &actor, chunk).await?;
        retracted += done.retracted.len();
        gone += done.already_gone.len();
        unknown += done.unknown.len();
        eprintln!(
            "{scope}: {retracted} retracted, {gone} already gone, {unknown} unknown of {}",
            ids.len()
        );
    }
    println!(
        "{scope}: {retracted} facts no reader sees any more ({gone} already gone, {unknown} unknown)"
    );
    Ok(())
}

/// `memstore merge-subjects`: as the catalog's owner, one pair or a plan file's pairs in order.
async fn merge_subjects(
    store: &Store,
    scope: &str,
    from: Option<&str>,
    into: Option<&str>,
    plan: Option<&std::path::Path>,
) -> Result<()> {
    let actor = memstore::people::cli::owner().user;
    let scope = Scope::parse(scope)?;
    let pairs: Vec<(String, String)> = match plan {
        Some(p) => std::fs::read_to_string(p)?
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                l.split_once('\t')
                    .map(|(a, b)| (a.trim().to_string(), b.trim().to_string()))
                    .ok_or_else(|| anyhow::anyhow!("not `from<TAB>into`: {l}"))
            })
            .collect::<Result<_>>()?,
        None => vec![(from.unwrap().to_string(), into.unwrap().to_string())],
    };
    for (from, into) in pairs {
        let n = store.merge_subjects(&scope, &actor, &from, &into).await?;
        println!("{from} -> {into}: {n} facts moved");
    }
    Ok(())
}

/// `memstore aggregate`: summarise due subjects (all with `now`), or with `dry_run` what a run would write.
async fn aggregate(
    store: &Store,
    scope: &str,
    now: bool,
    subject: Option<&str>,
    dry_run: bool,
) -> Result<()> {
    let scope = Scope::parse(scope)?;
    let ex = memstore::extract::Extractor::from_env()?.ok_or_else(|| anyhow::anyhow!(NO_MODEL))?;
    let ex = match std::env::var("AMPUP_MEMORY_AGGREGATE_MODEL")
        .ok()
        .filter(|m| !m.is_empty())
    {
        Some(m) => ex.with_model(&m),
        None => ex,
    };
    store.ensure_scope(&scope).await?;
    let when = match now {
        true => memstore::aggregate::When::All,
        false => memstore::aggregate::When::Due,
    };
    if dry_run {
        let mut report = vec![];
        let r =
            memstore::aggregate::run(store, &scope, &ex, when, subject, Some(&mut report)).await?;
        for line in report {
            println!("{line}");
        }
        eprintln!(
            "{}: dry run, nothing committed: {} subjects, {} rows",
            ex.model(),
            r.subjects,
            r.rows
        );
        return Ok(());
    }
    let r = memstore::aggregate::run(store, &scope, &ex, when, subject, None).await?;
    println!(
        "{}: {} subjects summarised, {} rows, {} waiting for a fuller batch, {} failed; {}",
        ex.model(),
        r.subjects,
        r.rows,
        r.waiting,
        r.failed,
        ex.calls()
    );
    Ok(())
}

/// `memstore extract`: one run, or with `dry_run` what a run would do.
async fn extract(
    store: &Store,
    scope: &str,
    branch: &str,
    limit: usize,
    dry_run: bool,
) -> Result<()> {
    let ex = memstore::extract::Extractor::from_env()?.ok_or_else(|| anyhow::anyhow!(NO_MODEL))?;
    let scope = Scope::parse(scope)?;
    store.ensure_scope(&scope).await?;
    let on_main = branch == memstore::MAIN;
    // Goal-blind extraction reads main only (it reconciles with main's facts): on a branch, goals alone.
    if !memstore::extract::model_reads_in(store, &scope).await {
        eprintln!(
            "no model reads {scope} for facts (off by default: set_settings {{extract: true}} turns it on here, \
             AMPUP_MEMORY_EXTRACT_GOAL_BLIND=1 everywhere): only the facts an episode's type writes with no model \
             are extracted, from what its schema's `extract` section names"
        );
    } else if !(on_main && memstore::extract::goal_blind_in(store, &scope).await)
        && memstore::extract::goals::contract_on(store, &scope, branch)
            .await?
            .is_none()
    {
        eprintln!(
            "{scope}'s schema on {branch} has no `extract` section, so nothing but its starter documents is extracted{}",
            if on_main {
                " (goal-blind extraction is off here: AMPUP_MEMORY_EXTRACT_GOAL_BLIND=0; =1 turns it on everywhere)"
            } else {
                " (goal-blind extraction reads main only)"
            }
        );
    }
    let r = if dry_run {
        let (r, report) = memstore::extract::dry_run_on(store, &scope, branch, &ex, limit).await?;
        for line in report {
            println!("{line}");
        }
        eprintln!(
            "{}: dry run, nothing committed: {} episodes would add {} facts, end {} and record {} in conflict",
            ex.id(),
            r.episodes,
            r.facts,
            r.closed,
            r.conflicts
        );
        return Ok(());
    } else {
        memstore::extract::run_on(store, &scope, branch, &ex, limit).await?
    };
    println!(
        "{}: read {} episodes, {} facts, ended {}, {} in conflict, {} failed (retried next run); {}",
        ex.id(),
        r.episodes,
        r.facts,
        r.closed,
        r.conflicts,
        r.failed,
        ex.calls()
    );
    Ok(())
}

/// `dream --prune --dry-run`: what a prune would take out, each candidate a JSON line, then the plan's counts.
/// What became of the newest `passes` passes' decisions, one line per pass and kind, then the totals: the dream's
/// precision as people's reviews show it.
async fn dream_report(store: &Store, scope: &str, passes: usize) -> Result<()> {
    anyhow::ensure!(
        (1..=100).contains(&passes),
        "--passes is a whole number from 1 to 100"
    );
    let r =
        memstore::server::dream_review::pass_report(store, &Scope::parse(scope)?, passes).await?;
    let when = |at: i64| {
        chrono::DateTime::from_timestamp_micros(at)
            .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_default()
    };
    let n = |o: &serde_json::Value, k: &str| o[k].as_u64().unwrap_or(0);
    let line = |label: &str, kind: &str, o: &serde_json::Value| {
        let rate = o["rejected_rate"]
            .as_f64()
            .map_or("-".to_string(), |r| format!("{:.1}%", r * 100.0));
        let median = o["review_median"].as_i64().map_or("-".to_string(), |us| {
            let s = us / 1_000_000;
            match s {
                s if s < 60 => format!("{s}s"),
                s if s < 3_600 => format!("{}m", s / 60),
                s if s < 172_800 => format!("{}h", s / 3_600),
                s => format!("{}d", s / 86_400),
            }
        });
        println!(
            "{label:<18} {kind:<5} {:>7} {:>7} {:>6} | {:>6} {:>9} {:>7} {:>7} {:>8} {:>8} | {:>8} {:>7} {:>7}",
            n(o, "decided"),
            n(o, "at_once"),
            n(o, "held"),
            n(o, "undone"),
            n(o, "dismissed"),
            n(o, "applied"),
            n(o, "waiting"),
            n(o, "released"),
            n(o, "standing"),
            n(o, "reviewed"),
            rate,
            median
        );
    };
    println!(
        "{:<18} {:<5} {:>7} {:>7} {:>6} | {:>6} {:>9} {:>7} {:>7} {:>8} {:>8} | {:>8} {:>7} {:>7}",
        "pass",
        "kind",
        "decided",
        "at once",
        "held",
        "undone",
        "dismissed",
        "applied",
        "waiting",
        "released",
        "standing",
        "reviewed",
        "rejected",
        "median"
    );
    let rows = r["passes"].as_array().cloned().unwrap_or_default();
    for p in &rows {
        let mut label = match p["pass"].as_i64() {
            Some(at) => when(at),
            None => format!("unnamed ≤{}", when(p["at"].as_i64().unwrap_or_default())),
        };
        if p["partial"] == true {
            label.push('*');
        }
        for k in ["end", "link", "name", "merge"] {
            if n(&p["kinds"][k], "decided") > 0 {
                line(&label, k, &p["kinds"][k]);
                label.clear();
            }
        }
    }
    for k in ["end", "link", "name", "merge"] {
        line(
            if k == "end" { "all shown" } else { "" },
            k,
            &r["total"]["kinds"][k],
        );
    }
    line("", "all", &r["total"]["all"]);
    eprintln!(
        "{} passes. at once / held: applied at once / left waiting for a person. undone, dismissed, applied: by a \
         person. released: by the dream, when what a decision rests on went. standing: applied at once, never \
         reviewed. rejected: (undone + dismissed) / decided. median: decided to its newest review.{}",
        rows.len(),
        if r["capped"] == true {
            " * older records were left out of the read: that pass may be partial."
        } else {
            ""
        }
    );
    Ok(())
}

async fn prune_plan(store: &Store, scope: &str) -> Result<()> {
    let p = memstore::prune::plan(store, &Scope::parse(scope)?).await?;
    for c in &p.candidates {
        println!("{}", serde_json::to_string(c)?);
    }
    for c in &p.copies {
        println!("{}", serde_json::to_string(c)?);
    }
    for r in &p.restore {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({"restore": r}))?
        );
    }
    eprintln!("{}", p.summary());
    Ok(())
}

/// `memstore dream`: one pass, or with `dry_run` what a pass would do.
/// `dream --skills`: the skills' dream in `scope` now (`memstore::skill_dream::pass`), every skill due, reading what
/// happened after a skill was loaded where the scope learns from its sessions.
async fn dream_skills(store: &Store, scope: &str, dry_run: bool) -> Result<()> {
    let cx = memstore::extract::Extractor::advice_from_env()?
        .ok_or_else(|| anyhow::anyhow!("no learning model is set here (AMPUP_MEMORY_ADVICE)"))?;
    let scope = Scope::parse(scope)?;
    let dir = memstore::people::directory::Directory::load(store)
        .await
        .ok();
    let excerpts =
        memstore::advice_loop::judging() && dir.as_ref().is_none_or(|d| d.learns_advice(&scope));
    let r = memstore::skill_dream::pass(store, &scope, &cx, excerpts, usize::MAX, None, dry_run)
        .await?;
    eprintln!("{}", serde_json::to_string(&r)?);
    Ok(())
}

async fn dream(store: &Store, scope: &str, dry_run: bool, calls: Option<usize>) -> Result<()> {
    let ex =
        memstore::extract::Extractor::dream_from_env()?.ok_or_else(|| anyhow::anyhow!(NO_MODEL))?;
    let scope = Scope::parse(scope)?;
    let mut budget = memstore::dream::Budget::from_env()?;
    if let Some(n) = calls {
        anyhow::ensure!(n > 0, "--calls is a whole number above 0");
        budget.calls = n;
    }
    // Each decision as its batch commits: a pass cut off midway has printed all it kept.
    let r = memstore::dream::pass_with(store, &scope, &ex, &budget, dry_run, &mut |d| {
        println!("{d}")
    })
    .await?;
    eprintln!(
        "{}{}: {} new facts; audiences {}; weighed {} parts of things and {} name clusters in {} calls ({} failed, {} \
         left for the next pass); {} ended, {} linked as duplicates, {} aliases, {} ids merged, {} waiting for a \
         person, {} refused, {} released; {} parts and names recorded as weighed, in {} batches; {}",
        r.dreamer,
        if dry_run {
            " (dry run, nothing committed)"
        } else {
            ""
        },
        r.new_facts,
        if r.audiences.is_empty() {
            "none".to_string()
        } else {
            r.audiences.join(", ")
        },
        r.things,
        r.clusters,
        r.calls,
        r.failed,
        r.left,
        r.ended,
        r.linked,
        r.aliased,
        r.merged,
        r.waiting,
        r.refused,
        r.released,
        r.recorded,
        r.commits,
        ex.calls()
    );
    Ok(())
}

/// `user` or `user:group1,group2`.
fn principal(user: &str) -> Principal {
    let (user, groups) = user.split_once(':').unwrap_or((user, ""));
    let groups: Vec<&str> = groups.split(',').filter(|g| !g.is_empty()).collect();
    Principal::new(user, &groups)
}

/// Whether `cmd` builds a memory: what it asks the models is kept in the model-call cache unless
/// `AMPUP_MEMORY_MODEL_CACHE` says otherwise, so building the same memory again (a fresh store of the same inputs, a
/// rebuild) pays for no call twice. A server serving people keeps none unless told.
fn builds(cmd: &Cmd) -> bool {
    matches!(
        cmd,
        Cmd::Backfill { .. }
            | Cmd::Compile { .. }
            | Cmd::Extract { .. }
            | Cmd::Dream { .. }
            | Cmd::Advice { .. }
            | Cmd::Aggregate { .. }
            | Cmd::Load { .. }
            | Cmd::Serve { local: Some(_), .. }
    )
}

async fn run(cmd: Cmd, direct: bool) -> Result<()> {
    if builds(&cmd) {
        memstore::extract::cache::default_to(memstore::extract::cache::build_location());
    }
    // Commands that need no catalog.
    match &cmd {
        Cmd::AdviceMergePlan { input, no_ask } => {
            let sits: Vec<memstore::advice_merge::Sit> =
                serde_json::from_slice(&std::fs::read(input)?)?;
            let d = memstore::decide::Decider::from_env()?;
            let cx = match no_ask {
                true => None,
                false => memstore::extract::Extractor::advice_from_env()?,
            };
            let scope = Scope::org("export")?;
            let plan = memstore::advice_merge::plan(
                &sits,
                |_, _| false,
                d.as_ref().filter(|_| !no_ask).map(|d| (d, None)),
                cx.as_ref(),
                &scope,
                !no_ask,
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&plan)?);
            return Ok(());
        }
        // Brings its own: everything under one directory.
        Cmd::Serve {
            scope,
            port,
            groups,
            local: Some(dir),
            background: true,
            keyed_port,
            ..
        } => {
            Scope::parse(scope)?;
            let dir = memstore::service::data_dir(dir)?;
            return memstore::service::background(
                &dir,
                scope,
                port.unwrap_or(8080),
                groups.as_deref(),
                *keyed_port,
            )
            .await;
        }
        Cmd::Serve {
            scope,
            port,
            groups,
            local: Some(dir),
            keyed_port,
            ..
        } => {
            let groups = groups.as_deref().map_or(vec![], memstore::split_list);
            return serve_local(
                dir,
                port.unwrap_or(8080),
                Scope::parse(scope)?,
                groups,
                *keyed_port,
            )
            .await;
        }
        Cmd::Service(c) => {
            return match c {
                ServiceCmd::Install { dir, port } => memstore::service::install(dir, *port).await,
                ServiceCmd::SaveModel { dir } => memstore::service::save_model(dir),
                ServiceCmd::Uninstall => memstore::service::uninstall().await,
                ServiceCmd::Status => memstore::service::status().await,
                ServiceCmd::Restart => memstore::service::restart().await,
                ServiceCmd::Logs { follow, lines } => memstore::service::logs(*follow, *lines),
            };
        }
        Cmd::Studio { port } => return memstore::service::studio(*port).await,
        Cmd::Import {
            kind,
            path,
            dir,
            port,
            dry_run,
            since,
            limit,
            yes,
            price,
        } => {
            return memstore::import::run(memstore::import::Args {
                kind: *kind,
                path: path.clone(),
                dir: dir.clone(),
                port: *port,
                dry_run: *dry_run,
                since: since.clone(),
                limit: *limit,
                yes: *yes,
                price: price.clone(),
            })
            .await;
        }
        Cmd::Held(c) => {
            return match c {
                HeldCmd::List { local_server, json } => {
                    memstore::held_cli::list(local_server.as_deref(), *json).await
                }
                HeldCmd::Approve { id, local_server } => {
                    memstore::held_cli::decide(local_server.as_deref(), id, true).await
                }
                HeldCmd::Reject { id, local_server } => {
                    memstore::held_cli::decide(local_server.as_deref(), id, false).await
                }
                HeldCmd::Auto {
                    state,
                    app,
                    local_server,
                } => {
                    memstore::held_cli::auto(
                        local_server.as_deref(),
                        state.as_deref().map(|s| s == "on"),
                        app.as_deref(),
                    )
                    .await
                }
            };
        }
        Cmd::Index(IndexArgs {
            cmd: None,
            scope: Some(scope),
            wait,
            branch,
            timeout,
            local: Some(dir),
        }) => {
            let store = local_store(dir).await?;
            if !*wait {
                return index_scope(&store, &Scope::parse(scope)?).await;
            }
            let s = memstore::search::manage::wait(
                &store,
                &Scope::parse(scope)?,
                branch.as_deref(),
                std::time::Duration::from_secs(*timeout),
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&s)?);
            return Ok(());
        }
        Cmd::Check(
            c @ CheckCmd::Collisions {
                local: Some(dir), ..
            },
        ) => {
            let catalog = memstore::platform::local_dir(dir).await?;
            let store = on_local(dir, catalog.clone());
            println!("{}", check(c.clone(), catalog, &store).await?);
            return Ok(());
        }
        Cmd::Extract {
            scope,
            limit,
            dry_run,
            branch,
            local: Some(dir),
        } => {
            let store = local_store(dir).await?;
            return extract(&store, scope, branch, *limit, *dry_run).await;
        }
        Cmd::Dream {
            scope,
            dry_run,
            calls,
            prune,
            report,
            passes,
            skills,
            local: Some(dir),
        } => {
            let store = local_store(dir).await?;
            if *skills {
                return dream_skills(&store, scope, *dry_run).await;
            }
            if *report {
                return dream_report(&store, scope, *passes).await;
            }
            if *prune {
                return prune_plan(&store, scope).await;
            }
            return dream(&store, scope, *dry_run, *calls).await;
        }
        Cmd::Load {
            dir: corpus_dir,
            episodes_per_commit,
            only,
            workspace,
            branch,
            fresh,
            local: Some(dir),
        } => {
            let store = local_store(dir).await?;
            if let Some(ws) = &workspace {
                memstore::workspace::get(&store, ws).await?;
            }
            println!(
                "{}",
                corpus::load_into(
                    &store,
                    corpus_dir,
                    *episodes_per_commit,
                    only.as_deref(),
                    workspace.as_deref(),
                    branch,
                    *fresh
                )
                .await?
            );
            return Ok(());
        }
        Cmd::Schema(SchemaCmd::Get {
            scope,
            branch,
            local: Some(dir),
        }) => {
            let store = local_store(dir).await?;
            return schema_get(&store, scope, branch).await;
        }
        Cmd::Schema(SchemaCmd::Set {
            scope,
            schema,
            branch,
            breaking,
            dry_run,
            propose,
            local: Some(dir),
        }) => {
            let store = local_store(dir).await?;
            let how = SchemaSet {
                breaking: *breaking,
                dry_run: *dry_run,
                propose: *propose,
                local: Some(dir),
            };
            return schema_set(&store, scope, schema, branch, how).await;
        }
        Cmd::LensRun {
            scope,
            team,
            lenses,
            schema,
            max_episodes,
            max_usd,
            judge_lens,
            local: Some(dir),
        } => {
            let store = local_store(dir).await?;
            return lens_run(
                &store,
                scope,
                team,
                lenses,
                schema.as_deref(),
                *max_episodes,
                *max_usd,
                judge_lens,
            )
            .await;
        }
        Cmd::LensDryRun {
            scope,
            team,
            lenses,
            schema,
            sample,
            judge,
            judge_out,
            judge_lens,
            local: Some(dir),
        } => {
            let store = local_store(dir).await?;
            return lens_dry_run(
                &store,
                scope,
                team,
                lenses,
                schema.as_deref(),
                *sample,
                *judge,
                judge_out.as_deref(),
                judge_lens,
            )
            .await;
        }
        Cmd::Backfill {
            scope,
            dry_run,
            max_episodes,
            max_usd,
            local: Some(dir),
        } => {
            let store = local_store(dir).await?;
            return backfill(&store, scope, *dry_run, *max_episodes, *max_usd).await;
        }
        Cmd::Compile {
            scope,
            sources,
            branch,
            limit,
            kind,
            retire,
            apply,
            keep,
            local: Some(dir),
        } => {
            let store = local_store(dir).await?;
            let how = CompileHow {
                kind: kind.as_deref(),
                retire: *retire,
                apply: *apply,
                keep: keep.as_deref(),
            };
            return compile(&store, scope, sources.as_deref(), branch, *limit, how).await;
        }
        Cmd::Advice {
            scope,
            acl,
            min_wrong,
            local: Some(dir),
        } => {
            let store = local_store(dir).await?;
            return advice(&store, scope, acl, *min_wrong).await;
        }
        Cmd::Runs(
            r @ RunsCmd::Load {
                local: Some(dir), ..
            },
        ) => {
            let store = local_store(dir).await?;
            return runs(&store, r.clone()).await;
        }
        Cmd::TrainLog(
            c @ (TrainLogCmd::Sweep {
                local: Some(dir), ..
            }
            | TrainLogCmd::Export {
                local: Some(dir), ..
            }),
        ) => {
            let store = local_store(dir).await?;
            return train_log(&store, c.clone()).await;
        }
        Cmd::Digest(
            c @ DigestCmd::Preview {
                server: Some(_), ..
            },
        ) => return digest_from_server(c).await,
        Cmd::Digest(c) if c.local().is_some() => {
            let store = local_store(c.local().expect("local")).await?;
            return digest(&store, c).await;
        }
        Cmd::QaLog {
            scope,
            local: Some(dir),
        } => {
            let store = local_store(dir).await?;
            return qa_log(&store, scope).await;
        }
        Cmd::Maintain {
            scope,
            keep,
            local: Some(dir),
        } => {
            let store = local_store(dir).await?;
            return maintain(&store, scope, *keep).await;
        }
        Cmd::Aggregate {
            scope,
            now,
            subject,
            dry_run,
            local: Some(dir),
        } => {
            let store = local_store(dir).await?;
            return aggregate(&store, scope, *now, subject.as_deref(), *dry_run).await;
        }
        Cmd::Skills {
            action,
            app,
            dir,
            check,
        } => {
            return memstore::hook_install::skills::cli(
                memstore::naming::BIN,
                action,
                app.as_deref(),
                dir.as_deref(),
                *check,
            );
        }
        Cmd::Hooks {
            action,
            harness,
            url,
            org,
            dry_run,
        } => {
            return memstore::hook_install::cli(
                memstore::naming::BIN,
                action,
                harness,
                url.as_deref(),
                org.as_deref(),
                *dry_run,
            );
        }
        Cmd::Hook {
            event,
            args,
            harness,
            session,
        } => {
            // Hooks off (AMPUP_MEMORY_HOOKS=off): nothing at all, as the client's own `hook`.
            if event != "status" && memstore::hook::hooks_off() {
                return Ok(());
            }
            let r = match memstore::hook::Harness::parse(harness) {
                Ok(_) if event == "outcome" => {
                    memstore::hook::outcome(session.as_deref(), args).await
                }
                Ok(h) => memstore::hook::run_in(event, h).await,
                Err(e) => Err(e),
            };
            if let Err(e) = r {
                eprintln!("ampup-memory hook {event}: {e:#}");
            }
            return Ok(());
        }
        Cmd::Mcp { hooks } => return memstore::hook::bridge(hooks.as_deref()).await,
        Cmd::Aider { args } => std::process::exit(memstore::hook::aider::run(args)?),
        Cmd::Export { what } => return memstore::hook::obsidian::run(what).await,
        Cmd::Doctor => return memstore::hook::doctor().await,
        Cmd::FactChecksEval { cases } => return fact_checks_eval(cases).await,
        Cmd::AnswerReplay { cases, notes } => return answer_replay(cases, notes.as_deref()).await,
        Cmd::SupportBundle {
            engine,
            admin_key_file,
            out,
            project,
            region,
            service,
            logs_file,
            since_minutes,
        } => {
            let logs = match (project, logs_file) {
                (Some(p), _) => memstore::support_bundle::Logs::CloudRun {
                    project: p.clone(),
                    region: region.clone(),
                    service: service.clone(),
                },
                (None, Some(f)) => memstore::support_bundle::Logs::File(f.clone()),
                (None, None) => memstore::support_bundle::Logs::None,
            };
            let dir = memstore::support_bundle::make(
                engine,
                admin_key_file.as_deref(),
                out.as_deref(),
                logs,
                *since_minutes,
            )
            .await?;
            println!("{}", dir.display());
            return Ok(());
        }
        Cmd::Preflight(PreflightCmd::Gcp {
            project,
            region,
            variant,
            runtime,
            name,
            bucket,
            vendor_customer_id,
            control_plane,
            image_registry,
            installed,
            cosign_key,
            credential,
            signature_repository,
            image,
            json,
            explain,
        }) => {
            use memstore::preflight;
            if *explain {
                print!("{}", preflight::explain());
                return Ok(());
            }
            let t = preflight::Target {
                project: project.clone(),
                region: region.clone(),
                variant: *variant,
                runtime: *runtime,
                name: name.clone(),
                bucket: bucket.clone(),
                vendor_customer_id: vendor_customer_id.clone(),
                control_plane: control_plane.clone(),
                image_registry: image_registry.clone(),
                signature_repository: signature_repository.clone(),
                image: image.clone(),
            };
            let report = if *installed {
                preflight::run_installed(
                    &t,
                    &mut memstore::provision::Shell,
                    *json,
                    cosign_key.as_deref(),
                    credential.as_deref(),
                )
                .await
            } else {
                preflight::run(&t, &mut memstore::provision::Shell, *json).await
            };
            let report = match report {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("ampup-memory preflight couldn't run: {e:#}");
                    std::process::exit(3);
                }
            };
            if *json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                report.print(VERSION);
            }
            std::process::exit(report.exit_code());
        }
        #[cfg(feature = "control-plane")]
        Cmd::Cloud(c) => return memstore::cloud::run(c).await,
        Cmd::People(p) if !memstore::people::cli::needs_catalog(p, direct)? => {
            return memstore::people::cli::run(p, None).await;
        }
        Cmd::VerifyCorpus { dir } => {
            println!("{}", corpus::verify(dir)?);
            return Ok(());
        }
        Cmd::Gen {
            seed,
            episodes,
            dir,
        } => {
            let dir = (dir != "-").then(|| std::path::Path::new(dir));
            let m = corpus::write(*seed, *episodes, dir)?;
            println!("{}", serde_json::to_string_pretty(&m)?);
            return Ok(());
        }
        // Fetches the model into AMPUP_MEMORY_MODEL_DIR when building an image, or ahead of going offline.
        Cmd::Embed { text } => {
            let v = memstore::search::embed_text(&text.join(" ")).await?;
            println!(
                "{}: {} dims, first {:?}; embedding cache: {}{}",
                memstore::search::embed::provider().describe(),
                v.len(),
                &v[..3.min(v.len())],
                memstore::search::embed_cache::describe(),
                match memstore::search::embed::model_cached() {
                    Some(_) => format!(
                        "; model files in {}",
                        memstore::search::embed::model_dir().display()
                    ),
                    None => String::new(),
                }
            );
            return Ok(());
        }
        Cmd::Schema(SchemaCmd::List) => {
            for name in memstore::query::schema::BUILTIN {
                println!(
                    "{}\n",
                    memstore::query::schema::Schema::load(name)?.summary()
                );
            }
            return Ok(());
        }
        #[cfg(feature = "control-plane")]
        Cmd::Init(a) => return memstore::onboard::init(a).await,
        Cmd::Deployment(d) => {
            use memstore::deployment::{self, Credential};
            let path = |c: &Option<PathBuf>| c.clone().unwrap_or_else(Credential::default_path);
            match d {
                DeploymentCmd::Enroll {
                    control_plane,
                    token,
                    credential,
                } => {
                    let p = path(credential);
                    let c = deployment::enroll(control_plane, token, &p).await?;
                    println!(
                        "enrolled as {} (credential in {})",
                        String::from(c.deployment),
                        p.display()
                    );
                }
                DeploymentCmd::Rotate { credential } => {
                    deployment::rotate(&path(credential)).await?;
                    println!("rotated");
                }
                DeploymentCmd::Send { file, credential } => {
                    let text = if file == "-" {
                        std::io::read_to_string(std::io::stdin())?
                    } else {
                        std::fs::read_to_string(file)?
                    };
                    memstore::telemetry::check(&text)?;
                    let batch: Vec<serde_json::Value> = text
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                        .map(serde_json::from_str)
                        .collect::<Result<_, _>>()?;
                    let c = Credential::load(&path(credential))?;
                    let (status, body) = c
                        .call("POST", "/v1/telemetry", &serde_json::Value::Array(batch))
                        .await?;
                    anyhow::ensure!(status == 200, "refused ({status}): {}", body["error"]);
                    println!("accepted {}", body["accepted"]);
                }
                DeploymentCmd::Whoami { credential } => {
                    let c = Credential::load(&path(credential))?;
                    let (status, body) =
                        c.call("GET", "/v1/whoami", &serde_json::json!({})).await?;
                    anyhow::ensure!(status == 200, "refused ({status}): {}", body["error"]);
                    println!("{}", body["deployment"].as_str().unwrap_or_default());
                }
                DeploymentCmd::Retire { credential } => {
                    let c = Credential::load(&path(credential))?;
                    let (status, body) =
                        c.call("POST", "/v1/retire", &serde_json::json!({})).await?;
                    anyhow::ensure!(status == 200, "refused ({status}): {}", body["error"]);
                    println!(
                        "retired {}",
                        body["deployment"].as_str().unwrap_or_default()
                    );
                }
            }
            return Ok(());
        }
        Cmd::Agent(a) => {
            use memstore::agent::{self, Agent, Config, Target};
            let credential = a
                .credential
                .clone()
                .unwrap_or_else(memstore::deployment::Credential::default_path);
            let target: Box<dyn Target> = match a.target.as_str() {
                "kubernetes" => Box::new(
                    match &a.kube_api {
                        Some(api) => agent::Kubernetes::at(
                            api,
                            None,
                            None,
                            a.namespace.clone().unwrap_or_else(|| "default".into()),
                            a.deployment.clone(),
                            a.container.clone(),
                        )?,
                        None => agent::Kubernetes::in_cluster(
                            a.namespace.clone(),
                            a.deployment.clone(),
                            a.container.clone(),
                        )?,
                    }
                    .with_also(a.also_deployments.clone())?,
                ),
                "cloud-run" => Box::new(agent::CloudRun),
                "snowflake" => Box::new(agent::Snowflake),
                t => anyhow::bail!("--target is kubernetes, cloud-run or snowflake, not {t}"),
            };
            let namespace = match &a.namespace {
                Some(n) => n.clone(),
                None => std::fs::read_to_string(
                    "/var/run/secrets/kubernetes.io/serviceaccount/namespace",
                )
                .map(|n| n.trim().to_string())
                .unwrap_or_else(|_| "default".into()),
            };
            let health_token = a
                .health_token_file
                .as_ref()
                .map(|f| std::fs::read_to_string(f).map(|t| t.trim().to_string()))
                .transpose()?;
            let admin_key = a
                .admin_key_file
                .as_ref()
                .map(|f| std::fs::read_to_string(f).map(|t| t.trim().to_string()))
                .transpose()?;
            let cfg = Config {
                state: a.state.clone().unwrap_or_else(|| {
                    Config::default_state(&credential, a.telemetry_mirror.clone())
                }),
                credential,
                credential_secret: a.credential_secret.clone(),
                telemetry_mirror: a.telemetry_mirror.clone(),
                control_plane_key: a.control_plane_key.clone(),
                trust_on_first_use: a.trust_control_plane_key_on_first_use,
                image_repository: a.image_repository.clone(),
                drift_mode: a.drift_mode,
                embed_providers: a
                    .embed_providers
                    .iter()
                    .map(|p| p.trim().to_string())
                    .collect(),
                health_url: a.health_url.clone().unwrap_or_else(|| {
                    format!("http://{}.{namespace}.svc:8080/healthz", a.deployment)
                }),
                health_token,
                poll: std::time::Duration::from_secs(a.poll_seconds.max(1)),
                rollout_timeout: std::time::Duration::from_secs(a.rollout_timeout_seconds),
                health_timeout: std::time::Duration::from_secs(a.health_timeout_seconds),
                check_every: std::time::Duration::from_secs(5),
                cosign_key: a
                    .cosign_key
                    .as_deref()
                    .map(memstore::cosign::PublicKey::from_pem_file)
                    .transpose()?,
                allow_unsigned_images: a.allow_unsigned_images,
                registry_auth: a
                    .registry_auth
                    .as_deref()
                    .map(memstore::cosign::RegistryAuth::parse)
                    .transpose()?,
                registry_api: a.registry_url.clone(),
                metadata_host: a.metadata_host.clone(),
                signature_repository: a.signature_repository.clone(),
                engine_url: a.engine_url.clone(),
                admin_key,
                support_poll: std::time::Duration::from_secs(a.support_poll_seconds.max(1)),
            };
            let mut agent = Agent::start(cfg, target).await?;
            if a.once {
                agent.tick().await?;
            } else {
                agent.run().await?;
            }
            return Ok(());
        }
        Cmd::Sources(cmd) => {
            match cmd {
                SourcesCmd::Add {
                    kind,
                    target,
                    since,
                    dir,
                } => {
                    let dir = memstore::service::data_dir(dir)?;
                    let source = memstore::sources::add(&dir, kind, target, since.as_deref())?;
                    println!(
                        "reading {} from {}: a running `serve --local` on {} starts within a minute",
                        source.key(),
                        since.as_deref().unwrap_or("30 days back"),
                        dir.display()
                    );
                }
                SourcesCmd::Remove { kind, target, dir } => {
                    let dir = memstore::service::data_dir(dir)?;
                    match memstore::sources::remove(&dir, kind, target)? {
                        true => println!("no longer reading {kind}:{target}; what it wrote stays"),
                        false => anyhow::bail!("{kind}:{target} isn't a source"),
                    }
                }
                SourcesCmd::List { dir } => {
                    let dir = memstore::service::data_dir(dir)?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&memstore::sources::list(&dir)?)?
                    );
                }
            }
            return Ok(());
        }
        Cmd::Telemetry(TelemetryCmd::Check { file }) => {
            let text = if file == "-" {
                std::io::read_to_string(std::io::stdin())?
            } else {
                std::fs::read_to_string(file)?
            };
            let n = memstore::telemetry::check(&text)?;
            println!(
                "{n} payloads hold to contract {}",
                memstore::telemetry::CONTRACT
            );
            return Ok(());
        }
        Cmd::Telemetry(TelemetryCmd::Schema) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&memstore::telemetry::schema())?
            );
            return Ok(());
        }
        Cmd::Schema(SchemaCmd::Check { schema }) => {
            println!(
                "{}",
                memstore::query::schema::Schema::load(schema)?.summary()
            );
            return Ok(());
        }
        Cmd::RetractFacts {
            scope,
            fact,
            extractor,
            facts_file,
            local: None,
            local_server,
        } if local_server.is_some() || std::env::var_os("AMPUP_MEMORY_PLATFORM").is_none() => {
            anyhow::ensure!(
                facts_file.is_none(),
                "--facts-file retracts as the catalog's owner: with --local <DIR> (the server stopped) or a hosted catalog"
            );
            return memstore::retract_cli::run(
                local_server.as_deref(),
                scope,
                fact.as_deref(),
                extractor.as_deref(),
            )
            .await;
        }
        Cmd::RetractFacts {
            scope,
            fact,
            extractor,
            facts_file,
            local: Some(dir),
            ..
        } => {
            let store = local_store(dir).await?;
            memstore::shared_answers::install_object_for(&store);
            if let Some(file) = facts_file {
                return retract_fact_file(&store, scope, file).await;
            }
            return retract_facts(&store, scope, fact.as_deref(), extractor.as_deref()).await;
        }
        Cmd::CompactLedger {
            dry_run,
            local: Some(dir),
        } => {
            let store = local_store(dir).await?;
            memstore::shared_answers::install_object_for(&store);
            return compact_ledger(&store, *dry_run).await;
        }
        Cmd::MergeSubjects {
            scope,
            from,
            into,
            plan,
            local: Some(dir),
        } => {
            let store = local_store(dir).await?;
            memstore::shared_answers::install_object_for(&store);
            return merge_subjects(
                &store,
                scope,
                from.as_deref(),
                into.as_deref(),
                plan.as_deref(),
            )
            .await;
        }
        Cmd::EpisodeType(e) => return episode_type(e),
        Cmd::Dataset(d) => return dataset(d).await,
        _ => {}
    }
    let catalog = platform::catalog_from_env().await?;
    let store = Store::new(catalog.clone());
    // What a command removes purges the answers servers share (`AMPUP_MEMORY_SHARED_ANSWERS=object`), as a
    // server's removals do. A server installs its own.
    if !matches!(cmd, Cmd::Serve { .. }) {
        memstore::shared_answers::install_object_for(&store);
    }
    match cmd {
        Cmd::DreamSchedule {
            scope,
            tick,
            budget_seconds,
            compact,
        } => {
            anyhow::ensure!(
                std::env::var("AMPUP_MEMORY_PLATFORM").is_ok_and(|p| p != "local"),
                "Kubernetes dream schedulers require a shared catalog"
            );
            let job = memstore::dream_jobs::kubernetes::schedule(
                &store,
                &Scope::parse(&scope)?,
                &tick,
                budget_seconds,
                compact,
            )
            .await?;
            println!("dream {}: {:?}", job.id, job.status);
            anyhow::ensure!(
                job.error.is_none(),
                "dream launch was not confirmed; retry this schedule tick"
            );
        }
        Cmd::DreamJob {
            scope,
            id,
            owner,
            execution,
        } => {
            anyhow::ensure!(
                std::env::var("AMPUP_MEMORY_PLATFORM").is_ok_and(|p| p != "local"),
                "Kubernetes dream workers require a shared catalog, not a local platform"
            );
            let job = memstore::dream_jobs::kubernetes::worker(
                &store,
                &Scope::parse(&scope)?,
                &id,
                &owner,
                &execution,
            )
            .await?;
            println!("dream {}: {:?}", job.id, job.status);
            anyhow::ensure!(
                matches!(
                    job.status,
                    memstore::dream_jobs::Status::Completed
                        | memstore::dream_jobs::Status::Canceled
                ),
                "dream failed: {}",
                job.error.as_deref().unwrap_or("unknown failure")
            );
        }
        Cmd::Smoke { scope } => println!("{}", smoke(&store, &Scope::parse(&scope)?).await?),
        Cmd::Put {
            scope,
            acl,
            entity,
            predicate,
            value,
        } => {
            // A claim is recorded as its own episode, so the fact has an access set (D-6, D-8).
            let scope = Scope::parse(&scope)?;
            store.ensure_scope(&scope).await?;
            let acl: Vec<&str> = acl.split(',').collect();
            let claim = format!("cli claim: {entity} {predicate} {value}");
            let ep = Episode::new("note:cli:claim", claim.as_bytes(), &acl);
            memstore::episode_types::check_all(std::slice::from_ref(&ep))?;
            let fact = Fact::new(&entity, &predicate, &value).from_episodes(&[&ep]);
            let id = store.commit(&scope, "cli", &[ep], &[fact]).await?;
            println!("committed {id}");
        }
        Cmd::Ingest {
            scope,
            source,
            acl,
            body,
        } => {
            let scope = Scope::parse(&scope)?;
            store.ensure_scope(&scope).await?;
            let acl: Vec<&str> = acl.split(',').collect();
            let ep = Episode::new(&source, body.as_bytes(), &acl);
            memstore::episode_types::check_all(std::slice::from_ref(&ep))?;
            store
                .commit(&scope, "cli", std::slice::from_ref(&ep), &[])
                .await?;
            println!("episode {}", ep.episode_id);
        }
        Cmd::Close {
            scope,
            fact_id,
            when,
            acl,
            reason,
        } => {
            let scope = Scope::parse(&scope)?;
            let end = memstore::query::schema::parse_instant(&when)?;
            let acl: Vec<&str> = acl.split(',').collect();
            let body = format!("cli closure of {fact_id} at {when}: {}", reason.join(" "));
            let ep = Episode::new("note:cli:close", body.as_bytes(), &acl);
            memstore::episode_types::check_all(std::slice::from_ref(&ep))?;
            let id = store
                .close_facts(
                    &scope,
                    memstore::MAIN,
                    "cli",
                    &[(&memstore::FactId::from(fact_id.as_str()), end, &ep)],
                )
                .await?;
            println!("committed {id} (episode {})", ep.episode_id);
        }
        Cmd::Get {
            scope,
            user,
            groups,
        } => {
            let groups: Vec<&str> = groups.iter().flat_map(|g| g.split(',')).collect();
            let who = Principal::new(&user, &groups);
            for f in store.read(&Scope::parse(&scope)?, &who, None).await? {
                println!("{}\t{}\t{}\t{}", f.entity, f.predicate, f.value, f.fact_id);
            }
        }
        Cmd::Bench {
            scope,
            reads,
            gap_ms,
        } => bench(&store, &Scope::parse(&scope)?, reads, gap_ms).await?,
        Cmd::Maintain { scope, keep, .. } => maintain(&store, &scope, keep).await?,
        Cmd::CompactLedger { dry_run, .. } => compact_ledger(&store, dry_run).await?,
        Cmd::Schema(SchemaCmd::Get { scope, branch, .. }) => {
            schema_get(&store, &scope, &branch).await?
        }
        Cmd::Schema(SchemaCmd::Set {
            scope,
            schema,
            branch,
            breaking,
            dry_run,
            propose,
            ..
        }) => {
            let how = SchemaSet {
                breaking,
                dry_run,
                propose,
                local: None,
            };
            schema_set(&store, &scope, &schema, &branch, how).await?
        }
        Cmd::QaLog { scope, .. } => qa_log(&store, &scope).await?,
        Cmd::Digest(c) => digest(&store, &c).await?,
        Cmd::Runs(r) => runs(&store, r).await?,
        Cmd::TrainLog(c) => train_log(&store, c).await?,
        Cmd::Compile {
            scope,
            sources,
            branch,
            limit,
            kind,
            retire,
            apply,
            keep,
            ..
        } => {
            let how = CompileHow {
                kind: kind.as_deref(),
                retire,
                apply,
                keep: keep.as_deref(),
            };
            compile(&store, &scope, sources.as_deref(), &branch, limit, how).await?
        }
        Cmd::LensRun {
            scope,
            team,
            lenses,
            schema,
            max_episodes,
            max_usd,
            judge_lens,
            ..
        } => {
            lens_run(
                &store,
                &scope,
                &team,
                &lenses,
                schema.as_deref(),
                max_episodes,
                max_usd,
                &judge_lens,
            )
            .await?
        }
        Cmd::LensDryRun {
            scope,
            team,
            lenses,
            schema,
            sample,
            judge,
            judge_out,
            judge_lens,
            ..
        } => {
            lens_dry_run(
                &store,
                &scope,
                &team,
                &lenses,
                schema.as_deref(),
                sample,
                judge,
                judge_out.as_deref(),
                &judge_lens,
            )
            .await?
        }
        Cmd::Backfill {
            scope,
            dry_run,
            max_episodes,
            max_usd,
            ..
        } => backfill(&store, &scope, dry_run, max_episodes, max_usd).await?,
        Cmd::Advice {
            scope,
            acl,
            min_wrong,
            ..
        } => advice(&store, &scope, &acl, min_wrong).await?,
        Cmd::RetractFacts {
            scope,
            facts_file: Some(file),
            ..
        } => retract_fact_file(&store, &scope, &file).await?,
        Cmd::RetractFacts {
            scope,
            fact,
            extractor,
            ..
        } => retract_facts(&store, &scope, fact.as_deref(), extractor.as_deref()).await?,
        Cmd::MergeSubjects {
            scope,
            from,
            into,
            plan,
            ..
        } => {
            merge_subjects(
                &store,
                &scope,
                from.as_deref(),
                into.as_deref(),
                plan.as_deref(),
            )
            .await?
        }
        Cmd::Query { scope, user, query } => {
            let text = match query.strip_prefix('@') {
                Some(path) => std::fs::read_to_string(path)?,
                None => query,
            };
            let ir: serde_json::Value = serde_json::from_str(&text)?;
            let session = store.pin(&Scope::parse(&scope)?, memstore::MAIN).await?;
            let t = std::time::Instant::now();
            let answer =
                memstore::query::run_json(&store, &session, &principal(&user), &ir).await?;
            println!("{}", serde_json::to_string_pretty(&answer)?);
            eprintln!("{} ms", t.elapsed().as_millis());
        }
        Cmd::Index(IndexArgs { cmd: Some(c), .. }) => index_cmd(&store, catalog, c).await?,
        Cmd::Index(IndexArgs {
            cmd: None,
            scope: Some(scope),
            wait: true,
            branch,
            timeout,
            ..
        }) => {
            let s = memstore::search::manage::wait(
                &store,
                &Scope::parse(&scope)?,
                branch.as_deref(),
                std::time::Duration::from_secs(timeout),
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&s)?);
        }
        Cmd::Index(IndexArgs {
            cmd: None,
            scope: None,
            ..
        }) => anyhow::bail!("ampup-memory index <scope>, or index status|rebuild|verify|list|drop"),
        Cmd::Index(IndexArgs {
            cmd: None,
            scope: Some(scope),
            ..
        }) => {
            index_scope(&store, &Scope::parse(&scope)?).await?;
        }
        Cmd::Serve {
            scope,
            port,
            groups,
            local,
            workspaces,
            ..
        } => {
            let groups = groups.map_or(vec![], |g| memstore::split_list(&g));
            anyhow::ensure!(
                local.is_none(),
                "--local is served before a catalog is opened"
            );
            memstore::server::serve_with(
                port.unwrap_or(8080),
                Scope::parse(&scope)?,
                groups,
                memstore::server::Options {
                    workspaces,
                    ..Default::default()
                },
            )
            .await?;
        }
        Cmd::SearchBatch { input, output } => search_batch(&store, &input, &output).await?,
        Cmd::Search { scope, user, text } => {
            let t = std::time::Instant::now();
            let hits = memstore::search::search(
                &store,
                &Scope::parse(&scope)?,
                memstore::MAIN,
                &principal(&user),
                &text.join(" "),
                10,
                Some(i64::MAX),
            )
            .await?;
            for h in &hits {
                println!(
                    "{:>2} {:>7.3} {:>6.4} {}{} {} {}",
                    h.terms_matched,
                    h.bm25,
                    h.score,
                    if h.from_tail { "(tail) " } else { "" },
                    h.fact.entity,
                    h.fact.predicate,
                    h.fact.value
                );
            }
            println!("{} hits in {} ms", hits.len(), t.elapsed().as_millis());
        }
        Cmd::Extract {
            scope,
            limit,
            dry_run,
            branch,
            ..
        } => extract(&store, &scope, &branch, limit, dry_run).await?,
        Cmd::Dream {
            scope,
            skills: true,
            dry_run,
            ..
        } => dream_skills(&store, &scope, dry_run).await?,
        Cmd::Dream {
            scope,
            report: true,
            passes,
            ..
        } => dream_report(&store, &scope, passes).await?,
        Cmd::Dream {
            scope, prune: true, ..
        } => prune_plan(&store, &scope).await?,
        Cmd::Dream {
            scope,
            dry_run,
            calls,
            ..
        } => dream(&store, &scope, dry_run, calls).await?,
        Cmd::Aggregate {
            scope,
            now,
            subject,
            dry_run,
            ..
        } => aggregate(&store, &scope, now, subject.as_deref(), dry_run).await?,
        Cmd::BackfillQuotes { scope, redo } => {
            println!(
                "{}",
                store
                    .backfill_quotes(&Scope::parse(&scope)?, "backfill", redo)
                    .await?
            );
        }
        Cmd::Load {
            dir,
            episodes_per_commit,
            only,
            workspace,
            branch,
            fresh,
            local: _,
        } => {
            if let Some(ws) = &workspace {
                memstore::workspace::get(&store, ws).await?;
            }
            println!(
                "{}",
                corpus::load_into(
                    &store,
                    &dir,
                    episodes_per_commit,
                    only.as_deref(),
                    workspace.as_deref(),
                    &branch,
                    fresh
                )
                .await?
            );
        }
        Cmd::Workspace(w) => workspace(&store, w).await?,
        Cmd::Eval { dir, scope, warm } => {
            let scope = scope.as_deref().filter(|s| *s != "all");
            if warm {
                corpus::eval(&store, &dir, scope).await?;
            }
            let r = corpus::eval(&store, &dir, scope).await?;
            println!("{}", serde_json::to_string_pretty(&r)?);
            let wrong: usize = r.by_category.values().map(|(ok, n)| n - ok).sum();
            anyhow::ensure!(wrong == 0, "{wrong} gold questions answered wrong");
        }
        Cmd::Check(c) => println!("{}", check(c, catalog, &store).await?),
        Cmd::People(p) => memstore::people::cli::run(&p, Some(&store)).await?,
        Cmd::VerifyCorpus { .. }
        | Cmd::FactChecksEval { .. }
        | Cmd::AnswerReplay { .. }
        | Cmd::Hook { .. }
        | Cmd::Mcp { .. }
        | Cmd::Aider { .. }
        | Cmd::Export { .. }
        | Cmd::Doctor
        | Cmd::Preflight(_)
        | Cmd::SupportBundle { .. }
        | Cmd::Hooks { .. }
        | Cmd::Skills { .. }
        | Cmd::Service(_)
        | Cmd::Sources(_)
        | Cmd::Studio { .. }
        | Cmd::Held(_)
        | Cmd::Import { .. }
        | Cmd::Front(_)
        | Cmd::Connect(_)
        | Cmd::Devices(_)
        | Cmd::Ca(_)
        | Cmd::Gen { .. }
        | Cmd::Embed { .. }
        | Cmd::Dataset(_)
        | Cmd::Schema(SchemaCmd::List)
        | Cmd::Schema(SchemaCmd::Check { .. })
        | Cmd::EpisodeType(_)
        | Cmd::Telemetry(_)
        | Cmd::Deployment(_)
        | Cmd::AdviceMergePlan { .. }
        | Cmd::Agent(_) => {
            unreachable!("handled before the catalog")
        }
        #[cfg(feature = "control-plane")]
        Cmd::Cloud(_) | Cmd::Init(_) => unreachable!("handled before the catalog"),
        #[cfg(feature = "personal")]
        Cmd::Personal(_) => unreachable!("handled before the catalog"),
    }
    Ok(())
}

/// `episode-type`: the episode types, their catalogs, and how a body splits into the units facts cite.
fn episode_type(cmd: &EpisodeTypeCmd) -> Result<()> {
    use memstore::episode_types as et;
    match cmd {
        EpisodeTypeCmd::List => {
            for t in et::all() {
                let c = et::catalog(*t)?;
                let preds: usize = c.types.values().map(|d| d.predicates.len()).sum();
                let prefixes = t.source_prefixes().join(" ");
                println!(
                    "{:13} {:11} {:3} predicates  model: {:3}  sources: {prefixes}",
                    t.name(),
                    format!("{:?}", t.format()).to_lowercase(),
                    preds,
                    if t.uses_model() { "yes" } else { "no" },
                );
            }
        }
        EpisodeTypeCmd::Show { name } => {
            let t = et::by_name(name)?;
            println!("{}\n", et::catalog(t)?.summary());
            println!(
                "items (named <type>:<episode>#<n> by the engine): {}",
                t.items().join(", ")
            );
            println!(
                "written by the engine, not the model: {}",
                t.engine_predicates().join(", ")
            );
            println!("instructions: {}", t.instructions());
        }
        EpisodeTypeCmd::Units {
            name,
            file,
            source,
            quote,
        } => {
            let body = std::fs::read(file).map_err(|e| anyhow::anyhow!("read {file}: {e}"))?;
            let mut ep = memstore::Episode::new(source, &body, &["*"]);
            ep.source = source.clone();
            let t = if name == "auto" {
                et::of(&ep).ok_or_else(|| {
                    anyhow::anyhow!("source {source:?} is of no episode type: {}", et::known())
                })?
            } else {
                et::by_name(name)?
            };
            let units = t.units(&ep)?;
            println!("{} ({:?}): {} units", t.name(), t.format(), units.len());
            match quote {
                None => {
                    for u in units.iter().take(20) {
                        println!(
                            "  {:>4}  {:28}  {}",
                            u.index,
                            u.cite.describe(),
                            u.text.chars().take(90).collect::<String>()
                        );
                    }
                    for f in t.engine_facts(&ep, &units)? {
                        println!(
                            "  engine fact: {} {} = {}  ({})",
                            f.subject,
                            f.predicate,
                            f.value,
                            f.cite.describe()
                        );
                    }
                }
                Some(q) => match et::locate(&units, q, None) {
                    Some(u) => println!(
                        "cites unit {}: {}  {}",
                        u.index,
                        u.cite.describe(),
                        serde_json::to_string(&u.cite)?
                    ),
                    None => anyhow::bail!("the quote is in no unit"),
                },
            }
        }
    }
    Ok(())
}

/// The schema a team's lenses read with: `named` (a built-in's name or a JSON file) at its own version, else the
/// team scope's schema at its version on main.
async fn team_schema(
    store: &Store,
    org: &Scope,
    team: &str,
    schema: Option<&str>,
) -> Result<(memstore::query::schema::Schema, u32)> {
    Ok(match schema {
        Some(s) => {
            let text = match memstore::query::schema::builtin(s) {
                Some(t) => t.to_string(),
                None => std::fs::read_to_string(s)
                    .map_err(|e| anyhow::anyhow!("schema {s}: not a built-in, and {e}"))?,
            };
            let parsed = memstore::query::schema::Schema::parse(&text)?;
            let v = parsed.version;
            (parsed, v)
        }
        None => {
            let team_scope = Scope::team(org.org_name().unwrap_or_default(), team)?;
            // A team nothing was written to has no tables yet, so no schema either.
            let history = store
                .schema_history(&team_scope, memstore::MAIN)
                .await
                .unwrap_or_default();
            let Some(s) = history.last() else {
                anyhow::bail!("{team_scope} has no schema: name one with --schema")
            };
            ((**s).clone(), history.len() as u32)
        }
    })
}

/// `memstore lens-run`: each lens, in the file's order, over what it hasn't decided.
#[allow(clippy::too_many_arguments)]
async fn lens_run(
    store: &Store,
    scope: &str,
    team: &str,
    lenses: &std::path::Path,
    schema: Option<&str>,
    max_episodes: usize,
    max_usd: Option<f64>,
    judge_lens: &[String],
) -> Result<()> {
    use memstore::extract::goals::lens;
    let org = Scope::parse(scope)?;
    anyhow::ensure!(
        org.team_name().is_none(),
        "{org} is a team: a lens reads its org's scope (org:<org>)"
    );
    let ex = memstore::extract::Extractor::from_env()?.ok_or_else(|| anyhow::anyhow!(NO_MODEL))?;
    let opts = lens::RunOpts {
        max_episodes,
        max_usd,
        price: extract_price()?,
    };
    let all = lens::parse_lenses(&std::fs::read_to_string(lenses)?)?;
    judged_lenses_exist(&all, judge_lens)?;
    let judge = match judge_lens.is_empty() {
        true => None,
        false => Some(lens::Judge::from_env()?.ok_or_else(|| {
            anyhow::anyhow!(
                "--judge-lens: no decisions model on extraction's route to judge relevance (AMPUP_MEMORY_DECIDE)"
            )
        })?),
    };
    let (schema, version) = team_schema(store, &org, team, schema).await?;
    // Notes pinned to no team, routed among the org's teams with lenses as the server routes them.
    let dir = memstore::people::directory::Directory::load(store).await?;
    let router = lens::Router::for_org(&dir, org.org_name().unwrap_or_default())?;
    match &router {
        Some(r) => eprintln!("note router {}", r.version()),
        None => eprintln!("no note router: every notes lens reads every note"),
    }
    let mut earlier: Vec<String> = vec![];
    let mut runs = vec![];
    for l in all {
        let judged = judge.as_ref().filter(|_| judge_lens.contains(&l.id));
        let ready = lens::Ready::new(team, l, schema.clone(), version)?;
        let r = lens::run(
            store,
            &org,
            team,
            &ready,
            &earlier,
            &ex,
            judged,
            router.as_ref(),
            &opts,
        )
        .await?;
        eprintln!(
            "lens {}: {} read, {} facts, {} skipped by the judge, {} unjudged, {} engine-read, {} read by an \
             earlier lens, {} failed, notes {} routed here, {} away, {} unanswered{}",
            r.lens,
            r.read,
            r.facts,
            r.skipped,
            r.unjudged,
            r.engine_read,
            r.read_by_earlier_lens,
            r.failed,
            r.routed_here,
            r.routed_away,
            r.unrouted,
            r.stopped
                .as_deref()
                .map(|w| format!("; stopped: {w}"))
                .unwrap_or_default()
        );
        earlier.push(ready.key.clone());
        runs.push(r);
    }
    println!("{}", serde_json::to_string_pretty(&runs)?);
    Ok(())
}

/// Every --judge-lens names a lens of the file.
fn judged_lenses_exist(
    lenses: &[memstore::extract::goals::lens::Lens],
    judge_lens: &[String],
) -> Result<()> {
    for id in judge_lens {
        anyhow::ensure!(
            lenses.iter().any(|l| &l.id == id),
            "--judge-lens {id}: no such lens in the file"
        );
    }
    Ok(())
}

/// `memstore lens-dry-run`: what each lens would read in the org, counted; nothing read or written.
#[allow(clippy::too_many_arguments)]
async fn lens_dry_run(
    store: &Store,
    scope: &str,
    team: &str,
    lenses: &std::path::Path,
    schema: Option<&str>,
    sample: usize,
    judge_sample: usize,
    judge_out: Option<&std::path::Path>,
    judge_lens: &[String],
) -> Result<()> {
    use memstore::extract::goals::lens;
    let org = Scope::parse(scope)?;
    anyhow::ensure!(
        org.team_name().is_none(),
        "{org} is a team: a lens reads its org's scope (org:<org>)"
    );
    let ex = memstore::extract::Extractor::from_env()?.ok_or_else(|| anyhow::anyhow!(NO_MODEL))?;
    let price = extract_price()?;
    let (schema, version) = team_schema(store, &org, team, schema).await?;
    let all = lens::parse_lenses(&std::fs::read_to_string(lenses)?)?;
    judged_lenses_exist(&all, judge_lens)?;
    let judge = lens::Judge::from_env()?;
    anyhow::ensure!(
        judge_sample == 0 || judge.is_some(),
        "--judge: no decisions model on extraction's route (AMPUP_MEMORY_DECIDE)"
    );
    if let Some(d) = judge_out {
        std::fs::create_dir_all(d)?;
    }
    let mut runs = vec![];
    for l in all {
        let judged = judge.as_ref().filter(|_| judge_lens.contains(&l.id));
        let ready = lens::Ready::new(team, l, schema.clone(), version)?;
        let r = lens::dry_run(
            store,
            &org,
            &ready,
            &ex,
            judged,
            sample,
            judge_sample,
            price,
        )
        .await?;
        if let Some(d) = judge_out {
            let (mut label, mut scores) = (String::new(), String::new());
            for (id, source, text, p) in &r.judged_episodes {
                label.push_str(
                    &serde_json::json!({"id": id, "source": source, "text": text}).to_string(),
                );
                label.push('\n');
                scores.push_str(&serde_json::json!({"id": id, "p": p}).to_string());
                scores.push('\n');
            }
            std::fs::write(d.join(format!("{}.label.jsonl", r.lens)), label)?;
            std::fs::write(d.join(format!("{}.scores.jsonl", r.lens)), scores)?;
        }
        eprintln!(
            "lens {} ({}, {}): {} selected = {} decided + {} kept by filter + {} to judge{}",
            r.lens,
            r.name,
            r.connector,
            r.selected,
            r.decided,
            r.kept_by_filter,
            r.to_judge,
            if r.sums { "" } else { "  (DOES NOT SUM)" }
        );
        runs.push(r);
    }
    // An episode two of the team's lenses select is read twice, and the team gets each fact twice.
    let mut by: std::collections::HashMap<&str, Vec<&str>> = Default::default();
    for r in &runs {
        for id in &r.selected_ids {
            by.entry(id).or_default().push(&r.lens);
        }
    }
    let mut overlaps: std::collections::BTreeMap<String, usize> = Default::default();
    for lenses in by.values().filter(|l| l.len() > 1) {
        let mut l = lenses.clone();
        l.sort();
        *overlaps.entry(l.join(" + ")).or_default() += 1;
    }
    for (pair, n) in &overlaps {
        eprintln!("{n} episodes selected by more than one lens: {pair}");
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({ "lenses": runs, "overlaps": overlaps }))?
    );
    Ok(())
}

/// `memstore backfill`: read the history the schema's `extract` section names with the schema as it stands, within
/// the limits given.
async fn backfill(
    store: &Store,
    scope: &str,
    dry_run: bool,
    max_episodes: usize,
    max_usd: Option<f64>,
) -> Result<()> {
    let ex = memstore::extract::Extractor::from_env()?.ok_or_else(|| anyhow::anyhow!(NO_MODEL))?;
    let price = extract_price()?;
    let opts = memstore::extract::goals::Backfill {
        dry_run,
        max_episodes,
        max_usd,
        price,
    };
    let r = memstore::extract::goals::backfill(store, &Scope::parse(scope)?, &ex, &opts).await?;
    println!("{}", serde_json::to_string_pretty(&r)?);
    Ok(())
}

/// Bring a scope's facts and passage indexes up to date (`memstore index <scope>`).
async fn index_scope(store: &Store, scope: &Scope) -> Result<()> {
    // Texts embedded by the model and reused from the embedding cache, during what follows.
    let since = |(h0, m0): (u64, u64)| {
        let (h, m) = memstore::search::embed_cache::counts();
        (m - m0, h - h0)
    };
    let (t, c) = (
        std::time::Instant::now(),
        memstore::search::embed_cache::counts(),
    );
    let (rows, files) = memstore::search::update(store, scope).await?;
    let (embedded, reused) = since(c);
    println!(
        "indexed {rows} rows from {files} new data files ({embedded} embedded, {reused} from the embedding cache) in {:.1}s",
        t.elapsed().as_secs_f64()
    );
    let (t, c) = (
        std::time::Instant::now(),
        memstore::search::embed_cache::counts(),
    );
    let (passages, files, _) = memstore::search::passages::update(store, scope).await?;
    let (embedded, reused) = since(c);
    println!(
        "indexed {passages} passages ({embedded} embedded, {reused} from the embedding cache, the rest kept their vectors) from {files} new episodes files in {:.1}s",
        t.elapsed().as_secs_f64()
    );
    memstore::turns::sync_now(store, scope).await?;
    Ok(())
}

async fn index_cmd(
    store: &Store,
    catalog: std::sync::Arc<dyn iceberg::Catalog>,
    c: IndexCmd,
) -> Result<()> {
    use memstore::search::manage;
    let elsewhere = |base: &str| {
        let (bytes, overlap) = store.chunking();
        Store::new(catalog.clone())
            .with_index_base(base)
            .with_chunking(bytes, overlap)
    };
    match c {
        IndexCmd::Status { scope } => {
            let s = manage::status(store, &Scope::parse(&scope)?).await?;
            println!("{}", serde_json::to_string_pretty(&s)?);
        }
        IndexCmd::Rebuild { scope, to } => {
            println!(
                "{}",
                manage::rebuild(&elsewhere(&to), &Scope::parse(&scope)?).await?
            );
        }
        IndexCmd::Verify { scope, against } => {
            let temp =
                std::env::temp_dir().join(format!("memstore-verify-{}", uuid::Uuid::new_v4()));
            let base = against.unwrap_or_else(|| temp.display().to_string());
            let r = manage::verify(store, &elsewhere(&base), &Scope::parse(&scope)?).await;
            let _ = std::fs::remove_dir_all(&temp);
            println!("{}", r?);
        }
        IndexCmd::List { scope } => {
            for i in manage::list(store, &Scope::parse(&scope)?).await? {
                println!("{i}");
            }
        }
        IndexCmd::Drop { scope, dir } => {
            manage::drop_dir(store, &Scope::parse(&scope)?, &dir).await?;
            println!("dropped {dir} of {scope}");
        }
    }
    Ok(())
}

async fn workspace(store: &Store, w: WorkspaceCmd) -> Result<()> {
    use memstore::workspace as ws;
    let owner = memstore::people::cli::owner();
    let pretty = |v: &serde_json::Value| serde_json::to_string_pretty(v).unwrap_or_default();
    match w {
        WorkspaceCmd::Create {
            ws: name,
            schema,
            ttl,
            max_episodes,
            max_facts,
            max_index_bytes,
        } => {
            let loaded = match &schema {
                Some(s) => Some(memstore::query::schema::Schema::load(s)?),
                None => None,
            };
            let expires_at = match ttl {
                Some(t) => Some(
                    chrono::Utc::now().timestamp_micros() + ws::parse_ttl(&t)?.as_micros() as i64,
                ),
                None => None,
            };
            let spec = ws::Spec {
                schema,
                expires_at,
                limits: ws::Limits {
                    max_episodes,
                    max_facts,
                    max_index_bytes,
                },
            };
            println!(
                "{}",
                pretty(&ws::create(store, &owner, &name, spec, loaded.as_ref()).await?)
            );
        }
        WorkspaceCmd::List => {
            for w in ws::list(store).await? {
                println!("{w}");
            }
        }
        WorkspaceCmd::Show { ws: name } => println!("{}", pretty(&ws::show(store, &name).await?)),
        WorkspaceCmd::Branch { ws: name, branch } => {
            ws::branch(store, &owner.user, &name, &branch).await?;
            println!("{name}: branch {branch} from main");
        }
        WorkspaceCmd::Snapshot {
            ws: name,
            label,
            branch,
        } => {
            let s = ws::snapshot(store, &owner.user, &name, &branch, label.as_deref()).await?;
            println!("{}", s.id);
            for gap in ws::unindexed(store, &s).await? {
                eprintln!("note: {gap}");
            }
        }
        WorkspaceCmd::Delete { ws: name, confirm } => {
            println!(
                "{}",
                ws::delete(store, &owner, &name, confirm.as_deref()).await?
            );
        }
        WorkspaceCmd::Gc => {
            let gone = ws::gc(store, &owner).await?;
            if gone.is_empty() {
                println!("no workspace is past its time to live");
            }
            for g in gone {
                println!("{g}");
            }
        }
    }
    Ok(())
}

async fn dataset(d: &DatasetCmd) -> Result<()> {
    match d {
        DatasetCmd::List => {
            for (name, latest) in memstore::harness::dataset::list().await? {
                println!("{name}\t{latest}");
            }
        }
        DatasetCmd::Get { spec, dir } => {
            let name = spec.split('@').next().unwrap_or(spec);
            let dir = dir
                .clone()
                .unwrap_or_else(|| PathBuf::from(format!("corpora/{name}")));
            let (fetched, kept) = memstore::harness::dataset::get(spec, &dir).await?;
            println!(
                "{spec} -> {}: {fetched} fetched, {kept} already there",
                dir.display()
            );
        }
        DatasetCmd::Put {
            name,
            dir,
            version,
            description,
        } => {
            let version = version
                .clone()
                .unwrap_or_else(|| chrono::Utc::now().format("%Y%m%d-%H%M").to_string());
            let n = memstore::harness::dataset::put(name, dir, &version, description).await?;
            println!("{name}@{version}: {n} files");
        }
    }
    Ok(())
}

async fn check(
    c: CheckCmd,
    catalog: std::sync::Arc<dyn iceberg::Catalog>,
    store: &Store,
) -> Result<String> {
    use memstore::harness::checks;
    Ok(match c {
        CheckCmd::Concurrent {
            scope,
            writers,
            commits,
            shared,
        } => {
            checks::concurrent_commits(catalog, &Scope::parse(&scope)?, writers, commits, shared)
                .await?
        }
        CheckCmd::Collisions { scope, .. } => {
            let shared = store.shared_episodes(&Scope::parse(&scope)?).await?;
            let mut out = format!(
                "{} episode(s) with rows from more than one source\n",
                shared.len()
            );
            for (id, rows) in shared {
                out.push_str(&format!("{id}\n"));
                for (source, acl, at) in rows {
                    let when = chrono::DateTime::from_timestamp_micros(at)
                        .map_or(at.to_string(), |t| t.to_rfc3339());
                    out.push_str(&format!("  {when}\t{source}\t{}\n", acl.join(",")));
                }
            }
            out.trim_end().to_string()
        }
        CheckCmd::Pinning { scope, writes } => {
            checks::snapshot_pinning(store, &Scope::parse(&scope)?, writes).await?
        }
        CheckCmd::Crash {
            scope,
            crashes,
            seed,
        } => checks::crash_atomicity(store, &Scope::parse(&scope)?, crashes, seed).await?,
        CheckCmd::Model {
            sequences,
            ops,
            seed,
        } => checks::branch_model(store, sequences, ops, seed).await?,
        CheckCmd::Skew {
            scope,
            writers,
            commits,
            skew_secs,
        } => {
            let skew = std::time::Duration::from_secs(skew_secs);
            checks::clock_skew(catalog, &Scope::parse(&scope)?, writers, commits, skew).await?
        }
        CheckCmd::Freshness { scope, samples } => {
            let (p50, p95) = checks::freshness(catalog, &Scope::parse(&scope)?, samples).await?;
            anyhow::ensure!(
                p95 < 300_000.0,
                "freshness p95 {p95:.0} ms over NFR-3 (5 min)"
            );
            format!(
                "ok: write visible to another warm reader p50 {p50:.0} ms, p95 {p95:.0} ms (NFR-3: 5 min)"
            )
        }
        CheckCmd::Throughput {
            scope,
            writers,
            commits,
            facts,
            shared,
        } => {
            checks::throughput(
                catalog,
                &Scope::parse(&scope)?,
                writers,
                commits,
                facts,
                shared,
            )
            .await?
        }
        CheckCmd::IndexEquivalence {
            scope,
            batches,
            per_batch,
            seed,
        } => {
            checks::index_equivalence(catalog, &Scope::parse(&scope)?, batches, per_batch, seed)
                .await?
        }
        CheckCmd::SourceAcl { dir, sample, seed } => {
            let only = corpus::scope_filter(&dir, Some("questions"))?.unwrap_or_default();
            checks::source_acl(store, &dir, &only, sample, seed).await?
        }
    })
}

async fn bench(store: &Store, scope: &Scope, n: usize, gap: u64) -> Result<()> {
    let who = Principal::new("bench", &[]);
    let mut ms = vec![];
    let mut facts = 0;
    for _ in 0..n {
        let t = std::time::Instant::now();
        facts = store.read(scope, &who, None).await?.len();
        ms.push(t.elapsed().as_millis());
        tokio::time::sleep(std::time::Duration::from_millis(gap)).await;
    }
    let first = ms[0];
    ms.sort();
    println!(
        "{n} reads of {} ({facts} visible facts): first {first} ms, p50 {} ms, p95 {} ms",
        scope.namespace(),
        ms[ms.len() / 2],
        ms[(ms.len() * 95).div_ceil(100) - 1]
    );
    // Freshness: a second store writes; this (warm) store polls until it sees it.
    let writer = Store::new(platform::catalog_from_env().await?);
    let mut wrote = vec![];
    let mut fact = None;
    for _ in 0..3 {
        let ep = Episode::new(
            "note:bench",
            format!("bench probe {:?}", std::time::SystemTime::now()).as_bytes(),
            &["*"],
        );
        let f = Fact::new("bench", "probe", "x").from_episodes(&[&ep]);
        let t = std::time::Instant::now();
        writer
            .commit(scope, "bench", &[ep], std::slice::from_ref(&f))
            .await?;
        wrote.push(t.elapsed().as_millis());
        fact = Some(f);
    }
    let fact = fact.unwrap();
    let t = std::time::Instant::now();
    while !store
        .read(scope, &who, None)
        .await?
        .iter()
        .any(|f| f.fact_id == fact.fact_id)
    {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    println!(
        "3 commits took {wrote:?} ms (first is cold); last visible to another warm reader {} ms after commit",
        t.elapsed().as_millis()
    );
    Ok(())
}

/// One warm process for many searches (benchmarks): each input line is
/// {"id", "scope", "query", "k", "snippet_chars"?, "snippet_episodes"?}; each output line has the
/// hits, the best-matching passage of the top distinct source episodes, and the time. The searches run as user
/// `eval` in the groups `AMPUP_MEMORY_EVAL_GROUPS` names (comma-separated; none by default).
async fn search_batch(
    store: &Store,
    input: &std::path::Path,
    output: &std::path::Path,
) -> Result<()> {
    use std::io::{BufRead, Write};
    let groups = std::env::var("AMPUP_MEMORY_EVAL_GROUPS").unwrap_or_default();
    let groups: Vec<&str> = groups
        .split(',')
        .map(str::trim)
        .filter(|g| !g.is_empty())
        .collect();
    let who = Principal::new("eval", &groups);
    let mut out = std::io::BufWriter::new(std::fs::File::create(output)?);
    for line in std::io::BufReader::new(std::fs::File::open(input)?).lines() {
        let r: serde_json::Value = serde_json::from_str(&line?)?;
        let (scope, query) = (
            Scope::parse(r["scope"].as_str().unwrap_or_default())?,
            r["query"].as_str().unwrap_or_default(),
        );
        let t = std::time::Instant::now();
        let hits = memstore::search::search(
            store,
            &scope,
            memstore::MAIN,
            &who,
            query,
            r["k"].as_u64().unwrap_or(10) as usize,
            Some(i64::MAX),
        )
        .await?;
        let search_ms = t.elapsed().as_secs_f64() * 1e3;
        let (chars, eps) = (
            r["snippet_chars"].as_u64().unwrap_or(0) as usize,
            r["snippet_episodes"].as_u64().unwrap_or(3) as usize,
        );
        let mut snippets = serde_json::Map::new();
        if chars > 0 {
            for h in &hits {
                let Some(src) = h.fact.source_episodes.first() else {
                    continue;
                };
                if snippets.len() >= eps || snippets.contains_key(src.as_str()) {
                    continue;
                }
                if let Some(b) = store.episode_body(&scope, &who, src).await? {
                    let text =
                        memstore::server::best_window(&String::from_utf8_lossy(&b), query, chars);
                    snippets.insert(src.to_string(), serde_json::json!(text));
                }
            }
        }
        let hits: Vec<_> = hits
            .iter()
            .map(|h| {
                serde_json::json!({"value": h.fact.value, "entity": h.fact.entity,
                    "valid_from": h.fact.valid_from, "source": h.fact.source_episodes.first()})
            })
            .collect();
        writeln!(
            out,
            "{}",
            serde_json::json!({"id": r["id"], "hits": hits, "snippets": snippets,
                "search_ms": search_ms, "total_ms": t.elapsed().as_secs_f64() * 1e3})
        )?;
    }
    Ok(())
}

/// The store of a `serve --local` directory, opened where `serve --local` keeps its parts: the search index under
/// `DIR/index` and the vectors an index update computes in `DIR/embeddings` (unless AMPUP_MEMORY_EMBED_CACHE says
/// otherwise). Not the default index location (`~/.cache/memstore/index`), which every local store would share:
/// an index built there for one store was read, and overwritten, as another's.
/// The async runtime's worker threads: as many as the CPUs this process may use (`TOKIO_WORKER_THREADS` says
/// otherwise), and never fewer than [`MIN_WORKERS`]. A container's CPU limit can give few, and work that holds a
/// worker for seconds between awaits (a part of Studio's Home over a large memory, a search's scoring, a build of a
/// visibility state) then keeps every other request waiting to be polled again, even one with nothing left to do but
/// answer: with one worker, Home parts that do a few milliseconds of work each were answered in 0.5-0.6 s. With more
/// threads than CPUs, the operating system shares the CPUs between them instead.
fn worker_threads() -> usize {
    let cpus = std::env::var("TOKIO_WORKER_THREADS")
        .ok()
        .and_then(|n| n.trim().parse().ok())
        .filter(|n: &usize| *n > 0)
        .or_else(|| std::thread::available_parallelism().ok().map(|n| n.get()))
        .unwrap_or(1);
    cpus.max(MIN_WORKERS)
}

/// The fewest worker threads the runtime is given ([`worker_threads`]).
const MIN_WORKERS: usize = 8;

async fn local_store(dir: &std::path::Path) -> Result<Store> {
    Ok(on_local(dir, memstore::platform::local_dir(dir).await?))
}

/// [`local_store`] on the catalog of `dir` already opened.
fn on_local(dir: &std::path::Path, catalog: std::sync::Arc<dyn iceberg::Catalog>) -> Store {
    memstore::search::embed_cache::default_to(dir.join("embeddings").display().to_string());
    Store::new(catalog).with_index_base(local_index(dir))
}

/// Where a local store's search index lives: `index` in its directory, or `AMPUP_MEMORY_LOCAL_INDEX_URI` (a path,
/// `s3://…` or `gs://…`), which puts it on object storage to measure searches the way a deployment reads them.
fn local_index(dir: &std::path::Path) -> String {
    std::env::var("AMPUP_MEMORY_LOCAL_INDEX_URI")
        .ok()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| dir.join("index").display().to_string())
}

/// `memstore serve --local [DIR]`: everything under one directory on this machine. The one caller reads as
/// the groups given, else `local`; memories shared with `group:local` (or `*`) are theirs.
async fn serve_local(
    dir: &str,
    port: u16,
    scope: Scope,
    groups: Vec<String>,
    keyed_port: Option<u16>,
) -> Result<()> {
    // The default: the state directory, still ~/.memstore where moving it failed (memstore::naming).
    let dir = memstore::service::data_dir(dir)?;
    // A port already served (the background service, most likely) is said so, not a bind error after the start.
    memstore::service::refuse_if_taken(port, &dir).await?;
    // Every request reads as the one local caller, with no sign-in: never reachable from another machine.
    // The bind is fixed below whatever the environment says; a different one asked for is a mistake to report.
    if let Ok(bind) = std::env::var("AMPUP_MEMORY_SERVE_BIND") {
        anyhow::ensure!(
            bind == "127.0.0.1",
            "--local serves without sign-in, so it binds to 127.0.0.1 only (AMPUP_MEMORY_SERVE_BIND={bind})"
        );
    }
    let catalog = memstore::platform::local_dir(&dir).await?;
    // The model it learns with: what the environment names, else what its first run chose (asked at a terminal,
    // kept in DIR/llm.json).
    memstore::extract::llm::first_run(&dir).await?;
    if let Some(s) = memstore::search::embed::model_status() {
        eprintln!("ampup-memory: embeddings: {s}");
    }
    // Unless AMPUP_MEMORY_EMBED_CACHE says otherwise, index updates keep the vectors they compute beside the index, so
    // the same text in another scope, workspace or branch of this store, or a rebuilt index, isn't embedded again.
    memstore::search::embed_cache::default_to(dir.join("embeddings").display().to_string());
    // Its store is a build (a benchmark's, a laptop's): the model calls it makes are kept in the model-call cache
    // builds share (`run` set it), so serving the same store rebuilt asks nothing twice.
    let groups = if groups.is_empty() {
        vec!["local".to_string()]
    } else {
        groups
    };
    eprintln!(
        "ampup-memory: serving {} from {} on http://127.0.0.1:{port}/mcp (as group:{})",
        scope.namespace(),
        dir.display(),
        groups.join(", group:")
    );
    eprintln!(
        "ampup-memory: Studio: http://127.0.0.1:{port}/studio/{}",
        if memstore::server::studio::built() {
            ""
        } else {
            " (not built into this binary: it says how)"
        }
    );
    memstore::server::serve_with(
        port,
        scope,
        groups,
        memstore::server::Options {
            catalog: Some(catalog),
            identity: Some("fixed".into()),
            index_base: Some(local_index(&dir)),
            bind: Some("127.0.0.1".into()),
            loopback_only: true,
            writes_here: true,
            sources_dir: Some(dir.clone()),
            keyed_port,
            ..Default::default()
        },
    )
    .await
}

/// `fact-checks-eval`: each case's facts put to the decisions model as the served-fact checks put them.
async fn answer_replay(
    cases: &std::path::Path,
    notes: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    let mut all = vec![];
    for line in std::fs::read_to_string(cases)?
        .lines()
        .filter(|l| !l.trim().is_empty())
    {
        let c: serde_json::Value = serde_json::from_str(line)?;
        all.push(memstore::answer::Case {
            at: c["at"].as_str().unwrap_or_default().to_string(),
            kind: c["kind"].as_str().unwrap_or("ask").to_string(),
            answer: c["answer"].clone(),
            chosen: c["chosen"].as_str().unwrap_or_default().to_string(),
            recommended: c["recommended"].as_str().map(str::to_string),
        });
    }
    let notes: Vec<String> = match notes {
        Some(p) => std::fs::read_to_string(p)?
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect(),
        None => vec![],
    };
    memstore::answer::replay(all, &notes).await
}

async fn fact_checks_eval(cases: &std::path::Path) -> anyhow::Result<()> {
    use memstore::served_checks::{Shown, conversation, judge};
    let d = memstore::decide::Decider::from_env()?.ok_or_else(|| {
        anyhow::anyhow!("no decisions model: set AMPUP_MEMORY_DECIDE and its key")
    })?;
    let text = std::fs::read_to_string(cases)?;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let mut case: serde_json::Value = serde_json::from_str(line)?;
        let facts: Vec<Shown> = serde_json::from_value(case["facts"].clone())?;
        let said = match case["conversation"].as_array() {
            Some(c) => c.clone(),
            None => conversation(case["transcript"].as_str().unwrap_or_default()),
        };
        case["likely"] = match judge(&d, &facts, &said).await {
            Ok(p) => serde_json::json!(p),
            Err(e) => serde_json::json!(format!("{e:#}")),
        };
        case["shown"] = serde_json::json!(said);
        println!("{case}");
    }
    Ok(())
}
