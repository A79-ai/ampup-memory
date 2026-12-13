// A trace as its page draws it, whatever its kind: its spans as a tree of rows for the waterfall (each with its
// role, its failures, its self time, whether it is on the critical path, same-name siblings folded into a group),
// and what each kind's view reads out of the spans (a judge call's statement and verdict, an extraction's rows and
// where each came from, a model call's messages apart from the ones sent before). No page code here: the trace
// check (tools/dev/otel-traces) reads a trace with the same functions the pages do, as it does with otelSteps.ts.

import {
  costOf,
  inputs,
  isCall,
  isTool,
  modelOf,
  otelSteps,
  outputs,
  roots,
  summary,
  tokensOf,
  taskOf,
  toolOf,
  type OtelStep,
  type OtelSummary,
  type Span,
} from "./otelSteps";

/** The kinds of trace a view is made for (crates/memstore-core/src/genai_trace.rs's `KIND_*`). */
export const KINDS = ["agent", "judge", "extraction", "request", "advice", "generic"] as const;
export type TraceKind = (typeof KINDS)[number];

/** The attribute a trace's root names its kind under, and the prefix of what it says of itself for a list. */
export const TRACE_KIND = "ampup.trace.kind";
export const TRACE_ATTR = "ampup.trace.";
export const JUDGE_OUTCOME = "ampup.judge.outcome";
export const JUDGE_REASON = "ampup.judge.reason";

/** What a span is, for how its row and its drawer are drawn. */
export type Role = "model" | "tool" | "agent" | "person" | "other";

const str = (v: unknown): string | undefined =>
  typeof v === "string" && v.trim() ? v : typeof v === "number" || typeof v === "boolean" ? String(v) : undefined;
const oiKind = (s: Span) => (str(s.attrs["openinference.span.kind"]) ?? "").toUpperCase();

/** A length of time from nanoseconds, as a person reads it: 840 ms, 3.2 s, 4 m 10 s. */
export function took(ns: bigint | number): string {
  const ms = Number(ns) / 1e6;
  if (ms <= 0) return "0 ms";
  if (ms < 1) return `${Math.round(ms * 1000)} µs`;
  if (ms < 1000) return `${Math.round(ms)} ms`;
  const s = ms / 1000;
  if (s < 60) return `${s < 10 ? s.toFixed(1) : Math.round(s)} s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m} m ${Math.round(s % 60)} s`;
  return `${Math.floor(m / 60)} h ${m % 60} m`;
}

/**
 * The kind of a trace from its spans, as the engine says it (otel.rs's `trace_kind`): the one its root names, else
 * an agent's where a span is an OpenInference agent's run or where model calls come with tool runs (a span of
 * `execute_tool` or `invoke_agent`, or OpenInference's `TOOL`), else generic. What a server from before kinds
 * leaves Studio to work out, and what the check holds the server's answer to.
 */
export function kindOfSpans(spans: Span[]): string {
  const root = roots(spans)[0] ?? spans[0];
  const named = root && str(root.attrs[TRACE_KIND]);
  if (named && /^[a-z0-9_-]{1,40}$/.test(named)) return named;
  if (spans.some((s) => oiKind(s) === "AGENT")) return "agent";
  const acts = (s: Span) => isTool(s) || str(s.attrs["gen_ai.operation.name"]) === "invoke_agent";
  return spans.some(isCall) && spans.some((s) => !isCall(s) && acts(s)) ? "agent" : "generic";
}

/** What a trace's root says of it for a list (`ampup.trace.*`, by the rest of the name), as the engine lists it. */
export function rootAttrs(spans: Span[]): Record<string, unknown> {
  const root = roots(spans)[0] ?? spans[0];
  const out: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(root?.attrs ?? {}))
    if (k.startsWith(TRACE_ATTR) && k !== TRACE_KIND) out[k.slice(TRACE_ATTR.length)] = v;
  return out;
}

