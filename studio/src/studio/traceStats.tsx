// The reader's own sessions with an agent as numbers (Traces.tsx's `mine` view, from `/browse {op:
// "agent_sessions"}`): tiles over the window, each with its days as bars, then a table of the sessions, each
// opening to what its models cost and the advice it was handed. A figure nothing has said yet reads "—" with why,
// never 0: a new memory has sessions before it has outcomes, usage or a holdout to compare.
import "./traces.css";
import { Fragment, useEffect, useState } from "react";
import { when } from "../memory/format";
import { WentChip } from "./sessionTable";
import { TraceTimeline } from "./traceTimeline";
import { noUsageNote, openingNote, type Step } from "./traceSteps";

export type Named = { key: string; category: string; situation: string };
export type Arm = { sessions: number; with_outcome: number; went_well: number };
export type ModelUse = {
  input: number;
  cache_write: number;
  cache_read: number;
  output: number;
  calls: number;
  cost_usd: number | null;
};
export type AgentRow = {
  id: string;
  /** Whose it is, in everyone's list (`whose: "all"`). */
  user?: string;
  title: string;
  asked_at: number;
  arm: "advice" | "holdout";
  notes: Named[];
  kind?: Named | null;
  outcome?: "went_well" | "went_wrong" | "none";
  outcome_by?: string | null;
  running?: boolean;
  automated?: boolean;
  harness?: string | null;
  backfilled?: boolean;
  repo?: string | null;
  prs?: number;
  episode_id?: string | null;
  tool_calls?: number | null;
  /** Of its tool calls, those that failed; none from a client before it counted them. */
  tool_errors?: number | null;
  tools?: Record<string, { calls: number; errors: number }> | null;
  turns?: number | null;
  tokens?: number | null;
  cost_usd?: number | null;
  priced?: boolean | null;
  models?: Record<string, ModelUse> | null;
};
export type Totals = {
  sessions: number;
  with_outcome?: number;
  went_well?: number;
  with_usage?: number;
  priced?: number;
  cost_usd?: number | null;
  tokens?: number;
  turns?: number;
  tool_calls?: number;
  /** The tool calls of the sessions whose client counted failures, and how many failed. */
  tool_calls_checked?: number;
  tool_errors?: number;
  advice: Arm;
  holdout: Arm;
};
export type Day = {
  day: string | null;
  sessions: number;
  with_outcome: number;
  went_well: number;
  with_usage: number;
  priced: number;
  cost_usd: number | null;
  tool_calls: number;
  tool_calls_checked?: number;
  tool_errors?: number;
};

/** The fewest sessions with an outcome, in each arm, before the two are set beside each other. */
export const COMPARE_MIN = 3;

const pct = (a: number, b: number) => `${Math.round((100 * a) / b)}%`;

/** Dollars as a person reads them: cents under $10, whole dollars past it. */
export function money(usd: number): string {
  if (usd > 0 && usd < 0.01) return "<$0.01";
  return usd < 10 ? `$${usd.toFixed(2)}` : `$${Math.round(usd).toLocaleString()}`;
}

/** A count as a person reads it: 2.1M, 870k, 940. */
export function count(n: number): string {
  if (n >= 1e9) return `${(n / 1e9).toFixed(1)}B`;
  if (n >= 1e6) return `${(n / 1e6).toFixed(1)}M`;
  if (n >= 1e4) return `${Math.round(n / 1e3)}k`;
  return n.toLocaleString();
}

/** How long ago, as a table's narrow column says it: 12m, 18h, 3d, 5w. */
function since(us: number): string {
  const m = Math.max(0, (Date.now() * 1000 - us) / 60e6);
  if (m < 60) return `${Math.max(1, Math.round(m))}m`;
  if (m < 48 * 60) return `${Math.round(m / 60)}h`;
  if (m < 14 * 1440) return `${Math.round(m / 1440)}d`;
  return `${Math.round(m / 10080)}w`;
}

