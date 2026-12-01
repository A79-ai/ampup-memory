# AmpUp Memory for n8n

`n8n-nodes-ampup-memory` is an n8n community node package: one node, **AmpUp Memory**, that lets a workflow save
what it learns and lets a later run recall it, against any AmpUp Memory server.

| Operation | Calls | Output |
|---|---|---|
| Remember | `POST /remember` | `{episode_id, scope, readers}` |
| Search | `POST /search` and `POST /query` (`find: passages`) | `{query, facts, passages}`: facts a model extracted (less the weak matches), and the source text that matches (searchable from the moment a note is saved, model or not) |
| Get Advice | `POST /advice` | `{situation, advice}`; a server with no model refuses with a message saying so |
| Start Session | `POST /sessions` | `{session_id, situation, advice}` |
| End Session | `POST /sessions/end` | `{ended, served, session_id}` |

The node is `usableAsTool`, so n8n also offers **AmpUp Memory Tool**: connect it to an AI Agent's Tool input and
the agent can remember, search and ask for advice on its own (use `{{ $fromAI('query') }}`-style expressions for the
fields the agent fills).

There is no chat-memory sub-node (the AI Agent's Memory input). The interface community nodes get for one
(`ChatMemory` in `@n8n/ai-node-sdk`) loads a conversation's history before the turn, without the turn's input, and
saves each turn as it comes: a transcript store. AmpUp Memory is searched by
what the task needs, so it fits the agent as a tool instead.

## Credentials

**AmpUp Memory API**:

- **Server URL**: `http://127.0.0.1:8080` for `ampup-memory serve --local` on the same machine as n8n, your personal
  server's URL, or `https://memory-api.ampup.ai` for the hosted service.
- **API Key**: a key for the server (`msk_…`). Leave it empty for a server on this machine, which takes no
  credentials.
- **Org**, **Team** (optional): which org's (and team's) memory, when the key reaches more than one.

The key, org and team are sent only when set. Saving the credential checks it with `GET /me`.

## Install

In n8n: **Settings → Community nodes → Install**, package `n8n-nodes-ampup-memory` (once it is published; see below).

From this directory, for a self-hosted n8n:

```sh
npm install
npm run build
npm pack                                   # n8n-nodes-ampup-memory-0.1.0.tgz
mkdir -p ~/.n8n/custom && cd ~/.n8n/custom
npm install /path/to/n8n-nodes-ampup-memory-0.1.0.tgz
```

n8n loads packages in `~/.n8n/custom/node_modules` (or `N8N_CUSTOM_EXTENSIONS`) at start; loaded this way the node's
type is `CUSTOM.ampUpMemory`, installed from npm it is `n8n-nodes-ampup-memory.ampUpMemory`. `npm run dev` runs n8n
with the node linked and rebuilt on change.

## Example: remember in one run, recall in the next

1. Workflow A: a trigger, then **AmpUp Memory → Remember** with *Text* `The quarterly invoice export runs with
   ./export.sh on the first Monday.`
2. Workflow B, any time later: **AmpUp Memory → Search** with *Query* `invoice export`. The note comes back in
   `passages`.
3. For a task the memory should learn from: **Start Session** with the task, **Get Advice** with
   `{{ $('Start Session').item.json.session_id }}`, do the work, then **End Session** with the outcome and a reward.

## Compatibility

Built with `@n8n/node-cli` 0.58.9 and checked against n8n 2.49.9 (Node.js 24): the node, its tool variant, every
operation, and an AI Agent (Gemini chat model) calling the tool.

## Publishing

Not published yet. n8n takes community nodes published to npm from GitHub Actions with npm provenance (since May
2026), so it would publish from a workflow (trusted publishing over OIDC, `npm publish --provenance` after
`npm run build`; `prepublishOnly` runs `n8n-node prerelease`), then go to n8n's Creator Portal for verification.
Two things `n8n-node lint` still flags must be decided first: n8n's verified nodes must be MIT-licensed (this
package is Apache-2.0, as the repository is), and `package.json` needs an author email.
