// What the team's memory did, on Usage for the org's admins (TeamUsage.tsx): how much of it was used, how sessions served
// a note went beside those held out, who taught advice that helped other people (`/admin {op: "contributors"}`), and the
// sessions whose advice helped others most. Rates show only past a few sessions. A person opens their profile, a session
// its trace, and a figure its trend and what goes into it.
import "./traces.css";
import { useEffect, useMemo, useState } from "react";
import { ApiError, errorText } from "../transport";
import { InfoTip } from "../memory/InfoTip";
import { browse, call, keep, keptAs } from "../memory/api";
import type { Selection } from "../memory/types";
import {
  count,
  money,
  perSession,
  repeatsPer100,
  teamRepeatsPer100,
  type Rules,
  type Stepped,
  type Totals,
} from "./traceStats";
import { Panel, n0 } from "./usageCharts";
import type { Book } from "./usageData";

/** The fewest sessions (or PRs) behind a rate before it is shown: under it, the raw counts alone. */
const RATE_MIN = 5;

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
  /** Each day of the window: the served team notes the judge read, and those applied. */
  by_day?: { day: string | null; notes_judged?: number; notes_applied?: number }[];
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
const day = (us: number) => new Date(us / 1000).toLocaleDateString(undefined, { month: "short", day: "numeric" });

export function Dash() {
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
  /** Its name on the page; `label` is said where it is opened. */
  short: string;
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
    short: "Step-ins a session",
    label: "Human interventions",
    sub: "per session, lower is better",
    title: "How often the person stepped in on their agent: corrected requests, interrupts and messages sent while it was working, per session.",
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
      ["Messages while it worked", n(a.stepped_in.mid_turn)],
    ],
  },
  {
    id: "repeats",
    short: "Repeat corrections",
    label: "Repeat corrections",
    sub: "per 100 checked sessions, lower is better (early)",
    title: "A rule a person had to tell their agent although it was already a team rule when the session began, per 100 checked sessions.",
    how: `Early: a model compares each rule told with the team's rules, and its matches haven't been checked by hand yet. A rule said several times in one session counts once. Sessions graded before this check are left out. Handed: the session had been given that rule before the person told it. The older rate, which needs no team rule, counts a rule a teammate told earlier: ${REPEAT_RULE}. Preventable: told earlier by at least two others.`,
    per: "per 100 sessions",
    unit: "Repeat corrections per 100 checked sessions",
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
    short: "PRs merged",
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
    short: "PRs kept",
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
    short: "Review rounds a PR",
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
    short: "CI green first time",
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
    short: "Cost a session",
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
    short: "Tokens a session",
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
    short: "Turns to finish",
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
    short: "Repeat lookups",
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
export function TrendChart({
  unit,
  labels,
  lines,
  show,
  of = "sessions",
}: {
  unit: string;
  labels: string[];
  lines: { name: string; cls: string; values: (number | null)[]; sessions: number[] }[];
  show: (v: number) => string;
  /** What a point's count is of. */
  of?: string;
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
                <span className="ap-muted">({count(l.sessions[at] ?? 0)} {of})</span>
              </span>
            ))}
          </span>
        )}
      </div>
    </div>
  );
}

/** Sessions served a team note against those the holdout withheld it from, one row a figure with a bar of how far apart
 * they were; the figures that say nothing yet are named under them. A row opens its detail. */
