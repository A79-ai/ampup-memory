"""AmpUp Memory for Pydantic AI (`pip install "ampup-memory[pydantic-ai]"`).

    agent = Agent(model, deps_type=PydanticAIMemory, capabilities=[MemoryCapability()])
    memory = PydanticAIMemory()  # one per conversation, passed as the run's deps
    async with memory:  # ends the session with its transcript on the way out
        result = await agent.run("...", deps=memory)

The agent is made once; the conversation's memory travels in `deps`: a `PydanticAIMemory`, or deps of your own with
one as their `memory` attribute. `MemoryCapability` brings three things, each also usable alone:

- `memory_instructions`, a dynamic instruction: on a user's new prompt the session starts (on the first) and advice
  is asked for, and every model request of the run gets the guide and what memory had;
- `memory_toolset`: `search_memory` and `remember_memory`;
- the run's output, kept for the transcript (without the capability: `memory.did(str(result.output))`).
"""

from __future__ import annotations

from collections.abc import Sequence
from dataclasses import dataclass
from typing import Any

from pydantic_ai import RunContext
from pydantic_ai.capabilities import AbstractCapability
from pydantic_ai.run import AgentRunResult
from pydantic_ai.toolsets import FunctionToolset

from ampup_memory.client import AmpUpMemory
from ampup_memory.integrations._core import REMEMBER_DESCRIPTION, SEARCH_DESCRIPTION, Conversation, context


class PydanticAIMemory:
    """One conversation's memory, for an agent run's `deps` (or as your deps' `memory` attribute)."""

    def __init__(
        self,
        memory: AmpUpMemory | None = None,
        *,
        harness: str = "pydantic-ai",
        thread: str | None = None,
        keep: bool = True,
    ) -> None:
        """`memory` defaults to `AmpUpMemory.connect()`. `harness` names the app in the session record; never one
        ending in ":sdk". `keep=False` keeps nothing the user says as their memory."""
        self.conversation = Conversation(memory, harness=harness, thread=thread, keep=keep)

    def did(self, text: str) -> None:
        """The agent's answer in this turn, for the transcript (`MemoryCapability` keeps it on its own)."""
        self.conversation.did(text)

    async def end(
        self, outcome: str | None = None, reward: float | None = None, reason: str | None = None
    ) -> dict[str, Any] | None:
        """End the session (once): its transcript, what came of it and, if known, a reward from -1 to 1."""
        return await self.conversation.aend(outcome, reward, reason)

    async def __aenter__(self) -> PydanticAIMemory:  # noqa: PYI034 (typing.Self needs 3.11)
        return self

    async def __aexit__(self, *exc: object) -> None:
        await self.end()


def conversation_of(ctx: RunContext[Any]) -> Conversation | None:
    """The conversation a run's deps carry: deps that are a `PydanticAIMemory`, or have one as `memory`."""
    deps = ctx.deps
    m = deps if isinstance(deps, PydanticAIMemory) else getattr(deps, "memory", None)
    return m.conversation if isinstance(m, PydanticAIMemory) else None


async def memory_instructions(ctx: RunContext[Any]) -> str:
    """A dynamic instruction: the guide and what memory has for the run's prompt ("" without memory in deps)."""
    c = conversation_of(ctx)
    if c is None:
        return ""
    prompt = _prompt_text(ctx.prompt)
    block = await c.arecall(prompt) if prompt else c.context
    return context(block)


async def search_memory(ctx: RunContext[Any], query: str) -> str:
    c = conversation_of(ctx)
    return await c.asearch(query) if c else "AmpUp Memory isn't set up for this run (no PydanticAIMemory in deps)."


async def remember_memory(ctx: RunContext[Any], body: str) -> str:
    c = conversation_of(ctx)
    return await c.aremember(body) if c else "AmpUp Memory isn't set up for this run (no PydanticAIMemory in deps)."


search_memory.__doc__ = f"{SEARCH_DESCRIPTION}\n\nArgs:\n    query: Words to search for."
remember_memory.__doc__ = f"{REMEMBER_DESCRIPTION}\n\nArgs:\n    body: What to remember."

memory_toolset: FunctionToolset[Any] = FunctionToolset([search_memory, remember_memory])


@dataclass
class MemoryCapability(AbstractCapability[Any]):
    """`memory_instructions`, `memory_toolset` and the run's output for the transcript, in one capability."""

    @classmethod
    def get_serialization_name(cls) -> str | None:
        return None  # takes callables: not spec-serializable

    def get_instructions(self) -> Any:
        return memory_instructions

    def get_toolset(self) -> Any:
        return memory_toolset

    async def after_run(self, ctx: RunContext[Any], *, result: AgentRunResult[Any]) -> AgentRunResult[Any]:
        c = conversation_of(ctx)
        if c is not None and result.output is not None:
            c.did(result.output if isinstance(result.output, str) else str(result.output))
        return result


def _prompt_text(prompt: str | Sequence[Any] | None) -> str:
    if isinstance(prompt, str):
        return prompt
    return " ".join(p for p in prompt or () if isinstance(p, str))
