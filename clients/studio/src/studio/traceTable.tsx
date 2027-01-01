// The Traces list as a table: each session, OpenTelemetry trace or session of traces as one row (`TRow`), under
// columns a reader picks and sorts (`useTableView`); a row where something went wrong offers, on hover, to hand it to
// Claude to fix. Wide, a row lines its cells up under the header; beside an open trace it stacks, as every list does
// (learned.css). The scorecard (`Card`) is the same row drawn as a card, for the looks that list traces as cards.
import "./looks.css";
import "./trace-table.css";
import { useEffect, useRef, useState, type ReactNode } from "react";
import { when } from "../memory/format";
import { useSaved } from "../memory/saved";
import { otelId, otelSessionId, type OtelListed } from "./otelSteps";
import { badgeOf, type FeedbackCounts } from "./traceFeedback";
import { briefOfRow, SendToAgent } from "./sendToAgent";
import { factsOfListed, specOf } from "./traceKinds";
import { failuresSaid } from "./traceModel";
import { CLAUDE_ICON, ModelMark } from "./modelMark";
import { ListHead, type MetaField } from "./listKit";
import { count, money, since, type AgentRow, type Named } from "./traceStats";

type Tone = "ok" | "bad" | "warn" | "run" | "none";

/** One row of the table, whatever it is. */
export type TRow = {
  /** What opens when it is picked: a session's id, `otel:<trace>` or `otel-session:<session>`. */
  key: string;
  what: "session" | "otel" | "group";
  /** An OpenTelemetry trace's id: only such a row can be compared or added to a list. */
  traceId?: string;
  name: string;
  /** The line under its name: its service and how long it took, or how it was started. */
  sub: string;
  type: string;
  /** The type is a kind's label, drawn as a chip; a session's topic is plain text. */
  chip: boolean;
  dataKind?: string;
  status: { tone: Tone; text: string };
  fb?: FeedbackCounts;
  auto?: { hits: number; rules: Record<string, number> };
  /** Its model calls: an agent's turns. */
  calls: number | null;
  /** Of its model calls, those answered from a cache (an answer an earlier call made): no model ran for them. */
  cached?: number;
  tools: number | null;
  /** Tool calls that failed, where it says. */
  errors?: number | null;
  tokens: number | null;
  /** Tokens into and out of its model calls, where it said them apart. */
  input: number | null;
  output: number | null;
  /** The models its calls were made with, the busiest first. */
  models: string[];
  cost: number | null;
  ms: number | null;
  /** When it started, in microseconds. */
  at: number;
  person?: string;
  /** How many later sessions of others its notes helped, where the list is in that order. */
  helped?: number;
  advice?: { held: boolean; notes: Named[] };
  running?: boolean;
  sessionTraces?: number;
};

const plural = (n: number, one: string) => `${n.toLocaleString()} ${one}${n === 1 ? "" : "s"}`;
const cap = (s: string) => (s ? s[0]!.toUpperCase() + s.slice(1) : s);
const topicName = (k: Named) => k.situation || k.category || k.key;

/** A length of time from milliseconds, as a narrow column says it: 840ms, 3.2s, 4m. */
export function ms(n: number): string {
  if (n < 1000) return `${Math.round(n)}ms`;
  if (n < 10_000) return `${(n / 1000).toFixed(1)}s`;
  if (n < 60_000) return `${Math.round(n / 1000)}s`;
  if (n < 3_600_000) return `${Math.round(n / 60_000)}m`;
  return n < 86_400_000 ? `${(n / 3_600_000).toFixed(1)}h` : `${(n / 86_400_000).toFixed(1)}d`;
}


/** A key or token pasted into a request, cut to its first characters: a title is shown to everyone who reads the list.
 * Hex alone (trace ids, commit SHAs) is left as it is. */
