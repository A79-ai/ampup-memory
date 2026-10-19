# memstore for Claude Code

This plugin connects Claude Code to memstore. Sessions are remembered as they go, and what the memory knows comes back into new sessions:

- **Remembered as you go.** A session is remembered before it compacts, every five prompts, and when it ends. It is condensed to what was asked, what Claude said and the files it changed. Tool output and thinking are left out, and words that look like secrets are redacted. With goal-blind extraction on (`MEMSTORE_EXTRACT_GOAL_BLIND=1`), the server turns it into facts; a session is read by no goal, so memstore's default extracts nothing from it. A session remembered again as it grows adds only what is new.
- **Recalled at the start.** When a session starts, the facts the memory holds about the repo are added to Claude's context. The first prompt adds the facts that best match it.
- **Advice, and whether it helped.** Each Claude Code session is a memstore session. It opens when the session starts, the first prompt gets any advice the memory learned for that kind of task, and when the session ends, its transcript closes it so the server can judge whether the advice was applied and helped. The `memstore-advice` skill tells Claude how to ask for advice again when the task changes. A compaction doesn't end the session.
- **Commands.** `/memstore:remember <text>` remembers a note, `/memstore:search <words>` searches the memory, `/memstore:forget <episode id or words>` forgets something you remembered, and `/memstore:status` says where the memory is and whether sessions are being remembered.
- **Tools.** The memstore MCP server's tools are available to Claude: `search_memory`, `get_episode`, `query_memory`, `remember_memory` and `forget_memory`.

## Install

You need the `memstore` binary on your `PATH`, because the hooks run `memstore hook <event>`. You also need a memstore server. On a laptop, run one with goal-blind extraction on (Claude Haiku 5.5 on OpenRouter, the default model):

```bash
MEMSTORE_EXTRACT_GOAL_BLIND=1 OPENROUTER_API_KEY=... memstore serve --local
```

Then add this repository's marketplace and install the plugin from it:

```text
/plugin marketplace add A79-ai/ampup-memory
/plugin install memstore@memstore
```

To use a team server instead, set `MEMSTORE_URL`, and set `MEMSTORE_TOKEN` to your API key, in the environment Claude Code starts in.

| Variable | Default | What it does |
|---|---|---|
| `MEMSTORE_URL` | `http://127.0.0.1:8080` | Where the memory is. |
| `MEMSTORE_TOKEN` | none | A bearer token for a server with token auth. |
| `MEMSTORE_SCOPE` | the team's | `mine` keeps sessions, notes and recall in your own memory, which only you can read. |
| `MEMSTORE_CAPTURE` | on | Set it to `off` to stop sessions being remembered. Recall still works. |

## Notes

- **Who can read a session.** A remembered session is readable by everyone who reads the scope, as with `remember_memory`. On `serve --local` that is just you.
- **Hooks never block.** A hook never gets in a session's way. If the memory is down, it says so on stderr and adds nothing.
- **Session end is best-effort.** Claude Code gives all session-end hooks 1.5 seconds together, so that capture can be cut off. The pre-compact and every-five-prompts captures are the ones to rely on.
- **The transcript format can change.** The session text comes from Claude Code's transcript file, whose format is internal and can change between releases. Lines the hook can't read are skipped, so a change loses detail rather than breaking the session.
- **Other clients.** Cursor, Codex and other MCP clients use the same server without the hooks: point them at `$MEMSTORE_URL/mcp`.
