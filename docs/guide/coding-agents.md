# Coding agents

The plugin in [`clients/plugins/ampup-memory`](../../clients/plugins/ampup-memory) closes the learning loop in Claude Code with hooks, so
it never depends on the model choosing to call a tool. The same hooks install into Codex, Gemini CLI, Cursor, Copilot,
Factory Droid, Qwen Code, Hermes, Kiro, Devin, Cline, OpenCode, Kilo Code, Amp, Antigravity and OpenHands with one
command; Continue, Zed and Goose get the MCP server and the skills, and Aider runs through `ampup-memory-client aider`.

## Claude Code and Codex, with a local server

```bash
uv tool install ampup-memory-cli                      # or pipx install ampup-memory-cli
ampup-memory install                                  # download the server (70 to 90 MB, once)
AMPUP_MEMORY_LLM=claude ampup-memory serve --local --background    # or AMPUP_MEMORY_LLM=codex, or a key: models.md

claude plugin marketplace add A79-ai/ampup-memory     # Claude Code
claude plugin install ampup-memory@ampup-memory
ampup-memory-client hooks install --harness codex     # Codex: hooks, MCP server, rules

ampup-memory-client doctor                            # the server it found, and how the last hook went
```

Restart both. In Codex, run `/hooks` and trust AmpUp Memory's: it skips new hooks until you do, and `doctor` says so.
With no `AMPUP_MEMORY_URL` and no sign-in, both agents find the server on port 8080; on a machine signed in to a hosted or
team server they use that one. `claude mcp add` or `codex mcp add` alone adds the tools only: nothing
records your sessions or hands the agent advice at its start.

## Claude Code

1. Nothing to build: the plugin runs `ampup-memory-client`, a small binary (sign-in, hooks, MCP bridge), and
   downloads it from the [public releases](https://github.com/A79-ai/ampup-memory/releases) when none is installed.
   To install it ahead of time, with the server:

   ```bash
   uv tool install ampup-memory-cli    # or pipx install ampup-memory-cli
   ampup-memory install                # download the server now, or the first start does
   ```

   or with the installer (`AMPUP_MEMORY_INSTALL=client` for the client alone):

   ```bash
   curl -fsSL https://raw.githubusercontent.com/A79-ai/ampup-memory/main/install.sh | sh
   ```

   A client built from source (`cargo install --locked --path crates/memstore-client --root ~/.local`) also works;
   the plugin looks in `~/.local/bin` (where uv and pipx put commands too) first, then your `PATH`.

2. Pick the server. With no server named and no sign-in, the memory is the local server answering on
   `http://127.0.0.1:8080`. Start it before the session: `ampup-memory serve --local --background`, or
   `ampup-memory service install` to keep it always on. With nothing answering there, a session's start asks you to sign in
   to the hosted memory instead.

   Only in [personal mode](personal.md) do you not start it: a session's start runs `ampup-memory serve --local
   --background` when nothing answers there, detached, and the session goes on at once (its memory is in
   `~/.ampup-memory`, its log in `~/.ampup-memory/logs/serve.log`). Sessions starting together start one server. It runs
   until you stop it or the machine restarts. `AMPUP_MEMORY_AUTOSTART=0` turns this off.

   That needs the server, `ampup-memory`, which the plugin doesn't download (it fetches only the client): step 1's
   `uv tool install ampup-memory-cli` or installer puts it in place. Without it, a session's start says how to
   install it.

   It learns with the model kept in `~/.ampup-memory/llm.json`, readable by you alone, as `service install` keeps
   it; a key found in the agent's environment is never adopted. With no model saved it keeps and searches memory but
   learns nothing, and the session's start says so: `OPENROUTER_API_KEY=... ampup-memory service save-model` saves one
   for the server's next start. `OPENROUTER_API_KEY=... ampup-memory service install` keeps the server always on, at login too
   (`ampup-memory service status` checks it, `ampup-memory service uninstall` stops it). To run it in a terminal
   instead: `OPENROUTER_API_KEY=... ampup-memory serve --local`.

   For a team server, sign in once: `ampup-memory-client join https://memory.example.com --org acme`. With a team
   server or `AMPUP_MEMORY_URL` named, nothing is started.

3. Add this repository as a plugin marketplace and install the plugin (in Claude Code):

   ```text
   /plugin marketplace add A79-ai/ampup-memory
   /plugin install ampup-memory@ampup-memory
   ```

   In the Claude desktop app, `/plugin` opens its plugin settings instead: there, **Add** → **Add marketplace**,
   paste `https://github.com/A79-ai/ampup-memory`, and install **AmpUp Memory** from the list.

4. Check it: `/ampup-memory:status` in Claude Code, or `ampup-memory-client doctor` in a terminal.

The plugin's launcher (`clients/plugins/ampup-memory/bin/ampup-memory-client`) downloads a client from a releases repository when
none is installed, and checks once a day for a newer one. With a client built from source, set
`AMPUP_MEMORY_CLIENT_UPDATE=off` to keep it.

The client keeps the Claude Code plugin current too: when a newer one is out, a session's start says so in one line,
once, and 3 days later the client updates it in the background. `AMPUP_MEMORY_PLUGIN_UPDATE=off` turns that off.

### What the hooks do

- **A session per task.** SessionStart opens an AmpUp Memory session and puts its id in context.
  Compaction and resume continue it. Stop sends the conversation so far, at most every five minutes, without
  holding up the turn.
- **A long conversation is cut into tasks.** Each later message is checked by a decisions model, with the
  session's earlier messages and Claude's last answer: does it start a new task, or go on with the one under way?
  When it is a new task (likelihood 0.7 or more), the session ends there with its
  part of the transcript as its trace, and the next opens in the same conversation (same `thread`, `after` the one
  before) with that message as its task and its own advice. Each task is judged, named, rated (`+`/`-`) and graded
  by its PRs on its own. The kept transcript and advice traces stay one per conversation; each task records the
  stretch of entries it covers. An id Claude still holds from before the cut is sent on to the new session.
  On by default wherever the server has a decisions model (`AMPUP_MEMORY_DECIDE`, or the OpenAI or OpenRouter key
  or model choice it falls back on); with none, nothing is cut. The check takes about half a second, in the prompt
  hook's background copy, and one that takes longer than 1.5 s cuts nothing. `AMPUP_MEMORY_TASK_CUTS=off` (on the
  machine) keeps a conversation as one session.
