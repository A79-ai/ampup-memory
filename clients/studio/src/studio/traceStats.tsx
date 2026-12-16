// The reader's own sessions with an agent as numbers (Traces.tsx's `mine` view, from `/browse {op:
// "agent_sessions"}`): tiles over the window, each with its days as bars, then the sessions as a list, each opening
// its trace beside it (Traces.tsx). A figure nothing has said yet reads "—" with why,
// never 0: a new memory has sessions before it has outcomes, usage or a holdout to compare.
import "./traces.css";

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
  /** The harness's own id for the conversation (Claude Code's session id): its OpenTelemetry traces name it too. */
  thread?: string | null;
  /** Whose it is, in everyone's list (`whose: "all"`). */
  user?: string;
  title: string;
  asked_at: number;
  /** When it ended (µs); none while it runs. */
  ended_at?: number | null;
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
  return usd < 10
    ? `$${usd.toFixed(2)}`
    : `$${Math.round(usd).toLocaleString()}`;
}

/** A count as a person reads it: 2.1M, 870k, 940. */
export function count(n: number): string {
  if (n >= 1e9) return `${(n / 1e9).toFixed(1)}B`;
  if (n >= 1e6) return `${(n / 1e6).toFixed(1)}M`;
  if (n >= 1e4) return `${Math.round(n / 1e3)}k`;
  return n.toLocaleString();
}

/** How long ago, as a table's narrow column says it: 12m, 18h, 3d, 5w. */
export function since(us: number): string {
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
          className={
            v === null
              ? "trs-bar trs-bar-none"
              : i === values.length - 1
                ? "trs-bar trs-bar-last"
                : "trs-bar"
          }
          style={{
            height:
              v === null || max === 0
                ? undefined
                : `${Math.max(6, (100 * v) / max)}%`,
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
export function StatTiles({
  totals: t,
  days,
  byDay,
}: {
  totals: Totals;
  days: number;
  byDay: Day[];
}) {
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
      bars: (
        <Bars values={shown.map((d) => d.sessions)} label="Sessions each day" />
      ),
    },
    withOutcome
      ? {
          label: "Went well",
          value: pct(t.went_well ?? 0, withOutcome),
          small: `of ${withOutcome.toLocaleString()} with an outcome`,
          bars: (
            <Bars
              values={shown.map((d) =>
                d.with_outcome ? d.went_well / d.with_outcome : null,
              )}
              label="Share that went well each day"
            />
          ),
          title:
            "Settled by what became of its pull requests, the person's rating, or how they answered its requests.",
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
              values={shown.map((d) =>
                d.priced && d.cost_usd != null ? d.cost_usd / d.priced : null,
              )}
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
              values={shown.map((d) =>
                d.tool_calls_checked
                  ? (d.tool_errors ?? 0) / d.tool_calls_checked
                  : null,
              )}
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
                values={shown.map((d) =>
                  d.with_usage ? d.tool_calls / d.with_usage : null,
                )}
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
      {tiles
        .flatMap((x) => (x ? [x] : []))
        .map((x) => (
          <div key={x.label} title={x.title}>
            <dt>{x.label}</dt>
            <dd>
              <span className="trs-fig">
                <span className="trs-value">{x.value}</span>
                <small className={x.tone ? `trs-${x.tone}` : undefined}>
                  {x.small}
                </small>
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

/** A tool as a person reads it: an MCP tool by its own name (`mcp__plugin_x_y__search_memory`: search_memory). */
const toolName = (t: string) => (t.startsWith("mcp__") ? t.split("__").slice(-1)[0] || t : t);

export type Insight =
  | {
      type: "cost";
      kind: Named;
      priced: number;
      median_usd: number;
      overall_median_usd: number;
    }
  | {
      type: "went_wrong";
      kind: Named;
      with_outcome: number;
      went_well: number;
      overall: { with_outcome: number; went_well: number };
    }
  | { type: "no_advice"; kind: Named; sessions: number }
  | {
      type: "tool";
      tool: string;
      calls: number;
      errors: number;
      overall: { calls: number; errors: number };
    };

function said(
  i: Insight,
  everyone = false,
): { tag: string; tone: string; title: string; line: string } {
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
            <button
              key={i.type}
              className="trs-ins-card"
              onClick={() => onTopic(i.kind.key)}
            >
              {body}
              <span className="trs-ins-go">Show its sessions</span>
            </button>
          );
        })}
      </div>
    </section>
  );
}
