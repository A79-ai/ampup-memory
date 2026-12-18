// An OpenTelemetry trace as Studio reads it: the spans memstore keeps whole (`/browse {op: "otel_trace"}`, OTLP JSON)
// as the steps of its conversation, a summary for its header, and its spans as a tree. The conversation is read as
// memstore reads it into an `agent_trace` episode (crates/memstore/src/otel.rs: `render`, `inputs`, `outputs`,
// `messages`, `parts`, `indexed`), in the same dialects (OpenTelemetry's GenAI conventions, Vercel's AI SDK,
// OpenInference), so a trace's page says what its episode says. Kept apart from the page, as traceSteps.ts is.

import type { Step } from "./traceSteps";
import type { Score } from "./traceMonitors";

/** An OTLP JSON value (`AnyValue`): one of its fields is set. 64-bit integers arrive as strings. */
export type AnyValue = {
  stringValue?: string;
  boolValue?: boolean;
  intValue?: string | number;
  doubleValue?: number | string;
  arrayValue?: { values?: AnyValue[] };
  kvlistValue?: { values?: KeyValue[] };
  bytesValue?: string;
};
export type KeyValue = { key: string; value?: AnyValue };

/** A span as OTLP JSON says it: a field at its zero value is left out (a root's `parentSpanId`, an unset status). */
export interface OtlpSpan {
  traceId?: string;
  spanId?: string;
  parentSpanId?: string;
  traceState?: string;
  flags?: number;
  name?: string;
  kind?: number;
  startTimeUnixNano?: string | number;
  endTimeUnixNano?: string | number;
  attributes?: KeyValue[];
  droppedAttributesCount?: number;
  events?: {
    timeUnixNano?: string | number;
    name?: string;
    attributes?: KeyValue[];
  }[];
  links?: { traceId?: string; spanId?: string; attributes?: KeyValue[] }[];
  status?: { code?: number; message?: string };
}

/** One span of `otel_trace`'s answer, with its resource and instrumentation scope, each beside its schema URL. */
export interface OtelRow {
  episode: string;
  span: OtlpSpan;
  resource: {
    resource?: { attributes?: KeyValue[]; droppedAttributesCount?: number };
    schemaUrl?: string;
  } | null;
  scope: {
    scope?: { name?: string; version?: string; attributes?: KeyValue[] };
    schemaUrl?: string;
  } | null;
  /** A model call given an answer an earlier call made (the same `gen_ai.response.id`): served from a cache, no
   * model ran, so its tokens aren't counted. Absent where it isn't, and from older servers. */
  cached?: boolean;
}

/** A trace linked to another, as `otel_trace` says it: what the link is (`caused_by` on a background job's root;
 * empty where the link says none) and the linked trace as a list says it. Only a trace the reader may read. */
export interface OtelLinked {
  kind: string;
  span_id: string;
  trace: OtelListed;
}

/** `/browse {op: "otel_trace", trace_id, linked_from?}`. */
export interface OtelTraceAnswer {
  trace_id: string;
  /** The trace's kind, as its list says it; null where no span is the reader's, absent from older servers. */
  kind?: string | null;
  /** The session it is of, where a span of it names one; absent from older servers. */
  session?: string | null;
  /** The traces it links to, and (asked for with `linked_from`) those that link to it; absent from older servers. */
  links?: { to: OtelLinked[]; from?: OtelLinked[] | null };
  spans: OtelRow[];
  /** Past the most spans or bytes one answer holds: the rest were left out. */
  truncated: boolean;
  /** The auto-scores the scope's rules found on it and its spans as they were stored; absent from older servers. */
  scores?: Score[];
  /** The prompt version each of its model calls says it was made from; absent from older servers. */
  prompts?: { span_id: string; name: string; version: string }[];
}

