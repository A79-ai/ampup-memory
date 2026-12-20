"""The ways programs drive the Claude Agent SDK, each wired as a customer would wire AmpUp Memory: `ClaudeAgentMemory`
for the session and `ampup_memory.tracing.instrument()` for traces. Each ends with the program's own grade.

Every scenario uses one in-process tool (`lookup_price`, which fails for an unknown SKU) on Haiku, so a run is cheap
and has a tool error to account for.
"""

from __future__ import annotations

import asyncio
from collections.abc import AsyncIterator, Awaitable, Callable
from typing import Any

from ampup_memory import AmpUpMemory
from ampup_memory.integrations.claude_agent_sdk import ClaudeAgentMemory
from claude_agent_sdk import (
    AgentDefinition,
    ClaudeAgentOptions,
    ClaudeSDKClient,
    ResultMessage,
    create_sdk_mcp_server,
    query,
    tool,
)

PRICES = {"A-1": 1250, "B-2": 399}
NO_BUILTINS = ["Bash", "Read", "Write", "Edit", "Glob", "Grep", "WebFetch", "WebSearch", "NotebookEdit"]


@tool("lookup_price", "The price in cents of one product by its SKU.", {"sku": str})
async def lookup_price(args: dict[str, Any]) -> dict[str, Any]:
    if args["sku"] not in PRICES:
        return {"content": [{"type": "text", "text": f"no product {args['sku']}"}], "is_error": True}
    return {"content": [{"type": "text", "text": str(PRICES[args["sku"]])}]}


@tool("ship_quote", "A shipping quote in cents for a SKU.", {"sku": str})
async def ship_quote(args: dict[str, Any]) -> dict[str, Any]:
    raise RuntimeError(f"the shipping service is down (asked for {args['sku']})")


CHECKER = AgentDefinition(
    description="Double-checks one SKU's price with lookup_price.",
    prompt="Look up the SKU you are given with lookup_price and report the price.",
    tools=["mcp__shop__lookup_price"],
    model="haiku",
)


def _options(memory: ClaudeAgentMemory, **extra: Any) -> ClaudeAgentOptions:
    return memory.options(
        model="haiku",
        system_prompt="You are a careful shop assistant.",
        mcp_servers={"shop": create_sdk_mcp_server("shop", tools=[lookup_price, ship_quote])},
        allowed_tools=["mcp__shop__lookup_price", "mcp__shop__ship_quote", "Task", "Agent"],
        disallowed_tools=NO_BUILTINS,
        agents={"checker": CHECKER},
        **extra,
    )


async def _drain(stream: AsyncIterator[Any]) -> list[str]:
    """The session ids of the results a stream gave."""
    out = []
    async for m in stream:
        if isinstance(m, ResultMessage):
            out.append(m.session_id)
    return out


async def oneshot(mem: str) -> None:
    """One `query()` with a string prompt."""
    memory = ClaudeAgentMemory(AmpUpMemory(mem, None))
    await _drain(query(prompt="Use lookup_price for A-1 and C-3 (one call each), then give the total in dollars "
                       "of the ones that exist.", options=_options(memory)))
    await memory.end("correct", 1.0, "the program checked the total")


async def client_two_queries(mem: str) -> None:
    """One `ClaudeSDKClient`, two prompts, one after the other's answer."""
    memory = ClaudeAgentMemory(AmpUpMemory(mem, None))
    async with ClaudeSDKClient(options=_options(memory)) as client:
        await client.query("What does A-1 cost? Use lookup_price.")
        await _drain(client.receive_response())
        await client.query("And B-2? Use lookup_price.")
        await _drain(client.receive_response())
    await memory.end("correct", 1.0, "both prices right")


async def streaming_input(mem: str) -> None:
    """One `query()` fed two user messages from an async generator, the second after the first's result."""
    memory = ClaudeAgentMemory(AmpUpMemory(mem, None))
    gate = asyncio.Event()

    async def prompts() -> AsyncIterator[dict[str, Any]]:
        yield {"type": "user", "message": {"role": "user", "content": "What does A-1 cost? Use lookup_price."},
               "parent_tool_use_id": None, "session_id": ""}
        await gate.wait()
        yield {"type": "user", "message": {"role": "user", "content": "And C-3? Use lookup_price."},
               "parent_tool_use_id": None, "session_id": ""}

    results = 0
    async for m in query(prompt=prompts(), options=_options(memory)):
        if isinstance(m, ResultMessage):
            results += 1
            if results == 1:
                gate.set()
            else:
                break
    await memory.end("correct", 1.0, "both answered")


async def subagent_foreground(mem: str) -> None:
    """A sub-agent the main agent waits for."""
    memory = ClaudeAgentMemory(AmpUpMemory(mem, None))
    await _drain(query(prompt="Ask the checker sub-agent for B-2's price and wait for its answer (do not run it in "
                       "the background), then tell me the price in dollars.", options=_options(memory)))
    await memory.end("correct", 1.0, "price right")


async def subagent_background(mem: str) -> None:
    """A sub-agent run in the background: Claude Code answers before it finishes, then answers again after it."""
    memory = ClaudeAgentMemory(AmpUpMemory(mem, None))
    async with ClaudeSDKClient(options=_options(memory)) as client:
        await client.query("Start the checker sub-agent on B-2 in the background, then without waiting use "
                           "lookup_price on A-1 and tell me its price.")
        await _drain(client.receive_response())
    await memory.end("correct", 1.0, "A-1 right")


async def tool_raises(mem: str) -> None:
    """An in-process tool whose handler raises."""
    memory = ClaudeAgentMemory(AmpUpMemory(mem, None))
    await _drain(query(prompt="Get a shipping quote for A-1 with ship_quote. If it fails, say so.",
                       options=_options(memory)))
    await memory.end("failed", -1.0, "no quote")


async def resume(mem: str) -> None:
    """Two `query()` runs, the second resuming the first's session, each with its own memory, as two processes."""
    first = ClaudeAgentMemory(AmpUpMemory(mem, None))
    ids = await _drain(query(prompt="What does A-1 cost? Use lookup_price.", options=_options(first)))
    await first.end("correct", 1.0, "first answer right")
    second = ClaudeAgentMemory(AmpUpMemory(mem, None))
    await _drain(query(prompt="And B-2? Use lookup_price.", options=_options(second, resume=ids[-1])))
    await second.end("correct", 1.0, "second answer right")


async def resume_fork(mem: str) -> None:
    """`resume`, the second run forking the first's session (`fork_session`): a new session whose transcript starts
    with a copy of the first's."""
    first = ClaudeAgentMemory(AmpUpMemory(mem, None))
    ids = await _drain(query(prompt="What does A-1 cost? Use lookup_price.", options=_options(first)))
    await first.end("correct", 1.0, "first answer right")
    second = ClaudeAgentMemory(AmpUpMemory(mem, None))
    opts = _options(second, resume=ids[-1], fork_session=True)
    await _drain(query(prompt="And B-2? Use lookup_price.", options=opts))
    await second.end("correct", 1.0, "second answer right")


SCENARIOS: dict[str, Callable[[str], Awaitable[None]]] = {
    "oneshot": oneshot,
    "client_two_queries": client_two_queries,
    "streaming_input": streaming_input,
    "subagent_foreground": subagent_foreground,
    "subagent_background": subagent_background,
    "tool_raises": tool_raises,
    "resume": resume,
    "resume_fork": resume_fork,
}
