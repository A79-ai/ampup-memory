// Test sets and review queues made from OpenTelemetry traces, as Studio reads them (`/browse {op: "otel_sets" |
// "otel_set" | "otel_set_export" | "otel_queues" | "otel_queue"}`) and changes them (`POST /traces/sets`, `POST
// /traces/queues`). An item of either is a reference to a span or a whole trace; the server reads its input and
// output from the stored span when asked, and answers only with the items the reader may read. No page code here:
// the trace check (tools/dev/otel-traces) reads sets and queues with the same functions the pages do.
import { OTEL, messages } from "./otelSteps";

/** A message as a set's item or a queue's span holds it (OpenTelemetry's GenAI shape). */
export type Message = { role?: string; parts?: unknown; content?: unknown };

/** A set or a queue as the server lists it. */
export interface ListHead {
  id: string;
  name: string;
  created_by: string;
  created_at: string;
}

/** A test set, with how many of its items the reader reads. */
export interface TraceSet extends ListHead {
  items?: number;
}

/** An item of a set: its target, its span's input and output as stored now, what it should have said, a note. */
export interface SetItem {
  kind: "span" | "trace";
  trace_id: string;
  span_id?: string;
  service?: string;
  name?: string;
  started_at?: string;
  failed?: boolean;
  system?: string;
  input?: Message[];
  output?: Message[];
  expected?: string | null;
  /** `text` (a reply) or `label` (a short label). */
  expected_kind?: "text" | "label";
  note?: string;
  added_by?: string;
  added_at?: string;
  mine?: boolean;
}

/** `otel_sets`. */
export interface SetsAnswer {
  sets: TraceSet[];
  total: number;
}

/** `otel_set`. */
export interface SetAnswer {
  set: TraceSet;
  total: number;
  offset: number;
  items: SetItem[];
}

/** `otel_set_export`: JSON Lines in a string, a line an item. */
export interface SetExport {
  set: TraceSet;
  lines: number;
  jsonl: string;
}

/** Which traces a queue lets in by itself; every condition given must hold. */
export interface QueueRule {
  kind?: string;
  service?: string;
  error?: boolean;
  judge?: { outcome?: string; confidence_under?: number };
}

/** A review queue, with how many of its items wait (those someone took among them), and how many are done. */
export interface Queue extends ListHead {
  rule?: QueueRule | null;
  waiting?: number;
  taken?: number;
  done?: number;
}

/** An item of a queue as the reader reads it. */
export interface QueueItem {
  kind: "span" | "trace";
  trace_id: string;
  span_id?: string;
  state: "waiting" | "taken" | "done";
  /** Who let it in: its rule, or a person by hand. */
  by: "rule" | "hand";
  added_by?: string;
  note?: string;
  entered_at?: string;
  taken_by?: string;
  taken_at?: string;
  held_until?: string;
  done_at?: string;
  /** `feedback` (a person's feedback finished it) or `marked` (someone said it was done). */
  done_by?: "feedback" | "marked";
  /** `next`'s: the span it is on (or the trace's first), with what it was given and answered. */
  span?: { service?: string; name?: string; failed?: boolean; system?: string; input?: Message[]; output?: Message[]; started_at?: string } | null;
}

/** `otel_queues`. */
export interface QueuesAnswer {
  days: number;
  total: number;
  queues: Queue[];
}

/** `otel_queue`. */
export interface QueueAnswer {
  days: number;
  waiting: number;
  taken: number;
  done: number;
  queue: Queue;
  items: QueueItem[];
}

/** `POST /traces/queues {op: "next"}`: the item taken, or none waiting. */
export interface NextAnswer {
  queue: string;
  days: number;
  waiting: number;
  item: QueueItem | null;
}

/** What an item is on: a trace, or one of its spans. */
export type ItemTarget = { trace_id: string; span_id?: string };

/** The windows a queue is read over, in days (the server reads 1 to 30). */
export const QUEUE_DAYS = [1, 7, 30] as const;

/** An item's target, as the writes take it. */
export const targetOf = (i: ItemTarget): ItemTarget => (i.span_id ? { trace_id: i.trace_id, span_id: i.span_id } : { trace_id: i.trace_id });

/** An item's key in a list: its trace, and its span where it is on one. */
export const keyOf = (i: ItemTarget) => `${i.trace_id}/${i.span_id ?? ""}`;

/** Where an item opens: its trace's entry (`otel:<trace id>`), and the span to open in it. */
export const openOf = (i: ItemTarget) => ({ open: `${OTEL}${i.trace_id}`, span: i.span_id ?? null });