/** A row of the waterfall: a span, a group of same-name siblings folded into one row, or the person's question. */
export interface Node {
  /** The span's id; `group:<its first span's id>` for a group; `person` for the question. */
  id: string;
  span: Span | null;
  role: Role;
  label: string;
  depth: number;
  parent: Node | null;
  children: Node[];
  /** A group's spans, each a node of its own under it. */
  group: boolean;
  start: bigint;
  /** Its end; the trace's for a span that never ended. */
  end: bigint;
  /** It never ended: a timeout or a crash sent no end time. */
  noEnd: boolean;
  failed: boolean;
  /** Its error's type where it says one (`error.type`, an exception event's), else none. */
  errorType?: string;
  /** How many spans under it failed. */
  failedBelow: number;
  /** A later step beside it went through: the failure didn't end the work. */
  recovered: boolean;
  /** The failed span it runs again (the same name, after it, under the same parent). */
  retryOf?: Node;
  critical: boolean;
  /** Its time not spent in its children. */
  self: bigint;
  /** For a model call: how long it waited for its first token, where the span says. */
  wait?: bigint;
  /** For a model call: which of the trace's calls it is, from 1. */
  callNo?: number;
  /** A sub-agent's run: an agent's span under another agent's, or a `Task` tool run with spans under it. Its rows
   * fold into this one until it is opened, and its drawer says its own question, answer and totals. */
  sub?: boolean;
}

export interface TraceModel {
  traceId: string;
  /** The kind it is shown as: the server's, else worked out from its spans. */
  kind: string;
  spans: Span[];
  steps: OtelStep[];
  sum: OtelSummary;
  /** Its first message from a person, where a call carries one. */
  asked: string | null;
  root: Span | null;
  /** Its first start and last end (ns). */
  t0: bigint;
  t1: bigint;
  /** The tree's top rows (a trace has one root; a broken one, several). */
  top: Node[];
  /** Every span's node by its id (a group's by its own id too). */
  byId: Map<string, Node>;
  /** Its model calls and tool runs, in start order. */
  calls: Node[];
  tools: Node[];
  failed: Node[];
  /** Its root failed: the trace did. Otherwise its failures were recovered from. */
  rootFailed: boolean;
}

/** Siblings of one name this many or more fold into one row. */
export const FOLD_AT = 5;

const FIRST_TOKEN_S = ["gen_ai.server.time_to_first_token", "gen_ai.response.time_to_first_token"];
const FIRST_TOKEN_MS = ["ai.response.msToFirstChunk", "ai.stream.msToFirstChunk", "llm.time_to_first_token_ms"];

function waitOf(s: Span): bigint | undefined {
  const num = (k: string) => {
    const v = s.attrs[k];
    const n = typeof v === "number" ? v : typeof v === "string" ? Number(v) : NaN;
    return Number.isFinite(n) && n > 0 ? n : undefined;
  };
  for (const k of FIRST_TOKEN_S) {
    const n = num(k);
    if (n != null) return BigInt(Math.round(n * 1e9));
  }
  for (const k of FIRST_TOKEN_MS) {
    const n = num(k);
    if (n != null) return BigInt(Math.round(n * 1e6));
  }
  return undefined;
}

function errorTypeOf(s: Span): string | undefined {
  const t = str(s.attrs["error.type"]);
  if (t) return t;
  for (const e of s.row.span.events ?? [])
    for (const kv of e.attributes ?? [])
      if (kv.key === "exception.type" && kv.value?.stringValue) return kv.value.stringValue;
  return undefined;
}

/** An agent's run: OpenInference's `AGENT`, or the GenAI conventions' `invoke_agent`. */
export const isAgentSpan = (s: Span): boolean => oiKind(s) === "AGENT" || str(s.attrs["gen_ai.operation.name"]) === "invoke_agent";

export const roleOf = (s: Span): Role => (isTool(s) ? "tool" : isCall(s) ? "model" : isAgentSpan(s) ? "agent" : "other");

/** A span's name as its row says it: a tool by its name (a `Task` with what it starts), a model call by its model,
 * an agent's run by the agent's name, anything else as it is named. */
function labelOf(s: Span, role: Role): string {
  if (role === "tool") {
    const task = taskOf(s);
    if (task) return `Task · ${brief(task.description ?? task.type!, 60)}`;
    return toolOf(s) || s.name || "tool";
  }
  if (role === "model") return modelOf(s) ?? (s.name || "model call");
  if (role === "agent") return str(s.attrs["gen_ai.agent.name"]) ?? (s.name || "agent");
  return s.name || "(no name)";
}

/** The trace's spans as the model its page draws. `kind`: the server's word for it, where it says. `now` (ns), for
 * a trace still under way: its time runs to then, and so does a span that has not ended. */
