// Usage by person, as `/browse {op: "team_usage"}` answers it (crates/memstore/src/team_usage.rs): the cells it
// sends, read into people whose use and runs a page narrows, groups and compares itself.
import { useEffect, useMemo, useRef, useState } from "react";
import { ApiError, browse, dropBrowse, keptBrowse } from "../memory/api";
import { optionsOf, setOptions, useChoice, useOption } from "../memory/hashOptions";
import type { Selection } from "../memory/types";
import { harnessName, NAMES } from "./harness";
import { versionOf } from "./modelMark";
import { personLabel } from "./sessionTable";
import type { Named } from "./traceStats";
import { figureOf, METRICS, type Fact } from "./usageMetrics";

/** `[day, model, repo, harness, tokens, cost_usd, calls]`. */
type UseCell = [number, number, number, number, number, number | null, number];
/** `[day, repo, harness, sessions, with_outcome, went_well, graded, stepped_in, lookups, lookups_again, tool_calls,
 * tool_calls_checked, tool_errors, with_usage]`; a server from before doesn't send the last. */
type RunCell = [...[number, number, number, number, number, number, number, number, number, number, number, number, number], number?];
type PrCell = {
  /** The same for everyone in the answer who touched it. */
  id: number;
  day: number;
  repo: number;
  harness: number;
  state: "open" | "merged" | "closed" | "reverted" | "regression";
  merged: boolean;
  rounds: number | null;
  ci_green: boolean | null;
};
/** Where the pull requests are from: `github` (each closed one, under who wrote it), `reading` while GitHub is still being
 * asked, else what the sessions themselves saw, which misses merges. */
type PrsFrom = "github" | "reading";
export type Answer = {
  prs_from?: PrsFrom;
  of: "everyone" | "team" | "you";
  /** `of: "team"`: whose people these are. */
  team?: string;
  /** What else the reader may ask for: everyone's, and which teams' people's. A server from before doesn't say. */
  may?: { everyone: boolean; teams: string[] };
  /** `of: "everyone"`: the ids of those on each team. A server from before doesn't say. */
  teams?: Record<string, string[]>;
  days: number;
  /** When it was worked out (µs), which is where its window ends. */
  at: number;
  /** The window's first day, `YYYY-MM-DD` (UTC). */
  first_day: string;
  models: string[];
  repos: string[];
  harnesses: string[];
  people: {
    user: string;
    sessions: number;
    with_usage: number;
    last_at: number;
    use: UseCell[];
    runs: RunCell[];
    tools: { name: string; calls: number; errors: number }[];
    kinds: (Named & { sessions: number })[];
    prs: PrCell[];
    /** What the person's own machine sent, where the org takes it (crates/memstore/src/local_usage.rs):
     * `[day, kind of work, turns, tokens, harness]`, `[day, skill, turns, harness]` (no harness from an older client or
     * server), and each agent's plan. */
    work?: [number, string, number, number, (number | null)?][];
    skills?: [number, string, number, (number | null)?][];
    plans?: PlanSent[];
  }[];
};
type PlanSent = {
  agent: string;
  plan?: string;
  windows: { minutes: number; used_percent: number; resets_at?: number }[];
  at: number;
};

/** What use is split by. */
export type Dim = "model" | "repo" | "harness";
export type Unit = "spend" | "tokens";

