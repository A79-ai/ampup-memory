// The reader's own sessions with an agent as numbers (Traces.tsx's `mine` view, from `/browse {op:
// "agent_sessions"}`): the shapes that read answers in, how its
// figures are written, and the kinds of task worth a look.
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
export type Rules = {
  sessions: number;
  rules: number;
  repeats: number;
  preventable: number;
  /** Sessions whose rules were compared with the team's, the rules the team had when the session began that were told
   * again in it (each once a session), and of those, the ones the session had been handed. Servers before it send
   * none. */
  team_checked?: number;
  team_repeats?: number;
  team_handed?: number;
};
/** Rules told despite the team already having them, per 100 sessions checked, once those reach `min`. */
export const teamRepeatsPer100 = (r: Rules | undefined, min: number): number | null =>
  r?.team_checked && r.team_checked >= min ? (100 * (r.team_repeats ?? 0)) / r.team_checked : null;
/** Repeat corrections per 100 sessions, once `sessions` reaches `min`. */
export const repeatsPer100 = (r: Rules | undefined, min: number): number | null =>
  r && r.sessions >= min ? (100 * r.repeats) / r.sessions : null;
/** Interventions a session, once `sessions` reaches `min`. */
export const perSession = (s: Stepped | undefined, min: number): number | null =>
  s && s.sessions >= min ? (s.corrected + s.interrupts + s.mid_turn) / s.sessions : null;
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
  /** How many later sessions of others its notes helped, where they are listed by that (`sort: "helped"`). */
  helped?: number;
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
): { tone: Tone; title: string; line: string } {
  const topic = "kind" in i ? topicName(i.kind) : "";
  switch (i.type) {
    case "cost": {
      const x = i.median_usd / i.overall_median_usd;
      return {
        tone: "warn",
        title: `${topic} costs ${x >= 10 ? Math.round(x) : x.toFixed(1)}× the median session`,
        line: `${money(i.median_usd)} at the median over ${i.priced} sessions, against ${money(i.overall_median_usd)} for all of them.`,
      };
    }
    case "went_wrong":
      return {
        tone: "bad",
        title: `${topic} goes wrong more often`,
        line: `${i.went_well} of ${i.with_outcome} went well, against ${pct(i.overall.went_well, i.overall.with_outcome)} of all ${everyone ? "" : "your "}sessions with an outcome.`,
      };
    case "tool":
      return {
        tone: "bad",
        title: `${toolName(i.tool)} fails 1 call in ${Math.max(1, Math.round(i.calls / i.errors))}`,
        line: `${i.errors} of its ${i.calls} calls failed, against ${pct(i.overall.errors, i.overall.calls)} of all tool calls.`,
      };
    case "no_advice":
      return {
        tone: "plain",
        title: `${topic} gets no advice yet`,
        line: `None of its ${i.sessions} sessions was handed a note: there may be something worth teaching here.`,
      };
  }
}

/** A kind's card opens its sessions in the table, or, when they are what it shows, clears that. */
const goes = (key: string, on: string, onTopic: (key: string | null) => void) => ({
  on: key === on,
  go: () => onTopic(key === on ? null : key),
});

/** An insight as the section draws it, led by its figure. */
function worthOf(i: Insight, everyone: boolean, onTopic: (key: string | null) => void, on: string): Worth {
  const s = said(i, everyone);
  switch (i.type) {
    case "cost": {
      const x = i.median_usd / i.overall_median_usd;
      return {
        ...s,
        key: "cost",
        big: `${x >= 10 ? Math.round(x) : x.toFixed(1)}×`,
        bigSay: "the median session's cost",
        ...goes(i.kind.key, on, onTopic),
      };
    }
    case "went_wrong": {
      const r = i.with_outcome ? i.went_well / i.with_outcome : 0;
      return {
        ...s,
        key: "went_wrong",
        big: `${Math.round(100 * r)}%`,
        bigSay: "went well",
        ...goes(i.kind.key, on, onTopic),
      };
    }
    case "tool":
      return {
        ...s,
        key: "tool",
        big: `1 in ${Math.max(1, Math.round(i.calls / Math.max(1, i.errors)))}`,
        bigSay: "calls fail",
      };
    case "no_advice":
      return {
        ...s,
        key: "no_advice",
        big: `${i.sessions}`,
        bigSay: "sessions, none given advice",
        ...goes(i.kind.key, on, onTopic),
      };
  }
}

/** The kinds of task worth a look, each opening its sessions in the table below. */
export function Insights({
  list,
  on,
  onTopic,
  everyone = false,
}: {
  list: Insight[];
  /** The kind of task the table shows (`?topic=`), or "". */
  on: string;
  onTopic: (key: string | null) => void;
  /** Counted over everyone's sessions, not the reader's own. */
  everyone?: boolean;
}) {
  if (!list.length) return null;
  return <WorthALook list={list.map((i) => worthOf(i, everyone, onTopic, on))} />;
}