const perDay = (n: number, days: number) => {
  const x = n / days;
  return x >= 10 || x === 0 ? Math.round(x).toLocaleString() : x.toFixed(1);
};

/** A day's bars; a day with nothing to say is a stub, the last day is the one lit. */
function Bars({ values, label }: { values: (number | null)[]; label: string }) {
  const max = Math.max(0, ...values.map((v) => v ?? 0));
  return (
    <span className="trs-bars" role="img" aria-label={label}>
      {values.map((v, i) => (
        <span
          key={i}
          className={v === null ? "trs-bar trs-bar-none" : i === values.length - 1 ? "trs-bar trs-bar-last" : "trs-bar"}
          style={{
            height: v === null || max === 0 ? undefined : `${Math.max(6, (100 * v) / max)}%`,
          }}
        />
      ))}
    </span>
  );
}

type Tile = {
  label: string;
  value: string;
  small: string;
  /** What the small line reads as: better, worse, or neither. */
  tone?: "ok" | "bad";
  bars?: React.ReactNode;
  title?: string;
};

/** The tiles over the window: sessions a day, how many went well, spend a session, tool calls a session, and sessions
 * given advice against those held out (once there are enough of each). */
export function StatTiles({ totals: t, days, byDay }: { totals: Totals; days: number; byDay: Day[] }) {
  const withOutcome = t.with_outcome ?? 0;
  const withUsage = t.with_usage ?? 0;
  const priced = t.priced ?? 0;
  // The window's days, oldest first, at most 30 bars: a 90-day window shows its last 30.
  const shown = byDay.slice(-30);
  const tiles: (Tile | null)[] = [
    {
      label: "Sessions / day",
      value: perDay(t.sessions, days),
      small: `${t.sessions.toLocaleString()} in ${days} days`,
      bars: <Bars values={shown.map((d) => d.sessions)} label="Sessions each day" />,
    },
    withOutcome
      ? {
          label: "Went well",
          value: pct(t.went_well ?? 0, withOutcome),
          small: `of ${withOutcome.toLocaleString()} with an outcome`,
          bars: (
            <Bars
              values={shown.map((d) => (d.with_outcome ? d.went_well / d.with_outcome : null))}
              label="Share that went well each day"
            />
          ),
          title: "Settled by what became of its pull requests, the person's rating, or how they answered its requests.",
        }
      : { label: "Went well", value: "—", small: "no outcome settled yet" },
    // A session's spend, over the sessions priced: a day's average would spread a few priced sessions over the whole
    // window (most sessions send no usage), and read far below what one session costs.
    priced && t.cost_usd != null
      ? {
          label: "Spend / session",
          value: money(t.cost_usd / priced),
          small: `${money(t.cost_usd)} over ${priced.toLocaleString()} priced ${priced === 1 ? "session" : "sessions"}`,
          bars: (
            <Bars
              values={shown.map((d) => (d.priced && d.cost_usd != null ? d.cost_usd / d.priced : null))}
              label="Spend a session each day"
            />
          ),
          title: `At list price, over the ${priced.toLocaleString()} sessions whose usage was sent and priced.`,
        }
      : {
          label: "Spend / session",
          value: "—",
          small: withUsage ? "no model with a list price" : "no usage sent yet",
        },
    t.tool_calls_checked
      ? {
          label: "Tool calls failed",
          value: `${((100 * (t.tool_errors ?? 0)) / t.tool_calls_checked).toFixed(1)}%`,
          small: `${(t.tool_errors ?? 0).toLocaleString()} of ${t.tool_calls_checked.toLocaleString()} calls`,
          bars: (
            <Bars
              values={shown.map((d) => (d.tool_calls_checked ? (d.tool_errors ?? 0) / d.tool_calls_checked : null))}
              label="Share of tool calls that failed each day"
            />
          ),
          title: "Over the sessions whose hook client counted failed calls.",
        }
      : withUsage
        ? {
            label: "Tool calls / session",
            value: perDay(t.tool_calls ?? 0, withUsage),
            small: `${count(Math.round((t.tokens ?? 0) / withUsage))} tokens a session`,
            bars: (
              <Bars
                values={shown.map((d) => (d.with_usage ? d.tool_calls / d.with_usage : null))}
                label="Tool calls a session each day"
              />
            ),
          }
        : {
            label: "Tool calls / session",
            value: "—",
            small: "no usage sent yet",
          },
    compare(t.advice, t.holdout),
  ];
  return (
    <dl className="trs-tiles">
      {tiles.flatMap((x) => (x ? [x] : [])).map((x) => (
        <div key={x.label} title={x.title}>
          <dt>{x.label}</dt>
          <dd>
            <span className="trs-fig">
              <span className="trs-value">{x.value}</span>
              <small className={x.tone ? `trs-${x.tone}` : undefined}>{x.small}</small>
            </span>
            {x.bars}
          </dd>
        </div>
      ))}
    </dl>
  );
}