type Use = { day: number; model: number; repo: number; harness: number; tokens: number; cost: number | null };
type Run = {
  day: number;
  repo: number;
  harness: number;
  sessions: number;
  withOutcome: number;
  wentWell: number;
  graded: number;
  steppedIn: number;
  lookups: number;
  again: number;
  checked: number;
  errors: number;
  /** The sessions whose use is known; null from a server that doesn't say. */
  known: number | null;
};
export type Person = {
  user: string;
  name: string;
  /** Two letters for their picture, no one else's here. */
  initials: string;
  /** Their place in the answer: their colour, whatever the page is narrowed to. */
  i: number;
  sessions: number;
  withUsage: number;
  lastAt: number;
  use: Use[];
  runs: Run[];
  prs: PrCell[];
  tools: { name: string; calls: number; errors: number }[];
  /** How many the answer listed, those left out here too. */
  allTools: number;
  kinds: (Named & { sessions: number })[];
  /** By type of work, turns and the tokens in them, and by skill, turns: in each agent (null: not said). */
  work: { name: string; harness: number | null; turns: number; tokens: number }[];
  skills: { name: string; harness: number | null; turns: number }[];
  plans: Plan[];
};
/** An agent's plan: how much of its longest limit (a week's, for most) is used, where the agent says. */
export type Plan = { agent: string; plan?: string; used: number | null; per?: string; resets?: number; at: number };
/** An answer as the pages read it: each dimension's names, most tokens first, and the cells pointing at them. */
export type Book = {
  of: Answer["of"];
  team?: string;
  may: NonNullable<Answer["may"]>;
  days: number;
  at: number;
  first: number;
  names: Record<Dim, string[]>;
  people: Person[];
  prsFrom?: PrsFrom;
  /** The teams with someone here, each with its people: someone on two is in both. Empty where the answer doesn't say. */
  teams: { name: string; people: Person[] }[];
  /** Sessions opened by scripts and test runs, which nothing here counts. */
  scripts: number;
  /** The folders "Other folders" stands for. */
  folders: string[];
  /** Which of `names` a session's repo and agent are, as the server lists it; none for one nothing here counts. */
  placeOf: (repo?: string | null, harness?: string | null) => { repo: number; harness: number } | null;
};

export const sum = <T>(xs: T[], f: (x: T) => number) => xs.reduce((a, x) => a + f(x), 0);

/** A repository as the pages call it: its own name, without whose it is. */
const NO_REPO = "Repo not known";
/** Work outside a git checkout is named by its folder. One seen in passing is no repository to read figures by: those
 * are one row. */
export const FOLDERS = "Other folders";
/** The fewest sessions, for each 30 days, that make a name a place someone works; with a pull request, a third. */
const PLACE_MIN = 10;
/** Or the least share of someone's tokens: a machine's count names a repository its sessions here are few of. */
const PLACE_SHARE = 0.005;
const repoName = (r: string) => (r ? (r.split("/").pop() ?? r) : NO_REPO);

/** People's first names; two people of one first name are told apart by the rest of their id. */
function peopleNames(ids: string[]): string[] {
  const first = ids.map(personLabel);
  return ids.map((id, i) => (first.filter((n) => n === first[i]).length > 1 ? (id.split("@")[0] ?? id) : first[i]!));
}

/** Two letters for each person: the first two of their name, or where others share those, the first and the one that
 * tells them apart. */
export function initialsOf(names: string[]): string[] {
  const two = (n: string) => n.slice(0, 2).toUpperCase();
  const out: string[] = [];
  names.forEach((n, i) => {
    const alike = names.filter((x, j) => j !== i && two(x) === two(n));
    const taken = (s: string) => out.includes(s);
    const own = [...n.slice(1)].map((c, at) => ({ c, at: at + 1 })).filter(({ c, at }) => /\p{L}|\d/u.test(c) && alike.every((x) => x[at]?.toLowerCase() !== c.toLowerCase()));
    const pick = alike.length ? own.map(({ c }) => (n[0]! + c).toUpperCase()).find((s) => !taken(s) && !names.some((x) => two(x) === s)) : undefined;
    out.push(pick ?? two(n));
  });
  return out;
}

