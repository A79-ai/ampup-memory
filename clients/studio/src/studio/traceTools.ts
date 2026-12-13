// What a trace's page works out to find a problem in it faster, apart from how it is drawn: which spans a search
// matches, what each row of the waterfall used and cost (its cached input tokens apart) with its share of the
// trace's cost, and a sub-agent's question, answer and totals. No page code here: the trace check
// (tools/dev/otel-traces) reads a trace with the same functions the pages do.
import { costOf, inputs, outputs, taskOf, tokensOf, type Span } from "./otelSteps";
import { toolIO, type Node, type TraceModel } from "./traceModel";

// Where each dialect says how many of a call's input tokens were read from a cache, and how many were written to
// one: OpenTelemetry's GenAI conventions (both spellings in use), the AI SDK's, and OpenInference's.
const CACHE_READ = [
  "gen_ai.usage.cache_read_input_tokens",
  "gen_ai.usage.cache_read.input_tokens",
  "ai.usage.cachedInputTokens",
  "llm.token_count.prompt_details.cache_read",
];
const CACHE_WRITE = [
  "gen_ai.usage.cache_creation_input_tokens",
  "gen_ai.usage.cache_creation.input_tokens",
  "llm.token_count.prompt_details.cache_write",
];

function number(s: Span, keys: string[]): number {
  for (const k of keys) {
    const v = s.attrs[k];
    if (typeof v === "number") return v;
    if (typeof v === "string" && v.trim() && !Number.isNaN(Number(v))) return Number(v);
  }
  return 0;
}

/** A call's input tokens read from a cache and written to one, where its span reports them: figures of their own,
 * neither added to its input tokens nor taken from them (dialects differ on whether input counts them). */
export const cachedOf = (s: Span): { read: number; write: number } => ({ read: number(s, CACHE_READ), write: number(s, CACHE_WRITE) });

/** What a row used and cost: a model call's own, or, for a row with rows under it, its calls' added up. */
export interface Use {
  input: number;
  output: number;
  cacheRead: number;
  cacheWrite: number;
  cost: number;
  /** The calls counted in it. */
  calls: number;
}

const NO_USE: Use = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, cost: 0, calls: 0 };
const oiKind = (s: Span) => String(s.attrs["openinference.span.kind"] ?? "").toUpperCase();

/**
 * Every row's use by its id, and the trace's. Counted as the header counts (otelSteps.ts's `summary`): a model
 * call's own figures, or, in a trace of no model call, an agent's run that says its tokens. A row with rows under
 * it (the root, a group, a sub-agent) says what they add up to, so the top rows add up to the header's figures.
 */
export function useOf(m: TraceModel): { by: Map<string, Use>; total: Use } {
  const by = new Map<string, Use>();
  const hasCalls = m.calls.length > 0;
  const own = (n: Node): Use => {
    const s = n.span;
    if (!s) return NO_USE;
    const [input, output] = tokensOf(s);
    const counted = n.role === "model" || (!hasCalls && oiKind(s) === "AGENT" && input + output > 0);
    if (!counted) return NO_USE;
    const c = cachedOf(s);
    return { input, output, cacheRead: c.read, cacheWrite: c.write, cost: costOf(s), calls: 1 };
  };
  const walk = (n: Node): Use => {
    const u = { ...own(n) };
    for (const c of n.children) {
      const k = walk(c);
      u.input += k.input;
      u.output += k.output;
      u.cacheRead += k.cacheRead;
      u.cacheWrite += k.cacheWrite;
      u.cost += k.cost;
      u.calls += k.calls;
    }
    by.set(n.id, u);
    return u;
  };
  const total = { ...NO_USE };
  for (const n of m.top) {
    const k = walk(n);
    total.input += k.input;
    total.output += k.output;
    total.cacheRead += k.cacheRead;
    total.cacheWrite += k.cacheWrite;
    total.cost += k.cost;
    total.calls += k.calls;
  }
  return { by, total };
}

/** A row's share of the trace's cost, 0 to 1; none where the trace reports no cost. */
export const shareOf = (u: Use | undefined, total: Use): number | null => (u && total.cost > 0 && u.cost > 0 ? u.cost / total.cost : null);