/** Sessions given advice against those held out: how many of each went well, once each arm has enough. Until then, no
 * tile: a dash would say only that there is nothing to compare yet. */
function compare(a: Arm, h: Arm): Tile | null {
  const label = "Advice vs held out";
  if (a.with_outcome < COMPARE_MIN || h.with_outcome < COMPARE_MIN) return null;
  const ra = a.went_well / a.with_outcome;
  const rh = h.went_well / h.with_outcome;
  return {
    label,
    value: `${Math.round(100 * ra)}% vs ${Math.round(100 * rh)}%`,
    small: "went well",
    tone: ra > rh ? "ok" : ra < rh ? "bad" : undefined,
    title: `Given advice: ${a.went_well} of ${a.with_outcome} went well. Held out: ${h.went_well} of ${h.with_outcome}.`,
  };
}

const topicName = (k: Named) => k.situation || k.category || k.key;

function Outcome({ r }: { r: AgentRow }) {
  if (r.running) return <WentChip went="open" />;
  if (r.outcome === "went_well") return <WentChip went={true} />;
  if (r.outcome === "went_wrong") return <WentChip went={false} />;
  return <span className="ap-muted ap-small">—</span>;
}

function AdviceCell({ r }: { r: AgentRow }) {
  if (r.arm === "holdout") return <span className="lv-tag">Held out</span>;
  if (!r.notes.length) return <span className="ap-muted ap-small">None</span>;
  return (
    <span title={r.notes.map(topicName).join("\n")}>{r.notes.length === 1 ? "1 note" : `${r.notes.length} notes`}</span>
  );
}

const num = (n: number | null | undefined, f: (n: number) => string = (n) => n.toLocaleString()) =>
  n == null ? <span className="ap-muted">—</span> : f(n);

/** What a session's models used and cost, and how much of what they read came from the cache. */
function Models({ models }: { models: Record<string, ModelUse> }) {
  const list = Object.entries(models).sort((a, b) => (b[1].cost_usd ?? 0) - (a[1].cost_usd ?? 0));
  const read = list.reduce((s, [, m]) => s + m.input + m.cache_write + m.cache_read, 0);
  const cached = list.reduce((s, [, m]) => s + m.cache_read, 0);
  return (
    <div className="trs-detail-col">
      <span className="trs-label">Models</span>
      {list.map(([name, m]) => (
        <div key={name} className="trs-model">
          <span
            title={`${m.calls.toLocaleString()} calls · ${(m.input + m.cache_write + m.cache_read + m.output).toLocaleString()} tokens`}
          >
            {name}
          </span>
          <span className="trs-mono">{m.cost_usd == null ? "unpriced" : money(m.cost_usd)}</span>
        </div>
      ))}
      {read > 0 && <span className="ap-muted ap-small">{pct(cached, read)} of input read from the cache</span>}
    </div>
  );
}

