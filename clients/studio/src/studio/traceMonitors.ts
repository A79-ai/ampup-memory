// What Traces' Overview metrics, Prompts tab, auto-scores and Alerts tab read, worked out without React so
// tools/dev/otel-traces/check.sh checks the same shapes Studio draws:
//   - `otel_metrics`: a series per group over the window, a point per hour (2 days or less) or per day (UTC), every
//     bucket listed (an empty one says 0 traces and no latency), and the window's `total`, which counts a trace once;
//   - `otel_prompts`: each prompt's versions, newest first, and what changed from the previous version to the newest;
//   - `otel_scores` and `otel_trace`'s `scores`: the scores the scope's rules found as spans were stored (`source:
//     "auto"`), on a span or on its whole trace;
//   - `trace_monitors` (memstore's `/traces/monitors`, an org admin's): the rules, the admin's own webhook and the
//     alerts their rules fired, and the bodies that set them.

/** One bucket of a metrics series (`otel_metrics`): latency is null where the bucket has no trace. */
export interface MetricPoint {
  at: string;
  traces: number;
  errors: number;
  calls: number;
  call_errors: number;
  p50_ms: number | null;
  p95_ms: number | null;
  input_tokens: number;
  output_tokens: number;
  cost: number;
  auto_scores: number;
  bad_feedback: number;
}

export type MetricsBy = "service" | "kind" | "model";

export interface MetricsAnswer {
  days: number;
  step: "hour" | "day";
  since: string;
  until: string;
  by: MetricsBy | null;
  /** One per group (one with no `by`), each with every bucket of the window; none where nothing was read. */
  series: ({ points: MetricPoint[] } & Partial<Record<MetricsBy, string>>)[];
  /** The window's figures, each trace counted once (by model, a trace is in every model's series it called). */
  total: MetricPoint;
  /** The names of the ingest keys that sent the window's traces this reader reads, to narrow by (`key`). */
  keys?: string[];
}

/** The figures Overview charts, each read from a point: null where the bucket can't say (no trace, no latency). */
export const METRICS = [
  { key: "traces", label: "Traces", of: (p: MetricPoint) => p.traces },
  { key: "calls", label: "Model calls", of: (p: MetricPoint) => p.calls },
  { key: "errors", label: "Errors", of: (p: MetricPoint) => p.errors, bad: true },
  { key: "p50_ms", label: "p50 latency", of: (p: MetricPoint) => p.p50_ms, ms: true },
  { key: "p95_ms", label: "p95 latency", of: (p: MetricPoint) => p.p95_ms, ms: true },
  { key: "tokens", label: "Tokens", of: (p: MetricPoint) => p.input_tokens + p.output_tokens },
  { key: "cost", label: "Cost", of: (p: MetricPoint) => p.cost, money: true },
  { key: "auto_scores", label: "Auto-score hits", of: (p: MetricPoint) => p.auto_scores, bad: true },
  { key: "bad_feedback", label: "Bad feedback", of: (p: MetricPoint) => p.bad_feedback, bad: true },
] as const;
export type MetricKey = (typeof METRICS)[number]["key"];

const STEP_MS = { hour: 3_600_000, day: 86_400_000 } as const;

/** The window's buckets, oldest first, from `since` to `until`: the axis even where no series came. */
export function bucketsOf(a: MetricsAnswer): string[] {
  const step = STEP_MS[a.step];
  const from = Date.parse(a.since);
  const to = Date.parse(a.until);
  const out: string[] = [];
  for (let t = from; t < to && out.length < 24 * 31; t += step) out.push(new Date(t).toISOString());
  return out;
}

/** A bucket as a chart draws it: its value, or null where it has none to say; `empty`: no trace started in it. */
export interface Bar {
  at: string;
  value: number | null;
  empty: boolean;
}

/** One figure of one series (or of the only one, none given) over every bucket of the window. */
export function barsOf(a: MetricsAnswer, metric: MetricKey, group?: string): Bar[] {
  const spec = METRICS.find((m) => m.key === metric)!;
  const series = a.by && group != null ? a.series.find((s) => s[a.by!] === group) : a.series.length === 1 && !a.by ? a.series[0] : undefined;
  const at = new Map((series?.points ?? []).map((p) => [Date.parse(p.at), p]));
  return bucketsOf(a).map((b) => {
    const p = at.get(Date.parse(b));
    if (!p || p.traces === 0) return { at: b, value: spec.key === "p50_ms" || spec.key === "p95_ms" ? null : 0, empty: true };
    return { at: b, value: spec.of(p), empty: false };
  });
}

/** Where `a` is grouped: each group's name and how many traces it holds over the window, most first. */
export function groupsOf(a: MetricsAnswer): { name: string; traces: number }[] {
  if (!a.by) return [];
  return a.series
    .map((s) => ({ name: s[a.by!] ?? "", traces: s.points.reduce((n, p) => n + p.traces, 0) }))
    .sort((x, y) => y.traces - x.traces || x.name.localeCompare(y.name));
}

/** How many buckets of the window no trace started in: what a chart says of its gaps. */
export const emptyBuckets = (bars: Bar[]) => bars.filter((b) => b.empty).length;

