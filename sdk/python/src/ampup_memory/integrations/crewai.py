"""AmpUp Memory for CrewAI (`pip install "ampup-memory[crewai]"`), on its unified memory (CrewAI 1.14 and later,
where `Memory` replaced the short-term, long-term, entity and external memories).

    memory = CrewAIMemory()
    crew = Crew(agents=[...], tasks=[...], memory=memory.memory)
    with memory:  # ends the session with its transcript on the way out
        crew.kickoff(inputs={...})

One object per conversation (a kickoff, or the kickoffs of one chat). `memory` is a CrewAI `Memory` whose recall
searches AmpUp Memory and whose saves are AmpUp Memory notes, so the crew's own "Search memory" and "Save to
memory" tools and its recall before each task reach it. CrewAI's habit of extracting notes from every task's raw
result is turned into the session's transcript instead: the server keeps what should outlast the conversation from
it when the session ends.

A model-call hook does what the AmpUp Memory plugin's hooks do: on each task the session starts (on the first) and
advice is asked for, and every model call of the task gets the guide and what memory had as system text. For an
agent outside a crew with this memory, give it `tools` (`search_memory` and `remember_memory`).
"""

from __future__ import annotations

import re
from datetime import datetime
from typing import Any, Literal

from crewai.hooks import LLMCallHookContext, register_before_llm_call_hook, unregister_before_llm_call_hook
from crewai.memory.types import MemoryMatch, MemoryRecord, ScopeInfo
from crewai.memory.unified_memory import Memory
from crewai.tools import BaseTool
from crewai.utilities.string_utils import sanitize_tool_name
from pydantic import BaseModel, Field, PrivateAttr

from ampup_memory.client import AmpUpMemory
from ampup_memory.integrations._core import (
    GUIDE,
    REMEMBER_DESCRIPTION,
    SEARCH_DESCRIPTION,
    Conversation,
    context,
    guide,
)

NO_MATCH = "No fact you can see matches"
# CrewAI's own memory tools, which a crew with memory gives every agent.
CREW_SEARCH, CREW_SAVE = "Search memory", "Save to memory"


class CrewAIMemory:
    """One conversation's memory for a crew: `memory` for `Crew(memory=...)` (or an agent's), and `tools`."""

    def __init__(
        self,
        memory: AmpUpMemory | None = None,
        *,
        harness: str = "crewai",
        thread: str | None = None,
        keep: bool = True,
    ) -> None:
        """`memory` defaults to `AmpUpMemory.connect()`. `harness` names the app in the session record; never one
        ending in ":sdk". `keep=False` keeps nothing the user says as their memory."""
        self.conversation = c = Conversation(memory, harness=harness, thread=thread, keep=keep)
        self.memory = AmpUpCrewMemory.for_conversation(c)
        self.tools: list[BaseTool] = [_SearchTool(conversation=c), _RememberTool(conversation=c)]
        self._extra: dict[str, str] | None = None
        register_before_llm_call_hook(self._before_llm_call)

    def end(
        self, outcome: str | None = None, reward: float | None = None, reason: str | None = None
    ) -> dict[str, Any] | None:
        """End the session (once): its transcript, what came of it and, if known, a reward from -1 to 1."""
        unregister_before_llm_call_hook(self._before_llm_call)
        return self.conversation.end(outcome, reward, reason)

    async def aend(
        self, outcome: str | None = None, reward: float | None = None, reason: str | None = None
    ) -> dict[str, Any] | None:
        unregister_before_llm_call_hook(self._before_llm_call)
        return await self.conversation.aend(outcome, reward, reason)

    def __enter__(self) -> CrewAIMemory:  # noqa: PYI034 (typing.Self needs 3.11)
        return self

    def __exit__(self, *exc: object) -> None:
        self.end()

    async def __aenter__(self) -> CrewAIMemory:  # noqa: PYI034
        return self

    async def __aexit__(self, *exc: object) -> None:
        await self.aend()

    def _mine(self, ctx: LLMCallHookContext) -> bool:
        """Whether a model call is this conversation's: its agent or its crew has this memory, or this memory's
        tools."""
        if getattr(ctx.agent, "memory", None) is self.memory or getattr(ctx.crew, "_memory", None) is self.memory:
            return True
        return any(t in self.tools for t in getattr(ctx.agent, "tools", None) or [])

    def _before_llm_call(self, ctx: LLMCallHookContext) -> bool | None:
        """The hook every CrewAI model call goes through (hooks are global): for this conversation's calls, the
        task opens the turn and the call gets the guide and what memory had as system text."""
        if not self._mine(ctx):
            return None
        task = getattr(ctx, "task", None)
        prompt = str(getattr(task, "description", "") or "") or _last_user_text(ctx.messages)
        block = self.conversation.recall(prompt) if prompt else self.conversation.context
        # The model sees tool names sanitized ("Save to memory" is save_to_memory): the guide names them so.
        names = {sanitize_tool_name(getattr(t, "name", "")) for t in getattr(ctx.executor, "tools", None) or []}
        search, save = sanitize_tool_name(CREW_SEARCH), sanitize_tool_name(CREW_SAVE)
        text = context(block, guide(search, save) if save in names else GUIDE)
        messages: list[Any] = ctx.messages
        # The executor keeps its messages across the task's model calls: one system message of ours, kept current.
        if self._extra is not None and any(m is self._extra for m in messages):
            self._extra["content"] = text
        else:
            self._extra = {"role": "system", "content": text}
            at = next((i for i, m in enumerate(messages) if m.get("role") != "system"), len(messages))
            messages.insert(at, self._extra)
        return None