export function traceModel(traceId: string, spans: Span[], kind?: string | null, now?: bigint): TraceModel {
  const steps = otelSteps(spans);
  const sum = summary(traceId, spans, steps);
  const starts = spans.map((s) => s.start).filter((t) => t > 0n);
  const t0 = starts.length ? starts.reduce((a, b) => (b < a ? b : a)) : 0n;
  // Its last end, or the start of a span that began after every end (one with no end), or now while it runs.
  const last = spans.reduce((a, s) => (s.end > a ? s.end : s.start > a ? s.start : a), t0);
  const t1 = now != null && now > last ? now : last;
  const ids = new Set(spans.map((s) => s.id));
  const byId = new Map<string, Node>();
  const make = (s: Span): Node => {
    const role = roleOf(s);
    const noEnd = s.end <= 0n || s.end < s.start;
    return {
      id: s.id,
      span: s,
      role,
      label: labelOf(s, role),
      depth: 0,
      parent: null,
      children: [],
      group: false,
      start: s.start > 0n ? s.start : t0,
      end: noEnd ? t1 : s.end,
      noEnd,
      failed: s.status === 2,
      errorType: s.status === 2 ? errorTypeOf(s) : undefined,
      failedBelow: 0,
      recovered: false,
      critical: false,
      self: 0n,
      wait: role === "model" ? waitOf(s) : undefined,
    };
  };
  const nodes = spans.map(make);
  for (const n of nodes) byId.set(n.id, n);
  const top: Node[] = [];
  for (const n of nodes) {
    const p = n.span!.parent && ids.has(n.span!.parent) && n.span!.parent !== n.id ? byId.get(n.span!.parent) : undefined;
    if (p) {
      n.parent = p;
      p.children.push(n);
    } else top.push(n);
  }
  // A cycle of parents (a malformed trace) leaves spans no root reaches: they are top rows too.
  const reached = new Set<Node>();
  const reach = (n: Node) => {
    if (reached.has(n)) return;
    reached.add(n);
    n.children.forEach(reach);
  };
  top.forEach(reach);
  for (const n of nodes)
    if (!reached.has(n)) {
      n.parent?.children.splice(n.parent.children.indexOf(n), 1);
      n.parent = null;
      top.push(n);
      reach(n);
    }

  // A sub-agent: an agent's run under another agent's, or a Task tool run that carries its sub-agent's spans.
  for (const n of nodes) {
    if (!n.children.length || !n.parent) continue;
    let under = false;
    for (let p: Node | null = n.parent; p && !under; p = p.parent) under = !!p.span && isAgentSpan(p.span);
    n.sub = (isAgentSpan(n.span!) && under) || (n.role === "tool" && !!taskOf(n.span!));
  }

  const calls = nodes.filter((n) => n.role === "model");
  calls.forEach((n, i) => (n.callNo = i + 1));
  const tools = nodes.filter((n) => n.role === "tool");
  const failed = nodes.filter((n) => n.failed);

  // What became of each failure: a later step beside it that went through recovers it, and the same name run
  // again after it is its retry.
  for (const n of failed) {
    const beside = (n.parent?.children ?? top).filter((x) => x !== n && x.start >= n.end);
    n.recovered = beside.some((x) => !x.failed);
    const again = beside.find((x) => x.span!.name === n.span!.name && x.role === n.role && !x.retryOf);
    if (again) again.retryOf = n;
  }
  for (const n of failed) for (let p = n.parent; p; p = p.parent) p.failedBelow++;

  // Self time: its own time less the time its children cover, overlapping ones counted once.
  for (const n of nodes) {
    const kids = n.children
      .map((c): [bigint, bigint] => [c.start < n.start ? n.start : c.start, c.end > n.end ? n.end : c.end])
      .filter(([a, b]) => b > a)
      .sort((x, y) => (x[0] < y[0] ? -1 : x[0] > y[0] ? 1 : 0));
    let covered = 0n;
    let upTo = n.start;
    for (const [a, b] of kids) {
      const from = a > upTo ? a : upTo;
      if (b > from) {
        covered += b - from;
        upTo = b;
      }
    }
    const whole = n.end - n.start;
    n.self = whole > covered ? whole - covered : 0n;
  }

  // The critical path: from the root, the child that ended last, then the one that ended last before that one
  // started, and so on down: the chain of spans that set how long the trace took.
  const mark = (n: Node) => {
    n.critical = true;
    let upTo = n.end;
    for (const c of [...n.children].sort((a, b) => (a.end > b.end ? -1 : a.end < b.end ? 1 : 0))) {
      if (c.noEnd || c.end > upTo) continue;
      mark(c);
      upTo = c.start;
    }
  };
  top.forEach(mark);

  // Same-name siblings, five or more, fold into one row with a combined bar.
  const fold = (kids: Node[], parent: Node | null): Node[] => {
    const by = new Map<string, Node[]>();
    for (const k of kids) {
      const key = `${k.role}\u0000${k.span!.name}`;
      by.set(key, [...(by.get(key) ?? []), k]);
    }
    const out: Node[] = [];
    const done = new Set<string>();
    for (const k of kids) {
      const key = `${k.role}\u0000${k.span!.name}`;
      const same = by.get(key)!;
      if (same.length < FOLD_AT) {
        out.push(k);
        continue;
      }
      if (done.has(key)) continue;
      done.add(key);
      const g: Node = {
        id: `group:${same[0]!.id}`,
        span: null,
        role: k.role,
        label: k.label,
        depth: 0,
        parent,
        children: same,
        group: true,
        start: same.reduce((a, x) => (x.start < a ? x.start : a), same[0]!.start),
        end: same.reduce((a, x) => (x.end > a ? x.end : a), same[0]!.end),
        noEnd: false,
        failed: false,
        failedBelow: same.reduce((a, x) => a + (x.failed ? 1 : 0) + x.failedBelow, 0),
        recovered: false,
        critical: same.some((x) => x.critical),
        self: same.reduce((a, x) => a + x.self, 0n),
      };
      for (const x of same) x.parent = g;
      byId.set(g.id, g);
      out.push(g);
    }
    return out;
  };
  const shape = (n: Node, depth: number) => {
    n.depth = depth;
    if (!n.group) n.children = fold(n.children, n);
    for (const c of n.children) shape(c, depth + 1);
  };
  const tops = top.length >= FOLD_AT ? fold(top, null) : top;
  tops.forEach((n) => shape(n, 0));

  const root = sum.root;
  // An agent's turn starts with what it was asked: the person's message, a row of its own under the root (no span
  // carries it alone: it is read from the first model call's messages).
  // A server from before kinds says none, and one that kept none for these rows says `generic`: then the spans say.
  const said = kind && kind !== "generic" ? kind : kindOfSpans(spans);
  const asked = steps.find((x) => x.kind === "user")?.text ?? null;
  const head = tops[0];
  if (said === "agent" && asked && head && !head.group) {
    const person: Node = {
      id: "person",
      span: null,
      role: "person",
      label: "Person",
      depth: head.depth + 1,
      parent: head,
      children: [],
      group: false,
      start: t0,
      end: t0,
      noEnd: false,
      failed: false,
      failedBelow: 0,
      recovered: false,
      critical: false,
      self: 0n,
    };
    head.children.unshift(person);
    byId.set(person.id, person);
  }
  return {
    traceId,
    kind: said,
    asked,
    spans,
    steps,
    sum,
    root,
    t0,
    t1,
    top: tops,
    byId,
    calls,
    tools,
    failed,
    rootFailed: !!root && root.status === 2,
  };
}

