"""AmpUp Memory for the Claude Agent SDK (`pip install "ampup-memory[claude-agent-sdk]"`).

    memory = ClaudeAgentMemory()
    async with memory:  # ends the session with its transcript on the way out
        async for message in query(prompt="...", options=memory.options(model="haiku")):
            ...

Hooks do what the plugin's do: `UserPromptSubmit` starts the session on the first prompt and hands the model what
memory has for each prompt (`additionalContext`); `Stop` keeps the answer for the transcript, and what the run's
model calls used (read from its transcript) for the session's end. `search_memory` and `remember_memory` come as an
in-process MCP server. The Python SDK has no `SessionEnd` hook, so the session ends with
`end()` or on leaving `async with`. Unless given a `thread`, the session takes the SDK's own session id as its thread,
so the run's traces (`ampup_memory.tracing`, named by that id) read as the same conversation.
"""

from __future__ import annotations

import asyncio
from datetime import datetime, timedelta, timezone
from typing import Any

from claude_agent_sdk import (
    ClaudeAgentOptions,
    HookContext,
    HookInput,
    HookJSONOutput,
    HookMatcher,
    McpSdkServerConfig,
    create_sdk_mcp_server,
    tool,
)
from claude_agent_sdk.types import HookEvent

from ampup_memory.client import AmpUpMemory
from ampup_memory.integrations._core import (
    GUIDE,
    REMEMBER_DESCRIPTION,
    SEARCH_DESCRIPTION,
    Conversation,
    usage_of_transcript,
)

SERVER = "ampup-memory"


class ClaudeAgentMemory:
    """One conversation's memory for a Claude agent: `hooks`, `mcp_server()` and `allowed_tools`, or all three
    through `options()`."""

    def __init__(
        self,
        memory: AmpUpMemory | None = None,
        *,
        harness: str = "claude-agent-sdk",
        thread: str | None = None,
        keep: bool = True,
    ) -> None:
        self.conversation = Conversation(memory, harness=harness, thread=thread, keep=keep)
        self._transcript: str | None = None  # the run's transcript, as its hooks name it
        self._since: str | None = None  # when this session's first prompt came, as the transcript dates entries

    @property
    def hooks(self) -> dict[HookEvent, list[HookMatcher]]:
        return {
            "UserPromptSubmit": [HookMatcher(hooks=[self._on_prompt])],
            "Stop": [HookMatcher(hooks=[self._on_stop])],
        }

    @property
    def allowed_tools(self) -> list[str]:
        return [f"mcp__{SERVER}__search_memory", f"mcp__{SERVER}__remember_memory"]

    def mcp_server(self) -> McpSdkServerConfig:
        """`search_memory` and `remember_memory`, served in process."""
        c = self.conversation

        @tool("search_memory", SEARCH_DESCRIPTION, {"query": str})
        async def search_memory(args: dict[str, Any]) -> dict[str, Any]:
            return {"content": [{"type": "text", "text": await c.asearch(str(args["query"]))}]}

        @tool("remember_memory", REMEMBER_DESCRIPTION, {"body": str})
        async def remember_memory(args: dict[str, Any]) -> dict[str, Any]:
            return {"content": [{"type": "text", "text": await c.aremember(str(args["body"]))}]}

        return create_sdk_mcp_server(SERVER, tools=[search_memory, remember_memory])

    def options(self, **kwargs: Any) -> ClaudeAgentOptions:
        """`ClaudeAgentOptions(**kwargs)` with this memory's hooks, MCP server and tools added to any given."""
        hooks: dict[HookEvent, list[HookMatcher]] = dict(kwargs.pop("hooks", None) or {})
        for event, matchers in self.hooks.items():
            hooks[event] = [*hooks.get(event, []), *matchers]
        servers = dict(kwargs.pop("mcp_servers", None) or {})
        servers[SERVER] = self.mcp_server()
        allowed = [*kwargs.pop("allowed_tools", []), *self.allowed_tools]
        return ClaudeAgentOptions(hooks=hooks, mcp_servers=servers, allowed_tools=allowed, **kwargs)

    async def end(
        self, outcome: str | None = None, reward: float | None = None, reason: str | None = None
    ) -> dict[str, Any] | None:
        """End the session (once): its transcript, what came of it and, if known, a reward from -1 to 1 (your
        program's grade of the run), with what its model calls used."""
        # Read again now: at `Stop` the run's last reply may not be in its transcript yet.
        usage = await asyncio.to_thread(usage_of_transcript, self._transcript, self._since)
        if usage is not None:
            self.conversation.usage = usage
        return await self.conversation.aend(outcome, reward, reason)

    async def __aenter__(self) -> ClaudeAgentMemory:  # noqa: PYI034 (typing.Self needs 3.11)
        return self

    async def __aexit__(self, *exc: object) -> None:
        await self.end()

    async def _on_prompt(self, data: HookInput, _tool_use_id: str | None, _ctx: HookContext) -> HookJSONOutput:
        if data["hook_event_name"] != "UserPromptSubmit":
            return {}
        # The SDK's session id, as its traces name the run: before the first recall, which opens the session.
        self._transcript = data.get("transcript_path") or self._transcript
        if self._since is None:
            # A second earlier: the transcript's own clock dates the prompt's entry a moment before this hook runs.
            at = datetime.now(timezone.utc) - timedelta(seconds=1)
            self._since = at.strftime("%Y-%m-%dT%H:%M:%S.") + f"{at.microsecond // 1000:03d}Z"
        if self.conversation.thread is None and data.get("session_id"):
            self.conversation.thread = data["session_id"]
        block = await self.conversation.arecall(data["prompt"])
        context = "\n\n".join(p for p in (GUIDE, block) if p)
        return {"hookSpecificOutput": {"hookEventName": "UserPromptSubmit", "additionalContext": context}}

    async def _on_stop(self, data: HookInput, _tool_use_id: str | None, _ctx: HookContext) -> HookJSONOutput:
        if data["hook_event_name"] == "Stop":
            self.conversation.did(data.get("last_assistant_message") or "")
            # What the run's model calls used so far, for an end that comes without `end()` (the adapter's
            # `Conversations`): `end()` reads it again, whole.
            self._transcript = data.get("transcript_path") or self._transcript
            usage = await asyncio.to_thread(usage_of_transcript, self._transcript, self._since)
            if usage is not None:
                self.conversation.usage = usage
        return {}
