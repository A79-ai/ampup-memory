from collections.abc import Generator
from typing import Any

from dify_plugin import Tool
from dify_plugin.entities.tool import ToolInvokeMessage

from ampup_client import call


class StartSessionTool(Tool):
    def _invoke(self, tool_parameters: dict[str, Any]) -> Generator[ToolInvokeMessage, None, None]:
        body = {
            "context": str(tool_parameters.get("task") or "").strip(),
            "harness": str(tool_parameters.get("harness") or "").strip() or "dify",
        }
        session = call(self.runtime.credentials, "POST", "/sessions", body)
        yield self.create_variable_message("session_id", session.get("session_id"))
        text = f"Session {session.get('session_id')} started."
        if session.get("advice"):
            text += f"\n\n{session['advice']}"
        yield self.create_text_message(text)
        yield self.create_json_message(session)