/** Which rows a waterfall shows: all, one role's, or the failures with the rows they sit under. */
export type Shown = "all" | "model" | "tool" | "other" | "errors";

/**
 * The rows in the order they read, given which are opened: a span's children show unless it is folded shut
 * (`shut`), a group's and a sub-agent's only once it is opened (`opened`). A filter by role lists the matching spans flat, in start
 * order; the failures come with their ancestors, so each is seen where it happened.
 */
export function rowsOf(m: TraceModel, shown: Shown, opened: Set<string>, shut: Set<string>): Node[] {
  const out: Node[] = [];
  if (shown === "all") {
    const walk = (n: Node) => {
      out.push(n);
      if (n.group || n.sub ? opened.has(n.id) : !shut.has(n.id)) n.children.forEach(walk);
    };
    m.top.forEach(walk);
    return out;
  }
  if (shown === "errors") {
    const keep = new Set<Node>();
    for (const n of m.failed) for (let x: Node | null = n; x; x = x.parent) if (!x.group) keep.add(x);
    const walk = (n: Node) => {
      if (n.group) return n.children.forEach(walk);
      if (!keep.has(n)) return;
      out.push(n);
      n.children.forEach(walk);
    };
    m.top.forEach(walk);
    return out;
  }
  const walk = (n: Node) => {
    if (!n.group && n.role !== "agent" && (shown === "other" ? n.role === "other" : n.role === shown) && n.parent)
      out.push(n);
    n.children.forEach(walk);
  };
  m.top.forEach(walk);
  return out.sort((a, b) => (a.start < b.start ? -1 : a.start > b.start ? 1 : 0));
}

