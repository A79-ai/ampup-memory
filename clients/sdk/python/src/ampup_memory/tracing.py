"""Trace an agent built on the Claude Agent SDK or Agno with one line (`pip install "ampup-memory[tracing]"`).

    import ampup_memory.tracing; ampup_memory.tracing.instrument(readers="group:eng")

Every run then goes out over OTLP/HTTP as OpenInference spans: the agent's run with its `session.id`, each model
call (Agno) and each tool call, with their messages, arguments, results and tokens. Any OTLP backend takes them;
an AmpUp Memory server (`<server>/v1/traces` with an ingest key) groups each session's traces into one conversation
its readers can search. Where they go is the standard `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` /
`OTEL_EXPORTER_OTLP_TRACES_HEADERS` (or `OTEL_EXPORTER_OTLP_*`), or `endpoint` and `token` here; `OTEL_SERVICE_NAME`
names the service (else the framework traced: `claude-agent-sdk`, `agno`). Set `OPENINFERENCE_HIDE_INPUTS` / `OPENINFERENCE_HIDE_OUTPUTS` to keep message text out.
"""

from __future__ import annotations

import importlib.util
import logging
import os
import sys
import threading
from datetime import datetime
from pathlib import Path
from typing import Any

from opentelemetry import trace
from opentelemetry.context import Context
from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
from opentelemetry.sdk.resources import Resource
from opentelemetry.sdk.trace import ReadableSpan, Span, SpanProcessor, TracerProvider
from opentelemetry.sdk.trace.export import BatchSpanProcessor

log = logging.getLogger(__name__)

# The framework's module, then the OpenInference instrumentor that traces it.
FRAMEWORKS = {
    "claude_agent_sdk": ("openinference.instrumentation.claude_agent_sdk", "ClaudeAgentSDKInstrumentor"),
    "agno": ("openinference.instrumentation.agno", "AgnoInstrumentor"),
}


class _WholeRuns(SpanProcessor):
    """Sends each run's spans in one export, once its top span ends. The instrumentors name a run's session on its
    top span alone (the Claude Agent SDK's only when the run ends), and a backend can tell whose session a tool call
    of a long run is only when they arrive together."""

    def __init__(self, export: SpanProcessor) -> None:
        self._export = export
        self._held: dict[int, list[ReadableSpan]] = {}  # ponytail: a top span never ended holds its run's spans
        self._lock = threading.Lock()

    @staticmethod
    def _housekeeping(span: ReadableSpan) -> bool:
        """A trace of its own for an MCP connection's setup (`initialize`, `notifications/initialized`, `tools/list`,
        `ping`), as the MCP SDK traces the in-process server an adapter's tools run on: no run's work, and no session
        to read it with, so not sent. Nor is a tool call that server traces with no parent at all (`tools/call`):
        Claude Code sends an in-process tool's call without the run's trace context, so the MCP SDK starts a trace
        of its own for it, a second copy of a call the run's trace already has (its tool span, with the arguments
        and the result), with no session. One whose caller sent its context (a remote parent) is a run's, and kept."""
        attrs = span.attributes or {}
        method = str(attrs.get("mcp.method.name", ""))
        top = span.parent is None or span.parent.is_remote
        if method == "tools/call":
            return span.parent is None
        return top and _setup(method)

    def on_start(self, span: Span, parent_context: Context | None = None) -> None:
        if span.parent is None or span.parent.is_remote:
            with self._lock:
                self._held.setdefault(span.context.trace_id, [])

    def on_end(self, span: ReadableSpan) -> None:
        top = span.parent is None or span.parent.is_remote
        if self._housekeeping(span):
            if top:  # a trace of its own: nothing of it is sent
                with self._lock:
                    self._held.pop(span.context.trace_id, None)
            return
        with self._lock:
            held = self._held.pop(span.context.trace_id, None) if top else self._held.get(span.context.trace_id)
            if held is not None and not top:
                held.append(span)
                return
        for s in _run(held or [], span) if top else [*(held or []), span]:
            self._export.on_end(s)

    def shutdown(self) -> None:
        self.force_flush()
        self._export.shutdown()

    def force_flush(self, timeout_millis: int = 30000) -> bool:
        with self._lock:
            held, self._held = self._held, {}
        for spans in held.values():
            for s in spans:
                self._export.on_end(s)
        return self._export.force_flush(timeout_millis)