/** A prompt version as `otel_prompts` lists it. `bad_rate` is null where no feedback stands on its calls. */
export interface PromptVersion {
  name: string;
  version: string;
  calls: number;
  errors: number;
  error_rate: number;
  mean_ms: number;
  input_tokens: number;
  output_tokens: number;
  cost: number;
  first_at: string;
  last_at: string;
  services: string[];
  feedback: number;
  good: number;
  bad: number;
  relabelled: number;
  bad_rate: number | null;
}

export interface PromptsAnswer {
  days: number;
  total: number;
  versions: PromptVersion[];
}

/** The versions by prompt, each prompt's newest first as the server orders them; prompts by name. */
export function promptGroups(versions: PromptVersion[]): { name: string; versions: PromptVersion[] }[] {
  const by = new Map<string, PromptVersion[]>();
  for (const v of versions) {
    const list = by.get(v.name) ?? [];
    list.push(v);
    by.set(v.name, list);
  }
  return [...by.entries()].sort(([a], [b]) => a.localeCompare(b)).map(([name, versions]) => ({ name, versions }));
}

/** A version's tokens, in and out. */
export const tokensOf = (v: PromptVersion) => v.input_tokens + v.output_tokens;

/** The figures a version is compared on, each with whether a rise is worse. */
export const VERSION_FIGURES = [
  { key: "calls", label: "Calls", of: (v: PromptVersion) => v.calls, worse: 0 },
  { key: "error_rate", label: "Error rate", of: (v: PromptVersion) => v.error_rate, worse: 1 },
  { key: "mean_ms", label: "Mean latency", of: (v: PromptVersion) => v.mean_ms, worse: 1 },
  { key: "tokens", label: "Tokens / call", of: (v: PromptVersion) => (v.calls ? tokensOf(v) / v.calls : 0), worse: 1 },
  { key: "cost", label: "Cost / call", of: (v: PromptVersion) => (v.calls ? v.cost / v.calls : 0), worse: 1 },
  { key: "bad_rate", label: "Bad rate", of: (v: PromptVersion) => v.bad_rate, worse: 1 },
] as const;
export type VersionFigure = (typeof VERSION_FIGURES)[number]["key"];

/** What changed from `previous` to `newest`, figure by figure: the difference (null where either can't say), and
 * whether it reads worse (a rise in errors, latency, tokens, cost or bad feedback) or better. */
export function versionChange(
  newest: PromptVersion,
  previous: PromptVersion,
): Record<VersionFigure, { from: number | null; to: number | null; delta: number | null; tone: "worse" | "better" | "same" | null }> {
  const out = {} as ReturnType<typeof versionChange>;
  for (const f of VERSION_FIGURES) {
    const from = f.of(previous);
    const to = f.of(newest);
    const delta = from == null || to == null ? null : to - from;
    const tone =
      delta == null || !f.worse ? null : Math.abs(delta) < 1e-9 ? "same" : delta > 0 ? "worse" : "better";
    out[f.key] = { from, to, delta, tone };
  }
  return out;
}

/** Whether a trace listed (`otel_traces`'s `prompts`) called a version of a prompt. */
export const calledVersion = (t: { prompts?: { name: string; version: string }[] }, name: string, version: string) =>
  !!t.prompts?.some((p) => p.name === name && p.version === version);

/** A score a rule found as a span was stored (`otel_scores`, `otel_trace`'s `scores`): on a span, or on its trace. */
export interface Score {
  kind: "span" | "trace";
  trace_id: string;
  span_id?: string;
  rule: string;
  /** `auto`: a rule found it, never a person. */
  source: string;
  value: number;
  at: string;
}

/** The traces scored over a window (`otel_scores {days}`), newest first, each with its hits by rule. */
export interface ScoredTraces {
  days: number;
  total: number;
  traces: { trace_id: string; hits: number; rules: Record<string, number>; last_at: string }[];
}

/** A trace's scores on its spans, by span id. */
export function scoresBySpan(scores: Score[] | undefined): Map<string, Score[]> {
  const out = new Map<string, Score[]>();
  for (const s of scores ?? []) {
    if (s.kind !== "span" || !s.span_id) continue;
    out.set(s.span_id, [...(out.get(s.span_id) ?? []), s]);
  }
  return out;
}

/** A score as a person reads it: the rule, and its figure where the rule measured one. */
export function scoreText(s: Score): string {
  if (!s.value) return s.rule;
  const v = s.value;
  return `${s.rule} · ${v >= 100 ? Math.round(v).toLocaleString() : Number(v.toFixed(4)).toString()}`;
}

/** The checks a scoring rule makes; `value` says what its threshold is, where it takes one. */
export const CHECKS = [
  { check: "tool_failed", label: "A tool run failed", value: null },
  { check: "empty_reply", label: "A model call answered nothing", value: null },
  { check: "judge_confidence_under", label: "A judge's confidence under", value: "0 to 1" },
  { check: "call_cost_over", label: "A model call cost over", value: "dollars" },
  { check: "cost_over", label: "A trace cost over", value: "dollars" },
  { check: "latency_over", label: "A trace took longer than", value: "ms" },
] as const;
export type Check = (typeof CHECKS)[number]["check"];