/** A trace as `/browse {op: "otel_traces"}` lists it. */
export interface OtelListed {
  trace_id: string;
  service: string;
  /** Its root span's name. */
  root: string;
  /** What kind of work it is (`agent`, `judge`, `extraction`, `request`, `advice`, `generic`, or one its sender named): which
   * view opens it. Absent from older servers. */
  kind?: string;
  /** What its root says of it (`ampup.trace.*`, by the rest of the name): a judge's `kept`, a request's `route`. */
  attrs?: Record<string, unknown>;
  /** Whether its root failed: one with errors whose root ended well recovered. */
  failed?: boolean;
  /** The session it is of, where a span of it names one (`gen_ai.conversation.id`, `session.id`); null for a trace
   * that names none, absent from older servers. */
  session?: string | null;
  /** The traces it links to, among those listed for this reader; absent from older servers. */
  links?: { trace_id: string; span_id: string; kind: string }[];
  /** It may still be under way: the span at its top names a parent that has not come, or says no end. Absent from
   * older servers. */
  unfinished?: boolean;
  started_at: string;
  duration_ms: number;
  spans: number;
  errors: number;
  /** Its model calls and tool runs, by their spans' names (`chat …`, `execute_tool …`); null where no span is named
   * so (an OpenInference agent's trace, counted on its own page), absent from older servers. */
  calls?: number | null;
  /** Of its model calls, those given an answer an earlier call made (the same `gen_ai.response.id`): served from a
   * cache, no model ran, so their tokens aren't counted. Absent from older servers. */
  cached?: number;
  tools?: number | null;
  /** What its model calls used and reported costing, as its page sums them; null where none said, absent from older
   * servers. */
  input_tokens?: number | null;
  output_tokens?: number | null;
  cost?: number | null;
  /** Where its spans are of more than one session (a run started from inside another session carries its trace
   * on): each session's part, counted as the row counts the whole; absent otherwise and from older servers. */
  sessions?: Record<string, OtelPart>;
  /** The models its calls were made with, the one that made the most calls first; absent from older servers. */
  models?: string[];
  /** The prompt versions its model calls say they were made from (`gen_ai.prompt.*`); absent from older servers. */
  prompts?: { name: string; version: string; calls: number }[];
}

/** One session's part of a trace whose spans are of more than one (`OtelListed.sessions`). */
export type OtelPart = Pick<
  OtelListed,
  "spans" | "calls" | "tools" | "input_tokens" | "output_tokens" | "cost" | "started_at" | "duration_ms"
>;

/** A trace as each session it is of reads it: itself, or, where it is of more than one, each session's part of it
 * with that session's numbers. */
export const bySessionPart = (t: OtelListed): OtelListed[] =>
  t.sessions ? Object.entries(t.sessions).map(([session, part]) => ({ ...t, ...part, session })) : [t];

/** `/browse {op: "otel_traces", days, service?, q?}`: newest first, at most 200 of `total`; with `q`, those whose
 * row says it (its trace id, service, root span's name, kind, session or what its root says of it), of the whole
 * window. */
export interface OtelTracesAnswer {
  days: number;
  traces: OtelListed[];
  total: number;
}

/** `/browse {op: "otel_traces", days, session}`: one session's traces, oldest first, and the traces outside it
 * linked to them either way, and on from those (the background work the session caused). */
export interface OtelSessionAnswer extends OtelTracesAnswer {
  session: string;
  linked: OtelListed[];
}

/** What the page's links and the list call an OpenTelemetry trace: `otel:<trace id>`, apart from a session's id. */
export const OTEL = "otel:";
export const isOtel = (id: string | null | undefined): id is string =>
  !!id && id.startsWith(OTEL);
export const otelId = (traceId: string) => `${OTEL}${traceId}`;

/** What the page's links call the session an OpenTelemetry trace is of: `otel-session:<its id>`, as its sender
 * named it. */
export const OTEL_SESSION = "otel-session:";
export const isOtelSession = (id: string | null | undefined): id is string =>
  !!id && id.startsWith(OTEL_SESSION);
export const otelSessionId = (session: string) => `${OTEL_SESSION}${session}`;
/** Where a trace's or a session's page is (`#/conversation/<entry>`). */
export const entryHref = (entry: string) =>
  `#/conversation/${encodeURIComponent(entry)}`;

/** A value as memstore reads an attribute (`pb_any`): a string, number, boolean, list or object. */
export function anyValue(v: AnyValue | undefined): unknown {
  if (!v) return null;
  if (v.stringValue !== undefined) return v.stringValue;
  if (v.boolValue !== undefined) return v.boolValue;
  if (v.intValue !== undefined) return Number(v.intValue);
  if (v.doubleValue !== undefined)
    return typeof v.doubleValue === "number" ? v.doubleValue : null;
  if (v.arrayValue) return (v.arrayValue.values ?? []).map(anyValue);
  if (v.kvlistValue) return attrsOf(v.kvlistValue.values);
  if (v.bytesValue !== undefined) {
    try {
      return [...atob(v.bytesValue)]
        .map((c) => c.charCodeAt(0).toString(16).padStart(2, "0"))
        .join("");
    } catch {
      return v.bytesValue;
    }
  }
  return null;
}

/** A list of attributes as one object, by key. */
export function attrsOf(kvs: KeyValue[] | undefined): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const kv of kvs ?? []) out[kv.key] = anyValue(kv.value);
  return out;
}

