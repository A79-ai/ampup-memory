"""AmpUp Memory for LangGraph agents (`pip install "ampup-memory[langgraph]"`), as middleware for
`langchain.agents.create_agent`, LangGraph's prebuilt agent since LangGraph 1.0.

    memory = LangGraphMemory()
    agent = create_agent(model, tools=[...], middleware=[memory])  # adds search_memory and remember_memory
    with memory:  # ends the session with its transcript on the way out (async with in async code)
        agent.invoke({"messages": [{"role": "user", "content": "..."}]})

On a user's new message, the session starts (on the first) and advice is asked for; every model call of the turn
gets the guide and what memory had added to its system message. The agent's last answer goes into the transcript.
"""

from __future__ import annotations

from collections.abc import Awaitable, Callable
from typing import Any

from langchain.agents.middleware import AgentMiddleware, AgentState, ModelRequest, ModelResponse
from langchain_core.messages import AIMessage, AnyMessage, HumanMessage, SystemMessage
from langchain_core.tools import BaseTool, StructuredTool
from langgraph.runtime import Runtime

from ampup_memory.client import AmpUpMemory
from ampup_memory.integrations._core import GUIDE, REMEMBER_DESCRIPTION, SEARCH_DESCRIPTION, Conversation


class LangGraphMemory(AgentMiddleware):
    """One conversation's memory for a `create_agent` agent: pass it in `middleware`."""

    def __init__(
        self,
        memory: AmpUpMemory | None = None,
        *,
        harness: str = "langgraph",
        thread: str | None = None,
        keep: bool = True,
    ) -> None:
        super().__init__()
        self.conversation = c = Conversation(memory, harness=harness, thread=thread, keep=keep)
        self.tools: list[BaseTool] = [
            StructuredTool.from_function(
                func=c.search, coroutine=c.asearch, name="search_memory", description=SEARCH_DESCRIPTION
            ),
            StructuredTool.from_function(
                func=c.remember, coroutine=c.aremember, name="remember_memory", description=REMEMBER_DESCRIPTION
            ),
        ]

    @property
    def name(self) -> str:
        return "AmpUpMemory"

    def wrap_model_call(
        self, request: ModelRequest[Any], handler: Callable[[ModelRequest[Any]], ModelResponse[Any]]
    ) -> Any:
        prompt = _last_user_text(request.messages)
        block = self.conversation.recall(prompt) if prompt else self.conversation.context
        return handler(_with_memory(request, block))

    async def awrap_model_call(
        self, request: ModelRequest[Any], handler: Callable[[ModelRequest[Any]], Awaitable[ModelResponse[Any]]]
    ) -> Any:
        prompt = _last_user_text(request.messages)
        block = await self.conversation.arecall(prompt) if prompt else self.conversation.context
        return await handler(_with_memory(request, block))

    def after_agent(self, state: AgentState[Any], runtime: Runtime[Any]) -> dict[str, Any] | None:
        for m in reversed(state["messages"]):
            if isinstance(m, AIMessage):
                self.conversation.did(m.text)
                break
        return None

    async def aafter_agent(self, state: AgentState[Any], runtime: Runtime[Any]) -> dict[str, Any] | None:
        return self.after_agent(state, runtime)

    def end(
        self, outcome: str | None = None, reward: float | None = None, reason: str | None = None
    ) -> dict[str, Any] | None:
        """End the session (once): its transcript, what came of it and, if known, a reward from -1 to 1."""
        return self.conversation.end(outcome, reward, reason)

    async def aend(
        self, outcome: str | None = None, reward: float | None = None, reason: str | None = None
    ) -> dict[str, Any] | None:
        return await self.conversation.aend(outcome, reward, reason)

    def __enter__(self) -> LangGraphMemory:  # noqa: PYI034 (typing.Self needs 3.11)
        return self

    def __exit__(self, *exc: object) -> None:
        self.end()

    async def __aenter__(self) -> LangGraphMemory:  # noqa: PYI034
        return self

    async def __aexit__(self, *exc: object) -> None:
        await self.aend()


def _with_memory(request: ModelRequest[Any], block: str) -> ModelRequest[Any]:
    extra = "\n\n".join(p for p in (GUIDE, block) if p)
    base = request.system_message.text if request.system_message is not None else ""
    return request.override(system_message=SystemMessage(content="\n\n".join(p for p in (base, extra) if p)))


def _last_user_text(messages: list[AnyMessage]) -> str:
    for m in reversed(messages):
        if isinstance(m, HumanMessage):
            return m.text
    return ""
