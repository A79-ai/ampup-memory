# AmpUp Memory guide

| Page | Read it for |
|---|---|
| [quickstart.md](quickstart.md) | Build, run on a laptop, a first note, search, session and advice. |
| [concepts.md](concepts.md) | Scopes, episodes, facts, commits and branches, sessions, advice, what runs in the background. |
| [advice.md](advice.md) | The learning loop in full: sessions, runs, rewards, judging, notes, the evidence gate, compiled procedures. |
| [coding-agents.md](coding-agents.md) | The Claude Code plugin and hooks; Codex, Gemini CLI, Cursor, Copilot. |
| [Dify](../../clients/plugins/integrations/dify/README.md), [Zapier](../../clients/plugins/integrations/zapier/README.md) | Workflows that remember, search and get advice: a Dify tool plugin and a Zapier app. |
| [mcp.md](mcp.md) | The MCP tools, what each answers, what the server keeps from users' words, and MCP gateways (IBM ContextForge, Composio). |
| [Voice agents](../../clients/sdk/python/README.md#voice-agents) | Pipecat, LiveKit Agents and Vapi: each call a memory session. |
| [http-api.md](http-api.md) | Every HTTP route, with bodies and answers. |
| [schemas-and-queries.md](schemas-and-queries.md) | Schemas, extraction, typed queries, passages, ranking, summaries, dreaming, indexes, embeddings. |
| [cli.md](cli.md) | The `ampup-memory` and `ampup-memory-client` commands. |
| [obsidian.md](obsidian.md) | Exporting the memory as an Obsidian vault: a note per entity, its facts and their sources, linked. |
| [personal.md](personal.md) | Personal mode: your memory on your own machine, from all your devices and apps (`ampup-memory personal`, the front, backups). |
| [self-hosting.md](self-hosting.md) | Catalogs (local, Iceberg REST, BigLake, Snowflake, Databricks), storage, running several servers, maintenance, backup, metrics. |
| [customer-hosted-admin.md](customer-hosted-admin.md) | An engine in your own cloud: the org, your identity provider, teams, group mapping, members and lock-outs, all from the CLI; your people's sign-in. |
| [models.md](models.md) | Choosing the model memory learns with: Ollama, a key (Gemini, OpenRouter, OpenAI, Anthropic), or the Claude Code or Codex you are signed in to. |
| [configuration.md](configuration.md) | Environment variables. |
| [security-model.md](security-model.md) | Identity, ACLs, orgs and teams, API keys, audit, deletion, retention. |

The command is `ampup-memory` throughout (`memstore` before the rename, which still works as a link to it), and the
settings are `AMPUP_MEMORY_*` (each still read under its old `MEMSTORE_*` name when the new one isn't set).