/** The figures an alert rule watches over its window. */
export const ALERT_METRICS = [
  ["traces", "Traces"],
  ["errors", "Failed traces"],
  ["error_rate", "Error rate (0 to 1)"],
  ["calls", "Model calls"],
  ["call_errors", "Failed model calls"],
  ["p50_ms", "p50 latency (ms)"],
  ["p95_ms", "p95 latency (ms)"],
  ["tokens", "Tokens"],
  ["cost", "Cost (dollars)"],
  ["auto_scores", "Auto-score hits"],
  ["bad_feedback", "Bad feedback"],
  ["prompt_bad_rate", "A prompt's bad rate, newest version over previous"],
] as const;
export type AlertMetric = (typeof ALERT_METRICS)[number][0];

export interface ScoreRule {
  name: string;
  check: Check;
  value?: number;
  service?: string;
  /** Who set it: only they change or delete it. */
  author: string;
  at: string;
}

export interface AlertRule {
  name: string;
  metric: AlertMetric;
  over: number;
  window_hours: number;
  service?: string;
  kind?: string;
  model?: string;
  prompt?: string;
  author: string;
  at: string;
}

/** An alert that fired: read by its rule's author alone. */
export interface Firing {
  alert: string;
  rule: Omit<AlertRule, "author" | "at">;
  value: number;
  over: number;
  window_hours: number;
  from?: Record<string, unknown>;
  fired_at: string;
  sent?: string;
  recorded_at?: string;
}

export interface MonitorsList {
  score_rules: ScoreRule[];
  alert_rules: AlertRule[];
  /** The caller's own webhook, if they set one. */
  webhook: string | null;
  /** What the caller's rules fired in the last 7 days, newest first. */
  firings: Firing[];
}

/** What `evaluate` answers: each of the caller's alert rules, checked now. */
export interface Evaluated {
  alerts: { alert: string; state: string; value?: number; over?: number; sent?: string }[];
}

const NAME = /^[A-Za-z0-9._-]{1,64}$/;
/** Why a rule's name won't do, or null. */
export const nameProblem = (name: string) => (NAME.test(name) ? null : "A name is up to 64 letters, digits, '.', '_' and '-'.");

const put = (body: Record<string, unknown>, k: string, v: string | undefined) => {
  const t = v?.trim();
  if (t) body[k] = t;
};

/** `set_score_rule`'s body: a value only where the check takes one, nothing empty sent. */
export function scoreRuleBody(r: { name: string; check: Check; value?: string; service?: string }): Record<string, unknown> {
  const body: Record<string, unknown> = { op: "set_score_rule", name: r.name.trim(), check: r.check };
  if (CHECKS.find((c) => c.check === r.check)?.value != null) body.value = Number(r.value);
  put(body, "service", r.service);
  return body;
}

/** `set_alert_rule`'s body: `prompt` only with `prompt_bad_rate`, nothing empty sent. */
export function alertRuleBody(r: {
  name: string;
  metric: AlertMetric;
  over: string;
  window_hours?: string;
  service?: string;
  kind?: string;
  model?: string;
  prompt?: string;
}): Record<string, unknown> {
  const body: Record<string, unknown> = { op: "set_alert_rule", name: r.name.trim(), metric: r.metric, over: Number(r.over) };
  if (r.window_hours?.trim()) body.window_hours = Number(r.window_hours);
  put(body, "service", r.service);
  put(body, "kind", r.kind);
  put(body, "model", r.model);
  if (r.metric === "prompt_bad_rate") put(body, "prompt", r.prompt);
  return body;
}

/** A webhook's URL as shown once saved: its scheme and host alone, the path (which often carries a token) hidden. */
export function maskedUrl(url: string): string {
  try {
    const u = new URL(url);
    return `${u.protocol}//${u.host}/••••`;
  } catch {
    return "••••";
  }
}

/** A rule's condition as a person reads it. */
export function alertText(r: Omit<AlertRule, "author" | "at">): string {
  const label = ALERT_METRICS.find(([k]) => k === r.metric)?.[1] ?? r.metric;
  const scope = [r.service && `service ${r.service}`, r.kind && `kind ${r.kind}`, r.model && `model ${r.model}`, r.prompt && `prompt ${r.prompt}`]
    .filter(Boolean)
    .join(", ");
  return `${label} over ${r.over} in ${r.window_hours === 1 ? "an hour" : `${r.window_hours} hours`}${scope ? ` (${scope})` : ""}`;
}

/** A scoring rule's check as a person reads it. */
export function checkText(r: Pick<ScoreRule, "check" | "value" | "service">): string {
  const c = CHECKS.find((x) => x.check === r.check);
  const what = c ? (c.value ? `${c.label} ${r.value ?? 0}${c.value === "ms" ? " ms" : c.value === "dollars" ? " dollars" : ""}` : c.label) : r.check;
  return r.service ? `${what} (service ${r.service})` : what;
}
