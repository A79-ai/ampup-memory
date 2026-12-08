//! Personal mode, `ampup-memory personal`: one person's memory on their own always-on machine. `init` sets it up
//! (personal.json, the model, the engine with a keyed port), `status` and `doctor` say how it is, `backup` and
//! `restore` keep it safe, `origins` lets a browser extension in. The engine is this same binary, run as a process
//! of its own (`serve --local --keyed-port`) in a clean environment; the front (`ampup-memory front`) is its public
//! door.

pub mod backup;
pub mod init;
pub mod status;

use std::path::PathBuf;

use anyhow::Result;
use clap::Subcommand;

pub const PERSONAL_ABOUT: &str = "Personal mode: one person's memory on their own machine, reached from all of their devices and apps.

It sets up personal mode (personal.json in the data directory, which the AmpUp Memory client and plugin read),
starts the engine (`ampup-memory serve --local --keyed-port`), backs it up and restores it, imports what the
person already has (ChatGPT, claude.ai and Gemini conversations, a folder of notes) so a fresh memory starts out
knowing them (`ampup-memory import`), and lets their other devices and apps reach it through the front
(`ampup-memory front`, `connect`, `devices`, `ca`, `held`).

Privacy: the engine sends data somewhere only when its environment tells it to (a control-plane credential, a
Sentry DSN, vendor keys, embeddings through a vendor). Every engine process started from here gets a clean
environment: HOME, PATH, the locale, USER, LOGNAME and TMPDIR (and CODEX_HOME or CLAUDE_CONFIG_DIR where set, so
Claude Code or Codex finds your sign-in), AMPUP_MEMORY_EMBED=local and AMPUP_MEMORY_TELEMETRY=off,
AMPUP_MEMORY_ALLOWED_ORIGINS where you allowed browser origins (`origins`), AMPUP_MEMORY_EXTRACT_GOAL_BLIND where set
(`=0` turns goal-blind extraction off), and nothing else. The model key, if you choose a hosted model, is saved in <dir>/llm.json (readable by you alone) and goes to
that provider alone; with claude or codex the prompts go through that CLI, signed in as you are. With --model off
or ollama nothing leaves the machine, except that the engine fetches its local embedding model from
huggingface.co once, on its first start.";

