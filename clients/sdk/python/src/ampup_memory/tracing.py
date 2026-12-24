"""Trace an agent built on the Claude Agent SDK or Agno with one line (`pip install "ampup-memory[tracing]"`).

    import ampup_memory.tracing; ampup_memory.tracing.instrument(readers="group:eng")

Every run then goes out over OTLP/HTTP as OpenInference spans: the agent's run with its `session.id`, each model
call and each tool call (under the call that asked for it), with their messages, arguments, results and tokens. A
Claude Agent SDK run's span also says what its result did (turns, API time, cost), and each hook callback the app
gave it is a span of its own. Any OTLP backend takes them;
an AmpUp Memory server (`<server>/v1/traces` with an ingest key) groups each session's traces into one conversation
its readers can search. Where they go is the standard `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` /
`OTEL_EXPORTER_OTLP_TRACES_HEADERS` (or `OTEL_EXPORTER_OTLP_*`), or `endpoint` and `token` here; `OTEL_SERVICE_NAME`
names the service (else the framework traced: `claude-agent-sdk`, `agno`). Set `OPENINFERENCE_HIDE_INPUTS` / `OPENINFERENCE_HIDE_OUTPUTS` to keep message text out.
"""

from __future__ import annotations

import importlib.util
import json
import logging
import os
import sys
import threading
import time
from collections import deque
from concurrent.futures import Future, ThreadPoolExecutor, wait
from datetime import datetime
from pathlib import Path
from typing import Any

from opentelemetry import trace
from opentelemetry.context import Context
from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
from opentelemetry.sdk.resources import Resource
from opentelemetry.sdk.trace import Event, ReadableSpan, Span, SpanProcessor, TracerProvider
from opentelemetry.sdk.trace.export import BatchSpanProcessor
from opentelemetry.sdk.trace.id_generator import RandomIdGenerator
from opentelemetry.trace import SpanContext, SpanKind, Status, StatusCode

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
        # A run's end reads its session's transcripts (`_run`): off the app's thread, which ends the run's span.
        self._ends = ThreadPoolExecutor(max_workers=1, thread_name_prefix="ampup-memory-trace")
        self._pending: set[Future[None]] = set()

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
        if not top:
            for s in [*(held or []), span]:
                self._emit(s)
            return
        done = self._ends.submit(self._send, held or [], span)
        with self._lock:
            self._pending.add(done)
        done.add_done_callback(self._settled)

    def _send(self, held: list[ReadableSpan], top: ReadableSpan) -> None:
        try:
            spans = _run(held, top)
        except Exception as e:  # noqa: BLE001 (sent as they are rather than not at all)
            log.warning("AmpUp Memory: trace sent as traced: %s", e)
            spans = [*held, top]
        for s in spans:
            self._emit(s)

    def _emit(self, span: ReadableSpan) -> None:
        """The one way out: every span, whatever held it or traced it, without what is hidden."""
        self._export.on_end(_scrubbed(span))

    def _settled(self, done: Future[None]) -> None:
        with self._lock:
            self._pending.discard(done)

    def shutdown(self) -> None:
        self.force_flush()
        self._ends.shutdown(wait=True)
        self._export.shutdown()

    def force_flush(self, timeout_millis: int = 30000) -> bool:
        with self._lock:
            pending = list(self._pending)
        wait(pending, timeout=timeout_millis / 1000)
        with self._lock:
            held, self._held = self._held, {}
        for spans in held.values():
            for s in spans:
                self._emit(s)
        return self._export.force_flush(timeout_millis)


