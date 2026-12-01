"""AmpUp Memory for the OpenAI Agents SDK (`pip install "ampup-memory[openai-agents]"`).

    memory = OpenAIAgentsMemory()
    agent = Agent(name="Assistant", instructions="...", tools=[*memory.tools])
    async with memory:  # ends the session with its transcript on the way out
        result = await Runner.run(agent, "...", hooks=memory.hooks, run_config=memory.run_config())

`run_config()` adds a model-input filter: on a user's new message it starts the session (on the first) and asks for
advice, and every model call of the turn gets the guide and what memory had appended to its instructions. `hooks`
keep the agent's final output for the transcript. `tools` are `search_memory` and `remember_memory`.
"""

from __future__ import annotations

import dataclasses
from typing import Any

from agents import Agent, FunctionTool, RunConfig, RunHooks, function_tool
from agents.run import CallModelData, ModelInputData
from agents.run_context import AgentHookContext

from ampup_memory.client import AmpUpMemory
from ampup_memory.integrations._core import GUIDE, REMEMBER_DESCRIPTION, SEARCH_DESCRIPTION, Conversation


class OpenAIAgentsMemory:
    """One conversation's memory for an OpenAI agent: `tools`, `hooks` and `run_config()`."""

    def __init__(
        self,
        memory: AmpUpMemory | None = None,
        *,
        harness: str = "openai-agents",
        thread: str | None = None,
        keep: bool = True,
    ) -> None:
        self.conversation = c = Conversation(memory, harness=harness, thread=thread, keep=keep)
        self.hooks: RunHooks[Any] = _Hooks(c)

        async def search_memory(query: str) -> str:
            return await c.asearch(query)

        async def remember_memory(body: str) -> str:
            return await c.aremember(body)

        self.tools: list[FunctionTool] = [
            function_tool(search_memory, description_override=SEARCH_DESCRIPTION, use_docstring_info=False),
            function_tool(remember_memory, description_override=REMEMBER_DESCRIPTION, use_docstring_info=False),
        ]

    def run_config(self, base: RunConfig | None = None) -> RunConfig:
        """`base` (or a default `RunConfig`) with the filter that brings memory to each model call."""
        return dataclasses.replace(base or RunConfig(), call_model_input_filter=self._filter)

    async def _filter(self, data: CallModelData[Any]) -> ModelInputData:
        prompt = _last_user_text(data.model_data.input)
        block = await self.conversation.arecall(prompt) if prompt else self.conversation.context
        extra = "\n\n".join(p for p in (GUIDE, block) if p)
        instructions = "\n\n".join(p for p in (data.model_data.instructions, extra) if p)
        return ModelInputData(input=data.model_data.input, instructions=instructions)

    async def end(
        self, outcome: str | None = None, reward: float | None = None, reason: str | None = None
    ) -> dict[str, Any] | None:
        """End the session (once): its transcript, what came of it and, if known, a reward from -1 to 1."""
        return await self.conversation.aend(outcome, reward, reason)

    async def __aenter__(self) -> OpenAIAgentsMemory:  # noqa: PYI034 (typing.Self needs 3.11)
        return self

    async def __aexit__(self, *exc: object) -> None:
        await self.end()


class _Hooks(RunHooks[Any]):
    def __init__(self, conversation: Conversation) -> None:
        self._c = conversation

    async def on_agent_end(self, context: AgentHookContext[Any], agent: Agent[Any], output: Any) -> None:
        self._c.did(output if isinstance(output, str) else str(output))


def _last_user_text(items: list[Any]) -> str:
    """The text of the last user message in a model call's input."""
    for item in reversed(items):
        if isinstance(item, dict) and item.get("role") == "user":
            content = item.get("content")
            if isinstance(content, str):
                return content
            if isinstance(content, list):
                return " ".join(str(p.get("text", "")) for p in content if isinstance(p, dict) and "text" in p)
    return ""
