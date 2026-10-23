# memstore for Claude Code

This plugin connects Claude Code to memstore. Each session starts with what the memory has learned about the task, and each session teaches the memory something when it ends:

- **Each Claude Code session is a memstore session.** It opens when the session starts (`start_session`), and the session id is added to Claude's context. A compaction doesn't end it.
- **Advice at the first prompt.** On a session's first prompt, the hook asks for advice on that task in the session (`get_advice`): the skill the memory has for this kind of task, learned from past sessions and runs (or, before any taught one, compiled from the org's documents), named with where it came from. If the memory has some, it is added to Claude's context first, fitted to its share of the context (`max_chars`), with an instruction to follow it unless the evidence contradicts it. The hook calls it every time, so it doesn't depend on Claude choosing to call a tool. Routing takes one small model call on the server, usually 1 to 3 seconds. The `memstore-advice` skill tells Claude how to ask again when the task changes.
- **Recalled at the start.** When a session starts, the facts the memory holds about the repo are added to Claude's context. The first prompt also adds the facts that best match it, after any advice.
- **Ended with its trace.** When the session ends, the hook ends the memstore session (`end_session`) with its trace and outcome (Claude's last answer). The trace lists each prompt, each answer (shortened) and each tool call with its arguments (shortened) and the first 200 characters of its result. The server judges whether the advice served in it was applied and helped, and a rated session teaches advice like a recorded run. Claude Code gives SessionEnd hooks 1.5 seconds, so the hook hands this to a copy of itself that runs on (failures go to `log-session-end` in the hooks' directory).
- **Rated with `/memstore:outcome`.** `/memstore:outcome good it fixed the flaky test` or `/memstore:outcome bad wrong file` rewards the session with +1 or -1, and your words become the reason. Rated sessions teach the memory the most, because they show which steps got the right outcome.
- **Remembered as you go.** A session is also remembered as a note before it compacts, every five prompts, and when it ends. The note is condensed to what was asked, what Claude said and the files it changed, without tool output or thinking. With goal-blind extraction on (`MEMSTORE_EXTRACT_GOAL_BLIND=1`), the server turns it into facts. A session no schema `extract` section names extracts nothing by memstore's default. A session remembered again as it grows adds only what is new.
- **Starter memory.** When a session starts, the repo's checked-in `CLAUDE.md`, `AGENTS.md`, `GEMINI.md` and rules
  (`.claude/rules`, `.cursor/rules`) are imported into the team's memory, and your Claude Code memory files for
  the repo into your own memory, which only you read. A file is sent again only when it changed. The server turns
  them into facts even where nothing else is extracted, so the team's first sessions already recall something.
- **Commands.** `/memstore:outcome good|bad [why]` rates the session, `/memstore:remember <text>` remembers a note, `/memstore:search <words>` searches the memory, `/memstore:forget <episode id or words>` forgets something you remembered, and `/memstore:status` (`memstore doctor` in a terminal) says whether the memory works here: where it is and whether it's up, who you're calling as and until when, the org, what the memory runs there (extraction, advice learning and its evidence bar), and how the last hook went, with any warning it had.
- **Tools.** The memstore MCP server's tools are available to Claude: by default `start_session`, `get_advice`, `end_session`, `search_memory`, `get_episode` and `remember_memory`, and the rest with `MEMSTORE_MCP_TOOLS=all` on the server.

Words that look like secrets are redacted from everything the hooks send: notes, session traces, prompts and outcomes. That covers known key prefixes, JWTs, long random-looking strings, and the value of `password=`, `token:` and the like, including inside JSON and YAML.

## Install

You need the `memstore` binary on your `PATH`: the hooks run `memstore hook <event>`, and the plugin's MCP server is `memstore mcp` (stdio). Install it from the releases (macOS or Linux, arm64 or x86_64; the repository is private, so through the GitHub CLI signed in as someone who can read it), sign in to your team's server once, then install the plugin:

```bash
gh api -H 'Accept: application/vnd.github.raw' repos/A79-ai/ampup-memory/contents/install.sh | sh   # to ~/.local/bin
memstore join https://memstore.example.com --org acme    # a browser sign-in; the CLI keeps and renews it
memstore doctor                                          # checks it all
```

```text
/plugin marketplace add A79-ai/ampup-memory
/plugin install memstore@memstore
```

Or `memstore setup <server> --org <org>` does both (and sets up the other coding agents found). That is all: the hooks and the MCP server find the server, org and team in the CLI's context (`memstore use` switches it), sign in as you, and renew the token before it expires. `memstore doctor` (or `/memstore:status`) checks it all.

On a laptop with no team server, run one with goal-blind extraction on (Claude Haiku 5.5 on OpenRouter, the default model); with no context, the plugin uses it:

```bash
MEMSTORE_EXTRACT_GOAL_BLIND=1 OPENROUTER_API_KEY=... memstore serve --local
```

| Variable | Default | What it does |
|---|---|---|
| `MEMSTORE_URL` | the CLI context's server, else `http://127.0.0.1:8080` | Where the memory is. |
| `MEMSTORE_TOKEN` | the CLI's sign-in to that server | A bearer token to send to `MEMSTORE_URL` instead (an API key, for CI); ignored without `MEMSTORE_URL`. |
| `MEMSTORE_SCOPE` | the team's | `mine` keeps sessions, notes and recall in your own memory, which only you can read. |
| `MEMSTORE_CAPTURE` | on | Set it to `off` to stop sessions being remembered, and to end them without their trace. Advice and recall still work. |
| `MEMSTORE_RECALL` | first prompt | `every` recalls facts on every prompt. Advice comes on the first prompt only. |

## Notes

- **Who can read what.** A session's trace is readable by the person whose session it was alone, never by teammates. Advice learning reads every rewarded session and run in the scope, and only an org's admins start it or turn it on. A remembered session note is readable by everyone who reads the scope, as with `remember_memory`. On `serve --local` that is just you.
- **A session is a person's.** With token auth, sessions are kept under your own token. A service key can't keep sessions, so with one the server refuses them and the hook says so on stderr. The session is still remembered if the key may write.
- **Finding the session to rate.** `/memstore:outcome` gets the session id from Claude Code. Run by hand in a terminal (`memstore hook outcome good "why"`), it rates the session the hooks opened last. The hooks keep each session's memstore id in an owner-only directory under your temp directory.
- **The transcript format can change.** The session's trace and its note come from Claude Code's transcript file, whose format is internal and can change between releases. Lines the hook can't read are skipped, so a change loses detail rather than breaking the session.
- **Hosts without hooks.** Other MCP clients (Claude Desktop, Cursor and others) can use the same server without the hooks: run `memstore mcp` (signed in as the CLI is) where the host starts a command, or point it at `<server>/mcp`. The [`memstore-advice`](skills/memstore-advice/SKILL.md) skill describes the loop for them: `start_session` first, `get_advice` when a task starts, `end_session` with a condensed transcript and the outcome at the end. Add it as a skill where the host takes skills, or put it in the agent's instructions.
- **Codex, Gemini CLI, Cursor and Copilot.** `memstore hooks install --harness <name>` registers the same hooks. Codex and Gemini get the advice at the first prompt; Cursor and Copilot can't add context at a prompt, so they get no advice. All four end their session with its trace when it ends. Their traces hold what was said, without tool calls, because those transcripts are read for text only. You can rate the last session from a terminal with `memstore hook outcome good|bad [why]`.