_ids = RandomIdGenerator()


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
    session = str((top.attributes or {}).get("session.id") or "")
    start, end = (top.start_time or 0) / 1e9, (top.end_time or 0) / 1e9
    result = _take(_results, session, start, end)
    hooks = [h for h in _taken(_hooks, session) if start - 1 <= h["start"] <= end + 1]
    try:
        kept, asked = _sub_agent_tokens(kept, top, result)
    except Exception as e:  # noqa: BLE001 (a trace is sent without them rather than not at all)
        log.warning("AmpUp Memory: no model calls for this trace: %s", e)
        asked = {}
    kept = _nested(kept, asked)
    kept += _hook_spans(hooks, kept, top)
    if result is not None:
        top = _copy(top, attrs={**(top.attributes or {}), **_result_attrs(result)})
    return [*kept, top]


def _kind(span: ReadableSpan) -> str:
    return str((span.attributes or {}).get("openinference.span.kind", ""))


def _sub_agent_tokens(
    spans: list[ReadableSpan], top: ReadableSpan, result: dict[str, Any] | None = None
) -> tuple[list[ReadableSpan], dict[str, SpanContext]]:
    """The run's spans with what each Claude Code sub-agent's model calls used on its agent span, and a span per model
    call, each under its agent's span (`_model_calls`). The Claude Agent SDK traces neither: its run span says only
    what the main agent used (its result's), and no call is a span of its own. Each call is in a transcript under the
    Claude config's projects, whole: the main agent's in `<session>.jsonl`, each sub-agent's in
    `<session>/subagents/agent-*.jsonl`. The run's sub-agents are those whose transcript began during it, matched to
    its sub-agent spans in the order they began (all of them on the first, where the counts differ), with their calls
    up to the run's end. Also which call asked for each tool call (by its id), and, where the run's result says more
    than its calls do (Claude Code's calls that no transcript keeps, such as the one that titles a session), a span
    for the rest (`_unlogged`)."""
    asked: dict[str, SpanContext] = {}
    session = (top.attributes or {}).get("session.id")
    if not session or top.start_time is None or top.end_time is None:
        return spans, asked
    from ampup_memory.integrations._core import _lines, tally

    home = Path(os.environ.get("CLAUDE_CONFIG_DIR") or Path.home() / ".claude")
    start, end = top.start_time / 1e9, top.end_time / 1e9
    # What a background sub-agent does after the run's end is in the session, not the run.
    calls: list[ReadableSpan] = []
    earlier = False
    for f in home.glob(f"projects/*/{session}.jsonl"):
        lines = [e for e in _lines(f.read_text(errors="replace")) if e.get("isSidechain") is not True]
        main = [e for e in lines if start <= (_when(e) or 0) <= end]
        earlier |= any(e.get("type") == "assistant" and (_when(e) or end) < start - 1 for e in lines)
        calls += _model_calls(main, top, top, asked)
    if result is not None and result.get("since") == "start" and earlier:
        # A resumed or forked session's totals, earlier runs' with this one's: not this run's to say.
        for k in ("models", "cost_usd", "duration_api_ms"):
            result.pop(k, None)
    # A call span makes the server count call spans alone, the run span's tokens no more. The main agent's calls must
    # say what the run's result did (a reply written after the run's end, or one that came after the result, would
    # make them disagree): else the trace goes without call spans, as it did before them.
    said = (top.attributes or {}).get("llm.token_count.total")
    found = sum(int(str((c.attributes or {}).get("llm.token_count.total") or 0)) for c in calls)
    if calls and (said is None or found != int(str(said))):
        log.warning("AmpUp Memory: no model-call spans: the run's calls say %s tokens, its result %s", found, said)
        calls, asked = [], {}
    main_ok = bool(calls)
    agents = sorted((s for s in spans if _kind(s) == "AGENT"), key=lambda s: s.start_time or 0)
    runs: list[tuple[float, list[dict[str, Any]]]] = []
    for f in home.glob(f"projects/*/{session}/subagents/*.jsonl"):
        entries = [e for e in _lines(f.read_text(errors="replace")) if (_when(e) or 0) <= end]
        times = [t for t in map(_when, entries) if t is not None]
        if times and start - 1 <= min(times) and tally(entries):
            runs.append((min(times), entries))
    runs.sort(key=lambda r: r[0])
    if not agents or not runs:
        return [*spans, *calls, *_unlogged(calls, result, top)], asked
    groups = [entries for _, entries in runs]
    if len(groups) != len(agents):
        groups = [[e for g in groups for e in g]]
    with_tokens: dict[int, ReadableSpan] = {}
    for agent, entries in zip(agents, groups):
        with_tokens[id(agent)] = _with_usage(agent, tally(entries) or {"models": {}})
        if main_ok:
            calls += _model_calls(entries, with_tokens[id(agent)], top, asked)
    return [*(with_tokens.get(id(s), s) for s in spans), *calls, *_unlogged(calls, result, top)], asked


