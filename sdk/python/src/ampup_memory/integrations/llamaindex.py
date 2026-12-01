"""AmpUp Memory for LlamaIndex agents (`pip install "ampup-memory[llamaindex]"`), as a memory block.

    memory = LlamaIndexMemory()
    agent = FunctionAgent(llm=llm, system_prompt="...", tools=[*memory.tools])
    async with memory:  # ends the session with its transcript on the way out
        response = await agent.run("...", memory=memory.memory)

One object per conversation. `memory` is a LlamaIndex `Memory` (`Memory.from_defaults`, any of whose arguments it
takes) holding `block`, an `AmpUpMemoryBlock`: each time the agent reads its memory before a model call, the block
starts the session on the user's first message (and asks for advice on each new one) and hands back the guide and
what memory had, which the `Memory` puts in the system message. `tools` are `search_memory` and `remember_memory`.
The session ends with a transcript of what the `Memory` holds.

With a `Memory` of your own, add `memory.block` to its `memory_blocks`, and end with
`await memory.aend(history=await your_memory.aget_all())` (or keep each answer with `memory.did(str(response))`).
"""

from __future__ import annotations

from typing import Any

from llama_index.core.base.llms.types import ChatMessage, MessageRole, TextBlock
from llama_index.core.memory import Memory
from llama_index.core.memory.memory import BaseMemoryBlock
from llama_index.core.tools import FunctionTool
from pydantic import PrivateAttr

from ampup_memory.client import AmpUpMemory
from ampup_memory.integrations._core import REMEMBER_DESCRIPTION, SEARCH_DESCRIPTION, Conversation, context


class AmpUpMemoryBlock(BaseMemoryBlock[str]):
    """A LlamaIndex memory block on one conversation's memory session: what memory has for the user's latest
    message. Made by `LlamaIndexMemory`."""

    _conversation: Conversation = PrivateAttr()

    @classmethod
    def for_conversation(cls, conversation: Conversation, name: str = "ampup_memory") -> AmpUpMemoryBlock:
        # Priority 0: LlamaIndex never truncates it to make room for the chat history.
        block = cls(name=name, priority=0, accept_short_term_memory=False)
        block._conversation = conversation
        return block

    async def _aget(self, messages: list[ChatMessage] | None = None, **block_kwargs: Any) -> str:
        c = self._conversation
        prompt = _last_user_text(messages or [])
        block = await c.arecall(prompt) if prompt else c.context
        return context(block)

    async def _aput(self, messages: list[ChatMessage]) -> None:
        # The transcript comes from the whole conversation at the end, not from what overflows the chat history.
        return None


class LlamaIndexMemory:
    """One conversation's memory for a LlamaIndex agent: `memory` for `agent.run(..., memory=...)`, `block` and
    `tools`."""

    def __init__(
        self,
        memory: AmpUpMemory | None = None,
        *,
        harness: str = "llamaindex",
        thread: str | None = None,
        keep: bool = True,
        **memory_kwargs: Any,
    ) -> None:
        """`memory` defaults to `AmpUpMemory.connect()`. `harness` names the app in the session record; never one
        ending in ":sdk". `keep=False` keeps nothing the user says as their memory. Other keyword arguments go to
        `Memory.from_defaults` (`session_id` defaults to `thread`)."""
        self.conversation = c = Conversation(memory, harness=harness, thread=thread, keep=keep)
        self.block = AmpUpMemoryBlock.for_conversation(c)
        memory_kwargs.setdefault("session_id", thread)
        blocks = [*(memory_kwargs.pop("memory_blocks", None) or []), self.block]
        self.memory = Memory.from_defaults(memory_blocks=blocks, **memory_kwargs)

        async def search_memory(query: str) -> str:
            return await c.asearch(query)

        async def remember_memory(body: str) -> str:
            return await c.aremember(body)

        self.tools: list[FunctionTool] = [
            FunctionTool.from_defaults(async_fn=search_memory, name="search_memory", description=SEARCH_DESCRIPTION),
            FunctionTool.from_defaults(
                async_fn=remember_memory, name="remember_memory", description=REMEMBER_DESCRIPTION
            ),
        ]

    def did(self, text: str) -> None:
        """The agent's answer in this turn, for the transcript (only needed with a `Memory` of your own)."""
        self.conversation.did(text)

    def end(
        self,
        outcome: str | None = None,
        reward: float | None = None,
        reason: str | None = None,
        *,
        history: list[ChatMessage] | None = None,
    ) -> dict[str, Any] | None:
        """End the session (once): its transcript (from `history`, else this object's `memory`), what came of it
        and, if known, a reward from -1 to 1."""
        self._transcript(history if history is not None else self.memory.get_all())
        return self.conversation.end(outcome, reward, reason)

    async def aend(
        self,
        outcome: str | None = None,
        reward: float | None = None,
        reason: str | None = None,
        *,
        history: list[ChatMessage] | None = None,
    ) -> dict[str, Any] | None:
        self._transcript(history if history is not None else await self.memory.aget_all())
        return await self.conversation.aend(outcome, reward, reason)

    def _transcript(self, history: list[ChatMessage]) -> None:
        turns = _turns(history)
        if turns and self.conversation.session_id is not None:
            self.conversation.turns[:] = turns

    def __enter__(self) -> LlamaIndexMemory:  # noqa: PYI034 (typing.Self needs 3.11)
        return self

    def __exit__(self, *exc: object) -> None:
        self.end()

    async def __aenter__(self) -> LlamaIndexMemory:  # noqa: PYI034
        return self

    async def __aexit__(self, *exc: object) -> None:
        await self.aend()


def _text(m: ChatMessage) -> str:
    return " ".join(b.text for b in m.blocks if isinstance(b, TextBlock)).strip()


def _last_user_text(messages: list[ChatMessage]) -> str:
    for m in reversed(messages):
        if m.role == MessageRole.USER and (text := _text(m)):
            return text
    return ""


def _turns(history: list[ChatMessage]) -> list[tuple[str, str]]:
    """A conversation's messages as `User` and `Assistant` turns: what was said, without tool calls or results."""
    turns: list[tuple[str, str]] = []
    for m in history:
        who = {MessageRole.USER: "User", MessageRole.ASSISTANT: "Assistant"}.get(m.role)
        text = _text(m)
        if who is None or not text:
            continue
        if turns and turns[-1][0] == who:
            turns[-1] = (who, f"{turns[-1][1]} {text}")
        else:
            turns.append((who, text))
    return turns
