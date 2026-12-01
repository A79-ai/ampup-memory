"""AmpUp Memory for smolagents (`pip install "ampup-memory[smolagents]"`).

    memory = SmolagentsMemory()
    agent = ToolCallingAgent(tools=[*memory.tools], model=model)  # or a CodeAgent
    with memory:  # ends the session with its transcript on the way out
        answer = memory.run(agent, "...")  # agent.run's own keyword arguments pass through

One object per conversation (a task, or the tasks of one chat run with `reset=False`). smolagents builds the system
prompt once per run, from the agent's `instructions`, and has no hook before it: `run` opens the turn (the session
starts on the first task, and advice is asked for each), runs the agent with the guide and what memory had added to
its `instructions` for that run only, and keeps the final answer for the transcript. `tools` are `search_memory` and
`remember_memory`, as smolagents `Tool`s.
"""

from __future__ import annotations

import asyncio
from typing import Any, ClassVar

from smolagents import MultiStepAgent, Tool  # type: ignore[import-untyped]

from ampup_memory.client import AmpUpMemory
from ampup_memory.integrations._core import REMEMBER_DESCRIPTION, SEARCH_DESCRIPTION, Conversation, context


class SmolagentsMemory:
    """One conversation's memory for a smolagents agent: `tools` and `run(agent, task)`."""

    def __init__(
        self,
        memory: AmpUpMemory | None = None,
        *,
        harness: str = "smolagents",
        thread: str | None = None,
        keep: bool = True,
    ) -> None:
        """`memory` defaults to `AmpUpMemory.connect()`. `harness` names the app in the session record; never one
        ending in ":sdk". `keep=False` keeps nothing the user says as their memory."""
        self.conversation = c = Conversation(memory, harness=harness, thread=thread, keep=keep)
        self.tools: list[Tool] = [_SearchTool(c), _RememberTool(c)]

    def run(self, agent: MultiStepAgent, task: str, **kwargs: Any) -> Any:
        """`agent.run(task, **kwargs)` with memory: recall for the task, the guide and what memory had in the
        agent's instructions for this run, and the final answer kept for the transcript. Not for `stream=True`."""
        block = self.conversation.recall(task)
        base: str | None = agent.instructions
        agent.instructions = "\n\n".join(p for p in (base, context(block)) if p)
        try:
            out = agent.run(task, **kwargs)
        finally:
            agent.instructions = base
        answer = getattr(out, "output", out)  # a RunResult with return_full_result=True
        if answer is not None:
            self.conversation.did(answer if isinstance(answer, str) else str(answer))
        return out

    async def arun(self, agent: MultiStepAgent, task: str, **kwargs: Any) -> Any:
        """`run` off the event loop (smolagents agents run synchronously)."""
        return await asyncio.to_thread(self.run, agent, task, **kwargs)

    def end(
        self, outcome: str | None = None, reward: float | None = None, reason: str | None = None
    ) -> dict[str, Any] | None:
        """End the session (once): its transcript, what came of it and, if known, a reward from -1 to 1."""
        return self.conversation.end(outcome, reward, reason)

    async def aend(
        self, outcome: str | None = None, reward: float | None = None, reason: str | None = None
    ) -> dict[str, Any] | None:
        return await self.conversation.aend(outcome, reward, reason)

    def __enter__(self) -> SmolagentsMemory:  # noqa: PYI034 (typing.Self needs 3.11)
        return self

    def __exit__(self, *exc: object) -> None:
        self.end()

    async def __aenter__(self) -> SmolagentsMemory:  # noqa: PYI034
        return self

    async def __aexit__(self, *exc: object) -> None:
        await self.aend()


class _SearchTool(Tool):  # type: ignore[misc]
    name = "search_memory"
    description = SEARCH_DESCRIPTION
    inputs: ClassVar[dict[str, dict[str, str]]] = {"query": {"type": "string", "description": "Words to search for"}}
    output_type = "string"

    def __init__(self, conversation: Conversation) -> None:
        super().__init__()
        self.conversation = conversation

    def forward(self, query: str) -> str:
        return self.conversation.search(query)


class _RememberTool(Tool):  # type: ignore[misc]
    name = "remember_memory"
    description = REMEMBER_DESCRIPTION
    inputs: ClassVar[dict[str, dict[str, str]]] = {"body": {"type": "string", "description": "What to remember"}}
    output_type = "string"

    def __init__(self, conversation: Conversation) -> None:
        super().__init__()
        self.conversation = conversation

    def forward(self, body: str) -> str:
        return self.conversation.remember(body)