# A model call's text, each part at most this long: what a call read is mostly the earlier calls' (each its own span).
_TEXT = 4000


def _model_calls(
    entries: list[dict[str, Any]],
    parent: ReadableSpan,
    top: ReadableSpan,
    asked: dict[str, SpanContext] | None = None,
) -> list[ReadableSpan]:
    """A span (OpenInference kind LLM) per model call in a transcript's `entries`, under `parent`: its model, reply
    id, tokens and stop reason, what it said (text and tool calls), and what came to it since the call before (the
    prompt, tool results), from when that came to its reply's last part, and how long its first part took. Claude
    Code writes a reply part by part, each line with the call's usage, a part once the model has finished it (so the
    first part's time is the first output's, as an SDK app sees it); a `<synthetic>` one is the harness's, not a
    call. `asked` gets each tool call's id with the span of the call that asked for it."""
    out: list[ReadableSpan] = []
    replies: dict[str, list[dict[str, Any]]] = {}
    before: dict[str, list[dict[str, Any]]] = {}
    pending: list[dict[str, Any]] = []
    for e in entries:
        m = e.get("message")
        if not isinstance(m, dict):
            continue
        if e.get("type") == "assistant" and m.get("id") and isinstance(m.get("usage"), dict):
            if m.get("model") == "<synthetic>":
                continue
            if m["id"] not in replies:
                replies[m["id"]] = []
                before[m["id"]], pending = pending, []
            replies[m["id"]].append(e)
        elif e.get("type") == "user":
            pending.append(e)
    for rid, lines in replies.items():
        m = lines[-1]["message"]
        came = before[rid]
        times = [t for t in (_when(x) for x in [*came[-1:], *lines]) if t is not None]
        if not times:
            continue
        attrs: dict[str, Any] = {
            "openinference.span.kind": "LLM",
            "llm.provider": "anthropic",
            "llm.system": "anthropic",
            "llm.model_name": str(m.get("model") or ""),
            "llm.response.id": rid,
        }
        if m.get("stop_reason"):
            attrs["llm.finish_reason"] = str(m["stop_reason"])
        first = _when(lines[0])
        if first is not None:
            attrs["llm.time_to_first_token_ms"] = max(0, round((first - min(times)) * 1000))
        for i, x in enumerate(came):
            role, text = _said_to(x)
            attrs[f"llm.input_messages.{i}.message.role"] = role
            attrs[f"llm.input_messages.{i}.message.content"] = text
        parts = [b for x in lines for b in (x["message"].get("content") or []) if isinstance(b, dict)]
        attrs["llm.output_messages.0.message.role"] = "assistant"
        attrs["llm.output_messages.0.message.content"] = _said({"content": parts})[1]
        for j, b in enumerate(p for p in parts if p.get("type") == "tool_use"):
            attrs[f"llm.output_messages.0.message.tool_calls.{j}.tool_call.id"] = str(b.get("id"))
            attrs[f"llm.output_messages.0.message.tool_calls.{j}.tool_call.function.name"] = str(b.get("name"))
            attrs[f"llm.output_messages.0.message.tool_calls.{j}.tool_call.function.arguments"] = (
                _REDACTED if _hidden("hide_inputs") else json.dumps(b.get("input"), default=str)[:_TEXT]
            )
        u = m["usage"]
        write = int(u.get("cache_creation_input_tokens") or 0)
        creation = u.get("cache_creation")
        hour = creation.get("ephemeral_1h_input_tokens") if isinstance(creation, dict) else None
        usage = {
            "models": {
                attrs["llm.model_name"]: {
                    "input": int(u.get("input_tokens") or 0),
                    "cache_write": write,
                    "cache_write_1h": min(int(hour or 0), write),
                    "cache_read": int(u.get("cache_read_input_tokens") or 0),
                    "output": int(u.get("output_tokens") or 0),
                }
            }
        }
        span = _new_span("anthropic.messages.create", parent.context, top, _masked(attrs), min(times), max(times))
        if asked is not None:
            for b in parts:
                if b.get("type") == "tool_use" and b.get("id"):
                    asked[str(b["id"])] = span.context
        out.append(_with_usage(span, usage))
    return out


