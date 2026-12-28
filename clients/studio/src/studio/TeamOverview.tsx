// Traces' Overview (`#/sessions?show=overview`), an org admin's: the whole team side by side over the window. Tiles,
// then who taught advice that helped other people (`/admin {op: "contributors"}`), each person's usage and PRs
// (`agent_sessions`' `by_person` and `prs`, everyone's), and the sessions whose advice helped others most. Counts
// are shown raw; a rate only past a few sessions. A person's row opens their sessions in Traces; a session its trace.
import "./traces.css";
import { useEffect, useMemo, useState } from "react";
import { ApiError, errorText } from "../transport";
import { browse, call, keep, keptAs } from "../memory/api";
import { when } from "../memory/format";
import type { Selection } from "../memory/types";
import {
  count,
  money,
  perSession,
  repeatsPer100,
  teamRepeatsPer100,
  type Named,
  type Rules,
  type Stepped,
  type Totals,
} from "./traceStats";

/** The fewest sessions (or PRs) behind a rate before it is shown: under it, the raw counts alone. */
const RATE_MIN = 5;

type PrSummary = {
  opened: number;
  merged: number;
  closed: number;
  reverted: number;
  standing: number;
  median_hours_to_merge: number | null;
  repos: string[];
};
type Person = {
  user: string;
  sessions: number;
  priced: number;
  cost_usd: number | null;
  tokens: number;
  turns: number;
  tool_calls: number;
  tool_calls_checked: number;
  tool_errors: number;
  with_outcome: number;
  went_well: number;
  kinds: (Named & { sessions: number })[];
  last_at: number;
  prs: PrSummary;
};
type Revert = {
  repo: string;
  number: number | null;
  branch?: string | null;
  kind: "reverted" | "regression";
  at: number;
  by: number | null;
  user: string;
  session: string;
};
/** One group's figures in `/browse {op: "savings"}`'s comparison of routed sessions (`matched`): those a team note
 * matched, served it or (held out) withheld it. */
type MatchedArm = {
  sessions: number;
  stepped_in: Stepped;
  rules: Rules;
  /** Sessions with a pull request, merged, merged and never reverted; review rounds and first-push CI over the merged
   * pull requests whose merge said. */
  prs: { sessions: number; merged: number; kept: number; reviewed: number; rounds: number; ci: number; green: number };
};
type Medians = { advice: number | null; holdout: number | null };
/** What the Overview reads of `/browse {op: "savings"}`: the routed sessions' typical cost, tokens and turns, and their
 * other figures. Servers before `matched` send none. */
type Savings = {
  days?: number;
  matched?: { advice: MatchedArm; holdout: MatchedArm };
  /** How many of each group's sessions a team note matched. */
  routing?: { advice: { share: number | null }; holdout: { share: number | null } };
  /** Servers before it send none. */
  trend?: Trend;
  saved: { per_session: { cost_usd: Medians; tokens?: Medians; turns: Medians } } | null;
};
/** What the Overview reads of the admin `activity` op: people's sessions, and those served a note. */
type Activity = {
  serving?: {
    sessions: number;
    sessions_served: number;
    /** The notes served in the most sessions. */
    top_served?: { key: string; sessions: number }[];
    /** Sessions and those served, by point. Servers before it send none. */
    trend?: { step_days: number; points: { from: number; to: number; sessions: number; sessions_served: number }[] };
  };
};

type Sessions = {
  days: number;
  totals: Totals;
  people?: string[] | null;
  by_person?: Person[] | null;
  /** Each day of the window: the served team notes the judge read, and those applied. */
  by_day?: { day: string | null; notes_judged?: number; notes_applied?: number }[];
  prs?: (PrSummary & { merged_by_day: number[]; reverts: Revert[] }) | null;
};
type Contributor = {
  user: string;
  imported: boolean;
  taught: number;
  ratified: number;
  served: number;
  helped: number;
  reach: number;
  good: number;
  bad: number;
  helped_merged: number;
};
type Helpful = {
  id: string;
  title: string;
  user: string;
  at: number;
  notes: number;
  helped: number;
  helped_merged: number;
};
type Contributors = {
  map: boolean;
  notes: number;
  notes_from_people: number;
  served_sessions: number;
  helped_sessions: number;
  people: Contributor[];
  top_sessions: Helpful[];
};

/** One read, again when its key changes. */
function useRead<T>(key: string, read: () => Promise<T>) {
  const [got, setGot] = useState<{ key: string; data?: T; error?: unknown } | null>(null);
  const [n, setN] = useState(0);
  // Until read, what this page last read as `key`.
  const as = `overview:${key}`;
  const last = keptAs<T>(as);
  useEffect(() => {
    let live = true;
    keep(as, read).then(
      (data) => live && setGot({ key, data }),
      (error: unknown) => live && setGot({ key, error }),
    );
    return () => {
      live = false;
    };
  }, [key, n]);
  const cur = got?.key === key ? got : last ? { data: last, error: undefined } : null;
  return { data: cur?.data, error: cur?.error, ready: !!cur, retry: () => setN((x) => x + 1) };
}

/** How often, and how many times, the page asks again for an answer the server said it is still working out. */
const ASK_AGAIN_MS = 3000;
const ASK_AGAIN_TIMES = 40;

/**
 * [`useRead`] for a read the server may answer `{working: true}` while it works the answer out (a first read of the
 * contributors since the server started takes many seconds): asked again every few seconds until it answers, at most
 * [`ASK_AGAIN_TIMES`] times, then said to be taking too long. `working`: still being worked out.
 */
