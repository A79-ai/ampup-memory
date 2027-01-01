# MCP

`ampup-memory serve` speaks MCP over streamable HTTP at `/mcp` (POST only; the server is stateless). `ampup-memory mcp`
and `ampup-memory-client mcp` bridge the same endpoint over stdio, signed in as the CLI is, for hosts that start a
command.

## One entry, nothing to install

Put this in `.mcp.json` (Claude Code) and `.cursor/mcp.json` (Cursor). It needs Node 20 or later: no account, API key
or database.

```json
{
  "mcpServers": {
    "ampup-memory": { "command": "npx", "args": ["-y", "ampup-memory", "mcp", "--local"] }
  }
}
```

Every agent on the machine with this entry shares one memory, kept in `~/.ampup-memory`. The first start downloads the
server (70 to 90 MB) and runs it on 127.0.0.1; later ones find it running. It searches by meaning once an embedding
model (about 130 MB) has downloaded in the background, and by keyword until then. With no model set, it learns no
advice ([models.md](models.md)). The port is 8080, or 28080 where another program has that one;
`AMPUP_MEMORY_LOCAL_PORT` sets it. The local server runs on macOS, and on Linux with glibc 2.39 or later. On Windows,
use WSL or the hosted memory.

**One memory across machines and teammates.** Use the hosted memory instead: there is no server to run. One person
creates it at [memory.ampup.ai](https://memory.ampup.ai) (free for 30 days) and invites the others; someone who isn't
invited gets a memory of their own. Then each person adds this entry and signs in from their agent the first time.

```json
{
  "mcpServers": {
    "ampup-memory": { "type": "http", "url": "https://memory-api.ampup.ai/mcp" }
  }
}
```

In Cursor, leave out `type`. Notes saved in a local memory aren't copied to the hosted one.

## With a server you run

```bash
ampup-memory serve --local
claude mcp add --transport http ampup-memory http://localhost:8080/mcp    # Claude Code
codex mcp add ampup-memory --url http://localhost:8080/mcp                # Codex
```

`mcp add` adds the tools only: nothing records your sessions or hands the agent advice at its start.
For the tools and the hooks, install the plugin in Claude Code, or run
`ampup-memory-client hooks install --harness codex` for Codex,
then check with `ampup-memory-client doctor` ([coding-agents.md](coding-agents.md#claude-code-and-codex-with-a-local-server)).

For a server with sign-in, select the org and team with headers (`x-memstore-org`, `x-memstore-team`) or, for
clients that can't set headers, on the URL: `https://memory.example.com/mcp?org=acme&team=sales`.

## Tools offered by default

The default listing is the loop of a conversation:

| Tool | What it does |
|---|---|
| `start_session {context, harness?}` | Opens a session. Answers with a `session_id`, the caller's own notes that bear on the opening context (`remembered_for_you`), what the team shares that does (`team_shared`), within 1,200 characters, and any advice for it. With no context, no notes: the session's first `get_advice` hands the ones that bear on its task. Listed where the memory is written. |
| `get_advice {question, session_id?, conversation_so_far?, moment?}` | The skill for this kind of task. Starts `Situation: <key>`. Listed wherever the server has a routing model. Read-only. |
| `end_session {session_id, transcript?, outcome?, reward?, reason?}` | Closes the session with a transcript of at most 300 words and the outcome. |
| `search_memory {query, k?, start_date?, end_date?, cursor?}` | The source text that matches a question and the facts linked to it, as compact cited text. With dates, also what arrived in the period by kind of source, whatever the query's words, and the newest items no fact has been extracted from yet ([concepts.md](concepts.md#search)). A claim that something didn't happen that what arrived since contradicts is left out, and said how many. |
| `get_episode {episode_id \| document, offset?, limit?, around?, window?, whole?}` | The source text a fact cites. Episodes over 12 KB come back in pages of their units (turns, messages, paragraphs). |
| `resume_session {repo?, not_app?, app?, session_id?, exact?, not_session_id?, max_bytes?}` | Where one of the caller's own sessions in another coding agent stopped, to carry on from: what it first asked and its last turns, cut to fit, from the transcript the hooks keep after each turn. With no `session_id`, their newest session in `repo` that `not_app` (the agent asking) didn't run. Offered to the callers `search_sessions` is, and it reads nobody else's either. |
| `search_sessions {query?, session_id?, role?, since?, until?, limit?}` | The caller's own past agent sessions, word for word: the turns that match the words, each with its session, turn number, role, time and a snippet, and the episode and paragraph `get_episode` reads around it. With no query, their sessions, newest first. Offered to a person signed in as themselves (or with their own writer key) and reads nobody else's; every other caller gets what an unknown session gets. |
| `remember_memory {source, body, for?}` | Keeps a note. `for: "me"` (the default for a person; a service key is refused it) is the caller's alone; `for: "team"` is everyone who reads the scope; `for: "team_rule"` (an org admin only, at most 600 characters) is a rule for everyone, handed to each person's sessions it bears on. |
| `forget_memory {episode_id \| matching}` | Forgets one of the caller's own notes. `matching` lists candidates and forgets nothing until confirmed. |
| `feedback_memory {fact_id, signal, reason?}` | Whether a fact, or a skill (`skill:<name>`) the agent loaded or advice handed it, helped: `positive`, `negative` or `very_negative`, one vote per person (`none` takes it back). On an advice note (`advice:<key>`), a vote against it [hides it from the caller](advice.md#how-notes-are-learned), and `because` (`not_for_me`, `wrong`, `outdated`) says why. A skill's votes grade it beside how its sessions went, and its next review reads their reasons. Listed where the memory is written. |

A caller is offered only the tools it may call: an ingest key gets `remember_memory` alone, a reader key no
`remember_memory`, a branch or snapshot read neither write tool. Every tool states its MCP annotations
(`readOnlyHint`; writes say whether they are destructive).

`search_memory` also takes `as_of`, `format: "json"`, `predicates`, `episode_type`, `tags`, `order` and
`max_chars` by name; `AMPUP_MEMORY_MCP_TOOLS=all` lists them.

A task's start is checked against the agent sessions running now in the same memory (as Traces lists them: not
ended, active in the last two hours, not a program's), so two agents don't do the same work unknowingly:
`start_session` with context, `get_advice` with no `moment`, and each message a hook asks with, name the ones in the
same repository whose request names an issue this one names (`ENG-142`, `#88`), or that the decisions model reads
as the same task however the two are worded (one call for the sessions this one could be told of, never another's;
where the server has no decisions model, or it doesn't answer in time, one that says most of what the shorter of the
two asks), at most three, someone else's first. Each is a line: whose it is (or that it is the
caller's own other session), its harness, when it started and was last active, and why it looks like the same work;
never its request or its id. The start's answer carries them as `working_now`; `get_advice` adds them after its text.
A session is told of another once. Every org has it, in its own memory and its teams' (never a person's own); a
team's sessions are told only in that team's memory. On `serve --local` the local caller is told of its own sessions
alone, and a person named in `x-memstore-user` of none.

## Other tools

Not listed by default, but callable by name: `record_run`, `reward_run`, `query_memory`, `get_entity`,
`ask_memory`, `skills`, `log_answer`, `close_memory`. `AMPUP_MEMORY_MCP_TOOLS` changes the listing,
never the rights:

- `all`: every tool the caller may call.
- A comma-separated list (`get_advice,query_memory`): those alone.

## Instructions

The `initialize` instructions lead with the memory profile of the org (where one is set) and the session call
order: `start_session` first, `get_advice` when a task starts, `end_session` at the end, `remember_memory` in the
turn a user states a preference, correction, decision or procedure.

## What the server keeps from the user's words

Hosts without hooks (Claude Desktop, ChatGPT, an IDE) don't always call `remember_memory`. So each message the
person types, as it reaches the server, is read once by one small model call, with the end of the assistant's reply
before it: `start_session`'s context, a hook's question, the conversation a hook sends every few minutes, and the
transcript at the session's end. The preferences they show there, how they want things done in every session from
now on, are kept as the person's own notes. Instructions for the task at hand, facts and decisions aren't: what a
session's work taught (a correction, a step that went wrong) is learned as the person's own advice from its graded
requests, and the `[preference]` items of that advice are handed at a session's start with their notes. An agent's
own `get_advice` question and its account of a session are its words, not the person's, and keep nothing; neither
does a recorder key's session. Only a caller with a `user:` entry of their own has anything kept, so
`serve --local` and service keys keep nothing this way. `AMPUP_MEMORY_KEEP=off` turns it off. The record of a session that ended is
read for facts once (within a week of it ending), for its author, told what memory already holds so that what every session says again adds nothing;
`AMPUP_MEMORY_EXTRACT_SESSIONS=off` reads none. Its conversation so far is never read for facts.

**Filed in a map.** Each kept note is filed under a category and a topic, picked from the person's own map so far
(a new one only when none fits), as `keep:<category>:<topic>` after their signature, so a person's notes read as
folders. A note their kept notes already say isn't kept again. Callers can't write under `keep` themselves.

**Shared once three people said it.** A personal note stays the author's until at least three distinct people
have each said the same thing. Then one sentence, built only from words all their notes share, is written as a
note everyone in the scope reads, naming no one. The authors are counted by the server, not the model. An org's
admins can set how many people that takes with `share_people` (2 or more; a team's setting overrides the org's).

**Profiles (opt-in).** With `profile: true` on an org or team (or `AMPUP_MEMORY_PROFILE=1`), each person's notes are
folded into one deduplicated profile (at most 40 lines, 8,000 characters) that `start_session` hands them with
their newest 5 notes. Forgetting a note repairs the profile at once.

## Hook-only arguments

Arguments that keep or record what a `get_advice` call carries (`max_chars`, `event`, `decide`, `remembered`,
`keep`) are taken only on `/mcp/hook`, the address the hook client calls. They are dropped from calls on `/mcp`, so
a model can't add them to a call its host lets through unapproved.

## Pinned and branch reads

`?at=pin_…` or `?at=snap_…` on the MCP URL pins every tool's reads to a pin or workspace snapshot, and
`?at=<RFC 3339 time>` (`2026-11-03T14:00:00Z`) to the memory as it stood then: the commits recorded by that time,
read as of it (what was forgotten or deleted since stays gone). `?branch=<name>` reads a branch. Writes always go to
main; a read at a time writes nothing.

## Through an MCP gateway

A gateway puts AmpUp Memory beside an organization's other MCP servers, behind one endpoint and one sign-in. It
reaches the memory's `/mcp` over streamable HTTP with a key, and offers what that key may call (see the listing
above): a **reader** key `search_memory`, `get_episode` and `get_advice`, read-only; a **writer** key also
`start_session`, `end_session`, `remember_memory` and `forget_memory`. A gateway in the cloud that reaches a
personal memory goes through the personal server's HTTPS front (which forwards to the engine's keyed port,
`serve --local --keyed-port`) with a key the local server made (`apikey create --name N --role reader
--local-server http://127.0.0.1:8080`). Give it a reader key, or a **held** key (`--role reader --held`) where
its users should also remember: what it writes then waits for the owner's approval (`ampup-memory held`; an
engine newer than v0.2.25). The owner can approve a trusted app's writes automatically (`ampup-memory held auto on
--app NAME`, or Studio's Waiting page): each is checked first, and what looks planted (instructions to agents, data
sent away, credentials, shell payloads) still waits for them, flagged.

### IBM ContextForge

Register the memory as a gateway, with the key as its bearer token, through ContextForge's admin API (or the
Gateways page of its admin UI):

```bash
curl -X POST https://contextforge.example.com/gateways \
  -H "Authorization: Bearer $CONTEXTFORGE_ADMIN_TOKEN" -H "Content-Type: application/json" \
  -d '{"name": "ampup-memory", "url": "https://memory.example.com/mcp", "transport": "STREAMABLEHTTP",
       "auth_type": "bearer", "auth_token": "<memory key>"}'