def _new_span(
    name: str, parent: SpanContext, top: ReadableSpan, attrs: dict[str, Any], start: float, end: float
) -> ReadableSpan:
    """A span of `top`'s trace under `parent`, from `start` to `end` (seconds)."""
    return ReadableSpan(
        name=name,
        context=SpanContext(
            trace_id=top.context.trace_id,
            span_id=_ids.generate_span_id(),
            is_remote=False,
            trace_flags=top.context.trace_flags,
        ),
        parent=parent,
        resource=top.resource,
        attributes=attrs,
        kind=SpanKind.CLIENT if attrs.get("openinference.span.kind") == "LLM" else SpanKind.INTERNAL,
        start_time=int(start * 1e9),
        end_time=int(end * 1e9),
        instrumentation_scope=top.instrumentation_scope,
    )


_USAGE_KEYS = ("input", "cache_write", "cache_write_1h", "cache_read", "output")


def _unlogged(calls: list[ReadableSpan], result: dict[str, Any] | None, top: ReadableSpan) -> list[ReadableSpan]:
    """A span (kind LLM) for what the run's result says its models used beyond its model calls' spans, per model:
    Claude Code makes calls no transcript keeps (it titles a session with one). None where the calls account for it
    all, or where the result says less than they do (it can't say this run's alone: a run that resumed a session in
    a process of its own, say)."""
    if not result or not result.get("models") or not calls:
        return []
    found: dict[str, dict[str, int]] = {}
    for c in calls:
        a = c.attributes or {}
        f = found.setdefault(str(a.get("llm.model_name") or ""), dict.fromkeys(_USAGE_KEYS, 0))
        prompt = int(str(a.get("llm.token_count.prompt") or 0))
        read = int(str(a.get("llm.token_count.prompt_details.cache_read") or 0))
        write = int(str(a.get("llm.token_count.prompt_details.cache_write") or 0))
        f["input"] += prompt - read - write
        f["cache_write"] += write
        f["cache_write_1h"] += int(str(a.get("llm.token_count.prompt_details.cache_write_1h") or 0))
        f["cache_read"] += read
        f["output"] += int(str(a.get("llm.token_count.completion") or 0))
    rest: dict[str, dict[str, int]] = {}
    for model, said in result["models"].items():
        f = found.get(model, dict.fromkeys(_USAGE_KEYS, 0))
        left = {k: said.get(k, 0) - f[k] for k in _USAGE_KEYS}
        if any(v < 0 for v in left.values()):
            log.debug("AmpUp Memory: %s's calls say more than the run's result: %s", model, left)
            return []
        if any(left.values()):
            rest[model] = left
    out = []
    end = (top.end_time or 0) / 1e9
    for model, left in rest.items():
        attrs = {
            "openinference.span.kind": "LLM",
            "llm.provider": "anthropic",
            "llm.system": "anthropic",
            "llm.model_name": model,
            "claude_agent_sdk.unlogged_calls": True,
        }
        span = _new_span("anthropic.messages.create (not in transcript)", top.context, top, attrs, end, end)
        out.append(_with_usage(span, {"models": {model: left}}))
    return out


