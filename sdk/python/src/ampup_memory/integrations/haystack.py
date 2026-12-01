"""AmpUp Memory for Haystack agents (`pip install "ampup-memory[haystack]"`), as hooks and tools for
`haystack.components.agents.Agent`.

    memory = HaystackMemory()
    agent = Agent(chat_generator=generator, system_prompt="...", tools=[*memory.tools], hooks=memory.hooks)
    with memory:  # ends the session with its transcript on the way out (async with in async code)
        result = agent.run(messages=[ChatMessage.from_user("...")])

One object per conversation (an agent made for it, or `agent.clone(hooks=memory.hooks, tools=[...])` of a shared
one). `hooks` are the Agent's own hook points: `before_run` does what the AmpUp Memory plugin's hooks do (on a user's
new message the session starts, on the first, and advice is asked for) and puts the guide and what memory had in the
system message every model call of the run reads; `after_run` takes it out again, so the messages the run returns
stay the conversation's own, and keeps the agent's answer for the transcript. `tools` are `search_memory` and
`remember_memory`.
"""

from __future__ import annotations

from typing import Any

from haystack.components.agents.state import State
from haystack.dataclasses import ChatMessage, ChatRole
from haystack.hooks import Hook, HookPoint
from haystack.tools.tool import Tool

from ampup_memory.client import AmpUpMemory
from ampup_memory.integrations._core import REMEMBER_DESCRIPTION, SEARCH_DESCRIPTION, Conversation, context

MARK = "ampup_memory"


class HaystackMemory:
    """One conversation's memory for a Haystack `Agent`: `tools` and `hooks`."""

    def __init__(
        self,
        memory: AmpUpMemory | None = None,
        *,
        harness: str = "haystack",
        thread: str | None = None,
        keep: bool = True,
    ) -> None:
        """`memory` defaults to `AmpUpMemory.connect()`. `harness` names the app in the session record; never one
        ending in ":sdk". `keep=False` keeps nothing the user says as their memory."""
        self.conversation = c = Conversation(memory, harness=harness, thread=thread, keep=keep)

        async def asearch(query: str) -> str:
            return await c.asearch(query)

        async def aremember(body: str) -> str:
            return await c.aremember(body)

        self.tools: list[Tool] = [
            Tool(
                name="search_memory",
                description=SEARCH_DESCRIPTION,
                parameters=_schema("query", "Words to search for"),
                function=c.search,
                async_function=asearch,
            ),
            Tool(
                name="remember_memory",
                description=REMEMBER_DESCRIPTION,
                parameters=_schema("body", "What to remember"),
                function=c.remember,
                async_function=aremember,
            ),
        ]
        recall = _Recall(c)
        self.hooks: dict[HookPoint, list[Hook]] = {"before_run": [recall], "after_run": [_KeepAnswer(c, recall)]}

    def end(
        self, outcome: str | None = None, reward: float | None = None, reason: str | None = None
    ) -> dict[str, Any] | None:
        """End the session (once): its transcript, what came of it and, if known, a reward from -1 to 1."""
        return self.conversation.end(outcome, reward, reason)

    async def aend(
        self, outcome: str | None = None, reward: float | None = None, reason: str | None = None
    ) -> dict[str, Any] | None:
        return await self.conversation.aend(outcome, reward, reason)

    def __enter__(self) -> HaystackMemory:  # noqa: PYI034 (typing.Self needs 3.11)
        return self

    def __exit__(self, *exc: object) -> None:
        self.end()

    async def __aenter__(self) -> HaystackMemory:  # noqa: PYI034
        return self

    async def __aexit__(self, *exc: object) -> None:
        await self.aend()


class _Hook:
    """A hook bound to a live conversation: it can't be saved with a pipeline."""

    def __init__(self, conversation: Conversation) -> None:
        self._c = conversation

    def to_dict(self) -> dict[str, Any]:
        raise TypeError("AmpUp Memory's hooks hold a live conversation and can't be serialized")

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> Hook:
        raise TypeError("AmpUp Memory's hooks hold a live conversation and can't be deserialized")


class _Recall(_Hook):
    """`before_run`: recall for the user's message, into the system message (Gemini and others read only the first)."""

    def __init__(self, conversation: Conversation) -> None:
        super().__init__(conversation)
        self.replaced: ChatMessage | None = None

    def run(self, state: State) -> None:
        prompt = _last_user_text(state.data["messages"])
        self._put(state, self._c.recall(prompt) if prompt else self._c.context)

    async def run_async(self, state: State) -> None:
        prompt = _last_user_text(state.data["messages"])
        self._put(state, await self._c.arecall(prompt) if prompt else self._c.context)

    def _put(self, state: State, block: str) -> None:
        messages: list[ChatMessage] = state.data["messages"]
        first = messages[0] if messages and messages[0].is_from(ChatRole.SYSTEM) else None
        self.replaced = first
        text = "\n\n".join(p for p in (first.text if first else "", context(block)) if p)
        ours = ChatMessage.from_system(text, meta={**(first.meta if first else {}), MARK: True})
        if first is not None:
            messages[0] = ours
        else:
            messages.insert(0, ours)


class _KeepAnswer(_Hook):
    """`after_run`: the system message back as it was, and the agent's answer for the transcript."""

    def __init__(self, conversation: Conversation, recall: _Recall) -> None:
        super().__init__(conversation)
        self._recall = recall

    def run(self, state: State) -> None:
        messages: list[ChatMessage] = state.data["messages"]
        at = next((i for i, m in enumerate(messages) if m.meta.get(MARK)), None)
        if at is not None:
            if self._recall.replaced is not None:
                messages[at] = self._recall.replaced
            else:
                del messages[at]
        self._recall.replaced = None
        last = messages[-1] if messages else None
        if last is not None and last.is_from(ChatRole.ASSISTANT) and last.text:
            self._c.did(last.text)


def _schema(name: str, description: str) -> dict[str, Any]:
    return {
        "type": "object",
        "properties": {name: {"type": "string", "description": description}},
        "required": [name],
    }


def _last_user_text(messages: list[ChatMessage]) -> str:
    for m in reversed(messages):
        if m.is_from(ChatRole.USER) and m.text:
            return m.text
    return ""