/** How a trace's failures read in its header and its list row: none where nothing failed. */
export function failuresSaid(errors: number, rootFailed: boolean): string {
  if (!errors) return "";
  const n = `${errors.toLocaleString()} error${errors === 1 ? "" : "s"}`;
  return rootFailed ? n : `${n}, recovered`;
}

// What each kind's view reads out of the spans.

/** One answer of a decisions call's reply: a choice with its confidence, or how likely something is. */
export interface Answered {
  name: string;
  choice?: string;
  confidence?: number;
  likely?: number;
  /** The line as it was written, where it is neither. */
  raw?: string;
}

/** A decisions call's reply read: a line an answer (`v: fact (confidence 0.75)`, `p: 0.02 likely`). */
export function answersOf(reply: string): Answered[] {
  const out: Answered[] = [];
  for (const line of reply.split("\n")) {
    const l = line.trim();
    if (!l) continue;
    const likely = /^(.+?):\s*([0-9.]+)\s+likely$/.exec(l);
    if (likely) {
      out.push({ name: likely[1]!, likely: Number(likely[2]) });
      continue;
    }
    const choice = /^([^:]+):\s*(.+?)(?:\s+\(confidence\s+([0-9.]+)\))?$/.exec(l);
    if (choice) {
      out.push({
        name: choice[1]!.trim(),
        choice: choice[2]!.trim(),
        ...(choice[3] ? { confidence: Number(choice[3]) } : {}),
      });
      continue;
    }
    out.push({ name: "", raw: l });
  }
  return out;
}

const saidBy = (list: [string, string][], who: string) => list.filter(([w]) => w === who).map(([, t]) => t);

/** One judged item of a batch judgement: what was sent, what came back, and what became of it. */
export interface Judged {
  node: Node;
  n: number;
  /** The item judged, without the words every item starts with. */
  statement: string;
  /** What the item is, where it says in brackets: before it (`(how it works) …`), or after what it is about
   * (`deploy job (how it works): …`, as memstore's fact check words a statement). */
  tag?: string;
  /** What it is about, where it says. */
  about?: string;
  answers: Answered[];
  /** Its first choice: the verdict. */
  verdict?: Answered;
  /** How likely each thing asked is, by its question's name. */
  likely: Answered[];
  reply: string;
  outcome?: "kept" | "dropped";
  reason?: string;
  failed: boolean;
}

/** Below this confidence a verdict is a close call. */
export const CLOSE_CALL = 0.5;

export interface Judgement {
  items: Judged[];
  kept: number;
  dropped: number;
  /** Items whose outcome no span says (a sender that names none). */
  unsaid: number;
  close: number;
  /** The instructions the calls share, where they all got the same. */
  instructions: string | null;
  /** Why the dropped were, most first. */
  reasons: [string, number][];
}

