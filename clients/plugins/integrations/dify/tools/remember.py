from collections.abc import Generator
from typing import Any

from dify_plugin import Tool
from dify_plugin.entities.tool import ToolInvokeMessage

from ampup_client import call


class RememberTool(Tool):
    def _invoke(self, tool_parameters: dict[str, Any]) -> Generator[ToolInvokeMessage, None, None]:
        text = str(tool_parameters.get("text") or "").strip()
        if not text:
            raise ValueError("nothing to remember")
        body: dict[str, Any] = {"source": str(tool_parameters.get("source") or "").strip() or "dify", "body": text}
        if tool_parameters.get("only_me"):
            body["mine"] = True
        saved = call(self.runtime.credentials, "POST", "/remember", body)
        yield self.create_text_message(f"Remembered ({saved.get('readers') or 'saved'}).")
        yield self.create_json_message(saved)