const SECRET = /\b(?:sk-[A-Za-z0-9_-]{2}|AQ\.|AIza|ghp_|gho_|ghs_|github_pat_|glpat-|xox[abpr]-|sk_live_|pk_live_|rk_live_|AKIA)[A-Za-z0-9._\-]{6,}|\b(?![0-9a-fA-F]{32,}\b)(?=[A-Za-z0-9_\-]*\d)(?=[A-Za-z0-9_\-]*[A-Za-z])[A-Za-z0-9_\-]{32,}\b/g;
export function redact(text: string): string {
  return text.replace(SECRET, (m) => `${m.slice(0, 4)}\u2022\u2022\u2022\u2022`);
}

/** How a trace went. One whose top span never came or never said its end, and that is no longer running
 * (traceLive's cap: it was killed, or its sender never sends that span), is `Incomplete`: not `OK`, as nothing
 * says it ended well. */
function statusOf(running: boolean, errors: number, failed: boolean, unfinished = false): TRow["status"] {
  if (running) return { tone: "run", text: "Running" };
  if (failed) return { tone: "bad", text: errors ? cap(failuresSaid(errors, true)) : "Failed" };
  if (errors) return { tone: "warn", text: cap(failuresSaid(errors, false)) };
  if (unfinished) return { tone: "none", text: "Incomplete" };
  return { tone: "ok", text: "OK" };
}

/** A session's tokens in and out and its models, from what each model it called used. */
function sessionUse(r: AgentRow): Pick<TRow, "input" | "output" | "models"> {
  const used = Object.entries(r.models ?? {}).sort((a, b) => b[1].calls - a[1].calls);
  if (!used.length) return { input: null, output: null, models: [] };
  return {
    input: used.reduce((a, [, m]) => a + m.input + m.cache_read + m.cache_write, 0),
    output: used.reduce((a, [, m]) => a + m.output, 0),
    models: used.map(([name]) => name),
  };
}

/** A session's row; `traces` are the OpenTelemetry traces of the same session (each its own part of one it shares),
 * whose tool runs, tokens and cost stand where they say them, its sub-agents' included, and nothing else. */
export function rowOfSession(r: AgentRow, traces: OtelListed[] = []): TRow {
  const sum = (of: (t: OtelListed) => number | null | undefined) =>
    traces.some((t) => of(t) != null) ? traces.reduce((a, t) => a + (of(t) ?? 0), 0) : null;
  return {
    key: r.id,
    what: "session",
    name: redact(r.title || "(no request)"),
    sub: r.automated ? "Started by a script" : r.backfilled ? "Backfilled" : "",
    type: r.kind ? topicName(r.kind) : "—",
    chip: false,
    status: r.running
      ? { tone: "run", text: "Running" }
      : r.outcome === "went_well"
        ? { tone: "ok", text: "Went well" }
        : r.outcome === "went_wrong"
          ? { tone: "bad", text: "Went wrong" }
          : { tone: "none", text: "No outcome" },
    calls: r.turns ?? null,
    // Its traces' numbers where they say them: they count its sub-agents' calls and the cost its sender reported,
    // where its hooks' record counts the main thread's alone, priced at list rates.
    tools: sum((t) => t.tools) ?? r.tool_calls ?? null,
    errors: r.tool_errors ?? null,
    tokens: sum((t) => (t.input_tokens == null ? null : t.input_tokens + (t.output_tokens ?? 0))) ?? r.tokens ?? null,
    ...sessionUse(r),
    ...(sum((t) => t.input_tokens) != null && {
      input: sum((t) => t.input_tokens),
      output: sum((t) => t.output_tokens),
    }),
    cost: sum((t) => t.cost) ?? r.cost_usd ?? null,
    // From its first request to its end (both µs); none while it runs, nor for a backfilled one, which ends when it began.
    ms: !r.running && r.ended_at != null && r.ended_at > r.asked_at ? (r.ended_at - r.asked_at) / 1000 : null,
    at: r.asked_at,
    person: r.user,
    helped: r.helped,
    advice: { held: r.arm === "holdout", notes: r.notes },
    running: r.running,
  };
}

