// The reader's own sessions with an agent as numbers (Traces.tsx's `mine` view, from `/browse {op:
// "agent_sessions"}`): tiles over the window, each with its days as bars, then the sessions as a list, each opening
// its trace beside it (Traces.tsx). A figure nothing has said yet reads "—" with why,
// never 0: a new memory has sessions before it has outcomes, usage or a holdout to compare.
import { WorthALook, type Tone, type Worth } from "./worthLook";
import "./traces.css";

export type Named = { key: string; category: string; situation: string };
/** The person stepping in on the agent, each session part counted as the holdout readout counts it: interventions are corrected
 * requests, interrupts and mid-turn messages; `followups`, every message after the first. Servers before it send none. */
export type Stepped = {
  sessions: number;
  corrected: number;
  interrupts: number;
  mid_turn: number;
  followups: number;
  /** Lookups (files read, code and web searched), and those repeating one made earlier in the same session. */
  lookups?: number;
  lookups_again?: number;
};
/** Standing rules people told their agents, over the sessions a rule-giving grader graded: repeats are rules a
 * different person told earlier; preventable ones, rules at least two others had. */
export type Rules = { sessions: number; rules: number; repeats: number; preventable: number };
/** Repeat corrections per 100 sessions, once `sessions` reaches `min`. */
export const repeatsPer100 = (r: Rules | undefined, min: number): number | null =>
  r && r.sessions >= min ? (100 * r.repeats) / r.sessions : null;
/** Interventions a session, once `sessions` reaches `min`. */
export const perSession = (s: Stepped | undefined, min: number): number | null =>
  s && s.sessions >= min ? (s.corrected + s.interrupts + s.mid_turn) / s.sessions : null;
export type Arm = {
  sessions: number;
  with_outcome: number;
  went_well: number;
  stepped_in?: Stepped;
  /** Sessions a team note was routed to: served, or (held out) withheld. */
  routed?: number;
  rules?: Rules;
  /** The same figures over its routed sessions only: those a team note matched. */
  among_routed?: Arm;
  /** Of them, priced sessions and their spend at list price; sessions with usage and their model calls. */
  priced?: number;
  cost_usd?: number;
  with_usage?: number;
  turns?: number;
  /** Held out, yet served a team note anyway: left out of the comparison. */
  leaked?: number;
  /** Every token of the sessions with usage. */
  tokens?: number;
  /** What came of the PRs of its session parts: those with a PR, merged, merged and never reverted; review rounds and
   * first-push CI over the merged PRs that said. */
  prs?: { sessions: number; merged: number; kept: number; reviewed: number; rounds: number; ci: number; green: number };
};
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
  stepped_in?: Stepped;
  rules?: Rules;
  /** Team notes served in sessions given them that the judge read, and those it says the agent applied. */
  notes_applied?: { judged: number; applied: number };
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
export function compare(a: Arm, h: Arm): Tile | null {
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

/** An insight as the section's looks draw it: its figure, and this kind against all sessions. */
function worthOf(i: Insight, everyone: boolean, onTopic: (key: string) => void): Worth {
  const s = said(i, everyone);
  const base = { tone: s.tone as Tone, kind: s.tag, title: s.title, line: s.line };
  const all = everyone ? "All sessions" : "All yours";
  const cap = (n: number) => Math.min(n, 60);
  switch (i.type) {
    case "cost": {
      const x = i.median_usd / i.overall_median_usd;
      const top = Math.max(i.median_usd, i.overall_median_usd);
      return {
        ...base,
        key: "cost",
        topic: topicName(i.kind),
        big: `${x >= 10 ? Math.round(x) : x.toFixed(1)}×`,
        bigSay: "the median session's cost",
        a: { label: "This kind", value: money(i.median_usd), share: i.median_usd / top },
        b: { label: all, value: money(i.overall_median_usd), share: i.overall_median_usd / top },
        units: {
          n: cap(Math.max(1, Math.round(x))),
          lit: cap(Math.max(1, Math.round(x))),
          each: `Each dot ${money(i.overall_median_usd)}, the median session`,
          more: Math.round(x) > 60 ? Math.round(x) - 60 : undefined,
        },
        go: () => onTopic(i.kind.key),
      };
    }
    case "went_wrong": {
      const r = i.with_outcome ? i.went_well / i.with_outcome : 0;
      const ro = i.overall.with_outcome ? i.overall.went_well / i.overall.with_outcome : 0;
      return {
        ...base,
        key: "went_wrong",
        topic: topicName(i.kind),
        big: `${Math.round(100 * r)}%`,
        bigSay: "went well",
        a: { label: "This kind", value: `${i.went_well} of ${i.with_outcome}`, share: r },
        b: { label: all, value: pct(i.overall.went_well, i.overall.with_outcome), share: ro },
        units: {
          n: cap(i.with_outcome),
          lit: cap(i.with_outcome - i.went_well),
          each: "Each dot a session with an outcome; lit, it went wrong",
          more: i.with_outcome > 60 ? i.with_outcome - 60 : undefined,
        },
        go: () => onTopic(i.kind.key),
      };
    }
    case "tool": {
      const r = i.calls ? i.errors / i.calls : 0;
      const ro = i.overall.calls ? i.overall.errors / i.overall.calls : 0;
      return {
        ...base,
        key: "tool",
        topic: toolName(i.tool),
        big: `1 in ${Math.max(1, Math.round(i.calls / Math.max(1, i.errors)))}`,
        bigSay: "calls fail",
        a: { label: "This tool", value: pct(i.errors, i.calls), share: r },
        b: { label: "All tools", value: pct(i.overall.errors, i.overall.calls), share: ro },
        units: {
          n: cap(i.calls),
          lit: cap(i.errors),
          each: "Each dot a call; lit, it failed",
          more: i.calls > 60 ? i.calls - 60 : undefined,
        },
      };
    }
    case "no_advice":
      return {
        ...base,
        key: "no_advice",
        topic: topicName(i.kind),
        big: `${i.sessions}`,
        bigSay: "sessions, none given advice",
        a: { label: "Given advice", value: "0", share: 0 },
        b: { label: "Its sessions", value: `${i.sessions}`, share: 1 },
        units: {
          n: cap(i.sessions),
          lit: 0,
          each: "Each dot a session; none was handed a note",
          more: i.sessions > 60 ? i.sessions - 60 : undefined,
        },
        go: () => onTopic(i.kind.key),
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
  return <WorthALook list={list.map((i) => worthOf(i, everyone, onTopic))} />;
}