class AmpUpCrewMemory(Memory):
    """CrewAI's `Memory` on AmpUp Memory: recall searches it, remember keeps a note, and a task's raw result goes
    into the session's transcript rather than becoming notes. Made by `CrewAIMemory`."""

    _conversation: Conversation = PrivateAttr()

    @classmethod
    def for_conversation(cls, conversation: Conversation) -> AmpUpCrewMemory:
        # Nothing here embeds, stores locally or asks CrewAI's analysis model: the server does all three.
        m = cls(storage=_NoStorage())
        m._conversation = conversation
        return m

    def __deepcopy__(self, memo: dict[int, Any] | None = None) -> AmpUpCrewMemory:
        # A handle on the conversation, holding nothing of its own: a copied crew (`kickoff_for_each`) keeps it.
        return self

    def recall(
        self,
        query: str,
        scope: str | None = None,
        categories: list[str] | None = None,
        limit: int = 10,
        depth: Literal["shallow", "deep"] = "deep",
        source: str | None = None,
        include_private: bool = False,
    ) -> list[MemoryMatch]:
        found = self._conversation.search(query, k=limit)
        if not found.strip() or found.startswith((NO_MATCH, "AmpUp Memory search failed")):
            return []
        record = MemoryRecord(content=found, source="ampup-memory")
        return [MemoryMatch(record=record, score=1.0, match_reasons=["AmpUp Memory search"])]

    def remember(
        self,
        content: str,
        scope: str | None = None,
        categories: list[str] | None = None,
        metadata: dict[str, Any] | None = None,
        importance: float | None = None,
        source: str | None = None,
        private: bool = False,
        agent_role: str | None = None,
        root_scope: str | None = None,
    ) -> MemoryRecord | None:
        said = self._conversation.remember(content)
        return MemoryRecord(content=content, metadata={"ampup_memory": said}, source="ampup-memory")

    def remember_many(
        self,
        contents: list[str],
        scope: str | None = None,
        categories: list[str] | None = None,
        metadata: dict[str, Any] | None = None,
        importance: float | None = None,
        source: str | None = None,
        private: bool = False,
        agent_role: str | None = None,
        root_scope: str | None = None,
    ) -> list[MemoryRecord]:
        return [r for c in contents if (r := self.remember(c)) is not None]

    def extract_memories(self, content: str) -> list[str]:
        """CrewAI hands each task's raw result here to be made into notes: it goes into the transcript instead."""
        m = re.search(r"^Result:\s*(.*)\Z", content, re.DOTALL | re.MULTILINE)
        self._conversation.did((m.group(1) if m else content).strip())
        return []


class _NoStorage:
    """CrewAI's storage protocol, holding nothing: AmpUp Memory is the store."""

    def save(self, records: list[MemoryRecord]) -> None:
        return None

    def search(self, query_embedding: list[float], *args: Any, **kwargs: Any) -> list[tuple[MemoryRecord, float]]:
        return []

    def delete(self, *args: Any, **kwargs: Any) -> int:
        return 0

    def update(self, record: MemoryRecord) -> None:
        return None

    def get_record(self, record_id: str) -> MemoryRecord | None:
        return None

    def list_records(self, *args: Any, **kwargs: Any) -> list[MemoryRecord]:
        return []

    def get_scope_info(self, scope: str) -> ScopeInfo:
        return ScopeInfo(path=scope)

    def list_scopes(self, parent: str = "/") -> list[str]:
        return []

    def list_categories(self, scope_prefix: str | None = None) -> dict[str, int]:
        return {}

    def count(self, scope_prefix: str | None = None) -> int:
        return 0

    def reset(self, scope_prefix: str | None = None) -> None:
        return None

    def touch_records(self, record_ids: list[str], at: datetime | None = None) -> None:
        return None

    async def asave(self, records: list[MemoryRecord]) -> None:
        return None

    async def asearch(self, query_embedding: list[float], *args: Any, **kwargs: Any) -> list[Any]:
        return []

    async def adelete(self, *args: Any, **kwargs: Any) -> int:
        return 0


class _SearchArgs(BaseModel):
    query: str = Field(description="Words to search for")


class _RememberArgs(BaseModel):
    body: str = Field(description="What to remember")


class _SearchTool(BaseTool):
    name: str = "search_memory"
    description: str = SEARCH_DESCRIPTION
    args_schema: type[BaseModel] = _SearchArgs
    conversation: Any = Field(exclude=True)

    def _run(self, query: str, **_: Any) -> str:
        return str(self.conversation.search(query))


class _RememberTool(BaseTool):
    name: str = "remember_memory"
    description: str = REMEMBER_DESCRIPTION
    args_schema: type[BaseModel] = _RememberArgs
    conversation: Any = Field(exclude=True)

    def _run(self, body: str, **_: Any) -> str:
        return str(self.conversation.remember(body))


def _last_user_text(messages: list[Any]) -> str:
    for m in reversed(messages):
        if isinstance(m, dict) and m.get("role") == "user" and isinstance(m.get("content"), str):
            return str(m["content"])
    return ""
