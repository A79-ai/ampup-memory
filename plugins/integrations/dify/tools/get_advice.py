from collections.abc import Generator
from typing import Any

from dify_plugin import Tool
from dify_plugin.entities.tool import ToolInvokeMessage

from ampup_client import call


class GetAdviceTool(Tool):
    def _invoke(self, tool_parameters: dict[str, Any]) -> Generator[ToolInvokeMessage, None, None]:
        body: dict[str, Any] = {"question": str(tool_parameters.get("question") or "").strip()}
        if tool_parameters.get("session_id"):
            body["session_id"] = str(tool_parameters["session_id"]).strip()
        if tool_parameters.get("moment"):
            body["moment"] = tool_parameters["moment"]
        advice = call(self.runtime.credentials, "POST", "/advice", body)
        yield self.create_text_message(advice.get("advice") or "No advice for this kind of task yet.")
        yield self.create_json_message(advice)
