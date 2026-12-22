# AmpUp Memory for Dify

A Dify tool plugin (Python, `dify_plugin`): a workflow or agent saves what it learns and a later run recalls it,
against any AmpUp Memory server.

| Tool | Calls | Returns |
|---|---|---|
| Remember | `POST /remember` | text, and `{episode_id, scope, readers}` as JSON |
| Search | `POST /search` | the matches as text, and `{query, facts, passages}` as JSON: the source text that matches, what the query names first (notes, pull requests, tickets, threads, sessions, searchable from the moment they are saved, model or not), and the facts linked to it (less the weak matches) |
| Get advice | `POST /advice` | the advice as text, and `{situation, advice}`; a server with no model refuses with a message saying so |
| Start session | `POST /sessions` | the `session_id` variable, any opening advice as text, and the answer as JSON |
| End session | `POST /sessions/end` | `{ended, served, session_id}` |

Every tool has an LLM description, so an Agent node or agent app can call them itself.

## Credentials

- **Server URL**: `http://127.0.0.1:8080` for `ampup-memory serve --local` on the machine Dify's plugin daemon runs
  on, your personal server's URL, or `https://memory-api.ampup.ai` for the hosted service. A Dify in Docker reaches
  the host's server at `http://host.docker.internal:8080`, which needs the server listening beyond 127.0.0.1.
- **API key**: a key for the server (`msk_…`). Leave it empty for a server on this machine, which takes no
  credentials.
- **Org**, **Team** (optional): which org's (and team's) memory, when the key reaches more than one.

The key, org and team are sent only when set. Saving the credentials checks them with `GET /me`.

## Build and install

With Dify's plugin CLI (`dify` from the `dify-plugin-daemon` releases):

```sh
dify plugin package clients/plugins/integrations/dify -o ampup_memory.difypkg
```

In Dify: **Plugins → Install plugin → Local package file**, then pick the `.difypkg`. A self-hosted Dify installs an
unsigned package only with signature verification off (`FORCE_VERIFYING_SIGNATURE=false`) until it is published.

`dify plugin run ampup_memory.difypkg` runs the plugin on its own, taking requests on stdin, which is how it was
checked: credentials validated (and refused for a server that isn't there), a note remembered in one run and found
by Search in the next, a session started, advice asked (a 503 with its reason on a server with no model, an answer
on one with a model) and the session ended.

## Publishing

Not published yet. To publish to the Dify Marketplace: package it, then open a pull request adding the
`.difypkg` to `langgenius/dify-plugins` under the author's directory; the marketplace reviews it there, including
`PRIVACY.md`.