/** `attrs` with the result its `tool.output` events say (Claude Code's: its tool span names only the tool and its
 * input) as `gen_ai.tool.call.result`, where no attribute says one, as otel.rs's `with_tool_output` does: one text
 * (a file's content, a command's output) as itself, more as their JSON. */
function withToolOutput(
  attrs: Record<string, unknown>,
  events: OtlpSpan["events"],
): Record<string, unknown> {
  if (attrs["gen_ai.tool.call.result"] != null) return attrs;
  const said = (events ?? [])
    .filter((e) => e.name === "tool.output")
    .map((e) => attrsOf(e.attributes))
    .filter((o) => Object.keys(o).length > 0)
    .map((o) => {
      const texts = Object.entries(o)
        .filter(
          ([k, v]) =>
            k !== "file_path" && k !== "path" && typeof v === "string",
        )
        .map(([, v]) => v as string);
      return texts.length === 1 ? texts[0]! : JSON.stringify(o);
    });
  return said.length > 0
    ? { ...attrs, "gen_ai.tool.call.result": said.join("\n") }
    : attrs;
}

/** A span read: its ids, name, times (ns, exact), attributes as values, status, and the row it came in. */
export interface Span {
  id: string;
  parent: string;
  name: string;
  kind: number;
  start: bigint;
  end: bigint;
  attrs: Record<string, unknown>;
  /** OTLP's status code: 0 unset, 1 ok, 2 error. */
  status: number;
  /** Its status message where it failed ("error" when it says none). */
  error?: string;
  service: string;
  row: OtelRow;
}

const nano = (v: string | number | undefined): bigint => {
  try {
    return v == null || v === "" ? 0n : BigInt(v);
  } catch {
    return 0n;
  }
};

/** The spans of an answer, once each (a span two senders sent comes once per copy), in start order. */
export function spansOf(rows: OtelRow[]): Span[] {
  const seen = new Set<string>();
  const out: Span[] = [];
  for (const row of rows) {
    const s = row.span ?? {};
    const id = s.spanId ?? "";
    if (id && seen.has(id)) continue;
    if (id) seen.add(id);
    const status = s.status?.code ?? 0;
    const res = attrsOf(row.resource?.resource?.attributes);
    out.push({
      id,
      parent: s.parentSpanId ?? "",
      name: s.name ?? "",
      kind: s.kind ?? 0,
      start: nano(s.startTimeUnixNano),
      end: nano(s.endTimeUnixNano),
      attrs: withToolOutput(attrsOf(s.attributes), s.events),
      status,
      ...(status === 2 ? { error: s.status?.message || "error" } : {}),
      service: text(res["service.name"]) ?? "app",
      row,
    });
  }
  return out.sort((a, b) =>
    a.start < b.start ? -1 : a.start > b.start ? 1 : 0,
  );
}

// Where each dialect says a call's tokens and cost (otel.rs's INPUT_TOKENS, OUTPUT_TOKENS, TOTAL_TOKENS, COST).
const INPUT_TOKENS = [
  "gen_ai.usage.input_tokens",
  "gen_ai.usage.prompt_tokens",
  "ai.usage.promptTokens",
  "ai.usage.inputTokens",
  "llm.token_count.prompt",
];
const OUTPUT_TOKENS = [
  "gen_ai.usage.output_tokens",
  "gen_ai.usage.completion_tokens",
  "ai.usage.completionTokens",
  "ai.usage.outputTokens",
  "llm.token_count.completion",
];
const TOTAL_TOKENS = [
  "gen_ai.usage.total_tokens",
  "ai.usage.totalTokens",
  "llm.token_count.total",
];
const COST = ["gen_ai.usage.total_cost", "gen_ai.usage.cost", "llm.cost.total"];
const MODEL = [
  "gen_ai.response.model",
  "gen_ai.request.model",
  "ai.response.model",
  "ai.model.id",
  "llm.model_name",
];

/** A scalar as text; none for an empty one, an object or a list. */
function text(v: unknown): string | undefined {
  if (typeof v === "string") return v.trim() ? v : undefined;
  if (typeof v === "number" || typeof v === "boolean") return String(v);
  return undefined;
}