export function rowOfOtel(
  t: OtelListed,
  fb: FeedbackCounts | undefined,
  auto: TRow["auto"],
  running: boolean,
): TRow {
  const spec = specOf(t.kind);
  const facts = factsOfListed(t);
  const title = spec.title(facts);
  const tokens = t.input_tokens == null ? null : t.input_tokens + (t.output_tokens ?? 0);
  return {
    key: otelId(t.trace_id),
    what: "otel",
    traceId: t.trace_id,
    name: redact(title || t.root || "(no root span)"),
    // Its root span, where its title says something else.
    sub: title && t.root && t.root !== title ? t.root : "",
    type: spec.label,
    chip: true,
    dataKind: spec.kind,
    status: statusOf(running, t.errors, !!t.failed, t.unfinished === true),
    fb,
    auto,
    calls: t.calls ?? null,
    cached: t.cached || undefined,
    tools: t.tools ?? null,
    tokens,
    input: t.input_tokens ?? null,
    output: t.input_tokens == null ? null : (t.output_tokens ?? 0),
    models: t.models ?? [],
    cost: t.cost || null,
    ms: running ? null : t.duration_ms,
    at: Date.parse(t.started_at) * 1000,
    person: t.service,
    running,
  };
}

export function rowOfGroup(
  session: string,
  traces: OtelListed[],
  fb: FeedbackCounts | undefined,
  running: ReadonlySet<string> = new Set(),
): TRow {
  const live = traces.some((t) => running.has(t.trace_id));
  const sum = (of: (t: OtelListed) => number | null | undefined) => {
    const said = traces.map(of).filter((x): x is number => x != null);
    return said.length ? said.reduce((a, b) => a + b, 0) : null;
  };
  const tokens = sum((t) => (t.input_tokens == null ? null : t.input_tokens + (t.output_tokens ?? 0)));
  const services = [...new Set(traces.map((t) => t.service))];
  return {
    key: otelSessionId(session),
    what: "group",
    name: `Session ${session}`,
    sub: plural(traces.length, "trace"),
    type: "Session",
    chip: true,
    status: statusOf(
      live,
      traces.reduce((a, t) => a + t.errors, 0),
      traces.some((t) => t.failed),
      traces.some((t) => t.unfinished === true),
    ),
    fb,
    calls: sum((t) => t.calls),
    cached: sum((t) => t.cached) || undefined,
    tools: sum((t) => t.tools),
    tokens,
    input: sum((t) => t.input_tokens),
    output: sum((t) => (t.input_tokens == null ? null : (t.output_tokens ?? 0))),
    models: [...new Set(traces.flatMap((t) => t.models ?? []))],
    cost: sum((t) => t.cost) || null,
    ms: sum((t) => t.duration_ms),
    at: Date.parse(traces[0]!.started_at) * 1000,
    person: services[0],
    sessionTraces: traces.length,
  };
}

// The columns.

export type ColId =
  | "name"
  | "person"
  | "type"
  | "status"
  | "model"
  | "cost"
  | "advice"
  | "duration"
  | "calls"
  | "tools"
  | "tokens"
  | "helped"
  | "started";

type Col = {
  id: ColId;
  label: string;
  tip?: string;
  /** Its width in the grid. */
  w: string;
  num?: boolean;
  /** Always shown: not in the Columns menu. */
  fixed?: boolean;
  /** Shown until the reader says otherwise: always, in everyone's list, or where sessions are listed. */
  def: boolean | "who" | "sessions";
  /** Hidden when the row stacks beside an open trace. */
  wideOnly?: boolean;
  key?: (r: TRow) => number | string | null;
};

const TONES: Tone[] = ["bad", "warn", "run", "none", "ok"];

