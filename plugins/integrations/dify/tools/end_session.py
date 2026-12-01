from collections.abc import Generator
from typing import Any

from dify_plugin import Tool
from dify_plugin.entities.tool import ToolInvokeMessage

from ampup_client import call


class EndSessionTool(Tool):
    def _invoke(self, tool_parameters: dict[str, Any]) -> Generator[ToolInvokeMessage, None, None]:
        body: dict[str, Any] = {"session_id": str(tool_parameters.get("session_id") or "").strip()}
        for name in ("outcome", "transcript"):
            if tool_parameters.get(name):
                body[name] = str(tool_parameters[name])
        reward = tool_parameters.get("reward")
        if reward not in (None, ""):
            body["reward"] = max(-1.0, min(1.0, float(reward)))
        ended = call(self.runtime.credentials, "POST", "/sessions/end", body)
        yield self.create_text_message(f"Session {ended.get('session_id')} ended.")
        yield self.create_json_message(ended)
