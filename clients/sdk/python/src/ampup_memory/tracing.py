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
import os
import threading

from opentelemetry import trace
from opentelemetry.context import Context
from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
from opentelemetry.sdk.resources import Resource
from opentelemetry.sdk.trace import ReadableSpan, Span, SpanProcessor, TracerProvider
from opentelemetry.sdk.trace.export import BatchSpanProcessor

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
        return top and (method in ("initialize", "tools/list", "ping") or method.startswith("notifications/"))

    def on_start(self, span: Span, parent_context: Context | None = None) -> None:
        if span.parent is None or span.parent.is_remote:
            with self._lock:
                self._held.setdefault(span.context.trace_id, [])

    def on_end(self, span: ReadableSpan) -> None:
        top = span.parent is None or span.parent.is_remote
        if self._housekeeping(span):
            with self._lock:
                self._held.pop(span.context.trace_id, None)
            return
        with self._lock:
            held = self._held.pop(span.context.trace_id, None) if top else self._held.get(span.context.trace_id)
            if held is not None and not top:
                held.append(span)
                return
        for s in [*(held or []), span]:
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
            instrumentor.instrument(tracer_provider=provider)
        traced.append(framework)
    return traced