export const COLS: Col[] = [
  { id: "name", label: "Name", w: "minmax(240px, 3fr)", fixed: true, def: true, key: (r) => r.name.toLowerCase() },
  { id: "helped", label: "Helped", tip: "How many later sessions of other people were helped by advice learned from it", w: "84px", num: true, def: false, key: (r) => r.helped ?? null },
  { id: "status", label: "Status", tip: "How it went: Running; Failed (its top span failed); errors, recovered (a step failed, the run still finished); a session's outcome", w: "minmax(112px, 0.9fr)", def: true, key: (r) => TONES.indexOf(r.status.tone) },
  { id: "person", label: "Triggered by", tip: "Who or what started it: a person, or the service of the agent or job that sent the trace", w: "minmax(144px, 1fr)", def: true, wideOnly: true, key: (r) => r.person?.toLowerCase() ?? null },
  { id: "model", label: "Model", tip: "The model its calls were made with; the busiest first where there were several", w: "minmax(110px, 1fr)", def: true, key: (r) => r.models[0]?.toLowerCase() ?? null },
  { id: "calls", label: "Calls", tip: "Its model calls: each step an agent took. Not the person's messages.", w: "76px", num: true, def: true, key: (r) => r.calls },
  { id: "tokens", label: "Tokens", tip: "Every token of its model calls, in (prompts, cached reads included) and out (replies, under it); sorted by the two together", w: "minmax(160px, 1fr)", num: true, def: true, wideOnly: true, key: (r) => r.tokens },
  { id: "duration", label: "Time taken", tip: "How long it ran: a trace from its first span to its last; a session from its first request to its end", w: "108px", num: true, def: true, wideOnly: true, key: (r) => r.ms },
  { id: "cost", label: "Cost", w: "76px", num: true, def: true, key: (r) => r.cost },
  { id: "type", label: "Type", tip: "An OpenTelemetry trace's type; a session's topic", w: "minmax(96px, 0.8fr)", def: false, wideOnly: true, key: (r) => r.type.toLowerCase() },
  { id: "tools", label: "Tools", tip: "Tool runs", w: "56px", num: true, def: false, wideOnly: true, key: (r) => r.tools },
  { id: "advice", label: "Advice", tip: "The advice a session was given", w: "72px", def: "sessions", wideOnly: true },
  { id: "started", label: "Started", w: "108px", num: true, fixed: true, def: true, key: (r) => r.at },
];

export type Sort = { by: ColId; desc: boolean };
const NEWEST: Sort = { by: "started", desc: true };
const HELPFUL: Sort = { by: "helped", desc: true };
// v3: Type is said under each name, so its column starts hidden again; a browser that kept old choices starts here.
const KEY = "studio.traces.columns.v3";

/** The columns the reader shows (kept in this browser) and the order the rows are sorted in: newest first, or with
 * `helped`, by how many later sessions each helped, a column only such a list has. */
export function useTableView(who: boolean, sessions: boolean, helped = false) {
  const first = helped ? HELPFUL : NEWEST;
  const [said, setSaid] = useState<Partial<Record<ColId, boolean>>>(() => {
    try {
      return JSON.parse(localStorage.getItem(KEY) || "{}") as Partial<Record<ColId, boolean>>;
    } catch {
      return {};
    }
  });
  useEffect(() => {
    try {
      localStorage.setItem(KEY, JSON.stringify(said));
    } catch {
      // A browser that keeps nothing shows the defaults next time.
    }
  }, [said]);
  const byDefault = (c: Col) => (c.def === "who" ? who : c.def === "sessions" ? sessions : c.def);
  const isOn = (c: Col) => c.id === "helped" ? helped : c.fixed || (said[c.id] ?? byDefault(c));
  const [sort, setSort] = useState<Sort>(first);
  useEffect(() => setSort(first), [first]);
  return {
    cols: COLS.filter(isOn),
    menu: COLS.filter((c) => !c.fixed && c.id !== "helped").map((c) => ({ c, on: isOn(c) })),
    toggle: (id: ColId) => setSaid((s) => ({ ...s, [id]: !isOn(COLS.find((c) => c.id === id)!) })),
    reset: () => setSaid({}),
    sort,
    sorted: sort.by !== first.by || sort.desc !== first.desc,
    sortBy: (id: ColId) =>
      // A number sorts largest first; words, and Status (worst first), from the top.
      setSort((s) => (s.by === id ? { by: id, desc: !s.desc } : { by: id, desc: !!COLS.find((c) => c.id === id)?.num })),
    unsort: () => setSort(first),
  };
}
export type TableView = ReturnType<typeof useTableView>;