/** What the clients that open sessions under another name than their agent's are. */
const CLIENTS: Record<string, string> = {
  "claude-code-desktop": "Claude Code",
  "codex desktop": "Codex",
  "codex-mcp-client": "Codex",
  grokbot: "Grok Bot",
  "openai-mcp": "ChatGPT",
  chatgpt: "ChatGPT",
  "claude-ai": "Claude app",
  "claude-user": "Claude app",
  "claude-cowork": "Claude Cowork",
  cowork: "Claude Cowork",
};
const agentName = (h: string) => CLIENTS[h.toLowerCase()] ?? (harnessName(h) || "Unknown agent");
/** The clients that are no agent anyone works in: an HTTP library, a test run, the plugin's own calls. Known by what
 * they lack: a name we know, and any use of a model. */
function scriptsOf(a: Answer): Set<number> {
  const used = new Set(a.people.flatMap((p) => p.use.map((c) => c[3])));
  return new Set(a.harnesses.flatMap((h, i) => (h && !NAMES[h] && !CLIENTS[h.toLowerCase()] && !used.has(i) ? [i] : [])));
}

/** Names as they are shown, those shown alike made one, in order of the tokens behind them; and where each went. */
function ranked(raw: string[], tokens: number[], say: (n: string) => string): { names: string[]; to: number[] } {
  const by = new Map<string, number>();
  const said = raw.map(say);
  said.forEach((n, i) => by.set(n, (by.get(n) ?? 0) + (tokens[i] ?? 0)));
  const names = [...by].sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0])).map(([n]) => n);
  return { names, to: said.map((n) => names.indexOf(n)) };
}

/** Tools an agent's app calls to run itself (its task list, loading tools, waiting), not to do the work. */
const HOUSEKEEPING = /^(mcp__ccd_.*|ToolSearch|TodoWrite|Task(Create|Update|List|Get|Stop|Output)|ScheduleWakeup|Monitor|update_plan|wait_agent)$/;

/** What each kind of work is called (CodeBurn's names for them). */
const WORK: Record<string, string> = {
  coding: "Coding",
  debugging: "Debugging",
  feature: "Building features",
  refactoring: "Refactoring",
  testing: "Testing",
  exploration: "Exploring the code",
  planning: "Planning",
  delegation: "Running subagents",
  git: "Git and review",
  "build/deploy": "Building and deploying",
  conversation: "Asking questions",
  brainstorming: "Brainstorming",
  general: "Other work",
  background: "Claude Code's own calls",
};

function planOf(p: PlanSent): Plan {
  const w = [...p.windows].sort((x, y) => y.minutes - x.minutes)[0];
  // Past its reset, what was used of it says nothing of the limit running now.
  const over = w?.resets_at != null && w.resets_at < Date.now() * 1000;
  return {
    agent: harnessName(p.agent),
    plan: p.plan,
    used: w && !over ? Math.round(w.used_percent) : null,
    per: !w ? undefined : w.minutes === 10_080 ? "weekly" : w.minutes % 1440 ? `${Math.round(w.minutes / 60)}-hour` : `${w.minutes / 1440}-day`,
    resets: over ? undefined : w?.resets_at,
    at: p.at,
  };
}