/** A session's tools, most called first: calls, and how many failed. */
function Tools({ tools }: { tools: Record<string, { calls: number; errors: number }> }) {
  const list = Object.entries(tools).sort((a, b) => b[1].calls - a[1].calls);
  const rest = list.slice(5).reduce((n, [, t]) => n + t.calls, 0);
  return (
    <div className="trs-detail-col">
      <span className="trs-label">Tools</span>
      {list.slice(0, 5).map(([name, t]) => (
        <div key={name} className="trs-model">
          <span title={name}>{toolName(name)}</span>
          <span className="trs-mono">
            {t.calls}
            {t.errors > 0 && <span className="trs-err"> · {t.errors} failed</span>}
          </span>
        </div>
      ))}
      {rest > 0 && <span className="ap-muted ap-small">{`${rest} calls to ${list.length - 5} more`}</span>}
    </div>
  );
}

/** A tool as a person reads it: an MCP tool by its own name (`mcp__plugin_x_y__search_memory`: search_memory). */
const toolName = (t: string) => (t.startsWith("mcp__") ? t.split("__").slice(-1)[0] || t : t);

/** A session's steps as an opened row reads them: `opening`, where only its first message reached the memory. */
export type RowRead = { steps: Step[]; opening: boolean; endedBy?: string | null };

type Got = { steps?: Step[]; opening?: boolean; endedBy?: string | null; error?: boolean } | null;

/** A session's steps on one line, read when its row opens; a step picked opens the trace there. */
function RowSteps({ r, got, onStep }: { r: AgentRow; got: Got; onStep: (step: number) => void }) {
  const steps = got?.steps;
  // Advice the hooks handed with the first message has no step of its own: a dot on that message.
  const first = steps?.findIndex((s) => s.kind === "user") ?? -1;
  const given =
    steps && first >= 0 && r.arm !== "holdout" && r.notes.length
      ? new Map([[first, r.notes.map(topicName)]])
      : undefined;
  return (
    <div className="trs-detail-col trs-steps">
      <span className="trs-label">Steps</span>
      {!got ? (
        <span className="ap-muted ap-small">Reading the session…</span>
      ) : got.error ? (
        <span className="ap-muted ap-small">Its steps couldn't be read.</span>
      ) : got.opening ? (
        <span className="ap-muted ap-small">{openingNote(r.automated)}</span>
      ) : steps && steps.length > 1 ? (
        <TraceTimeline all={steps} breaks={[]} given={given} compact onPick={(i) => onStep(i + 1)} />
      ) : (
        <span className="ap-muted ap-small">
          {r.running ? "Still open: its steps show once it ends." : "No transcript was kept for this session."}
        </span>
      )}
    </div>
  );
}

function Detail({
  r,
  onTrace,
  read,
}: {
  r: AgentRow;
  onTrace: (step?: number) => void;
  read?: (id: string) => Promise<RowRead>;
}) {
  // The session as the opened row reads it: its steps, and how it ended (why it may show no usage).
  const [got, setGot] = useState<Got>(null);
  useEffect(() => {
    if (!read) return;
    let live = true;
    read(r.id).then(
      (s) => live && setGot(s),
      () => live && setGot({ error: true }),
    );
    return () => {
      live = false;
    };
  }, [r.id]);
  return (
    <div className="trs-detail">
      {read && <RowSteps r={r} got={got} onStep={onTrace} />}
      {r.models && Object.keys(r.models).length ? (
        <Models models={r.models} />
      ) : (
        <div className="trs-detail-col">
          <span className="trs-label">Models</span>
          <span className="ap-muted">
            {noUsageNote({ endedBy: got?.endedBy, running: r.running, automated: r.automated, harness: r.harness })}
          </span>
        </div>
      )}
      {r.tools && Object.keys(r.tools).length > 0 && <Tools tools={r.tools} />}
      <div className="trs-detail-col">
        <span className="trs-label">How it went</span>
        <span>
          {r.running
            ? "Still open."
            : r.outcome === "went_well"
              ? "Went well"
              : r.outcome === "went_wrong"
                ? "Went wrong"
                : "Nothing has said yet."}
          {r.outcome_by && r.outcome !== "none" ? `, by ${r.outcome_by}.` : r.outcome !== "none" ? "." : ""}
        </span>
        {(r.prs ?? 0) > 0 && (
          <span className="ap-muted ap-small">
            {r.prs === 1 ? "1 pull request" : `${r.prs} pull requests`}
            {r.repo ? ` in ${r.repo}` : ""}
          </span>
        )}
        {!r.prs && r.repo && <span className="ap-muted ap-small">In {r.repo}</span>}
      </div>
      <div className="trs-detail-col">
        <span className="trs-label">Advice</span>
        {r.arm === "holdout" ? (
          <span>Held out, to compare: {r.notes.length ? `${r.notes.length} withheld` : "none withheld"}.</span>
        ) : r.notes.length ? (
          <ul className="trs-notes">
            {r.notes.map((n) => (
              <li key={n.key}>{topicName(n)}</li>
            ))}
          </ul>
        ) : (
          <span className="ap-muted">None served.</span>
        )}
        <button type="button" className="ap-btn trs-open" onClick={() => onTrace()}>
          Open the full trace →
        </button>
      </div>
    </div>
  );
}

