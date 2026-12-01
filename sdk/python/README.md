# ampup-memory

A thin Python client for an [AmpUp Memory](https://github.com/A79-ai/ampup-memory) server: write what your team
knows, search it, and get advice that improves as sessions are rewarded. One class, no codegen, and its only
dependency is `httpx`.

```sh
pip install ampup-memory
```

## Quickstart

```python
from datetime import datetime, timezone
from ampup_memory import AmpUpMemory, micros

mem = AmpUpMemory.from_profile()  # the CLI's current context; or AmpUpMemory.from_profile("work")
# mem = AmpUpMemory("https://memory.example.com", "msk_...", org="acme")  # an API key: yours (apikey create --personal) or a service's
# mem = AmpUpMemory("http://127.0.0.1:8080", None)  # a local `ampup-memory serve --local`

ep = mem.remember("note:acme", "The Acme renewal is owned by Priya.")
print(mem.episode(ep["episode_id"]))
print(mem.search("who owns the Acme renewal", k=5))
print(mem.query({"find": "passages", "text": "Acme renewal"})["results"])
mem.ingest([{"source": "email:1", "body": "...", "occurred_at": micros(datetime.now(timezone.utc)), "acl": ["group:sales"]}])
```

## The learning loop

A session per task: advice as it goes, and how it went at the end. Advice is learned from sessions that ended with
a reward, and served to the next session of that kind of task.

```python
run = mem.session("Handle a refund request for order 8841", harness="support-bot")
print(run.opening["advice"])  # what the memory has learned for this kind of task, or None
print(run.advice("Issue the $620 refund", moment="next")["advice"])  # moments: next, fork, stuck, done
run.end("refund issued after sign-off", reward=1)  # -1 (failed) to 1 (succeeded)

mem.reward(run.id, -1, "the customer disputed it")  # or reward it later, once you know
```

Advice needs a server with a routing model: a hosted one, or `serve --local` with a model key (outside a session,
`advice()` raises a 503 without one). A `harness` ending in `:sdk` marks a session a program's: advice isn't learned
from it.

`from_profile()` uses the context and sign-in that `ampup-memory-client join <server> --org <org>` saved, in
`AMPUP_MEMORY_CONFIG_DIR` (default `~/.ampup-memory`). It picks the context from its argument, then
`AMPUP_MEMORY_CONTEXT`, then the current one, and renews an expiring sign-in with the saved refresh token, writing
it back where the CLI reads it.

## Agent frameworks

An adapter makes each conversation of an agent built on a framework (Claude Agent SDK, OpenAI Agents SDK, LangGraph,
Google ADK, CrewAI, Pydantic AI, or any app behind the LiteLLM proxy) a memory session, as the AmpUp Memory plugin's
hooks do for a coding agent: the session starts with the user's first message, what the user and their team asked to
be remembered and advice for the message reach the model before it answers (every message asks for advice), the
model gets `search_memory` and `remember_memory` as tools (kept as the server's own `remember_memory` keeps a note:
the user's own until at least three people have said the same, where the server knows who is asking), and the
session ends with a transcript of at most 300 words. Make one adapter object per conversation (Google ADK's and
LiteLLM's serve many, one session each). A memory that is down never stops the agent: the turn goes on without it,
with a warning logged.

Each adapter finds the memory with `AmpUpMemory.connect()`, or takes a client as its first argument:

1. `AMPUP_MEMORY_URL`, with `AMPUP_MEMORY_TOKEN` (sent only with it), `AMPUP_MEMORY_ORG` and `AMPUP_MEMORY_TEAM`;
2. else, in personal mode (`personal.json` in `~/.ampup-memory`, or `AMPUP_MEMORY_PERSONAL=1`; `=0` turns it off),
   the server on this machine: `http://127.0.0.1:${AMPUP_MEMORY_LOCAL_PORT}`, else personal.json's `port`, else 8080,
   with `AMPUP_MEMORY_TOKEN` as its key where it is set (an engine's keyed port, `serve --local --keyed-port`, takes
   only a key the local server made: point `AMPUP_MEMORY_LOCAL_PORT` at it);
3. else the CLI's current context, as `from_profile()`.

### Claude Agent SDK

```sh
pip install "ampup-memory[claude-agent-sdk]"
```

```python
from claude_agent_sdk import query
from ampup_memory.integrations.claude_agent_sdk import ClaudeAgentMemory

memory = ClaudeAgentMemory()
async with memory:  # ends the session on the way out, or call await memory.end(outcome, reward)
    async for message in query(prompt="...", options=memory.options(model="haiku")):
        ...
```

`options(**kwargs)` is `ClaudeAgentOptions(**kwargs)` with the adapter's `hooks` (`UserPromptSubmit` hands the model
what memory has, `Stop` keeps the answer for the transcript), its in-process MCP server and `allowed_tools` added
to any you pass.

### OpenAI Agents SDK

```sh
pip install "ampup-memory[openai-agents]"
```

```python
from agents import Agent, Runner
from ampup_memory.integrations.openai_agents import OpenAIAgentsMemory

memory = OpenAIAgentsMemory()
agent = Agent(name="Assistant", instructions="...", tools=[*memory.tools])
async with memory:
    result = await Runner.run(agent, "...", hooks=memory.hooks, run_config=memory.run_config())
```

`run_config(base=None)` adds a `call_model_input_filter` that appends the guide and what memory has to the model
call's instructions; `hooks` keep the agent's final output for the transcript.

### LangGraph

```sh
pip install "ampup-memory[langgraph]"
```

```python
from langchain.agents import create_agent
from ampup_memory.integrations.langgraph import LangGraphMemory

memory = LangGraphMemory()
agent = create_agent(model, tools=[...], middleware=[memory])  # adds search_memory and remember_memory
with memory:  # async with in async code
    agent.invoke({"messages": [{"role": "user", "content": "..."}]})
```

It is middleware for `create_agent`, LangGraph's prebuilt agent since 1.0: it adds to each model call's system
message and keeps the agent's last answer.

### Google ADK

```sh
pip install "ampup-memory[google-adk]"
```

```python
from google.adk.agents import Agent
from google.adk.runners import Runner
from ampup_memory.integrations.google_adk import GoogleADKMemory

memory = GoogleADKMemory()  # one for the runner: each ADK session is its own memory session
agent = Agent(name="assistant", model="gemini-2.5-flash", instruction="...", tools=[*memory.tools])
runner = Runner(app_name="app", agent=agent, session_service=sessions,
                memory_service=memory.service, plugins=[memory.plugin])
...  # run the conversation
await memory.service.add_session_to_memory(session)  # ends its memory session with the transcript
```

`service` is a `BaseMemoryService`: `search_memory` searches AmpUp Memory (ADK's own `load_memory` and
`preload_memory` tools read it), `add_session_to_memory` ends the ADK session's memory session with a transcript of
what was said since it last did (a later message opens a new one), and `add_memory` keeps notes. `plugin` adds the
guide and what memory has to each model call's system instruction and keeps the final answer. Without the plugin,
`add_session_to_memory` still records the session, opening it from the ADK session's first message.

### CrewAI

```sh
pip install "ampup-memory[crewai]"
```

```python
from crewai import Crew
from ampup_memory.integrations.crewai import CrewAIMemory

memory = CrewAIMemory()
crew = Crew(agents=[...], tasks=[...], memory=memory.memory)
with memory:  # async with in async code
    crew.kickoff(inputs={...})
```

`memory.memory` is a CrewAI `Memory` (the unified memory of CrewAI 1.14 and later, which replaced its external
memory): its recall searches AmpUp Memory, so the crew's recall before each task and its own "Search memory" and
"Save to memory" tools reach it, and the raw task results CrewAI would turn into notes go into the transcript
instead. A model-call hook opens each task's turn and adds the guide and what memory has to the call's system
messages. An agent outside such a crew takes `memory.tools` (`search_memory` and `remember_memory`).

### Pydantic AI

```sh
pip install "ampup-memory[pydantic-ai]"
```

```python
from pydantic_ai import Agent
from ampup_memory.integrations.pydantic_ai import MemoryCapability, PydanticAIMemory

agent = Agent(model, deps_type=PydanticAIMemory, capabilities=[MemoryCapability()])
memory = PydanticAIMemory()  # one per conversation, as the run's deps
async with memory:
    result = await agent.run("...", deps=memory)
```

The agent is made once; each conversation's memory travels in `deps` (a `PydanticAIMemory`, or your own deps with
one as `memory`). `MemoryCapability` is `memory_instructions` (a dynamic instruction: the guide and what memory has
for the run's prompt), `memory_toolset` and the run's output for the transcript; the first two also work alone, as
`Agent(instructions=memory_instructions, toolsets=[memory_toolset])`, with `memory.did(str(result.output))`.

### LiteLLM proxy

```sh
pip install "ampup-memory[litellm]"
```

```yaml
# config.yaml
litellm_settings:
  callbacks: ampup_memory.integrations.litellm.callback
```

```sh
AMPUP_MEMORY_LITELLM_RECALL=1 litellm --config config.yaml
```

An app that only points its OpenAI-compatible client at the proxy gets a memory session per conversation: each chat
completion that succeeds is a turn (advice is asked for each user message), and the session ends with its transcript
once the conversation has been idle for `AMPUP_MEMORY_LITELLM_IDLE_SECS` (600 by default) or the proxy stops. With
`AMPUP_MEMORY_LITELLM_RECALL=1`, what memory has for the user's message is added to the request's system message
before it goes to the model. A conversation is what the request names (`litellm_session_id`, or
`metadata.session_id`), else its key, `user` and first user message. The app has no memory tools, so what it gets back is what
other apps' agents remembered and, where the server keeps them, preferences from what users type.

### Any other framework

`ampup_memory.integrations.Conversation` is what the adapters drive: `recall(prompt)` (the text to add to the
model's context for the turn the user's message opens), `did(text)` (the answer, for the transcript), `search` and
`remember` (the tools), and `end(outcome, reward)`; each with an `a`-prefixed async twin. `GUIDE` is the line that
tells the model when to use the tools (`guide(search, remember)` names them as your framework does). `Conversations`
holds many at once by a key, for a host that serves many conversations from one object.

## Serving many tenants (platforms)

A platform (an app that serves many customers of its own) uses one platform key for all of them. Each request names
the tenant, by the platform's own id for that customer, and, optionally, the user acting in it. Memory creates a
tenant the first time a request names it and enrolls a user the same way; each tenant's memory, and what it learns,
stays inside it.

```python
platform = AmpUpMemory("https://memory.example.com", "msk_...")  # the platform key, on your server only

# Per request: a copy for that tenant and user. Copies share the connections; close only `platform`.
mem = platform.for_tenant("acme", name="Acme Corp").for_user("u_42", email="pat@example.com", name="Pat Lee")
run = mem.session("Draft the renewal email", harness="renewal-writer")
mem.ingest([{"source": "crm:note:9", "body": "...", "occurred_at": micros(datetime.now(timezone.utc)), "acl": ["user:u_42"]}])

platform.tenants.ensure("acme", name="Acme Corp")  # {tenant, org, created}
platform.tenants.list(limit=100)                   # the platform's tenants and their usage
platform.tenants.forget_user("acme", "u_42")       # a user leaves
platform.tenants.delete("acme")                    # purge the tenant; {purging: true} until it is done
```

Or pass `tenant=`, `tenant_name=`, `user=`, `user_email=` and `user_name=` to the constructor. Tenant and user ids
are the platform's own: 1 to 128 printable ASCII characters, case-sensitive. Email and name are stored on the user
and kept up to date, never their identity. Names and emails can be any text: the client sends them percent-encoded
(UTF-8). A tenant's name only labels it when it is created. Without a user, a request is the tenant's own: it can
ingest and read what the whole tenant shares, but sessions, advice, `remember` and `forget` need a user. ACLs on
what the platform writes name its users as `user:<user id>` and the whole tenant as `group:all`.

Name each of your agents' sessions with its own `harness`, never one ending in `:sdk`: advice isn't learned from
those.

## Methods

| Method | Route | Returns |
|---|---|---|
| `AmpUpMemory(server, token, *, org, team, tenant, tenant_name, user, user_email, user_name, timeout)` | | `token` may be `None` for a local server |
| `AmpUpMemory.from_profile(context=None)` | | a client for a CLI context |
| `AmpUpMemory.connect()` | | the memory this machine's agents use (see [Agent frameworks](#agent-frameworks)) |
| `for_tenant(tenant, *, name=None)` | | a copy for another tenant, as the tenant itself |
| `for_user(user, *, email=None, name=None)` | | a copy for another user of the same tenant |
| `me()` | `GET /me` | who you are: user, groups, scope, memberships |
| `ingest(episodes)` | `POST /ingest` | every episode id; sent in batches of 500; needs an ingest or admin key |
| `remember(source, body, *, acl, document)` | `POST /remember` | `{episode_id, scope, readers}`, or `{queued, message}` |
| `forget(episode_id)` | `POST /forget` | the forgotten id |
| `search(query, k=10)` | `POST /search` | a list of fact hits |
| `query(q)` | `POST /query` | a query-language result (`find`: entities, facts, count, changes, passages, schema, metrics) |
| `episode(episode_id)` | `POST /episode` | the episode's text, or `None` |
| `session(task, *, harness)` | `POST /sessions` | a `Session`: `id`, `task`, `opening` (the advice served at its start) |
| `Session.advice(question=None, *, moment, conversation)` | `POST /advice` | advice for the task or the step at hand, recorded in the session |
| `Session.end(outcome, reward, *, transcript, reason)` | `POST /sessions/end` | `{ended, served, session_id}` |
| `advice(question)` | `POST /advice` | advice outside any session |
| `call_tool(name, arguments)` | `POST /mcp` | one of the server's MCP tools (`start_session`, `get_advice`, `search_memory`, ...): its text |
| `reward(run_id, reward, reason=None)` | `POST /runs/reward` | the id; rewards an ended session (written within a minute of its end) or a run |
| `tenants.ensure(tenant, name=None)` | `PUT /tenants/{tenant}` | `{tenant, org, created}` |
| `tenants.get(tenant)` | `GET /tenants/{tenant}` | `{tenant, org, created_at, limits, usage}`; 404 if unknown |
| `tenants.list(after=None, limit=None)` | `GET /tenants` | a page of the platform's tenants with usage (up to 500) |
| `tenants.delete(tenant)` | `DELETE /tenants/{tenant}` | purges the tenant; `{purging: true}` while it runs |
| `tenants.forget_user(tenant, user)` | `POST /tenants/{tenant}/users/{user}/forget` | forgets the user and what they wrote |
| `micros(datetime)` | | `occurred_at` in microseconds since the epoch |

Every failure raises `AmpUpMemoryError` with `status`, `message` and, on a 429, `retry_after`. An error the
server reports inside a row (a bad query, say) raises it too, with status 200.

The TypeScript client with the same methods is [`ampup-memory`](https://github.com/A79-ai/ampup-memory/tree/main/sdk/typescript).

## License

Apache-2.0.