def _nested(spans: list[ReadableSpan], asked: dict[str, SpanContext]) -> list[ReadableSpan]:
    """`spans` with each tool call under the model call that asked for it (where that call is a span), and each
    sub-agent's span under the tool call that started it (`Agent`, or `Task` in older Claude Codes): matched in the
    order they began, where their counts agree."""
    out = []
    for s in spans:
        tool = str((s.attributes or {}).get("tool.id") or "")
        out.append(_copy(s, parent=asked[tool]) if _kind(s) == "TOOL" and tool in asked else s)
    starters = sorted(
        (s for s in out if _kind(s) == "TOOL" and (s.attributes or {}).get("tool.name") in ("Agent", "Task")),
        key=lambda s: s.start_time or 0,
    )
    agents = sorted(
        (s for s in out if _kind(s) == "AGENT" and s.parent is not None and not s.parent.is_remote),
        key=lambda s: s.start_time or 0,
    )
    if starters and len(starters) == len(agents):
        moved = {id(a): _copy(a, parent=t.context) for a, t in zip(agents, starters)}
        out = [moved.get(id(s), s) for s in out]
    return out


def _hook_spans(hooks: list[dict[str, Any]], spans: list[ReadableSpan], top: ReadableSpan) -> list[ReadableSpan]:
    """A span (OpenInference kind CHAIN) per hook callback the app gave the run, under the tool call it was about
    (where it was about one), else the run's: its event, the callback's name, how long it took and what it raised."""
    tools = {str((s.attributes or {}).get("tool.id")): s.context for s in spans if _kind(s) == "TOOL"}
    out = []
    for h in hooks:
        attrs: dict[str, Any] = {
            "openinference.span.kind": "CHAIN",
            "claude_agent_sdk.hook.event_name": h["event"],
            "claude_agent_sdk.hook.callback_name": h["callback"],
        }
        if h.get("tool_use_id"):
            attrs["claude_agent_sdk.hook.tool_use_id"] = h["tool_use_id"]
        span = _new_span(
            f"{h['event']} hook", tools.get(h.get("tool_use_id") or "", top.context), top, attrs, h["start"], h["end"]
        )
        if h.get("error"):
            kind = {"error.type": h["error"].split(":")[0]}  # said even where what it said is hidden
            span = _copy(span, attrs={**attrs, **kind}, status=Status(StatusCode.ERROR, h["error"]))
        out.append(span)
    return out


def _result_attrs(result: dict[str, Any]) -> dict[str, Any]:
    """What the run's result says of the run as a whole: its turns, how long it took and spent waiting on the
    model, why it stopped and what it cost by the SDK's prices (named for the SDK: the run's span already says its
    tokens, and a cost there would be counted with its calls')."""
    attrs: dict[str, Any] = {}
    for key, name in (
        ("num_turns", "num_turns"),
        ("duration_ms", "duration_ms"),
        ("duration_api_ms", "duration_api_ms"),
        ("stop_reason", "stop_reason"),
        ("subtype", "subtype"),
        ("is_error", "is_error"),
    ):
        if result.get(key) is not None:
            attrs[f"claude_agent_sdk.result.{name}"] = result[key]
    if result.get("cost_usd") is not None:
        attrs["claude_agent_sdk.result.cost_usd"] = result["cost_usd"]
    return attrs