function Arms({ sv, on, onOpen }: { sv: Savings; on?: string | null; onOpen: (id: string) => void }) {
  const m = sv.matched!;
  // The top card has the other two.
  const rows = METRICS.filter((mt) => !VERSUS.includes(mt.id)).map((mt) => {
    const a = mt.of(m.advice, wholeOf(sv, "advice"));
    const b = mt.of(m.holdout, wholeOf(sv, "holdout"));
    return { mt, a, b, r: relOf(mt, a, b) };
  });
  const telling = rows.filter((x) => x.r != null && said(x.mt, x.a!, x.b!) !== "same");
  const rest = rows.filter((x) => !telling.includes(x));
  // A bar is as long as the gap its label says: points for a share, else a share of the held-out figure.
  const gap = (x: (typeof rows)[number]) => (x.mt.show === pctOf ? Math.abs(x.a! - x.b!) : Math.abs(x.r!));
  const better = telling.filter((x) => x.r! > 0).sort((x, y) => gap(y) - gap(x));
  const worse = telling.filter((x) => x.r! < 0).sort((x, y) => gap(y) - gap(x));
  const most = Math.max(...telling.map(gap), 0.01);
  return (
    <Panel
      title="With a team note, and without"
      cls="tu-w8"
      tip={`Sessions a team note matched, over the last ${sv.days ?? 30} days: ${n0(m.advice.sessions)} were given it, ${n0(m.holdout.sessions)} were held out. Not a randomized comparison: these sessions can differ in more than the note, so a gap isn't proof the note caused it. Select a figure for its details.`}
      end={
        <span className="tu-aside tu-arms-key">
          <span><i className="tu-good" /> Better with it</span>
          <span><i className="tu-worse" /> Worse</span>
        </span>
      }
    >
      {telling.length > 0 && (
        <ul className="tu-arms">
          <li className="tu-arms-h" aria-hidden>
            <span />
            <span>With</span>
            <span>Without</span>
            <span />
          </li>
          {[...better, ...worse].map((x) => {
            const { mt, a, b, r } = x;
            return (
            <li key={mt.id}>
              <button type="button" className={on === mt.id ? "tu-on" : ""} onClick={() => onOpen(mt.id)} title={mt.title}>
                <span>{mt.short}</span>
                <b>{mt.show(a!)}</b>
                <span className="tu-mid">{mt.show(b!)}</span>
                <span className="tu-arms-bar">
                  <span>
                    <i className={r! > 0 ? "tu-good" : "tu-worse"} style={{ width: `${Math.max(3, (100 * gap(x)) / most)}%` }} />
                  </span>
                  <em>{said(mt, a!, b!).replace("1 points", "1 point")}</em>
                </span>
              </button>
            </li>
            );
          })}
        </ul>
      )}
      {rest.length > 0 && (
        <p className="tu-small tu-mid">
          {telling.length ? "No difference, or too few sessions yet: " : "Too few sessions to compare yet: "}
          {rest.map((x, i) => (
            <span key={x.mt.id}>
              {i > 0 && ", "}
              <button type="button" className="tu-link" onClick={() => onOpen(x.mt.id)}>
                {x.mt.short.toLowerCase().replace(/^pr/, "PR").replace(/^ci/, "CI").replace("a pr", "a PR")}
              </button>
            </span>
          ))}
          .
        </p>
      )}
    </Panel>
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

/** How much the memory was used: sessions served a note and notes applied, each opening its detail, then the sessions a
 * teammate's advice helped. */
function Used({ ac, s, helped, onOpen }: { ac: Activity | undefined; s: Sessions; helped: [string, string]; onOpen: (id: string) => void }) {
  const reach = ac?.serving;
  const ap = s.totals.notes_applied;
  const bar = (id: string, name: string, k: number, of: number, what: string) => (
    <button type="button" className="tu-used" onClick={() => onOpen(id)} title={USAGE.find((u) => u.id === id)!.title}>
      <span>{name}</span>
      <b>{of >= RATE_MIN ? pct(k, of) : "—"}</b>
      <span className="tu-meter-bar">
        <i style={{ width: of >= RATE_MIN ? pct(k, of) : 0 }} />
      </span>
      <small>{of >= RATE_MIN ? `${n0(k)} of ${n0(of)} ${what}` : "Too few yet"}</small>
    </button>
  );
  return (
    <Panel title="How much it was used" cls="tu-w4" tip="Every session that reached the memory, from any client and by scripts too, so more than the agent sessions counted at the top of the page.">
      <div className="tu-used-n" title="Sessions a team note helped, learned at least partly from someone else's sessions.">
        <b className="tu-big">{helped[0]}</b>
        <span>sessions helped by a teammate&apos;s advice{helped[1] && `, ${helped[1]}`}</span>
      </div>
      {bar("served", "Sessions given a note", reach?.sessions_served ?? 0, reach?.sessions ?? 0, "sessions")}
      {bar("applied", "Notes the agent used", ap?.applied ?? 0, ap?.judged ?? 0, "notes checked")}
    </Panel>
  );
}

/** Everyone's sessions in Traces, or one person's, by how many later ones they helped. */
const helpfulLink = (days: number, user?: string) => `#/sessions?${new URLSearchParams({ show: "all", sort: "helped", days: String(days), ...(user && { user }) })}`;

/** The fewest rows a list shows before the rest are asked for. */
const TOP = 5;

/** A short ranked list, the rest a click away: who or what, a line on it, its figure and a bar. */
function Leaders({ rows, unit, more }: { more?: { href: string; say: string }; rows: { key: string; name: string; line: string; v: number; say: string; title?: string; to?: string }[]; unit: string }) {
  const [all, setAll] = useState(false);
  const top = Math.max(...rows.map((r) => r.v), 0.01);
  return (
    <>
      <ol className="tu-lead">
        {(all ? rows : rows.slice(0, TOP)).map((r) => {
          const inner = (
            <>
              <span className="tu-lead-n">
                <b>{r.name}</b>
                <small>{r.line}</small>
              </span>
              <span className="tu-lead-v">
                <b>{r.say}</b>
                <span className="tu-meter-bar">
                  <i style={{ width: `${(100 * r.v) / top}%` }} />
                </span>
              </span>
            </>
          );
          return (
            <li key={r.key} title={r.title}>
              {r.to ? <a href={r.to}>{inner}</a> : <span>{inner}</span>}
            </li>
          );
        })}
      </ol>
      {more ? (
        <a className="tu-all" href={more.href}>
          {more.say} →
        </a>
      ) : rows.length > TOP && (
        <button type="button" className="tu-all" aria-expanded={all} onClick={() => setAll(!all)}>
          {all ? "Show fewer" : `Show all ${rows.length} ${unit}`}
        </button>
      )}
    </>
  );
}

/** The panel a figure opens in, over the Overview's right side as a trace opens beside its list, the table still in
 * view: closed by its button or Escape. `tools` are more buttons beside that one. */
export function MetricPanel({ label, tools, onClose, children }: { label?: string; tools?: React.ReactNode; onClose: () => void; children: React.ReactNode }) {
  useEffect(() => {
    const esc = (e: KeyboardEvent) => e.key === "Escape" && onClose();
    document.addEventListener("keydown", esc);
    return () => document.removeEventListener("keydown", esc);
  }, [onClose]);
  return (
    <aside className="tov-panel" aria-label="Metric details">
      <div className="tov-panel-bar">
        {label && <span className="ap-muted ap-small">{label}</span>}
        {tools}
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
    <article className={mt && m ? "tu-wd" : "tov-detail"} aria-label={mt?.label}>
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
              <header>
                <div className="tu-wd-h">
                  <h2>{mt.label}</h2>
                  {r != null && <span className={`tov-pill-verdict ${Math.round(100 * r) === 0 ? "" : r > 0 ? "good" : "bad"}`}>{said(mt, a!, b!)}</span>}
                </div>
                <p>
                  {mt.title} {mt.better === "lower" ? "Lower" : "Higher"} is better.
                </p>
              </header>
              <section>
                <div className="tu-wd-h">
                  <h3>With notes vs without</h3>
                  <small>All sessions, {sv?.days ?? 30} days</small>
                </div>
                <div className="tu-wd-vs">
                  <div className="with">
                    <span>With notes</span>
                    <span>
                      <b>{big(a)}</b> {a != null && mt.per}
                    </span>
                    <small>over {count(m.advice.sessions)} matched sessions</small>
                  </div>
                  <div className="without">
                    <span>Without notes</span>
                    <span>
                      <b>{big(b)}</b> {b != null && mt.per}
                    </span>
                    <small>over {count(m.holdout.sessions)} matched sessions</small>
                  </div>
                  <div className={r == null || Math.round(100 * r) === 0 ? "" : r > 0 ? "with" : "without"}>
                    <span>Difference</span>
                    <b>{r != null ? said(mt, a!, b!) : "—"}</b>
                    <small>{mt.better === "lower" ? "Lower" : "Higher"} is better</small>
                  </div>
                </div>
                <p className="tu-wd-note">Only sessions a team note matched are compared: some were given it, the rest had it held back. This is not a randomized comparison, so a gap isn&apos;t proof the notes caused it.</p>
              </section>
              <section>
                <div className="tu-wd-h">
                  <h3>By {step === 1 ? "day" : "week"}</h3>
                  <div className="tov-ab-key ap-small">
                    <span>
                      <i className="good" /> With notes
                    </span>
                    <span>
                      <i className="held" /> Without notes
                    </span>
                  </div>
                </div>
                <TrendChart
                  unit={mt.unit}
                  labels={labels}
                  show={mt.show}
                  lines={[
                    { name: "Without notes", cls: "held", values: ho, sessions: pts.map((p) => p.holdout.sessions) },
                    { name: "With notes", cls: "served", values: sa, sessions: pts.map((p) => p.advice.sessions) },
                  ]}
                />
              </section>
              <section className="tu-wd-weeks">
                <h3>
                  {step === 1 ? "Day" : "Week"} by {step === 1 ? "day" : "week"}
                </h3>
                <Table<(typeof pts)[number]>
                  label={`${mt.label} by ${step === 1 ? "day" : "week"}`}
                  rows={pts}
                  sort="when"
                  rowKey={(p) => String(p.from)}
                  cols={[
                    { id: "when", head: step === 1 ? "Day" : "Week", cell: (p) => spanOf(step, p.from, p.to), by: (p) => p.from },
                    { id: "s", head: "With notes", num: true, cell: (p) => <b>{big(pointOf(mt, p.advice))}</b> },
                    { id: "sn", head: "Sessions", num: true, cell: (p) => count(p.advice.sessions) },
                    { id: "h", head: "Without notes", num: true, cell: (p) => <b>{big(pointOf(mt, p.holdout))}</b> },
                    { id: "hn", head: "Sessions", num: true, cell: (p) => count(p.holdout.sessions) },
                    {
                      id: "d",
                      head: "Difference",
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
              <section>
                <h3>What goes into it</h3>
                <p className="tu-wd-note">{mt.how}</p>
                <PartsTable rows={mt.parts(m.advice, wholeOf(sv!, "advice")).map(([l, x], i) => [l, x, held[i]?.[1] ?? "—"])} two />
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
export function PartsTable({ rows, two, head }: { rows: string[][]; two?: boolean; head?: string[] }) {
  const h = head ?? (two ? ["Count", "With notes", "Without notes"] : ["Count", ""]);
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

export function Table<T>({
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

/** What `/browse {op: "taught"}` answers: one person's part of the contributors, their own to anyone. `good` and `bad`
 * (how others' sessions given their notes went) are the org's admins' alone to read. */
type Taught = {
  taught: number;
  helped: number;
  good?: number;
  bad?: number;
  sessions: { id: string; title: string; at: number; helped: number; notes: number }[];
};

/** One person's, read: nothing where the server doesn't answer it (one from before it, or a reader it refuses). */
function useTaught(sel: Selection, days: number, user: string | undefined, on: boolean) {
  const scope = JSON.stringify([sel.org, sel.team, sel.branch]);
  return useWorkedOut<Taught | null>(`taught:${scope}:${days}:${on ? (user ?? "") : "-"}`, () =>
    on ? browse<Taught | { working: true }>({ op: "taught", days, wait: false, ...(user && { user }) }, sel) : Promise.resolve(null),
  );
}

/** What a person's sessions taught the team, and whom it helped, on their page: beside another's where two are
 * compared. `user`: whose, for the org's admins; the reader's own without it. */
export function TaughtBy({ sel, days, a, b, own }: { sel: Selection; days: number; a: { user?: string; name: string }; b?: { user: string; name: string }; own?: boolean }) {
  const mine = useTaught(sel, days, a.user, true);
  const theirs = useTaught(sel, days, b?.user, !!b);
  // Not theirs to read, or not known here: the page is as it was.
  if (mine.error || (b && theirs.error)) return null;
  const x = mine.data;
  const y = theirs.data;
  const title = own ? "What your sessions taught" : b ? "What their sessions taught" : `What ${a.name}'s sessions taught`;
  const tip = `Advice the team's agents are given is learned from sessions like ${own ? "yours" : "theirs"}. A teammate's session counts as helped when it was given a note and the check on it found the note was of use. ${own ? "Your" : "Their"} own sessions don't count.`;
  if (!x || (b && !y))
    return (
      <Panel title={title} tip={tip} cls="tu-w12">
        <p className="tu-none">Working out what they taught…</p>
      </Panel>
    );
  const well = (t: Taught) => {
    const of = (t.good ?? 0) + (t.bad ?? 0);
    return of >= RATE_MIN ? pct(t.good!, of) : null;
  };
  const figures: [string, (t: Taught) => string | null, string][] = [
    ["Notes taught", (t) => n0(t.taught), "Team notes learned at least partly from these sessions, whenever they were."],
    ["Teammates' sessions helped", (t) => n0(t.helped), `Over the last ${days} days. A note several people taught counts for each of them.`],
    ["Went well when given one", well, "Of teammates' sessions given one of these notes, those that went well. Shown once there are at least 5."],
  ];
  if (!b && !x.taught)
    return (
      <Panel title={title} tip={tip} cls="tu-w12">
        <p className="tu-none">Nothing yet. A note is shared with the team once several people&apos;s sessions taught it.</p>
      </Panel>
    );
  const list = (t: Taught) => (
    <Leaders
      unit="sessions"
      more={own ? undefined : { href: helpfulLink(days, a.user), say: "See them all in Traces" }}
      rows={t.sessions.map((s) => ({
        key: s.id,
        name: s.title || "(no request)",
        line: `${day(s.at)} · ${n0(s.notes)} ${s.notes === 1 ? "note" : "notes"}`,
        v: s.helped,
        say: n0(s.helped),
        title: s.title,
        to: `#/sessions?${new URLSearchParams({ show: own ? "mine" : "all", open: s.id })}`,
      }))}
    />
  );
  return (
    <Panel title={title} tip={tip} cls="tu-w12" end={<span className="tu-aside">Last {days} days</span>}>
      <div className={`tu-taught${b ? " tu-taught-vs" : ""}`}>
        <dl>
          {b && (
            <div className="tu-taught-h">
              <dt />
              <dd>{a.name}</dd>
              <dd>{b.name}</dd>
            </div>
          )}
          {figures
            .filter(([, of]) => of(x) != null || (y && of(y) != null))
            .map(([name, of, how]) => (
              <div key={name} title={how}>
                <dt>{name}</dt>
                <dd>{of(x) ?? "—"}</dd>
                {b && <dd>{of(y!) ?? "—"}</dd>}
              </div>
            ))}
        </dl>
        {!b && x.sessions.length > 0 && (
          <div>
            <h3>
              The sessions that helped most <span className="tu-aside">Later sessions helped</span>
            </h3>
            {list(x)}
          </div>
        )}
      </div>
    </Panel>
  );
}

/** Who taught the advice that helped others, for the whole org: read once for the team's table and the memory's part.
 * Not waited on: a first read the server hasn't kept takes many seconds, so it answers `working` and is asked again. */
export function useContributors(sel: Selection, days: number, on: boolean) {
  const scope = JSON.stringify([sel.org, sel.team, sel.branch]);
  return useWorkedOut<Contributors | null>(`${on ? scope : "-"}:${days}`, () =>
    on ? call<Contributors | { working: true }>({ org: sel.org, team: sel.team }, "admin", { op: "contributors", days, wait: false }) : Promise.resolve(null),
  );
}
export type Contrib = ReturnType<typeof useContributors>;
/** Each person's part of the help advice gave teammates' sessions, 0 to 1, by their id in lower case: nothing while
 * it isn't known, or where advice has helped no one yet. */
export function helpShares(c: Contrib): Map<string, { share: number; taught: number }> | undefined {
  const all = c.data?.people ?? [];
  const credit = all.reduce((n, r) => n + r.helped, 0);
  return credit > 0 ? new Map(all.map((r) => [r.user.toLowerCase(), { share: r.helped / credit, taught: r.taught }])) : undefined;
}

/** Whether an id is one of the figures below: a link may name any. */
export const isFigure = (id: string) => [...METRICS, ...USAGE].some((x) => x.id === id);

/** The comparison of team notes against held out, as the savings report makes it: an org admin's. Read once, for the top
 * card and the memory's part. */
export function useSavings(sel: Selection, days: number, on: boolean) {
  const scope = JSON.stringify([sel.org, sel.team, sel.branch]);
  return useRead<Savings | null>(`savings:${on ? scope : "-"}:${days}`, () => (on ? browse<Savings>({ op: "savings", days }, sel) : Promise.resolve(null)));
}
type SavingsRead = ReturnType<typeof useSavings>;

/** The figures of that comparison the top card shows too, in its panels' order. */
export const VERSUS = ["interventions", "repeats"];

/** Those figures on the top card, a bar with notes beside one without, each opening its panel. */
export function Versus({ read, days, narrowed, onOpen }: { read: SavingsRead; days: number; narrowed: boolean; onOpen: (id: string) => void }) {
  const sv = read.data;
  const m = sv?.matched;
  if (read.error && !sv)
    return (
      <p className="tu-small tu-versus-n">
        Human interventions and repeat corrections couldn&apos;t be read.{" "}
        <button type="button" className="tu-link tu-under" onClick={read.retry}>
          Try again
        </button>
      </p>
    );
  if (!sv || !m) return <p className="tu-small tu-versus-n">{read.ready ? "Nothing to compare with and without notes yet." : "Reading what the notes changed…"}</p>;
  return (
    <>
      {VERSUS.map((id) => {
        const mt = METRICS.find((x) => x.id === id)!;
        const [a, b] = [mt.of(m.advice, wholeOf(sv, "advice")), mt.of(m.holdout, wholeOf(sv, "holdout"))];
        const r = relOf(mt, a, b);
        const most = Math.max(a ?? 0, b ?? 0) || 1;
        return (
          <div key={id} className="tu-versus tu-opens">
            <span className="tu-named">
              <button type="button" className="tu-open" onClick={() => onOpen(id)}>
                {mt.label}
              </button>
              <InfoTip label={`About ${mt.label}`}>{mt.title} Lower is better.</InfoTip>
              <small>{mt.per}</small>
              {r != null && <em className={Math.round(100 * r) === 0 ? "" : r > 0 ? "tu-with" : "tu-without"}>{said(mt, a!, b!)}</em>}
            </span>
            {([["With notes", a, "tu-with"], ["Without notes", b, "tu-without"]] as const).map(([name, x, cls]) => (
              <span key={name} className="tu-versus-row">
                {name}
                <span className="tu-meter-bar">
                  <i className={cls} style={{ width: `${(100 * (x ?? 0)) / most}%` }} />
                </span>
                <b>{x == null ? "Too few" : mt.show(x)}</b>
              </span>
            ))}
          </div>
        );
      })}
      {narrowed && <p className="tu-small tu-versus-n">All sessions, {days} days</p>}
    </>
  );
}

const Chevron = ({ d }: { d: string }) => (
  <svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
    <path d={d} />
  </svg>
);

/** A panel's arrows, to the one before and the one after among `ids`. */
export function Steps({ ids, id, onOpen }: { ids: readonly string[]; id: string; onOpen: (id: string) => void }) {
  const step = (d: number) => onOpen(ids[(ids.indexOf(id) + d + ids.length) % ids.length]!);
  return (
    <>
      <button type="button" className="tov-panel-x" aria-label="Previous" title="Previous" onClick={() => step(-1)}>
        <Chevron d="M4 10l4-4 4 4" />
      </button>
      <button type="button" className="tov-panel-x" aria-label="Next" title="Next" onClick={() => step(1)}>
        <Chevron d="M4 6l4 4 4-4" />
      </button>
    </>
  );
}

/** What one of the top card's figures is and how it's counted, and the way to the next. */
function VersusTools({ id, order, onOpen }: { id: string; order: readonly string[]; onOpen: (id: string) => void }) {
  const mt = METRICS.find((x) => x.id === id)!;
  return (
    <>
      <InfoTip label="What this is and how it's counted">
        <span className="tu-how">
          <b>What it is</b>
          <span>{mt.title}</span>
          <b>How it&apos;s counted</b>
          <span>{mt.how}</span>
        </span>
      </InfoTip>
      <Steps ids={order} id={id} onOpen={onOpen} />
    </>
  );
}

/** What the memory did over the page's period, for the whole org: nothing where its people's activity is off, or while
 * it is read. `open` is the figure open in its side panel, if any: the page's to hold, as it has one panel. */
export function MemoryWork({ sel, b, days, contrib, savings, order, open, onOpen }: { sel: Selection; b: Book; days: number; contrib: Contrib; savings: SavingsRead; /** The top card's panels, as their arrows go. */ order: readonly string[]; open: string | null; onOpen: (id: string | null) => void }) {
  const scope = JSON.stringify([sel.org, sel.team, sel.branch]);
  const sessions = useRead<Sessions>(`${scope}:${days}`, () =>
    browse<Sessions>({ op: "agent_sessions", whose: "all", days, limit: 1, automated: false }, sel),
  );
  const activity = useRead<Activity>(`activity:${scope}:${days}`, () =>
    call<Activity>({ org: sel.org, team: sel.team }, "admin", { op: "activity", sinceDays: days, limit: 1 }),
  );
  const s = sessions.data;
  if (sessions.error && !s)
    return (
      <p className="tu-none tu-w12">
        What the memory did couldn&apos;t be read: {errorText(sessions.error)}{" "}
        <button type="button" className="tu-link tu-under" onClick={sessions.retry}>
          Try again
        </button>
      </p>
    );
  if (!s) return null;
  const c = contrib.data;
  const person = (id: string) => b.people.find((p) => p.user.toLowerCase() === id.toLowerCase());
  const nameOf = (id: string) => person(id)?.name ?? id.split("@")[0]!;
  const waiting = contrib.error ? (
    <p className="tu-none">
      Couldn&apos;t be read.{" "}
      <button type="button" className="tu-link tu-under" onClick={contrib.retry}>
        Try again
      </button>
    </p>
  ) : (
    <p className="tu-none">Working out who taught what…</p>
  );
  const none = <p className="tu-none">Not enough shared advice yet: a note is shared once several people&apos;s sessions taught it.</p>;
  const taught = [...(c?.top_sessions ?? [])].sort((x, y) => y.helped - x.helped);
  return (
    <>
      {open && (
        <div className="studio ap lr ad trc tu-detail">
          <MetricPanel {...(VERSUS.includes(open) ? { tools: <VersusTools id={open} order={order} onOpen={onOpen} /> } : { label: "What the memory did" })} onClose={() => onOpen(null)}>
            {!savings.ready || !activity.ready ? <p className="ap-pad ap-muted">Reading the figure…</p> : <MetricDetail id={open} sv={savings.data ?? undefined} ac={activity.data} s={s} />}
          </MetricPanel>
        </div>
      )}
      <Used
        ac={activity.data}
        s={s}
        helped={[c ? n0(c.helped_sessions) : "—", c ? "" : contrib.error ? "couldn't be read" : "being worked out"]}
        onOpen={onOpen}
      />
      {savings.data?.matched ? <Arms sv={savings.data} on={open} onOpen={onOpen} /> : <Panel title="With a team note, and without" cls="tu-w8"><p className="tu-none">{savings.ready ? "Nothing to compare yet." : "Reading…"}</p></Panel>}
      <Panel
        title="Sessions the team learned most from"
        cls="tu-w12"
        tip="Sessions team advice was learned from, by how many later sessions of other people that advice helped. Select one to open it."
        end={<span className="tu-aside">Later sessions helped</span>}
      >
        {!c ? waiting : !taught.length ? none : (
          <Leaders
            unit="sessions"
            more={{ href: helpfulLink(days), say: "See them all in Traces" }}
            rows={taught.map((r) => ({
              key: r.id,
              name: r.title || "(no request)",
              line: [r.user === "imported" ? "Imported" : nameOf(r.user), day(r.at), `${n0(r.notes)} ${r.notes === 1 ? "note" : "notes"}`, r.helped_merged > 0 && `${n0(r.helped_merged)} led to a merged PR`].filter(Boolean).join(" · "),
              v: r.helped,
              say: n0(r.helped),
              title: r.title,
              to: `#/sessions?${new URLSearchParams({ show: "all", open: r.id })}`,
            }))}
          />
        )}
      </Panel>
    </>
  );
}