/** A batch judgement's calls as its table: an item a model call, in start order. */
export function judgement(m: TraceModel): Judgement {
  const counted = typeof rootAttrs(m.spans).kept === "number";
  const items: Judged[] = m.calls.map((node, i) => {
    const s = node.span!;
    const sent = inputs(s);
    const reply = saidBy(outputs(s), "Assistant").join("\n");
    const user = saidBy(sent, "User").join("\n");
    const said = user.replace(/^\s*(statement|text|item)\s*:\s*/i, "").trim();
    const led = /^\(([^)]{1,40})\)\s+([\s\S]+)$/.exec(said);
    const about = led ? null : /^([^\n():]{1,80}) \(([^)\n]{1,40})\): ([\s\S]+)$/.exec(said);
    const tagged = led ?? (about ? [about[0], about[2]!, about[3]!] : null);
    const answers = answersOf(reply);
    const told = str(s.attrs[JUDGE_OUTCOME]);
    // A call that failed judged nothing: where the root counts what was kept, it counted this item kept.
    const unjudged = !told && node.failed && counted;
    const outcome = unjudged ? "kept" : told;
    return {
      node,
      n: i + 1,
      statement: tagged ? tagged[2]! : said,
      tag: tagged?.[1],
      about: about?.[1],
      answers,
      verdict: answers.find((a) => a.choice != null),
      likely: answers.filter((a) => a.likely != null),
      reply,
      outcome: outcome === "kept" || outcome === "dropped" ? outcome : undefined,
      reason: unjudged ? "not judged" : str(s.attrs[JUDGE_REASON]),
      failed: node.failed,
    };
  });
  const systems = new Set(m.calls.map((n) => saidBy(inputs(n.span!), "System").join("\n")));
  const reasons = new Map<string, number>();
  for (const it of items)
    if (it.outcome === "dropped") {
      const why = it.reason ?? it.verdict?.choice ?? "dropped";
      reasons.set(why, (reasons.get(why) ?? 0) + 1);
    }
  return {
    items,
    kept: items.filter((i) => i.outcome === "kept").length,
    dropped: items.filter((i) => i.outcome === "dropped").length,
    unsaid: items.filter((i) => !i.outcome).length,
    close: items.filter((i) => i.verdict?.confidence != null && i.verdict.confidence < CLOSE_CALL).length,
    instructions: systems.size === 1 ? [...systems][0]! || null : null,
    reasons: [...reasons].sort((a, b) => b[1] - a[1]),
  };
}

/** One thing an extraction wrote down, and where in the record it came from. */
export interface Extracted {
  n: number;
  text: string;
  /** What kind of thing it is, where the row says (`kind`, `type`, `predicate`). */
  kind?: string;
  quote?: string;
  /** Where its quote starts in the source; none where it isn't found there. */
  at?: number;
  row: Record<string, unknown>;
}

export interface Extraction {
  call: Node | null;
  /** The record read: what the call was sent last. */
  source: string;
  system: string;
  reply: string;
  /** What it wrote down, in the order written; empty where the reply isn't rows. */
  items: Extracted[];
}

const isRec = (v: unknown): v is Record<string, unknown> => !!v && typeof v === "object" && !Array.isArray(v);

/** The rows a reply holds: a JSON list of objects, or an object with one (`{"rows": […]}`), fenced or not. */
function rowsIn(reply: string): Record<string, unknown>[] {
  const body = reply.replace(/^\s*```[a-z]*\n?/i, "").replace(/```\s*$/, "").trim();
  let v: unknown;
  try {
    v = JSON.parse(body);
  } catch {
    return [];
  }
  const list = Array.isArray(v) ? v : isRec(v) ? Object.values(v).find((x) => Array.isArray(x) && x.some(isRec)) : undefined;
  return Array.isArray(list) ? list.filter(isRec) : [];
}

/** An extraction's model call as its two panes: the record it read and what it wrote down from it. */
export function extraction(m: TraceModel): Extraction {
  // The call that read the record: the one sent the most, where there are several (a retry, a second pass).
  const call =
    [...m.calls].sort((a, b) => saidBy(inputs(b.span!), "User").join("").length - saidBy(inputs(a.span!), "User").join("").length)[0] ?? null;
  if (!call) return { call: null, source: "", system: "", reply: "", items: [] };
  const sent = inputs(call.span!);
  const users = saidBy(sent, "User");
  const last = users[users.length - 1] ?? "";
  // A prompt that fences the record between two lines of the same marker (`----- <marker> -----`, as memstore's
  // does) is its instructions, then the record: only the record is the source.
  const lines = last.split("\n");
  const fences = lines.flatMap((l, i) => (/^-{3,} \S+ -{3,}$/.test(l.trim()) ? [i] : []));
  const close = fences[fences.length - 1];
  const open = fences.filter((i) => i < close! && lines[i]!.trim() === lines[close!]!.trim()).pop();
  const fenced = open != null && close != null;
  const source = fenced ? lines.slice(open + 1, close).join("\n") : last;
  const asked = fenced ? lines.slice(0, open).join("\n").trim() : "";
  const reply = saidBy(outputs(call.span!), "Assistant").join("\n");
  const pick = (r: Record<string, unknown>, keys: string[]) => keys.map((k) => str(r[k])).find(Boolean);
  const items = rowsIn(reply).map((row, i): Extracted => {
    const quote = pick(row, ["quote", "evidence", "source_text"]);
    const text =
      pick(row, ["value", "statement", "fact", "text", "summary", "name", "title"]) ??
      Object.values(row).map(str).find(Boolean) ??
      JSON.stringify(row);
    const at = quote ? source.indexOf(quote) : -1;
    return { n: i + 1, text, kind: pick(row, ["kind", "type", "predicate", "category"]), quote, ...(at >= 0 ? { at } : {}), row };
  });
  return { call, source, system: [saidBy(sent, "System").join("\n"), asked].filter(Boolean).join("\n\n"), reply, items };
}