/** The grid the header and every row lay out on: the tick box's gutter, then each column shown. */
export const gridOf = (cols: Col[]) => ({ "--lv-cols": cols.map((c) => c.w).join(" ") }) as React.CSSProperties;

/** Rows in the order asked; an unsaid value always last, ties as they were. */
export function sortRows<T>(rows: T[], rowOf: (x: T) => TRow, sort: Sort): T[] {
  const col = COLS.find((c) => c.id === sort.by);
  if (!col?.key || (sort.by === NEWEST.by && sort.desc)) return rows;
  const k = col.key;
  return rows
    .map((x, i) => ({ x, i, v: k(rowOf(x)) }))
    .sort((a, b) => {
      if (a.v == null || b.v == null) return a.v == null ? (b.v == null ? a.i - b.i : 1) : -1;
      const d = a.v < b.v ? -1 : a.v > b.v ? 1 : 0;
      return (sort.desc ? -d : d) || a.i - b.i;
    })
    .map((e) => e.x);
}

/** The table's header: listKit's `ListHead`, each column sortable by its value where it has one. */
export function TableHead({ view }: { view: TableView }) {
  return (
    <ListHead
      cols={view.cols.map((c) => ({ id: c.id, label: c.label, num: c.num, tip: c.tip, sortable: !!c.key }))}
      sort={{ by: view.sort.by, desc: view.sort.desc, sortBy: view.sortBy }}
    />
  );
}

function FeedbackBadge({ fb }: { fb?: FeedbackCounts }) {
  const badge = badgeOf(fb);
  if (!badge) return null;
  return (
    <span className={`trs-fb${badge.wrong ? " trs-fb-wrong" : ""}`} data-feedback={badge.wrong ? "wrong" : "any"}>
      {badge.text}
    </span>
  );
}

const dash = <span className="ap-muted">—</span>;
const n = (v: number | null, f: (v: number) => string = (v) => v.toLocaleString()) => (v == null ? dash : f(v));

function Cell({ c, r }: { c: Col; r: TRow }) {
  const cls = `lv-c${c.wideOnly ? " lv-c-t" : ""}${c.num ? " lv-c-num" : ""}`;
  switch (c.id) {
    case "person":
      return (
        <span className={`${cls} ap-muted trc-who`} title={r.person}>
          {r.person ?? ""}
        </span>
      );
    case "type":
      return (
        <span className={cls} title={r.type}>
          {r.chip ? <span className="lv-chip trs-type">{r.type}</span> : <span className="ap-muted">{r.type}</span>}
        </span>
      );
    case "status":
      // Only what needs a look is said: a run that went fine is left blank, so failures stand out down the column.
      if (r.status.tone === "ok" && !r.fb && !r.auto) return <span className={cls} aria-label="OK" />;
      return (
        <span className={`${cls} tt-status`} data-tone={r.status.tone}>
          <span className="tt-dot" aria-hidden />
          <span className="tt-status-t">{r.status.text}</span>
          <FeedbackBadge fb={r.fb} />
          {r.auto && (
            <span
              className="trs-auto"
              data-auto={r.auto.hits}
              title={`Found by the scoring rules as it was stored: ${Object.entries(r.auto.rules)
                .map(([k, v]) => `${k} ×${v}`)
                .join(", ")}`}
            >
              auto · {Object.keys(r.auto.rules).join(", ")}
            </span>
          )}
        </span>
      );
    case "model":
      return <span className={`${cls} tt-model`}>{r.models.length ? <ModelMark models={r.models} /> : dash}</span>;
    case "cost":
      return <span className={`${cls} tt-cost`}>{r.cost ? money(r.cost) : dash}</span>;
    case "helped":
      return <span className={cls}>{r.helped != null ? r.helped.toLocaleString() : dash}</span>;
    case "advice":
      return (
        <span className={cls}>
          {!r.advice ? (
            dash
          ) : r.advice.held ? (
            <span className="lv-tag">Held out</span>
          ) : !r.advice.notes.length ? (
            <span className="ap-muted">None</span>
          ) : (
            <span className="lv-tag lv-tag-team" title={r.advice.notes.map(topicName).join("\n")}>
              {plural(r.advice.notes.length, "note")}
            </span>
          )}
        </span>
      );
    case "duration":
      return <span className={cls}>{n(r.ms, ms)}</span>;
    case "calls":
      return r.cached ? (
        <span
          className={`${cls} tt-tokens`}
          title={`${plural(r.cached, "call")} answered from a cache: an answer an earlier call made, served again. No model ran, so their tokens aren't counted.`}
        >
          <span className="tt-big">{n(r.calls)}</span>
          <span className="tt-small">{r.cached.toLocaleString()} cached</span>
        </span>
      ) : (
        <span className={cls}>{n(r.calls)}</span>
      );
    case "tools":
      return <span className={cls}>{n(r.tools)}</span>;
    case "tokens":
      return (
        <span
          className={`${cls} tt-tokens`}
          title={r.input != null ? `${r.input.toLocaleString()} in · ${(r.output ?? 0).toLocaleString()} out` : undefined}
        >
          {r.tokens == null && r.input == null ? (
            dash
          ) : (
            <>
              <span className="tt-big">{count(r.tokens ?? (r.input ?? 0) + (r.output ?? 0))}</span>
              {r.input != null && (
                <span className="tt-small">{count(r.output ?? 0)} out</span>
              )}
            </>
          )}
        </span>
      );
    default:
      return null;
  }
}

