"""Framework adapters: an agent built on a framework runs each conversation as a memory session, recalls before it
answers, and remembers what should outlast the conversation.

Each adapter is one object per conversation, but those for Google ADK, LiteLLM, Microsoft Agent Framework, Agno and
Bedrock AgentCore, which serve many (one memory session each):

- `ampup_memory.integrations.claude_agent_sdk.ClaudeAgentMemory` (`pip install "ampup-memory[claude-agent-sdk]"`)
- `ampup_memory.integrations.openai_agents.OpenAIAgentsMemory` (`pip install "ampup-memory[openai-agents]"`)
- `ampup_memory.integrations.langgraph.LangGraphMemory` (`pip install "ampup-memory[langgraph]"`)
- `ampup_memory.integrations.google_adk.GoogleADKMemory` (`pip install "ampup-memory[google-adk]"`)
- `ampup_memory.integrations.crewai.CrewAIMemory` (`pip install "ampup-memory[crewai]"`)
- `ampup_memory.integrations.pydantic_ai.PydanticAIMemory` (`pip install "ampup-memory[pydantic-ai]"`)
- `ampup_memory.integrations.litellm.callback`, a LiteLLM proxy callback (`pip install "ampup-memory[litellm]"`)
- `ampup_memory.integrations.llamaindex.LlamaIndexMemory` (`pip install "ampup-memory[llamaindex]"`)
- `ampup_memory.integrations.agent_framework.AgentFrameworkMemory` (`pip install "ampup-memory[agent-framework]"`)
- `ampup_memory.integrations.strands.StrandsMemory` (`pip install "ampup-memory[strands]"`)
- `ampup_memory.integrations.agno.AgnoMemory` (`pip install "ampup-memory[agno]"`)
- `ampup_memory.integrations.smolagents.SmolagentsMemory` (`pip install "ampup-memory[smolagents]"`)
- `ampup_memory.integrations.ag2.AG2Memory` (`pip install "ampup-memory[ag2]"`)
- `ampup_memory.integrations.haystack.HaystackMemory` (`pip install "ampup-memory[haystack]"`)
- `ampup_memory.integrations.bedrock_agentcore.AgentCoreMemory` (`pip install "ampup-memory[bedrock-agentcore]"`)

and for voice agents, one per call but Vapi's, which serves every call:

- `ampup_memory.integrations.pipecat.PipecatMemory`, a frame processor (`pip install "ampup-memory[pipecat]"`)
- `ampup_memory.integrations.livekit.LiveKitMemory` and `MemoryAgent` (`pip install "ampup-memory[livekit]"`)
- `ampup_memory.integrations.vapi.VapiMemory`, a webhook for Vapi's tool calls and end-of-call reports (no extra)

They share `Conversation`, which any other framework can drive the same way, and `Conversations`, many of them by
key.
"""

from ampup_memory.integrations._core import GUIDE, Conversation, Conversations, guide, transcript

__all__ = ["GUIDE", "Conversation", "Conversations", "guide", "transcript"]
