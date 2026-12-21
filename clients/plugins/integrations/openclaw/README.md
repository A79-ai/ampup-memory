# AmpUp Memory for OpenClaw

`ampup-memory-openclaw` is an OpenClaw plugin that makes AmpUp Memory OpenClaw's memory: it claims the memory slot
(`plugins.slots.memory`) and runs each conversation as an AmpUp Memory session, the way the AmpUp Memory hooks do
in coding agents. What you tell OpenClaw is there in your other agents, and what you told them is there in OpenClaw.

| OpenClaw | The plugin | What it does |
|---|---|---|
| `before_prompt_build`, a conversation's first turn | `start_session` | opens the session with what you asked; what you asked to be remembered, what your team shares and any advice go before the prompt |
| `before_prompt_build`, each turn after | `get_advice` (where the server offers it) | advice for what you asked now |
| `before_prompt_build`, every turn | `search_memory` | the facts the memory holds for the message, with their sources |
| `agent_end` | `remember_memory` | the turn joins the session's transcript; every 5 prompts the session so far is kept as your own note |
| `session_end` (reset, `/new`, idle, deleted, the gateway stopping) | `remember_memory`, `end_session` | keeps what wasn't kept yet and ends the session with its transcript; a compaction keeps the session so far and goes on |
| tools | `search_memory`, `remember_memory` | the model reads the memory before guessing, and keeps a preference, correction or decision in the turn you state it |

What it adds to a prompt is at most 12,000 characters, wrapped in `<ampup-memory-context>`, and never captured back
as your words. A memory that is down or slow never holds a turn up: each lookup has a few seconds, and one that
fails adds nothing.

Only your own conversations reach the memory. OpenClaw gives a turn's memory audience only to memory plugins with a
native search runtime, which this one doesn't register yet, so the plugin decides from what the turn says about
itself: your CLI and dashboard turns go in; turns from a messaging channel (Telegram, Discord, …, which may be
anyone's), incognito sessions, cron and heartbeat runs, and input from another session or the system stay out.
`audience: "all"` lets messaging channels in too: set it when the channels reaching this OpenClaw are yours alone.

## Where the memory is

As the AmpUp Memory client finds it:

1. `AMPUP_MEMORY_URL` (with `AMPUP_MEMORY_TOKEN`, `AMPUP_MEMORY_ORG`, `AMPUP_MEMORY_TEAM`), else the plugin config's
   `url` (and `org`).
2. Personal mode (`AMPUP_MEMORY_PERSONAL=1`, or `~/.ampup-memory/personal.json`; `AMPUP_MEMORY_PERSONAL=0` turns it
   off): the server on this machine, at `AMPUP_MEMORY_LOCAL_PORT`, else `personal.json`'s `port`, else 8080.
3. Your sign-in (`ampup-memory-client join <server> --org <org>`): through the client, `ampup-memory-client mcp`,
   which signs each call in. The client is `AMPUP_MEMORY_CLIENT`, else `~/.local/bin/ampup-memory-client`
   (`AMPUP_MEMORY_INSTALL_DIR`), else the PATH's.
4. Neither: the local server at 8080.

The gateway reads these from its own environment (`~/.openclaw/.env` works for a gateway run as a service).

## Install

Needs OpenClaw 2026.11.13 or later. The package isn't on npm yet (see Publishing), so it is installed from a clone:

```sh
git clone https://github.com/A79-ai/ampup-memory && cd ampup-memory/clients/plugins/integrations/openclaw
npm install && npm pack
openclaw plugins install npm-pack:./ampup-memory-openclaw-0.1.0.tgz --accept-capabilities
openclaw config set plugins.entries.ampup-memory.hooks.allowConversationAccess true
```

Installing it selects it for the memory slot. OpenClaw lets an installed plugin read conversations only with
`allowConversationAccess`; without it the tools work and nothing happens before or after a turn. Then restart the
gateway (`openclaw gateway restart`) or let it reload, and check:

```sh
openclaw plugins inspect ampup-memory --runtime --json   # typedHooks: before_prompt_build, agent_end, session_end
```

Once it is published, `openclaw plugins install npm:ampup-memory-openclaw --accept-capabilities` replaces the clone
and the pack.

Config (`plugins.entries.ampup-memory.config`): `url`, `org`, `audience` (`owner` or `all`), `recall: false` (no
session or lookups before turns), `capture: false` (nothing kept from conversations; the tools still work).

## Publishing

Not published yet. To publish: bump `version` here, then `npm publish` from this directory (`prepack` builds `dist/`
with `tsc`; the package holds `dist/`, `openclaw.plugin.json` and this README). For OpenClaw's own catalog, the same
package goes to ClawHub with `clawhub package publish`.

## Verified

OpenClaw 2026.11.13 (Node 24), with `google/gemini-3.5-flash-lite`, against `ampup-memory serve --local`:

- A fact remembered through `ampup-memory-client mcp` by another client was recalled in an OpenClaw chat, with its
  source pointer, in personal mode (`AMPUP_MEMORY_PERSONAL=1`, `AMPUP_MEMORY_LOCAL_PORT`) and through the client's
  bridge.
- A three-turn gateway conversation opened one session; the model kept a stated preference with `remember_memory`;
  stopping the gateway (and `/reset`) ended the session with all three turns in its transcript, and its note filed
  under the session's `openclaw` folder. The next conversation honoured the preference from `start_session`.
- `openclaw agent exec` (one turn, no gateway) fires neither `session_end` nor the plugin's service stop, so its
  session isn't ended by the plugin: the server ends it once idle, and only what the model remembered is kept.