export function bookOf(all: Answer): Book {
  const scripts = scriptsOf(all);
  const a: Answer = {
    ...all,
    people: all.people
      .map((p) => {
        const runs = p.runs.filter((r) => !scripts.has(r[2]));
        const gone = p.sessions - sum(runs, (r) => r[3]);
        return gone > 0 ? { ...p, runs, sessions: p.sessions - gone, prs: p.prs.filter((x) => !scripts.has(x.harness)) } : p;
      })
      .filter((p) => p.sessions || p.use.length || p.plans?.length || p.work?.length),
  };
  const ran = a.repos.map((_, i) => sum(a.people, (p) => sum(p.runs.filter((r) => r[1] === i), (r) => r[3])));
  const landed = new Set(a.people.flatMap((p) => p.prs.map((x) => x.repo)));
  const enough = Math.max(3, (PLACE_MIN * Math.min(a.days, 30)) / 30);
  const tokens = (at: 1 | 2 | 3, n: number) => {
    const t = new Array<number>(n).fill(0);
    for (const p of a.people) for (const c of p.use) t[c[at]] = (t[c[at]] ?? 0) + c[4];
    return t;
  };
  const used = tokens(2, a.repos.length);
  const worked = new Set(
    a.people.flatMap((p) => {
      const by = new Map<number, number>();
      for (const c of p.use) by.set(c[2], (by.get(c[2]) ?? 0) + c[4]);
      const least = sum([...by.values()], (t) => t) * PLACE_SHARE;
      return [...by].flatMap(([r, t]) => (t > 0 && t >= least ? [r] : []));
    }),
  );
  const passing = new Set(
    a.repos.filter((r, i) => r && ran[i]! < (landed.has(i) ? Math.min(3, enough) : enough) && !worked.has(i)),
  );
  const model = ranked(a.models, tokens(1, a.models.length), versionOf);
  // Two owners' repositories of one name keep their whole names.
  const placed = a.repos.filter((r) => !passing.has(r));
  const short = placed.map(repoName);
  const repo = ranked(a.repos, used, (r) =>
    passing.has(r) ? FOLDERS : short.filter((s) => s === repoName(r)).length > 1 ? r : repoName(r),
  );
  const harness = ranked(a.harnesses, tokens(3, a.harnesses.length), agentName);
  const names = peopleNames(a.people.map((p) => p.user));
  const initials = initialsOf(names);
  const book: Omit<Book, "teams"> = {
    of: a.of,
    team: a.team,
    may: { everyone: a.may?.everyone ?? a.of === "everyone", teams: a.may?.teams ?? [] },
    days: a.days,
    prsFrom: a.prs_from,
    at: a.at,
    first: Date.parse(`${a.first_day}T00:00:00Z`),
    names: { model: model.names, repo: repo.names, harness: harness.names.filter((n) => all.harnesses.some((h, i) => !scripts.has(i) && agentName(h) === n)) },
    scripts: sum(all.people, (p) => p.sessions) - sum(a.people, (p) => p.sessions),
    folders: [...passing],
    placeOf: (r, h) => {
      // A session's says how it came too, as `claude-code:backfill` does; the page's names are the agents' alone.
      const at = a.harnesses.indexOf((h ?? "").split(":")[0]!);
      return scripts.has(at) ? null : { repo: repo.to[a.repos.indexOf(r ?? "")] ?? -1, harness: harness.to[at] ?? -1 };
    },
    people: a.people.map((p, i) => ({
      user: p.user,
      name: names[i]!,
      initials: initials[i]!,
      i,
      sessions: p.sessions,
      withUsage: p.with_usage,
      // Use their machine alone knows of is dated by its day.
      lastAt: Math.max(p.last_at, ...p.use.map((c) => (Date.parse(`${a.first_day}T00:00:00Z`) + c[0] * 86_400_000) * 1000)),
      use: p.use.map(([day, m, r, h, t, cost]) => ({
        day,
        model: model.to[m]!,
        repo: repo.to[r]!,
        harness: harness.to[h]!,
        tokens: t,
        cost,
      })),
      runs: p.runs.map(([day, r, h, sessions, withOutcome, wentWell, graded, steppedIn, lookups, again, , checked, errors, known]) => ({
        day,
        repo: repo.to[r]!,
        harness: harness.to[h]!,
        sessions,
        withOutcome,
        wentWell,
        graded,
        steppedIn,
        lookups,
        again,
        checked,
        errors,
        known: known ?? null,
      })),
      prs: p.prs.map((x) => ({ ...x, repo: repo.to[x.repo]!, harness: harness.to[x.harness] ?? NO_AGENT })),
      tools: p.tools.filter((t) => !HOUSEKEEPING.test(t.name)),
      allTools: p.tools.length,
      kinds: p.kinds,
      work: (p.work ?? []).map(([, k, turns, tokens, h]) => ({ name: WORK[k] ?? k, harness: h == null ? null : harness.to[h]!, turns, tokens })),
      skills: (p.skills ?? []).map(([, name, turns, h]) => ({ name, harness: h == null ? null : harness.to[h]!, turns })),
      plans: (p.plans ?? []).map(planOf),
    })),
  };
  const teams = Object.entries(a.teams ?? {})
    .map(([name, on]) => ({ name, people: book.people.filter((p) => on.includes(p.user)) }))
    .filter((t) => t.people.length);
  return { ...book, teams };
}