- **Advice at the first prompt.** The prompt hook asks `get_advice` for the task, fitted to its share of the
  context (`max_chars`), and adds the answer ahead of the recalled facts with an instruction to follow it unless
  the evidence contradicts it. The call runs in the background; the advice reaches Claude with the next hook.
- **Advice at each step.** After a turn with tool calls, or a tool call that usually ends a step (a commit, a push,
  a build or test run), the hook asks for the `next` moment. The note already served is re-read (no model call) and
  passed on only if a decisions model finds it useful now: 0.6 at a step a new message from the user came with,
  0.7 at one where Claude only moves on to its next step. At most one ask per 30 seconds and 12 pieces of advice per session.
- **Same work.** Each prompt is checked against the agent sessions running now in that memory: one in the same
  repository whose request names an issue the prompt names, or that the decisions model reads as the same task however
  it is worded (where the server has none, or it doesn't answer in time: one that says most of the same), comes with a
  line about it, ahead of the notes (whose it is, its agent, when it started and was last active, and why; never its request),
  so Claude can check with that person before doing the work twice. Each session is told of another once.
- **Recall.** Facts the memory holds about the repo are asked for once the session is open, in it, and reach Claude
  with the next hook (the first prompt); the first prompt's best-matching facts come with the advice.
- **Ended with its trace.** SessionEnd ends the session with a trace (each prompt, each answer shortened, each tool
  call with shortened arguments and the first 200 characters of its result, under 20,000 characters) and Claude's
  last answer as the outcome. Only its person can read the trace.
- **Rated with one keystroke.** Type `+` or `-` as a prompt (then Enter) to say the session went well or badly. The
  prompt hook records it as your rating of the session and blocks the prompt, so it never reaches Claude and costs
  no turn; you see one line saying it was recorded. A later `+` or `-` replaces it. Your rating is the strongest
  signal advice learns from (after what became of the session's pull requests): it counts as the person's word, and
  the judge's reading never replaces it. `/ampup-memory:good [why]` and `/ampup-memory:bad [why]` do the same with
  your reason. A `+` or `-` with words after it (`- fix the test`) is an ordinary prompt.
- **Asked once.** After the first turn of a session that made five tool calls or more, Stop shows you (not Claude)
  one line saying `+` or `-` rates it, unless you already did. Never again in that session, never in `claude -p` or
  an SDK's session. `AMPUP_MEMORY_QUICK_RATE=quiet` hides the line; `off` also lets a bare `+` or `-` through to
  Claude as a prompt.
- **Notes.** The session is also remembered as a condensed note every five prompts, before compaction and at the
  end.
- **Transcripts (on by default).** The hooks also keep each Claude Code, Codex and Gemini CLI session's whole
  transcript: each prompt, each answer and each tool call with its input and result (whole up to 64 KB, else its
  first and last 32 KB), never thinking. It goes in parts as the session grows, at most 32 MB a session, and is never
  searched, extracted or read for the team. You search and read your own, turn by turn (the `search_sessions` tool,
  [`/turns/search`](http-api.md#your-own-sessions)), and nobody else's. It is sent after each turn (30 seconds apart
  at least), so it is also a checkpoint: a session you began in one agent is picked up in another where it stopped
  (`/ampup-memory:resume` in Claude Code, the `ampup-memory-resume` skill elsewhere, both the `resume_session` tool),
  and `/ampup-memory:checkpoint` sends it at once. Carried on again from there, the sessions are one chain that the
  first one's id names in every agent: whoever names any of them gets the session that took the work up last, which
  holds it (`--exact`, or `exact`, reads the one named). A session whose work was taken up elsewhere says so once at
  its next prompt, and what it does from then on is a branch. Each checkpoint also says where the checkout stood
  (origin, branch, commit, and whether anything was uncommitted or unpushed), so a run on another machine, a cloud
  sandbox or a fresh clone, is told which commit to be on and what it can't have. Where Claude Code stops a turn at
  a usage limit (its `StopFailure` hook, `rate_limit`) the session is checkpointed at once and marked so, and the
  next session another agent starts in that directory offers to carry it on; Codex's rollouts say which limit was
  reached, and are marked the same. You read whole parts of your own, and so do
  your org's admins, through `/admin`
  (`transcripts`, `transcript`, and `conversation` with `full`), each of their reads in the org's audit naming whose
  it was; no other member does. An org stops its admins reading them with `transcripts_admins: false` (or `activity:
  false`), and stops keeping them with `transcripts: false` (a team can set that for itself); a server keeps none
  with `AMPUP_MEMORY_TRANSCRIPTS=0`, unless a scope sets `transcripts: true`. Forgetting a part forgets every version
  of it, for your admins too, and a part you forgot is never sent again. `get_episode {"document":
  "transcripts/claude-code/<session>/"}` lists a session's parts.
- **One session, one memory.** A session is kept where its first hook sent it: that server, org and team (or your own
  memory), as whoever was signed in. Sign in to another org, server or account while it runs and its hooks send nothing while you are; what
  it says meanwhile is never sent, also once you are back where it began. A new session is kept where you are
  signed in now. What couldn't be sent waits on your machine for the sign-in that left it, and never goes as
  someone else's.
- **An org that publishes traces.** In an org whose `open_traces` setting is on, every member reads every member's
  transcripts, those kept before it was turned on too, without names. Everything you run with that org selected is
  shared as it is kept, private repositories included: select it only where you mean to
  (`AMPUP_MEMORY_ORG`), and set `AMPUP_MEMORY_CAPTURE=off` where you don't. `POST /forget {"trace": "<id>"}` takes one
  of yours back whole. One still running goes on sharing what it gains after that.
  A member with no plugin sends theirs with Claude Code's OpenTelemetry alone: the settings under "By hand" below, with a
  personal ingest key of their own (`/admin {"op": "create_key", "role": "ingest", "personal": true}`) and no
  `x-memstore-readers`. In the environment one `claude` starts in, they send that session only; in
  `~/.claude/settings.json`, every session on the machine, private repositories included. Claude Code ignores them in a
  project's own settings files. Where an administrator's managed settings name another endpoint, nothing is sent here.
- **Starter memory.** At session start the repo's `CLAUDE.md`, `.claude/CLAUDE.md`, `AGENTS.md`, `GEMINI.md`,
  `.claude/rules` and `.cursor/rules`, and your Claude Code memory files for the repo, are imported into your own
  memory (`?scope=mine`), which no teammate reads. At most 40 files of up to 64 KB; a file is sent again only when
  it changed. `AMPUP_MEMORY_STARTER=off` imports nothing.
- **Never waits on the memory.** A slow or down server costs a session its context, never its time.

Everything the hooks send has secret-looking words redacted (known key prefixes, JWTs, long random strings, the
values of `password=`, `token:` and similar).

### Commands

| Command | What it does |
|---|---|
| `/ampup-memory:login [<server>] [--org <org>]` | Signs in through the browser, then asks, where they apply, whether to send Claude Code's telemetry to the org too and whether to index your last 30 days of sessions. |
| `/ampup-memory:index [days]` | Indexes your last days of Claude Code sessions (30 unless you say) into the memory, after asking which repositories to send and who reads their skills. |
| `+` or `-` | Rates the session good or bad (typed alone as a prompt; never sent to Claude). |
| `/ampup-memory:good [why]`, `/ampup-memory:bad [why]` | The same, with your reason. |
| `/ampup-memory:outcome good\|bad [why]` | The same, as one command. |
| `/ampup-memory:remember <text>` | Remembers a note. |
| `/ampup-memory:search <words>` | Searches the memory. |
| `/ampup-memory:forget <episode id or words>` | Forgets something you remembered. |
| `/ampup-memory:status` | Whether it all works: server, sign-in, org, what runs there, how the last hook went. |

The prompt hook records a rating command before it expands, so none of them costs a turn. In a terminal,
`ampup-memory-client hook outcome good|bad [why]` rates the last session the hooks opened.

### Variables

| Variable | Default | What it does |
|---|---|---|
| `AMPUP_MEMORY_URL` | the CLI context's server, else a local server answering on `http://127.0.0.1:8080`, else (in the plugin) the hosted one | Where the memory is. |
| `AMPUP_MEMORY_ORG` | the CLI context's org | The org, with `AMPUP_MEMORY_URL`. |
| `AMPUP_MEMORY_TOKEN` | the CLI's sign-in | A bearer to send instead (an API key, for CI). |
| `AMPUP_MEMORY_SCOPE` | the team's | `mine` keeps sessions, notes and recall in your own memory. |
| `AMPUP_MEMORY_CAPTURE` | on | `off`: no notes, no session trace, no transcript. Advice and recall still work (the session is still opened, and advised, so each prompt is still asked for advice). What a session says while it is off is never sent, also once it is on again, and what was waiting to be sent stays on the machine until it is. |
| `AMPUP_MEMORY_USAGE` | on | `off`: this machine sends no totals of what its agents used ([Usage totals](#usage-totals)). |
| `AMPUP_MEMORY_HOOKS` | on | `off`: the hooks do nothing: no session, no advice, no call to any server. For `claude -p` run as a tool, where managed settings turn the plugin on. |
| `AMPUP_MEMORY_RECALL` | first prompt | `every` recalls facts on every prompt. |
| `AMPUP_MEMORY_QUICK_RATE` | on | `quiet`: `+` and `-` still rate the session, but Stop never says so. `off`: neither; a bare `+` or `-` goes to Claude. |
| `AMPUP_MEMORY_INSTALL_DIR` | `~/.local/bin` | Where the plugin looks for `ampup-memory-client`, and a session's start for `ampup-memory`. |
| `AMPUP_MEMORY_AUTOSTART` | on | `0`: in [personal mode](personal.md), a session's start never starts the local server. |
| `AMPUP_MEMORY_CLIENT_UPDATE` | on | `off` keeps the installed client, and plugin. |
| `AMPUP_MEMORY_PLUGIN_UPDATE` | on | `off` keeps the installed Claude Code plugin. |

An organization can set the plugin, `AMPUP_MEMORY_URL` and `AMPUP_MEMORY_ORG` for everyone in Claude Code's managed
settings (`enabledPlugins`, `env`).

### Usage totals

Studio's Usage pages (a tab of its Home) are drawn from the sessions the hooks record. An org can also take what the hooks
don't see: agents with no hooks here, sessions that haven't ended, the type of work, the skills used, and how much of a
plan is left. It is off until
an admin turns it on (`ampup-memory org settings acme --local-usage true`).

While it is on, a session's start has each member's client work out the totals on their own machine, in the background,
at most every 6 hours and at the lowest priority. The logs are read by the parser of
[CodeBurn](https://github.com/getagentseal/codeburn), which the client carries, run by a copy of Node the client
fetches once from nodejs.org (a 50 to 90 MB download, checked against a pinned checksum) and keeps in `~/.ampup-memory/usage`. It
runs with no network access and can write only to its own cache.

The first send covers the last 60 days, some of which may be from before the org turned it on; later ones cover what is
new. It counts what those agents used on the machine, whichever project or org it was for, while the member was signed in
there. The logs don't say who that was, so the client keeps a list on the machine of which account was signed in and
since when, and never sends it. Use while nobody was signed in, or while the list can't tell who was, is counted for
nobody. A day from before the list began is sent as all the machine used; where two members sent the same day of the same
machine that way, whose it was isn't known, and the pages show what the hooks recorded instead. It names a git repository
only where one of the person's own remembered sessions already named it to the memory: use anywhere else, a project of
their own among it, is counted as in no known repository. Repositories are told apart by name alone, so two of one
name are one. Once no remembered session names a repository, its name is shown on no use either.

What is sent, for each day: tokens and calls by agent, model and repository (its origin's name, as `app`), turns and tokens by type of work, turns by skill (its
name), and for each agent its plan's name and the share used that the agent itself wrote down (Codex does; Claude Code
doesn't). A model is sent by the last part of its
id, and as `other` where that isn't a plain name. Never a prompt, a file's path, a folder's name, a session or an account. It goes to your org's memory server and
nowhere else.

A machine's totals and the hooks may know of different calls of one day, as each can miss some: the larger count is shown,
never both added. What hooks recorded on another machine is added: a session's usage is sent with the random id
its machine sends these totals under.

Where neither these totals nor the hooks say what a Claude Code session used, the pages take it from
[its telemetry](#claude-codes-own-telemetry-as-well), if its person sends that with a key of their own: a member with no plugin, or a
session still running. It is never counted twice. A session known by its telemetry alone names no repository, and one a
program ran can't be told from a person's.

A member sees their own; the org's admins see everyone's while the org shows its people's activity. Turned off, nothing
more is taken and what was sent is no longer shown; it is kept up to a year, and goes when the person is forgotten.
`AMPUP_MEMORY_USAGE=off`
stops it on a machine, and `/ampup-memory:status` says when it is on.

### Claude Code's own telemetry, as well

The plugin's hooks are the record of a session, and nothing more is needed. An org that also wants Claude Code's
OpenTelemetry export (its spans of each model call and tool call, with timings, tokens and cost) can send it to the
same server. Both are kept, and the session reads as one in Studio's Traces: the hooks' transcript stays the record,
and the export fills in what the hooks don't see, sub-agents' calls among them.

With the plugin installed, `/ampup-memory:login` offers it after the sign-in, says what it carries and who reads it, and turns
it on only on a yes; a no is remembered. In a terminal, `ampup-memory-client telemetry` says whether it is on and what turning
it on would change, `telemetry on` turns it on (or moves it to the org in use now) and `telemetry off` takes it out and
revokes its key. Signing in to another org leaves it going where it went until you say yes to moving it.

`telemetry on --numbers-only` sends the numbers alone: each model call's model, tokens, cost and timings, and each tool call's
tool (an MCP server's by name), timings and whether it failed, with your Claude account's email and ids. Not your prompts,
Claude's answers, or what a tool was given or returned, but which program a shell command ran (`git`, `cat`). It refuses where a setting of your own would send
more. `telemetry on` goes back to sending everything.

On a machine without the plugin, `ampup-memory-client init` does all of this in one go: it signs in, installs the plugin in Claude Code (and Codex),
writes the settings below into the `env` of `~/.claude/settings.json` and sets its `otelHeadersHelper` to
`ampup-memory-client otel-headers`, which hands Claude Code your personal ingest key: one `init` makes for you,
signed in as yourself (no admin needed), that sends only your traces (`/v1/traces` and `/v1/logs`, nothing else, no
reads) to you alone and the org's admins, as the plugin's record of the session goes. It is kept beside your sign-in,
readable by you only, never in the settings, lasts a year and is renewed (the old one revoked) a month before it
expires. It shows each file's change as a diff
and asks first, then offers to run one `claude -p` session and checks that it arrives as one session with its spans
merged. `--dry-run` shows the changes only, `--yes` answers every question, `--no-otel` installs the plugin alone,
`--path <dir>` sets up another home directory, and `--remove` takes out what it put in (`AMPUP_MEMORY_OTEL_INIT` in
that `env` lists it; settings you had before stay) and revokes your key. An install from an older `init`, with an ingest key in the
settings, moves to the helper and the key is revoked. It never overwrites an export already going
elsewhere, in the settings or your shell, and prints how to send to both through a collector; where an
administrator's managed settings decide telemetry, it says what they must set. Codex's own OpenTelemetry isn't set
up: the server doesn't merge it with the hooks' record of a session yet.

**For everyone in a company.** Claude Code's managed settings do it: an Owner of a Claude Team or Enterprise plan pastes them
at claude.ai (**Organization settings > Claude Code > Managed settings**; per group on Enterprise), or MDM puts them in
`managed-settings.json` on each machine. Signed in to the org, print them with:

```bash
ampup-memory-client managed-settings                  # --no-telemetry: the plugin and the org alone
ampup-memory-client managed-settings --numbers-only   # telemetry without prompts, answers or tools' contents
```

They install the plugin, name the server and org, and turn the export on. Claude Code installs the plugin in the background of
the first session that has the settings, so each person restarts it once, then runs `/ampup-memory:login` once:
their first session after it makes their own ingest key, so what they send is read by them and the org's admins, as when
they turn it on themselves, and no key is in the settings. Until they sign in, nothing is sent. `/ampup-memory:login` doesn't
ask them about telemetry then; it says that the organization sends it and what it carries. A person can't turn it off, and
their own OpenTelemetry endpoint and headers are set aside: an org that sends Claude Code's telemetry to another backend
too points the endpoints at a collector that sends to both. Take the settings out to turn it off for everyone.

By hand: make an ingest key for the org (`ampup-memory apikey create --name claude_code --role ingest --org <org>`), then
set these in the environment Claude Code starts in:

```json
{
  "env": {
    "CLAUDE_CODE_ENABLE_TELEMETRY": "1",
    "CLAUDE_CODE_ENHANCED_TELEMETRY_BETA": "1",
    "OTEL_TRACES_EXPORTER": "otlp",
    "OTEL_LOGS_EXPORTER": "otlp",
    "OTEL_METRICS_EXPORTER": "none",
    "OTEL_EXPORTER_OTLP_PROTOCOL": "http/protobuf",
    "OTEL_EXPORTER_OTLP_ENDPOINT": "https://memory.example.com",
    "OTEL_EXPORTER_OTLP_HEADERS": "Authorization=Bearer msk_...,x-memstore-readers=user:lead@example.com%2Cuser:sre@example.com",
    "OTEL_LOG_USER_PROMPTS": "1",
    "OTEL_LOG_TOOL_DETAILS": "1",
    "OTEL_LOG_TOOL_CONTENT": "1",
    "OTEL_LOG_ASSISTANT_RESPONSES": "1"
  }
}
```

- **The protocol.** `http/protobuf` or `http/json`, never `grpc`: the server takes OTLP over HTTP only. An export
  sent over gRPC, or to a path other than `/v1/traces` and `/v1/logs`, is answered 404 with what to change, so the
  exporter logs it instead of counting it as delivered.
- **The endpoint is the server's base URL.** The exporter adds `/v1/traces` and `/v1/logs`. Setting
  `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` instead takes the whole URL, `.../v1/traces`.
- **Logs carry most of the words.** Claude Code's spans carry your prompts and the commands and files its tools
  were given; tool output and its answers come only in log events (`tool_result`, `assistant_response`). With
  `OTEL_LOGS_EXPORTER=none` the traces keep timings, tokens and costs, and little text. Each `OTEL_LOG_*` setting
  above turns one kind of text on; leave one out to keep that text off the server.
- **Metrics are not kept.** `/v1/metrics` answers 200 and stores nothing; `OTEL_METRICS_EXPORTER=none` saves the
  traffic.
- **Readers.** OTLP says nothing about who may read what it carries, so `x-memstore-readers` says it for every
  export the setting sends: `group:<id>`, `user:<email>` or `role:<name>`, at least one, joined with `%2C` (in
  `OTEL_EXPORTER_OTLP_HEADERS` a bare comma starts the next header). Every
  reader it names reads every exported session in full: each prompt, each tool's input and output. Name the fewest
  people who need the traces (`group:<org>.all` lets every member read every session). An ingest key made with
  readers sends to those alone, and the header may then only narrow them. The hooks' transcript of a session is read
  by the person and their org's admins, whatever this header says.
- **Masking.** Credentials are masked in what is stored, as in what the hooks send: known key prefixes, JWTs,
  `Bearer ...`, a URL's password, and the values of `password=`, `token:`, `passphrase` and similar, in prompts,
  tool inputs and outputs. Ids (trace, span, session, model, response) are kept as sent. Personal identifiers are
  masked where the org asks for it.
- **Forgetting.** When you forget a part of your session's transcript, or its note, the session's exported traces go
  too, where every span of them names you (`user.email`, which Claude Code sets on each). A trace with spans naming
  someone else stays, and the forget says so; an org admin can remove it. To forget a whole conversation, with
  everything the hooks kept of it, send its app and session id to `POST /turns/forget`
  ([http-api.md](http-api.md#your-own-sessions)): nothing more of it is kept, and a new conversation is kept as usual.
  What you export to another tool stays there: no forget, purge or org delete here reaches it. Delete it in that tool,
  or have it expire there.
- **Caps.** A session the plugin records too counts toward the org's plan cap once: its exported copy isn't
  counted (a copy that arrives before the session's transcript counts for up to five minutes). A session only
  exported counts. At the cap an export is answered 403 with the cap's message, and an exporter does not send it
  again.

## Other coding agents

```bash
ampup-memory-client hooks install --harness codex   # or any agent below; --dry-run first
ampup-memory-client join <server> --org <org>      # a hosted or team server; a local one needs no sign-in
ampup-memory-client doctor                         # the server, and how the last hook went
ampup-memory-client hooks uninstall --harness codex
```

The lightweight client does it all (`ampup-memory hooks install` too). Without `--url`, the hooks and the MCP entry
(the command `ampup-memory-client mcp`) follow the client's sign-in, so `join` can come before or after (`--api-key <key>`
signs in without a browser); with no sign-in they use a local server answering on port 8080. With
`--url <server> [--org <org>]` they name that server instead. `--dry-run` prints the hooks block too, for an org-wide
config.

| Harness | Files | Recall |
|---|---|---|
| codex | `~/.codex/hooks.json`, `[mcp_servers.ampup-memory]` in `~/.codex/config.toml` | session start; advice and facts at the first prompt |
| gemini | `hooks` and `mcpServers` in `~/.gemini/settings.json` | session start; advice and facts at the first prompt |
| cursor | `~/.cursor/hooks.json`, `~/.cursor/mcp.json` | session start (its prompt hook can't add context, so no advice) |
| copilot (the Copilot CLI, and Copilot's agent in VS Code) | `~/.copilot/hooks/ampup-memory.json`, `~/.copilot/mcp-config.json` | session start; advice and facts at the first prompt |
| droid (Factory) | `~/.factory/hooks.json`, `~/.factory/mcp.json` | session start; advice and facts at the first prompt |
| qwen (Qwen Code) | `hooks` and `mcpServers` in `~/.qwen/settings.json` | session start; advice and facts at the first prompt |
| hermes | `hooks` and `mcp_servers` in `~/.hermes/config.yaml`, its commands approved in `~/.hermes/shell-hooks-allowlist.json` (`HERMES_HOME` moves both) | advice and facts at the first prompt (only `pre_llm_call` can add context) |
| kiro | `~/.kiro/hooks/ampup-memory.json`, `~/.kiro/settings/mcp.json` | session start; advice and facts at the first prompt |
| devin (Devin Local) | `hooks` in `~/.config/devin/config.json`, `~/.config/devin/mcp_config.json` | session start; advice and facts at the first prompt |
| cline | one script per event in `~/Documents/Cline/Hooks/` (VS Code and the CLI both read it), `~/.cline/data/settings/cline_mcp_settings.json` | VS Code: task start; advice and facts at the first prompt. The CLI shows the model nothing a hook prints |
| opencode | the plugin `~/.config/opencode/plugins/ampup-memory.ts`, `mcp` in `~/.config/opencode/opencode.json` | session start; advice and facts at the first prompt, in the system prompt |
| kilo (Kilo Code) | the same plugin as `~/.config/kilo/plugin/ampup-memory.ts`, `mcp` in `~/.config/kilo/kilo.json` | the same |
| amp | the plugin `~/.config/amp/plugins/ampup-memory.ts`, `amp.mcpServers` in `~/.config/amp/settings.json` | session start; advice and facts at the first prompt, as a hidden message |
| antigravity (`agy`) | the named hook `ampup-memory` in `~/.gemini/config/hooks.json`, `~/.gemini/config/mcp_config.json`, skills in `~/.gemini/config/skills/` | session start; advice and facts at the first prompt, as a system message |
| openhands | `~/.openhands/hooks.json`, `mcpServers` in `~/.openhands/mcp.json` (`OPENHANDS_PERSISTENCE_DIR` moves both) | session start; advice and facts at the first prompt. A project's own `.openhands/hooks.json` replaces these |

Grok Bot runs no hooks that see the conversation (only those around its shell commands), so there is no
`--harness grok` install: it takes the MCP server and the skills of `clients/plugins/ampup-memory-grok`, which open and close
each task's session from the agent. OpenCode, Kilo Code and Amp get the plugins in
`clients/plugins/integrations/`, which the client carries (a build without them says so); they find the client as
`AMPUP_MEMORY_CLIENT`, else `~/.local/bin/ampup-memory-client`, else on the PATH.

Continue, Zed and Goose get the MCP server and the skills, and no hooks: Continue's CLI defines hooks it never runs, Zed
has none, and Goose's can't add to the context. Their skills have the agent open and end its sessions itself
(`start_session`, `get_advice`, `end_session`), so a model that skips them leaves the session unrecorded.

| agent | MCP server | skills |
|---|---|---|
| continue | an item in `mcpServers` of `~/.continue/config.yaml` where it exists (none is created: one would replace the CLI's hub assistant), else `~/.continue/mcpServers/ampup-memory.json` (`CONTINUE_GLOBAL_DIR` moves both) | the rule `~/.continue/rules/ampup-memory.md`, always applied |
| zed | `context_servers` in `~/.config/zed/settings.json`, its comments kept | a block in `~/.config/zed/AGENTS.md` |
| goose | `extensions` in `~/.config/goose/config.yaml` | a block in `~/.config/goose/.goosehints` |

Aider has no hooks and no MCP, so the client runs it instead: `ampup-memory-client aider [Aider's arguments]` (alias
`aider` to it to make it the default). Before Aider starts it opens a session and writes what the memory recalls (facts
about the repository; with `--message` or `--message-file`, the advice and facts for that task too) into a file passed
to Aider as `--read`. When Aider exits, what it added to its chat history in that run (`.aider.chat.history.md` at the
repository's root, else `--chat-history-file` or `AIDER_CHAT_HISTORY_FILE`) becomes the session's transcript and ends
the session. In a chat, only the start recalls: Aider asks nothing between prompts. `AMPUP_MEMORY_AIDER` names the
command to run if it isn't `aider`.

The installer keeps everything else in those files, backs each up before its first change
(`<file>.ampup-memory-backup`), and changes nothing when run twice. Codex's and Gemini CLI's transcripts are read for
text only, so their traces hold no tool calls; the other agents' keep them. A hook never fails the agent: without a
transcript it skips the note.

In Codex, a bare `+` or `-` typed as a prompt rates the session as in Claude Code, and Stop says so once, after a
turn of real work. The other agents have no way to keep a prompt from the model, so there you rate the
last session from a terminal: `ampup-memory-client hook outcome good|bad [why]`.

`ampup-memory setup <server> --org <org> [--harness codex,cursor] [--dry-run]` signs in and sets up every agent it
finds in one go, then runs `ampup-memory doctor`. It needs a server with sign-in: for a local one, run `hooks install` per agent.

## Cursor and VS Code in one click

Each link adds the memory's MCP server to the editor, which asks before it saves it.

| | Your own server (`ampup-memory serve --local`) | Hosted AmpUp Memory |
|---|---|---|
| Cursor | [Add to Cursor](https://cursor.com/en/install-mcp?name=ampup-memory&config=eyJ1cmwiOiJodHRwOi8vMTI3LjAuMC4xOjgwODAvbWNwIn0%3D) | [Add to Cursor](https://cursor.com/en/install-mcp?name=ampup-memory&config=eyJ1cmwiOiJodHRwczovL21lbW9yeS1hcGkuYW1wdXAuYWkvbWNwIn0%3D) |
| VS Code | [Add to VS Code](https://vscode.dev/redirect/mcp/install?name=ampup-memory&config=%7B%22type%22%3A%22http%22%2C%22url%22%3A%22http%3A%2F%2F127.0.0.1%3A8080%2Fmcp%22%7D) | [Add to VS Code](https://vscode.dev/redirect/mcp/install?name=ampup-memory&config=%7B%22type%22%3A%22http%22%2C%22url%22%3A%22https%3A%2F%2Fmemory-api.ampup.ai%2Fmcp%22%7D) |

The hosted server and a team's own server ask the editor to sign in at the first tool call, in the browser. If you
belong to more than one org, name it on the URL (`…/mcp?org=acme`). The same by hand:

```bash
code --add-mcp '{"name":"ampup-memory","type":"http","url":"http://127.0.0.1:8080/mcp"}'
```

and for Cursor, `"ampup-memory": {"url": "http://127.0.0.1:8080/mcp"}` under `mcpServers` in `~/.cursor/mcp.json`.

A link gives the editor the tools, not the hooks. In Cursor, the plugin (**Customize** → **Plugins** → **+ Add** →
**From GitHub Repository**, `https://github.com/A79-ai/ampup-memory`; the steps are in
[In Cursor](../../clients/plugins/ampup-memory/README.md#in-cursor)) or `ampup-memory-client hooks install --harness
cursor` adds them: the session's start then recalls what the memory knows, and its end is recorded to learn from.
Both bring the MCP server too, so with either the link isn't needed. In VS Code, Copilot's agent runs the Copilot
CLI's engine and reads its `~/.copilot`: the plugin gives it the hooks
([In VS Code](../../clients/plugins/ampup-memory/README.md#in-vs-code)), or `ampup-memory-client hooks install
--harness copilot` gives it the hooks and the MCP server (reload the window after).

## Hosts without hooks

Claude Desktop, ChatGPT and other MCP clients use the server directly: point them at `<server>/mcp`, or run
`ampup-memory mcp` where the host starts a command. The
[`ampup-memory-advice`](../../clients/plugins/ampup-memory/skills/ampup-memory-advice/SKILL.md) skill describes the loop for them; add
it as a skill or put it in the agent's instructions.