/** A value that holds JSON in a string, parsed; anything else as it is. */
function parsed(v: unknown): unknown {
  if (typeof v === "string" && /^\s*[[{]/.test(v)) {
    try {
      return JSON.parse(v) as unknown;
    } catch {
      return v;
    }
  }
  return v;
}

const compact = (v: unknown) => (typeof v === "string" ? v : JSON.stringify(v));
const attr = (s: Span, k: string) => text(s.attrs[k]);
const op = (s: Span) => attr(s, "gen_ai.operation.name") ?? "";
const oiKind = (s: Span) =>
  (attr(s, "openinference.span.kind") ?? "").toUpperCase();
const has = (s: Span, k: string) =>
  Object.prototype.hasOwnProperty.call(s.attrs, k);

/** A tool's run. */
export const isTool = (s: Span) =>
  op(s) === "execute_tool" || s.name === "ai.toolCall" || oiKind(s) === "TOOL";

/** An agent's turn: the span its model calls and tool runs are under. */
export const isTurn = (s: Span) =>
  ["invoke_agent", "agent"].includes(op(s)) || oiKind(s) === "AGENT";

/** A call to a model: what tokens and cost are counted on (an AI SDK's outer span, which repeats its calls' usage,
 * is not one). */
export function isCall(s: Span): boolean {
  const o = op(s);
  return (
    ["chat", "text_completion", "generate_content", "completion"].includes(o) ||
    oiKind(s) === "LLM" ||
    s.name.endsWith(".doGenerate") ||
    s.name.endsWith(".doStream") ||
    (!o &&
      !s.name.startsWith("ai.") &&
      (has(s, "gen_ai.prompt") ||
        has(s, "gen_ai.completion") ||
        has(s, "gen_ai.usage.input_tokens")))
  );
}

/** A span counted as a model call: a call, or, in a trace of none, an agent's run that says its tokens (an
 * OpenInference Agent SDK run, one AGENT span per run), as memstore counts it (otel.rs's `is_counted`). */
const isCounted = (s: Span, hasCalls: boolean) =>
  isCall(s) ||
  (!hasCalls && oiKind(s) === "AGENT" && tokensOf(s).some((n) => n > 0));

export const modelOf = (s: Span) => MODEL.map((k) => attr(s, k)).find(Boolean);

function number(s: Span, keys: string[]): number {
  for (const k of keys) {
    const v = s.attrs[k];
    if (typeof v === "number") return v;
    if (typeof v === "string" && v.trim() && !Number.isNaN(Number(v)))
      return Number(v);
  }
  return 0;
}

/** Its tokens in and out as it says them: where only a total is said, it counts as in. */
export function saidTokensOf(s: Span): [number, number] {
  const i = number(s, INPUT_TOKENS);
  const o = number(s, OUTPUT_TOKENS);
  return i + o === 0 ? [number(s, TOTAL_TOKENS), 0] : [i, o];
}
/** Whether its answer came from a cache: an answer an earlier call made, served again ([`OtelRow.cached`]). */
export const cachedAnswer = (s: Span) => s.row?.cached === true;
/** Its tokens in and out, as counted: none for a call answered from a cache (the call that made the answer counts
 * them), as the server counts them. */
export const tokensOf = (s: Span): [number, number] => (cachedAnswer(s) ? [0, 0] : saidTokensOf(s));
export const costOf = (s: Span) => number(s, COST);

export const toolOf = (s: Span) =>
  ["gen_ai.tool.name", "ai.toolCall.name", "tool.name"]
    .map((k) => attr(s, k))
    .find(Boolean) ?? s.name.replace(/^(execute_tool )+/, "");

function role(r: string): string {
  switch (r.toLowerCase()) {
    case "user":
    case "human":
      return "User";
    case "assistant":
    case "model":
    case "ai":
      return "Assistant";
    case "system":
    case "developer":
      return "System";
    case "tool":
    case "function":
      return "Tool";
    default:
      return first(r, 30);
  }
}

/** A text's first line that says something (a letter or a digit: not a JSON body's lone `{`), cut to `n`
 * characters. */
export function first(s: string, n: number): string {
  const lines = s.split("\n").map((l) => l.trim());
  const line =
    lines.find((l) => /[\p{L}\p{N}]/u.test(l)) ?? lines.find(Boolean) ?? "";
  return [...line].length > n ? `${[...line].slice(0, n).join("")}…` : line;
}

type Said = [who: string, text: string];
type Obj = Record<string, unknown>;
const isObj = (v: unknown): v is Obj =>
  !!v && typeof v === "object" && !Array.isArray(v);

/** The text of a message's content: a string, or its parts (text, a tool call, a tool's response). */
function parts(v: unknown): string[] {
  const p = parsed(v);
  const list = Array.isArray(p) ? p : [p];
  const out: string[] = [];
  for (const x of list) {
    if (typeof x === "string") out.push(x);
    else if (isObj(x)) {
      const kind = typeof x.type === "string" ? x.type : "text";
      if (kind === "tool_call" || kind === "tool-call") {
        const args = x.arguments ?? x.args ?? x.input;
        out.push(
          `calls ${text(x.name ?? x.toolName) ?? ""} with ${args === undefined ? "" : compact(args)}`,
        );
      } else if (kind === "tool_call_response" || kind === "tool-result") {
        const r = x.response ?? x.result ?? x.output;
        if (r !== undefined) out.push(`returned ${compact(r)}`);
      } else {
        const t = text(x.content ?? x.text);
        if (t != null) out.push(t);
      }
    }
  }
  return out;
}

/** Messages a value holds: a list (or the JSON of one) of `{role, content | parts}`, else plain text said by `who`. */
export function messages(v: unknown, who: string): Said[] {
  const p = parsed(v);
  let list: unknown[];
  if (Array.isArray(p)) list = p;
  else if (isObj(p) && "role" in p) list = [p];
  else if (isObj(p) && "messages" in p)
    list = Array.isArray(p.messages) ? p.messages : [];
  else {
    const t = text(p);
    return t != null ? [[who, t]] : [];
  }
  const out: Said[] = [];
  for (const m of list) {
    if (!isObj(m)) continue;
    const r = role(text(m.role) ?? who);
    const c = m.parts ?? m.content;
    const body = c !== undefined ? parts(c).join("\n") : text(m.text);
    if (body != null) out.push([r, body]);
  }
  return out;
}

/** Messages under flattened attributes (`gen_ai.prompt.0.role`, `gen_ai.prompt.0.content`, …). */
function indexed(
  s: Span,
  prefix: string,
  roleK: string,
  contentK: string,
  who: string,
): Said[] {
  const by = new Map<number, { r?: string; c?: string }>();
  for (const [k, v] of Object.entries(s.attrs)) {
    if (!k.startsWith(prefix)) continue;
    const rest = k.slice(prefix.length);
    const dot = rest.indexOf(".");
    if (dot < 0) continue;
    const i = Number(rest.slice(0, dot));
    if (!Number.isInteger(i) || i < 0 || !/^\d+$/.test(rest.slice(0, dot)))
      continue;
    const field = rest.slice(dot);
    const e = by.get(i) ?? {};
    if (field === roleK) e.r = text(v);
    // A content said as a list, one attribute an item (`….message.content.0`), joined by lines.
    else if (
      field === contentK ||
      (field.startsWith(contentK) &&
        /^\.\d+$/.test(field.slice(contentK.length)))
    ) {
      const t = text(v);
      if (t != null) e.c = e.c == null ? t : `${e.c}\n${t}`;
    }
    by.set(i, e);
  }
  return [...by.entries()]
    .sort((a, b) => a[0] - b[0])
    .flatMap(([, e]) => (e.c != null ? [[role(e.r ?? who), e.c] as Said] : []));
}

/** What a model call was given: its system instructions and the messages it was sent, in each dialect. */
export function inputs(s: Span): Said[] {
  const out: Said[] = [];
  if (has(s, "gen_ai.system_instructions"))
    out.push(
      ...parts(s.attrs["gen_ai.system_instructions"]).map(
        (t): Said => ["System", t],
      ),
    );
  for (const k of ["gen_ai.input.messages", "ai.prompt.messages"])
    if (has(s, k)) out.push(...messages(s.attrs[k], "User"));
  if (has(s, "ai.prompt")) {
    const v = parsed(s.attrs["ai.prompt"]);
    if (isObj(v)) {
      const sys = text(v.system);
      if (sys != null) out.push(["System", sys]);
      if (v.messages !== undefined) out.push(...messages(v.messages, "User"));
      const p = text(v.prompt);
      if (p != null) out.push(["User", p]);
    }
  }
  for (const k of ["gen_ai.prompt", "span.input"])
    if (has(s, k)) out.push(...messages(s.attrs[k], "User"));
  out.push(...indexed(s, "gen_ai.prompt.", ".role", ".content", "User"));
  out.push(
    ...indexed(
      s,
      "llm.input_messages.",
      ".message.role",
      ".message.content",
      "User",
    ),
  );
  if (
    !out.length &&
    ["LLM", "AGENT"].includes(oiKind(s)) &&
    has(s, "input.value")
  ) {
    const v = s.attrs["input.value"];
    const p = parsed(v);
    out.push(
      ...(isObj(p) && p.messages !== undefined
        ? messages(p.messages, "User")
        : messages(v, "User")),
    );
  }
  return out;
}

/** What a model call answered, in each dialect. */
export function outputs(s: Span): Said[] {
  const out: Said[] = [];
  for (const k of [
    "gen_ai.output.messages",
    "gen_ai.completion",
    "span.output",
  ])
    if (has(s, k)) out.push(...messages(s.attrs[k], "Assistant"));
  out.push(
    ...indexed(s, "gen_ai.completion.", ".role", ".content", "Assistant"),
  );
  out.push(
    ...indexed(
      s,
      "llm.output_messages.",
      ".message.role",
      ".message.content",
      "Assistant",
    ),
  );
  const t = attr(s, "ai.response.text");
  if (t != null) out.push(["Assistant", t]);
  const calls = parsed(s.attrs["ai.response.toolCalls"]);
  if (Array.isArray(calls))
    for (const c of calls) {
      if (!isObj(c)) continue;
      const args = c.args ?? c.input;
      out.push([
        "Assistant",
        `calls ${text(c.toolName) ?? ""} with ${args === undefined ? "" : compact(args)}`,
      ]);
    }
  // Not where the output messages are said: a reply that only calls tools has no content there, and its
  // `output.value` is that message as JSON.
  const said = Object.keys(s.attrs).some((k) =>
    k.startsWith("llm.output_messages."),
  );
  if (!out.length && !said && ["LLM", "AGENT"].includes(oiKind(s))) {
    const o = attr(s, "output.value");
    if (o != null) out.push(["Assistant", o]);
  }
  return out;
}

/** A step of an OpenTelemetry trace: when it happened (ns), and the span it was read from. `task`: it is a tool
 * run named `Task` that started a sub-agent, whose steps follow it, each naming it as `under` (the Task's span);
 * its `result` is that sub-agent's answer. */
export type OtelStep = Step & {
  at: bigint;
  span: string;
  under?: string;
  task?: Task;
};

/** What a `Task` tool run's arguments say of the sub-agent it starts. */
export interface Task {
  description?: string;
  type?: string;
  prompt?: string;
}

const TOOL_ARGS = [
  "gen_ai.tool.call.arguments",
  "ai.toolCall.args",
  "input.value",
];

/** What a tool run named `Task` says it starts: a sub-agent, by its arguments' `description`, `subagent_type` and
 * `prompt` (as coding agents' Task tool sends them). None for any other span. */
export function taskOf(s: Span): Task | null {
  if (!isTool(s) || toolOf(s) !== "Task") return null;
  const a = parsed(
    TOOL_ARGS.map((k) => s.attrs[k]).find((v) => text(v) != null),
  );
  if (!isObj(a)) return null;
  const word = (v: unknown) => text(v)?.trim() || undefined;
  const out = {
    description: word(a.description),
    type: word(a.subagent_type),
    prompt: word(a.prompt),
  };
  return out.description || out.type ? out : null;
}

const KIND_OF: Record<string, Step["kind"]> = {
  User: "user",
  Assistant: "assistant",
  System: "system",
  Tool: "tool",
};

/**
 * The trace's conversation as steps, in time order: the system's instructions, what the user said, what the model
 * answered, each tool's run with its arguments and result, and each span that failed. As memstore renders it, a
 * message is said once however many model calls sent it again (each chat call re-sends the history), but each call's
 * own answer is said, however alike two calls answered; where the model
 * calls are spans of their own, an agent's outer span (which repeats them) says nothing; and where the tools ran in
 * spans of their own, the messages that carry them again (an assistant's tool call, a tool's message in the next
 * call's input) are left out. Unlike memstore's episode, each tool's run is a step however alike two are, and no
 * step is cut short.
 */
export function otelSteps(spans: Span[]): OtelStep[] {
  const out: OtelStep[] = [];
  const said = new Set<string>();
  const hasCalls = spans.some(isCall);
  const hasTools = spans.some(isTool);
  const turns: Span[] = [];
  // A sub-agent's spans: those under a tool run named Task (the outermost, where one's sub-agent starts another).
  const byId = new Map(spans.map((s) => [s.id, s]));
  const tasks = new Set(spans.filter((s) => taskOf(s)).map((s) => s.id));
  const under = new Map<string, Span>();
  if (tasks.size)
    for (const s of spans) {
      const seen = new Set<string>();
      for (
        let p = byId.get(s.parent);
        p && !seen.has(p.id);
        p = byId.get(p.parent)
      ) {
        seen.add(p.id);
        if (tasks.has(p.id)) under.set(s.id, p);
      }
    }
  // Where the model calls carry their messages the turn's span only repeats them (an outer span's output is all
  // its calls' at once), so it is read only where they carry none.
  const callsSay = spans.some(
    (s) => isCall(s) && inputs(s).length + outputs(s).length > 0,
  );
  // Where the tools ran in spans of their own, a message's tool calls and results are said by those spans: a tool's
  // message is left out, and an assistant's keeps only its text (the next call re-sends "text + tool call", which
  // would otherwise read as a second, different reply).
  const bare = (who: string, t: string) =>
    !hasTools
      ? t
      : who === "Tool"
        ? ""
        : who === "Assistant"
          ? t
              .split("\n")
              .filter(
                (l) => !l.startsWith("calls ") && !l.startsWith("returned "),
              )
              .join("\n")
          : t;
  // `own`: a model call's own answer, said whatever came before. It is no re-sent history, and two calls may well
  // answer alike; it still counts as said, so the history a later call re-sends doesn't say it again.
  const say = (s: Span, at: bigint, who: string, raw: string, own = false) => {
    const t = raw.trim();
    if (!t || (!own && said.has(`${who}\u0000${t}`))) return;
    said.add(`${who}\u0000${t}`);
    // What a sub-agent was sent is no message of the person's, and starts no turn; its Task's prompt, which the
    // Task's own step says, isn't said again.
    const task = who === "User" ? under.get(s.id) : undefined;
    if (task && taskOf(task)?.prompt === t) return;
    const kind = task ? "text" : (KIND_OF[who] ?? "text");
    out.push({
      kind,
      label:
        kind === "tool" ? "Tool result" : task ? "Sent to the sub-agent" : who,
      text: t,
      at,
      span: s.id,
    });
  };
  for (const s of spans) {
    if (isTool(s)) {
      const tool = toolOf(s);
      const args = [
        "gen_ai.tool.call.arguments",
        "ai.toolCall.args",
        "input.value",
      ]
        .map((k) => s.attrs[k])
        .find((v) => text(v) != null);
      const result = [
        "gen_ai.tool.call.result",
        "ai.toolCall.result",
        "output.value",
      ]
        .map((k) => s.attrs[k])
        .find((v) => text(v) != null);
      const r =
        s.error != null
          ? `error: ${s.error}${result != null ? `\n${String(result)}` : ""}`
          : result;
      out.push({
        kind: s.error != null ? "error" : "tool",
        label: tool,
        tool,
        text: args != null ? String(args) : "",
        ...(r != null ? { result: String(r) } : {}),
        at: s.start,
        span: s.id,
        ...(tasks.has(s.id) && !under.has(s.id) ? { task: taskOf(s)! } : {}),
      });
      continue;
    }
    if (!hasCalls || isCall(s)) {
      for (const [who, t] of inputs(s)) say(s, s.start, who, bare(who, t));
      for (const [who, t] of outputs(s))
        say(s, s.end, who, bare(who, t), isCall(s));
    } else if (isTurn(s) && !callsSay) turns.push(s);
    if (s.error != null)
      out.push({
        kind: "error",
        label: s.name || "span",
        text: s.error,
        at: s.end,
        span: s.id,
      });
  }
  // An agent's turn that says what it was asked and answered itself (an agent SDK whose model calls carry usage
  // and no text): asked as the turn starts and answered as it ends, after its steps. Said last, so what a call
  // of its own already said isn't said twice.
  const late = new Set<OtelStep>();
  for (const s of turns) {
    for (const [who, t] of inputs(s)) say(s, s.start, who, bare(who, t));
    const from = out.length;
    for (const [who, t] of outputs(s)) say(s, s.end, who, bare(who, t));
    for (const step of out.slice(from)) late.add(step);
  }
  // In the order the calls started, each call's reply right after what it was sent (calls that ran side by side
  // would otherwise list every prompt before any reply), the order said kept within a call.
  const began = new Map(spans.map((s) => [s.id, s.start]));
  const key = (s: OtelStep) =>
    late.has(s) ? s.at : (began.get(s.span) ?? s.at);
  // A sub-agent's steps follow its Task's, in their own order, whatever else ran beside them.
  for (const s of out) {
    const t = under.get(s.span);
    if (t) s.under = t.id;
  }
  const group = (s: OtelStep) => (s.under ? began.get(s.under)! : key(s));
  const cmp = (a: bigint | number, b: bigint | number) =>
    a < b ? -1 : a > b ? 1 : 0;
  return out
    .map((s, i) => ({ s, i, g: group(s), w: s.under ? 1 : 0, k: key(s) }))
    .sort((a, b) => cmp(a.g, b.g) || a.w - b.w || cmp(a.k, b.k) || a.i - b.i)
    .map((x) => x.s);
}

/** What the trace's header says: whose service, which models, when and for how long, its calls and what they used. */
export interface OtelSummary {
  traceId: string;
  /** The services its spans came from, its root's first. */
  services: string[];
  models: string[];
  /** Its first start and last end (ns since the epoch); none when no span says. */
  start: bigint | null;
  end: bigint | null;
  calls: number;
  tools: number;
  inputTokens: number;
  outputTokens: number;
  cost: number;
  /** The spans that failed, in start order. */
  errors: Span[];
  /** Its first user message, else its root span's name. */
  title: string;
  root: Span | null;
}

/** The spans with no parent among them, in start order. */
export function roots(spans: Span[]): Span[] {
  const ids = new Set(spans.map((s) => s.id));
  return spans.filter((s) => !s.parent || !ids.has(s.parent));
}

export function summary(
  traceId: string,
  spans: Span[],
  steps: OtelStep[],
): OtelSummary {
  const root = roots(spans)[0] ?? spans[0] ?? null;
  const services: string[] = [];
  for (const s of root ? [root, ...spans] : spans)
    if (!services.includes(s.service)) services.push(s.service);
  const models: string[] = [];
  let calls = 0,
    tools = 0,
    inputTokens = 0,
    outputTokens = 0,
    cost = 0;
  const hasCalls = spans.some(isCall);
  for (const s of spans) {
    if (isCounted(s, hasCalls)) {
      calls++;
      const [i, o] = tokensOf(s);
      inputTokens += i;
      outputTokens += o;
      cost += costOf(s);
    }
    if (isTool(s)) tools++;
    const m = modelOf(s);
    if (m && !models.includes(m)) models.push(m);
  }
  const starts = spans.map((s) => s.start).filter((t) => t > 0n);
  const ends = spans.map((s) => s.end).filter((t) => t > 0n);
  const user = steps.find((s) => s.kind === "user");
  return {
    traceId,
    services,
    models,
    start: starts.length ? starts.reduce((a, b) => (b < a ? b : a)) : null,
    end: ends.length ? ends.reduce((a, b) => (b > a ? b : a)) : null,
    calls,
    tools,
    inputTokens,
    outputTokens,
    cost,
    errors: spans.filter((s) => s.status === 2),
    title: user
      ? first(user.text, 90)
      : first(root?.name ?? "", 90) || "OpenTelemetry trace",
    root,
  };
}

/** The spans as a tree, flattened in the order it reads: each span after its parent, siblings by start. */
export function tree(spans: Span[]): { s: Span; depth: number }[] {
  const ids = new Set(spans.map((s) => s.id));
  const kids = new Map<string, Span[]>();
  for (const s of spans) {
    if (!s.parent || !ids.has(s.parent)) continue;
    kids.set(s.parent, [...(kids.get(s.parent) ?? []), s]);
  }
  const out: { s: Span; depth: number }[] = [];
  const seen = new Set<Span>();
  const walk = (s: Span, depth: number) => {
    if (seen.has(s)) return;
    seen.add(s);
    out.push({ s, depth });
    for (const k of kids.get(s.id) ?? []) walk(k, depth + 1);
  };
  for (const r of roots(spans)) walk(r, 0);
  // A cycle of parents (a malformed trace) leaves spans no root reaches: they come last, flat.
  for (const s of spans) walk(s, 0);
  return out;
}

/** The trace as an OTLP JSON export (`ExportTraceServiceRequest`), as its spans were received: grouped by their
 * resource, then their scope, every span as it was kept, each copy once. */
export function otlpExport(rows: OtelRow[]): { resourceSpans: unknown[] } {
  const byRes = new Map<
    string,
    {
      res: OtelRow["resource"];
      scopes: Map<string, { scope: OtelRow["scope"]; spans: OtlpSpan[] }>;
    }
  >();
  for (const r of rows) {
    const rk = JSON.stringify(r.resource ?? {});
    const g = byRes.get(rk) ?? { res: r.resource, scopes: new Map() };
    byRes.set(rk, g);
    const sk = JSON.stringify(r.scope ?? {});
    const sg = g.scopes.get(sk) ?? { scope: r.scope, spans: [] };
    g.scopes.set(sk, sg);
    sg.spans.push(r.span);
  }
  return {
    resourceSpans: [...byRes.values()].map((g) => ({
      ...(g.res ?? {}),
      scopeSpans: [...g.scopes.values()].map((s) => ({
        ...(s.scope ?? {}),
        spans: s.spans,
      })),
    })),
  };
}

/** OTLP's span kinds, by their number. */
export const SPAN_KIND = [
  "unspecified",
  "internal",
  "server",
  "client",
  "producer",
  "consumer",
];