/* ---------- What the page is narrowed to ---------- */

/** A name of each dimension the page is narrowed to, as the link holds it. */
export type Narrowed = Partial<Record<Dim, string>>;
/** The same as places in a book's names: -1 for a name it doesn't hold, which nothing matches. */
export type Filter = Partial<Record<Dim, number>> & { from?: number; to?: number };
export const filterOf = (b: Book, n: Narrowed): Filter =>
  Object.fromEntries((Object.entries(n) as [Dim, string][]).map(([d, name]) => [d, b.names[d].indexOf(name)]));

type Cell = { day: number; repo: number; harness: number; model?: number };
/** Whether a cell is in the view. Only use says its model: a session's outcome is all its models' together. */
const kept = (c: Cell, f: Filter) =>
  (f.repo == null || c.repo === f.repo) &&
  (f.harness == null || c.harness === f.harness) &&
  (f.model == null || c.model == null || c.model === f.model) &&
  (f.from == null || c.day >= f.from) &&
  (f.to == null || c.day < f.to);

export const amount = (u: Use, unit: Unit) => (unit === "spend" ? (u.cost ?? 0) : u.tokens);
export const useOf = (p: Person, f: Filter) => p.use.filter((c) => kept(c, f));
/** Its sessions, which no model splits. */
export const runsOf = (p: Person, f: Filter) => p.runs.filter((r) => kept(r, f));
export const total = (ps: Person[], f: Filter, unit: Unit) => sum(ps, (p) => sum(useOf(p, f), (c) => amount(c, unit)));
/** The share of the tokens whose model has no list price: spend leaves it out. */
export function unpriced(ps: Person[], f: Filter): number {
  const all = ps.flatMap((p) => useOf(p, f));
  const t = sum(all, (c) => c.tokens);
  return t ? sum(all, (c) => (c.cost == null ? c.tokens : 0)) / t : 0;
}
/** One dimension's names with the use behind each. */
export function splitBy(ps: Person[], d: Dim, f: Filter, unit: Unit, b: Book): number[] {
  const out = new Array<number>(b.names[d].length).fill(0);
  for (const p of ps) for (const c of useOf(p, f)) out[c[d]]! += amount(c, unit);
  return out;
}
/** The names of a dimension a person's sessions ran in, most used first. Sessions that say no repository aren't in
 * one together, so that isn't a name here. */
export const namesOf = (p: Person, d: "repo" | "harness", b: Book) =>
  [...new Set([...p.runs, ...p.use].map((r) => r[d]))].sort((x, y) => x - y).map((i) => b.names[d][i]!).filter((n) => n !== NO_REPO && n !== FOLDERS);

/* ---------- Figures ---------- */

/** The fewest sessions or pull requests behind a rate, */
export const RATE_MIN = 5;
/** The most of the tokens that may have no price before a cost for each pull request says too little. */
const UNPRICED_MAX = 0.05;
/** The least of someone's sessions whose use is known, for the same. */
const KNOWN_MIN = 0.9;
/** The least of a period's sessions whose use is known for it to be compared with another, and how far apart the two
 * periods' shares may be: past that, a change in the count is mostly a change in the counting. */
const COMPARE_MIN = 0.5;
const COMPARE_APART = 0.15;

/** The sessions whose agent can say what it used, and how many of them did; null where the server doesn't say. An
 * agent none of whose sessions ever did (a chat app reading the memory) can't. */
