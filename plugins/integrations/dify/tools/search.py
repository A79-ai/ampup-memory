from collections.abc import Generator
from typing import Any

from dify_plugin import Tool
from dify_plugin.entities.tool import ToolInvokeMessage

from ampup_client import search


class SearchTool(Tool):
    def _invoke(self, tool_parameters: dict[str, Any]) -> Generator[ToolInvokeMessage, None, None]:
        query = str(tool_parameters.get("query") or "").strip()
        k = max(1, min(50, int(tool_parameters.get("max_results") or 10)))
        found = search(self.runtime.credentials, query, k)
        lines = [f"- {p['text']} ({p['source']}, {p['occurred_at']})" for p in found["passages"]]
        lines += [f"- {f.get('entity')} {f.get('predicate')}: {f.get('value')}" for f in found["facts"]]
        yield self.create_text_message("\n".join(lines) if lines else f"Nothing in memory matches {query!r}.")
        yield self.create_json_message(found)
