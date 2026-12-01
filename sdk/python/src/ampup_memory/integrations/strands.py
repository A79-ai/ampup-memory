"""AmpUp Memory for Strands Agents (`pip install "ampup-memory[strands]"`), as a Strands plugin.

    memory = StrandsMemory()
    agent = Agent(model=model, system_prompt="...", plugins=[memory])  # adds search_memory and remember_memory
    with memory:  # ends the session with its transcript on the way out (async with in async code)
        agent("...")

One object per conversation (a Strands `Agent` holds one conversation's messages). On a user's new message the
session starts (on the first) and advice is asked for, and every model call of the turn gets the guide and what
memory had appended to its system prompt (an `InvokeModelStage.Input` middleware, so the agent's own system prompt
is never changed). An `AfterInvocationEvent` hook keeps the agent's answer for the transcript.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Any

from strands import tool
from strands.hooks import AfterInvocationEvent
from strands.middleware.stages import InvokeModelContext, InvokeModelStage
from strands.plugins import Plugin, hook
from strands.types.content import Messages, SystemPrompt

from ampup_memory.client import AmpUpMemory
from ampup_memory.integrations._core import REMEMBER_DESCRIPTION, SEARCH_DESCRIPTION, Conversation, context

if TYPE_CHECKING:
    from strands import Agent


class StrandsMemory(Plugin):
    """One conversation's memory for a Strands agent: pass it in `plugins`."""

    name = "ampup-memory"

    def __init__(
        self,
        memory: AmpUpMemory | None = None,
        *,
        harness: str = "strands",
        thread: str | None = None,
        keep: bool = True,
    ) -> None:
        """`memory` defaults to `AmpUpMemory.connect()`. `harness` names the app in the session record; never one
        ending in ":sdk". `keep=False` keeps nothing the user says as their memory."""
        self.conversation = c = Conversation(memory, harness=harness, thread=thread, keep=keep)
        super().__init__()

        @tool(name="search_memory", description=SEARCH_DESCRIPTION)
        async def search_memory(query: str) -> str:
            """Search AmpUp Memory.

            Args:
                query: Words to search for.
            """
            return await c.asearch(query)

        @tool(name="remember_memory", description=REMEMBER_DESCRIPTION)
        async def remember_memory(body: str) -> str:
            """Remember something in AmpUp Memory.

            Args:
                body: What to remember.
            """
            return await c.aremember(body)

        self._tools.extend([search_memory, remember_memory])

    def init_agent(self, agent: Agent) -> None:
        agent.add_middleware(InvokeModelStage.Input, self._with_memory)

    async def _with_memory(self, ctx: InvokeModelContext) -> InvokeModelContext:
        prompt = _last_user_text(ctx.messages)
        block = await self.conversation.arecall(prompt) if prompt else self.conversation.context
        return ctx.replace(system_prompt=_append(ctx.system_prompt, context(block)))

    @hook
    def _keep_answer(self, event: AfterInvocationEvent) -> None:
        if event.result is not None:
            self.conversation.did(str(event.result))

    def end(
        self, outcome: str | None = None, reward: float | None = None, reason: str | None = None
    ) -> dict[str, Any] | None:
        """End the session (once): its transcript, what came of it and, if known, a reward from -1 to 1."""
        return self.conversation.end(outcome, reward, reason)

    async def aend(
        self, outcome: str | None = None, reward: float | None = None, reason: str | None = None
    ) -> dict[str, Any] | None:
        return await self.conversation.aend(outcome, reward, reason)

    def __enter__(self) -> StrandsMemory:  # noqa: PYI034 (typing.Self needs 3.11)
        return self

    def __exit__(self, *exc: object) -> None:
        self.end()

    async def __aenter__(self) -> StrandsMemory:  # noqa: PYI034
        return self

    async def __aexit__(self, *exc: object) -> None:
        await self.aend()


def _append(system: SystemPrompt, extra: str) -> SystemPrompt:
    if isinstance(system, list):
        return [*system, {"text": extra}]
    return "\n\n".join(p for p in (system, extra) if p)


def _last_user_text(messages: Messages) -> str:
    """The text of the last user message that has any (tool results come back as user messages without text)."""
    for m in reversed(messages):
        if m["role"] == "user":
            text = " ".join(str(b["text"]) for b in m["content"] if "text" in b).strip()
            if text:
                return text
    return ""
