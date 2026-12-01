"""AmpUp Memory for agents on Amazon Bedrock AgentCore Runtime (`pip install "ampup-memory[bedrock-agentcore]"`).

    from strands import Agent, tool

    memory = AgentCoreMemory()
    app = BedrockAgentCoreApp(lifespan=memory.lifespan)  # ends open memory sessions when the app stops

    @app.entrypoint
    @memory.entrypoint  # under @app.entrypoint: recalls before your handler runs, keeps what it returns
    def invoke(payload, context):
        agent = Agent(model=model, system_prompt=f"...\\n\\n{memory.instructions}",
                      tools=[tool(t) for t in memory.tools])
        return str(agent(payload["prompt"]))

    app.run()

Each AgentCore runtime session (the `X-Amzn-Bedrock-AgentCore-Runtime-Session-Id` the caller sends) is one memory
session, whatever framework the handler runs. `entrypoint` wraps the handler: on each invocation the user's message
(`payload["prompt"]`, or `prompt_key`) opens a turn, so the memory session starts (on the first) and advice is asked
for before the handler runs; what the handler returns goes into the transcript. Inside the handler,
`memory.instructions` is the guide and what memory had, for the model's system prompt, and `memory.tools` are
`search_memory` and `remember_memory` as plain async functions with docstrings, for the framework to wrap (Strands'
`tool`, LangChain's `StructuredTool.from_function`, ...); both act on the invocation's runtime session.

A runtime session's memory session ends once it has been idle for `idle` seconds (900, the runtime's own idle
timeout, by default), when the app stops (the runtime stops a session's microVM when the session ends; `lifespan`
ends them on the way down, or call `memory.end_all()` from a lifespan of your own), or with `end(session_id)`.
"""

from __future__ import annotations

import asyncio
import atexit
import contextlib
import functools
import inspect
import threading
import time
from collections.abc import AsyncIterator, Awaitable, Callable, Iterator
from contextvars import ContextVar
from typing import Any, TypeVar, cast

from bedrock_agentcore.runtime.context import BedrockAgentCoreContext

from ampup_memory.client import AmpUpMemory
from ampup_memory.integrations._core import (
    REMEMBER_DESCRIPTION,
    SEARCH_DESCRIPTION,
    Conversation,
    Conversations,
    context,
)

F = TypeVar("F", bound=Callable[..., Any])

# A request that names no runtime session (a local call without the session header) is this one conversation.
NO_SESSION = "no-session"

_current: ContextVar[Conversation | None] = ContextVar("ampup_memory_agentcore_conversation", default=None)


