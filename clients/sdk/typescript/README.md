# ampup-memory

Long-term memory for AI agents and apps: the TypeScript client for an
[AmpUp Memory](https://github.com/A79-ai/ampup-memory) server. Write what your team knows, search it, and get advice
that improves as sessions are rewarded. One class, no codegen, and no runtime dependencies (global `fetch`, Node 20+).

```sh
npm install ampup-memory
```

## Quickstart

```ts
import { AmpUpMemory, micros } from "ampup-memory";

const mem = await AmpUpMemory.fromProfile(); // the CLI's current context; or AmpUpMemory.fromProfile("work")
// const mem = new AmpUpMemory("https://memory.example.com", "msk_...", { org: "acme" }); // an API key: yours (apikey create --personal) or a service's
// const mem = new AmpUpMemory("http://127.0.0.1:8080", null); // a local `ampup-memory serve --local`

const ep = await mem.remember("note:acme", "The Acme renewal is owned by Priya.");
console.log(await mem.episode(ep.episode_id));
const found = await mem.search("who owns the Acme renewal", 5);
console.log(found.named, found.passages); // what the query names, and the source text that matches
console.log(found.hits); // facts reached from them: extracted by the server's model, so none without one
console.log((await mem.query({ find: "passages", text: "Acme renewal" })).results);
await mem.ingest([{ source: "email:1", body: "...", occurred_at: micros(new Date()), acl: ["group:sales"] }]);
```

## Reading every result

Use `search` for the best matches to a question. Use `query` when you need everything: it answers a page at a time,
with at most `limit` rows and a `cursor` for the next page. Pass the `cursor` back until there is none.

```ts
const q = { find: "passages", text: "deploy owner", limit: 100 };
let cursor: string | undefined;
do {
  const page = await mem.query(cursor ? { ...q, cursor } : q);
  for (const row of page.results) console.log(row);
  cursor = page.cursor;
} while (cursor);
```

`{"find": "facts", "limit": 100}` reads every fact the same way. With a `text`, a `facts` query returns only its best
`limit` facts and no cursor, so leave `text` out to read them all. `limit` is at most 500.

## The learning loop

A session per task: advice as it goes, and how it went at the end. Advice is learned from sessions that ended with
a reward, and served to the next session of that kind of task.

```ts
const run = await mem.session({ task: "Handle a refund request for order 8841", harness: "support-bot" });
console.log(run.opening.advice); // what the memory has learned for this kind of task, or null
console.log((await run.advice({ question: "Issue the $620 refund", moment: "next" })).advice); // next, fork, stuck, done
await run.end({ outcome: "refund issued after sign-off", reward: 1 }); // -1 (failed) to 1 (succeeded)
// graded: true when the reward is your program's own check of the run (a test, a task's grader), not the agent's word
// await mem.endSession(sessionId, { outcome: "done" }); // or end one by its id, from another process or a fresh client

await mem.reward(run.id, -1, "the customer disputed it"); // or reward it later, once you know
```

Advice needs a server with a routing model: a hosted one, or `serve --local` with a model key (outside a session,
`advice()` throws a 503 without one). A `harness` ending in `:sdk` marks a session a program's: advice isn't
learned from it.

`fromProfile()` uses the context and sign-in that `ampup-memory-client join <server> --org <org>` saved, in
`AMPUP_MEMORY_CONFIG_DIR` (default `~/.ampup-memory`). It picks the context from its argument, then
`AMPUP_MEMORY_CONTEXT`, then the current one, and renews an expiring sign-in with the saved refresh token, writing
it back where the CLI reads it.

## Agent frameworks

An adapter makes each conversation of an agent built on a framework a memory session, as the AmpUp Memory plugin's
hooks do for a coding agent: the session starts with the user's first message, what the user and their team asked to
be remembered and advice for the message reach the model before it answers (every message asks for advice), the
model gets `search_memory` and `remember_memory` as tools (kept as the server's own `remember_memory` keeps a note:
the user's own until at least three people have said the same, where the server knows who is asking), and `end()`
ends the session with a transcript of at most 300 words. Make one adapter object per conversation. A memory that is
down never stops the agent: the turn goes on without it, with a warning.

Each adapter finds the memory with `AmpUpMemory.connect()`, or takes `{ memory }`:

1. `AMPUP_MEMORY_URL`, with `AMPUP_MEMORY_TOKEN` (sent only with it), `AMPUP_MEMORY_ORG` and `AMPUP_MEMORY_TEAM`;
2. else, in personal mode (`personal.json` in `~/.ampup-memory`, or `AMPUP_MEMORY_PERSONAL=1`; `=0` turns it off),
   the server on this machine: `http://127.0.0.1:${AMPUP_MEMORY_LOCAL_PORT}`, else personal.json's `port`, else 8080,
   with `AMPUP_MEMORY_TOKEN` as its key where it is set (an engine's keyed port, `serve --local --keyed-port`, takes
   only a key the local server made: point `AMPUP_MEMORY_LOCAL_PORT` at it);
3. else the CLI's current context, as `fromProfile()`.

The frameworks are optional peer dependencies: install the one you use.

### Vercel AI SDK (`ai` 7)

```ts
import { generateText, stepCountIs, wrapLanguageModel } from "ai";
import { AiSdkMemory } from "ampup-memory/integrations/ai-sdk";

const memory = new AiSdkMemory();
const model = wrapLanguageModel({ model: yourModel, middleware: memory.middleware });
await generateText({ model, tools: { ...memory.tools }, stopWhen: stepCountIs(5), messages });
await memory.end({ outcome: "answered" });
```

The middleware adds the guide and what memory has to each call's system text and keeps the answer, generated or
streamed (`streamText` works the same way).

### Claude Agent SDK

```ts
import { query } from "@anthropic-ai/claude-agent-sdk";
import { ClaudeAgentMemory } from "ampup-memory/integrations/claude-agent-sdk";

const memory = new ClaudeAgentMemory();
for await (const m of query({ prompt: "...", options: memory.options({ model: "haiku" }) })) { /* ... */ }
await memory.end();
```

`options(base)` adds the adapter's `hooks` (`UserPromptSubmit` hands the model what memory has, `Stop` keeps the
answer), its in-process MCP server and `allowedTools` to `base`. Needs `zod`.

### OpenAI Agents SDK

```ts
import { Agent, run } from "@openai/agents";
import { OpenAIAgentsMemory } from "ampup-memory/integrations/openai-agents";

const memory = new OpenAIAgentsMemory();
const agent = memory.attach(new Agent({ name: "Assistant", instructions: "...", tools: [...memory.tools] }));
const result = await run(agent, "...", memory.runOptions());
await memory.end();
```

`runOptions()` is a `callModelInputFilter` that appends the guide and what memory has to the call's instructions;
`attach(agent)` keeps the agent's final output for the transcript.

### Mastra

```ts
import { Agent } from "@mastra/core/agent";
import { MastraAgentMemory } from "ampup-memory/integrations/mastra";

const memory = new MastraAgentMemory();
const agent = new Agent({
  id: "assistant", name: "Assistant", instructions: "...", model,
  tools: { ...memory.tools },
  inputProcessors: [memory.processor],
  outputProcessors: [memory.processor],
});
await agent.generate("...");
await memory.end();
```

`processor` is a Mastra processor: its input step adds the guide and what memory has as a system message, its
output step keeps the run's text. It works beside Mastra's own `Memory` (threads, working memory). An agent made
once for many conversations takes the processors per call instead,
`agent.generate(messages, { inputProcessors: [memory.processor], outputProcessors: [memory.processor] })`, which
replace the agent's own for that call. Needs `zod`.

## Tracing an agent

Take `query` from here instead of the Claude Agent SDK, and every run of the agent is traced:

```ts
import { instrument } from "ampup-memory/tracing";

const { query, flush } = instrument({ readers: "group:eng" });
for await (const m of query({ prompt: "What does A-1 cost?" })) { /* as before */ }
```

Each run goes out over OTLP/HTTP as [OpenInference](https://github.com/Arize-ai/openinference) spans: the run with its
`session.id`, prompt, answer, tokens, turns and cost; each model call with what came to it, what it said, its tokens
and its time to first token; each tool call under the model call that asked for it; each sub-agent under the tool
call that started it; and each hook callback the app gave. A streaming-input `query()` sends a trace per result. Any
OTLP backend takes them. An AmpUp Memory server takes them at `<server>/v1/traces` with an ingest key, and groups each
session's traces into one conversation its readers can search; `readers` names them (a server refuses a batch that
names none, unless its ingest key does).

Where the spans go is the standard environment, or `endpoint` and `token` (the environment's headers are sent to its
own endpoint only):

```sh
export OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=https://memory.example.com/v1/traces
export OTEL_EXPORTER_OTLP_TRACES_HEADERS="Authorization=Bearer msk_..."
export OTEL_SERVICE_NAME=support-agent
```

- A program that ends by itself sends its last traces first. One that calls `process.exit()`, or a serverless handler
  about to return, awaits `flush()`.
- An app with its own OpenTelemetry passes `{ tracerProvider }`: spans go through it, under the span the run was
  started in. Nothing else needs OpenTelemetry installed.
- An app with its own `query` (one a library wrapped) traces that: `instrument().wrap(query)`.
- Set `OPENINFERENCE_HIDE_INPUTS=true` and `OPENINFERENCE_HIDE_OUTPUTS=true` to keep message text out of the spans. What
  another backend was sent stays there: no forget, purge or org delete in AmpUp Memory reaches it. Delete it in that
  backend, or have it expire there.

Tokens and messages come from the transcripts Claude Code writes on the machine it runs on. A run that keeps none
(`persistSession: false`) is traced from the messages it gave the app, with tokens it doesn't say call by call in one
span of their own, so the run's totals are still right. Tracing never stops the agent: what goes wrong is a warning.

## Serving many tenants (platforms)

A platform (an app that serves many customers of its own) uses one platform key for all of them. Each request names
the tenant, by the platform's own id for that customer, and, optionally, the user acting in it. Memory creates a
tenant the first time a request names it and enrolls a user the same way; each tenant's memory, and what it learns,
stays inside it.

```ts
const platform = new AmpUpMemory("https://memory.example.com", "msk_..."); // the platform key, on your server only

// Per request: a copy for that tenant and user.
const mem = platform.forTenant("acme", { name: "Acme Corp" }).forUser("u_42", { email: "pat@example.com", name: "Pat Lee" });
const run = await mem.session({ task: "Draft the renewal email", harness: "renewal-writer" });
await mem.ingest([{ source: "crm:note:9", body: "...", occurred_at: micros(new Date()), acl: ["user:u_42"] }]);

await platform.tenants.ensure("acme", { name: "Acme Corp" }); // {tenant, org, created}
await platform.tenants.list({ limit: 100 }); // the platform's tenants and their usage
await platform.tenants.forgetUser("acme", "u_42"); // a user leaves
await platform.tenants.delete("acme"); // purge the tenant; {purging: true} until it is done
```

Or pass `tenant`, `tenantName`, `user`, `userEmail` and `userName` to the constructor. Tenant and user ids are the
platform's own: 1 to 128 printable ASCII characters, case-sensitive. Email and name are stored on the user and kept
up to date, never their identity. Names and emails can be any text: the client sends them percent-encoded (UTF-8). A
tenant's name only labels it when it is created. Without a user, a request is the tenant's own: it can ingest and
read what the whole tenant shares, but sessions, advice, `remember` and `forget` need a user. ACLs on what the
platform writes name its users as `user:<user id>` and the whole tenant as `group:all`.

Name each of your agents' sessions with its own `harness`, never one ending in `:sdk`: advice isn't learned from
those.

## Methods

| Method | Route | Returns |
|---|---|---|
| `new AmpUpMemory(server, token, {org, team, tenant, tenantName, user, userEmail, userName, timeoutMs})` | | `token` may be `null` for a local server |
| `AmpUpMemory.fromProfile(context?)` | | a client for a CLI context |
| `AmpUpMemory.connect()` | | the memory this machine's agents use (see [Agent frameworks](#agent-frameworks)) |
| `forTenant(tenant, {name})` | | a copy for another tenant, as the tenant itself |
| `forUser(user, {email, name})` | | a copy for another user of the same tenant |
| `me()` | `GET /me` | who you are: user, groups, scope, memberships |
| `ingest(episodes)` | `POST /ingest` | every episode id; sent in batches of 500; needs an ingest or admin key |
| `remember(source, body, {acl, document})` | `POST /remember` | `{episode_id, scope, readers}`, or `{queued, message}` |
| `forget(episodeId)` | `POST /forget` | the forgotten id |
| `search(query, k = 10)` | `POST /search` | `{named, passages, hits, cursor, ...}`: what the query names and the source text that matches, then facts reached from them |
| `query(q)` | `POST /query` | a query-language result (`find`: entities, facts, count, changes, passages, schema, metrics); `q` takes `limit` and `cursor`, see [Reading every result](#reading-every-result) |
| `episode(episodeId)` | `POST /episode` | the episode's text, or `null` |
| `session({task, harness})` | `POST /sessions` | a `Session`: `id`, `task`, `opening` (the advice served at its start) |
| `session.advice({question, moment, conversation})` | `POST /advice` | advice for the task or the step at hand, recorded in the session |
| `session.end({outcome, reward, graded, usage, transcript, reason, keep})` | `POST /sessions/end` | `{ended, served, session_id}` |
| `endSession(sessionId, {outcome, reward, transcript, reason, task})` | `POST /sessions/end` | the same, for a session by its id |
| `sessions.append(app, sessionId, messages, {repo})` | `POST /turns` | keeps a session's messages, word for word: `{first_seq, last_seq, stored, duplicates, messages}`; safe to send again. For trying out: the server refuses it unless `AMPUP_MEMORY_APPEND_TURNS=1` is set there |
| `sessions.list({app, since, limit, offset})` | `POST /turns/sessions` | `{sessions, more}`: the user's own, the latest first |
| `sessions.get(sessionId, {app, fromSeq, kind, limit})` | `POST /turns/read` | `{turns, next_seq, next_kind}`: its messages in order |
| `sessions.search(query, {app, sessionId, role, since, until, limit})` | `POST /turns/search` | `{turns, partial}`: the messages that match |
| `sessions.forget(app, sessionId, seq?)` | `POST /turns/forget` | whether it is forgotten: with `seq`, false where there is no such message; a session always is, from then on |
| `advice(question)` | `POST /advice` | advice outside any session |
| `callTool(name, args)` | `POST /mcp` | one of the server's MCP tools (`start_session`, `get_advice`, `search_memory`, ...): its text |
| `reward(runId, reward, reason?)` | `POST /runs/reward` | the id; rewards an ended session (written within a minute of its end) or a run |
| `tenants.ensure(tenant, {name})` | `PUT /tenants/{tenant}` | `{tenant, org, created}` |
| `tenants.get(tenant)` | `GET /tenants/{tenant}` | `{tenant, org, created_at, limits, usage}`; 404 if unknown |
| `tenants.list({after, limit})` | `GET /tenants` | a page of the platform's tenants with usage (up to 500) |
| `tenants.delete(tenant)` | `DELETE /tenants/{tenant}` | purges the tenant; `{purging: true}` while it runs |
| `tenants.forgetUser(tenant, user)` | `POST /tenants/{tenant}/users/{user}/forget` | forgets the user and what they wrote |
| `micros(date)` | | `occurred_at` in microseconds since the epoch |

Every failure throws `AmpUpMemoryError` with `status`, `message` and, on a 429, `retryAfter` (seconds). An error the
server reports inside a row (a bad query, say) throws it too, with status 200; a server that can't be reached or
doesn't answer in time throws it with status 0, the underlying error as its `cause`.

The Python client with the same methods is [`ampup-memory`](https://github.com/A79-ai/ampup-memory/tree/main/clients/sdk/python) on PyPI.

## As an MCP server: one entry

Give Claude Code (`.mcp.json`) and Cursor (`.cursor/mcp.json`) one memory they share on your machine, with no account,
API key or database:

```json
{
  "mcpServers": {
    "ampup-memory": { "command": "npx", "args": ["-y", "ampup-memory", "mcp", "--local"] }
  }
}
```

The first start downloads the server (70 to 90 MB; macOS, or Linux with glibc 2.39 or later), then an embedding model
(about 130 MB) in the background. To share one memory across machines and teammates, create one at
[memory.ampup.ai](https://memory.ampup.ai), invite them, and use `https://memory-api.ampup.ai/mcp`, which each person
signs in to from their agent. More in [MCP](https://github.com/A79-ai/ampup-memory/blob/main/docs/guide/mcp.md).

## From a terminal: `npx ampup-memory`

The package also runs AmpUp Memory's client from a terminal, with nothing to install or build:

```sh
npx ampup-memory wrapped   # your Claude Code Wrapped: sign in, then a story page of your year, made on this machine
npx ampup-memory join      # sign in and join your org's memory
npx ampup-memory --help    # everything else the client does
```

It runs `ampup-memory-client`, the release built for this machine (macOS and Linux on arm64 or x86_64, Windows on
x86_64), downloaded from this repository's releases the first time a command runs (never when the package is
installed, so importing the SDK fetches nothing), checked against the checksum published beside it, and kept under
`~/.ampup-memory/npx/` until a newer client is released. `AMPUP_MEMORY_VERSION=client-v<x.y.z>` runs a given one.

## License

Apache-2.0.

## Versions

Beta. Every merged change to the SDKs is released as a patch version, and a patch version doesn't break code that uses
what this README documents. A breaking change raises the minor version (0.3 to 0.4), so `ampup-memory@^0.3.0` is safe to
follow.
