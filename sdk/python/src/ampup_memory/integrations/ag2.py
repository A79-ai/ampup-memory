"""AmpUp Memory for AG2 (`pip install "ampup-memory[ag2]"`), as an AG2 plugin.

    memory = AG2Memory()
    agent = Agent("assistant", prompt="...", config=config, plugins=[memory])  # adds search_memory and remember_memory
    async with memory:  # ends the session with its transcript on the way out (with in sync code)
        reply = await agent.ask("...")
        reply = await reply.ask("...")  # the same conversation

One object per conversation. An agent that serves many conversations takes it per call instead:
`await agent.ask("...", plugins=[memory])`.

The plugin brings `search_memory` and `remember_memory` as tools and a middleware that does what the AmpUp Memory
plugin's hooks do: on each turn (a user's message) the session starts (on the first) and advice is asked for, every
model call of the turn gets the guide and what memory had in its system prompt, and the turn's answer goes into the
transcript.
"""

from __future__ import annotations

from typing import Any

from ag2 import Context, Plugin, tool
from ag2.events import BaseEvent, ModelRequest, ModelResponse, TextInput
from ag2.middleware import AgentTurn, BaseMiddleware, Middleware

from ampup_memory.client import AmpUpMemory
from ampup_memory.integrations._core import REMEMBER_DESCRIPTION, SEARCH_DESCRIPTION, Conversation
from ampup_memory.integrations._core import context as memory_context


class AG2Memory(Plugin):
    """One conversation's memory for an AG2 agent: pass it in `plugins` (the agent's, or one call's)."""

    def __init__(
        self,
        memory: AmpUpMemory | None = None,
        *,
        harness: str = "ag2",
        thread: str | None = None,
        keep: bool = True,
    ) -> None:
        """`memory` defaults to `AmpUpMemory.connect()`. `harness` names the app in the session record; never one
        ending in ":sdk". `keep=False` keeps nothing the user says as their memory."""
        self.conversation = c = Conversation(memory, harness=harness, thread=thread, keep=keep)

        async def search_memory(query: str) -> str:
            return await c.asearch(query)

        async def remember_memory(body: str) -> str:
            return await c.aremember(body)

        self.tools = [
            tool(search_memory, description=SEARCH_DESCRIPTION),
            tool(remember_memory, description=REMEMBER_DESCRIPTION),
        ]
        super().__init__(tools=self.tools, middleware=[Middleware(_MemoryMiddleware, conversation=c)])

    def end(
        self, outcome: str | None = None, reward: float | None = None, reason: str | None = None
    ) -> dict[str, Any] | None:
        """End the session (once): its transcript, what came of it and, if known, a reward from -1 to 1."""
        return self.conversation.end(outcome, reward, reason)

    async def aend(
        self, outcome: str | None = None, reward: float | None = None, reason: str | None = None
    ) -> dict[str, Any] | None:
        return await self.conversation.aend(outcome, reward, reason)

    def __enter__(self) -> AG2Memory:  # noqa: PYI034 (typing.Self needs 3.11)
        return self

    def __exit__(self, *exc: object) -> None:
        self.end()

    async def __aenter__(self) -> AG2Memory:  # noqa: PYI034
        return self

    async def __aexit__(self, *exc: object) -> None:
        await self.aend()


class _MemoryMiddleware(BaseMiddleware):
    """Per turn: recall for the user's message, the guide and what memory had in the system prompt for every model
    call of the turn (taken out again after it), and the answer for the transcript."""

    def __init__(self, event: BaseEvent, context: Context, conversation: Conversation) -> None:
        super().__init__(event, context)
        self._c = conversation

    async def on_turn(self, call_next: AgentTurn, event: BaseEvent, context: Context) -> ModelResponse:
        prompt = _text(event)
        block = await self._c.arecall(prompt) if prompt else self._c.context
        extra = _MemoryPrompt(memory_context(block))
        context.prompt.append(extra)
        try:
            response = await call_next(event, context)
        finally:
            context.prompt[:] = [p for p in context.prompt if p is not extra]
        if response.content:
            self._c.did(response.content)
        return response


class _MemoryPrompt(str):
    """Our system prompt fragment, told apart from an equal one by identity."""


def _text(event: BaseEvent) -> str:
    """The text of a user's message (a turn the framework starts for itself has none)."""
    if not isinstance(event, ModelRequest) or event.origin != "user":
        return ""
    return " ".join(p.content for p in event.parts if isinstance(p, TextInput)).strip()