/** The sessions as a table, newest first; a row opens beneath itself to what it cost and the advice it had. */
export function TraceTable({
  rows,
  who = false,
  onTrace,
  readSteps,
}: {
  rows: AgentRow[];
  /** Whose each session is, a column of its own (everyone's list, no person picked). */
  who?: boolean;
  /** Opens a session's trace, at one of its steps (1-based) when one is picked. */
  onTrace: (id: string, step?: number) => void;
  /** Reads a session's steps, for the strip an opened row shows. */
  readSteps?: (id: string) => Promise<RowRead>;
}) {
  const [open, setOpen] = useState<string | null>(null);
  return (
    <table className="lv-table trs-table">
      <thead>
        <tr>
          <th className="trs-c-when">When</th>
          <th>Request</th>
          {who && <th className="trs-c-who">Person</th>}
          <th className="trs-c-topic">Topic</th>
          <th className="trs-c-outcome">Outcome</th>
          <th className="lv-num trs-c-turns" title="Model replies">
            Turns
          </th>
          <th className="lv-num trs-c-tools">Tools</th>
          <th className="lv-num trs-c-tokens">Tokens</th>
          <th className="lv-num trs-c-cost">Cost</th>
          <th className="trs-c-advice">Advice</th>
        </tr>
      </thead>
      <tbody>
        {rows.map((r) => {
          const on = open === r.id;
          return (
            <Fragment key={r.id}>
              <tr className={on ? "trs-row trs-row-open" : "trs-row"} onClick={() => setOpen(on ? null : r.id)}>
                <td className="ap-muted ap-small trs-when trs-c-when" title={when(r.asked_at)}>
                  {since(r.asked_at)}
                </td>
                <td className="trs-req">
                  <button
                    className="trs-req-btn"
                    aria-expanded={on}
                    title={r.title}
                    onClick={(e) => {
                      e.stopPropagation();
                      setOpen(on ? null : r.id);
                    }}
                  >
                    {r.title || "(no request)"}
                  </button>
                  {(r.automated || r.backfilled) && (
                    <span className="ap-muted ap-small"> · {r.automated ? "a script's" : "backfilled"}</span>
                  )}
                </td>
                {who && (
                  <td className="ap-muted ap-small trs-who trs-c-who" title={r.user}>
                    {r.user ?? ""}
                  </td>
                )}
                <td className="ap-muted ap-small trs-topic trs-c-topic" title={r.kind ? topicName(r.kind) : undefined}>
                  {r.kind ? topicName(r.kind) : "—"}
                </td>
                <td className="trs-c-outcome">
                  <Outcome r={r} />
                </td>
                <td className="lv-num trs-mono trs-c-turns">{num(r.turns)}</td>
                <td className="lv-num trs-mono trs-c-tools">{num(r.tool_calls)}</td>
                <td className="lv-num trs-mono trs-c-tokens">{num(r.tokens, count)}</td>
                <td className="lv-num trs-mono trs-c-cost">{num(r.cost_usd, money)}</td>
                <td className="trs-c-advice">
                  <AdviceCell r={r} />
                </td>
              </tr>
              {on && (
                <tr className="trs-detail-row">
                  <td colSpan={who ? 10 : 9}>
                    <Detail r={r} onTrace={(step) => onTrace(r.id, step)} read={readSteps} />
                  </td>
                </tr>
              )}
            </Fragment>
          );
        })}
      </tbody>
    </table>
  );
}

