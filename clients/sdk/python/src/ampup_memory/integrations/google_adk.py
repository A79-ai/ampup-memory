"""AmpUp Memory for Google's Agent Development Kit (`pip install "ampup-memory[google-adk]"`).

    memory = GoogleADKMemory()
    agent = Agent(name="assistant", model="gemini-2.5-flash", instruction="...", tools=[*memory.tools])
    runner = Runner(app_name="app", agent=agent, session_service=sessions,
                    memory_service=memory.service, plugins=[memory.plugin])
    ...  # run the conversation
    await memory.service.add_session_to_memory(session)  # ends its memory session with the transcript

One object serves every ADK session the runner holds; each is its own memory session, keyed by the ADK session.

- `plugin` does what the AmpUp Memory plugin's hooks do: on a user's new message the memory session starts (on the
  first) and advice is asked for, and every model call of the turn gets the guide and what memory had appended to
  its system instruction. The agent's final answer goes into the transcript.
- `service` is a `BaseMemoryService`: `search_memory` searches AmpUp Memory (ADK's own `load_memory` and
  `preload_memory` tools read it), `add_session_to_memory` ends the session's memory session with a transcript of
  what was said since it last did (a later message opens a new one), and `add_memory` remembers notes.
- `tools` are `search_memory` and `remember_memory`, for an agent's `tools`.

The service works without the plugin: `add_session_to_memory` then opens the memory session itself, from the ADK
session's first message.
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence

from google.adk.agents.callback_context import CallbackContext
from google.adk.agents.invocation_context import InvocationContext
from google.adk.events.event import Event
from google.adk.memory.base_memory_service import BaseMemoryService, SearchMemoryResponse
from google.adk.memory.memory_entry import MemoryEntry
from google.adk.models.llm_request import LlmRequest
from google.adk.models.llm_response import LlmResponse
from google.adk.plugins.base_plugin import BasePlugin
from google.adk.sessions.session import Session
from google.adk.tools.function_tool import FunctionTool
from google.adk.tools.tool_context import ToolContext
from google.genai import types

from ampup_memory.client import AmpUpMemory
from ampup_memory.integrations._core import (
    REMEMBER_DESCRIPTION,
    SEARCH_DESCRIPTION,
    Conversation,
    Conversations,
    context,
    log,
)

NO_MATCH = "No fact you can see matches"


class GoogleADKMemory:
    """AmpUp Memory for an ADK runner: `service`, `plugin` and `tools`, sharing one memory session per ADK
    session."""

    def __init__(self, memory: AmpUpMemory | None = None, *, harness: str = "google-adk", keep: bool = True) -> None:
        """`memory` defaults to `AmpUpMemory.connect()`. `harness` names the app in each session record; never one
        ending in ":sdk". `keep=False` keeps nothing the user says as their memory."""
        self.conversations = Conversations(memory, harness=harness, keep=keep)
        # Events of each ADK session already in an ended memory session: a session added again sends the rest.
        self._sent: dict[str, int] = {}
        self.service = AmpUpMemoryService(self)
        self.plugin = AmpUpMemoryPlugin(self)

        async def search_memory(query: str, tool_context: ToolContext) -> str:
            return await self._conversation(tool_context.session).asearch(query)

        async def remember_memory(body: str, tool_context: ToolContext) -> str:
            return await self._conversation(tool_context.session).aremember(body)

        search_memory.__doc__ = f"{SEARCH_DESCRIPTION}\n\nArgs:\n  query: Words to search for."
        remember_memory.__doc__ = f"{REMEMBER_DESCRIPTION}\n\nArgs:\n  body: What to remember."
        self.tools: list[FunctionTool] = [FunctionTool(search_memory), FunctionTool(remember_memory)]

    def _conversation(self, session: Session) -> Conversation:
        return self.conversations.get(_key(session.app_name, session.user_id, session.id))

    def _detached(self, thread: str | None = None) -> Conversation:
        """A conversation outside the open ones: for a search, a note, or a session ended without the plugin."""
        cs = self.conversations
        return Conversation(cs.client(), harness=cs.harness, thread=thread, keep=cs.keep)

    async def end(self, session: Session, outcome: str | None = None, reward: float | None = None) -> None:
        """End `session`'s memory session with a transcript of what was said since it last ended: what came of
        it and, if known, a reward from -1 to 1. `service.add_session_to_memory` does this without an outcome."""
        key = _key(session.app_name, session.user_id, session.id)
        events = list(session.events)
        start = self._sent.get(key, 0)
        turns = _turns(events[start:])
        c = self.conversations.pop(key) or self._detached(thread=key)
        if c.session_id is None:
            first = next((text for who, text in turns if who == "User"), "")
            if not first:
                return
            await c.arecall(first)
        if turns:
            c.turns[:] = turns
        await c.aend(outcome, reward)
        self._sent[key] = len(events)


class AmpUpMemoryService(BaseMemoryService):
    """ADK's memory service on AmpUp Memory. Made by `GoogleADKMemory`, whose memory sessions it ends."""

    def __init__(self, owner: GoogleADKMemory) -> None:
        self._owner = owner

    async def add_session_to_memory(self, session: Session) -> None:
        await self._owner.end(session)

    async def add_memory(
        self,
        *,
        app_name: str,
        user_id: str,
        memories: Sequence[MemoryEntry],
        custom_metadata: Mapping[str, object] | None = None,
    ) -> None:
        """Remember each entry's text as a note, as `remember_memory` keeps one."""
        c = self._owner._detached()
        for m in memories:
            text = _text(m.content)
            if text:
                await c.aremember(text, source=f"{c.harness}:memory")

    async def search_memory(self, *, app_name: str, user_id: str, query: str) -> SearchMemoryResponse:
        """What AmpUp Memory has for `query`, as one entry with its sources (none when nothing matches)."""
        found = await self._owner._detached().asearch(query)
        if not found.strip() or found.startswith((NO_MATCH, "AmpUp Memory search failed")):
            if found.startswith("AmpUp Memory search failed"):
                log.warning("%s", found)
            return SearchMemoryResponse()
        entry = MemoryEntry(content=types.Content(role="user", parts=[types.Part(text=found)]), author="AmpUp Memory")
        return SearchMemoryResponse(memories=[entry])


