# Personal mode

Personal mode is one person's memory on their own always-on machine (a Mac, or Linux), used from all of their
devices and apps with no third party in the path. It is part of the engine: `ampup-memory personal` sets it up and
looks after it, and the front (`ampup-memory front`) is its public door.

| Command | What it does |
|---|---|
| `ampup-memory personal init` | One-command setup: personal.json, private defaults, the model, the engine with a keyed port |
| `ampup-memory personal status` / `doctor` | How it is, and checks with a fix for each |
| `ampup-memory personal backup` / `restore` | Encrypted backups, taken with the engine stopped and started again |
| `ampup-memory personal origins` | The browser extensions the engine lets in |
| `ampup-memory import` | ChatGPT, claude.ai and Gemini conversations, or a folder of notes |
| `ampup-memory front` | The public door: TLS (local CA or ACME) or a Tailscale name, OAuth for cloud apps, rate limits; keeps the engine serving |
| `ampup-memory connect`, `devices`, `ca`, `held` | Pair cloud apps and laptops, the home network's CA, approve what apps write |

Each command's `--help` has the details.

## How the pieces talk

```
phone / cloud app ──HTTPS :443──▶ front ──HTTP, Bearer <engine key>──▶ engine keyed listener (loopback)
local agents, Studio ──────────────────────────────────────────────────▶ engine local listener :8080 (admin)
front, personal init (setup, pairing) ──local admin API on loopback──▶ engine: mint/revoke Reader keys
```

The engine, the front and `personal` are the same binary, run as separate processes. The front never forwards to
the engine's admin listener: everything from outside the machine reaches the engine with a key, and the engine
checks that key.

## Get started

```bash
curl -fsSL https://raw.githubusercontent.com/A79-ai/ampup-memory/main/install.sh | sh   # to ~/.local/bin
ampup-memory personal init --model claude      # or off, ollama, gemini, codex, openrouter, openai, anthropic
ampup-memory personal status
ampup-memory front --tailscale funnel          # or `ampup-memory ca init` then `ampup-memory front` on the home network
ampup-memory connect --app claude              # pair a cloud app
```

## Privacy

