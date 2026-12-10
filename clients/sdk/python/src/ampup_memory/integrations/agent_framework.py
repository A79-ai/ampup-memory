"""AmpUp Memory for Microsoft Agent Framework (`pip install "ampup-memory[agent-framework]"`), as a context provider.

    memory = AgentFrameworkMemory()
    agent = Agent(client, instructions="...", context_providers=[memory])  # adds search_memory and remember_memory
    session = agent.create_session()
    async with memory:  # ends every open memory session with its transcript on the way out
        result = await agent.run("...", session=session)
        await memory.end(session)  # or end one conversation's memory session yourself

One object serves every `AgentSession` the agent runs: each is its own memory session, keyed by its `session_id`.
Before each run, the user's new message starts the memory session (on the first) and asks for advice, and the run
gets the guide and what memory had as instructions, and `search_memory` and `remember_memory` as tools. After it, the
agent's answer goes into the transcript. Agent Framework has no end of a session: `end(session)` ends one, and
`end_all()` (or leaving `with`) every one still open. A run without a session is a conversation of its own, open
until then.
"""

from __future__ import annotations

import asyncio
from typing import Any

from agent_framework import AgentSession, ContextProvider, FunctionTool, SessionContext, SupportsAgentRun, tool

from ampup_memory.client import AmpUpMemory
from ampup_memory.integrations._core import (
    REMEMBER_DESCRIPTION,
    SEARCH_DESCRIPTION,
    Conversation,
    Conversations,
)
from ampup_memory.integrations._core import context as memory_context


class AgentFrameworkMemory(ContextProvider):
    """AmpUp Memory for an Agent Framework agent: pass it in `context_providers`."""

    def __init__(
        self,
        memory: AmpUpMemory | None = None,
        *,
        harness: str = "agent-framework",
        keep: bool = True,
        source_id: str = "ampup_memory",
    ) -> None:
        """`memory` defaults to `AmpUpMemory.connect()`. `harness` names the app in each session record; never one
        ending in ":sdk". `keep=False` keeps nothing the user says as their memory."""
        super().__init__(source_id)
        self.conversations = Conversations(memory, harness=harness, keep=keep)

    def conversation(self, session: AgentSession) -> Conversation:
        """The memory session of an agent session (opened on its first message)."""
        return self.conversations.get(session.session_id)

    def tools(self, session: AgentSession) -> list[FunctionTool]:
        """`search_memory` and `remember_memory` for one agent session (`before_run` adds them to each run)."""
        c = self.conversation(session)

        async def search_memory(query: str) -> str:
            return await c.asearch(query)

        async def remember_memory(body: str) -> str:
            return await c.aremember(body)

        return [
            tool(search_memory, name="search_memory", description=SEARCH_DESCRIPTION),
            tool(remember_memory, name="remember_memory", description=REMEMBER_DESCRIPTION),
        ]

    async def before_run(
        self,
        *,
        agent: SupportsAgentRun,
        session: AgentSession,
        context: SessionContext,
        state: dict[str, Any],
    ) -> None:
        c = self.conversation(session)
        prompt = " ".join(m.text for m in context.input_messages if m.role == "user").strip()
        block = await c.arecall(prompt) if prompt else c.context
        context.extend_instructions(self.source_id, memory_context(block))
        context.extend_tools(self.source_id, self.tools(session))

    async def after_run(
        self,
        *,
        agent: SupportsAgentRun,
        session: AgentSession,
        context: SessionContext,
        state: dict[str, Any],
    ) -> None:
        if context.response is not None and context.response.text:
            self.conversation(session).did(context.response.text)

    async def end(
        self, session: AgentSession, outcome: str | None = None, reward: float | None = None, reason: str | None = None
    ) -> dict[str, Any] | None:
        """End `session`'s memory session (once): its transcript, what came of it and, if known, a reward from -1
        to 1. The session's next message opens a new one."""
        c = self.conversations.pop(session.session_id)
        return await c.aend(outcome, reward, reason) if c else None

    def end_all(self) -> None:
        """End every memory session still open (the app shutting down)."""
        self.conversations.end_all()

    def __enter__(self) -> AgentFrameworkMemory:  # noqa: PYI034 (typing.Self needs 3.11)
        return self

    def __exit__(self, *exc: object) -> None:
        self.end_all()

    async def __aenter__(self) -> AgentFrameworkMemory:  # noqa: PYI034
        return self

    async def __aexit__(self, *exc: object) -> None:
        await asyncio.to_thread(self.end_all)