def _masked(attrs: dict[str, Any]) -> dict[str, Any]:
    """`attrs` as OpenInference's settings (`OPENINFERENCE_HIDE_INPUTS`, `..._OUTPUTS`, `..._INPUT_MESSAGES`,
    `..._OUTPUT_TEXT`, ...) let a span say them: a call's messages are hidden as its framework's spans' are."""
    try:
        from openinference.instrumentation import TraceConfig  # type: ignore[import-not-found]
        from openinference.instrumentation.config import (  # type: ignore[import-not-found]
            mask_without_externalization,
        )
    except ImportError:
        return attrs
    config = TraceConfig()
    out = {}
    for k, v in attrs.items():
        m = mask_without_externalization(config, k, v)
        if m is not None:
            out[k] = m
    return out


_REDACTED = "__REDACTED__"  # as OpenInference writes it


def _hidden(what: str) -> bool:
    """Whether OpenInference's settings keep `what` out of spans: `hide_inputs` (`OPENINFERENCE_HIDE_INPUTS`) or
    `hide_outputs`. They mask by an attribute's name; a tool's arguments, in the call that asked for it, are an input
    all the same, and its result, in the call it went to, an output, as is a hook's failure."""
    try:
        from openinference.instrumentation import TraceConfig
    except ImportError:
        return False
    return bool(getattr(TraceConfig(), what))


def _scrubbed(span: ReadableSpan) -> ReadableSpan:
    """A span without what an instrumentor leaves in it where inputs or outputs are hidden: a tool's arguments (its
    own span's `tool.parameters`, a message's tool calls), and what it failed with (its status and its events, of
    which an exception's type stays)."""
    attrs = dict(span.attributes or {})
    arguments = [k for k in attrs if k == "tool.parameters" or k.endswith(".tool_call.function.arguments")]
    if arguments and _hidden("hide_inputs"):
        span = _copy(span, attrs={**attrs, **dict.fromkeys(arguments, _REDACTED)})
    if (span.events or span.status.description) and _hidden("hide_outputs"):
        kinds = [(e, (e.attributes or {}).get("exception.type")) for e in span.events]
        events = [Event(e.name, {"exception.type": kind} if kind else {}, e.timestamp) for e, kind in kinds]
        span = _copy(span, status=Status(span.status.status_code), events=events)
    return span


def _said_to(entry: dict[str, Any]) -> tuple[str, str]:
    """What came to a model call (`_said`), without a tool's result or a sub-agent's report where outputs are
    hidden."""
    message = entry["message"]
    role, text = _said(message)
    content = message.get("content")
    output = (entry.get("origin") or {}).get("kind") == "task-notification" or any(
        isinstance(b, dict) and b.get("type") == "tool_result" for b in (content if isinstance(content, list) else [])
    )
    return role, _REDACTED if output and _hidden("hide_outputs") else text


def _said(message: dict[str, Any]) -> tuple[str, str]:
    """A transcript message's role and its text: text parts as they are, a tool's result as its text, a tool call
    and a thought by name only (a tool call's arguments are its own attributes), each part cut at `_TEXT`."""
    content = message.get("content")
    if isinstance(content, str):
        return str(message.get("role") or "user"), content[:_TEXT]
    said = []
    for b in content if isinstance(content, list) else []:
        if not isinstance(b, dict):
            continue
        kind = b.get("type")
        if kind == "text":
            said.append(str(b.get("text", ""))[:_TEXT])
        elif kind == "tool_result":
            r = b.get("content")
            text = r if isinstance(r, str) else " ".join(str(x.get("text", "")) for x in r or [] if isinstance(x, dict))
            said.append(f"[{'error' if b.get('is_error') else 'result'} of {b.get('tool_use_id')}] {text[:_TEXT]}")
        elif kind == "tool_use":
            said.append(f"[calls {b.get('name')}]")
        elif kind == "thinking":
            thought = str(b.get("thinking") or "")[:_TEXT]
            said.append(f"[thinks] {thought}" if thought else "[thinks]")
    # A user turn that only brings tool results is the tools' turn, as OpenInference has it.
    tools_only = bool(said) and all(x.startswith(("[result", "[error")) for x in said)
    return ("tool" if tools_only else str(message.get("role") or "user")), "\n".join(said)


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
    c = {k: sum(m.get(k, 0) for m in models.values()) for k in _USAGE_KEYS}
    prompt = c["input"] + c["cache_write"] + c["cache_read"]
    attrs = dict(span.attributes or {})
    attrs.update(
        {
            "llm.token_count.prompt": prompt,
            "llm.token_count.completion": c["output"],
            "llm.token_count.total": prompt + c["output"],
            "llm.token_count.prompt_details.cache_read": c["cache_read"],
            "llm.token_count.prompt_details.cache_write": c["cache_write"],
            # Of those written, the ones kept for an hour: priced at twice the input rate, not the 5-minute one.
            "llm.token_count.prompt_details.cache_write_1h": min(c["cache_write_1h"], c["cache_write"]),
        }
    )
    if "llm.model_name" not in attrs and models:
        attrs["llm.model_name"] = max(models, key=lambda m: models[m].get("calls", 0))
    return _copy(span, attrs=attrs)


