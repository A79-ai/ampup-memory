# AmpUp Memory for Zapier

A Zapier Platform CLI integration (`zapier-platform-core` 19): a Zap saves what it learns and a later Zap recalls
it, against the hosted AmpUp Memory or a personal server.

| Zapier | Key | Calls | Returns |
|---|---|---|---|
| Trigger: New Memory | `new_memory` | `POST /query` (`find: passages`, newest first) | one item a note, `{id, text, source, occurred_at}`; Zapier fires once for each new `id` |
| Action: Remember | `remember` | `POST /remember` | `{episode_id, scope, readers}` |
| Action: Get Advice | `get_advice` | `POST /advice` | `{situation, advice}`; a server with no model refuses with a message saying so |
| Search: Search Memory | `search` | `POST /search` | the matching notes and other source text first (what the query names leading), then the facts linked to them (less the weak matches), each `{id, kind, text, source, occurred_at}` |

New Memory polls the newest 50 notes remembered through the API, agents and Zaps (sources `mcp:…`), leaving out the
records the memory keeps of ended sessions. With **All Sources** on, it also fires for what connectors and imports
add.

## Connection

- **Server URL**: `https://memory-api.ampup.ai` for the hosted service, or your personal server's public URL. Zaps
  run in Zapier's cloud, so a server reachable only on your own machine (127.0.0.1) can't be used.
- **API Key**: a key for the server (`msk_…`).
- **Org**, **Team** (optional): which org's (and team's) memory, when the key reaches more than one.

The key, org and team are sent only when set. Connecting checks them with `GET /me`; the connection is labelled
with the user and org it answers.

## Try it locally

```sh
cd clients/plugins/integrations/zapier
npm install
npm run validate
printf 'authData_server_url=http://127.0.0.1:8080\nauthData_api_key=\n' > .env   # a local server, no key
npx -p zapier-platform-cli@19.3.0 zapier-platform invoke auth test
npx -p zapier-platform-cli@19.3.0 zapier-platform invoke create remember -i '{"text": "The vendor checklist is ops/vendors.md."}'
npx -p zapier-platform-cli@19.3.0 zapier-platform invoke trigger new_memory
npx -p zapier-platform-cli@19.3.0 zapier-platform invoke search search -i '{"query": "vendor checklist"}'
```

`invoke` runs each step here, against the server in `.env`, with no Zapier account.

## Publishing

Not registered with Zapier yet; that needs AmpUp's Zapier account. To publish: `zapier-platform login`,
`zapier-platform register "AmpUp Memory"` (writes `.zapierapprc`), `zapier-platform push`, then add a 256×256 PNG
logo and submit the integration for Zapier's public review in the developer platform.