class AgentCoreMemory:
    """AmpUp Memory for a `BedrockAgentCoreApp`: `entrypoint`, `instructions` and `tools`, one memory session per
    runtime session."""

    def __init__(
        self,
        memory: AmpUpMemory | None = None,
        *,
        harness: str = "bedrock-agentcore",
        keep: bool = True,
        prompt_key: str = "prompt",
        idle: float = 900,
    ) -> None:
        """`memory` defaults to `AmpUpMemory.connect()`. `harness` names the app in each session record; never one
        ending in ":sdk". `keep=False` keeps nothing the user says as their memory. `prompt_key` is the payload
        field that holds the user's message. A runtime session idle for `idle` seconds has its memory session
        ended."""
        self.conversations = Conversations(memory, harness=harness, keep=keep)
        self.prompt_key = prompt_key
        self.idle = idle
        self._sweeper: threading.Thread | None = None
        atexit.register(self.conversations.end_all)

        async def search_memory(query: str) -> str:
            return await self.conversation().asearch(query)

        async def remember_memory(body: str) -> str:
            return await self.conversation().aremember(body)

        search_memory.__doc__ = f"{SEARCH_DESCRIPTION}\n\nArgs:\n    query: Words to search for."
        remember_memory.__doc__ = f"{REMEMBER_DESCRIPTION}\n\nArgs:\n    body: What to remember."
        self.tools: list[Callable[[str], Awaitable[str]]] = [search_memory, remember_memory]

    def conversation(self, session_id: str | None = None) -> Conversation:
        """The conversation of `session_id`, else of the invocation being handled (its runtime session)."""
        if session_id is None:
            c = _current.get()
            if c is not None:
                return c
            session_id = BedrockAgentCoreContext.get_session_id()
        return self.conversations.get(session_id or NO_SESSION)

    @property
    def instructions(self) -> str:
        """The system text for the model in this invocation: the guide and what memory had for the user's
        message."""
        return context(self.conversation().context)

    def did(self, text: str) -> None:
        """The agent's answer in this invocation, for the transcript (`entrypoint` keeps what the handler returns;
        a streaming handler whose chunks aren't text calls this itself)."""
        self.conversation().did(text)

    def entrypoint(self, func: F) -> F:
        """Wrap an AgentCore handler (`(payload)` or `(payload, context)`, sync or async, returning or streaming):
        the payload's prompt opens the turn before it runs, and what it returns (or the text chunks it streams) goes
        into the transcript. Put it under `@app.entrypoint`; the handler's signature is kept."""
        if inspect.isasyncgenfunction(func):

            @functools.wraps(func)
            async def agen(payload: Any, *args: Any, **kwargs: Any) -> AsyncIterator[Any]:
                # A stream may be read across contexts: its tools find the conversation by the runtime session.
                c = await self._aopen(payload)
                parts: list[str] = []
                async for chunk in func(payload, *args, **kwargs):
                    if isinstance(chunk, str):
                        parts.append(chunk)
                    yield chunk
                c.did("".join(parts))

            return cast(F, agen)

        if inspect.iscoroutinefunction(func):

            @functools.wraps(func)
            async def coro(payload: Any, *args: Any, **kwargs: Any) -> Any:
                c = await self._aopen(payload)
                token = _current.set(c)
                try:
                    result = await func(payload, *args, **kwargs)
                finally:
                    _current.reset(token)
                _keep(c, result)
                return result

            return cast(F, coro)

        @functools.wraps(func)
        def sync(payload: Any, *args: Any, **kwargs: Any) -> Any:
            c = self._open(payload)
            token = _current.set(c)
            try:
                result = func(payload, *args, **kwargs)
            finally:
                _current.reset(token)
            if inspect.isgenerator(result):
                return _streamed(c, result)
            _keep(c, result)
            return result

        return cast(F, sync)

    def _open(self, payload: Any) -> Conversation:
        self._sweep()
        c = self.conversation(BedrockAgentCoreContext.get_session_id())
        prompt = payload.get(self.prompt_key) if isinstance(payload, dict) else payload
        if isinstance(prompt, str) and prompt.strip():
            c.recall(prompt)
        return c

    async def _aopen(self, payload: Any) -> Conversation:
        self._sweep()
        c = self.conversation(BedrockAgentCoreContext.get_session_id())
        prompt = payload.get(self.prompt_key) if isinstance(payload, dict) else payload
        if isinstance(prompt, str) and prompt.strip():
            await c.arecall(prompt)
        return c

    def _sweep(self) -> None:
        """End idle runtime sessions' memory sessions, from a background thread started on the first invocation."""
        if self._sweeper is not None:
            return

        def loop() -> None:
            while True:
                time.sleep(max(min(self.idle / 2, 30), 0.5))
                for c in self.conversations.idle(self.idle):
                    c.end()

        self._sweeper = threading.Thread(target=loop, name="ampup-memory-agentcore-idle", daemon=True)
        self._sweeper.start()

    def end(
        self,
        session_id: str | None = None,
        outcome: str | None = None,
        reward: float | None = None,
        reason: str | None = None,
    ) -> dict[str, Any] | None:
        """End a runtime session's memory session (the invocation's when `session_id` is None): its transcript,
        what came of it and, if known, a reward from -1 to 1. The session's next invocation opens a new one."""
        key = session_id or BedrockAgentCoreContext.get_session_id() or NO_SESSION
        c = self.conversations.pop(key)
        return c.end(outcome, reward, reason) if c is not None else None

    async def aend(
        self,
        session_id: str | None = None,
        outcome: str | None = None,
        reward: float | None = None,
        reason: str | None = None,
    ) -> dict[str, Any] | None:
        key = session_id or BedrockAgentCoreContext.get_session_id() or NO_SESSION
        c = self.conversations.pop(key)
        return await c.aend(outcome, reward, reason) if c is not None else None

    def end_all(self) -> None:
        """End every runtime session's memory session (the app shutting down)."""
        self.conversations.end_all()

    @contextlib.asynccontextmanager
    async def lifespan(self, app: object) -> AsyncIterator[None]:
        """A lifespan for `BedrockAgentCoreApp(lifespan=...)` that ends every open memory session when the app
        stops. (The server re-raises the signal it stopped on, so `atexit` alone wouldn't run.)"""
        try:
            yield
        finally:
            await asyncio.to_thread(self.end_all)

    def __enter__(self) -> AgentCoreMemory:  # noqa: PYI034 (typing.Self needs 3.11)
        return self

    def __exit__(self, *exc: object) -> None:
        self.end_all()


def _keep(c: Conversation, result: Any) -> None:
    if result is None:
        return
    text = result if isinstance(result, str) else _text(result)
    c.did(text)


def _text(result: Any) -> str:
    """A handler's result as text: a dict's `result`, `response`, `output` or `text`, else the result itself."""
    if isinstance(result, dict):
        for key in ("result", "response", "output", "text"):
            if isinstance(result.get(key), str):
                return str(result[key])
    return str(result)


def _streamed(c: Conversation, chunks: Iterator[Any]) -> Iterator[Any]:
    """A sync handler's stream, its text chunks kept for the transcript. (The server reads it from a thread pool,
    a context per chunk: its tools find the conversation by the runtime session.)"""
    parts: list[str] = []
    for chunk in chunks:
        if isinstance(chunk, str):
            parts.append(chunk)
        yield chunk
    c.did("".join(parts))