_KEEP: Any = object()


def _copy(
    span: ReadableSpan, *, attrs: Any = _KEEP, parent: Any = _KEEP, status: Any = _KEEP, events: Any = _KEEP
) -> ReadableSpan:
    """A copy of `span` with other attributes, parent, status or events."""
    return ReadableSpan(
        name=span.name,
        context=span.context,
        parent=span.parent if parent is _KEEP else parent,
        resource=span.resource,
        attributes=span.attributes if attrs is _KEEP else attrs,
        events=span.events if events is _KEEP else events,
        links=span.links,
        kind=span.kind,
        status=span.status if status is _KEEP else status,
        start_time=span.start_time,
        end_time=span.end_time,
        instrumentation_scope=span.instrumentation_scope,
    )


# What the Claude Agent SDK's runs said that their spans don't (`_watch`), by session: each run's result (only what
# this run added to its Claude Code's totals, which count every run it made) and each hook callback it ran. Kept
# until the run's top span ends and reads them, the oldest dropped past a few hundred sessions.
_results: dict[str, deque[dict[str, Any]]] = {}
_hooks: dict[str, deque[dict[str, Any]]] = {}
_totals: dict[str, dict[str, Any]] = {}
_state = threading.Lock()


def _note(into: dict[str, deque[dict[str, Any]]], session: str, record: dict[str, Any]) -> None:
    with _state:
        into.setdefault(session, deque(maxlen=64)).append(record)
        while len(into) > 512:
            into.pop(next(iter(into)))


def _taken(into: dict[str, deque[dict[str, Any]]], session: str) -> list[dict[str, Any]]:
    with _state:
        return list(into.pop(session, []))


def _take(into: dict[str, deque[dict[str, Any]]], session: str, start: float, end: float) -> dict[str, Any] | None:
    """The last record for `session` from between `start` and `end` (seconds), taken with those before it."""
    with _state:
        records = into.get(session)
        if not records:
            return None
        found = [r for r in records if start - 1 <= r["at"] <= end + 2]
        for r in [r for r in records if r["at"] <= end + 2]:
            records.remove(r)
        return found[-1] if found else None


def _model_usage(said: Any) -> dict[str, dict[str, int]]:
    out = {}
    for model, u in (said or {}).items():
        if isinstance(u, dict):
            out[model] = {
                ours: int(u.get(theirs) or 0)
                for ours, theirs in (
                    ("input", "inputTokens"),
                    ("cache_write", "cacheCreationInputTokens"),
                    ("cache_write_1h", "cacheCreationEphemeral1hInputTokens"),
                    ("cache_read", "cacheReadInputTokens"),
                    ("output", "outputTokens"),
                )
            }
    return out