export function counting(b: Book, ps: Person[], f: Filter): { sessions: number; known: number } | null {
  const can = new Set(b.people.flatMap((p) => p.runs.filter((r) => r.known).map((r) => r.harness)));
  const { model: _, ...all } = f;
  const runs = ps.flatMap((p) => p.runs.filter((r) => kept(r, all)));
  if (runs.some((r) => r.known == null)) return null;
  const able = runs.filter((r) => can.has(r.harness));
  return { sessions: sum(able, (r) => r.sessions), known: sum(able, (r) => r.known!) };
}
/** Whether someone's use is counted short: too many of their sessions haven't said what they used, and their own
 * machine hasn't sent its count. What is shown of it is the least it was. */
export function short(b: Book, ps: Person[], f: Filter): boolean {
  return ps.some((p) => {
    const c = counting(b, [p], f);
    return !!c && c.known < c.sessions * KNOWN_MIN;
  });
}
/** Whether two periods were counted alike, so that a change between them is one in what was used. */
export function comparable(now: ReturnType<typeof counting>, was: ReturnType<typeof counting>): boolean {
  if (!now?.sessions || !was?.sessions) return false;
  const [a, z] = [now.known / now.sessions, was.known / was.sessions];
  return Math.min(a, z) >= COMPARE_MIN && Math.abs(a - z) <= COMPARE_APART;
}

/** The agent of a pull request GitHub knows of and no session does: none of the answer's, so no agent's view has it. */
const NO_AGENT = -1;
/** Some people's pull requests in the view: one that several of them touched is one, the first of them's. */
export function prsIn(ps: Person[], f: Filter): (PrCell & { person: number })[] {
  const by = new Map<number, PrCell & { person: number }>();
  if (!prsUnsplit(ps, f)) for (const p of ps) for (const r of p.prs) if (kept(r, f)) by.set(r.id, { ...r, person: by.get(r.id)?.person ?? p.i });
  return [...by.values()];
}
/** Whether the view is one agent's while some of its pull requests can't be told by agent: counts of them would be short. */
export const prsUnsplit = (ps: Person[], f: Filter) => f.harness != null && ps.some((p) => p.prs.some((x) => x.harness === NO_AGENT));

/** How some people's sessions went. A figure with too little behind it is null. */
export type Side = {
  name: string;
  sessions: number;
  merged: number;
  /** Each metric's figure, by its id (usageMetrics.json). */
  figures: Record<string, number | null>;
  /** What the figures are worked out from. The team's middle has none: it is no one's work. */
  facts?: Record<Fact, number>;
  /** How many people's cost is known. */
  costed: number;
  /** Enough merged, but too much of the use has no price, or was never counted, for a cost each. */
  noPrice?: boolean;
};
export function sideOf(name: string, ps: Person[], f: Filter, b: Book): Side {
  // A session can use several models, so how it went is never split by one.
  const { model: _, ...all } = f;
  const runs = ps.flatMap((p) => p.runs.filter((r) => kept(r, all)));
  const prs = prsIn(ps, all);
  const merged = prs.filter((p) => p.merged).length;
  const settled = prs.filter((p) => p.state !== "open");
  const ci = prs.filter((p) => p.ci_green != null);
  const reviewed = prs.filter((p) => p.rounds != null);
  // What a merged PR cost is over the people whose use is known and has a price: their PRs, and their spend.
  const priced = ps.filter(
    (p) => {
      const c = counting(b, [p], all) ?? { sessions: p.sessions, known: p.withUsage };
      return c.known >= c.sessions * KNOWN_MIN && unpriced([p], all) <= UNPRICED_MAX && total([p], all, "spend") > 0;
    },
  );
  const pricedMerged = prsUnsplit(ps, all) ? 0 : prsIn(priced, all).filter((r) => r.merged).length;
  const facts: Record<Fact, number> = {
    sessions: sum(runs, (r) => r.sessions),
    sessions_with_outcome: sum(runs, (r) => r.withOutcome),
    sessions_went_well: sum(runs, (r) => r.wentWell),
    sessions_heard: sum(runs, (r) => r.graded),
    times_stepped_in: sum(runs, (r) => r.steppedIn),
    lookups: sum(runs, (r) => r.lookups),
    lookups_repeated: sum(runs, (r) => r.again),
    tool_calls: sum(runs, (r) => r.checked),
    tool_calls_failed: sum(runs, (r) => r.errors),
    prs_merged: merged,
    prs_finished: settled.length,
    prs_kept: settled.filter((p) => p.state === "merged").length,
    prs_ci_known: ci.length,
    prs_ci_green: ci.filter((p) => p.ci_green).length,
    prs_reviews_known: reviewed.length,
    change_requests: sum(reviewed, (p) => p.rounds!),
    tokens: total(ps, all, "tokens"),
    spend_known: total(priced, all, "spend"),
    prs_merged_spend_known: pricedMerged,
  };
  return {
    name,
    sessions: facts.sessions,
    merged,
    facts,
    figures: Object.fromEntries(METRICS.map((m) => [m.id, figureOf(m, facts)])),
    costed: priced.length,
    noPrice: pricedMerged < RATE_MIN && merged >= RATE_MIN,
  };
}

