// More sample traces for tools/dev/otel-traces/check.sh, beside fixtures.ts's: the shapes Studio's "find the
// problem faster" tools read (tools.ts checks the model each builds from them). All in OpenTelemetry's GenAI
// dialect, as an outside agent sends them:
//   - an agent that calls agents: a planner that hands a question to a researcher (`invoke_agent` under
//     `invoke_agent`) and starts another through a tool run named `Task`, each with model calls and tools of its own;
//   - model calls that report cached input tokens, in each spelling Studio reads.
import type { Fixture } from "./fixtures";

type Attr = string | number | boolean;
export type SpanIn2 = {
  id: number;
  parent?: number;
  name: string;
  /** Seconds after the trace's start, and how long it took; no `took`: it never ended. */
  at: number;
  took?: number;
  attrs?: Record<string, Attr>;
  error?: string;
};

const any = (v: Attr) =>
  typeof v === "string" ? { stringValue: v } : typeof v === "boolean" ? { boolValue: v } : Number.isInteger(v) ? { intValue: String(v) } : { doubleValue: v };
const kvs = (a: Record<string, Attr>) => Object.entries(a).map(([key, v]) => ({ key, value: any(v) }));
const hex = (n: number, len: number) => n.toString(16).padStart(len, "0");
/** Fixture `n`'s trace id and the id of its span `id`, numbered as fixtures.ts numbers its own. */
export const traceIdOf = (n: number) => `f1c7${hex(n, 4)}${"0".repeat(24)}`;
export const spanIdOf = (n: number, id: number) => `${hex(n, 4)}${hex(id, 12)}`;

/** One trace's export: `spans` of `service`, the first starting at `t0` (ns). */
export function export2(n: number, service: string, t0: bigint, spans: SpanIn2[]): { traceId: string; body: unknown } {
  const ns = (s: number) => (t0 + BigInt(Math.round(s * 1e9))).toString();
  return {
    traceId: traceIdOf(n),
    body: {
      resourceSpans: [
        {
          resource: { attributes: kvs({ "service.name": service }) },
          scopeSpans: [
            {
              scope: { name: "fixture.genai" },
              spans: spans.map((s) => ({
                traceId: traceIdOf(n),
                spanId: spanIdOf(n, s.id),
                ...(s.parent != null ? { parentSpanId: spanIdOf(n, s.parent) } : {}),
                name: s.name,
                kind: 1,
                startTimeUnixNano: ns(s.at),
                endTimeUnixNano: s.took == null ? "0" : ns(s.at + s.took),
                attributes: kvs(s.attrs ?? {}),
                status: s.error ? { code: 2, message: s.error } : { code: s.took == null ? 0 : 1 },
              })),
            },
          ],
        },
      ],
    },
  };
}

const said = (role: string, text: string) => JSON.stringify([{ role, parts: [{ type: "text", content: text }] }]);

/** A model call: what it was sent last, what it answered, its tokens and cost, and any more it says of itself. */
export function chat(
  id: number,
  parent: number,
  at: number,
  took: number | undefined,
  sent: string,
  reply: string,
  tokens: [number, number],
  cost: number,
  more: Record<string, Attr> = {},
  model = "sample-large-1",
): SpanIn2 {
  return {
    id,
    parent,
    name: `chat ${model}`,
    at,
    took,
    attrs: {
      "gen_ai.operation.name": "chat",
      "gen_ai.request.model": model,
      "gen_ai.usage.input_tokens": tokens[0],
      "gen_ai.usage.output_tokens": tokens[1],
      "gen_ai.usage.cost": cost,
      "gen_ai.input.messages": said("user", sent),
      ...(took == null ? {} : { "gen_ai.output.messages": said("assistant", reply) }),
      ...more,
    },
  };
}

export function tool(id: number, parent: number, name: string, at: number, took: number | undefined, input: string, output: string | null, error?: string): SpanIn2 {
  return {
    id,
    parent,
    name: `execute_tool ${name}`,
    at,
    took,
    attrs: {
      "gen_ai.operation.name": "execute_tool",
      "gen_ai.tool.name": name,
      "gen_ai.tool.call.arguments": input,
      ...(output != null ? { "gen_ai.tool.call.result": output } : {}),
    },
    ...(error ? { error } : {}),
  };
}

export const agentSpan = (id: number, parent: number | undefined, name: string, at: number, took: number | undefined, more: Record<string, Attr> = {}): SpanIn2 => ({
  id,
  parent,
  name: `invoke_agent ${name}`,
  at,
  took,
  attrs: { "gen_ai.operation.name": "invoke_agent", "gen_ai.agent.name": name, ...more },
});

