"""AmpUp Memory for Agno agents (`pip install "ampup-memory[agno]"`), on Agno's run hooks.

    memory = AgnoMemory()
    agent = Agent(model=Gemini(id="gemini-2.5-flash"), **memory.agent_kwargs(instructions="...", tools=[...]))
    with memory:  # ends every session's memory session with its transcript on the way out
        agent.run("...", session_id="chat-1")

One object serves an agent and every Agno session it runs: each `session_id` is its own memory session. The parts
`agent_kwargs()` wires, each also usable alone:

- `pre_hook` (`pre_hooks`): on a user's new message the memory session starts (on the first) and advice is asked
  for;
- `instructions(base)` (`instructions`): a dynamic instruction that adds the guide and what memory had to the
  system message, after `base` (yours);
- `post_hook` (`post_hooks`): keeps the agent's answer for the transcript;
- `tools`: `search_memory` and `remember_memory`.

`apre_hook` and `apost_hook` are the hooks for `arun()` (`agent_kwargs(arun=True)`), so a slow memory doesn't stall
the event loop. Agno has no end of a session: `end(session_id)` ends one, and `end_all()` (or leaving the `with`)
ends every one still open.
"""

from __future__ import annotations

import asyncio
from collections.abc import Callable
from typing import Any

from agno.run import RunContext
from agno.run.agent import RunInput, RunOutput
from agno.session import AgentSession
from agno.tools import tool
from agno.tools.function import Function

from ampup_memory.client import AmpUpMemory
from ampup_memory.integrations._core import (
    REMEMBER_DESCRIPTION,
    SEARCH_DESCRIPTION,
    Conversation,
    Conversations,
    context,
)


class AgnoMemory:
    """AmpUp Memory for an Agno agent: `agent_kwargs()`, or `pre_hook`, `instructions()`, `post_hook` and `tools`,
    sharing one memory session per Agno session."""

    def __init__(self, memory: AmpUpMemory | None = None, *, harness: str = "agno", keep: bool = True) -> None:
        """`memory` defaults to `AmpUpMemory.connect()`. `harness` names the app in each session record; never one
        ending in ":sdk". `keep=False` keeps nothing the user says as their memory."""
        self.conversations = Conversations(memory, harness=harness, keep=keep)

        @tool(name="search_memory", description=SEARCH_DESCRIPTION)
        def search_memory(query: str, run_context: RunContext) -> str:
            """
            Args:
                query: Words to search for.
            """
            return self.conversation(run_context.session_id).search(query)

        @tool(name="remember_memory", description=REMEMBER_DESCRIPTION)
        def remember_memory(body: str, run_context: RunContext) -> str:
            """
            Args:
                body: What to remember.
            """
            return self.conversation(run_context.session_id).remember(body)

        self.tools: list[Function] = [search_memory, remember_memory]

    def conversation(self, session_id: str) -> Conversation:
        """The memory session of an Agno session."""
        return self.conversations.get(session_id)

    def agent_kwargs(
        self,
        *,
        instructions: str | list[str] | None = None,
        tools: list[Any] | None = None,
        pre_hooks: list[Any] | None = None,
        post_hooks: list[Any] | None = None,
        arun: bool = False,
        **kwargs: Any,
    ) -> dict[str, Any]:
        """`Agent(...)` keyword arguments with memory added to any you pass: `instructions` (yours first),
        `tools`, `pre_hooks` and `post_hooks` (the async hooks with `arun=True`, for an agent run by `arun()`)."""
        return {
            **kwargs,
            "instructions": self.instructions(instructions),
            "tools": [*(tools or []), *self.tools],
            "pre_hooks": [*(pre_hooks or []), self.apre_hook if arun else self.pre_hook],
            "post_hooks": [*(post_hooks or []), self.apost_hook if arun else self.post_hook],
        }

    def instructions(self, base: str | list[str] | None = None) -> Callable[[RunContext], list[str]]:
        """A dynamic instruction: `base`, then the guide and what memory had for the session's latest message."""
        mine = [base] if isinstance(base, str) else list(base or [])

        def with_memory(run_context: RunContext) -> list[str]:
            return [*mine, context(self.conversation(run_context.session_id).context)]

        return with_memory

    def pre_hook(self, run_input: RunInput, session: AgentSession) -> None:
        """Opens the turn: the session starts on the first message, and advice is asked for each."""
        prompt = run_input.input_content_string()
        if prompt:
            self.conversation(session.session_id).recall(prompt)

    async def apre_hook(self, run_input: RunInput, session: AgentSession) -> None:
        prompt = run_input.input_content_string()
        if prompt:
            await self.conversation(session.session_id).arecall(prompt)

    def post_hook(self, run_output: RunOutput, session: AgentSession) -> None:
        """Keeps the agent's answer for the transcript."""
        if run_output.content is not None:
            content = run_output.content
            self.conversation(session.session_id).did(content if isinstance(content, str) else str(content))

    async def apost_hook(self, run_output: RunOutput, session: AgentSession) -> None:
        self.post_hook(run_output, session)

    def end(
        self, session_id: str, outcome: str | None = None, reward: float | None = None, reason: str | None = None
    ) -> dict[str, Any] | None:
        """End an Agno session's memory session (once): its transcript, what came of it and, if known, a reward
        from -1 to 1. Its next run opens a new one."""
        c = self.conversations.pop(session_id)
        return c.end(outcome, reward, reason) if c is not None else None

    async def aend(
        self, session_id: str, outcome: str | None = None, reward: float | None = None, reason: str | None = None
    ) -> dict[str, Any] | None:
        c = self.conversations.pop(session_id)
        return await c.aend(outcome, reward, reason) if c is not None else None

    def end_all(self) -> None:
        """End every memory session still open (the app shutting down)."""
        self.conversations.end_all()

    def __enter__(self) -> AgnoMemory:  # noqa: PYI034 (typing.Self needs 3.11)
        return self

    def __exit__(self, *exc: object) -> None:
        self.end_all()

    async def __aenter__(self) -> AgnoMemory:  # noqa: PYI034
        return self

    async def __aexit__(self, *exc: object) -> None:
        await asyncio.to_thread(self.end_all)