/** Messages as lines of plain text, each with who said it ("User: …"). */
export function textOf(m: Message[] | undefined | null): string {
  if (!m?.length) return "";
  return messages(m, "User")
    .map(([who, t]) => `${who}: ${t}`)
    .join("\n");
}

/** What an item says it should have been: "expected reply" text, or a label. */
export function expectedOf(i: Pick<SetItem, "expected" | "expected_kind">): { kind: "text" | "label"; text: string } | null {
  if (i.expected == null || i.expected === "") return null;
  return { kind: i.expected_kind === "label" ? "label" : "text", text: i.expected };
}

/** A queue's counts as its row says them: "3 waiting · 1 taken · 5 done". */
export function countsOf(q: Pick<Queue, "waiting" | "taken" | "done">): string {
  const waiting = (q.waiting ?? 0) - (q.taken ?? 0);
  return `${waiting.toLocaleString()} waiting · ${(q.taken ?? 0).toLocaleString()} taken · ${(q.done ?? 0).toLocaleString()} done`;
}

/** A queue's rule in words: "requests · failed · judge said bad, confidence under 0.7"; "added by hand" for none. */
export function ruleText(r: QueueRule | null | undefined): string {
  if (!r || !Object.keys(r).length) return "added by hand";
  const out: string[] = [];
  if (r.kind) out.push(`kind ${r.kind}`);
  if (r.service) out.push(`service ${r.service}`);
  if (r.error) out.push("failed");
  if (r.judge) {
    const j: string[] = [];
    if (r.judge.outcome) j.push(`said ${r.judge.outcome}`);
    if (r.judge.confidence_under != null) j.push(`confidence under ${r.judge.confidence_under}`);
    out.push(`judge ${j.join(", ") || "call"}`);
  }
  return out.join(" · ");
}

/** A rule as a form holds it: each field a string, "" for none. */
export interface RuleForm {
  kind: string;
  service: string;
  error: boolean;
  outcome: string;
  confidence: string;
}

export const NO_RULE: RuleForm = { kind: "", service: "", error: false, outcome: "", confidence: "" };

/** The rule a form says, or none (a queue filled by hand). Throws where the confidence isn't a number 0 to 1. */
export function ruleOf(f: RuleForm): QueueRule | undefined {
  const r: QueueRule = {};
  if (f.kind.trim()) r.kind = f.kind.trim();
  if (f.service.trim()) r.service = f.service.trim();
  if (f.error) r.error = true;
  const judge: NonNullable<QueueRule["judge"]> = {};
  if (f.outcome.trim()) judge.outcome = f.outcome.trim();
  if (f.confidence.trim()) {
    const c = Number(f.confidence);
    if (!Number.isFinite(c) || c < 0 || c > 1) throw new Error("Confidence is a number from 0 to 1.");
    judge.confidence_under = c;
  }
  if (Object.keys(judge).length) r.judge = judge;
  return Object.keys(r).length ? r : undefined;
}

/** `POST /traces/sets {op: "add"}`: the item, with the reply or label it should have given and a note, where given. */
export function setAddBody(
  set: string,
  target: ItemTarget,
  say: { expected?: string; label?: boolean; note?: string } = {},
): Record<string, unknown> {
  const out: Record<string, unknown> = { op: "add", set, ...targetOf(target) };
  const expected = say.expected?.trim();
  if (expected) out[say.label ? "expected_label" : "expected"] = expected;
  const note = say.note?.trim();
  if (note) out.note = note;
  return out;
}

/** `POST /traces/queues {op: "add"}`. */
export function queueAddBody(queue: string, target: ItemTarget, note?: string): Record<string, unknown> {
  const n = note?.trim();
  return { op: "add", queue, ...targetOf(target), ...(n ? { note: n } : {}) };
}

/** `POST /traces/queues {op: "next"}`, passing over what was skipped. */
export function nextBody(queue: string, days: number, skip: ItemTarget[] = []): Record<string, unknown> {
  return { op: "next", queue, days, ...(skip.length ? { skip: skip.map(targetOf) } : {}) };
}

/** The file a set's export downloads as: its name, made safe for a file. */
export const exportName = (set: Pick<TraceSet, "name">) =>
  `${set.name.replace(/[^A-Za-z0-9._-]+/g, "-").replace(/^-+|-+$/g, "") || "test-set"}.jsonl`;

/** The export's lines, each parsed: what an evaluation reads. */
export const linesOf = (e: SetExport): Record<string, unknown>[] =>
  e.jsonl
    .split("\n")
    .filter((l) => l.trim())
    .map((l) => JSON.parse(l) as Record<string, unknown>);
