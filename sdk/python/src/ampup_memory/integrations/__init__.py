"""Framework adapters: an agent built on Claude Agent SDK, OpenAI Agents SDK or LangGraph runs each conversation as a
memory session, recalls before it answers, and remembers what should outlast the conversation.

Each adapter is one object per conversation:

- `ampup_memory.integrations.claude_agent_sdk.ClaudeAgentMemory` (`pip install "ampup-memory[claude-agent-sdk]"`)
- `ampup_memory.integrations.openai_agents.OpenAIAgentsMemory` (`pip install "ampup-memory[openai-agents]"`)
- `ampup_memory.integrations.langgraph.LangGraphMemory` (`pip install "ampup-memory[langgraph]"`)

They share `Conversation`, which any other framework can drive the same way.
"""

from ampup_memory.integrations._core import GUIDE, Conversation, transcript

__all__ = ["GUIDE", "Conversation", "transcript"]