/** What the nested fixture must read as (tools.ts). */
export const NESTED = {
  ask: "Why did checkout latency double on Tuesday, and what should we change?",
  researcher: { id: 3, question: "Find what changed in the checkout service on Tuesday.", answer: "A retry wrapper was added around the tax lookup on Tuesday morning.", calls: 2, tools: 1, cost: 0.02 },
  task: {
    id: 8,
    description: "Measure tax lookup latency",
    type: "metrics-analyst",
    prompt: "Query p95 latency of the tax lookup for the last 7 days and say when it changed.",
    answer: "p95 went from 180 ms to 410 ms at 09:20 on Tuesday.",
    calls: 1,
    tools: 1,
    cost: 0.006,
  },
  /** The rows shown before any sub-agent is opened: the planner, the question, its 2 own calls, and the 2 sub-agents. */
  rows: 6,
  cost: 0.05,
};

function nested(t0: bigint): Fixture {
  const N = NESTED;
  const spans: SpanIn2[] = [
    agentSpan(1, undefined, "planner", 0, 30),
    chat(2, 1, 0.2, 3, N.ask, "I'll have the researcher find what changed, then measure it.", [900, 60], 0.01),
    agentSpan(3, 1, "researcher", 3.5, 9, {
      "gen_ai.input.messages": said("user", N.researcher.question),
      "gen_ai.output.messages": said("assistant", N.researcher.answer),
    }),
    chat(4, 3, 3.6, 2.5, N.researcher.question, "I'll list Tuesday's deploys.", [700, 40], 0.008),
    tool(5, 3, "list_deploys", 6.2, 1.4, '{"service": "checkout", "day": "Tuesday"}', '[{"at": "09:12", "change": "retry wrapper around tax lookup"}]'),
    chat(6, 3, 7.8, 4.5, "list_deploys returned one deploy", N.researcher.answer, [1100, 70], 0.012),
    tool(8, 1, "Task", 13, 8, JSON.stringify({ description: N.task.description, subagent_type: N.task.type, prompt: N.task.prompt }), N.task.answer),
    chat(9, 8, 13.2, 3, N.task.prompt, "I'll query the latency series.", [500, 30], 0.006),
    tool(10, 8, "query_metrics", 16.4, 4, '{"metric": "tax_lookup_p95_ms", "days": 7}', '{"before": 180, "after": 410, "changed_at": "Tue 09:20"}'),
    chat(11, 1, 21.5, 8, "Both reports are in.", "The retry wrapper added Tuesday at 09:12 doubled tax lookup p95; make its retries async or drop them.", [1600, 120], 0.014),
  ];
  return {
    ...export2(0x30, "fixture-planner", t0, spans),
    name: "an agent that calls agents (invoke_agent, and a Task tool run)",
    kind: "agent",
    view: "agent",
    summary: "5 calls · 3 tools",
  };
}

/** What the cached-tokens fixture must read as: each call's cached input tokens, by the spelling it uses. */
export const CACHED = {
  /** By span: read from a cache, written to one. */
  calls: [
    [2, 1200, 300],
    [3, 2048, 0],
    [4, 512, 64],
    [5, 0, 0],
  ] as [id: number, read: number, write: number][],
  read: 3760,
  write: 364,
  cost: 0.04,
};

function cached(t0: bigint): Fixture {
  const spans: SpanIn2[] = [
    { id: 1, name: "summarise.thread", at: 0, took: 12, attrs: { "ampup.trace.kind": "generic" } },
    chat(2, 1, 0.1, 2.5, "Summarise the thread so far.", "Three people disagree about the rollout date.", [1500, 80], 0.004, {
      "gen_ai.usage.cache_read_input_tokens": 1200,
      "gen_ai.usage.cache_creation_input_tokens": 300,
    }),
    chat(3, 1, 2.8, 2.5, "Who asked for the delay?", "The platform lead, on Monday.", [2300, 40], 0.006, {
      "gen_ai.usage.cache_read.input_tokens": 2048,
    }),
    {
      // OpenInference's spelling, on a call of its own dialect.
      id: 4,
      parent: 1,
      name: "ChatModel",
      at: 5.5,
      took: 3,
      attrs: {
        "openinference.span.kind": "LLM",
        "llm.model_name": "sample-large-1",
        "llm.token_count.prompt": 900,
        "llm.token_count.completion": 50,
        "llm.token_count.prompt_details.cache_read": 512,
        "llm.token_count.prompt_details.cache_write": 64,
        "llm.cost.total": 0.01,
        "llm.input_messages.0.message.role": "user",
        "llm.input_messages.0.message.content": "What was decided?",
        "llm.output_messages.0.message.role": "assistant",
        "llm.output_messages.0.message.content": "Nothing yet: a call is set for Thursday.",
      },
    },
    chat(5, 1, 8.8, 3, "Draft the reply.", "Proposed: hold the rollout until Thursday's call.", [1800, 160], 0.02),
  ];
  return {
    ...export2(0x31, "fixture-summariser", t0, spans),
    name: "model calls that report cached input tokens",
    kind: "generic",
    view: "generic",
    summary: "5 spans · 4 calls",
  };
}

/** The fixtures of this file, the first starting at `t0` (ns since the epoch). */
export function fixtures2(t0: bigint): Fixture[] {
  const at = (s: number) => t0 + BigInt(s) * 1_000_000_000n;
  return [nested(at(0)), cached(at(40))];
}