/** A row beside an open trace: what a reader debugging picks the next one by (how it went, the model, its calls,
 * tokens, time and cost), whichever columns the table shows. Running and Failed are said by the flag beside the name. */
function Stacked({ r }: { r: TRow }) {
  const said = r.status.tone !== "ok" && r.status.tone !== "bad" && r.status.tone !== "run";
  const parts: ReactNode[] = [];
  if (r.models.length) parts.push(<ModelMark key="m" models={r.models} compact />);
  if (r.calls != null) parts.push(<span key="c">{plural(r.calls, "call")}</span>);
  if (r.tokens != null)
    parts.push(
      <span key="t" title={r.input != null ? `${r.input.toLocaleString()} in · ${(r.output ?? 0).toLocaleString()} out` : undefined}>
        {count(r.tokens)} <span className="tt-unit">tok</span>
      </span>,
    );
  if (r.ms != null) parts.push(<span key="d">{ms(r.ms)}</span>);
  if (r.cost) parts.push(<span key="$" className="tt-s-cost">{money(r.cost)}</span>);
  return (
    <span className="tt-stack">
      {said && (
        <span className="tt-status" data-tone={r.status.tone}>
          <span className="tt-dot" aria-hidden />
          <span className="tt-status-t">{r.status.text}</span>
        </span>
      )}
      <span className="tt-s-figs">{parts}</span>
    </span>
  );
}

/** How far the list's largest run goes, so a card can draw each figure against it. */
export type Scale = { cost: number; tokens: number; ms: number };
export function scaleOf(rows: TRow[]): Scale {
  const max = (f: (r: TRow) => number | null) => Math.max(0, ...rows.map((r) => f(r) ?? 0));
  return { cost: max((r) => r.cost), tokens: max((r) => r.tokens), ms: max((r) => r.ms) };
}
/** The fields a card beside an open trace can show under its name (the Metadata tab), and those it shows at first:
 * how it went and how much work it was. Cost and tokens are in the trace. */
export const CARD_FIELDS: MetaField[] = [
  { id: "outcome", label: "Outcome" },
  { id: "who", label: "Triggered by" },
  { id: "task", label: "Task" },
  { id: "tools", label: "Tool calls" },
  { id: "failed", label: "Failed calls" },
  { id: "calls", label: "Model calls" },
  { id: "time", label: "Time taken" },
  { id: "model", label: "Model" },
  { id: "tokens", label: "Tokens" },
  { id: "cost", label: "Cost" },
  { id: "advice", label: "Advice" },
];
export const CARD_DEFAULTS = ["outcome", "who", "tools", "failed", "time"];

