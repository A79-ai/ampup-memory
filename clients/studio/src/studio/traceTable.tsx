// The Traces list as a table: each session, OpenTelemetry trace or session of traces as one row (`TRow`), under
// columns a reader picks and sorts (`useTableView`), each row with a tick box; what is ticked can be compared, added
// to a test set or review queue, or have its links copied (`SelectBar`). Wide, a row lines its cells up under the
// header; beside an open trace it stacks, as every list does (learned.css).
import "./trace-table.css";
import { useEffect, useRef, useState } from "react";
import { when } from "../memory/format";
import { otelId, otelSessionId, type OtelListed } from "./otelSteps";
import { badgeOf, type FeedbackCounts } from "./traceFeedback";
import { factsOfListed, specOf } from "./traceKinds";
import { failuresSaid } from "./traceModel";
import { count, money, since, type AgentRow, type Named } from "./traceStats";
import { AddToListForm, useCanAddToLists } from "./traceListsUi";
import type { ItemTarget } from "./traceLists";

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
  tools: number | null;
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


function statusOf(running: boolean, errors: number, failed: boolean): TRow["status"] {
  if (running) return { tone: "run", text: "Running" };
  if (failed) return { tone: "bad", text: errors ? cap(failuresSaid(errors, true)) : "Failed" };
  if (errors) return { tone: "warn", text: cap(failuresSaid(errors, false)) };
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
    name: r.title || "(no request)",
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
    name: title || t.root || "(no root span)",
    // Its root span, where its title says something else.
    sub: title && t.root && t.root !== title ? t.root : "",
    type: spec.label,
    chip: true,
    dataKind: spec.kind,
    status: statusOf(running, t.errors, !!t.failed),
    fb,
    auto,
    calls: t.calls ?? null,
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

export function rowOfGroup(session: string, traces: OtelListed[], fb: FeedbackCounts | undefined): TRow {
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
    status: statusOf(false, traces.reduce((a, t) => a + t.errors, 0), traces.some((t) => t.failed)),
    fb,
    calls: sum((t) => t.calls),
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
  { id: "name", label: "Name", w: "minmax(200px, 2.6fr)", fixed: true, def: true, key: (r) => r.name.toLowerCase() },
  { id: "person", label: "Triggered by", tip: "Who or what started it: a person, or the service of the agent or job that sent the trace", w: "minmax(144px, 1fr)", def: true, wideOnly: true, key: (r) => r.person?.toLowerCase() ?? null },
  { id: "type", label: "Type", tip: "An OpenTelemetry trace's type; a session's topic", w: "minmax(96px, 0.8fr)", def: true, wideOnly: true, key: (r) => r.type.toLowerCase() },
  { id: "model", label: "Model", tip: "The model its calls were made with; the busiest first where there were several", w: "minmax(110px, 1fr)", def: true, wideOnly: true, key: (r) => r.models[0]?.toLowerCase() ?? null },
  { id: "calls", label: "Turns", tip: "Its model calls: an agent's turns", w: "76px", num: true, def: true, wideOnly: true, key: (r) => r.calls },
  { id: "tokens", label: "Tokens", tip: "Tokens into its model calls (prompts, cached reads included) and out of them (replies); sorted by the two together", w: "minmax(160px, 1fr)", num: true, def: true, wideOnly: true, key: (r) => r.tokens },
  { id: "duration", label: "Time taken", tip: "How long it ran: a trace from its first span to its last; a session from its first request to its end", w: "108px", num: true, def: true, wideOnly: true, key: (r) => r.ms },
  { id: "cost", label: "Cost", w: "76px", num: true, def: true, key: (r) => r.cost },
  { id: "status", label: "Status", tip: "How it went: Running; Failed (its top span failed); errors, recovered (a step failed, the run still finished); a session's outcome", w: "minmax(112px, 0.9fr)", def: false, key: (r) => TONES.indexOf(r.status.tone) },
  { id: "tools", label: "Tools", tip: "Tool runs", w: "56px", num: true, def: false, wideOnly: true, key: (r) => r.tools },
  { id: "advice", label: "Advice", tip: "The advice a session was given", w: "72px", def: "sessions", wideOnly: true },
  { id: "started", label: "Started", w: "108px", num: true, fixed: true, def: true, key: (r) => r.at },
];

export type Sort = { by: ColId; desc: boolean };
const NEWEST: Sort = { by: "started", desc: true };
const KEY = "studio.traces.columns";

/** The columns the reader shows (kept in this browser) and the order the rows are sorted in (newest first). */
export function useTableView(who: boolean, sessions: boolean) {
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
  const isOn = (c: Col) => c.fixed || (said[c.id] ?? byDefault(c));
  const [sort, setSort] = useState<Sort>(NEWEST);
  return {
    cols: COLS.filter(isOn),
    menu: COLS.filter((c) => !c.fixed).map((c) => ({ c, on: isOn(c) })),
    toggle: (id: ColId) => setSaid((s) => ({ ...s, [id]: !isOn(COLS.find((c) => c.id === id)!) })),
    reset: () => setSaid({}),
    sort,
    sorted: sort.by !== NEWEST.by || sort.desc !== NEWEST.desc,
    sortBy: (id: ColId) =>
      // A number sorts largest first; words, and Status (worst first), from the top.
      setSort((s) => (s.by === id ? { by: id, desc: !s.desc } : { by: id, desc: !!COLS.find((c) => c.id === id)?.num })),
    unsort: () => setSort(NEWEST),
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

/** The sort mark: one arrow, the way the column is sorted; on a column not sorted by, a faint one on hover saying the
 * way a click would sort it. */
const Arrow = ({ up }: { up: boolean }) => (
  <svg className="tt-arrow" width="12" height="12" viewBox="0 0 12 12" aria-hidden>
    <path d={up ? "M6 2.5v7M3 5.5l3-3 3 3" : "M6 9.5v-7M3 6.5l3 3 3-3"} stroke="currentColor" strokeWidth="1.5" fill="none" strokeLinecap="round" strokeLinejoin="round" />
  </svg>
);

/** The header: a tick box for every row, then each column, the sortable ones as buttons. */
export function TableHead({
  view,
  all,
  some,
  flipAll,
}: {
  view: TableView;
  all: boolean;
  some: boolean;
  flipAll: () => void;
}) {
  return (
    <div className="lv-thead tt-head trs-tickable" role="row">
      <input
        type="checkbox"
        className="trs-tick tt-tick"
        checked={all}
        ref={(e) => {
          if (e) e.indeterminate = some && !all;
        }}
        onChange={flipAll}
        aria-label={all ? "Untick every row" : "Tick every row"}
      />
      {view.cols.map((c) => {
        const on = view.sort.by === c.id;
        return (
          <span
            key={c.id}
            role="columnheader"
            data-col={c.id}
            className={c.num ? "lv-c-num" : undefined}
            aria-sort={on ? (view.sort.desc ? "descending" : "ascending") : undefined}
            title={c.tip}
          >
            {c.key ? (
              <button
                type="button"
                className={`tt-sort${on ? " on" : ""}`}
                onClick={() => view.sortBy(c.id)}
              >
                <span className="tt-sort-t">{c.label}</span>
                <Arrow up={on ? !view.sort.desc : !c.num} />
              </button>
            ) : (
              c.label
            )}
          </span>
        );
      })}
    </div>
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
    case "model": {
      const [first, ...rest] = r.models;
      return (
        <span className={`${cls} tt-model`} title={r.models.join("\n") || undefined}>
          {first ? (
            <>
              {first}
              {rest.length > 0 && <span className="tt-more"> +{rest.length}</span>}
            </>
          ) : (
            dash
          )}
        </span>
      );
    }
    case "cost":
      return <span className={cls}>{r.cost ? money(r.cost) : dash}</span>;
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
      return <span className={cls}>{n(r.calls)}</span>;
    case "tools":
      return <span className={cls}>{n(r.tools)}</span>;
    case "tokens":
      return (
        <span
          className={`${cls} tt-tokens`}
          title={r.input != null ? `${r.input.toLocaleString()} in · ${(r.output ?? 0).toLocaleString()} out` : undefined}
        >
          {r.input != null ? (
            <>
              {count(r.input)} <span className="tt-unit">in</span> · {count(r.output ?? 0)} <span className="tt-unit">out</span>
            </>
          ) : (
            n(r.tokens, count)
          )}
        </span>
      );
    default:
      return null;
  }
}

/** A row: its tick box, then a button that opens it, its cells in the columns shown. */
export function TableRow({
  r,
  view,
  on,
  ticked,
  flip,
  pick,
}: {
  r: TRow;
  view: TableView;
  on: boolean;
  ticked: boolean;
  flip: (shift: boolean) => void;
  pick: () => void;
}) {
  const cells = view.cols.filter((c) => c.id !== "name" && c.id !== "started");
  return (
    <li className={`trs-tickable tt-row${ticked ? " trs-ticked" : ""}`}>
      <input
        type="checkbox"
        className="trs-tick tt-tick"
        checked={ticked}
        onChange={() => undefined}
        onClick={(e) => flip(e.shiftKey)}
        aria-label={`Tick ${r.name}`}
      />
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
            {r.sub && <span className="trs-otel-tag">{r.sub}</span>}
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
      </button>
    </li>
  );
}

/** The Columns menu: each column a reader can show or hide, and Reset. */
export function ColumnsMenu({ view }: { view: TableView }) {
  const [open, setOpen] = useState(false);
  const box = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!open) return;
    const away = (e: MouseEvent) => !box.current?.contains(e.target as Node) && setOpen(false);
    const esc = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.stopPropagation();
        setOpen(false);
      }
    };
    document.addEventListener("mousedown", away);
    document.addEventListener("keydown", esc, true);
    return () => {
      document.removeEventListener("mousedown", away);
      document.removeEventListener("keydown", esc, true);
    };
  }, [open]);
  return (
    <div className="tt-cols" ref={box}>
      <button type="button" className="ap-btn2 tt-cols-btn" aria-expanded={open} onClick={() => setOpen(!open)}>
        <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden>
          <path d="M2 3h12M2 8h12M2 13h12" stroke="currentColor" strokeWidth="1.4" fill="none" strokeLinecap="round" />
          <circle cx="5" cy="3" r="1.6" fill="var(--bg, #000)" stroke="currentColor" strokeWidth="1.4" />
          <circle cx="11" cy="8" r="1.6" fill="var(--bg, #000)" stroke="currentColor" strokeWidth="1.4" />
          <circle cx="7" cy="13" r="1.6" fill="var(--bg, #000)" stroke="currentColor" strokeWidth="1.4" />
        </svg>
        Columns
      </button>
      {open && (
        <div className="tt-cols-menu" role="menu" aria-label="Columns">
          <div className="tt-cols-top">
            <span>Columns</span>
            <button type="button" className="ap-link" onClick={view.reset}>
              Reset
            </button>
          </div>
          {view.menu.map(({ c, on }) => (
            <label key={c.id} className="tt-cols-item" role="menuitemcheckbox" aria-checked={on}>
              <input type="checkbox" checked={on} onChange={() => view.toggle(c.id)} />
              {c.label}
            </label>
          ))}
        </div>
      )}
    </div>
  );
}

