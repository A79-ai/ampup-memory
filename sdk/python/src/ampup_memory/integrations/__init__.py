"""Framework adapters: an agent built on a framework runs each conversation as a memory session, recalls before it
answers, and remembers what should outlast the conversation.

Each adapter is one object per conversation, but Google ADK's and LiteLLM's, which serve many:

- `ampup_memory.integrations.claude_agent_sdk.ClaudeAgentMemory` (`pip install "ampup-memory[claude-agent-sdk]"`)
- `ampup_memory.integrations.openai_agents.OpenAIAgentsMemory` (`pip install "ampup-memory[openai-agents]"`)
- `ampup_memory.integrations.langgraph.LangGraphMemory` (`pip install "ampup-memory[langgraph]"`)
- `ampup_memory.integrations.google_adk.GoogleADKMemory` (`pip install "ampup-memory[google-adk]"`)
- `ampup_memory.integrations.crewai.CrewAIMemory` (`pip install "ampup-memory[crewai]"`)
- `ampup_memory.integrations.pydantic_ai.PydanticAIMemory` (`pip install "ampup-memory[pydantic-ai]"`)
- `ampup_memory.integrations.litellm.callback`, a LiteLLM proxy callback (`pip install "ampup-memory[litellm]"`)

They share `Conversation`, which any other framework can drive the same way, and `Conversations`, many of them by
key.
"""

from ampup_memory.integrations._core import GUIDE, Conversation, Conversations, guide, transcript

__all__ = ["GUIDE", "Conversation", "Conversations", "guide", "transcript"]