/** The row beside an open trace: its name and when, then the fields picked in Metadata that fit. */
function Card({ r, meta }: { r: TRow; scale?: Scale; meta?: Set<string> }) {
  const has = (id: string) => (meta ? meta.has(id) : CARD_DEFAULTS.includes(id));
  const context = [
    has("who") ? r.person?.split("@")[0] : "",
    has("task") ? [r.type !== "—" ? r.type : "", r.sub].filter(Boolean).join(" · ") : "",
  ].filter(Boolean);
  const figs: ReactNode[] = [];
  if (has("model") && r.models.length) figs.push(<ModelMark key="m" models={r.models} compact />);
  if (has("tools") && r.tools != null) figs.push(<span key="t">{plural(r.tools, "tool")}</span>);
  if (has("failed") && (r.errors ?? 0) > 0) figs.push(<span key="f" className="tc-err">{r.errors} failed</span>);
  if (has("calls") && r.calls != null) figs.push(<span key="c">{plural(r.calls, "call")}</span>);
  if (has("time") && r.ms != null) figs.push(<span key="d">{ms(r.ms)}</span>);
  if (has("tokens") && r.tokens != null)
    figs.push(
      <span key="k">
        {count(r.tokens)} <span className="tt-unit">tok</span>
      </span>,
    );
  if (has("cost") && r.cost) figs.push(<span key="$">{money(r.cost)}</span>);
  if (has("advice") && r.advice)
    figs.push(
      <span key="a">{r.advice.held ? "held out" : r.advice.notes.length ? plural(r.advice.notes.length, "note") : "no advice"}</span>,
    );
  const outcome = has("outcome");
  return (
    <span className="tc" data-tone={r.status.tone}>
      <span className="tc-top">
        <span className="tc-name">{r.name}</span>
        <span className="tc-ago" title={when(r.at)}>
          {since(r.at)}
        </span>
      </span>
      {context.length > 0 && <span className="tc-sub">{context.join(" · ")}</span>}
      {(outcome || figs.length > 0) && (
        <span className="tc-line">
          {outcome && (
            <span className="tc-status" data-tone={r.status.tone}>
              <span className="tt-dot" aria-hidden />
              {r.status.text}
            </span>
          )}
          {figs.length > 0 && (
            <span className="tc-shape">
              {figs.map((f, i) => (
                <span key={i} className="tc-fig">
                  {f}
                </span>
              ))}
            </span>
          )}
        </span>
      )}
    </span>
  );
}

/** What a reader may do to a row's session from the list (its More menu): delete it. */
export type RowAction = { label: string; sub?: string; danger?: boolean; run: () => void };

/** A row's More menu: closed by a pick, Escape or a click outside. */
function RowMore({ actions }: { actions: RowAction[] }) {
  const [open, setOpen] = useState(false);
  const root = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!open) return;
    const away = (e: MouseEvent) => {
      if (!(e.target instanceof Node && root.current?.contains(e.target))) setOpen(false);
    };
    const esc = (e: KeyboardEvent) => e.key === "Escape" && setOpen(false);
    document.addEventListener("mousedown", away);
    document.addEventListener("keydown", esc);
    return () => {
      document.removeEventListener("mousedown", away);
      document.removeEventListener("keydown", esc);
    };
  }, [open]);
  return (
    <div className="tt-more" data-open={open || undefined} ref={root}>
      <button
        type="button"
        className="tt-more-btn"
        aria-haspopup="menu"
        aria-expanded={open}
        aria-label="More actions"
        title="More actions"
        onClick={() => setOpen((o) => !o)}
      >
        <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden>
          <path d="M3 8h.4 M7.8 8h.4 M12.6 8h.4" stroke="currentColor" strokeWidth="2.6" strokeLinecap="round" />
        </svg>
      </button>
      {open && (
        <div className="tt-more-menu" role="menu">
          {actions.map((a) => (
            <button
              key={a.label}
              type="button"
              role="menuitem"
              className="tt-more-item"
              data-danger={a.danger || undefined}
              onClick={() => {
                setOpen(false);
                a.run();
              }}
            >
              {a.label}
              {a.sub && <span className="tt-more-sub">{a.sub}</span>}
            </button>
          ))}
        </div>
      )}
    </div>
  );
}