def _noted_result(data: dict[str, Any]) -> None:
    """Keep what a result says of its own run: Claude Code's cost, API time and model usage count every run of its
    session (a client's earlier queries', and a resumed or forked session's runs before it, in any process), so this
    run's are what they grew by since the session's last result seen here. Where none was (`since` "start"), they
    are this run's only if the session has no earlier runs, which its run's end checks (`_sub_agent_tokens`)."""
    session = str(data.get("session_id") or "")
    if not session:
        return
    models = _model_usage(data.get("modelUsage"))
    now: dict[str, Any] = {
        "models": models,
        "cost_usd": float(data.get("total_cost_usd") or 0.0),
        "duration_api_ms": int(data.get("duration_api_ms") or 0),
    }
    with _state:
        before = _totals.pop(session, None)
        _totals[session] = now
        while len(_totals) > 512:
            _totals.pop(next(iter(_totals)))
    record = {k: data.get(k) for k in ("num_turns", "duration_ms", "stop_reason", "subtype", "is_error")}
    record.update(now)
    if before and now["cost_usd"] < before["cost_usd"]:
        before = None  # `/clear` sets a session's totals back
    record["since"] = "last" if before else "start"
    if before:
        record["cost_usd"] = round(now["cost_usd"] - before["cost_usd"], 9)
        record["duration_api_ms"] = now["duration_api_ms"] - before["duration_api_ms"]
        record["models"] = {
            m: {k: u[k] - before["models"].get(m, {}).get(k, 0) for k in _USAGE_KEYS} for m, u in models.items()
        }
    record["at"] = time.time()
    _note(_results, session, record)


def _traced_hook(callback: Any) -> Any:
    """`callback` (a hook the app gave the SDK), noting each time it runs (`_hook_spans`)."""
    if getattr(callback, "_ampup_memory_hook", False):
        return callback

    async def hook(input: Any, tool_use_id: Any, context: Any) -> Any:
        start, error = time.time(), None
        try:
            return await callback(input, tool_use_id, context)
        except BaseException as e:
            error = type(e).__name__ if _hidden("hide_outputs") else f"{type(e).__name__}: {e}"[:300]
            raise
        finally:
            said = input if isinstance(input, dict) else {}
            session = str(said.get("session_id") or "")
            if session:
                _note(
                    _hooks,
                    session,
                    {
                        "event": str(said.get("hook_event_name") or "hook"),
                        "callback": str(getattr(callback, "__name__", type(callback).__name__)),
                        "tool_use_id": str(tool_use_id or said.get("tool_use_id") or ""),
                        "start": start,
                        "end": time.time(),
                        "error": error,
                    },
                )

    hook._ampup_memory_hook = True  # type: ignore[attr-defined]
    return hook


def _watch() -> None:
    """Note what the Claude Agent SDK's runs say that its instrumentor's spans don't: each run's result (its turns,
    cost, API time and model usage) and each hook callback the app gave it, as its control protocol (`Query`, one per
    Claude Code process) reads them."""
    try:
        from claude_agent_sdk._internal.query import Query
    except ImportError:
        return
    if getattr(Query, "_ampup_memory_watched", False):
        return
    receive, initialize = Query.receive_messages, Query.initialize

    async def receive_messages(self: Any) -> Any:
        async for data in receive(self):
            if isinstance(data, dict) and data.get("type") == "result":
                try:
                    _noted_result(data)
                except Exception as e:  # noqa: BLE001 (a trace without it rather than a broken run)
                    log.debug("AmpUp Memory: a result not noted: %s", e)
            yield data

    async def initialize_traced(self: Any) -> Any:
        out = await initialize(self)
        callbacks = getattr(self, "hook_callbacks", None)
        if isinstance(callbacks, dict):
            for k, v in list(callbacks.items()):
                callbacks[k] = _traced_hook(v)
        return out

    Query.receive_messages = receive_messages  # type: ignore[method-assign]
    Query.initialize = initialize_traced  # type: ignore[method-assign]
    Query._ampup_memory_watched = True  # type: ignore[attr-defined]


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
        if framework == "claude_agent_sdk":
            _watch()
        traced.append(framework)
    return traced