/** The team's middle person on each figure: none where fewer than three have it, so a "median" is never one
 * teammate's own. */
export function medianOf(sides: Side[]): Side {
  // Its sessions are everyone's: it stands on all of them.
  const middle = (id: string) => {
    const v = sides.flatMap((s) => s.figures[id] ?? []).sort((a, b) => a - b);
    const m = v.length >> 1;
    return v.length < 3 ? null : v.length % 2 ? v[m]! : (v[m - 1]! + v[m]!) / 2;
  };
  return {
    name: "Team median",
    sessions: sum(sides, (s) => s.sessions),
    merged: 0,
    costed: 0,
    figures: Object.fromEntries(METRICS.map((m) => [m.id, middle(m.id)])),
  };
}

/* ---------- Reading it, and what the link holds ---------- */

const PERIODS = [7, 30] as const;
export type Period = (typeof PERIODS)[number];

/** The page's options, on the link: its window, unit, and what it is narrowed to. */
export function useView() {
  const [days, setDays] = useChoice<Period>("days", PERIODS, 30);
  const [unit, setUnit] = useOption("unit");
  const [model] = useOption("model");
  const [repo] = useOption("repo");
  const [harness] = useOption("agent");
  const [of] = useOption("of");
  const on = useMemo<Narrowed>(
    () => ({ ...(model && { model }), ...(repo && { repo }), ...(harness && { harness }) }),
    [model, repo, harness],
  );
  return {
    /** The team whose people the page is of; none, everyone's or the reader's own. */
    of: of || undefined,
    days,
    setDays,
    /** As picked; none picked is the page's to say. */
    unit: (unit === "spend" || unit === "tokens" ? unit : undefined) as Unit | undefined,
    setUnit: (u: Unit) => setUnit(u),
    on,
    /** Everything, over the longest period. */
    widen: () => setOptions({ days: null, model: null, repo: null, agent: null }),
    /** Narrows to a name, or with none (or the one already on) widens again. */
    narrow: (d: Dim, name?: string) =>
      setOptions({ [d === "harness" ? "agent" : d]: !name || on[d] === name ? null : name }),
  };
}
export type View = ReturnType<typeof useView>;

/** The options a move between these pages keeps. */
const KEEP = ["days", "unit", "model", "repo", "agent"];
const linkTo = (page: string, options: [string, string][]) => {
  const o = new URLSearchParams(options);
  o.sort();
  return `#/${page}${o.size ? `?${o}` : ""}`;
};
/** A person's page, or two people's beside each other; with no person, everyone's. What the page is narrowed to goes
 * with it, unless `plain`; the team it is of always does. */
