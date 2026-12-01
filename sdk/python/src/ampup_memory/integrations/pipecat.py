"""AmpUp Memory for Pipecat voice agents (`pip install "ampup-memory[pipecat]"`).

    memory = PipecatMemory()  # one per call: one pipeline, one memory session
    context = LLMContext(messages, tools=ToolsSchema(standard_tools=[*your_tools, *memory.tools]))
    user_aggregator, assistant_aggregator = LLMContextAggregatorPair(context)
    pipeline = Pipeline([transport.input(), stt, user_aggregator, memory, llm, tts, transport.output(),
                         assistant_aggregator])

`PipecatMemory` is a `FrameProcessor` that goes between the user context aggregator and the LLM:

- When the pipeline starts (`StartFrame`) it opens the memory session, in the background.
- On each user turn (the `LLMContextFrame` the aggregator sends the LLM) it asks memory about what the user just
  said and puts the answer in the context, as one developer message just before that turn: the guide that names
  the tools, the user's and their team's notes that bear on it, and advice. The previous turn's message is taken
  out, so the context holds one. A memory slower than `recall_timeout` seconds (default 3) adds nothing new to
  that turn, so the bot never waits long to answer.
- The user's turns and the bot's replies, read from the same context, are the session's transcript, and the
  session ends with it when the pipeline does (`EndFrame` or `CancelFrame`).
- `tools` are `search_memory` and `remember_memory`, as `FunctionSchema`s that carry their own handlers, for the
  context's tools.

Memory never stops the call: a memory that is down is logged and the turn goes on without it.
"""

from __future__ import annotations

import asyncio
from typing import Any, cast

from pipecat.adapters.llm.schemas.function_schema import FunctionSchema
from pipecat.frames.frames import CancelFrame, EndFrame, Frame, LLMContextFrame, StartFrame
from pipecat.processors.aggregators.llm_context import LLMContext, LLMSpecificMessage, LLMStandardMessage
from pipecat.processors.frame_processor import FrameDirection, FrameProcessor
from pipecat.services.llm_service import FunctionCallParams

from ampup_memory.client import AmpUpMemory
from ampup_memory.integrations._core import (
    GUIDE,
    REMEMBER_DESCRIPTION,
    SEARCH_DESCRIPTION,
    Conversation,
    context,
    log,
)