/** A row: a button that opens it, its cells in the columns shown; on one that went wrong, a way to fix it; and,
 * where the reader may delete it, a More menu. */
export function TableRow({
  r,
  view,
  on,
  scale,
  meta,
  pick,
  actions,
}: {
  r: TRow;
  view: TableView;
  on: boolean;
  /** The fields its card shows beside an open trace (Metadata). */
  meta?: Set<string>;
  /** The list's largest figures, for a card's bars. */
  scale?: Scale;
  pick: () => void;
  /** What the reader may do to it from the list; none, no menu. */
  actions?: RowAction[];
}) {
  const [sending, setSending] = useState(false);
  const cells = view.cols.filter((c) => c.id !== "name" && c.id !== "started");
  const wrong = r.status.tone === "bad" || r.status.tone === "warn";
  const saved = useSaved();
  return (
    <li className="tt-row" data-wrong={wrong || undefined} data-more={(actions?.length && !saved) || undefined}>
      <button
        className={`lv-item tt-item${r.what !== "session" ? " trs-otel" : ""}${r.what === "group" ? " trs-session" : ""}${on ? " on" : ""}`}
        aria-current={on || undefined}
        data-running={r.running || undefined}
        data-trace={r.key}
        data-trace-kind={r.dataKind}
        data-session-traces={r.sessionTraces}
        onClick={pick}
      >
        <span className="lv-item-top">
          <span className="lv-item-title" title={r.name}>
            <span className="tt-name">{r.name}</span>
            {/* Only what needs a look is flagged: a run under way, one that failed, a session that went wrong. */}
            {r.status.tone === "run" ? (
              <span className="tt-flag" data-tone="run">Running</span>
            ) : r.status.tone === "bad" ? (
              <span className="tt-flag" data-tone="bad" title={r.status.text}>
                {r.what === "session" ? "Went wrong" : "Failed"}
              </span>
            ) : null}
            {(r.type !== "—" || r.sub) && (
              <span className="tt-ctx">{[r.type !== "—" ? r.type : "", r.sub].filter(Boolean).join(" · ")}</span>
            )}
          </span>
          <span className="lv-item-ago" title={when(r.at)}>
            {since(r.at)}
          </span>
        </span>
        <span className="lv-item-meta">
          {cells.map((c) => (
            <Cell key={c.id} c={c} r={r} />
          ))}
        </span>
        <Stacked r={r} />
        <Card r={r} scale={scale} meta={meta} />
      </button>
      {wrong && !saved && (
        <button
          type="button"
          className="tt-fix"
          title="Hand this trace to Claude Code to find the cause and fix it"
          onClick={() => setSending(true)}
        >
          <img src={CLAUDE_ICON} alt="" width={14} height={14} />
          Fix with Claude
        </button>
      )}
      {!!actions?.length && !saved && <RowMore actions={actions} />}
      {sending && <SendToAgent briefs={[briefOfRow(r)]} onClose={() => setSending(false)} />}
    </li>
  );
}

/** The columns a reader can show or hide, as the Filter dialog's Columns tab lists them, and Reset. */
export function ColumnsList({ view }: { view: TableView }) {
  return (
    <>
      <div className="tt-cols-top">
        <span className="ap-muted">Shown in the table. Beside an open trace, each row keeps its own summary.</span>
        <button type="button" className="ap-link" onClick={view.reset}>
          Reset
        </button>
      </div>
      {view.menu.map(({ c, on }) => (
        <label key={c.id} className="tt-cols-item">
          <input type="checkbox" checked={on} onChange={() => view.toggle(c.id)} />
          {c.label}
        </label>
      ))}
    </>
  );
}