export function usageLink(user?: string, vs?: string, plain?: boolean): string {
  const now = [...optionsOf(location.hash)].filter(([k]) => k === "of" || (!plain && KEEP.includes(k)));
  return linkTo(user ? `usage/${encodeURIComponent(user)}` : "team-usage", vs ? [...now, ["vs", vs]] : now);
}
/** Whose usage to show: the reader's own, everyone's, or a team's people's. */
export type Whose = "you" | "everyone" | { team: string };
export function whoseLink(w: Whose): string {
  const now = [...optionsOf(location.hash)].filter(([k]) => KEEP.includes(k));
  return linkTo(w === "you" ? "usage" : "team-usage", typeof w === "object" ? [...now, ["of", w.team]] : now);
}

export type Loaded = {
  book?: Book;
  /** Why there is none; beside a book, why it couldn't be read again. */
  error?: Error;
  retry: () => void;
};
/** An answer older than this is one kept from before, given while the server works out a newer one. */
const OLD_MS = 5 * 60_000;
/** How long after it is asked for again, and how many times. */
const AGAIN_MS = 15_000;
const AGAIN = 4;
/** Whether an error says the reader may not read it: a team that isn't theirs is a 400. */
const refusedBy = (e: Error | undefined, team?: string) =>
  e instanceof ApiError && (team ? [400, 401, 403] : [401, 403]).includes(e.status);
/** Usage over the last `days` (of `team`'s people, where one is given), its last answer shown while a fresh one is read. Not read while `on` is false. */
export function useUsage(sel: Selection, days: number, team?: string, on = true): Loaded {
  const [turn, setTurn] = useState(0);
  const key = `${JSON.stringify([sel.org, sel.team, sel.branch])}:${days}:${team ?? ""}`;
  const ask = { op: "team_usage", days, ...(team && { members_of: team }) };
  const [got, setGot] = useState<{ key: string; a?: Answer; error?: Error } | null>(null);
  const again = useRef({ key: "", n: 0 });
  useEffect(() => {
    if (!on) return;
    let live = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    if (again.current.key !== key) again.current = { key, n: 0 };
    browse<Answer>(ask, sel).then(
      (a) => {
        if (!live) return;
        // A server from before teams answers what it was not asked for: that isn't the team's.
        if (team && a.team !== team) {
          dropBrowse(ask, sel);
          return setGot({ key, error: new ApiError(400, "This server doesn't count usage by team yet.") });
        }
        setGot({ key, a });
        if ((a.prs_from === "reading" || Date.now() - a.at / 1000 > OLD_MS) && again.current.n++ < AGAIN)
          timer = setTimeout(() => setTurn((n) => n + 1), AGAIN_MS);
      },
      (error: Error) => {
        if (refusedBy(error, team)) dropBrowse(ask, sel);
        if (live) setGot({ key, error });
      },
    );
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [key, on, turn]);
  const mine = got?.key === key ? got : null;
  // Someone no longer let to read it isn't left with what they read before.
  const refused = refusedBy(mine?.error, team);
  const a = on && !refused ? (mine?.a ?? keptBrowse<Answer>(ask, sel)) : undefined;
  const book = useMemo(() => (a ? bookOf(a) : undefined), [a]);
  return {
    book,
    error: mine?.error,
    retry: () => {
      again.current.n = 0;
      setGot(null);
      setTurn((n) => n + 1);
    },
  };
}

/**
 * The period before the one shown, from an answer twice as long: where to read it. None where its sessions don't reach
 * back to near its start (a team that began partway through it), since a rise over that would only say when they began.
 */
export function beforeOf(b: Book | undefined, days: number): Filter | undefined {
  if (!b) return undefined;
  const first = Math.min(...b.people.flatMap((p) => p.runs.map((r) => r.day)));
  return first <= days / 5 ? { from: 0, to: days } : undefined;
}