The engine sends data somewhere only when its environment tells it to: a control-plane credential
(`AMPUP_MEMORY_DEPLOYMENT_CREDENTIAL`), a `SENTRY_DSN`, vendor keys, embeddings through a vendor. Every engine
process started from here gets a clean environment: `HOME`, `PATH`, the locale, `USER`, `LOGNAME` and `TMPDIR`
(and `CODEX_HOME` or `CLAUDE_CONFIG_DIR` where set, so Claude Code or Codex finds your sign-in),
`AMPUP_MEMORY_EMBED=local` and `AMPUP_MEMORY_TELEMETRY=off`, `AMPUP_MEMORY_ALLOWED_ORIGINS` where you allowed
browser origins ([Browser extensions](#browser-extensions-origins)), and nothing else. That clean environment is the
privacy guarantee; `doctor` checks the running engine's environment (`ps -E`, names only) against it.

The model key, if you choose a hosted model, is saved by the engine in `<dir>/llm.json` (mode 0600) and goes to
that provider alone; it is not put in the engine's environment or on any command line. With `claude` or `codex`
there is no key: the prompts go to Anthropic or OpenAI through that CLI, signed in as you are. With `--model off` or
`ollama`, nothing leaves the machine, except that the engine fetches its local embedding model from
huggingface.co once, on its first start.

An engine started some other way does not get this environment: a coding agent's session start (the client's
autostart) or `ampup-memory service install`. `doctor` says so when it finds one.

## `init`

```bash
ampup-memory personal init [--dir DIR] [--port P] [--keyed-port K]
                           [--model off|ollama|gemini|claude|codex|openrouter|openai|anthropic]
                           [--model-name NAME] [--model-url URL]
```

1. Writes `<dir>/personal.json`, `{"version":1,"port":P,"created":"<RFC 3339>"}`. Its presence turns personal mode
   on for the client and the plugin, which then use the local engine on that port (no sign-in, no self-update,
   no telemetry). `DIR` defaults to `~/.ampup-memory`, where the client looks; with another directory, give agents
   `AMPUP_MEMORY_PERSONAL=1` and `AMPUP_MEMORY_LOCAL_PORT=P`. `P` defaults to 8080.
2. Saves the model with `ampup-memory service save-model DIR`, run with the chosen provider's variables alone
   (`AMPUP_MEMORY_LLM`, `_MODEL`, `_URL`, and the vendor's key from your shell), then checks `llm.json` says so.
   Without `--model`, a saved model is kept; with none saved, `off` is saved.

   | `--model` | Needs | Default model (the engine's) |
   |---|---|---|
   | `off` | nothing; nothing is learned | |
   | `ollama` | Ollama on this machine (`--model-url` for another) | `qwen2.5:3b` |
   | `gemini` | `GEMINI_API_KEY` (or `GOOGLE_API_KEY`) | `gemini-3.8-flash` (`--model-name gemini-2.5-flash` is cheaper) |
   | `claude` | Claude Code's `claude` on the `PATH`, signed in; your plan's usage applies | `haiku` |
   | `codex` | Codex's `codex` on the `PATH`, signed in; your plan's usage applies | Codex's own |
   | `openrouter` | `OPENROUTER_API_KEY` | `anthropic/claude-haiku-5.5` |
   | `openai` | `OPENAI_API_KEY`; for an OpenAI-compatible server of your own at `--model-url`, its key, if it takes one, as `AMPUP_MEMORY_LLM_KEY` | `gpt-5-mini` |
   | `anthropic` | `ANTHROPIC_API_KEY` | `claude-haiku-5-5` |

   For `claude` and `codex` the engine saves the path the CLI is found at on your `PATH` and runs it for each model
   call (`claude -p --safe-mode`, `codex exec --ephemeral`: no tools, hooks or MCP servers, in an empty directory),
   so it works from the engine's background process too. Run `init` from a shell where the CLI is found.
3. Saves the engine's keyed port `K` in `<dir>/front.json` (`keyed_port`; default `P`+1). That port, on
   127.0.0.1, takes the org's reader and writer keys only, never grants admin, and answers memory routes only; it is
   where the front (`ampup-memory front`) forwards.
4. Starts `ampup-memory serve org P --local DIR --background --keyed-port K` in the clean environment (with
   `AMPUP_MEMORY_ALLOWED_ORIGINS` set to `front.json`'s `allowed_origins`, where there are any), and checks
   that the engine now owns `DIR` (its `.lock`) and is the process listening on `P` and on `K`.
5. Types the memory with the engine's `personal` schema (`/admin` `set_schema` on the local port, only where the
   memory has no schema yet), where the engine has one (`ampup-memory schema check personal`): what your chats and
   notes say of you is then learned as who you are (`person:me`: your work, home, health, routines, preferences,
   goals, the people you know), and a routine or plan you restate replaces the older one.
6. Prints what's next: the Claude Code plugin (`/plugin marketplace add A79-ai/ampup-memory`, then
   `/plugin install ampup-memory@ampup-memory`), or `ampup-memory hooks install --harness <agent>` for other agents.

Run again, it reports what is already set and changes nothing. `--port`, `--keyed-port` or `--model` with a new
value saves it and restarts the engine, as does an engine running without the keyed port `front.json` names, or
letting in other browser origins than `front.json` names. A
port held by another program, or by an engine serving another directory, is
refused before anything is written. `init` also starts a stopped engine; once the front runs (`ampup-memory front`), it does
that itself.

## `status`

```bash
ampup-memory personal status [--dir DIR]
```

Personal mode (and since when), the port, the engine (serving and ready, warming up, stopped, or the port taken
by something else), the keyed port and who holds it, the browser origins allowed and whether the running engine
lets them in, the front (running or not, where, which certificate, its
names and time left, for ACME when it renews and the last error; Tailscale's mode, URL and whether its mapping is
live), the engine's version, the model provider from `llm.json` (never its key), the data
directory's size, and the last backup. Without `personal.json` nothing is probed.

The engine is probed with `GET /ready` on `127.0.0.1:P`: its readiness endpoint answers without credentials,
`{"ready":…, "lease":…}`, 503 while warming up. Who owns the directory comes from the engine's own lock,
`<dir>/.lock` (held while it runs, holding its pid), and who listens on the port from `lsof`.

## `doctor`

```bash
ampup-memory personal doctor [--dir DIR]
```

Status, then checks, each with a fix line: personal mode on; a
model saved (a warning for `off`; for `ollama`, whether Ollama answers); the port held by another program or
another engine; the engine serving; the running engine's environment (any key, `SENTRY_DSN` or credential, and
telemetry off and embeddings local); the keyed port served by the engine; the browser origins (each one an origin
the engine can match, and the running engine letting in exactly those); the front set up (a local CA, ACME or Tailscale),
running, and its certificate with more than a quarter of its life left; Tailscale ready (logged in, MagicDNS,
HTTPS certificates, Funnel allowed), its mapping live and this front's, and the front listening where it proxies; the engine's own launchd or systemd
service serving this directory; whether
the Mac sleeps (`pmset -g`, read only; the fix is `sudo pmset -c sleep 0`); free disk; and the last backup's age.
Exits non-zero when a check fails.

## `backup`

```bash
ampup-memory personal backup [--dir DIR] [--to DIR_OR_FILE.tar.gz.age] [--keep N] [--key FILE | --no-encrypt]
```

The engine's self-hosting guide asks for backups taken with the servers stopped (commits land in the tables
first, the ledger last). So `backup`:

1. Takes `<dir>/autostart.lock`, so neither a coding agent's session start nor the front's keeper brings an engine
   up on the directory meanwhile.
2. Finds the engine that owns the directory (the pid in `<dir>/.lock`, whose lock is held) and checks it may stop
   it: a `serve … --local` process. It refuses, changing nothing, when the engine's own launchd or systemd service
   serves the directory (it would be restarted at once; `ampup-memory service uninstall` first), or when an engine
   command is at work on it.
3. Stops it (SIGTERM; it drains and finishes in-flight requests) and holds `<dir>/.lock` itself while archiving.
4. Archives the directory to a `.tar.gz`, encrypted (below) into a `.tar.gz.age` (mode 0600, in a 0700 directory:
   it holds `llm.json` and any key in it, `oauth/seal.key`, the CA's and the ACME account's keys), leaving out
   `logs/`, the lock files and the embedding cache; the archive also holds `ampup-memory-backup.json` naming the
   directory it came from. tar's output is encrypted as it is written: no plain archive touches the disk.
5. Starts the engine again, on the port it served, whatever came of the archive; an engine that wasn't running
   isn't started.

**Encryption.** Backups are encrypted with [age](https://age-encryption.org) (X25519) to a **key file**, not a
passphrase, so a backup can run unattended: `~/.ampup-memory-backup-key.txt` by default (`--key FILE` names
another), made 0600 by the first backup, which says so. The key must live outside the data directory (a backup
would carry the key that opens it) and outside the backup directory; `backup` refuses otherwise, and refuses a key
file others can read. Keep a copy of it somewhere other than this Mac (a password manager, a USB stick): a key that
lives only on the Mac is lost with it, and with it every backup. It is a standard age identity file, so
`age -d -i ~/.ampup-memory-backup-key.txt BACKUP.tar.gz.age | tar -tz` reads a backup without AmpUp Memory.
`--no-encrypt` writes a plain `.tar.gz`, as backups were before.

Backups go to `~/.ampup-memory-backups` by default, where the newest `--keep` (10) named
`ampup-memory-<time>.tar.gz.age` (or `.tar.gz`) are kept and older ones removed; nothing else there is touched.
`--to` names another directory, or a file ending in `.tar.gz.age` (`.tar.gz` with `--no-encrypt`; then nothing is
pruned). A backup holds what was forgotten after it was taken: delete old backups to make a forget final.

## `restore`

```bash
ampup-memory personal restore BACKUP.tar.gz.age [--dir DIR] [--key FILE]
ampup-memory personal init [--dir DIR] [--port P --keyed-port K]
```

An encrypted backup needs the key it was made with (`--key`, default `~/.ampup-memory-backup-key.txt`; restore
never makes one). A plain `.tar.gz` (`--no-encrypt`, or made before backups were encrypted) needs none.

Restore reads the archive itself and checks every member before writing anything: no absolute path, no `..`, no
symbolic or hard link whose target is absolute or has `..` (a link may only point down from where it is), no
device, pipe or other special file, exactly one `ampup-memory-backup.json` of a version it knows (1) naming an
absolute directory, and a `catalog.json`. It reads to the end first, so a truncated or altered backup (the age
stream's authentication, gzip's checksum) is refused before anything is written. Files keep their mode (no
set-uid bits, no group or other write), never their owner. AppleDouble members (`._name`, the extended attributes macOS's
`tar` added to backups made before it was told not to) are skipped rather than written as files.

Restores into a fresh or empty directory, else refuses; nothing is overwritten. By default that is the directory
the backup was taken from (to restore over a broken store, move it aside first); `--dir` restores it anywhere
else, on this machine or another, and the engine there opens its own copy, never the original. Restore holds `<dir>/autostart.lock` while it unpacks,
so nothing starts an engine on a half-restored directory. Then `init` starts the engine on it; where the original
still serves, give the copy its own ports (`--port` and `--keyed-port`), which restore says.

## Browser extensions: `origins`

```bash
ampup-memory personal origins add ORIGIN [--dir DIR]
ampup-memory personal origins remove ORIGIN [--dir DIR]
ampup-memory personal origins list [--dir DIR]
```

The AmpUp Memory browser extension (search from the toolbar, **Remember this**, **Add memory** on ChatGPT, Claude
and Gemini) talks to the engine's keyed port; its own README, with how to load it and make its key, is
[`clients/plugins/integrations/browser/README.md`](../../clients/plugins/integrations/browser/README.md). The engine refuses any request carrying an
`Origin` it isn't told about (`AMPUP_MEMORY_ALLOWED_ORIGINS`, matched exactly), and an extension's requests always
carry its own, so allow it here:

1. Load the extension and open its options page: it shows this browser's origin. In Chrome (and Edge, Brave,
   Arc) it is `chrome-extension://<id>`, the 32-letter id `chrome://extensions` shows; in Firefox
   `moz-extension://<UUID>`, the Internal UUID `about:debugging#/runtime/this-firefox` shows. It differs per
   install (a store install has one fixed id).