class PipecatMemory(FrameProcessor):
    """One call's memory: put it between the user context aggregator and the LLM, and its `tools` in the
    context."""

    def __init__(
        self,
        memory: AmpUpMemory | None = None,
        *,
        harness: str = "pipecat",
        thread: str | None = None,
        keep: bool = True,
        recall_timeout: float = 3.0,
        end_timeout: float = 10.0,
        guide: str = GUIDE,
        **kwargs: Any,
    ) -> None:
        """`memory` defaults to `AmpUpMemory.connect()`. `harness` names the app in the session record; never one
        ending in ":sdk". `thread` is your own id for the call, if it has one. `keep=False` keeps nothing the user
        says as their memory. `recall_timeout` bounds how long a turn waits on memory, `end_timeout` how long the
        pipeline's end does (each call to memory gives up after 10 s, unless `memory` is a client of your own).
        `guide` is what the model is told about the tools ("" when you don't give it `tools`)."""
        super().__init__(**kwargs)
        self.conversation = c = Conversation(memory, harness=harness, thread=thread, keep=keep, timeout=10)
        self.recall_timeout = recall_timeout
        self.end_timeout = end_timeout
        self.guide = guide
        self._opening: asyncio.Task[Any] | None = None
        self._context: LLMContext | None = None
        self._message: LLMStandardMessage | None = None  # the developer message this adds to the context
        self._users = 0  # user messages seen in the context
        self._last: Any = None  # the latest user message memory was asked about

        async def search_memory(params: FunctionCallParams) -> None:
            query = str(params.arguments.get("query") or "")
            await params.result_callback(await c.asearch(query))

        async def remember_memory(params: FunctionCallParams) -> None:
            body = str(params.arguments.get("body") or "")
            await params.result_callback(await c.aremember(body))

        self.tools: list[FunctionSchema] = [
            FunctionSchema(
                name="search_memory",
                description=SEARCH_DESCRIPTION,
                properties={"query": {"type": "string", "description": "Words to search for."}},
                required=["query"],
                handler=search_memory,
            ),
            FunctionSchema(
                name="remember_memory",
                description=REMEMBER_DESCRIPTION,
                properties={"body": {"type": "string", "description": "What to remember."}},
                required=["body"],
                handler=remember_memory,
            ),
        ]

    async def process_frame(self, frame: Frame, direction: FrameDirection) -> None:
        await super().process_frame(frame, direction)
        if isinstance(frame, StartFrame):
            self._opening = self.create_task(self.conversation.aopen(), name="ampup_memory_open")
        elif isinstance(frame, LLMContextFrame):
            try:
                await self._turn(frame.context)
            except Exception as e:  # noqa: BLE001 (memory never stops the call)
                log.warning("AmpUp Memory: no recall for this turn: %s", e)
        elif isinstance(frame, (EndFrame, CancelFrame)):
            await self.end()
        await self.push_frame(frame, direction)

    async def _turn(self, ctx: LLMContext) -> None:
        """A context on its way to the LLM: record what was said since the last one, and, on a new user turn,
        replace the memory message with what memory has for it."""
        self._context = ctx
        messages = list(ctx.get_messages())
        last = next((m for m in reversed(messages) if m is not self._message and _role(m) == "user"), None)
        if last is None:
            return  # the bot speaks first: nothing to ask memory about yet
        lines = _dialogue(messages, self._message)
        users = sum(1 for who, _ in lines if who == "User")
        # A new user message, not the same one again (a tool call's second round) or a copy of it (a context
        # rewritten by a summarizer or an update frame).
        if last is not self._last and lines and lines[-1][0] == "User":
            new = users > self._users or lines[-1][1].strip() != (self.conversation._prompt or "")
            self._last, self._users = last, users
            if new:
                for _, text in _since_last_user(lines[:-1]):
                    self.conversation.did(text)
                await self._recall(lines[-1][1])
        text = context(self.conversation.context, self.guide)
        if not text:
            return
        messages = [m for m in messages if m is not self._message]
        self._message = cast(LLMStandardMessage, {"role": "developer", "content": text})
        # Just before the user's turn, so the model reads it with what it answers.
        at = max(i for i, m in enumerate(messages) if _role(m) == "user")
        messages.insert(at, self._message)
        ctx.set_messages(messages)

    async def _recall(self, prompt: str) -> None:
        c = self.conversation
        if prompt.strip() == (c._prompt or ""):
            c.turns.append(("User", prompt))  # the user said the same again: a new turn, the same memory
            return
        # Behind the session's opening, if that is still under way: the wait covers both.
        if not await _within(c.arecall(prompt), self.recall_timeout):
            log.warning("AmpUp Memory: recall took over %ss; this turn goes on without it", self.recall_timeout)

    async def end(
        self, outcome: str | None = None, reward: float | None = None, reason: str | None = None
    ) -> dict[str, Any] | None:
        """End the session (once): its transcript, what came of it and, if known, a reward from -1 to 1. The
        pipeline ending does this on its own, waiting at most `end_timeout` seconds for memory."""
        if self._context is not None:
            lines = _dialogue(self._context.get_messages(), self._message)
            for _, text in _since_last_user(lines):
                self.conversation.did(text)
            self._context = None
        ending = asyncio.ensure_future(self.conversation.aend(outcome, reward, reason))
        if not await _within(ending, self.end_timeout):
            log.warning("AmpUp Memory: ending the session took over %ss; the call ends without it", self.end_timeout)
            return None
        return ending.result()


async def _within(aw: Any, seconds: float) -> bool:
    """Wait at most `seconds` for `aw`, which goes on in the background past that; whether it finished."""
    task = asyncio.ensure_future(aw)
    try:
        await asyncio.wait_for(asyncio.shield(task), seconds)
        return True
    except asyncio.TimeoutError:
        return False


def _role(m: Any) -> str | None:
    return None if isinstance(m, LLMSpecificMessage) or not isinstance(m, dict) else m.get("role")


def _text(m: Any) -> str:
    content = m.get("content")
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return " ".join(str(p.get("text", "")) for p in content if isinstance(p, dict) and p.get("type") == "text")
    return ""


def _dialogue(messages: list[Any], mine: object) -> list[tuple[str, str]]:
    """The user's and the bot's words in a context, in order: not system or developer messages (this one's
    among them), tool calls or their results."""
    out = []
    for m in messages:
        if m is mine:
            continue
        role = _role(m)
        if role in ("user", "assistant"):
            text = _text(m)
            if text.strip():
                out.append(("User" if role == "user" else "Assistant", text))
    return out


def _since_last_user(lines: list[tuple[str, str]]) -> list[tuple[str, str]]:
    """The bot's lines after the last user line."""
    tail: list[tuple[str, str]] = []
    for who, text in reversed(lines):
        if who == "User":
            break
        tail.append((who, text))
    return list(reversed(tail))
