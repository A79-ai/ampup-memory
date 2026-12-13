// Feedback on OpenTelemetry traces as Studio reads it (`/browse {op: "otel_feedback"}`, `{op:
// "otel_feedback_traces"}`) and gives it (`POST /traces/feedback`): one record on a span, a trace or a session,
// holding `good`, `bad` or the label it should have had, an optional note, who and when. The server answers only
// with records the reader may read. No page code here: the trace check (tools/dev/otel-traces) reads feedback with
// the same functions the pages do.

/** A record as its readers get it. */
export interface FeedbackRecord {
  kind: "span" | "trace" | "session";
  /** `good`, `bad`, or a label: the verdict a judged item should have had. */
  value: string;
  author: string;
  /** When it was given (RFC 3339). */
  at: string;
  /** It is the reader's own: theirs to change or withdraw. */
  mine?: boolean;
  note?: string;
  trace_id?: string;
  span_id?: string;
  service?: string;
  conversation_id?: string;
  /** The application's own user it was sent for, where an application's key sent it. */
  user?: string;
}

/** How many records say `good`, `bad`, or give another label. */
export interface FeedbackCounts {
  feedback: number;
  good: number;
  bad: number;
  relabelled: number;
  last_at?: string | null;
}

/** `/browse {op: "otel_feedback", trace_id}` (the trace's and its spans') or `{conversation_id, service?}`. */
export interface FeedbackAnswer extends FeedbackCounts {
  records: FeedbackRecord[];
}

export type FeedbackListed = FeedbackCounts & { trace_id: string; spans: number };
export type FeedbackSession = FeedbackCounts & { service: string; conversation_id: string };

/** `/browse {op: "otel_feedback_traces", days}`: the traces and sessions given feedback in the window. */
export interface FeedbackTracesAnswer {
  days: number;
  traces: FeedbackListed[];
  total: number;
  sessions: FeedbackSession[];
  total_sessions: number;
}

/** What feedback is on: a trace, one of its spans, or a session. */
export type FeedbackTarget =
  | { trace_id: string; span_id?: string }
  | { conversation_id: string; service?: string };

/** The verdicts a fact check gives (crates/memstore/src/extract/worth.rs's `FACT_CHOICES`), each as a person reads
 * it: what "Wrong" offers in place of the one given. */
export const VERDICTS: [value: string, label: string][] = [
  ["fact", "fact"],
  ["transient", "transient"],
  ["action", "action"],
  ["low_value", "not worth keeping"],
  ["vague", "vague"],
  ["hedged", "a guess"],
];

/** A verdict as a person reads it; any other label as it was given. */
export const verdictLabel = (value: string) => VERDICTS.find(([v]) => v === value)?.[1] ?? value;

/** How a record's value reads, and whether it says well or ill of what it is on: `good`, `bad`, or, for a label,
 * "wrong → <what it should have been>". */
export function saidOf(r: Pick<FeedbackRecord, "value">): { tone: "good" | "bad"; text: string } {
  if (r.value === "good") return { tone: "good", text: "good" };
  if (r.value === "bad") return { tone: "bad", text: "bad" };
  return { tone: "bad", text: `wrong → ${verdictLabel(r.value)}` };
}

/** How many of a trace's or a session's records say something was wrong: `bad`, or the label it should have had. */
export const wrongOf = (c: Pick<FeedbackCounts, "bad" | "relabelled">) => c.bad + c.relabelled;

/** What a list row says of the feedback on its trace: "2 marked wrong", else "has feedback"; nothing for none. */
export function badgeOf(c: FeedbackCounts | undefined): { text: string; wrong: boolean } | null {
  if (!c || c.feedback <= 0) return null;
  const wrong = wrongOf(c);
  return wrong > 0 ? { text: `${wrong.toLocaleString()} marked wrong`, wrong: true } : { text: "has feedback", wrong: false };
}

/** The records on one target among a trace's or a session's, newest first as the server answers them: a span's, the
 * trace's own (not its spans'), or the session's. */
export function recordsOn(records: FeedbackRecord[], target: FeedbackTarget): FeedbackRecord[] {
  if ("conversation_id" in target) return records.filter((r) => r.kind === "session");
  return target.span_id
    ? records.filter((r) => r.kind === "span" && r.span_id === target.span_id)
    : records.filter((r) => r.kind === "trace");
}

/** The reader's own record among those on one target, where they gave one. */
export const mineOf = (records: FeedbackRecord[]) => records.find((r) => r.mine) ?? null;

/** How many records each span of a trace has, and how many of them say it was wrong. */
export function bySpan(records: FeedbackRecord[]): Map<string, { all: number; wrong: number }> {
  const out = new Map<string, { all: number; wrong: number }>();
  for (const r of records) {
    if (r.kind !== "span" || !r.span_id) continue;
    const c = out.get(r.span_id) ?? { all: 0, wrong: 0 };
    c.all++;
    if (r.value !== "good") c.wrong++;
    out.set(r.span_id, c);
  }
  return out;
}

/** The body `POST /traces/feedback` takes for a say, or for taking the reader's own back. */
export function feedbackBody(target: FeedbackTarget, say: { value: string; note?: string } | "withdraw"): Record<string, unknown> {
  if (say === "withdraw") return { ...target, withdraw: true };
  const note = say.note?.trim();
  return { ...target, value: say.value, ...(note ? { note } : {}) };
}

/** By trace id, and by `service\nconversation`, what a list says of each: from `otel_feedback_traces`. */
export function feedbackIndex(a: FeedbackTracesAnswer | undefined) {
  const traces = new Map<string, FeedbackListed>();
  for (const t of a?.traces ?? []) traces.set(t.trace_id, t);
  // A session's by its id alone too: the list's rows name no service for a session two services share.
  const sessions = new Map<string, FeedbackCounts>();
  for (const s of a?.sessions ?? []) {
    const was = sessions.get(s.conversation_id);
    sessions.set(
      s.conversation_id,
      was
        ? { feedback: was.feedback + s.feedback, good: was.good + s.good, bad: was.bad + s.bad, relabelled: was.relabelled + s.relabelled }
        : s,
    );
  }
  return { traces, sessions };
}
