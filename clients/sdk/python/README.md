# ampup-memory

Memory for AI agents and apps, from [AmpUp Memory](https://github.com/A79-ai/ampup-memory): remember each user across
sessions, search what your team knows, and get advice learned from how past runs went.

- **[In your app](#run-it-in-process), with no server to start:** `pip install "ampup-memory[local]"`, then `Memory()`.
- **As a client** of a local or hosted server: `pip install ampup-memory`. Its only dependency is `httpx`.
- **In an agent framework:** [adapters](#agent-frameworks) for LlamaIndex, LangGraph, OpenAI Agents SDK, Claude Agent
  SDK and more.

## Run it in-process

No server to start, no model, no account:

```sh
pip install "ampup-memory[local]"
```

```python
from ampup_memory import Memory

m = Memory()  # data in ./.ampup-memory/ (or Memory("path/to/folder"), or AMPUP_MEMORY_DIR)
m.add("The Acme renewal is owned by Priya.")
print(m.search("Acme renewal"))  # [{"text": "The Acme renewal is owned by Priya.", "id": ..., "score": ..., ...}]
```

### One memory per user

```python
alice = m.for_user("alice@example.com")  # or your own id: f"{user_id}@users.local"
alice.add("Alice wants her reports in euros.")
alice.search("reports")  # hers, and what m.add() kept for everyone
m.for_user("bob@example.com").search("reports")  # []: never Alice's
```

What a user adds is found, read and forgotten by that user alone. Your app says who the user is, so sign them in before
you name them: this keeps your users' memories apart, and doesn't guard against other programs on the machine. The same
works on a client of a local server: `AmpUpMemory("http://127.0.0.1:8080", None).for_user("alice@example.com")`. For
customers of a hosted platform, see [Serving many tenants](#serving-many-tenants-platforms).

### In async code

`AsyncMemory` is `Memory` with every call awaited, for FastAPI, LlamaIndex Workflows and other asyncio apps:

```python
from ampup_memory import AsyncMemory

async with AsyncMemory() as m:
    alice = m.for_user("alice@example.com")  # not awaited: it asks the server nothing
    await alice.add("Alice wants her reports in euros.")
    await alice.search("reports")
```

It can also be a module's global, `memory = AsyncMemory()`: the server starts at the first call, off the event loop,
and `await memory.close()` stops it (as does the process's exit). Searches run side by side with `asyncio.gather`.

`AsyncAmpUpMemory` is the client of a server, `AmpUpMemory`, in the same way. See [Async](#async).

### How it runs

`Memory()` runs the engine for you, `ampup-memory serve --local <folder>`, as a child process on 127.0.0.1. The
`[local]` extra brings the `ampup-memory-cli` package, which downloads the server for this machine once, the first
time it is needed (70 to 90 MB, checked against the sha256 the package was built with; `ampup-memory install`
downloads it beforehand, for a Dockerfile or an offline machine). After that nothing goes over the network:

- The server gets none of your app's environment but `HOME`, `PATH`, `TMPDIR` and the locale, and runs with no model
  (`AMPUP_MEMORY_LLM=off`) and no embeddings (`AMPUP_MEMORY_EMBED=off`, and `HF_HUB_OFFLINE=1` so nothing is
  downloaded), so an `OPENAI_API_KEY` or proxy setting of your app's never sends it anywhere. Search ranks by keyword:
  "Acme renewal" finds the note, a paraphrase with none of its words doesn't. (A server from before
  `AMPUP_MEMORY_EMBED=off` uses a local embedding model already on the machine, from personal mode, if there is one.)
  To give it a model, say so: `Memory(env={"AMPUP_MEMORY_LLM": "ollama"})`.
- `search(query, k=10)` returns the kept text that matches first, then facts no shown text says (with no model
  there are none). Each result has `text`, `id`, `score` and `type` (`"passage"` or `"fact"`). `get(id)` and
  `forget(id)` take the `id` that `add` returns.
- One server per folder: another `Memory()` on the same folder, in this process or another (several workers), uses
  the one running, after checking it serves that folder. The last one to `close()` (or exit) stops it. `with
  Memory() as m:` closes it for you.
- `m.client` is the full client (`AmpUpMemory`) for the rest of the API: sessions, advice, `query`.
- The folder is kept apart from `~/.ampup-memory`, where personal mode keeps your coding agents' memory, and holds a
  `.gitignore` so it isn't committed. The server's output goes to `<folder>/.sdk/serve.log`.

macOS (Apple Silicon, or Intel on 13.4+) and Linux with glibc 2.39 or newer; not Windows yet. `AMPUP_MEMORY_BIN`
points it at a server binary of your own instead.

## Quickstart

```python
from datetime import datetime, timezone
from ampup_memory import AmpUpMemory, micros

mem = AmpUpMemory.from_profile()  # the CLI's current context; or AmpUpMemory.from_profile("work")
# mem = AmpUpMemory("https://memory.example.com", "msk_...", org="acme")  # an API key: yours (apikey create --personal) or a service's
# mem = AmpUpMemory("http://127.0.0.1:8080", None)  # a local `ampup-memory serve --local`

ep = mem.remember("note:acme", "The Acme renewal is owned by Priya.")
print(mem.episode(ep["episode_id"]))
found = mem.search("who owns the Acme renewal", k=5)
print(found.get("named"), found.get("passages"))  # what the query names, and the source text that matches
print(found["hits"])  # facts reached from them: extracted by the server's model, so none without one
print(mem.query({"find": "passages", "text": "Acme renewal"})["results"])
mem.ingest([{"source": "email:1", "body": "...", "occurred_at": micros(datetime.now(timezone.utc)), "acl": ["group:sales"]}])
```

## Reading every result

Use `search` for the best matches to a question. Use `query` when you need everything: it answers a page at a time,
with at most `limit` rows and a `cursor` for the next page. Pass the `cursor` back until there is none.

```python
q = {"find": "passages", "text": "deploy owner", "limit": 100}
cursor = None
while True:
    page = mem.query({**q, "cursor": cursor} if cursor else q)
    for row in page["results"]:
        print(row)
    cursor = page["cursor"]
    if not cursor:
        break
```

`{"find": "facts", "limit": 100}` reads every fact the same way. With a `text`, a `facts` query returns only its best
`limit` facts and no cursor, so leave `text` out to read them all. `limit` is at most 500.

## The learning loop

A session per task: advice as it goes, and how it went at the end. Advice is learned from how sessions went, and
served to the next session of that kind of task. The reward is optional: end a session with its `transcript` and the
server's model works out how it went. A reward you give counts for more.

```python
run = mem.session("Handle a refund request for order 8841", harness="support-bot")
print(run.opening["advice"])  # what the memory has learned for this kind of task, or None
print(run.advice("Issue the $620 refund", moment="next")["advice"])  # moments: next, fork, stuck, done
run.end("refund issued after sign-off", reward=1)  # -1 (failed) to 1 (succeeded)
# mem.end_session(session_id, "done")  # or end one by its id, from another process or a fresh client

mem.reward(run.id, -1, "the customer disputed it")  # or reward it later, once you know
```

Advice needs a server with a routing model: a hosted one, or `serve --local` with a model key (outside a session,
`advice()` raises a 503 without one). A `harness` ending in `:sdk` marks a session a program's: advice isn't learned
from it.

`from_profile()` uses the context and sign-in that `ampup-memory-client join <server> --org <org>` saved, in
`AMPUP_MEMORY_CONFIG_DIR` (default `~/.ampup-memory`). It picks the context from its argument, then
`AMPUP_MEMORY_CONTEXT`, then the current one, and renews an expiring sign-in with the saved refresh token, writing
it back where the CLI reads it.

## Async

`AsyncAmpUpMemory` has every method of `AmpUpMemory`, with the same arguments, answers and errors, awaited. So do
`run.advice` and `run.end` on the session it starts, and `tenants`:

```python
from ampup_memory import AsyncAmpUpMemory

async with AsyncAmpUpMemory("http://127.0.0.1:8080", None) as mem:  # or: await AsyncAmpUpMemory.from_profile()
    found = await mem.search("who owns the Acme renewal", k=5)
    run = await mem.session("Handle a refund request for order 8841", harness="support-bot")
    print((await run.advice("Issue the $620 refund", moment="next"))["advice"])
    await run.end("refund issued after sign-off", reward=1)
```

`from_profile()` and `connect()` are awaited too, as they may renew the sign-in. `for_user` and `for_tenant` aren't:
they send nothing. The clients never block the event loop. In one app, make one client and close it when the app stops
(in FastAPI, in its `lifespan`).

## Agent frameworks

An adapter makes each conversation of an agent built on a framework (Claude Agent SDK, OpenAI Agents SDK, LangGraph,
Google ADK, CrewAI, Pydantic AI, LlamaIndex, Microsoft Agent Framework, Strands Agents, Agno, smolagents, AG2,
Haystack, an agent on Bedrock AgentCore Runtime, or any app behind the LiteLLM proxy; for voice agents, see
[Voice agents](#voice-agents)) a memory session, as the AmpUp Memory plugin's
hooks do for a coding agent: the session starts with the user's first message, what the user and their team asked to
be remembered and advice for the message reach the model before it answers (every message asks for advice), the
model gets `search_memory` and `remember_memory` as tools (kept as the server's own `remember_memory` keeps a note:
the user's own until at least three people have said the same, where the server knows who is asking), and the
session ends with a transcript of at most 300 words. Make one adapter object per conversation (those for Google ADK,
LiteLLM, Agent Framework, Agno and AgentCore serve many, one session each). A memory that is down never stops the agent: the turn goes on without it,
with a warning logged.

Each adapter finds the memory with `AmpUpMemory.connect()`, or takes a client as its first argument (an `AmpUpMemory`,
in async code too: the adapter keeps its calls off the event loop):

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

### LangChain: retriever and tools

```sh
pip install "ampup-memory[langchain]"
```

```python
from ampup_memory.integrations.langchain import AmpUpMemoryRetriever, memory_tools

retriever = AmpUpMemoryRetriever(k=5)  # a LangChain retriever, for chains and pipelines
docs = retriever.invoke("what did we decide about the retry policy?")

tools = memory_tools()  # search_memory and remember_memory, for any agent that takes LangChain tools
```

The documents are what the query names and the source text that matches, then facts reached from them. A source
text's document is its title and best matching passage, with its episode id (read the whole of it with
`AmpUpMemory.episode`), kind, source, time and score as metadata; a fact's is `entity predicate: value` and the
source text it was read from, with the fact's id, entity, predicate, value, when it held, its score and the episodes
it came from. Neither opens a memory session: for an agent whose every conversation should be one, with
advice before each answer, use the LangGraph middleware above.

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

### LlamaIndex

```sh
pip install "ampup-memory[llamaindex]"
```

```python
from llama_index.core.agent.workflow import FunctionAgent
from ampup_memory.integrations.llamaindex import LlamaIndexMemory

memory = LlamaIndexMemory()
agent = FunctionAgent(llm=llm, system_prompt="...", tools=[*memory.tools])
async with memory:  # ends the session with its transcript on the way out
    response = await agent.run("...", memory=memory.memory)
```

`memory.memory` is a LlamaIndex `Memory` (`LlamaIndexMemory` takes `Memory.from_defaults`'s arguments) holding
`memory.block`, an `AmpUpMemoryBlock`: each time the agent reads its memory before a model call, the block starts the
session on the user's first message, asks for advice on each new one, and hands back the guide and what memory has,
which the `Memory` puts in the system message. The transcript is what the `Memory` holds when the session ends. With
a `Memory` of your own, add `memory.block` to its `memory_blocks` and end with
`await memory.aend(history=await your_memory.aget_all())`.

#### A custom Workflow

A `Workflow` that calls the LLM itself has no agent to hand a `Memory` to. Search before the call and add after it:

```python
from ampup_memory import AsyncMemory
from llama_index.core.llms import ChatMessage
from llama_index.core.workflow import StartEvent, StopEvent, Workflow, step

memory = AsyncMemory()  # pip install "ampup-memory[local]"; the server starts at the first call


class ChatWorkflow(Workflow):
    @step
    async def answer(self, ev: StartEvent) -> StopEvent:
        mine = memory.for_user(ev.user)  # an email, or f"{user_id}@users.local"
        known = await mine.search(ev.message, 5)
        system = "What you know about this user:\n" + "\n".join(hit["text"] for hit in known)
        reply = await llm.achat([ChatMessage(role="system", content=system), ChatMessage(role="user", content=ev.message)])
        await mine.add(ev.message)
        return StopEvent(result=str(reply))


await ChatWorkflow().run(user="alice@example.com", message="...")
```

### Microsoft Agent Framework

```sh
pip install "ampup-memory[agent-framework]"
```

```python
from agent_framework import Agent
from ampup_memory.integrations.agent_framework import AgentFrameworkMemory

memory = AgentFrameworkMemory()  # one for the agent: each AgentSession is its own memory session
agent = Agent(client, instructions="...", context_providers=[memory])  # adds search_memory and remember_memory
session = agent.create_session()
async with memory:  # ends every open memory session on the way out
    result = await agent.run("...", session=session)
    await memory.end(session)  # or end one conversation's memory session yourself
```

It is a `ContextProvider`: before each run, the user's new message starts the session's memory session (on the first)
and asks for advice, and the run gets the guide and what memory has as instructions, and `search_memory` and
`remember_memory` as tools; after it, the answer goes into the transcript. Agent Framework has no end of a session, so
`end(session)` ends one and `end_all()` every one still open (a run without a session is a conversation of its own).

### Strands Agents

```sh
pip install "ampup-memory[strands]"
```

```python
from strands import Agent
from ampup_memory.integrations.strands import StrandsMemory

memory = StrandsMemory()
agent = Agent(model=model, system_prompt="...", plugins=[memory])  # adds search_memory and remember_memory
with memory:  # async with in async code
    agent("...")
```

It is a Strands `Plugin`: a model-input middleware appends the guide and what memory has to each model call's system
prompt (the agent's own is left as it is), and an `AfterInvocationEvent` hook keeps the answer for the transcript.

### Agno

```sh
pip install "ampup-memory[agno]"
```

```python
from agno.agent import Agent
from ampup_memory.integrations.agno import AgnoMemory

memory = AgnoMemory()  # one for the agent: each Agno session is its own memory session
agent = Agent(model=model, **memory.agent_kwargs(instructions="...", tools=[...]))
with memory:  # ends every open memory session on the way out
    agent.run("...", session_id="chat-1")
```

`agent_kwargs()` adds memory to the `Agent` arguments you pass: a `pre_hooks` entry that opens the turn, a dynamic
`instructions` that adds the guide and what memory has after yours, a `post_hooks` entry that keeps the answer for
the transcript, and `tools`. Each also works alone (`pre_hook`, `instructions(base)`, `post_hook`, `tools`); with
`arun()`, pass `agent_kwargs(arun=True)` for the async hooks. `memory.end(session_id, outcome, reward)` ends one
session's memory session, and `end_all()` every one still open.

### smolagents

```sh
pip install "ampup-memory[smolagents]"
```

```python
from smolagents import LiteLLMModel, ToolCallingAgent
from ampup_memory.integrations.smolagents import SmolagentsMemory

memory = SmolagentsMemory()
agent = ToolCallingAgent(tools=[*memory.tools], model=LiteLLMModel(model_id="gemini/gemini-2.5-flash"))
with memory:
    answer = memory.run(agent, "...")  # agent.run's own keyword arguments pass through
```

smolagents builds the system prompt once per run from the agent's `instructions`, with no hook before the first
model call, so `memory.run(agent, task)` runs it: the task opens the turn, the guide and what memory has are added to
the agent's `instructions` for that run only, and the final answer goes into the transcript. `tools` are smolagents
`Tool`s, for a `ToolCallingAgent` or a `CodeAgent`. Run a chat's later tasks with `reset=False`; `stream=True` isn't
covered.

### AG2

```sh
pip install "ampup-memory[ag2]"
```

```python
from ag2 import Agent
from ampup_memory.integrations.ag2 import AG2Memory

memory = AG2Memory()
agent = Agent("assistant", prompt="...", config=config, plugins=[memory])  # adds search_memory and remember_memory
async with memory:  # with in sync code
    reply = await agent.ask("...")
    reply = await reply.ask("...")
```

It is an AG2 (1.4 and later, Python 3.11 and later) `Plugin`: the two tools and a middleware that, on each turn,
opens it, adds the guide and what memory has to the system prompt of every model call of the turn, and keeps the
answer for the transcript. An agent that serves many conversations takes it per call: `agent.ask("...",
plugins=[memory])`.

### Haystack

```sh
pip install "ampup-memory[haystack]"
```

```python
from haystack.components.agents import Agent
from haystack.dataclasses import ChatMessage
from ampup_memory.integrations.haystack import HaystackMemory

memory = HaystackMemory()
agent = Agent(chat_generator=generator, system_prompt="...", tools=[*memory.tools], hooks=memory.hooks)
with memory:  # async with in async code
    result = agent.run(messages=[ChatMessage.from_user("...")])
```

`hooks` are the `Agent`'s own hook points: `before_run` opens the turn and puts the guide and what memory has into the
system message every model call of the run reads; `after_run` takes it out again, so the messages the run returns are
the conversation's own, and keeps the answer for the transcript. A shared agent takes them per conversation with
`agent.clone(hooks=memory.hooks, tools=[...])`. The hooks hold a live conversation, so such an agent can't be
serialized with its pipeline.

### Bedrock AgentCore

```sh
pip install "ampup-memory[bedrock-agentcore]"
```

```python
from bedrock_agentcore.runtime import BedrockAgentCoreApp
from strands import Agent, tool
from ampup_memory.integrations.bedrock_agentcore import AgentCoreMemory

memory = AgentCoreMemory()  # one for the app: each runtime session is its own memory session
app = BedrockAgentCoreApp(lifespan=memory.lifespan)  # ends open memory sessions when the app stops


@app.entrypoint
@memory.entrypoint
def invoke(payload, context):
    agent = Agent(model=model, system_prompt=f"...\n\n{memory.instructions}", tools=[tool(t) for t in memory.tools])
    return str(agent(payload["prompt"]))
```

Each AgentCore Runtime session (the `X-Amzn-Bedrock-AgentCore-Runtime-Session-Id` its caller sends) is one memory
session, whatever framework the handler runs. `entrypoint`, under `@app.entrypoint`, opens each invocation's turn from
`payload["prompt"]` (or `prompt_key`) before the handler runs, and keeps what it returns, or the text it streams, for
the transcript. Inside the handler, `memory.instructions` is the guide and what memory has, for the system prompt, and
`memory.tools` are `search_memory` and `remember_memory` as plain async functions for the framework to wrap. A
memory session ends after `idle` seconds without an invocation (900, the runtime's idle timeout), when the app stops
(`lifespan`, or `memory.end_all()` from a lifespan of your own), or with `end(session_id)`. It sits beside AgentCore
Memory rather than replacing it: an app that uses AgentCore Memory keeps it.

### Any other framework

`ampup_memory.integrations.Conversation` is what the adapters drive: `recall(prompt)` (the text to add to the
model's context for the turn the user's message opens), `did(text)` (the answer, for the transcript), `search` and
`remember` (the tools), and `end(outcome, reward)`; each with an `a`-prefixed async twin. `GUIDE` is the line that
tells the model when to use the tools (`guide(search, remember)` names them as your framework does). `Conversations`
holds many at once by a key, for a host that serves many conversations from one object.
`open(context)` starts the session before the first message (a call connecting), so the first turn waits only for
its advice.

## Tracing an agent

One line traces every run of an agent built on the Claude Agent SDK or Agno, with no other change to it:

```sh
pip install "ampup-memory[tracing]"
```

```python
import ampup_memory.tracing; ampup_memory.tracing.instrument(readers="group:eng")
```

Each run goes out over OTLP/HTTP as [OpenInference](https://github.com/Arize-ai/openinference) spans: the agent's run
with its `session.id`, each model call (Agno) and each tool call, with their messages, arguments, results and tokens
(the Claude Agent SDK's spans carry its run's model, tokens and cost, and its tool calls). Any OTLP backend takes
them. An AmpUp Memory server takes them at `<server>/v1/traces` with an ingest key, and groups each session's traces
into one conversation its readers can search; `readers` names them (a server refuses a batch that names none, unless
its ingest key does).

Where the spans go is the standard environment, or `endpoint` and `token`:

```sh
export OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=https://memory.example.com/v1/traces
export OTEL_EXPORTER_OTLP_TRACES_HEADERS="Authorization=Bearer msk_..."
export OTEL_SERVICE_NAME=support-agent
```

Spans join the app's own tracer provider when it has set one up (or the `tracer_provider` you pass). Set
`OPENINFERENCE_HIDE_INPUTS=true` and `OPENINFERENCE_HIDE_OUTPUTS=true` to keep message text out of them. What another
backend was sent stays there: no forget, purge or org delete in AmpUp Memory reaches it. Delete it in that backend, or
have it expire there.

## Voice agents

The same, for an agent people talk to: each call is a memory session. The user's turn, as transcribed, is what
memory is asked about, what it has reaches the model before it answers, the model gets `search_memory` and
`remember_memory`, and the session ends with the call's transcript. A voice agent can't wait long to answer, so a
recall slower than `recall_timeout` seconds (3 by default) adds nothing new to that turn.

### Pipecat

```sh
pip install "ampup-memory[pipecat]"
```

```python
from ampup_memory.integrations.pipecat import PipecatMemory

memory = PipecatMemory()  # one per call
context = LLMContext(messages, tools=ToolsSchema(standard_tools=[*my_tools, *memory.tools]))
user_aggregator, assistant_aggregator = LLMContextAggregatorPair(context)
pipeline = Pipeline([transport.input(), stt, user_aggregator, memory, llm, tts, transport.output(),
                     assistant_aggregator])
```

`PipecatMemory` is a `FrameProcessor` that goes between the user context aggregator and the LLM. It opens the
session when the pipeline starts (`StartFrame`). On each user turn (the `LLMContextFrame` on its way to the LLM) it
puts one developer message just before the user's words: the guide that names the tools, and what memory has for
them; the previous turn's is taken out. It reads the user's and the bot's lines from the same context, and ends
the session with them when the pipeline ends (`EndFrame` or `CancelFrame`). `memory.tools` are `FunctionSchema`s
that carry their handlers, so the LLM service registers them from the context. Pass `guide=""` when the model
doesn't get them.

### LiveKit Agents

```sh
pip install "ampup-memory[livekit]"
```

```python
from ampup_memory.integrations.livekit import LiveKitMemory, MemoryAgent

async def entrypoint(ctx: JobContext):
    memory = LiveKitMemory(thread=ctx.room.name)  # one per call
    session = AgentSession(stt=..., llm=..., tts=..., vad=...)
    memory.attach(session)
    ctx.add_shutdown_callback(memory.close)
    await session.start(agent=MemoryAgent(memory=memory, instructions="You are a helpful voice assistant."),
                        room=ctx.room)
```

`MemoryAgent` is an `Agent` (subclass it as you would `Agent`, calling `super()` from the hooks below if you
override them). Its `on_user_turn_completed` asks memory about the user's finished turn and adds what it has to the
turn's context as a system message; its `llm_node` does the same for a turn that came in as text
(`session.run(user_input=...)`, a room's text input), which skips that hook. Its instructions end with the guide,
and its tools include `search_memory` and `remember_memory`. `attach(session)` opens the session, keeps the agent's
replies for the transcript (`conversation_item_added`), and ends the session when the `AgentSession` closes
(`close`); `ctx.add_shutdown_callback(memory.close)` makes the job wait for that end. An `Agent` of your own can
take the parts instead: `memory.instructions(text)`, `memory.tools`, and
`await memory.on_user_turn_completed(turn_ctx, new_message)` from its own hook.

### Vapi

Vapi runs the call itself and calls your server (its "Server URL") for tools and events. `VapiMemory` is that
server: a plain ASGI app, so nothing more to install.

```python
# vapi_memory.py: uvicorn vapi_memory:app --host 0.0.0.0 --port 8000
import os
from ampup_memory.integrations.vapi import VapiMemory

app = VapiMemory(secret=os.environ["VAPI_WEBHOOK_TOKEN"])
```

In FastAPI or Starlette, mount it (`app.mount("/vapi", vapi.app)`, served at `/vapi/` with the slash), or call it
from a route of your own:

```python
@app.post("/vapi")
async def webhook(request: Request):
    if not vapi.authorized(request.headers.get("authorization")):
        raise HTTPException(401)
    return await vapi.handle(await request.json()) or {}
```

- `tool-calls`: it runs the assistant's `search_memory` (`{"query"}`) and `remember_memory` (`{"body"}`) calls and
  answers `{"results": [{"name", "toolCallId", "result"}]}`, each result on one line as Vapi asks; a call to
  another tool gets an `error`.
- `end-of-call-report`: a session for the call (its thread is Vapi's `call.id`) starts with the caller's first
  words and ends with the call's transcript (from `artifact.messages`, else `artifact.transcript`) and
  `endedReason` as its outcome. A report Vapi sends again for the same call is recorded once.

**Pointing Vapi at it.** There are two hops, each with its own credential:

1. **Vapi to the webhook.** Vapi sends server messages only to a public HTTPS address, so run the webhook where it
   has one (a small cloud service, or a tunnel to your machine). In the Vapi dashboard, add a Bearer Token custom
   credential holding `VAPI_WEBHOOK_TOKEN` (header `Authorization`, with the Bearer prefix), and set the
   assistant's server to the webhook with that credential:
   `"server": {"url": "https://hooks.example.com/vapi", "credentialId": "<credential id>"}`. The default
   `serverMessages` include `end-of-call-report`; if you set the list yourself, keep it there. Give the assistant
   the two tools; `tools(url, credential_id=...)` returns their definitions for its `model.tools`:

   ```python
   from ampup_memory.integrations.vapi import tools
   assistant["model"]["tools"] = tools("https://hooks.example.com/vapi", credential_id="<credential id>")
   ```

   and add the guide (`from ampup_memory.integrations import GUIDE`) to its system prompt, so it knows when to
   call them.
2. **The webhook to memory**, found as `AmpUpMemory.connect()` finds it: `AMPUP_MEMORY_URL` and
   `AMPUP_MEMORY_TOKEN`. A hosted memory takes a writer key. For a personal memory on your own machine, the URL is
   the personal server's HTTPS front, which forwards to the engine's keyed port (`serve --local --keyed-port`),
   and the key is one the local server made: `apikey create --name vapi --role reader --held --local-server
   http://127.0.0.1:8080`. **Writes from a cloud service should use a held key**: it reads as a reader does, and
   what the assistant remembers and the call sessions it records wait for your approval (`ampup-memory held
   list|approve|reject`, or Studio) before anything is searched or served (held keys need an engine newer than
   v0.2.25). A writer key (`--role writer`) writes at once; a plain reader key can search but records nothing.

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
| `for_user(user, *, email=None, name=None)` | | a copy for another user of the same tenant; on a local server, for one of your app's users, by email |
| `me()` | `GET /me` | who you are: user, groups, scope, memberships |
| `ingest(episodes)` | `POST /ingest` | every episode id; sent in batches of 500; needs an ingest or admin key |
| `remember(source, body, *, acl, document)` | `POST /remember` | `{episode_id, scope, readers}`, or `{queued, message}` |
| `forget(episode_id)` | `POST /forget` | the forgotten id |
| `search(query, k=10)` | `POST /search` | `{named, passages, hits, cursor, ...}`: what the query names and the source text that matches, then facts reached from them |
| `query(q)` | `POST /query` | a query-language result (`find`: entities, facts, count, changes, passages, schema, metrics); `q` takes `limit` and `cursor`, see [Reading every result](#reading-every-result) |
| `episode(episode_id)` | `POST /episode` | the episode's text, or `None` |
| `session(task, *, harness)` | `POST /sessions` | a `Session`: `id`, `task`, `opening` (the advice served at its start) |
| `Session.advice(question=None, *, moment, conversation)` | `POST /advice` | advice for the task or the step at hand, recorded in the session |
| `Session.end(outcome, reward, *, transcript, reason, usage, keep, graded)` | `POST /sessions/end` | `{ended, served, session_id}` |
| `end_session(session_id, outcome, reward, *, transcript, reason, task)` | `POST /sessions/end` | the same, for a session by its id |
| `sessions.append(app, session_id, messages, *, repo)` | `POST /turns` | keeps a session's messages, word for word: `{first_seq, last_seq, stored, duplicates, messages}`; safe to send again. For trying out: the server refuses it unless `AMPUP_MEMORY_APPEND_TURNS=1` is set there |
| `sessions.list(*, app, since, limit, offset)` | `POST /turns/sessions` | `{sessions, more}`: the user's own, the latest first |
| `sessions.get(session_id, *, app, from_seq, kind, limit)` | `POST /turns/read` | `{turns, next_seq, next_kind}`: its messages in order |
| `sessions.search(query, *, app, session_id, role, since, until, limit)` | `POST /turns/search` | `{turns, partial}`: the messages that match |
| `sessions.forget(app, session_id, seq=None)` | `POST /turns/forget` | whether it is forgotten: with `seq`, false where there is no such message; a session always is, from then on |
| `advice(question)` | `POST /advice` | advice outside any session |
| `call_tool(name, arguments)` | `POST /mcp` | one of the server's MCP tools (`start_session`, `get_advice`, `search_memory`, ...): its text |
| `reward(run_id, reward, reason=None)` | `POST /runs/reward` | the id; rewards an ended session (written within a minute of its end) or a run |
| `tenants.ensure(tenant, name=None)` | `PUT /tenants/{tenant}` | `{tenant, org, created}` |
| `tenants.get(tenant)` | `GET /tenants/{tenant}` | `{tenant, org, created_at, limits, usage}`; 404 if unknown |
| `tenants.list(after=None, limit=None)` | `GET /tenants` | a page of the platform's tenants with usage (up to 500) |
| `tenants.delete(tenant)` | `DELETE /tenants/{tenant}` | purges the tenant; `{purging: true}` while it runs |
| `tenants.forget_user(tenant, user)` | `POST /tenants/{tenant}/users/{user}/forget` | forgets the user and what they wrote |
| `AsyncAmpUpMemory`, `AsyncMemory` | | the async clients: the same methods, awaited (see [Async](#async)) |
| `micros(datetime)` | | `occurred_at` in microseconds since the epoch |

Every failure raises `AmpUpMemoryError` with `status`, `message` and, on a 429, `retry_after` (seconds). An error
the server reports inside a row (a bad query, say) raises it too, with status 200; a server that can't be reached or
doesn't answer in time raises it with status 0, the underlying `httpx` error as its `__cause__`.

The TypeScript client with the same methods is [`ampup-memory`](https://github.com/A79-ai/ampup-memory/tree/main/clients/sdk/typescript).

## License

Apache-2.0.

## Versions

Beta. Every merged change to the SDKs is released as a patch version, and a patch version doesn't break code that uses
what this README documents. A breaking change raises the minor version (0.3 to 0.4), so `ampup-memory~=0.3.0` is safe to
follow.