def _setup(method: str) -> bool:
    return method in ("initialize", "tools/list", "ping") or method.startswith("notifications/")


def _run(spans: list[ReadableSpan], top: ReadableSpan) -> list[ReadableSpan]:
    """A Claude Agent SDK run's spans as they are sent (any other's as they are): without what the MCP SDK traces of
    the in-process server its tools run on, a connection's setup and a `tools/call` copy of a call the run already has
    as a tool span (with its arguments and result), and with each Claude Code sub-agent's tokens on its span
    (`_sub_agent_tokens`)."""
    if not top.name.startswith("ClaudeAgentSDK."):
        return [*spans, top]
    tools = {str((s.attributes or {}).get("tool.name", "")) for s in spans if _kind(s) == "TOOL"}

    def mcp_copy(s: ReadableSpan) -> bool:
        a = s.attributes or {}
        method, name = str(a.get("mcp.method.name", "")), str(a.get("gen_ai.tool.name", ""))
        if method == "tools/call":
            return any(t == name or t.endswith(f"__{name}") for t in tools)
        return _setup(method)

    kept = [s for s in spans if not mcp_copy(s)]
    try:
        kept = _sub_agent_tokens(kept, top)
    except Exception as e:  # noqa: BLE001 (a trace is sent without them rather than not at all)
        log.warning("AmpUp Memory: no sub-agent tokens for this trace: %s", e)
    return [*kept, top]


def _kind(span: ReadableSpan) -> str:
    return str((span.attributes or {}).get("openinference.span.kind", ""))


def _sub_agent_tokens(spans: list[ReadableSpan], top: ReadableSpan) -> list[ReadableSpan]:
    """The run's spans with what each Claude Code sub-agent's model calls used on its agent span. The Claude Agent
    SDK's run span says only what the main agent used (its result's); each sub-agent's calls are in its own
    transcript (`<session>/subagents/agent-*.jsonl` under the Claude config's projects), whole and its alone. The
    run's sub-agents are those whose transcript began during it, matched to its sub-agent spans in the order they
    began (all of them on the first, where the counts differ), with their calls up to the run's end."""
    agents = sorted((s for s in spans if _kind(s) == "AGENT"), key=lambda s: s.start_time or 0)
    session = (top.attributes or {}).get("session.id")
    if not agents or not session or top.start_time is None or top.end_time is None:
        return spans
    from ampup_memory.integrations._core import _lines, tally

    home = Path(os.environ.get("CLAUDE_CONFIG_DIR") or Path.home() / ".claude")
    runs: list[tuple[float, dict[str, Any]]] = []
    for f in home.glob(f"projects/*/{session}/subagents/*.jsonl"):
        # Its calls up to the run's end: a background sub-agent may go on after it, in the session but not the run.
        end = top.end_time / 1e9
        entries = [e for e in _lines(f.read_text(errors="replace")) if (_when(e) or 0) <= end]
        times = [t for t in map(_when, entries) if t is not None]
        began = min(times) if times else None
        usage = tally(entries)
        if began is not None and usage and top.start_time / 1e9 - 1 <= began:
            runs.append((began, usage))
    if not runs:
        return spans
    runs.sort(key=lambda r: r[0])
    usages = [u for _, u in runs]
    if len(usages) != len(agents):
        usages = [_sum(usages)]
    with_tokens = {id(a): _with_usage(a, u) for a, u in zip(agents, usages)}
    return [with_tokens.get(id(s), s) for s in spans]


def _when(entry: dict[str, Any]) -> float | None:
    try:
        return datetime.fromisoformat(str(entry["timestamp"]).replace("Z", "+00:00")).timestamp()
    except (KeyError, ValueError):
        return None


def _sum(usages: list[dict[str, Any]]) -> dict[str, Any]:
    models: dict[str, dict[str, int]] = {}
    for u in usages:
        for m, c in u["models"].items():
            t = models.setdefault(m, dict.fromkeys(c, 0))
            for k, v in c.items():
                t[k] = t.get(k, 0) + v
    return {"models": models}