/** A kind of task the server found standing out in the window (`agent_sessions`' `insights`). */
export type Insight =
  | { type: "cost"; kind: Named; priced: number; median_usd: number; overall_median_usd: number }
  | {
      type: "went_wrong";
      kind: Named;
      with_outcome: number;
      went_well: number;
      overall: { with_outcome: number; went_well: number };
    }
  | { type: "no_advice"; kind: Named; sessions: number }
  | { type: "tool"; tool: string; calls: number; errors: number; overall: { calls: number; errors: number } };

function said(i: Insight, everyone = false): { tag: string; tone: string; title: string; line: string } {
  const topic = "kind" in i ? topicName(i.kind) : "";
  switch (i.type) {
    case "cost": {
      const x = i.median_usd / i.overall_median_usd;
      return {
        tag: "Cost",
        tone: "warn",
        title: `${topic} costs ${x >= 10 ? Math.round(x) : x.toFixed(1)}× the median session`,
        line: `${money(i.median_usd)} at the median over ${i.priced} sessions, against ${money(i.overall_median_usd)} for all of them.`,
      };
    }
    case "went_wrong":
      return {
        tag: "Goes wrong",
        tone: "bad",
        title: `${topic} goes wrong more often`,
        line: `${i.went_well} of ${i.with_outcome} went well, against ${pct(i.overall.went_well, i.overall.with_outcome)} of all ${everyone ? "" : "your "}sessions with an outcome.`,
      };
    case "tool":
      return {
        tag: "Tools",
        tone: "bad",
        title: `${toolName(i.tool)} fails 1 call in ${Math.max(1, Math.round(i.calls / i.errors))}`,
        line: `${i.errors} of its ${i.calls} calls failed, against ${pct(i.overall.errors, i.overall.calls)} of all tool calls.`,
      };
    case "no_advice":
      return {
        tag: "No advice",
        tone: "plain",
        title: `${topic} gets no advice yet`,
        line: `None of its ${i.sessions} sessions was handed a note: there may be something worth teaching here.`,
      };
  }
}

/** The kinds of task worth a look, each opening its sessions in the table below. */
export function Insights({
  list,
  onTopic,
  everyone = false,
}: {
  list: Insight[];
  onTopic: (key: string) => void;
  /** Counted over everyone's sessions, not the reader's own. */
  everyone?: boolean;
}) {
  if (!list.length) return null;
  return (
    <section className="trs-ins" aria-label="Worth a look">
      <h2>Worth a look</h2>
      <div className="trs-ins-grid">
        {list.map((i) => {
          const s = said(i, everyone);
          const body = (
            <>
              <span className={`trs-ins-tag trs-ins-${s.tone}`}>{s.tag}</span>
              <span className="trs-ins-title">{s.title}</span>
              <span className="ap-muted trs-ins-line">{s.line}</span>
            </>
          );
          // A tool is no topic: its card says so and opens nothing.
          return i.type === "tool" ? (
            <div key={i.type} className="trs-ins-card trs-ins-still">
              {body}
            </div>
          ) : (
            <button key={i.type} className="trs-ins-card" onClick={() => onTopic(i.kind.key)}>
              {body}
              <span className="trs-ins-go">Show its sessions</span>
            </button>
          );
        })}
      </div>
    </section>
  );
}