class AmpUpMemoryPlugin(BasePlugin):
    """Brings memory to each model call and keeps the final answer. Made by `GoogleADKMemory`."""

    def __init__(self, owner: GoogleADKMemory, name: str = "ampup_memory") -> None:
        super().__init__(name=name)
        self._owner = owner

    async def before_model_callback(
        self, *, callback_context: CallbackContext, llm_request: LlmRequest
    ) -> LlmResponse | None:
        c = self._owner._conversation(callback_context.session)
        prompt = _text(callback_context.user_content)
        block = await c.arecall(prompt) if prompt else c.context
        llm_request.append_instructions([context(block)])
        return None

    async def on_event_callback(self, *, invocation_context: InvocationContext, event: Event) -> Event | None:
        if event.author != "user" and event.is_final_response() and not event.partial:
            text = _text(event.content)
            if text:
                self._owner._conversation(invocation_context.session).did(text)
        return None

    async def close(self) -> None:
        """The runner is closing: end every memory session still open."""
        self._owner.conversations.end_all()


def _key(app_name: str, user_id: str, session_id: str) -> str:
    return f"{app_name}/{user_id}/{session_id}"


def _text(content: types.Content | None) -> str:
    if content is None or not content.parts:
        return ""
    return " ".join(p.text for p in content.parts if p.text and not p.thought).strip()


def _turns(events: list[Event]) -> list[tuple[str, str]]:
    """An ADK session's events as `User` and `Assistant` turns: what was said, without tool calls or thoughts."""
    turns: list[tuple[str, str]] = []
    for e in events:
        text = _text(e.content)
        if not text:
            continue
        who = "User" if e.author == "user" else "Assistant"
        if turns and turns[-1][0] == who:
            turns[-1] = (who, f"{turns[-1][1]} {text}")
        else:
            turns.append((who, text))
    return turns