```

ContextForge keeps the token (encrypted) and sends it on every call to the memory. It lists the memory's tools as
its own, named `<gateway slug>-<tool>` with `_` turned to `-` (`ampup-memory-search-memory`; the separator is
`GATEWAY_TOOL_NAME_SEPARATOR`). Group them into a virtual server (`POST /servers` with
`{"server": {"name": "memory", "associated_tools": ["<tool id>", ...]}}`, ids from `GET /tools?gateway_id=<id>`),
and clients connect to `https://contextforge.example.com/servers/<server id>/mcp` with a ContextForge token,
never the memory's key. ContextForge refuses loopback and private addresses as upstreams unless
`SSRF_ALLOW_LOCALHOST` or `SSRF_ALLOW_PRIVATE_NETWORKS` is set: a memory on the same machine is reached with the
first. Every user of a virtual server acts as the one key ContextForge holds, so what they remember is that key's.

### Composio

Composio takes a remote MCP server as a Custom MCP toolkit (public HTTPS only, no redirects):

```python
toolkit = composio.custom_toolkits.create(
    name="AmpUp Memory",
    mcp_url="https://memory.example.com/mcp",
    auth_schemes=[{"mode": "API_KEY", "headers": {"Authorization": "Bearer {{generic_api_key}}"}}],
    user_id="all",  # shared with every user in the project; a user's id makes it theirs alone
)
session = composio.sessions.create(user_id="user_123", toolkits=[toolkit.slug])  # CUSTOM_...
```

With the `API_KEY` scheme a user's connected account holds their memory key, and Composio fills it in as the
bearer token when it calls the memory for them, so each user acts as their own key. The tools sync when the first
account connects; agents find them in a session with `COMPOSIO_SEARCH_TOOLS` and run them through Composio's
session tools. `mcp_url` and `auth_schemes` can't change after creation: delete the toolkit and create it again.