const linkOf = (key: string) => `${location.origin}${location.pathname}#/conversation/${key}`;

/** What can be done with the rows ticked: a pill at the foot of the list, as the ticked rows' count and actions. */
export function SelectBar({
  rows,
  sortedNote,
  onCompare,
  onClear,
}: {
  rows: TRow[];
  /** Said where the list is sorted while more of it is still to be read. */
  sortedNote?: string;
  onCompare: (a: string, b: string) => void;
  onClear: () => void;
}) {
  const [panel, setPanel] = useState<"set" | "queue" | null>(null);
  const [said, setSaid] = useState("");
  const lists = useCanAddToLists();
  const traces = rows.filter((r) => r.traceId);
  const onlyTraces = traces.length === rows.length;
  useEffect(() => setSaid(""), [rows.length]);
  if (!rows.length) return null;
  const notTraces = onlyTraces ? undefined : "Only OpenTelemetry traces can be added to a list";
  const targets: ItemTarget[] = traces.map((r) => ({ trace_id: r.traceId! }));
  return (
    <div className="tt-bar-wrap">
      {panel && onlyTraces && (
        <div className="tt-bar-panel">
          <AddToListForm
            target={targets}
            what="trace"
            which={panel}
            onDone={(s) => {
              setPanel(null);
              setSaid(s);
            }}
            onCancel={() => setPanel(null)}
          />
        </div>
      )}
      <div className="tt-bar" role="toolbar" aria-label="Ticked rows" data-ticked={rows.length}>
        <span className="tt-bar-n">
          {plural(rows.length, "row")} ticked
          <button type="button" className="tt-bar-x" aria-label="Untick every row" title="Untick every row" onClick={onClear}>
            ×
          </button>
        </span>
        <span className="tt-bar-sep" aria-hidden />
        <button
          type="button"
          className="tt-bar-b"
          disabled={traces.length !== 2 || !onlyTraces}
          title={traces.length === 2 && onlyTraces ? "Open the two side by side" : "Tick exactly two OpenTelemetry traces to compare them"}
          onClick={() => onCompare(traces[0]!.key, traces[1]!.key)}
        >
          Compare
        </button>
        {lists && (
          <>
            <button type="button" className="tt-bar-b" disabled={!onlyTraces} title={notTraces} aria-pressed={panel === "set"} onClick={() => setPanel(panel === "set" ? null : "set")}>
              Add to test set…
            </button>
            <button type="button" className="tt-bar-b" disabled={!onlyTraces} title={notTraces} aria-pressed={panel === "queue"} onClick={() => setPanel(panel === "queue" ? null : "queue")}>
              Add to review queue…
            </button>
          </>
        )}
        <button
          type="button"
          className="tt-bar-b"
          onClick={() =>
            void navigator.clipboard.writeText(rows.map((r) => linkOf(r.key)).join("\n")).then(
              () => setSaid(rows.length === 1 ? "Link copied." : `${rows.length} links copied.`),
              () => setSaid("The browser refused to copy."),
            )
          }
        >
          Copy links
        </button>
        {(said || sortedNote) && <span className="tt-bar-said" role="status">{said || sortedNote}</span>}
      </div>
    </div>
  );
}