def _with_usage(span: ReadableSpan, usage: dict[str, Any]) -> ReadableSpan:
    """A copy of `span` saying `usage`'s tokens as OpenInference does (prompt counts cache reads and writes), and its
    model where it says none."""
    models = usage["models"]
    c = {k: sum(m.get(k, 0) for m in models.values()) for k in ("input", "cache_write", "cache_read", "output")}
    prompt = c["input"] + c["cache_write"] + c["cache_read"]
    attrs = dict(span.attributes or {})
    attrs.update(
        {
            "llm.token_count.prompt": prompt,
            "llm.token_count.completion": c["output"],
            "llm.token_count.total": prompt + c["output"],
            "llm.token_count.prompt_details.cache_read": c["cache_read"],
            "llm.token_count.prompt_details.cache_write": c["cache_write"],
        }
    )
    if "llm.model_name" not in attrs and models:
        attrs["llm.model_name"] = max(models, key=lambda m: models[m].get("calls", 0))
    return ReadableSpan(
        name=span.name,
        context=span.context,
        parent=span.parent,
        resource=span.resource,
        attributes=attrs,
        events=span.events,
        links=span.links,
        kind=span.kind,
        status=span.status,
        start_time=span.start_time,
        end_time=span.end_time,
        instrumentation_scope=span.instrumentation_scope,
    )


def _rebind(original: Any, wrapped: Any) -> None:
    """Point every loaded module's name for `original` at `wrapped`: an app that imported `query` from the Claude
    Agent SDK before `instrument()` (`from claude_agent_sdk import query` at its top) holds the function the
    instrumentor replaced, and its runs would go untraced."""
    for module in list(sys.modules.values()):
        names = getattr(module, "__dict__", None)
        if not isinstance(names, dict) or module is None:
            continue
        for name, value in list(names.items()):
            if value is original:
                try:
                    setattr(module, name, wrapped)
                except (AttributeError, TypeError):
                    continue


def instrument(
    *,
    endpoint: str | None = None,
    token: str | None = None,
    readers: str | None = None,
    tracer_provider: TracerProvider | None = None,
) -> list[str]:
    """Export the runs of every installed framework, and return the frameworks traced.

    `endpoint` is the OTLP traces URL and `token` its bearer token (both default to the `OTEL_EXPORTER_OTLP_*`
    environment). `readers` names who may read the traces on an AmpUp Memory server (`group:eng,user:amy@x.com`),
    which refuses a batch that names none unless its ingest key does. Spans go to `tracer_provider`, else the global
    one when the app has set it up, else one made here and set as the global one.
    """
    headers = {}
    if token:
        headers["authorization"] = f"Bearer {token}"
    if readers:
        headers["x-memstore-readers"] = readers
    provider = tracer_provider or trace.get_tracer_provider()
    if not isinstance(provider, TracerProvider):
        # Named for the framework it traces where `OTEL_SERVICE_NAME` names nothing (else `unknown_service:python`).
        installed = [f for f in FRAMEWORKS if importlib.util.find_spec(f) is not None]
        name = os.environ.get("OTEL_SERVICE_NAME") or (installed[0].replace("_", "-") if installed else None)
        provider = TracerProvider(resource=Resource.create({"service.name": name} if name else {}))
        trace.set_tracer_provider(provider)
    exporter = OTLPSpanExporter(endpoint=endpoint, headers=headers or None)
    provider.add_span_processor(_WholeRuns(BatchSpanProcessor(exporter)))
    traced = []
    for framework, (module, name) in FRAMEWORKS.items():
        if importlib.util.find_spec(framework) is None:
            continue
        instrumentor = getattr(importlib.import_module(module), name)()
        if not instrumentor.is_instrumented_by_opentelemetry:
            sdk = importlib.import_module(framework)
            original = getattr(sdk, "query", None)
            instrumentor.instrument(tracer_provider=provider)
            wrapped = getattr(sdk, "query", None)
            if original is not None and wrapped is not original:
                _rebind(original, wrapped)
        traced.append(framework)
    return traced
