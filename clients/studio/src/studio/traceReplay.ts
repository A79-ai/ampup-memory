// Replaying a model call (memstore's `/traces/replay`, the host's `trace_replay`): what the engine answers, and the
// bodies the Replay tab sends. Pure, so tools/dev/otel-traces/check.sh reads replies with the code Studio does.

/** A message as a replay sends it. */
export interface ReplayMessage {
  role: "system" | "user" | "assistant";
  content: string;
}

/** What one call came to: its reply, why it stopped, its tokens, cost and latency. */
export interface ReplayFigures {
  model?: string | null;
  reply: string;
  finish?: string | null;
  tokens: { input?: number | null; output?: number | null };
  cost?: number | null;
  latency_ms?: number | null;
  failed?: boolean;
}

/** `{op: "open"}`'s answer: the call as its span carries it, the models it may be asked on, the caps. */
export interface ReplayOpened {
  trace_id: string;
  span_id: string;
  service: string;
  name: string;
  model: string | null;
  messages: ReplayMessage[];
  params: { temperature?: number | null; max_tokens?: number | null };
  original: ReplayFigures & { temperature?: number | null; max_tokens?: number | null };
  models: { model: string; role: string }[];
  default_model: string | null;
  limits: { max_messages: number; max_chars: number; max_tokens: number; per_minute: number };
}

/** `{op: "run"}`'s answer: the new call's figures beside the original's. */
export interface ReplayRun extends ReplayFigures {
  trace_id: string;
  span_id: string;
  model: string;
  asked_model: string;
  messages: number;
  params: { temperature: number | null; max_tokens: number };
  temperature_dropped: boolean;
  original: ReplayFigures;
}

/** What the reader set in the panel. */
export interface ReplayDraft {
  messages: ReplayMessage[];
  model: string;
  /** Blank for the model's own. */
  temperature: string;
  maxTokens: string;
}

export const openBody = (traceId: string, spanId: string) => ({ op: "open", trace_id: traceId, span_id: spanId });

/** The draft a call opens with: its messages, its model where offered (else the engine's default) and its parameters. */
export function draftOf(o: ReplayOpened): ReplayDraft {
  return {
    messages: o.messages.map((m) => ({ ...m })),
    model: o.default_model ?? "",
    temperature: o.params.temperature == null ? "" : String(o.params.temperature),
    maxTokens: o.params.max_tokens == null ? "" : String(o.params.max_tokens),
  };
}

/** Why a draft can't be sent as it stands, or null: within the caps the engine said, with a turn that isn't the
 * system's, a temperature from 0 to 2 and a token cap from 1 to the engine's. */
export function draftProblem(d: ReplayDraft, limits: ReplayOpened["limits"]): string | null {
  if (!d.model) return "No model to ask: the server offers none.";
  if (!d.messages.some((m) => m.role !== "system" && m.content.trim())) return "Send a user or assistant message at least.";
  if (d.messages.length > limits.max_messages) return `${limits.max_messages} messages at most.`;
  const chars = d.messages.reduce((n, m) => n + [...m.content].length, 0);
  if (chars > limits.max_chars) return `${limits.max_chars.toLocaleString()} characters at most (${chars.toLocaleString()} now).`;
  if (d.temperature.trim()) {
    const t = Number(d.temperature);
    if (!Number.isFinite(t) || t < 0 || t > 2) return "Temperature is 0 to 2, or blank for the model's own.";
  }
  if (d.maxTokens.trim()) {
    const n = Number(d.maxTokens);
    if (!Number.isInteger(n) || n < 1 || n > limits.max_tokens) return `Max tokens is 1 to ${limits.max_tokens.toLocaleString()}.`;
  }
  return null;
}

/** `{op: "run"}`'s body for a draft. A blank temperature asks for the model's own (`null`); a blank cap, the
 * engine's default for the call. */
export function runBody(traceId: string, spanId: string, d: ReplayDraft): Record<string, unknown> {
  const params: Record<string, unknown> = { temperature: d.temperature.trim() ? Number(d.temperature) : null };
  if (d.maxTokens.trim()) params.max_tokens = Number(d.maxTokens);
  return { op: "run", trace_id: traceId, span_id: spanId, messages: d.messages, model: d.model, params };
}

/** Whether a draft still says what the span carries: its messages, model and parameters untouched. */
export function unchanged(d: ReplayDraft, o: ReplayOpened): boolean {
  return JSON.stringify(d) === JSON.stringify(draftOf(o));
}

/** The figures of one call as a line of chips: model, tokens in and out, latency, cost. */
export function figuresOf(f: ReplayFigures): string[] {
  const out: string[] = [];
  if (f.model) out.push(f.model);
  if (f.tokens.input != null || f.tokens.output != null)
    out.push(`${(f.tokens.input ?? 0).toLocaleString()} in · ${(f.tokens.output ?? 0).toLocaleString()} out`);
  if (f.latency_ms != null) out.push(f.latency_ms >= 1000 ? `${(f.latency_ms / 1000).toFixed(1)} s` : `${f.latency_ms} ms`);
  if (f.cost != null) out.push(f.cost < 0.01 ? `$${f.cost.toFixed(4)}` : `$${f.cost.toFixed(2)}`);
  if (f.finish) out.push(`stop: ${f.finish}`);
  return out;
}

/** How the replay's figures compare with the original's: a word on each that both say. */
export function compared(o: ReplayFigures, r: ReplayFigures): string[] {
  const out: string[] = [];
  const pct = (a: number, b: number) => (a === 0 ? null : Math.round(((b - a) / a) * 100));
  const line = (what: string, a: number | null | undefined, b: number | null | undefined) => {
    if (a == null || b == null) return;
    const p = pct(a, b);
    if (p === null || p === 0) return out.push(`${what}: the same`);
    out.push(`${what}: ${p > 0 ? "+" : ""}${p}%`);
  };
  line("output tokens", o.tokens.output, r.tokens.output);
  line("latency", o.latency_ms, r.latency_ms);
  line("cost", o.cost, r.cost);
  if (o.reply.trim() === r.reply.trim()) out.push("reply: word for word the same");
  return out;
}

/** Whether an `open` answer is one: an engine without the route may answer 200 with something else (`{ok: true}`). */
export function isOpened(o: unknown): o is ReplayOpened {
  const v = o as Partial<ReplayOpened> | null;
  return !!v && Array.isArray(v.messages) && Array.isArray(v.models) && !!v.original && !!v.limits && !!v.params;
}

/** Whether a `run` answer is one, as [`isOpened`] says of an `open` answer. */
export function isRun(r: unknown): r is ReplayRun {
  const v = r as Partial<ReplayRun> | null;
  return !!v && typeof v.reply === "string" && !!v.tokens && !!v.original && !!v.params;
}