#[derive(Subcommand)]
pub enum PersonalCmd {
    /// Set personal mode up and start the engine. Run again, it reports what is set and changes nothing
    #[command(long_about = "Set personal mode up and start the engine:
  - writes <dir>/personal.json ({\"version\":1,\"port\":P,\"created\":...}), which turns personal mode on for the
    client and the plugin;
  - saves the model with `ampup-memory service save-model` (where --model is given, or none is saved yet: off):
    gemini with GEMINI_API_KEY, claude or codex with that CLI on the PATH (signed in; no key), openrouter, openai
    or anthropic with its key, ollama on this machine;
  - starts `ampup-memory serve org <port> --local <dir> --background --keyed-port <keyed>` in a clean environment
    (see `ampup-memory personal --help`); the keyed port (front.json) takes keys only, and the front forwards there.
Run again, it reports what is already set and changes nothing; --port, --keyed-port or --model with a new value
changes that and restarts the engine, as do browser origins (`origins`) the running engine doesn't have.")]
    Init {
        /// The data directory [default: ~/.ampup-memory, where the client looks]
        #[arg(long)]
        dir: Option<PathBuf>,
        /// The engine's port on 127.0.0.1 [default: personal.json's, else 8080]
        #[arg(long)]
        port: Option<u16>,
        /// The engine's keyed port on 127.0.0.1, which takes keys only and is where the front forwards
        /// [default: front.json's, else the port plus one]
        #[arg(long)]
        keyed_port: Option<u16>,
        /// The model the engine learns with [default: the one saved, else off]
        #[arg(long, value_enum)]
        model: Option<init::Provider>,
        /// The model's name at that provider (e.g. qwen2.5:3b for ollama, gemini-2.5-flash, haiku for claude)
        #[arg(long)]
        model_name: Option<String>,
        /// The provider's base URL (ollama, or an OpenAI-compatible server)
        #[arg(long)]
        model_url: Option<String>,
    },
    /// Personal mode, port, whether the engine answers, its version, the model, data size, last backup
    Status {
        /// The data directory [default: ~/.ampup-memory]
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Status plus checks (port, engine, model, its environment, sleep, disk, backups), each with a fix
    Doctor {
        /// The data directory [default: ~/.ampup-memory]
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Archive the data directory (tar.gz), stopping the engine meanwhile and starting it again
    #[command(
        long_about = "Archive the data directory as a tar.gz, with the engine stopped (its guide asks for a
backup taken with the servers stopped) and started again afterwards. Logs, locks and the embedding cache are
left out. The archive holds llm.json (and any model key in it), the sealing key and the CA's key, so it is
encrypted, and readable by you alone.

Encryption: age (X25519), to a key file kept outside the data directory, ~/.ampup-memory-backup-key.txt by
default (--key names another), made by the first backup. Restoring needs that key: keep a copy somewhere other
than this Mac. It is a standard age key (`age -d -i KEY BACKUP` opens a backup too). --no-encrypt writes a plain
.tar.gz instead.

Refuses, changing nothing, when the directory is served by the engine's own launchd or systemd service (which
would restart it) or is in use by an engine command."
    )]
    Backup {
        /// The data directory [default: ~/.ampup-memory]
        #[arg(long)]
        dir: Option<PathBuf>,
        /// A directory to keep backups in, or a file ending in .tar.gz.age (.tar.gz with --no-encrypt)
        /// [default: ~/.ampup-memory-backups]
        #[arg(long)]
        to: Option<PathBuf>,
        /// How many backups to keep in that directory
        #[arg(long, default_value_t = 10)]
        keep: usize,
        /// The age key file backups are encrypted to, outside the data directory; made where it doesn't exist
        /// [default: ~/.ampup-memory-backup-key.txt]
        #[arg(long, value_name = "FILE", conflicts_with = "no_encrypt")]
        key: Option<PathBuf>,
        /// Write a plain .tar.gz, not encrypted
        #[arg(long)]
        no_encrypt: bool,
    },
    /// Restore a backup into a fresh or empty directory (the one it was taken from, or any other)
    #[command(
        long_about = "Restore a backup made by `backup` into a fresh or empty directory; anything else is
refused, so nothing is overwritten. By default that is the directory it was taken from (move what is there aside
first); --dir restores it anywhere else, such as on another machine or next to the original, and the engine there
reads its own copy. Then `init` starts it (with --port and --keyed-port where the original still serves).

An encrypted backup (.tar.gz.age) needs the key it was made with (--key, default ~/.ampup-memory-backup-key.txt);
a plain .tar.gz (--no-encrypt, or made before backups were encrypted) needs none. Every member is checked before
anything is written: no absolute path, no '..', no link that could point outside the directory, no device or pipe,
and one manifest that `backup` wrote."
    )]
    Restore {
        /// The backup (.tar.gz.age or .tar.gz)
        archive: PathBuf,
        /// Where to restore [default: the directory the backup was taken from]
        #[arg(long)]
        dir: Option<PathBuf>,
        /// The age key file the backup was made with [default: ~/.ampup-memory-backup-key.txt]
        #[arg(long, value_name = "FILE")]
        key: Option<PathBuf>,
    },
    /// The browser origins (extensions) the engine lets reach its keyed port
    #[command(subcommand)]
    Origins(OriginsCmd),
}

#[derive(Subcommand)]
pub enum OriginsCmd {
    /// Let an origin in: chrome-extension://<32 letters a-p>, moz-extension://<UUID>, or https://<host>[:port]
    Add {
        origin: String,
        /// The data directory [default: ~/.ampup-memory]
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Stop letting an origin in
    Remove {
        origin: String,
        /// The data directory [default: ~/.ampup-memory]
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// The origins allowed, and whether the running engine lets them in
    List {
        /// The data directory [default: ~/.ampup-memory]
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

/// `ampup-memory personal ...`: whether it went well.
pub fn run(cmd: PersonalCmd) -> Result<bool> {
    match cmd {
        PersonalCmd::Init {
            dir,
            port,
            keyed_port,
            model,
            model_name,
            model_url,
        } => init::run(init::Args {
            dir,
            port,
            keyed_port,
            model,
            model_name,
            model_url,
        })
        .map(|_| true),
        PersonalCmd::Status { dir } => status::status(dir.as_deref()).map(|_| true),
        PersonalCmd::Doctor { dir } => status::doctor(dir.as_deref()),
        PersonalCmd::Backup {
            dir,
            to,
            keep,
            key,
            no_encrypt,
        } => backup::backup(backup::BackupArgs {
            dir,
            to,
            keep,
            key,
            no_encrypt,
        })
        .map(|_| true),
        PersonalCmd::Restore { archive, dir, key } => {
            backup::restore(backup::RestoreArgs { archive, dir, key }).map(|_| true)
        }
        PersonalCmd::Origins(OriginsCmd::Add { origin, dir }) => {
            crate::origins::add(dir.as_deref(), &origin).map(|_| true)
        }
        PersonalCmd::Origins(OriginsCmd::Remove { origin, dir }) => {
            crate::origins::remove(dir.as_deref(), &origin).map(|_| true)
        }
        PersonalCmd::Origins(OriginsCmd::List { dir }) => {
            crate::origins::list(dir.as_deref()).map(|_| true)
        }
    }
}