function useWorkedOut<T>(key: string, read: () => Promise<T | { working: true }>) {
  const [got, setGot] = useState<{ key: string; data?: T; error?: unknown; working?: boolean } | null>(null);
  const [n, setN] = useState(0);
  useEffect(() => {
    let live = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const ask = (left: number) =>
      read().then(
        (data) => {
          if (!live) return;
          if (!(data && (data as { working?: unknown }).working === true)) return setGot({ key, data: data as T });
          if (left > 0) {
            setGot({ key, working: true });
            timer = setTimeout(() => ask(left - 1), ASK_AGAIN_MS);
          } else {
            setGot({ key, error: new Error("The server is taking longer than usual to work this out.") });
          }
        },
        (error: unknown) => live && setGot({ key, error }),
      );
    ask(ASK_AGAIN_TIMES);
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [key, n]);
  const cur = got?.key === key ? got : null;
  return {
    data: cur?.data,
    error: cur?.error,
    ready: !!cur && !cur.working,
    working: !!cur?.working,
    retry: () => setN((x) => x + 1),
  };
}

const pct = (a: number, b: number) => `${Math.round((100 * a) / b)}%`;
/** A share of `of`, once `of` is at least [`RATE_MIN`]; else the raw counts. */
const rate = (a: number, of: number) =>
  of >= RATE_MIN ? pct(a, of) : of ? <span className="ap-muted">{`${a} of ${of}`}</span> : <Dash />;
/** A credit split between co-teachers: whole where it is. */
const credit = (x: number) => (Number.isInteger(x) ? x.toLocaleString() : x.toFixed(1));
const hours = (h: number) =>
  h < 1 ? `${Math.max(1, Math.round(h * 60))} min` : h < 48 ? `${h < 10 ? h.toFixed(1) : Math.round(h)} h` : `${(h / 24).toFixed(1)} days`;
const prName = (r: { repo: string; number: number | null; branch?: string | null }) =>
  r.number != null ? `${r.repo}#${r.number}` : `${r.repo} (${r.branch ?? "branch"})`;
const day = (us: number) => new Date(us / 1000).toLocaleDateString(undefined, { month: "short", day: "numeric" });

function Dash() {
  return <span className="ap-muted">—</span>;
}

const REPEAT_RULE =
  "two rules match when their content words overlap closely: a TF-IDF cosine of 0.4 or more, as the holdout readout counts them";
const LOOKUP_RULE =
  "A file read, code search, web page or web search the agent made with the same input earlier in the same session: work done twice. Counted by the plugin from the full calls; sessions from older plugins are left out.";

/** One group's figures at a point of the trend: its sums, as `matched` gives them, and its typical session. */
type PointArm = MatchedArm & { per_session: { cost_usd: number | null; tokens: number | null; turns: number | null } };
/** The trend of the routed sessions' figures (`trend`): a point a day or a week, oldest first. */
type Trend = { step_days: number; points: { from: number; to: number; advice: PointArm; holdout: PointArm }[] };
type Typical = PointArm["per_session"];

/** A figure the two groups are compared on: worked out from one group's sums (a median from its typical session),
 * none while too few sessions are behind it. */
type Metric = {
  id: string;
  label: string;
  /** What it is a share or count of, and which way is better: the row's second line. */
  sub: string;
  /** The detail's definition. */
  title: string;
  /** How it is counted: the detail's note over its counts. */
  how: string;
  /** Its unit beside a figure (none for a share), and its chart's scale. */
  per: string;
  unit: string;
  better: "lower" | "higher";
  of: (a: MatchedArm, per: Typical | null) => number | null;
  show: (v: number) => string;
  /** What goes into it: each count over a group's sessions. */
  parts: (a: MatchedArm, per: Typical | null) => [string, string][];
};
const share = (a: number, of: number) => (of >= RATE_MIN ? a / of : null);
const pctOf = (v: number) => `${Math.round(100 * v)}%`;
const n = (v: number | undefined) => count(v ?? 0);
const MEDIAN = ["spend", "tokens", "turns"];
const METRICS: Metric[] = [
  {
    id: "interventions",
    label: "Human interventions per session",
    sub: "per session, lower is better",
    title: "How often the person stepped in on their agent: corrected requests, interrupts and messages sent mid-turn, per session.",
    how: "Each session's corrected requests (graded by the request grader, v5 or later), interrupts and mid-turn messages, added up and divided by the sessions.",
    per: "per session",
    unit: "Interventions per session",
    better: "lower",
    of: (a) => perSession(a.stepped_in, RATE_MIN),
    show: (v) => v.toFixed(2),
    parts: (a) => [
      ["Sessions", n(a.stepped_in.sessions)],
      ["Corrected requests", n(a.stepped_in.corrected)],
      ["Interrupts", n(a.stepped_in.interrupts)],
      ["Mid-turn messages", n(a.stepped_in.mid_turn)],
    ],
  },
  {
    id: "repeats",
    label: "Repeats despite a team rule",
    sub: "per 100 checked sessions, lower is better (early)",
    title: "A rule a person had to tell their agent although it was already a team rule when the session began, per 100 checked sessions.",
    how: `Early: a model compares each rule told with the team's rules, and its matches haven't been checked by hand yet. A rule said several times in one session counts once. Sessions graded before this check are left out. Handed: the session had been given that rule before the person told it. The older repeat-correction rate, which needs no team rule, counts a rule a teammate told earlier: ${REPEAT_RULE}. Preventable: told earlier by at least two others.`,
    per: "per 100 sessions",
    unit: "Repeats despite a team rule per 100 checked sessions",
    better: "lower",
    of: (a) => teamRepeatsPer100(a.rules, RATE_MIN),
    show: (v) => v.toFixed(1),
    parts: (a) => [
      ["Checked sessions", n(a.rules.team_checked)],
      ["Told despite a team rule", n(a.rules.team_repeats)],
      ["Of those, the session had been handed the rule", n(a.rules.team_handed)],
      ["Of those, it had not", n((a.rules.team_repeats ?? 0) - (a.rules.team_handed ?? 0))],
      ["Older rate: repeat corrections per 100 graded sessions", repeatsPer100(a.rules, RATE_MIN)?.toFixed(1) ?? "—"],
      ["Older rate: graded sessions", n(a.rules.sessions)],
      ["Older rate: rules told", n(a.rules.rules)],
      ["Older rate: told again after a teammate", n(a.rules.repeats)],
      ["Older rate: of those, preventable", n(a.rules.preventable)],
    ],
  },
  {
    id: "pr-merged",
    label: "Pull request outcome: merged",
    sub: "of sessions with a PR, higher is better",
    title: "Of the sessions that opened or pushed to a pull request, those whose pull request merged.",
    how: "A session counts once, however many pull requests it touched; it counts as merged when any of them merged.",
    per: "",
    unit: "% of sessions with a pull request",
    better: "higher",
    of: (a) => share(a.prs.merged, a.prs.sessions),
    show: pctOf,
    parts: (a) => [
      ["Sessions with a pull request", n(a.prs.sessions)],
      ["Merged", n(a.prs.merged)],
    ],
  },
  {
    id: "pr-kept",
    label: "Pull request outcome: merged without revert",
    sub: "of merged PRs, higher is better",
    title: "Of the sessions whose pull request merged, those never reverted nor found to cause a regression.",
    how: "A merged pull request that was later reverted, or linked to a regression, takes its session out.",
    per: "",
    unit: "% of merged pull requests",
    better: "higher",
    of: (a) => share(a.prs.kept, a.prs.merged),
    show: pctOf,
    parts: (a) => [
      ["Sessions whose pull request merged", n(a.prs.merged)],
      ["Reverted or caused a regression", n(a.prs.merged - a.prs.kept)],
      ["Merged without revert", n(a.prs.kept)],
    ],
  },
  {
    id: "pr-rounds",
    label: "Pull request outcome: review rounds",
    sub: "per merged PR, lower is better",
    title: "Reviews by people that asked for changes, averaged over the merged pull requests that reported them.",
    how: "Read from GitHub when the pull request merges. Pull requests whose merge didn't report reviews are left out.",
    per: "per pull request",
    unit: "Review rounds per merged pull request",
    better: "lower",
    of: (a) => (a.prs.reviewed >= RATE_MIN ? a.prs.rounds / a.prs.reviewed : null),
    show: (v) => v.toFixed(1),
    parts: (a) => [
      ["Merged pull requests that reported reviews", n(a.prs.reviewed)],
      ["Reviews that asked for changes", n(a.prs.rounds)],
    ],
  },
  {
    id: "pr-ci",
    label: "Pull request outcome: CI green on first push",
    sub: "of merged PRs, higher is better",
    title: "Of the merged pull requests that reported it, those whose CI passed on the first push.",
    how: "Read from GitHub when the pull request merges: the checks on the first commit pushed. Success, neutral and skipped count as green.",
    per: "",
    unit: "% of merged pull requests",
    better: "higher",
    of: (a) => share(a.prs.green, a.prs.ci),
    show: pctOf,
    parts: (a) => [
      ["Merged pull requests that reported CI", n(a.prs.ci)],
      ["Green on the first push", n(a.prs.green)],
    ],
  },
  {
    id: "spend",
    label: "Cost per session",
    sub: "median, lower is better",
    title: "The typical (median) session's spend at list price.",
    how: "Over the kinds of task both groups had priced sessions in, so a group isn't cheaper only because it did easier work.",
    per: "per session",
    unit: "Median cost per session",
    better: "lower",
    of: (_, p) => p?.cost_usd ?? null,
    show: money,
    parts: (a, p) => [
      ["Matched sessions", n(a.sessions)],
      ["Median cost", p?.cost_usd != null ? money(p.cost_usd) : "—"],
    ],
  },
  {
    id: "tokens",
    label: "Tokens per session",
    sub: "median, lower is better",
    title: "The typical (median) session's tokens: input, cache and output.",
    how: "Over the same kinds of task as cost.",
    per: "per session",
    unit: "Median tokens per session",
    better: "lower",
    of: (_, p) => p?.tokens ?? null,
    show: (v) => count(Math.round(v)),
    parts: (a, p) => [
      ["Matched sessions", n(a.sessions)],
      ["Median tokens", p?.tokens != null ? count(Math.round(p.tokens)) : "—"],
    ],
  },
  {
    id: "turns",
    label: "Turns to completion",
    sub: "median model calls, lower is better",
    title: "The typical (median) session's model calls.",
    how: "Over the same kinds of task as cost.",
    per: "per session",
    unit: "Median model calls per session",
    better: "lower",
    of: (_, p) => p?.turns ?? null,
    show: (v) => v.toFixed(1),
    parts: (a, p) => [
      ["Matched sessions", n(a.sessions)],
      ["Median model calls", p?.turns != null ? p.turns.toFixed(1) : "—"],
    ],
  },
  {
    id: "lookups",
    label: "Repeated file reads and lookups",
    sub: "share of lookups made before, lower is better",
    title: LOOKUP_RULE,
    how: "Counted by the plugin from the full tool calls. Sessions from older plugins are left out.",
    per: "",
    unit: "% of lookups made before",
    better: "lower",
    of: (a) => share(a.stepped_in.lookups_again ?? 0, a.stepped_in.lookups ?? 0),
    show: pctOf,
    parts: (a) => [
      ["Lookups", n(a.stepped_in.lookups)],
      ["Made before in the same session", n(a.stepped_in.lookups_again)],
    ],
  },
];

/** A point's figure: a median only once enough sessions are behind it, as a rate is. */
const pointOf = (m: Metric, a: PointArm) =>
  a.sessions >= RATE_MIN || !MEDIAN.includes(m.id) ? m.of(a, a.per_session) : null;

/** How much better served did than held out, as a share of held out, signed so better is positive. */
const relOf = (m: Metric, s: number | null, h: number | null) =>
  s != null && h != null && h !== 0 ? ((h - s) / Math.abs(h)) * (m.better === "lower" ? 1 : -1) : null;
/** How far served was from held out, as a number moved, not a verdict: points for a share, else a share of held out. */
const said = (m: Metric, s: number, h: number) => {
  const points = m.show === pctOf;
  const d = points ? 100 * (s - h) : h !== 0 ? (100 * (s - h)) / Math.abs(h) : 0;
  const k = Math.round(Math.abs(d));
  return k === 0 ? "same" : `${k}${points ? " points" : "%"} ${d > 0 ? "higher" : "lower"}`;
};

/** The whole window's typical session, per group, as the savings report pools it. */
const wholeOf = (sv: Savings, arm: "advice" | "holdout"): Typical => {
  const per = sv.saved?.per_session;
  return { cost_usd: per?.cost_usd[arm] ?? null, tokens: per?.tokens?.[arm] ?? null, turns: per?.turns[arm] ?? null };
};

/** A trend point's label: its day, or the days of its week. */
const spanOf = (step: number, from: number, to: number) => (step === 1 ? day(from) : `${day(from)} – ${day(to - 1)}`);

/** One or two lines over a trend's points on a scale from 0 in round steps, each point's numbers on hover; a point
 * with too few sessions leaves a gap. */
function TrendChart({
  unit,
  labels,
  lines,
  show,
}: {
  unit: string;
  labels: string[];
  lines: { name: string; cls: string; values: (number | null)[]; sessions: number[] }[];
  show: (v: number) => string;
}) {
  const [at, setAt] = useState<number | null>(null);
  const all = lines.flatMap((l) => l.values).filter((v): v is number => v != null);
  if (!all.length) return <p className="ap-muted">Too few sessions for a trend yet.</p>;
  const top = Math.max(...all);
  const raw = top / 4 || 1;
  const mag = 10 ** Math.floor(Math.log10(raw));
  const step = [1, 2, 5, 10].map((k) => k * mag).find((k) => k >= raw) ?? raw;
  const hi = Math.ceil(top / step) * step || step;
  const ticks: number[] = [];
  for (let t = 0; t <= hi + step / 1000; t += step) ticks.push(t);
  const [L, R, T, B] = [70, 980, 14, 262];
  const many = Math.max(labels.length - 1, 1);
  const x = (i: number) => L + (i * (R - L)) / many;
  const y = (v: number) => B - (v / hi) * (B - T);
  // A point's hover column, kept inside the plot: one past its right edge makes the panel scroll sideways.
  const hit = (i: number) => {
    const half = (R - L) / many / 2;
    const from = Math.max(0, x(i) - half);
    const w = Math.min(1000, x(i) + half) - from;
    return { left: pc(from, 1000), width: pc(w, 1000), backgroundPositionX: pc(x(i) - from, w) };
  };
  const pc = (v: number, of: number) => `${((100 * v) / of).toFixed(2)}%`;
  const tick = (v: number) => (/^\d+\.\d+$/.test(show(1.5)) ? v.toFixed(Math.max(0, -Math.floor(Math.log10(step)))) : show(v));
  const runs = (vs: (number | null)[]) => {
    const out: string[] = [];
    let run: string[] = [];
    vs.forEach((v, i) => {
      if (v == null) {
        if (run.length) out.push(run.join(" "));
        run = [];
      } else run.push(`${x(i).toFixed(1)},${y(v).toFixed(1)}`);
    });
    if (run.length) out.push(run.join(" "));
    return out;
  };
  return (
    <div className="tov-trend">
      <span className="tov-trend-unit">{unit}</span>
      <div className="tov-plot" role="img" aria-label={`${unit} by point: ${lines.map((l) => `${l.name} ${l.values.map((v) => (v != null ? show(v) : "—")).join(", ")}`).join("; ")}`}>
        <svg viewBox="0 0 1000 300" preserveAspectRatio="none" aria-hidden="true">
          {ticks.map((t) => (
            <line key={t} className="tov-grid" x1={L} x2={R} y1={y(t)} y2={y(t)} />
          ))}
          {lines.map((l) => (
            <g key={l.name} className={l.cls}>
              {runs(l.values).map((r, i) => (
                <polyline key={i} points={r} />
              ))}
            </g>
          ))}
        </svg>
        {ticks.map((t) => (
          <span key={t} className="tov-ytick" style={{ top: pc(y(t), 300) }}>
            {tick(t)}
          </span>
        ))}
        {labels.map((l, i) => (
          <span key={i} className="tov-xtick" style={{ left: pc(x(i), 1000) }}>
            {l}
          </span>
        ))}
        {lines.map((l) =>
          l.values.map((v, i) =>
            v != null ? (
              <span
                key={`${l.name}${i}`}
                className={`tov-dot ${l.cls}${at === i ? " on" : ""}`}
                style={{ left: pc(x(i), 1000), top: pc(y(v), 300) }}
              />
            ) : null,
          ),
        )}
        {labels.map((lab, i) => (
          <span
            key={`hit${i}`}
            className={`tov-hit${at === i ? " on" : ""}`}
            style={hit(i)}
            tabIndex={0}
            aria-label={`${lab}: ${lines.map((l) => `${l.name} ${l.values[i] != null ? show(l.values[i]!) : "too few sessions"}`).join(", ")}`}
            onMouseEnter={() => setAt(i)}
            onMouseLeave={() => setAt(null)}
            onFocus={() => setAt(i)}
            onBlur={() => setAt(null)}
          />
        ))}
        {at != null && (
          <span
            className="tov-tip"
            style={at >= labels.length / 2 ? { right: `calc(100% - ${pc(x(at), 1000)} + 12px)` } : { left: `calc(${pc(x(at), 1000)} + 12px)` }}
          >
            <span className="ap-muted">{labels[at]}</span>
            {[...lines].reverse().map((l) => (
              <span key={l.name}>
                <i className={l.cls} />
                {l.name}: <b>{l.values[at] != null ? show(l.values[at]!) : "—"}</b>{" "}
                <span className="ap-muted">({count(l.sessions[at] ?? 0)} sessions)</span>
              </span>
            ))}
          </span>
        )}
      </div>
    </div>
  );
}

/** Sessions served a team note against those the holdout withheld it from, one row a figure, each with a bar of how
 * much better (or worse) served did; a row opens its detail. */
function Arms({ sv, on, onOpen }: { sv: Savings; on?: string | null; onOpen: (id: string) => void }) {
  const m = sv.matched!;
  const rows = METRICS.map((mt) => {
    const a = mt.of(m.advice, wholeOf(sv, "advice"));
    const b = mt.of(m.holdout, wholeOf(sv, "holdout"));
    return { mt, a, b, r: relOf(mt, a, b) };
  });
  const rs = rows.map((x) => x.r).filter((r): r is number => r != null);
  const lo = Math.min(-0.25, Math.floor(Math.min(0, ...rs) / 0.25) * 0.25);
  const hi = Math.max(0.75, Math.ceil(Math.max(0, ...rs) / 0.25) * 0.25);
  const at = (r: number) => `${((100 * (r - lo)) / (hi - lo)).toFixed(2)}%`;
  const worse = rs.some((r) => r < 0);
  return (
    <Section
      id="arms"
      title="Team notes vs held out"
      lede={`Sessions a team note matched: served the note, or held out without it, over the last ${sv.days ?? 30} days. Each bar shows how far served sessions were from held-out ones: blue, right, where that is the better direction for the metric, orange, left, where it isn't. Not a randomized comparison: these sessions can differ in more than the note, so a gap isn't proof the notes caused it. Select a metric for its details.${
        m.holdout.sessions ? "" : " No matched session has been held out yet."
      }`}
    >
      <div className="tov-ab-key ap-small">
        <span>
          <i className="good" /> The better direction for that metric
        </span>
        {worse && (
          <span>
            <i className="bad" /> The other way
          </span>
        )}
      </div>
      <div className="tov-scroll">
        <table className="lv-table tov-table tov-ab" aria-label="Team notes vs held out">
          <thead>
            <tr>
              <th style={{ width: "32%" }}>Metric</th>
              <th className="lv-num" style={{ width: "11%" }}>
                Served ({count(m.advice.sessions)})
              </th>
              <th className="lv-num" style={{ width: "11%" }}>
                Held out ({count(m.holdout.sessions)})
              </th>
              <th style={{ width: "46%" }}>Served compared with held out</th>
            </tr>
          </thead>
          <tbody>
            {rows.map(({ mt, a, b, r }) => (
              <tr
                key={mt.id}
                className={`tov-row${on === mt.id ? " on" : ""}`}
                aria-current={on === mt.id || undefined}
                tabIndex={0}
                onClick={() => onOpen(mt.id)}
                onKeyDown={(e) => (e.key === "Enter" || e.key === " ") && (e.preventDefault(), onOpen(mt.id))}
                title={`${mt.label}: served ${a != null ? mt.show(a) : "—"}, held out ${b != null ? mt.show(b) : "—"}${a != null && b != null ? `, ${said(mt, a, b)}` : ""}`}
              >
                <td>
                  <span className="tov-ab-name">{mt.label}</span>
                  <span className="tov-ab-sub">{mt.sub}</span>
                </td>
                <td className="lv-num tov-ab-a">{a != null ? mt.show(a) : <Dash />}</td>
                <td className="lv-num tov-ab-b">{b != null ? mt.show(b) : <Dash />}</td>
                <td>
                  <div className="tov-track" style={{ ["--zero" as string]: at(0) }}>
                    {r != null ? (
                      <>
                        <span
                          className={`tov-bar ${r >= 0 ? "good" : "bad"}`}
                          style={r >= 0 ? { left: at(0), width: `calc(${at(r)} - ${at(0)})` } : { left: at(r), width: `calc(${at(0)} - ${at(r)})` }}
                        />
                        <span className="tov-blab" style={r >= 0 ? { left: `calc(${at(r)} + 8px)` } : { right: `calc(100% - ${at(r)} + 8px)` }}>
                          {said(mt, a!, b!)}
                        </span>
                      </>
                    ) : (
                      <span className="tov-blab ap-muted" style={{ left: `calc(${at(0)} + 8px)` }}>
                        {MEDIAN.includes(mt.id) && !sv.saved ? "not available" : "too few sessions yet"}
                      </span>
                    )}
                  </div>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </Section>
  );
}

/** The figures that have no held-out side: how many sessions were served a note, and how many served notes the
 * agent applied. Each opens its detail. */
const USAGE = [
  {
    id: "served",
    label: "Share of sessions served a note",
    title: "Sessions served at least one note, a compiled skill or a note's learned preferences, of all sessions, as the Home page counts them.",
  },
  {
    id: "applied",
    label: "Share of served notes applied",
    title: "Of the team notes served to people's sessions that the session's judge read, those it saw the agent use. Held-out sessions get no notes to apply.",
  },
] as const;

/** A usage figure's points: sessions served of sessions (the activity's trend), or notes applied of notes judged (the
 * days of `agent_sessions`, summed into the savings trend's points). */
function usagePoints(id: string, ac: Activity | undefined, s: Sessions, tr: Trend | undefined) {
  if (id === "served") {
    const p = ac?.serving?.trend;
    return p
      ? { step: p.step_days, points: p.points.map((x) => ({ from: x.from, to: x.to, of: x.sessions, n: x.sessions_served })) }
      : null;
  }
  if (!tr || !s.by_day) return null;
  return {
    step: tr.step_days,
    points: tr.points.map((x) => {
      // Each day goes to the point its middle falls in.
      const days = s.by_day!.filter((d) => {
        const mid = Date.parse(`${d.day}T12:00:00Z`) * 1000;
        return mid >= x.from && mid < x.to;
      });
      return {
        from: x.from,
        to: x.to,
        of: days.reduce((a, d) => a + (d.notes_judged ?? 0), 0),
        n: days.reduce((a, d) => a + (d.notes_applied ?? 0), 0),
      };
    }),
  };
}

/** The two usage figures, each a strip with its trend, opening its detail. */
function Usage({ ac, s, onOpen }: { ac: Activity | undefined; s: Sessions; onOpen: (id: string) => void }) {
  const reach = ac?.serving;
  const ap = s.totals.notes_applied;
  const fig = (id: string): [string, string] =>
    id === "served"
      ? reach && reach.sessions >= RATE_MIN
        ? [pct(reach.sessions_served, reach.sessions), `of ${count(reach.sessions)} sessions`]
        : ["—", "too few sessions yet"]
      : ap && ap.judged >= RATE_MIN
        ? [pct(ap.applied, ap.judged), "of team notes the judge read"]
        : ["—", "no served note judged yet"];
  return (
    <div className="tov-usage">
      {USAGE.map((u) => {
        const [v, small] = fig(u.id);
        return (
          <button key={u.id} type="button" className="tov-strip" title={u.title} onClick={() => onOpen(u.id)}>
            <span className="tov-strip-fig">
              <span className="tov-ab-name">{u.label}</span>
              <span>
                <b>{v}</b> <small>{small}</small>
              </span>
            </span>
          </button>
        );
      })}
    </div>
  );
}

/** The panel a figure opens in, over the Overview's right side as a trace opens beside its list, the table still in
 * view: closed by its button or Escape. */
function MetricPanel({ label, onClose, children }: { label: string; onClose: () => void; children: React.ReactNode }) {
  useEffect(() => {
    const esc = (e: KeyboardEvent) => e.key === "Escape" && onClose();
    document.addEventListener("keydown", esc);
    return () => document.removeEventListener("keydown", esc);
  }, [onClose]);
  return (
    <aside className="tov-panel" aria-label="Metric details">
      <div className="tov-panel-bar">
        <span className="ap-muted ap-small">{label}</span>
        <button type="button" className="tov-panel-x" aria-label="Close" title="Close" onClick={onClose}>
          ×
        </button>
      </div>
      {children}
    </aside>
  );
}

/** One figure in full: served against held out (or, for a usage figure, its one line), by point, and what goes into
 * it. */
function MetricDetail({
  id,
  sv,
  ac,
  s,
}: {
  id: string;
  sv: Savings | undefined;
  ac: Activity | undefined;
  s: Sessions;
}) {
  const tr = sv?.trend;
  const pts = tr?.points ?? [];
  const step = tr?.step_days ?? 7;
  const labels = pts.map((p) => day(p.from));
  const mt = METRICS.find((x) => x.id === id);
  const u = USAGE.find((x) => x.id === id);
  const m = sv?.matched;
  return (
    <article className="tov-detail">
      {mt && m ? (
        (() => {
          const a = mt.of(m.advice, wholeOf(sv!, "advice"));
          const b = mt.of(m.holdout, wholeOf(sv!, "holdout"));
          const r = relOf(mt, a, b);
          const sa = pts.map((p) => pointOf(mt, p.advice));
          const ho = pts.map((p) => pointOf(mt, p.holdout));
          const big = (v: number | null) => (v != null ? mt.show(v) : "—");
          const held = mt.parts(m.holdout, wholeOf(sv!, "holdout"));
          return (
            <>
              <header className="tr-head">
                <div className="tr-head-top">
                  <h1 className="tr-title tov-detail-title">{mt.label}</h1>
                  {r != null && (
                    <div className="tr-head-pills">
                      <span className={`tov-pill-verdict ${Math.round(100 * r) === 0 ? "" : r > 0 ? "good" : "bad"}`}>
                        {said(mt, a!, b!)}
                      </span>
                    </div>
                  )}
                </div>
                <p className="tr-prompt">
                  {mt.title} {mt.better === "lower" ? "Lower" : "Higher"} is better.
                </p>
                <div className="tr-meta">
                  <span>Last {sv?.days ?? 30} days</span>
                  <span>By {step === 1 ? "day" : "week"}</span>
                  <span>Served: {count(m.advice.sessions)} matched sessions</span>
                  <span>Held out: {count(m.holdout.sessions)} matched sessions</span>
                </div>
              </header>
              <section className="tr-card" aria-labelledby="tov-d-sum">
                <div className="tr-card-head">
                  <h2 id="tov-d-sum">Served vs held out</h2>
                </div>
                <div className="tov-sum">
                  <div>
                    <span className="tov-ab-name">Served team notes</span>
                    <span>
                      <b className="tov-ab-a">{big(a)}</b> <small>{mt.per}</small>
                    </span>
                    <small className="ap-muted">over {count(m.advice.sessions)} matched sessions</small>
                  </div>
                  <div>
                    <span className="tov-ab-name">Held out</span>
                    <span>
                      <b className="tov-ab-b">{big(b)}</b> <small>{mt.per}</small>
                    </span>
                    <small className="ap-muted">over {count(m.holdout.sessions)} matched sessions</small>
                  </div>
                  <div className={r == null ? "" : r >= 0 ? "good" : "bad"}>
                    <span className="tov-ab-name">Difference</span>
                    <b>{r != null ? said(mt, a!, b!) : "—"}</b>
                    <small className="ap-muted">{mt.better === "lower" ? "Lower" : "Higher"} is better</small>
                  </div>
                </div>
              </section>
              <section className="tr-card" aria-labelledby="tov-d-trend">
                <div className="tr-card-head">
                  <h2 id="tov-d-trend">By {step === 1 ? "day" : "week"}</h2>
                  <div className="tov-ab-key ap-small">
                    <span>
                      <i className="good" /> Served
                    </span>
                    <span>
                      <i className="held" /> Held out
                    </span>
                  </div>
                </div>
                <TrendChart
                  unit={mt.unit}
                  labels={labels}
                  show={mt.show}
                  lines={[
                    { name: "Held out", cls: "held", values: ho, sessions: pts.map((p) => p.holdout.sessions) },
                    { name: "Served", cls: "served", values: sa, sessions: pts.map((p) => p.advice.sessions) },
                  ]}
                />
              </section>
              <section className="tr-card" aria-labelledby="tov-d-table">
                <div className="tr-card-head">
                  <h2 id="tov-d-table">{step === 1 ? "Day" : "Week"} by {step === 1 ? "day" : "week"}</h2>
                </div>
                <Table<(typeof pts)[number]>
                  label={`${mt.label} by ${step === 1 ? "day" : "week"}`}
                  rows={pts}
                  sort="when"
                  rowKey={(p) => String(p.from)}
                  cols={[
                    { id: "when", head: step === 1 ? "Day" : "Week", cell: (p) => spanOf(step, p.from, p.to), by: (p) => p.from },
                    { id: "s", head: "Served", num: true, cell: (p) => big(pointOf(mt, p.advice)) },
                    { id: "sn", head: "Served sessions", num: true, cell: (p) => count(p.advice.sessions) },
                    { id: "h", head: "Held out", num: true, cell: (p) => big(pointOf(mt, p.holdout)) },
                    { id: "hn", head: "Held-out sessions", num: true, cell: (p) => count(p.holdout.sessions) },
                    {
                      id: "d",
                      head: "Served vs held out",
                      num: true,
                      cell: (p) => {
                        const [s, h] = [pointOf(mt, p.advice), pointOf(mt, p.holdout)];
                        const d = relOf(mt, s, h);
                        return d != null ? <span className={Math.round(100 * d) === 0 ? undefined : d > 0 ? "tov-good" : "tov-bad"}>{said(mt, s!, h!)}</span> : <Dash />;
                      },
                    },
                  ]}
                />
              </section>
              <section className="tr-card" aria-labelledby="tov-d-parts">
                <div className="tr-card-head">
                  <h2 id="tov-d-parts">What goes into it</h2>
                </div>
                <p className="ap-muted ap-small tov-lede">{mt.how}</p>
                <PartsTable
                  rows={mt.parts(m.advice, wholeOf(sv!, "advice")).map(([l, x], i) => [l, x, held[i]?.[1] ?? "—"])}
                  two
                />
              </section>
            </>
          );
        })()
      ) : u ? (
        (() => {
          const up = usagePoints(u.id, ac, s, tr);
          const reach = ac?.serving;
          const ap = s.totals.notes_applied;
          const [nOf, nOk] = u.id === "served" ? [reach?.sessions ?? 0, reach?.sessions_served ?? 0] : [ap?.judged ?? 0, ap?.applied ?? 0];
          const vals = (up?.points ?? []).map((p) => (p.of >= RATE_MIN ? p.n / p.of : null));
          const rt = sv?.routing;
          return (
            <>
              <header className="tr-head">
                <div className="tr-head-top">
                  <h1 className="tr-title tov-detail-title">{u.label}</h1>
                </div>
                <p className="tr-prompt">{u.title}</p>
                <div className="tr-meta">
                  <span>Last {sv?.days ?? 30} days</span>
                  <span>By {(up?.step ?? 7) === 1 ? "day" : "week"}</span>
                  <span>
                    {count(nOf)} {u.id === "served" ? "sessions" : "notes the judge read"}
                  </span>
                </div>
              </header>
              <section className="tr-card" aria-labelledby="tov-d-sum">
                <div className="tr-card-head">
                  <h2 id="tov-d-sum">Over the window</h2>
                </div>
                <div className="tov-sum">
                  <div>
                    <span className="tov-ab-name">{u.id === "served" ? "Sessions served a note" : "Served notes applied"}</span>
                    <b className="tov-ab-a">{nOf >= RATE_MIN ? pct(nOk, nOf) : "—"}</b>
                    <small className="ap-muted">
                      {count(nOk)} of {count(nOf)} {u.id === "served" ? "sessions" : "notes the judge read"}
                    </small>
                  </div>
                  {u.id === "served" && rt && (
                    <div>
                      <span className="tov-ab-name">A note matched, by group</span>
                      <span>
                        <b>{rt.advice.share != null ? pctOf(rt.advice.share) : "—"}</b> <small>served</small> ·{" "}
                        <b>{rt.holdout.share != null ? pctOf(rt.holdout.share) : "—"}</b> <small>held out</small>
                      </span>
                      <small className="ap-muted">If these are close, the comparison is fair.</small>
                    </div>
                  )}
                </div>
              </section>
              <section className="tr-card" aria-labelledby="tov-d-trend">
                <div className="tr-card-head">
                  <h2 id="tov-d-trend">By {(up?.step ?? 7) === 1 ? "day" : "week"}</h2>
                </div>
                <TrendChart
                  unit={u.id === "served" ? "% of sessions served a note" : "% of served notes applied"}
                  labels={(up?.points ?? []).map((p) => day(p.from))}
                  show={pctOf}
                  lines={[{ name: u.label, cls: "served", values: vals, sessions: (up?.points ?? []).map((p) => p.of) }]}
                />
              </section>
              <section className="tr-card" aria-labelledby="tov-d-table">
                <div className="tr-card-head">
                  <h2 id="tov-d-table">{(up?.step ?? 7) === 1 ? "Day by day" : "Week by week"}</h2>
                </div>
                <Table<{ from: number; to: number; of: number; n: number }>
                  label={`${u.label} by point`}
                  rows={up?.points ?? []}
                  sort="when"
                  rowKey={(p) => String(p.from)}
                  cols={[
                    { id: "when", head: (up?.step ?? 7) === 1 ? "Day" : "Week", cell: (p) => spanOf(up?.step ?? 7, p.from, p.to), by: (p) => p.from },
                    { id: "of", head: u.id === "served" ? "Sessions" : "Notes judged", num: true, cell: (p) => count(p.of) },
                    { id: "n", head: u.id === "served" ? "Served a note" : "Applied", num: true, cell: (p) => count(p.n) },
                    { id: "share", head: "Share", num: true, cell: (p) => (p.of >= RATE_MIN ? pct(p.n, p.of) : <Dash />) },
                  ]}
                />
              </section>
              {u.id === "served" && (reach?.top_served?.length ?? 0) > 0 && (
                <section className="tr-card" aria-labelledby="tov-d-top">
                  <div className="tr-card-head">
                    <h2 id="tov-d-top">Served most</h2>
                  </div>
                  <PartsTable
                    head={["Note", "Sessions"]}
                    rows={reach!.top_served!.slice(0, 5).map((x) => [x.key, count(x.sessions)])}
                  />
                </section>
              )}
              <section className="tr-card" aria-labelledby="tov-d-parts">
                <div className="tr-card-head">
                  <h2 id="tov-d-parts">What goes into it</h2>
                </div>
                <PartsTable
                  rows={
                    u.id === "served"
                      ? [
                          ["Sessions in the window", count(nOf)],
                          ["Served at least one note, compiled skill or learned preference", count(nOk)],
                        ]
                      : [
                          ["Team notes served that the judge read", count(nOf)],
                          ["Applied, by the judge", count(nOk)],
                        ]
                  }
                />
              </section>
            </>
          );
        })()
      ) : (
        <p className="ap-muted">This figure has nothing to show yet.</p>
      )}
    </article>
  );
}

/** A small table of counts: a label and one value, or a value for each group. */
function PartsTable({ rows, two, head }: { rows: string[][]; two?: boolean; head?: string[] }) {
  const h = head ?? (two ? ["Count", "Served", "Held out"] : ["Count", ""]);
  return (
    <div className="tov-scroll">
      <table className="lv-table tov-table">
        <thead>
          <tr>
            {h.map((x, i) => (
              <th key={i} className={i ? "lv-num" : undefined}>
                {x}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((r) => (
            <tr key={r[0]}>
              {r.map((x, i) => (
                <td key={i} className={i ? "lv-num" : undefined}>
                  {x}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

/** A table's columns, each sorting by its own figure; the first click on one sorts most first. */
type Col<T> = {
  id: string;
  head: string;
  title?: string;
  num?: boolean;
  cell: (r: T) => React.ReactNode;
  by?: (r: T) => number | string;
};

function Table<T>({
  rows,
  cols,
  sort: first,
  rowKey,
  onRow,
  label,
}: {
  rows: T[];
  cols: Col<T>[];
  /** The column it sorts by at first. */
  sort: string;
  rowKey: (r: T) => string;
  onRow?: (r: T) => void;
  label: string;
}) {
  const [sort, setSort] = useState<{ id: string; desc: boolean }>({ id: first, desc: true });
  const col = cols.find((c) => c.id === sort.id);
  const sorted = useMemo(() => {
    if (!col?.by) return rows;
    const by = col.by;
    return [...rows].sort((a, b) => {
      const x = by(a);
      const y = by(b);
      const c = typeof x === "number" && typeof y === "number" ? x - y : String(x).localeCompare(String(y));
      return sort.desc ? -c : c;
    });
  }, [rows, col, sort.desc]);
  return (
    <div className="tov-scroll">
      <table className="lv-table tov-table" aria-label={label}>
        <thead>
          <tr>
            {cols.map((c) => (
              <th
                key={c.id}
                className={c.num ? "lv-num" : undefined}
                title={c.title}
                aria-sort={sort.id === c.id ? (sort.desc ? "descending" : "ascending") : undefined}
              >
                {c.by ? (
                  <button
                    type="button"
                    className={`tov-sort${sort.id === c.id ? " on" : ""}`}
                    onClick={() => setSort((s) => ({ id: c.id, desc: s.id === c.id ? !s.desc : true }))}
                  >
                    {c.head}
                    {sort.id === c.id ? (sort.desc ? "\u00a0↓" : "\u00a0↑") : ""}
                  </button>
                ) : (
                  c.head
                )}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {sorted.map((r) => (
            <tr
              key={rowKey(r)}
              className={onRow ? "tov-row" : undefined}
              onClick={onRow ? () => onRow(r) : undefined}
            >
              {cols.map((c) => (
                <td key={c.id} className={c.num ? "lv-num trs-mono" : undefined}>
                  {c.cell(r)}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

/** A person's name, as a link to their sessions in Traces. */
function PersonLink({ user, onUser }: { user: string; onUser?: (u: string) => void }) {
  if (!onUser) return <span className="tov-who">{user}</span>;
  return (
    <button
      type="button"
      className="ap-link tov-who"
      title={`${user}'s sessions`}
      onClick={(e) => {
        e.stopPropagation();
        onUser(user);
      }}
    >
      {user}
    </button>
  );
}

function Section({ id, title, lede, children }: { id: string; title: string; lede?: string; children: React.ReactNode }) {
  return (
    <section className="tov-sec" aria-labelledby={`tov-${id}`}>
      <h2 id={`tov-${id}`}>{title}</h2>
      {lede && <p className="ap-muted ap-small tov-lede">{lede}</p>}
      {children}
    </section>
  );
}

export function TeamOverview({
  sel,
  days,
  started,
  q,
  onUser,
  onTrace,
}: {
  sel: Selection;
  days: number;
  /** Who started the sessions counted: a person (``), a script (`script`), or either (`all`). */
  started: string;
  /** The search: people (and sessions) whose name holds it. */
  q: string;
  /** Opens a person's sessions in Traces. */
  onUser: (user: string) => void;
  /** Opens a session's trace. */
  onTrace: (id: string) => void;
}) {
  const scope = JSON.stringify([sel.org, sel.team, sel.branch]);
  // The figure open in its side panel, if any.
  const [open, onOpen] = useState<string | null>(null);
  const sessions = useRead<Sessions>(`${scope}:${days}:${started}`, () =>
    browse<Sessions>(
      {
        op: "agent_sessions",
        whose: "all",
        days,
        limit: 1,
        ...(started === "all" ? {} : { automated: started === "script" }),
      },
      sel,
    ),
  );
  // The comparison of team notes against held out, as the savings report makes it, and the sessions served a note.
  const savings = useRead<Savings>(`savings:${scope}:${days}`, () => browse<Savings>({ op: "savings", days }, sel));
  const activity = useRead<Activity>(`activity:${scope}:${days}`, () =>
    call<Activity>({ org: sel.org, team: sel.team }, "admin", { op: "activity", sinceDays: days, limit: 1 }),
  );
  // Not waited on: a first read the server hasn't kept takes many seconds, so it answers `working` and is asked again.
  const contrib = useWorkedOut<Contributors>(`${scope}:${days}`, () =>
    call<Contributors | { working: true }>({ org: sel.org, team: sel.team }, "admin", {
      op: "contributors",
      days,
      wait: false,
    }),
  );

  const w = q.trim().toLowerCase();
  const keep = (user: string) => !w || user.toLowerCase().includes(w);
  const people = (sessions.data?.by_person ?? []).filter((p) => keep(p.user));
  const givers = (contrib.data?.people ?? []).filter((p) => keep(p.user));
  const helpful = (contrib.data?.top_sessions ?? []).filter(
    (s) => !w || s.user.toLowerCase().includes(w) || s.title.toLowerCase().includes(w),
  );
  const prs = sessions.data?.prs;
  const reverts = (prs?.reverts ?? []).filter((r) => keep(r.user));

  if (sessions.error) {
    const off = sessions.error instanceof ApiError && /activity/i.test(sessions.error.message);
    return off ? (
      <p className="ap-pad ap-muted">
        Activity is off for this org: admins see no one&rsquo;s sessions. An owner can turn it on in the org&rsquo;s
        settings.
      </p>
    ) : (
      <p className="ap-pad ap-error" role="alert">
        {errorText(sessions.error)}{" "}
        <button className="ap-btn2" onClick={sessions.retry}>
          Try again
        </button>
      </p>
    );
  }
  if (!sessions.ready) return <p className="ap-pad ap-muted">Reading the team&rsquo;s sessions…</p>;
  const s = sessions.data!;
  if (!s.by_person) {
    return (
      <p className="ap-pad ap-muted">
        This server doesn&rsquo;t sum sessions by person yet: the Overview shows once it does.
      </p>
    );
  }
  const t = s.totals;
  const merged = prs?.merged ?? 0;
  const withOutcome = t.with_outcome ?? 0;
  const tiles: [string, string, string, string?][] = [
    ["Sessions", t.sessions.toLocaleString(), `in ${s.days} days`],
    ["People", (s.people?.length ?? 0).toLocaleString(), "active in the window"],
    [
      "Spend",
      t.cost_usd != null ? money(t.cost_usd) : "—",
      t.priced ? `over ${t.priced.toLocaleString()} priced sessions` : "no usage sent yet",
      "At list price, over the sessions whose usage was sent and priced.",
    ],
    [
      "Went well",
      withOutcome >= RATE_MIN ? pct(t.went_well ?? 0, withOutcome) : withOutcome ? `${t.went_well} of ${withOutcome}` : "—",
      withOutcome >= RATE_MIN
        ? `of ${withOutcome.toLocaleString()} with an outcome`
        : withOutcome
          ? "with an outcome; too few for a rate"
          : "no outcome settled yet",
    ],
    ["PRs merged", merged.toLocaleString(), "PRs from agent sessions"],
    [
      "Sessions helped",
      contrib.data ? contrib.data.helped_sessions.toLocaleString() : "—",
      contrib.error ? "couldn't be read" : contrib.working ? "being worked out" : "by a teammate's advice",
      "Sessions in the window a team note helped, learned at least partly from someone else's sessions.",
    ],
    [
      "Reverted",
      (prs?.reverted ?? 0).toLocaleString(),
      "or caused a regression",
    ],
  ];
  // A figure opened in full, in place of the overview.
  const noAdvice = contrib.data && contrib.data.notes_from_people === 0;
  const maxDay = Math.max(0, ...(prs?.merged_by_day ?? []));

  return (
    <>
      {open && (
        <MetricPanel label={USAGE.some((u) => u.id === open) ? "All memory" : "Team notes vs held out"} onClose={() => onOpen(null)}>
          {!savings.ready || !activity.ready ? (
            <p className="ap-pad ap-muted">Reading the figure…</p>
          ) : (
            <MetricDetail id={open} sv={savings.data} ac={activity.data} s={s} />
          )}
        </MetricPanel>
      )}
      <dl className="trs-tiles">
        {tiles.map(([label, value, small, title]) => (
          <div key={label} title={title}>
            <dt>{label}</dt>
            <dd>
              <span className="trs-fig">
                <span className="trs-value">{value}</span>
                <small>{small}</small>
              </span>
            </dd>
          </div>
        ))}
      </dl>

      {savings.data?.matched && <Arms sv={savings.data} on={open} onOpen={onOpen} />}
      <Usage ac={activity.data} s={s} onOpen={onOpen} />

      <Section
        id="contrib"
        title="Contributors"
        lede="Whose sessions taught team advice that later helped other people. A note learned from several people's sessions is shared between them, by each one's share of those sessions; a person's own sessions don't count."
      >
        {contrib.error ? (
          <p className="ap-muted">
            {contrib.error instanceof ApiError && contrib.error.status === 400
              ? "This server doesn't credit contributors yet."
              : errorText(contrib.error)}{" "}
            <button className="ap-btn2" onClick={contrib.retry}>
              Try again
            </button>
          </p>
        ) : contrib.working ? (
          <p className="ap-muted">Working out who taught what…</p>
        ) : !contrib.ready ? (
          <p className="ap-muted">Reading the team&rsquo;s advice…</p>
        ) : noAdvice ? (
          <p className="ap-muted">
            Not enough shared advice yet. Team advice is shared once it is learned from several people&rsquo;s
            sessions; this ranks who taught it once there is some.
          </p>
        ) : givers.length ? (
          <Table<Contributor>
            label="Contributors"
            rows={givers}
            sort="helped"
            rowKey={(r) => r.user}
            onRow={(r) => !r.imported && onUser(r.user)}
            cols={[
              {
                id: "user",
                head: "Person",
                by: (r) => r.user,
                cell: (r) =>
                  r.imported ? (
                    <span className="ap-muted" title="Runs imported as the org's, graded elsewhere">
                      Imported runs
                    </span>
                  ) : (
                    <PersonLink user={r.user} onUser={onUser} />
                  ),
              },
              { id: "taught", head: "Advice taught", num: true, by: (r) => r.taught, cell: (r) => r.taught },
              {
                id: "ratified",
                head: "Ratified",
                num: true,
                title: "Of the notes they taught, those ratified",
                by: (r) => r.ratified,
                cell: (r) => r.ratified,
              },
              {
                id: "helped",
                head: "Others helped",
                num: true,
                title: "Other people's sessions their notes helped, shared between co-teachers",
                by: (r) => r.helped,
                cell: (r) => credit(r.helped),
              },
              {
                id: "reach",
                head: "Reach",
                num: true,
                title: "Other people their notes were served to",
                by: (r) => r.reach,
                cell: (r) => (r.reach ? `${r.reach} ${r.reach === 1 ? "person" : "people"}` : <Dash />),
              },
              {
                id: "hit",
                head: "Hit rate",
                num: true,
                title: `Of others' sessions their notes were served in, the share that went well (shown past ${RATE_MIN} with an outcome)`,
                by: (r) => (r.good + r.bad >= RATE_MIN ? r.good / (r.good + r.bad) : -1),
                cell: (r) => rate(r.good, r.good + r.bad),
              },
              {
                id: "merged",
                head: "Helped toward a merged PR",
                num: true,
                title: "Of the sessions their notes helped, those that merged a PR",
                by: (r) => r.helped_merged,
                cell: (r) => credit(r.helped_merged),
              },
            ]}
          />
        ) : (
          <p className="ap-muted">{w ? "No one matches." : "No one taught team advice yet."}</p>
        )}
      </Section>

      <Section
        id="usage"
        title="Usage per person"
        lede="Who runs the agent, at what cost, and how it goes. A row opens their sessions."
      >
        {people.length ? (
          <Table<Person>
            label="Usage per person"
            rows={people}
            sort="sessions"
            rowKey={(r) => r.user}
            onRow={(r) => onUser(r.user)}
            cols={[
              { id: "user", head: "Person", by: (r) => r.user, cell: (r) => <PersonLink user={r.user} onUser={onUser} /> },
              { id: "sessions", head: "Sessions", num: true, by: (r) => r.sessions, cell: (r) => r.sessions.toLocaleString() },
              {
                id: "cost",
                head: "Spend",
                num: true,
                title: "At list price, over their priced sessions",
                by: (r) => r.cost_usd ?? -1,
                cell: (r) => (r.cost_usd != null ? money(r.cost_usd) : <Dash />),
              },
              { id: "tokens", head: "Tokens", num: true, by: (r) => r.tokens, cell: (r) => (r.tokens ? count(r.tokens) : <Dash />) },
              { id: "turns", head: "Turns", num: true, title: "Model replies", by: (r) => r.turns, cell: (r) => (r.turns ? count(r.turns) : <Dash />) },
              { id: "tools", head: "Tool calls", num: true, by: (r) => r.tool_calls, cell: (r) => (r.tool_calls ? count(r.tool_calls) : <Dash />) },
              {
                id: "errors",
                head: "Tool errors",
                num: true,
                title: "Of the calls whose client counted failures, those that failed",
                by: (r) => (r.tool_calls_checked ? r.tool_errors / r.tool_calls_checked : -1),
                cell: (r) =>
                  r.tool_calls_checked ? (
                    r.tool_calls_checked >= RATE_MIN ? (
                      `${((100 * r.tool_errors) / r.tool_calls_checked).toFixed(1)}%`
                    ) : (
                      `${r.tool_errors} of ${r.tool_calls_checked}`
                    )
                  ) : (
                    <Dash />
                  ),
              },
              {
                id: "well",
                head: "Went well",
                num: true,
                title: `Of their sessions with an outcome (a share past ${RATE_MIN})`,
                by: (r) => (r.with_outcome >= RATE_MIN ? r.went_well / r.with_outcome : -1),
                cell: (r) => rate(r.went_well, r.with_outcome),
              },
              {
                id: "kinds",
                head: "Top task types",
                cell: (r) =>
                  r.kinds.length ? (
                    <span className="ap-small tov-kinds">
                      {r.kinds.map((k) => k.situation || k.category || k.key).join(", ")}
                    </span>
                  ) : (
                    <Dash />
                  ),
              },
              {
                id: "last",
                head: "Last active",
                by: (r) => r.last_at,
                cell: (r) => (
                  <span className="ap-muted ap-small" title={when(r.last_at)}>
                    {day(r.last_at)}
                  </span>
                ),
              },
            ]}
          />
        ) : (
          <p className="ap-muted">{w ? "No one matches." : `No sessions in the last ${s.days} days.`}</p>
        )}
      </Section>

      <Section
        id="helpful"
        title="Most helpful sessions"
        lede="Sessions team advice was learned from, by how many later sessions of other people that advice helped. Each opens its trace."
      >
        {contrib.data && !noAdvice ? (
          helpful.length ? (
            <Table<Helpful>
              label="Most helpful sessions"
              rows={helpful}
              sort="helped"
              rowKey={(r) => r.id}
              onRow={(r) => onTrace(r.id)}
              cols={[
                {
                  id: "title",
                  head: "Session",
                  cell: (r) => (
                    <span className="tov-title" title={r.title}>
                      {r.title || "(no request)"}
                    </span>
                  ),
                },
                {
                  id: "user",
                  head: "Whose",
                  by: (r) => r.user,
                  cell: (r) => <PersonLink user={r.user} onUser={r.user === "imported" ? undefined : onUser} />,
                },
                {
                  id: "at",
                  head: "When",
                  by: (r) => r.at,
                  cell: (r) => (
                    <span className="ap-muted ap-small" title={when(r.at)}>
                      {day(r.at)}
                    </span>
                  ),
                },
                { id: "notes", head: "Notes learned", num: true, by: (r) => r.notes, cell: (r) => r.notes },
                { id: "helped", head: "Later sessions helped", num: true, by: (r) => r.helped, cell: (r) => r.helped },
                {
                  id: "merged",
                  head: "With a merged PR",
                  num: true,
                  by: (r) => r.helped_merged,
                  cell: (r) => r.helped_merged,
                },
              ]}
            />
          ) : (
            <p className="ap-muted">
              {w ? "Nothing matches." : `No session's advice helped someone else in the last ${s.days} days.`}
            </p>
          )
        ) : (
          <p className="ap-muted">
            {contrib.data
              ? "Not enough shared advice yet."
              : contrib.error
                ? "Couldn't be read."
                : contrib.working
                  ? "Working out who taught what…"
                  : "Reading…"}
          </p>
        )}
      </Section>

      <Section
        id="prs"
        title="PRs from agent sessions"
        lede="The PRs agents opened or pushed to, as their transcripts show, and what GitHub said became of them. A PR several sessions touched counts once (once per person in the table)."
      >
        <div className="tov-two">
          <div>
            <h3>Merged per day</h3>
            {merged ? (
              <>
                <div className="tov-cols" role="img" aria-label="PRs merged each day">
                  {(prs?.merged_by_day ?? []).map((n, i) => (
                    <span
                      key={i}
                      title={`${n} merged`}
                      style={{ height: maxDay ? `${Math.max(n ? 6 : 1, (100 * n) / maxDay)}%` : undefined }}
                    />
                  ))}
                </div>
                <p className="ap-muted ap-small tov-axis">
                  <span>{s.days} days ago</span>
                  <span>today · {merged.toLocaleString()} merged</span>
                </p>
              </>
            ) : (
              <p className="ap-muted">No PR from an agent session merged in the last {s.days} days.</p>
            )}
          </div>
          <div>
            <h3>Recent reverts and regressions</h3>
            {reverts.length ? (
              <Table<Revert>
                label="Recent reverts and regressions"
                rows={reverts}
                sort="at"
                rowKey={(r) => `${prName(r)}:${r.kind}`}
                onRow={(r) => onTrace(r.session)}
                cols={[
                  { id: "pr", head: "PR", cell: (r) => <span className="trs-mono">{prName(r)}</span> },
                  { id: "user", head: "Whose", cell: (r) => <PersonLink user={r.user} onUser={onUser} /> },
                  {
                    id: "what",
                    head: "What happened",
                    cell: (r) =>
                      r.kind === "reverted"
                        ? `Reverted${r.by != null ? ` by #${r.by}` : ""}`
                        : `Regression${r.by != null ? `, fixed by #${r.by}` : ""}`,
                  },
                  {
                    id: "at",
                    head: "When",
                    by: (r) => r.at,
                    cell: (r) => (
                      <span className="ap-muted ap-small" title={when(r.at)}>
                        {day(r.at)}
                      </span>
                    ),
                  },
                ]}
              />
            ) : (
              <p className="ap-muted">None in the last {s.days} days.</p>
            )}
          </div>
        </div>
        <h3 className="tov-gap">Per person</h3>
        {people.some((p) => p.prs.opened) ? (
          <Table<Person>
            label="PRs per person"
            rows={people.filter((p) => p.prs.opened)}
            sort="merged"
            rowKey={(r) => r.user}
            onRow={(r) => onUser(r.user)}
            cols={[
              { id: "user", head: "Person", by: (r) => r.user, cell: (r) => <PersonLink user={r.user} onUser={onUser} /> },
              { id: "opened", head: "Opened", num: true, by: (r) => r.prs.opened, cell: (r) => r.prs.opened },
              { id: "merged", head: "Merged", num: true, by: (r) => r.prs.merged, cell: (r) => r.prs.merged },
              {
                id: "rate",
                head: "Merge rate",
                num: true,
                title: `Merged ÷ (merged + closed unmerged); still-open PRs are left out (a share past ${RATE_MIN})`,
                by: (r) => {
                  const d = r.prs.merged + r.prs.closed;
                  return d >= RATE_MIN ? r.prs.merged / d : -1;
                },
                cell: (r) => rate(r.prs.merged, r.prs.merged + r.prs.closed),
              },
              {
                id: "standing",
                head: "Stood 14 days",
                num: true,
                title: "Merged at least 14 days ago, with no revert or regression since",
                by: (r) => r.prs.standing,
                cell: (r) => r.prs.standing,
              },
              { id: "reverted", head: "Reverted", num: true, by: (r) => r.prs.reverted, cell: (r) => r.prs.reverted },
              {
                id: "ttm",
                head: "Median to merge",
                num: true,
                title: "From their first session on a PR to its merge",
                by: (r) => r.prs.median_hours_to_merge ?? Infinity,
                cell: (r) => (r.prs.median_hours_to_merge != null ? hours(r.prs.median_hours_to_merge) : <Dash />),
              },
              {
                id: "spm",
                head: "Spend per merge",
                num: true,
                title: "Their spend ÷ their merged PRs",
                by: (r) => (r.prs.merged && r.cost_usd != null ? r.cost_usd / r.prs.merged : -1),
                cell: (r) => (r.prs.merged && r.cost_usd != null ? money(r.cost_usd / r.prs.merged) : <Dash />),
              },
              {
                id: "repos",
                head: "Repos",
                cell: (r) => <span className="ap-small tov-kinds">{r.prs.repos.join(", ")}</span>,
              },
            ]}
          />
        ) : (
          <p className="ap-muted">
            {w ? "No one matches." : `No PR from an agent session in the last ${s.days} days.`}
          </p>
        )}
      </Section>
    </>
  );
}