2. `ampup-memory personal origins add chrome-extension://<id>`. It checks the shape (`chrome-extension://` and 32
   letters a to p, `moz-extension://` and a UUID, or `https://<host>[:port]` for a web page of your own, never on
   `localhost`, `127.0.0.1` or `::1`: see below), lowercases it and drops a trailing `/` or `:443` the way a browser sends it, and saves it in `front.json`
   (`allowed_origins`).
3. The engine reads the list only when it starts, so `add` and `remove` restart a running engine the way `init`
   does (under the start lock, stopped with SIGTERM so it drains, started again in the clean environment with the
   same ports): a few seconds without memory. An engine that can't be restarted from here (the engine's own
   launchd or systemd service) is left, with what to do. A stopped engine starts with the list later.
4. Make the extension a key (the extension README's `ampup-memory apikey create --local-server
   http://127.0.0.1:8080 --name browser --role writer`), and in its options set the server to `http://127.0.0.1:<keyed port>` (8081 by default), or the
   front's `https://` URL from another machine, and click **Save and test**.

Every engine started from here gets the list: `init`, the front's keeper (after a reboot or a crash), `backup`
(after archiving), `import`. A backup holds `front.json`, so a restored directory starts with the same list.
`origins list`, `status` and `doctor` say whether the running engine lets in exactly what `front.json` names
(read from its environment, `ps -E`, this one variable); one started some other way, or before a hand edit,
is restarted with the list by `init`.

An allowed origin still needs a key, and reaches the keyed port only. The engine's own port (this machine's admin,
no key) refuses every browser origin but Studio's own, whatever the list says. `origins`
still refuses `localhost`, `*.localhost`, `127.x.x.x` and `::1`, and an entry like that written into `front.json` by
hand is left out.