/** One thing a request's decisions calls were asked about, with how likely the model said it. */
export interface Candidate {
  node: Node;
  /** What was judged: the answer's name, or the text the call was sent where it asked one thing. */
  text: string;
  question: string;
  /** What the question asks, as the call's instructions word it, where they say. */
  asked?: string;
  likely?: number;
  choice?: string;
  outcome?: "kept" | "dropped";
}

/** A decisions call's questions by name, as its instructions list them (`name (how likely, 0 to 1): what it asks`). */
function questionsOf(system: string): Map<string, string> {
  const out = new Map<string, string>();
  for (const part of system.split(/\n\s*\n/)) {
    const q = /^(.+?) \((?:how likely|one of)[^)]*\):\s*([\s\S]+)$/.exec(part.trim());
    if (q) out.set(q[1]!.trim(), q[2]!.trim());
  }
  return out;
}

/** A question routed to a line of advice: what was asked, each line judged with how likely the model found it, and
 * what a router that answers in words said. */
export interface Advice {
  /** What was asked: what the routing's first call was sent. */
  asked: string;
  /** What every line was asked with, before its own words. */
  frame: string;
  /** The lines judged, most likely first, each by its own words. */
  lines: Candidate[];
  /** A chat router's reply: the line it named. */
  said: string;
}

export function advice(m: TraceModel): Advice {
  const lines = candidates(m).map((c) => ({ ...c, text: c.asked ?? c.text }));
  // Every line is asked the same thing: what they share at the start is the frame, the rest is the line.
  let frame = "";
  if (lines.length > 1) {
    const texts = lines.map((c) => c.text);
    let n = 0;
    while (n < texts[0]!.length && texts.every((t) => t[n] === texts[0]![n])) n++;
    const cut = texts[0]!.slice(0, n).lastIndexOf(" ") + 1;
    if (cut >= 12 && texts.every((t) => t.length > cut)) {
      frame = texts[0]!.slice(0, cut).trim();
      for (const c of lines) c.text = c.text.slice(cut);
    }
  }
  const first = m.calls[0]?.span;
  const users = first ? saidBy(inputs(first), "User") : [];
  const router = m.calls.find((c) => !c.span!.attrs["memstore.decisions"])?.span;
  return {
    asked: (users[users.length - 1] ?? "").trim(),
    frame,
    lines,
    said: router ? saidBy(outputs(router), "Assistant").join("\n").trim() : "",
  };
}

/** What a request's decisions calls judged, most likely first. */
export function candidates(m: TraceModel): Candidate[] {
  const out: Candidate[] = [];
  for (const node of m.calls) {
    const s = node.span!;
    if (!s.attrs["memstore.decisions"]) continue;
    const answers = answersOf(saidBy(outputs(s), "Assistant").join("\n")).filter((a) => a.name);
    const sent = saidBy(inputs(s), "User").join("\n").trim();
    const outcome = str(s.attrs[JUDGE_OUTCOME]);
    const questions = questionsOf(saidBy(inputs(s), "System").join("\n\n"));
    for (const a of answers)
      out.push({
        node,
        asked: questions.get(a.name),
        // One question about one text: the text is what was judged. Several: each answer's name says which.
        text: answers.length === 1 ? sent || a.name : a.name,
        question: a.name,
        likely: a.likely,
        choice: a.choice,
        outcome: outcome === "kept" || outcome === "dropped" ? outcome : undefined,
      });
  }
  // Calls that each judge one thing against the same question are sent the question again each time: what was
  // judged is the lines the calls don't share.
  const texts = out.map((c) => c.text.split("\n"));
  if (out.length > 1) {
    const shared = texts[0]!.filter((l) => texts.every((t) => t.includes(l)));
    out.forEach((c, i) => {
      const own = texts[i]!.filter((l) => !shared.includes(l)).join("\n").trim();
      if (own) c.text = own;
    });
  }
  return out.sort((a, b) => (b.likely ?? -1) - (a.likely ?? -1));
}

