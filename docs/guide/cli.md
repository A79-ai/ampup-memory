# CLI

Two binaries build from this repository:

- `ampup-memory`: the server, the store commands and the admin CLI (`cargo install --locked --path crates/memstore`).
- `ampup-memory-client`: what runs on a person's machine (sign-in, coding-agent hooks, the stdio MCP bridge), a few MB
  (`cargo install --locked --path crates/memstore-client`).

Both install, prebuilt, with `uv tool install ampup-memory-cli` (or `pipx install`, `pip install`; the
[quickstart](quickstart.md#1-install) has the installer too).

The commands were `memstore` and `memstore-client` before the rename, and those names still work, as links (the
installer's; the PyPI package has `memstore-client` alone). `ampup-memory <command> --help` documents every flag.

Global options: `--context <name>` runs one command in another context (or `AMPUP_MEMORY_CONTEXT`); `--direct` sends
directory commands to the catalog as its owner even when signed in to a server.

Many store commands take `--local <dir>` to work on a `serve --local` directory instead of the catalog the
environment names. Stop the server first: one process owns a directory at a time.

## Serving

| Command | What it does |
|---|---|
| `ampup-memory serve [scope] [port] [groups] [--local [DIR]] [--workspaces]` | The HTTP and MCP server. `scope` defaults to `org`, `port` to 8080. `--local` keeps everything under one directory (default `~/.ampup-memory`), with no sign-in, bound to 127.0.0.1. |
| `ampup-memory serve --local [DIR] --background` | The same, started detached (output to `DIR/logs/serve.log`). Returns once it is ready; does nothing if an AmpUp Memory server already answers on the port. In [personal mode](personal.md), a coding agent's session start runs it when nothing answers on port 8080 (`AMPUP_MEMORY_AUTOSTART=0` turns that off). |
| `ampup-memory service install [DIR] [--port p]` | Keep `serve --local` running in the background: started now, at login and again if it stops. Run it again to pick up a new binary. |
| `ampup-memory service save-model [DIR]` | Save the model this environment names (`OPENROUTER_API_KEY`, `ANTHROPIC_API_KEY`, `OPENAI_API_KEY` or `AMPUP_MEMORY_LLM*`) in `DIR/llm.json`, as `install` does, without installing the service. `serve --local` and the server a coding agent's session starts learn with it from their next start. |
| `ampup-memory service status\|restart\|logs [-f] [-n lines]\|uninstall` | How the service is (pid, port, data, log, whether it answers), restart it, read its log, or stop and remove it (the data stays). |
| `ampup-memory studio [--port p]` | Open the Studio, the web page for looking at your memory, in a browser: `http://127.0.0.1:<port>/studio/` of the local server (`serve --local` or the service; the port is the service's, else 8080). Says so when nothing serves there. |
| `ampup-memory mcp` | The server's MCP endpoint over stdio, signed in as the CLI is. |
| `ampup-memory doctor` | Whether this machine's memory works. Exits non-zero when the server can't be used. |
| `ampup-memory identity check` | What `serve` makes of this environment's identity settings. |

### The background service

`ampup-memory service install` is optional: it keeps the local server always on, so no terminal has to stay open.

- On macOS it is a LaunchAgent, `~/Library/LaunchAgents/ai.ampup.memory.plist`. On Linux it is a systemd user
  unit, `~/.config/systemd/user/ampup-memory.service`. Where there is no systemd user session (a container, WSL
  without systemd), run `serve --local` in a terminal instead.
- On Linux it runs while you are logged in. `loginctl enable-linger $USER` keeps it running without a login session.
- The model it learns with is kept in `DIR/llm.json`, readable by you alone, never in the service's file. Run
  `install` with `OPENROUTER_API_KEY` (or `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `AMPUP_MEMORY_LLM`...) set to save
  that key there. Run it in a terminal with none set and nothing chosen before, and it asks, as `serve --local`
  does. With no terminal it never asks: memory is kept and searched, and nothing is learned until you add a model.
- Other `AMPUP_MEMORY_*` settings in the environment are carried into the service's file, except keys and tokens.
  `install` names the ones it carried. Running it again replaces them with that shell's settings, and says which
  ones are no longer carried. `status` lists them.
- The server writes its own log, `DIR/logs/serve.log`. Past 20 MB it moves it to `serve.log.1` and keeps three older
  ones, whoever started it, so a crash loop can't fill the disk.
- Running it again rewrites the service for the binary you run it with and restarts it, so do that after an
  upgrade. `uninstall` stops it and removes the file. The memory in `DIR` stays.
- If something else holds the port, `install` says so and leaves it alone. `serve --local` in a terminal while the
  service runs says the service is already serving.

### Sources the local server reads

`ampup-memory sources add github OWNER/REPO [--since DATE] [--dir DIR]` has the local server (`serve --local` or the
service) read a repository's issues and pull requests every 10 minutes, with the GitHub login already on this
machine: `GITHUB_TOKEN` or `GH_TOKEN` where the server runs, else `gh auth token`. The service doesn't carry those
variables, so under it the `gh` login is the one used (`gh` is found where it installs, whatever the service's
`PATH`). The token is never stored. `sources list` shows each source's records read, last read and last error;
`sources remove github OWNER/REPO` stops reading one, and what it read stays. More in
[self-hosting](self-hosting.md#sources-serve---local-reads-by-itself).

`ampup-memory sources add github-prs OWNER/REPO` reads a repository's merged pull requests whole instead: the
description, files changed, reviews and discussion, and each review thread with its diff, leaving out what bots
wrote. It needs a token even for a public repository. Add `github` for the same repository too to get its issues and
open pull requests; it then leaves the merged ones to `github-prs`.

`ampup-memory sources add git PATH [--since DATE] [--dir DIR]` has it read a local repository's commit history
instead, with the `git` on this machine and no network: each commit's message, author, date and the files it touched
(lines added and removed, not the diff), on the checked-out branch, merges left out. `sources remove git PATH` stops
reading it.

`ampup-memory sources add gitlab GROUP/PROJECT [--since DATE]` reads a GitLab project's issues and merge requests
(nested groups too, `group/subgroup/project`) every 10 minutes, with `GITLAB_TOKEN` (scope `read_api`) where the
server runs; a public project needs none. `GITLAB_URL` points it at a self-hosted GitLab (default
`https://gitlab.com`). The token is never stored, and the service doesn't get it, so for a private project run
`serve --local` with it set. Confidential issues and comments aren't read. `sources remove gitlab GROUP/PROJECT`
stops reading one.

`ampup-memory sources add linear WORKSPACE/TEAM [--since DATE]` reads a Linear team's issues, with their comments
and linked pull requests, every 10 minutes, with a personal API key in the server's environment, `LINEAR_API_KEY`.
`WORKSPACE` is the workspace's URL key and `TEAM` the team's key (`acme/ENG`). The key is never stored; the service
doesn't get it (no key goes into its file), so run `serve --local` with it set. `sources remove linear
WORKSPACE/TEAM` stops reading one.

`ampup-memory sources add sentry ORG/PROJECT` reads a Sentry project's issues as incidents, with `SENTRY_AUTH_TOKEN`
where the server runs, else the file `AMPUP_MEMORY_SENTRY_TOKEN_FILE` names, else `sentry-cli login`'s
`~/.sentryclirc`. A server a session starts gets `SENTRY_AUTH_TOKEN` from that session. The service carries no token, but it carries `AMPUP_MEMORY_SENTRY_TOKEN_FILE` and reads
`~/.sentryclirc`. `SENTRY_URL` points it at a self-hosted Sentry (default `https://sentry.io`).

`ampup-memory sources add skills OWNER/REPO` reads a repository's own skills: every `SKILL.md` on its default branch
(`.claude/skills/<name>/SKILL.md`, a plugin's `skills/<name>/SKILL.md`), with the same token as `github`. Studio's
Repo skills page grades each by the sessions that loaded it (a Claude Code `Skill` call in their transcript) and what
came of them, and its admins can have the learning model propose a revision (`POST /skills/review`). Nothing is
written to the repository.

`ampup-memory sources add slack CHANNEL` (a channel's name without `#`, or its id) reads a Slack channel's messages
and its threads' replies every 10 minutes, with `SLACK_BOT_TOKEN` (a bot token from a Slack app you make in your
workspace) where the server runs. The service doesn't carry it into its unit file; `launchctl setenv` (macOS) or
`systemctl --user set-environment` (Linux) and `ampup-memory service restart` give it to the service. The app
manifest and the steps to make it are in [self-hosting](self-hosting.md#sources-serve---local-reads-by-itself).

## Writing and reading

| Command | What it does |
|---|---|
| `ampup-memory ingest <scope> <source> <acl> <body>` | Record one episode. |
| `ampup-memory put <scope> <acl> <entity> <predicate> <value>` | Record one fact as its own episode. |
| `ampup-memory close <scope> <fact_id> <when> <acl> <reason…>` | End a fact; the reason is its evidence. |
| `ampup-memory get <scope> <user> [groups…]` | Every fact a reader can see, tab-separated. |
| `ampup-memory search <scope> <user> <text…>` | Text search over facts. |
| `ampup-memory query <scope> <user> <json or @file>` | A typed query ([schemas-and-queries.md](schemas-and-queries.md)). |
| `ampup-memory load <dir> [--workspace ws] [--branch b] [--fresh] [--local DIR]` | Load a corpus directory. Idempotent. |
| `ampup-memory index <scope> [--wait] [--local DIR]`, `index status\|rebuild\|verify\|list\|drop` | Search indexes. |
| `ampup-memory embed <text…>` | Embed text with the active backend; prints which. |
| `ampup-memory remote search <text>`, `ampup-memory remote query <json>` | The same, against the server you're signed in to. |
| `ampup-memory export obsidian <DIR>` | The memory you may read as an Obsidian vault: a note per entity with its facts, the sources they cite, linked; run again to update it ([obsidian.md](obsidian.md)). |

## Learning

| Command | What it does |
|---|---|
| `ampup-memory runs load <scope> <file> [--as user \| --import label [--acl ...]] [--local DIR]` | Record a JSON-lines file of runs, scored or not, as one batch; `--import` records graded runs as the org's import source instead of a person. |
| `ampup-memory advice <scope> [--acl …] [--min-wrong N] [--local DIR]` | Learn advice from rewarded runs. |
| `ampup-memory compile <scope> [--sources kb:,…] [--branch b] [--limit N] [--local DIR]` | Compile skills and AIP graphs. |
| `ampup-memory extract [scope] [--limit N] [--dry-run] [--branch b] [--local DIR]` | Extract facts once. |
| `ampup-memory backfill <scope> [--dry-run] [--max-episodes N] [--max-usd X] [--local DIR]` | Read history with the current schema. |
| `ampup-memory dream [scope] [--dry-run] [--calls N] [--local DIR]` | Run a dream pass. |
| `ampup-memory digest preview --person <email> [--org o] [--week last\|this\|2026-W46\|<day>] [--html file] [--json] [--server url \| --local DIR]` | Print a person's weekly digest (subject and text; `--html` writes its HTML part), sending nothing. `--server` asks a running server: a `serve --local` one previews anyone's, another the caller's own or, for an org admin, a member's ([configuration.md](configuration.md#mail-and-the-weekly-digest)). |
| `ampup-memory digest send [--org o] [--week w] [--person email] [--local DIR]` | Send a week's digests now, as the server does on Mondays, once per person and week. Needs mail configured. |
| `ampup-memory qa-log <scope> [--local DIR]` | The answer log: asks, runs, rewards and judgements, as JSON lines. |
| `ampup-memory retract-facts <scope> --fact <id> \| --facts-file <file> \| --extractor <actor prefix> [--local DIR \| --local-server URL]` | Take back facts for every reader. A fact by id goes through a running local server (`/admin {"op": "retract_facts", "fact_ids": [...]}` on its own port), which keeps serving; `--local DIR` retracts with the server stopped, as an extractor's commits need. `--facts-file` takes many ids, one a line, a thousand to a commit, as the catalog's owner (`--local DIR` or a hosted catalog); an id already gone or unknown is counted and writes nothing. |
| `ampup-memory merge-subjects <scope> <from> <into>` (or `--plan file`) | Merge one subject into another. |
| `ampup-memory train-log sweep\|export` | The training log of model calls. |

## Schemas and types

| Command | What it does |
|---|---|
| `ampup-memory schema list` | The built-in schemas. |
| `ampup-memory schema check <name or file>` | Check a schema without a catalog. |
| `ampup-memory schema get <scope> [--branch b] [--local DIR]` | A scope's schema. |
| `ampup-memory schema set <scope> <name or file> [--branch b] [--breaking] [--propose] [--dry-run] [--local DIR]` | Set it; a new `--branch` is made from main. `--propose`: stage it on a branch and propose it to the scope's entity owners. |
| `ampup-memory episode-type list`, `show <type>`, `units <type\|auto> <file> [--source s] [--quote q]` | Episode types and how they cite. |

## Workspaces

```bash
ampup-memory workspace create exp1 --schema corpus --ttl 7d --max-facts 2000000
ampup-memory load ./corpus --workspace exp1
ampup-memory index org:exp1
ampup-memory workspace snapshot exp1 --label baseline       # prints snap_<16 hex>
ampup-memory workspace branch exp1 arm1
ampup-memory workspace show exp1
ampup-memory serve org 8080 --workspaces                    # every workspace, side by side
ampup-memory workspace delete exp1 --confirm exp1
ampup-memory workspace gc                                   # delete those past their time to live
```

## Coding agents

| Command | What it does |
|---|---|
| `ampup-memory setup <server> [--org o] [--team t] [--harness …] [--dry-run]` | Sign in and install AmpUp Memory into every coding agent found, then `doctor`. |
| `ampup-memory hooks install\|uninstall --harness codex\|gemini\|cursor\|copilot [--url u] [--dry-run]` | Register or remove the hooks and MCP server. |
| `ampup-memory hook <event> [args…] [--harness h] [--session id]` | A hook (`session-start`, `prompt`, `stop`, `session-end`, `status`, `outcome good\|bad [why]`). |

`ampup-memory-client` has `join`, `hook`, `mcp`, `doctor` and `metric`.

### Administering a local server: `ampup-memory-client admin`

A `serve --local` server with a keyed port writes an admin key to `DIR/admin.key` (mode 0600) at its first start, and
logs only where it is. The key is named `admin` (`admin_2`, ... where a key of that name is there already). It is taken
on the keyed port alone, where it also reaches the management routes (`/admin`, `/browse`, `/learn`, `/skills/review`,
`/about`) and the empty page `--html` saves into (`/studio/saved.html`); reader and writer keys are refused there (403). Lost, make another on the server's own port: `ampup-memory
apikey create --name N --role admin --local-server http://127.0.0.1:<port>`; `revoke` the old one.
`AMPUP_MEMORY_ADMIN_KEY` sets the first key instead of a generated one. The first key is made once
(`DIR/admin.key.made`): a later start never makes another, nor brings back a revoked one. `login` refuses plain `http://`
to another machine unless given `--allow-http` (`AMPUP_MEMORY_ADMIN_ALLOW_HTTP=1`): use https or an ssh tunnel to
`127.0.0.1`.

The console's pages are commands of the same names. A page's name alone is its list. Output is a table at a terminal
(times in UTC), and JSON otherwise or with `--json`: a list is always an array. Exit codes: 2 usage, 3 refused, 4 not
found, 5 can't connect. A change that can't be undone asks first; without a terminal it needs `--yes`.

| Command | What it does |
|---|---|
| `admin login --url U (--key-file F \| --key-stdin) [--name N]`, `logout`, `status` | Save a server and its admin key (`~/.ampup-memory/admin.json`, 0600), checked first. `AMPUP_MEMORY_ADMIN_URL` with `AMPUP_MEMORY_ADMIN_KEY` take its place. |
| `admin overview [--days D] [--daily]` | What the memory holds, how its sessions went, and what waits for you. |
| `admin import FILE\|URL... [--wait]` | Add files (text, Markdown, CSV, JSON, YAML, PDF, Word) or public https pages, which the server fetches. `--wait` says how many facts each gave. |
| `admin search WORDS... [--limit N]` | Search as an agent does. No model is asked. |
| `admin advice [list [--status served\|unserved\|held\|ratified\|review] [--sort served\|helped\|recent] [--days D] [--search T]]`, `show KEY`, `edit KEY [--file F]`, `hold\|release\|ratify KEY...` | What it learned. KEY is `category/situation`. `hold`, `release` and `ratify` are for shared org advice. |
| `admin skills [list [--proposed]]`, `show\|review\|approve\|undo NAME` | Skills, how the sessions that used them went, and revisions. `review` needs a learning model. |
| `admin facts [list [--entity E] [--type T] [--predicate P] [--source S] [--search T] [--status open\|ended] [--since DATE] [--limit N]]`, `entities [TYPE]`, `show ENTITY`, `add ENTITY PREDICATE VALUE [--note N]`, `retract ID... [--reason R]` | What it knows. |
| `admin episodes [list [--kind K] [--source S] [--about E] [--since DATE] [--until DATE] [--limit N]]`, `show ID` | The source records it was given. |
| `admin traces [list [--days D] [--type session\|model] [--outcome good\|bad\|unclear\|open] [--agent A] [--person P] [--by person\|script] [--search T] [--limit N]]`, `show ID`, `review ID --good\|--bad [--reason R]` | Agents' sessions and OpenTelemetry model calls. `review` grades a session for advice to learn from. |
| `admin review`, `review conflicts [resolve A B --keep A \| --value V]`, `review dream [apply\|undo\|dismiss ID \| now]`, `review proposals [show\|approve\|reject ID]` | What waits for a decision. |
| `admin context [show]`, `edit [--file F]`, `history`, `approve [--file F]`, `reject` | Who you are, read by the models before they learn. |
| `admin models [list]`, `set JOB=MODEL... [--dry-run]`, `reset JOB...` | The model each job uses, by the name the server's own gateway knows (`AMPUP_MEMORY_LLM_URL`). |
| `admin ontology` | The types facts are about. |
| `admin about [show]`, `set [--name N] [--call-me C] [--work W]`, `add TEXT`, `forget LINE` | What agents are told about you. On a local server every key's agents are told it. |
| `admin keys list\|create --name N --role reader\|writer\|admin\|revoke N` | The server's keys; a new key is printed once. |
| `admin settings get\|keys\|set k=v... [--dry-run]\|diff -f F\|apply -f F [--dry-run]\|edit` | The server's settings, applied on the next request with no restart. `apply` sets what the file names and never unsets. `advice` and `skill_review` are always on locally and refused. |
| `admin forget source PREFIX [--dry-run]` | Forget what a connected source taught (`slack:acme:`, `doc:policy/`). Not files added with `import` or agents' notes: retract their facts (`facts retract`). |
| `admin api admin\|browse OP [JSON \| @file]` | Any other op, as JSON. |

With the `activity` setting off, sessions and what is counted from them are hidden from the admin too: `overview` leaves
them out and `traces list` lists model calls alone.

`advice list|show` and `traces list|show` also save what they read as a page, the Studio's own Advice or Traces page
with nothing to change in it:

```bash
ampup-memory-client admin traces show ID --html trace.html                    # one file, to open in any browser
ampup-memory-client admin advice list --web [--port P]                        # the same page, on 127.0.0.1 until Ctrl-C
docker exec ampup-memory ampup-memory-client admin advice list --html - > advice.html   # from inside a container
```

The file holds the data, so it needs no server, key or network, and it is as private as what it shows: it is written
0600. A list's page opens each item it lists (`--limit` for traces, 50 by default); a session's full transcript and a
note's earlier versions are saved by `show`. The Advice page sorts, filters and searches itself, so `--status`, `--sort`
and `--search` are refused with it. It needs a server built with the Studio, as the releases are.

## People, orgs and access

| Command | What it does |
|---|---|
| `ampup-memory create-org <org> [--admin email]` | Create an org and switch to it. |
| `ampup-memory org init [--kind sales\|engineering\|general] [--yes] …` | Set the org's memory profile. |
| `ampup-memory create-team <team>` | Create a team. |
| `ampup-memory invite --email e [--team t] [--role admin\|member]` or `--file people.csv` | Make people members. |
| `ampup-memory requests`, `ampup-memory decline` | Pending requests to join. |
| `ampup-memory join <server> [--org o] [--team t]` | Sign in and add a context. |
| `ampup-memory use <context \| org \| org/team>`, `ampup-memory whoami` | Switch and show the current context. |
| `ampup-memory config get-contexts\|set-context\|use-context\|delete-context\|current-context\|view\|set` | Contexts, like `kubectl config`. |
| `ampup-memory auth login\|status\|logout\|print-token`, `auth setup\|map-group\|domain\|remove-provider` | Sign-in, and an org's own identity provider. |
| `ampup-memory apikey create\|list\|revoke\|sources\|import` | Service-account keys. |
| `ampup-memory org list\|show\|settings\|schema\|set-schema\|sync\|export\|retention\|purge\|count-forgotten\|delete` | Orgs. |
| `ampup-memory team create\|list\|delete\|add\|remove`, `ampup-memory member add\|remove\|list` | Teams and members. |
| `ampup-memory team check\|keys\|load <team.csv>` | A pilot from a team csv (`email,name,manager,role,team`), with no identity provider. |
| `ampup-memory users disable\|enable\|forget` | Disable or forget a person. |
| `ampup-memory acl set <url> <acl> --source-prefix p \| --source s \| --episode id --key k` | Change episodes' ACLs. |
| `ampup-memory audit [--org o] [--since 7d] [--kind k] [--json]` | The audit log. |
| `ampup-memory keys new\|revoke` | Keys in a keys file: admin keys, and a single-scope server's (an org's keys: `apikey`). |

## Personal mode

One person's memory on their own machine, reached from all of their devices and apps: [personal.md](personal.md).

| Command | What it does |
|---|---|
| `ampup-memory personal init [--dir DIR] [--port P] [--keyed-port K] [--model M]` | Set personal mode up and start the engine with a keyed port. |
| `ampup-memory personal status\|doctor [--dir DIR]` | How it is; checks, each with its fix. |
| `ampup-memory personal backup\|restore …` | Encrypted backups with the engine stopped, and restoring one into an empty directory. |
| `ampup-memory personal origins add\|remove\|list` | The browser extensions the engine lets in. |
| `ampup-memory front`, `connect`, `devices`, `ca`, `held` | The public door, pairing apps and laptops, the home network's CA, approving what apps write. |

## Maintenance and checks

| Command | What it does |
|---|---|
| `ampup-memory maintain <scope> [keep] [--local DIR]` | Expire old Iceberg snapshots now. |
| `ampup-memory compact-ledger [--dry-run] [--local DIR]` | Compact the ledger. |
| `ampup-memory smoke <scope>` | Write and read back a fixture: visibility, as-of reads, branches, merges. |
| `ampup-memory bench <scope> [reads] [gap_ms]` | Read latency, and how soon a write is visible to another reader. |
| `ampup-memory gen <seed> <episodes> <dir>`, `verify-corpus <dir>`, `eval <dir>` | Synthetic corpora and gold questions. |
| `ampup-memory check …` | Engine property checks (concurrent commits, pinning, crashes, clock skew, index equivalence, …). |
| `ampup-memory support-bundle --engine <url> …` | A redacted diagnostics bundle, written locally. |
| `ampup-memory telemetry schema\|check <file>` | The telemetry contract. |