/** Where in a span a search matched. */
export type Where = "name" | "attribute" | "input" | "output";

export interface Hit {
  id: string;
  where: Where[];
}

const hay = new WeakMap<TraceModel, { id: string; parts: [Where, string][] }[]>();

/** Every row's text a search reads, in the order the rows read: its name, what it was sent, what it answered, and
 * its attributes (keys and values). */
function haystack(m: TraceModel) {
  const kept = hay.get(m);
  if (kept) return kept;
  const out: { id: string; parts: [Where, string][] }[] = [];
  const walk = (n: Node) => {
    const s = n.span;
    if (s) {
      const io = toolIO(s);
      const said = (list: [string, string][]) => list.map(([, t]) => t).join("\n");
      out.push({
        id: n.id,
        parts: [
          ["name", `${s.name}\n${n.label}`.toLowerCase()],
          ["input", `${said(inputs(s))}\n${io.input ?? ""}`.toLowerCase()],
          ["output", `${said(outputs(s))}\n${io.output ?? ""}\n${s.error ?? ""}`.toLowerCase()],
          ["attribute", Object.entries(s.attrs).map(([k, v]) => `${k} ${typeof v === "string" ? v : JSON.stringify(v)}`).join("\n").toLowerCase()],
        ],
      });
    } else if (n.role === "person") out.push({ id: n.id, parts: [["input", (m.asked ?? "").toLowerCase()]] });
    n.children.forEach(walk);
  };
  m.top.forEach(walk);
  hay.set(m, out);
  return out;
}

/** The spans a search matches, in the order their rows read: by name, by what one was sent or answered, or by an
 * attribute's key or value. Letters match whatever their case; an empty search matches nothing. */
export function searchTrace(m: TraceModel, query: string): Hit[] {
  const q = query.trim().toLowerCase();
  if (!q) return [];
  const out: Hit[] = [];
  for (const { id, parts } of haystack(m)) {
    const where = parts.filter(([, text]) => text.includes(q)).map(([w]) => w);
    // What a span was sent and answered are attributes too: said as input or output where they are.
    const told = where.length > 1 ? where.filter((w) => w !== "attribute") : where;
    if (where.length) out.push({ id, where: told });
  }
  return out;
}

/** A sub-agent as its row's drawer says it: what it was asked and what it answered, and what its own spans add up
 * to (never the whole trace's). */
export interface SubAgent {
  question: string;
  answer: string;
  calls: Node[];
  tools: Node[];
  failed: Node[];
  use: Use;
}

/** A sub-agent's run read from its own span and the spans under it. Its question is what its span says it was
 * given (a Task's prompt, an agent span's input), else what its first model call was sent last; its answer what
 * its span says it returned, else its last model call's reply. */
export function subAgent(m: TraceModel, n: Node): SubAgent {
  const under: Node[] = [];
  const walk = (x: Node) => {
    if (x !== n && x.span) under.push(x);
    x.children.forEach(walk);
  };
  walk(n);
  under.sort((a, b) => (a.start < b.start ? -1 : a.start > b.start ? 1 : 0));
  const calls = under.filter((x) => x.role === "model");
  const s = n.span!;
  const task = taskOf(s);
  const last = <T>(xs: T[]) => xs[xs.length - 1];
  const by = (list: [string, string][], who: string) => list.filter(([w]) => w === who).map(([, t]) => t);
  const io = toolIO(s);
  const question =
    task?.prompt ??
    task?.description ??
    last(by(inputs(s), "User")) ??
    (n.role === "tool" ? io.input : undefined) ??
    (calls[0] ? last(by(inputs(calls[0].span!), "User")) : undefined) ??
    "";
  const answer =
    (n.role === "tool" ? io.output : undefined) ??
    last(by(outputs(s), "Assistant")) ??
    [...calls].reverse().map((c) => last(by(outputs(c.span!), "Assistant"))).find((t) => t != null) ??
    "";
  return {
    question,
    answer,
    calls,
    tools: under.filter((x) => x.role === "tool"),
    failed: under.filter((x) => x.failed),
    use: useOf(m).by.get(n.id) ?? NO_USE,
  };
}