/** A text on one line, cut to `n` characters. */
export function brief(s: string, n: number): string {
  const line = s.replace(/\s+/g, " ").trim();
  return [...line].length > n ? `${[...line].slice(0, n).join("")}…` : line;
}

/** A model call's messages as its drawer shows them: only what is new in this call set apart from what was sent
 * before, and its system prompt said once. */
export interface CallMessages {
  system: string;
  /** The earliest call that was sent this same system prompt (this one's own number where it is the first). */
  systemSince: number;
  /** Messages an earlier call of the trace was sent, or answered. */
  earlier: [string, string][];
  /** Messages no earlier call saw. */
  fresh: [string, string][];
  reply: [string, string][];
}

/** The sub-agent a row runs in: its nearest row above that is one; none for the trace's own agent's. */
export function scopeOf(n: Node): Node | null {
  for (let p = n.parent; p; p = p.parent) if (p.sub) return p;
  return null;
}

/** The trace's model calls and tool runs made by the same agent as `n`: a sub-agent's are its own, apart from
 * the agent's that started it and from any other sub-agent's. */
export function peers(m: TraceModel, n: Node): { calls: Node[]; tools: Node[] } {
  const scope = scopeOf(n);
  return { calls: m.calls.filter((c) => scopeOf(c) === scope), tools: m.tools.filter((t) => scopeOf(t) === scope) };
}

export function callMessages(m: TraceModel, node: Node): CallMessages {
  const s = node.span!;
  const sent = inputs(s);
  const system = saidBy(sent, "System").join("\n");
  const before = peers(m, node).calls.filter((c) => c !== node && c.start <= node.start && (c.callNo ?? 0) < (node.callNo ?? 0));
  const seen = new Set<string>();
  let systemSince = node.callNo ?? 1;
  for (const c of before) {
    const theirs = inputs(c.span!);
    for (const [w, t] of [...theirs, ...outputs(c.span!)]) seen.add(`${w}\u0000${t.trim()}`);
    if (saidBy(theirs, "System").join("\n") === system) systemSince = Math.min(systemSince, c.callNo ?? systemSince);
  }
  const rest = sent.filter(([w]) => w !== "System");
  const earlier: [string, string][] = [];
  const fresh: [string, string][] = [];
  for (const x of rest) (seen.has(`${x[0]}\u0000${x[1].trim()}`) ? earlier : fresh).push(x);
  return { system, systemSince, earlier, fresh, reply: outputs(s) };
}

/** A tool run's input and output as its span carries them, in each dialect; none where it sent none. */
export function toolIO(s: Span): { input?: string; output?: string } {
  const pick = (keys: string[]) => keys.map((k) => s.attrs[k]).map((v) => (v == null ? undefined : typeof v === "string" ? v : JSON.stringify(v))).find((v) => v != null && v.trim() !== "");
  return {
    input: pick(["gen_ai.tool.call.arguments", "ai.toolCall.args", "input.value", "tool.parameters"]),
    output: pick(["gen_ai.tool.call.result", "ai.toolCall.result", "output.value"]),
  };
}

/** The model call that asked for a tool run (the last to end before it started) and the one that read its result
 * (the first to start after it ended). */
export function toolChain(m: TraceModel, node: Node): { asked?: Node; read?: Node } {
  // Among its own agent's calls: a sub-agent's tool was asked for by that sub-agent's call, not the last to end.
  const calls = peers(m, node).calls;
  const asked = [...calls].reverse().find((c) => !c.noEnd && c.end <= node.start);
  const read = node.noEnd ? undefined : calls.find((c) => c.start >= node.end);
  return { asked, read };
}

/** Where a trace's time and money went: its model calls' and tool runs' shares, the slowest tool, the costliest calls. */
export function spent(m: TraceModel) {
  const sumOf = (ns: Node[]) => ns.reduce((a, n) => a + Number(n.end - n.start), 0);
  const model = sumOf(m.calls);
  const tool = sumOf(m.tools);
  const slowest = [...m.tools].filter((n) => !n.noEnd).sort((a, b) => Number(b.end - b.start - (a.end - a.start)))[0];
  const costly = m.calls
    .map((n) => ({ node: n, cost: costOf(n.span!) }))
    .filter((x) => x.cost > 0)
    .sort((a, b) => b.cost - a.cost);
  return { model, tool, slowest, costly };
}

/** A span's tokens in and out, where it says any. */
export const tokens = (s: Span) => tokensOf(s);
