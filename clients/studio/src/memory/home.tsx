import "./home.css";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { ApiError, browse, call, keep, keptAs } from "./api";
import { plain, usd } from "./format";
import { InfoTip } from "./InfoTip";
import { AGAIN_TRIES, againIn } from "./poll";
import { needsMe, review, type DreamList } from "./review-api";
import type { Branch, Child, Focus, Listing, Selection } from "./types";
import { EmptyState, ErrorState, Icon } from "./ui";
import { errorText, transport, type Resolved } from "../transport";

// Studio's Home (`#/home`): the memory being read (the org's, or the team picked) as its builders see it. What
// changed this week, what was answered from it, and what waits on the reader, each number a link into the
// section that holds it. Every number is one another section's read would give; one with no cheap read is left out,
// and one the reader may not make (an admin's, a review's) is too. They come from the server's Home read (`home`),
// counts and short lists only, a part at a time: every part is asked for at once, on its own, and each panel shows
// the moment its own part lands, never waiting on the slowest. From a server before that read, a read each. A server
// that fails every part is not asked for the older reads instead: Home shows its last answer, marked as not
// refreshed, or says it failed, with a way to try again.

const WEEK_DAYS = 7;
const WEEK_US = WEEK_DAYS * 86_400_000_000;
/** The newest facts read to say where this week's came from (`count` is the whole week's, whatever this is). */
const FACT_SAMPLE = 200;

/** A link into a section: the focus, and its options (`#/review?tab=conflicts`). */
export type HrefOf = (f: Focus, options?: Record<string, string>) => string;

export interface HomeProps {
  sel: Selection;
  /** The team the memory read is of, named first; empty for the whole org, which goes unnamed. */
  scope: string;
  /** The reader, as the memory names them. */
  me?: string;
  admin: boolean;
  can: Resolved;
  href: HrefOf;
  /**
   * Mount point: the "Add to memory" control (a file, a note or a link, added as the reader). Shown first among
   * the actions and in the new memory's guide. Nothing when absent.
   */
  addToMemory?: React.ReactNode;
  /**
   * Where the host connects a source and an agent (the console's Sources and setup pages). Without them, Home
   * says how instead.
   */
  connect?: { sources?: string; agents?: string };
  /**
   * What the Home read (`home`, a part at a time) answered so far, for the page around Home: the branches and how
   * many types the schema declares, so it reads neither while Home is open. null: no such read (a server before
   * it, or it failed).
   */
  onSummary?: (h: HomeSummary | null) => void;
  /** How many writes from paired apps wait for the reader's approval (a local server's own caller's), if any. */
  waiting?: number;
}

/**
 * `/browse {op: "home"}`: Home's numbers. A part is null where the reader may not read it (or it failed), and
 * absent while it is still worked out: `pending` names those, for an ask again with `parts`.
 */
export interface HomeSummary {
  /** The week's start (µs): the hour it is now, seven days back. */
  since: number;
  pending?: string[];
  /** The root folders' counts. */
  counts?: Record<string, number | null> | null;
  /** The newest source folders, the newest first (with `week`). */
  sources?: Child[] | null;
  /** The week's facts: how many, how many of the newest were read, and of those the entities and sources. */
  week?: { count: number; sample: number; entities: number; by_source: [string, number][] } | null;
  lessons?: number | null;
  /** The team's notes served this week (with `week`). */
  advice?: { times: number; notes: number; waiting: number } | null;
  activity?: {
    people: number;
    sessions: number;
    served?: number;
    of?: number;
  } | null;
  /** The facts that took effect on each of the last 30 days (UTC day start, µs), oldest first (with `week`). */
  month?: { facts: [number, number][] } | null;
  proposals?: { mine: number; pending: number } | null;
  conflicts?: number | null;
  dream?: DreamList | null;
  branches?: Branch[] | null;
  schema?: { types: number };
}

/** One group of reads in `/browse {op: "reuse"}` (`asked`: what agents asked for; `recall`: what hooks served). */
interface ReuseSum {
  reads: number;
  facts_served: number;
  facts_used: number;
  episodes: number;
  episode_uses: number;
  /** Uses of episodes whose size couldn't be read: neither saved nor charged. */
  unsized_uses: number;
  reread_tokens: number;
  reread_usd: number | null;
  extraction_usd: number | null;
  saved_usd: number | null;
}

/** `/browse {op: "reuse"}` (the memory's admins): what reuse saved over the window, an estimate. */
interface Reuse {
  days: number;
  read_as: string;
  asked: ReuseSum;
  recall: ReuseSum;
  extraction: { usd_per_fact: number | null; facts_unpriced: number; since_days: number };
}

/** One connector in `/browse {op: "connector_answers"}`: what agents paid it to read, names and counts alone. */
interface ConnectorPaid {
  connector: string;
  answers: number;
  tokens: number;
  usd: number | null;
  sessions: number;
  people: number;
  tools: { tool: string; answers: number; tokens: number }[];
}

/** `/browse {op: "connector_answers"}`: every person's sessions for the memory's admins, the reader's own otherwise. */
interface ConnectorAnswers {
  days: number;
  of: "everyone" | "you";
  read_as: string;
  sessions: number;
  sessions_with_answers: number;
  tokens: number;
  usd: number | null;
  connectors: ConnectorPaid[];
}

/** The skills list's totals (`skills {op: "list"}`), as the Skills page counts them. */
interface SkillTotals {
  total?: number;
  attention_total?: number;
  origin_totals?: { imported?: number };
}

/** The month's sessions as Traces lists them: how many, and by the day they ran (UTC day start, µs). */
interface MonthTraces {
  sessions?: number;
  byDay?: [number, number][];
  refreshing?: boolean;
}

/** Everyone's, from the answer Traces' own list is a page of. */
const everyTrace = async (sel: Selection): Promise<MonthTraces> => {
  const a = await browse<{
    of?: string;
    totals?: { sessions: number };
    by_day?: { day: string; sessions: number }[];
    refreshing?: boolean;
  }>({ op: "agent_sessions", whose: "all", days: MONTH_DAYS, limit: 1, automated: false }, sel);
  // A server before `whose` answers the reader's own.
  if (a.of !== "everyone") return {};
  return {
    sessions: a.totals?.sessions,
    byDay: a.by_day?.map((d) => [Date.parse(d.day) * 1000, d.sessions]),
    refreshing: a.refreshing,
  };
};

/** The reader's own, with every agent. */
const ownTraces = async (sel: Selection): Promise<MonthTraces> => {
  const u = await browse<{ people: { sessions: number }[] }>({ op: "team_usage", days: MONTH_DAYS }, sel);
  return { sessions: u.people.reduce((n, p) => n + p.sessions, 0) };
};

/** How many times Home asks again for a part still worked out (an ask that failed included), before it leaves it
 * out. */
const ASK_AGAIN = 5;

/** The days Home's figures count back over ("this month"). */
const MONTH_DAYS = 30;
/** The days the reuse panel counts back over: as Home's. */
const REUSE_DAYS = MONTH_DAYS;
/** How many of the month's most used Home lists. */
const MOST_SHOWN = 5;

/**
 * The parts Home asks for, each in a read of its own, all at once: what Home or the page around it shows (the lessons
 * aren't). The admins' and the reviewers' too, whoever reads: the server answers null for a part the reader may not
 * read, and Home shows those only to whom they are for. Asked for whatever the reader turns out to be, so learning
 * that after Home opened doesn't ask for every part again.
 */
const PARTS = [
  "counts",
  "week",
  "branches",
  "schema",
  "proposals",
  "conflicts",
  "activity",
  "dream",
];

/** How long Home waits before asking again after an ask failed, doubled with each failure in a row. */
const AFTER_FAILED_MS = 1000;

const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));

/**
 * Whether the server doesn't know the Home read (`home`): a server from before it, which refuses an op it doesn't
 * know with a 400 "unknown op". Only that is answered with a read each; a server that fails it otherwise (5xx, a
 * timeout, a dropped connection) is struggling, and a read each would only add to its load.
 */
const unknownOp = (e: unknown) =>
  e instanceof ApiError && e.status === 400 && /unknown op/i.test(e.message);

/** The fields a pending part stands for: `week` brings the sources and the advice served too. */
const fieldsOf = (part: string) =>
  part === "week" ? ["week", "sources", "advice", "month"] : [part];

/** A part's fields from an answer: those it left out are null, as a part that failed. */
const fieldsFrom = (part: string, from: Partial<HomeSummary>) =>
  Object.fromEntries(fieldsOf(part).map((f) => [f, from[f as keyof HomeSummary] ?? null]));

/**
 * Where the host keeps Home's last complete answer (`Transport.kept`), with its shape's version: a change to
 * `HomeSummary` that an older kept answer wouldn't fit takes the next number.
 */
const KEPT = "home/1";

/**
 * Whether `h` is worth keeping for the next open: the server worked out every part (none pending, none given up)
 * and counted every root folder. An empty memory isn't kept either: one filled since would open on the new memory's
 * guide.
 */
function keepable(h: HomeSummary): boolean {
  const counts = h.counts;
  return (
    !h.pending?.length &&
    !!counts &&
    Object.values(counts).every((n) => typeof n === "number") &&
    !(counts.sources === 0 && counts.entities === 0)
  );
}

/**
 * Keeps a part that just landed in the host's copy, when there is one to keep it in (a whole answer, from an open
 * that had every part): the next open shows it, even if this one is left before every part lands. Not the root's
 * counts while some folder is still being counted, nor those of an empty memory.
 */
function keepPart(sel: Selection, part: string, fields: Partial<HomeSummary>) {
  if (part === "counts" && !keepable({ since: 0, counts: fields.counts })) return;
  const kept = keptHome(sel);
  if (!kept) return;
  try {
    transport().kept?.set(sel, KEPT, { ...kept, ...fields });
  } catch {
    // Not kept: the next open shows it as it was.
  }
}

/** What the host kept for this selection, if it is a Home answer at all. */
function keptHome(sel: Selection): HomeSummary | undefined {
  try {
    const h = transport().kept?.get(sel, KEPT) as HomeSummary | undefined;
    return h && typeof h === "object" && typeof h.since === "number" && !h.pending?.length
      ? h
      : undefined;
  } catch {
    return undefined;
  }
}

/**
 * The fresh answer so far, its pending parts filled from the kept one: a part the server is still working out shows
 * what it was last time instead of a skeleton, until its own answer lands.
 */
function overKept(h: HomeSummary, kept: HomeSummary): HomeSummary {
  const filled = (h.pending ?? []).filter((p) => fieldsOf(p).every((f) => f in kept));
  if (!filled.length) return h;
  const from = filled.flatMap(fieldsOf).map((f) => [f, kept[f as keyof HomeSummary]]);
  return { ...h, ...Object.fromEntries(from), pending: h.pending!.filter((p) => !filled.includes(p)) };
}

type Got<T> = { key: string; data?: T; failed?: boolean };

/**
 * One read for Home, again when `key` changes; none when `on` is false. A failure leaves its numbers out. `done`:
 * it answered, failed, or isn't made. With a `name`, what this page last read under it shows until then. An answer the
 * server is working out again (`refreshing`) is read again shortly. While `held`, it isn't asked yet (`useHeld`).
 */
function useGot<T>(
  key: string,
  on: boolean,
  load: () => Promise<T>,
  name?: string,
  held = false,
): { data?: T; done: boolean } {
  const as = name && `home:${name}:${key}`;
  const [got, setGot] = useState<Got<T> | null>(null);
  useEffect(() => {
    if (!on || held) return;
    let live = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const ask = (tries: number) =>
      (as ? keep(as, load) : load()).then(
        (data) => {
          if (!live) return;
          setGot({ key, data });
          if ((data as { refreshing?: boolean } | null)?.refreshing && tries < AGAIN_TRIES)
            timer = setTimeout(() => void ask(tries + 1), againIn(tries));
        },
        // A read again that fails leaves the last answer.
        () => live && !tries && setGot({ key, failed: true }),
      );
    void ask(0);
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [key, on, held]);
  const last = as && on ? keptAs<T>(as) : undefined;
  const mine = got?.key === key ? got : last ? { data: last } : null;
  return { data: mine?.data, done: !on || mine !== null };
}

/** How long the reads Home holds back wait at most, for what they are held for. */
const HOLD_MS = 3000;

/**
 * NOT FOR MERGE: how the held reads go out, from the page's address, to compare them on one build
 * (`/studio/?home-hold=two#/home`). `all`: the four together (the default); `two`: the sessions' and the episodes'
 * counts, then the other two; `off`: none held, as before.
 */
const HOLD: "all" | "two" | "off" = (() => {
  const v = new URLSearchParams(globalThis.location?.search ?? "").get("home-hold");
  return v === "two" || v === "off" ? v : "all";
})();

/**
 * Whether reads still wait for others: from when `on`, until those have `landed` or [`HOLD_MS`] has passed, whichever
 * is first. Once let go they stay so for this `key`.
 */
function useHeld(key: string, on: boolean, landed: boolean): boolean {
  const [letGo, setLetGo] = useState<string | null>(null);
  useEffect(() => {
    if (!on) return;
    if (landed) {
      setLetGo(key);
      return;
    }
    const t = setTimeout(() => setLetGo(key), HOLD_MS);
    return () => clearTimeout(t);
  }, [key, on, landed]);
  return on && !landed && letGo !== key;
}

/** How often, and how many times, Home asks again for the root's counts while the server is still counting them. */
const RECOUNT_MS = 2000;
const RECOUNT_TIMES = 30;

/**
 * The Explorer's root, with each folder's count: asked again while some folder has no count yet (the server counts
 * a large memory in the background and answers the folders without counts meanwhile).
 */
function useRoot(
  key: string,
  on: boolean,
  sel: HomeProps["sel"],
): { data?: Listing; done: boolean } {
  const [got, setGot] = useState<Got<Listing> | null>(null);
  useEffect(() => {
    if (!on) return;
    let live = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const ask = (left: number) => {
      browse<Listing>({ op: "ls", path: [] }, sel).then(
        (data) => {
          if (!live) return;
          setGot({ key, data });
          if (left > 0 && data.children.some((c) => c.count == null)) {
            timer = setTimeout(() => ask(left - 1), RECOUNT_MS);
          }
        },
        () => live && setGot((g) => (g?.key === key && g.data ? g : { key, failed: true })),
      );
    };
    ask(RECOUNT_TIMES);
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [key, on]);
  const mine = got?.key === key ? got : null;
  return { data: mine?.data, done: !on || mine !== null };
}

interface FactsPage {
  count: number;
  facts: { entity: string; sources?: { episode_id: string; source?: string | null }[] }[];
}
interface AdviceUsage {
  advice: {
    key: string;
    situation?: string;
    used: number;
    people?: number;
    ratified: boolean;
    held?: boolean;
    mine?: boolean;
    owner?: string | null;
    /** A compiled skill advice handed in full, with no note of its own: never ratified, so none waits. */
    skill?: boolean;
  }[];
}

/** A figure and its range (the 95% interval over resamples of the people; none while too few). */
type Spread = { low: number | null; mid: number; high: number | null };
type Arms<T> = { advice: T; holdout: T };
/** One intention-to-treat figure: each arm's, the difference (advice less holdout) and its 95% interval. */
type IttFigure = {
  advice: number | null;
  holdout: number | null;
  n: Arms<number>;
  people: Arms<number>;
  diff: number | null;
  low: number | null;
  high: number | null;
};

/** `/browse {op: "savings"}` (the memory's admins): advice against the sessions held out from it. */
interface Savings {
  days: number;
  state: "off" | "waiting" | "early" | "estimate";
  holdout: { share: number; sessions: Arms<number>; early_below: number };
  /** Every person session by the arm drawn as it opened (engines before it have none). */
  itt?: { state: Savings["state"]; primary: IttFigure };
  /** Routed sessions only: a diagnostic, not the randomized comparison. */
  saved: { cost_usd: Spread; per_session: { cost_usd: Arms<number | null> } } | null;
  quality: {
    state: string;
    with_outcome: Arms<number>;
    success_rate: Arms<number | null> & { diff: Spread | null };
  } | null;
}
interface Activity {
  people: { user: string; sessions: number; runs: number; answers: number }[];
  serving?: { sessions: number; sessions_served: number };
}

/** A source's first segment, as the Explorer files it under `sources/`. */
const prefixOf = (source: string | null | undefined) => (source ?? "").split(":")[0] || "unknown";

export function Home({
  sel,
  scope,
  me,
  admin,
  can,
  href,
  addToMemory,
  connect,
  onSummary,
  waiting,
}: HomeProps) {
  const key = JSON.stringify([sel.org, sel.team, sel.branch]);

  // Every part in a read of its own, all asked for at once, each shown as it lands: a part not worked out in time is
  // asked for again, on its own. null: a server with no such read (it refused the op as unknown), and Home makes a
  // read each, as before it.
  const [said, setSaid] = useState<{ key: string; h: HomeSummary | null } | null>(null);
  // Every part failed (other than as unknown): why, shown over the kept answer or on its own, with "Try again".
  const [failed, setFailed] = useState<{ key: string; why: string } | null>(null);
  // Bumped by "Try again": every part is asked for again.
  const [tries, setTries] = useState(0);
  // The answer the host kept from the last open, shown at once while the reads are out (and, part by part, until each
  // part's own lands), with a quiet "updating" beside the title. Each part's fresh answer replaces it.
  const kept = useMemo(() => keptHome(sel), [key]);
  useEffect(() => {
    let live = true;
    setFailed(null);
    // The answer so far: every part pending until its read lands.
    let h: HomeSummary = { since: kept?.since ?? 0, pending: [...PARTS] };
    let refused = 0;
    let gaveUp = false;
    setSaid({ key, h });
    const land = (part: string, fields: Partial<HomeSummary>, since?: number) => {
      h = { ...h, ...fields, since: since ?? h.since, pending: h.pending!.filter((p) => p !== part) };
      setSaid({ key, h });
      if (h.pending!.length) return;
      if (!gaveUp && keepable(h)) {
        try {
          transport().kept?.set(sel, KEPT, h);
        } catch {
          // Not kept: the next open reads it again, as before.
        }
      }
    };
    // A part not answered: what was kept of it stays shown, else it is left out.
    const leave = (part: string) => {
      gaveUp = true;
      const from = kept && fieldsOf(part).every((f) => f in kept) ? kept : {};
      land(part, fieldsFrom(part, from));
    };
    const ask = async (part: string) => {
      for (let again = 0, fails = 0; live && again <= ASK_AGAIN; again++) {
        let got: HomeSummary;
        try {
          got = await browse<HomeSummary>({ op: "home", parts: [part] }, sel);
          fails = 0;
        } catch (e) {
          if (!live) return;
          if (unknownOp(e)) {
            live = false;
            setSaid({ key, h: null });
            return;
          }
          // A first ask that fails isn't made again (a server that fails it is struggling): the part is left out,
          // and when every part is, Home says why.
          if (again === 0) {
            leave(part);
            if (++refused === PARTS.length) setFailed({ key, why: errorText(e) });
            return;
          }
          // Asked again after a wait that grows with each failure in a row (none after the last ask): what it
          // waited for goes on being worked out, and is kept for it.
          if (again < ASK_AGAIN) await wait(AFTER_FAILED_MS * 2 ** fails++);
          continue;
        }
        if (!live) return;
        if (!got.pending?.includes(part)) {
          const fields = fieldsFrom(part, got);
          land(part, fields, got.since);
          keepPart(sel, part, fields);
          return;
        }
      }
      if (live) leave(part);
    };
    for (const part of PARTS) void ask(part);
    return () => {
      live = false;
    };
  }, [key, tries]);
  // The parts so far, those not landed yet pending; null: a read each.
  const fresh = said?.key === key ? said.h : undefined;
  // Until every part has landed, the kept answer fills in for those that haven't. A server without the Home read
  // (null) drops it: Home then makes a read each. A part that failed shows what was kept of it. Made
  // once per answer: a new object each render would tell the page around Home (`onSummary`) again on every render,
  // which renders Home again.
  const one = useMemo(
    () => (fresh === undefined ? kept : fresh && kept ? overKept(fresh, kept) : fresh),
    [fresh, kept],
  );
  // Why every part failed, for this selection: nothing fresh comes, and Home shows the kept answer as it was (not as
  // "updating"), or, with none kept, says so.
  const why = failed?.key === key ? failed.why : null;
  const retry = () => setTries((n) => n + 1);
  const updating = !why && !!kept && (fresh === undefined || !!fresh?.pending?.length);
  const each = one === null;
  useEffect(() => {
    if (one !== undefined) onSummary?.(one);
  }, [one]);
  // A part has answered (or isn't the reader's): from the Home read, once it isn't pending; else once its own read
  // has.
  const done = (part: string, got: { done: boolean }) =>
    each ? got.done : one !== undefined && !one.pending?.includes(part);

  // The week, fixed for the page: a re-render doesn't move it.
  const since = useMemo(() => Date.now() * 1000 - WEEK_US, [key]);

  // What the memory holds: the Explorer's root, with each folder's count.
  // Only when the Home read is refused (an older server): the root's counts, asked again until counted.
  const rootGot = useRoot(key, each, sel);
  const counts: Record<string, number | null | undefined> | undefined = one
    ? (one.counts ?? undefined)
    : rootGot.data && Object.fromEntries(rootGot.data.children.map((c) => [c.name, c.count]));
  // Each source and when it last brought something.
  const sourcesGot = useGot(key, each, () =>
    browse<Listing>({ op: "ls", path: ["sources"], limit: 200 }, sel),
  );
  const sources = sourcesGot.data;
  // The facts that took effect this week: how many, on how many entities, and from where.
  const factsGot = useGot(key, each, () =>
    browse<FactsPage>(
      // As `entities/` counts them: a note's own fact is one of them.
      { op: "facts", valid_from: { gte: since }, limit: FACT_SAMPLE, order: "newest" },
      sel,
    ),
  );
  const facts = factsGot.data;
  const adviceGot = useGot(key, each, () =>
    browse<AdviceUsage>({ op: "advice_usage", days: WEEK_DAYS }, sel),
  );
  const advice = adviceGot.data;
  // The admins' read of who asked what (the team read, never the branch, as People reads it).
  const activityGot = useGot(key, each && admin, () =>
    call<Activity>({ org: sel.org, team: sel.team }, "admin", {
      op: "activity",
      sinceDays: WEEK_DAYS,
      limit: 1,
    }),
  );
  const activity = activityGot.data;
  // The last 30 days' use of each piece of advice: Served and Most used this month. Without the notes' text, which
  // neither shows (`light`; an older server sends it all the same).
  const monthGot = useGot(key, true, () =>
    browse<AdviceUsage>({ op: "advice_usage", days: MONTH_DAYS, light: true }, sel),
    "month",
  );
  const month = monthGot.data;
  // What memory changed for cost and outcomes, advice against the sessions held out from it (the admins').
  const savingsGot = useGot(key, admin, () => browse<Savings>({ op: "savings", days: MONTH_DAYS }, sel), "savings");
  const savings = savingsGot.data;
  const proposalsGot = useGot(key, each && can.review, () => review.proposals(sel));
  const proposals = proposalsGot.data;
  // Only the count: one conflict and the total.
  const conflictsGot = useGot(key, each && can.review, () =>
    review.conflicts(sel, { mine: true, limit: 1 }),
  );
  const conflicts = !can.review
    ? undefined
    : one
      ? one.conflicts == null
        ? undefined
        : { total: one.conflicts }
      : conflictsGot.data;
  // The dream's: its last pass, what waits, and what it applied this week, from one decision's read. The whole org's
  // for an admin; a member's is what it decided over their own memory (a server from before that refuses them: none).
  const dreamGot = useGot(key, each && can.review, () =>
    review.dream(sel, { view: admin ? "org" : "mine", status: "applied", since, limit: 1 }),
  );
  const dream = !can.review ? undefined : one ? (one.dream ?? undefined) : dreamGot.data;
  // The skills as the Skills page counts them, and those the dream revised that wait on an admin, which Org review
  // counts beside the dream's decisions. Its own read, not a Home part; an engine before the skills list's paging
  // answers no count: the root's stands in, and the revisions' row is left out.
  const skillsGot = useGot(
    key,
    can.repoSkills || (admin && can.review),
    () => call<SkillTotals>(sel, "skills", { op: "list", attention: true, limit: 1 }),
    "skills",
  );
  const listedSkills = can.repoSkills ? skillsGot.data : undefined;
  const revisions = admin && can.review ? skillsGot.data?.attention_total : undefined;
  // A first open, with no kept answer to show (the server may have started just now): the reads that fill one number or
  // the page's foot wait for Home's parts, so as not to be worked out beside them. What they fill shows as loading.
  const cold = HOLD !== "off" && !kept && !each;
  const held = useHeld(key, cold, !!fresh && !fresh.pending?.length);
  // The episodes as the Episodes page counts them. The root's count is its folder's, which holds sessions' records and
  // imported skills too.
  const episodesGot = useGot(
    key,
    true,
    () => browse<{ count: number }>({ op: "episodes", grouped: true, limit: 1 }, sel),
    "episodes",
    held,
  );
  // The month's sessions as Traces opens on them: everyone's for an admin, else the reader's own.
  const tracesGot = useGot(
    `${key}:${admin}`,
    true,
    () => (admin ? everyTrace(sel) : ownTraces(sel)),
    "traces",
    held,
  );
  const traces = tracesGot.data;
  // In twos, the other two wait for those (a wait of its own, from when those went out).
  const heldToo = useHeld(key, cold && HOLD === "two" && !held, tracesGot.done && episodesGot.done);
  const heldLast = held || heldToo;
  // What reuse saved (the admins'): its own read, not a Home part, so a server without it only leaves the panel out.
  const reuseGot = useGot(key, admin, () => browse<Reuse>({ op: "reuse", days: REUSE_DAYS }, sel), "reuse", heldLast);
  const reuse = reuseGot.data;
  // What agents paid connectors to read: its own read, so a server without it only leaves the panel out.
  const paidGot = useGot(key, true, () =>
    browse<ConnectorAnswers>({ op: "connector_answers", days: REUSE_DAYS }, sel),
    "paid",
    heldLast,
  );
  const paid = paidGot.data;

  const count = (name: string) => counts?.[name] ?? 0;
  // Empty only once counted: a folder the server is still counting has no count, and never reads as 0.
  const empty = counts?.sources === 0 && counts?.entities === 0;

  const weekFacts = useMemo(() => {
    if (one)
      return one.week
        ? {
            count: one.week.count,
            sampled: one.week.sample < one.week.count,
            entities: one.week.entities,
            bySource: one.week.by_source,
          }
        : null;
    if (!facts) return null;
    const entities = new Set(facts.facts.map((f) => f.entity));
    const bySource = new Map<string, number>();
    for (const f of facts.facts) {
      const p = prefixOf(f.sources?.[0]?.source);
      bySource.set(p, (bySource.get(p) ?? 0) + 1);
    }
    return {
      count: facts.count,
      sampled: facts.facts.length < facts.count,
      entities: entities.size,
      bySource: [...bySource].sort((a, b) => b[1] - a[1]),
    };
  }, [one, facts]);

  const served = useMemo(() => {
    if (one) return one.advice ?? null;
    if (!advice) return null;
    const used = advice.advice.filter((a) => a.used > 0);
    return {
      times: used.reduce((n, a) => n + a.used, 0),
      notes: used.length,
      waiting: advice.advice.filter((a) => !a.mine && !a.skill && a.used > 0 && !a.ratified && !a.held).length,
    };
  }, [one, advice]);

  const asked = useMemo(() => {
    if (one) return admin ? (one.activity ?? null) : null;
    if (!activity) return null;
    const people = activity.people.filter((p) => p.sessions + p.runs + p.answers > 0);
    return {
      people: people.length,
      sessions: people.reduce((n, p) => n + p.sessions + p.runs + p.answers, 0),
      served: activity.serving?.sessions_served,
      of: activity.serving?.sessions,
    };
  }, [one, admin, activity]);

  const waits = one && can.review ? (one.proposals ?? null) : null;
  const mine = waits ? waits.mine : proposals ? needsMe(proposals, me).length : undefined;
  const recent = ((one ? one.sources : sources?.children) ?? [])
    .map((c) => ({ c, at: c.latest ?? c.occurred_at ?? 0 }))
    .sort((a, b) => b.at - a.at);

  const actions = (
    <div className="hm-actions" aria-label="Quick actions">
      <a className="btn hm-search" href={href({ kind: "search", query: "" })}>
        <Icon name="search" size={14} /> Search
      </a>
      {addToMemory}
    </div>
  );

  const needs: (NeedRow | false | undefined)[] = [
    waiting !== undefined && {
      key: "held",
      short: ["thing to approve", "things to approve"],
      href: href({ kind: "held" }),
      n: waiting,
      one: "thing an app asked to remember waits for your approval",
      many: "things apps asked to remember wait for your approval",
    },
    mine !== undefined && {
      key: "proposals",
      short: ["proposal to review", "proposals to review"],
      href: href({ kind: "review" }, { tab: "proposals", filter: "mine" }),
      n: mine,
      one: "proposal needs your review",
      many: "proposals need your review",
    },
    dream !== undefined && {
      key: "dream",
      short: ["dream decision", "dream decisions"],
      // An admin's: the whole org's, as Org review lists them. A member's: their own, under Needs you.
      href: href({ kind: "review" }, { tab: admin ? "org" : "needs" }),
      n: dream.counts.waiting,
      one: admin ? "dream decision waits for the org's review" : "dream decision waits for you",
      many: admin ? "dream decisions wait for the org's review" : "dream decisions wait for you",
    },
    revisions !== undefined && {
      key: "revisions",
      short: ["skill revision", "skill revisions"],
      // Org review lists them beside the dream's decisions, each with a way to its review on the Skills page.
      href: href({ kind: "review" }, { tab: "org" }),
      n: revisions,
      one: "skill revision waits for the org's review",
      many: "skill revisions wait for the org's review",
    },
    conflicts !== undefined && {
      key: "conflicts",
      short: ["conflict to settle", "conflicts to settle"],
      href: href({ kind: "review" }, { tab: "conflicts", mine: "1" }),
      n: conflicts.total,
      one: "conflict is yours to settle",
      many: "conflicts are yours to settle",
    },
    admin &&
      !!served && {
        key: "advice",
        short: ["advice to ratify", "advice to ratify"],
        // Advice's Needs review, over the same week the count is.
        href: href({ kind: "advice" }, { filter: "review", days: "7" }),
        n: served.waiting,
        one: "piece of team advice served this week waits for ratifying",
        many: "pieces of team advice served this week wait for ratifying",
      },
  ];
  const banners = needs.filter((r): r is NeedRow => !!r && r.n > 0);

  // A day a bar over the last 30 days, for the Served figure: the sessions begun (the org's admins), else the facts
  // learned (everyone who reads the memory). From a server before the month was counted, none.
  const daily = useMemo(() => {
    if (admin && !tracesGot.done) return null;
    const by = traces?.byDay?.length ? traces.byDay : one?.month?.facts;
    if (!by?.length) return null;
    return { what: by === one?.month?.facts ? "new facts" : "sessions", days: by };
  }, [one, admin, tracesGot.done, traces]);

  // The month's advice by use, the most used first: what led agents' work.
  const used = useMemo(
    () => (month?.advice ?? []).filter((a) => a.used > 0).sort((a, b) => b.used - a.used),
    [month],
  );
  const times = month ? used.reduce((n, a) => n + a.used, 0) : undefined;
  const effect = admin ? effectOf(savings) : null;
  const reused = !!reuse && (reuse.asked.reread_usd ?? 0) >= SHOWN_FROM_USD;
  const skillsAt = href(can.repoSkills ? { kind: "repo-skills" } : { kind: "folder", path: ["skills"] });
  const adviceAt = href(can.lessons ? { kind: "learned" } : { kind: "advice" });

  const filled = !(why && !kept) && !empty;

  const header = (
    <header className="hm-head">
      <div className="hm-title">
        {(scope || updating || (why && kept)) && (
          <p className="hm-scope">
            {scope && <span className="hm-scope-name">{scope}</span>}
            {updating && (
              <span
                className="hm-updating"
                role="status"
                title="Shown from your last visit while the memory is read again"
              >
                · updating
              </span>
            )}
            {why && kept && (
              <span className="hm-updating" role="status" title={why}>
                · from your last visit, couldn't refresh.{" "}
                <button type="button" className="link" onClick={retry}>
                  Try again
                </button>
              </span>
            )}
          </p>
        )}
        {filled && <Headline times={times} effect={effect} />}
      </div>
      {!empty && actions}
    </header>
  );

  // On a filled memory the header is in the main column, beside the statistics; otherwise above the rest.
  const { rail, short } = useRailFits(filled);

  return (
    <div className="hm">
      {!filled && header}

      {why && !kept && (
        <ErrorState title="Couldn't read this memory's numbers" message={why} onRetry={retry} />
      )}

      {why && !kept ? null : empty ? (
        <>
          <Waiting rows={banners} all={can.review ? href({ kind: "review" }) : undefined} />
          <NewMemory addToMemory={addToMemory} connect={connect} />
        </>
      ) : (
        // One column on a narrow page: the headline and what waits, the statistics as boxes, then what was used most.
        // On a wide one the statistics are a column on the right, beside the rest.
        <div className={short ? "hm-grid hm-short" : "hm-grid"}>
          {header}
          <div className="hm-top">
            <Waiting rows={banners} all={can.review ? href({ kind: "review" }) : undefined} />
          </div>

          <aside className="hm-rail" aria-labelledby="hm-rail" ref={rail}>
            <div className="hm-rail-head">
              <h2 id="hm-rail">This month</h2>
              <span className="hm-when">Last {MONTH_DAYS} days</span>
            </div>

            <section className="hm-box" aria-labelledby="hm-know">
              <h3 className="hm-box-h" id="hm-know">
                In memory
              </h3>
              {/* Advice and skills are counted with the root at once (only episodes and entities are counted in the
                  background), and a folder the memory doesn't have counts 0. */}
              {counts ? (
                <InMemory
                  advice={count("advice")}
                  skills={listedSkills?.total ?? count("skills")}
                  imported={listedSkills?.origin_totals?.imported ?? 0}
                  adviceAt={adviceAt}
                  skillsAt={skillsAt}
                  traces={traces?.sessions}
                  held={cold ? { traces: tracesGot.done, episodes: episodesGot.done } : undefined}
                  tracesAt={href({ kind: "folder", path: ["sessions"] }, { days: String(MONTH_DAYS), source: "sessions" })}
                  episodes={episodesGot.data?.count}
                  entities={counts.entities ?? undefined}
                  weekFacts={weekFacts?.count}
                  episodesAt={href({ kind: "episodes" })}
                  factsAt={href({ kind: "facts" })}
                />
              ) : (
                <BoxSkeleton />
              )}
            </section>

            <section className="hm-box" aria-labelledby="hm-served">
              <h3 className="hm-box-h" id="hm-served">
                Served
              </h3>
              {times !== undefined ? (
                <>
                  <p className="hm-big">
                    <span className="hm-big-n">{times.toLocaleString()}</span>
                    <span className="hm-big-of">{times === 1 ? "time" : "times"}</span>
                  </p>
                  <p className="hm-line">
                    {used.length.toLocaleString()} {used.length === 1 ? "piece" : "pieces"} of advice
                    {asked?.served != null && asked.of ? (
                      <>
                        {"; this week in "}
                        <b>
                          {asked.served.toLocaleString()} of {asked.of.toLocaleString()}
                        </b>{" "}
                        sessions that reached memory ({Math.round((asked.served / asked.of) * 100)}%), across {asked.people}{" "}
                        {asked.people === 1 ? "teammate" : "teammates"}
                      </>
                    ) : null}
                  </p>
                  {daily ? (
                    <Bars what={daily.what} days={daily.days} />
                  ) : (
                    cold && admin && !tracesGot.done && <BarsSkeleton />
                  )}
                </>
              ) : monthGot.done ? (
                <p className="hm-quiet-line">Couldn't count what was served</p>
              ) : (
                <BoxSkeleton />
              )}
            </section>

            {/* What memory saved, one box: against the sessions held out from it, and by reuse. Two figures worked
                out differently, side by side, never added together. */}
            {admin && ((savingsGot.done && (effect || cold)) || reused) && (
              <section className="hm-box" aria-labelledby="hm-effect">
                <h3 className="hm-box-h" id="hm-effect">
                  Saved
                </h3>
                {savingsGot.done && effect && <Effect e={effect} />}
                {reused && reuse ? (
                  <ByReuse r={reuse} />
                ) : (
                  // On a first open its place is held while it is read, and kept when there is nothing to put in it.
                  cold && <ReuseHeld done={reuseGot.done} />
                )}
              </section>
            )}
          </aside>

          <section className="hm-panel hm-most" aria-labelledby="hm-most">
            <div className="hm-most-head">
              <h2 className="hm-panel-h" id="hm-most">
                Most used this month
              </h2>
              <span className="hm-most-all">
                <a href={adviceAt}>All advice →</a>
                <a href={skillsAt}>All skills →</a>
              </span>
            </div>
            {month ? (
              used.length > 0 ? (
                <ul className="hm-most-rows" aria-label="Most used this month">
                  {used.slice(0, MOST_SHOWN).map((a) => (
                    <MostRow
                      key={`${a.key}@${a.owner ?? ""}`}
                      a={a}
                      max={used[0]?.used ?? 1}
                      href={
                        a.skill
                          ? skillsAt
                          : can.lessons && !a.mine
                            ? href({ kind: "learned", lesson: a.key })
                            : href({ kind: "advice" })
                      }
                    />
                  ))}
                </ul>
              ) : (
                <p className="hm-quiet-line">Nothing was served from memory in the last {MONTH_DAYS} days</p>
              )
            ) : monthGot.done ? (
              <p className="hm-quiet-line">Couldn't read what was used</p>
            ) : (
              <div className="hm-most-rows" aria-hidden="true">
                {[0, 1, 2, 3].map((i) => (
                  <span key={i} className="sk hm-source-sk" />
                ))}
              </div>
            )}
          </section>

          {cold && !paidGot.done && (
            <div className="hm-rest" aria-hidden="true">
              <div className="hm-panel hm-paid hm-paid-sk">
                {[0, 1, 2].map((i) => (
                  <span key={i} className="sk hm-source-sk" />
                ))}
              </div>
            </div>
          )}
          {paid && paid.connectors.length > 0 && (
            <div className="hm-rest">
              <ConnectorsPaid
                p={paid}
                sources={recent.map((r) => r.c.name)}
                connectAt={connect?.sources}
              />
            </div>
          )}
        </div>
      )}
    </div>
  );
}

interface NeedRow {
  key: string;
  href: string;
  n: number;
  one: string;
  many: string;
  /** As a chip says it, after its number: one, many. */
  short: [string, string];
}

/**
 * Whether the statistics column fits the window: on a wide page it is held in place as tall as the window, and never
 * scrolls on its own, so when it would overflow (a short window, or more in it) Home shows the statistics as tiles
 * instead (`short`), until the window is tall enough for the column again. Checked on every render, as the column
 * fills in, and when the window or the column changes size.
 */
function useRailFits(on: boolean): { rail: React.RefObject<HTMLElement>; short: boolean } {
  const rail = useRef<HTMLElement>(null);
  const [short, setShort] = useState(false);
  // The window height the column needs, from when it last overflowed.
  const needs = useRef(0);
  const check = useRef(() => {});
  check.current = () => {
    const el = rail.current;
    if (!el) return;
    if (!short) {
      const over = el.scrollHeight - el.clientHeight;
      if (over > 1) {
        needs.current = window.innerHeight + over;
        setShort(true);
      }
    } else if (window.innerHeight >= needs.current) setShort(false);
  };
  useLayoutEffect(() => check.current());
  useEffect(() => {
    const el = rail.current;
    if (!on || !el) return;
    const again = () => check.current();
    const sized = new ResizeObserver(again);
    sized.observe(el);
    window.addEventListener("resize", again);
    return () => {
      sized.disconnect();
      window.removeEventListener("resize", again);
    };
  }, [on]);
  return { rail, short };
}

/** Below this the figure is too small to mean much, so the panel stays off the page until reuse has saved it. */
const SHOWN_FROM_USD = 1;

/** The reuse line's place, as tall as it, while it is read; then that there is nothing to say. */
function ReuseHeld({ done }: { done: boolean }) {
  return (
    <div className="hm-reuse" aria-hidden={!done}>
      <span className="hm-label-tip">By reuse{done ? ": nothing to show yet" : ": re-reading avoided"}</span>
      <span className={done ? "hm-reuse-n" : "hm-reuse-n sk hm-reuse-sk"}>{"\u00a0"}</span>
    </div>
  );
}

/**
 * What reuse saved in the window, a line in the Saved box: the episodes agents didn't read again because memory served
 * them facts, at a reading model's input list price. An estimate, said so beside it; a hook's recall apart.
 */
function ByReuse({ r }: { r: Reuse }) {
  const a = r.asked;
  return (
    <div className="hm-reuse">
      <span className="hm-label-tip">
        By reuse: re-reading avoided
        <InfoTip label="How re-reading avoided is worked out">
          <dl className="hm-pop-rows">
            <dt>Tokens not re-read</dt>
            <dd>{a.reread_tokens.toLocaleString()}</dd>
            <dt>Episode reads</dt>
            <dd>{a.episode_uses.toLocaleString()}</dd>
            <dt>Episodes</dt>
            <dd>{a.episodes.toLocaleString()}</dd>
            <dt>Searches</dt>
            <dd>{a.reads.toLocaleString()}</dd>
          </dl>
          <p>
            Each episode a served fact came from, counted once per person a day, over the last {r.days} days, at{" "}
            {r.read_as}&rsquo;s list price. An estimate, not a comparison with sessions held out from memory, so never
            added to that figure.
          </p>
          {a.unsized_uses > 0 && (
            <p>
              {a.unsized_uses.toLocaleString()} unsized {a.unsized_uses === 1 ? "read" : "reads"} left out.
            </p>
          )}
          {r.recall.reads > 0 && (
            <p>Hooks also recalled {r.recall.facts_served.toLocaleString()} {r.recall.facts_served === 1 ? "fact" : "facts"} unasked; not counted.</p>
          )}
        </InfoTip>
      </span>
      <b className="hm-reuse-n">{usd(a.reread_usd ?? 0)}</b>
    </div>
  );
}

/** Tokens as Home shows a large count: 3.1M, 48k, 900. */
function tokens(n: number): string {
  if (n >= 1e6) return `${(n / 1e6).toFixed(n >= 1e7 ? 0 : 1)}M`;
  if (n >= 1e3) return `${Math.round(n / 1e3)}k`;
  return n.toLocaleString();
}

/**
 * What the agents paid connectors to read (`connector_answers`), costliest first: each connector's answers, their
 * tokens and what those cost to read at list price, and whether memory already reads it as a source. One it doesn't
 * is offered to connect, where the host says where (`connect.sources`). Counts only, a floor: just the answers a
 * hook marked.
 */
function ConnectorsPaid({
  p,
  sources,
  connectAt,
}: {
  p: ConnectorAnswers;
  sources: string[];
  connectAt?: string;
}) {
  const answers = p.connectors.reduce((n, c) => n + c.answers, 0);
  const connected = (c: ConnectorPaid) => {
    const name = plain(c.connector);
    return (
      name.length > 0 &&
      sources.some((s) => {
        const src = plain(s);
        return src.length > 0 && (src.startsWith(name) || name.startsWith(src));
      })
    );
  };
  const how =
    `Counted from ${p.sessions_with_answers.toLocaleString()} of ${p.sessions.toLocaleString()} ` +
    `${p.of === "you" ? "of your sessions" : "sessions"} in the last ${p.days} days: each connector answer of ` +
    `about 1,000 tokens or more that a hook marked. Tokens are what the answer put into the agent's context, priced as ` +
    `${p.read_as} reads them at list price. A floor: a long session keeps only its trace's end, and older plugins ` +
    `and hosts without the hook mark nothing. Tool wait times aren't measured.`;
  return (
    <section className="hm-panel hm-paid" aria-labelledby="hm-paid" title={how}>
      <h2 className="hm-panel-h" id="hm-paid">
        Answers your agents paid connectors for
        <span className="hm-when">
          last {p.days} days{p.of === "you" ? " · your sessions" : ""}
        </span>
      </h2>
      <p className="hm-paid-lede">
        <strong>
          {"\u2248"} {tokens(p.tokens)} tokens{p.usd != null && <> ({usd(p.usd)})</>}
        </strong>{" "}
        went to {answers.toLocaleString()} {answers === 1 ? "answer" : "answers"} your agents read from connectors.
        Connect a source once and memory keeps what holds as facts, for every agent on the team.
      </p>
      <ul className="hm-paid-rows" aria-label="Connectors">
        {p.connectors.map((c) => {
          const on = connected(c);
          return (
            <li key={c.connector} className="hm-paid-row">
              <span className="hm-paid-mark" aria-hidden="true">
                {c.connector.charAt(0).toUpperCase()}
              </span>
              <span className="hm-paid-who">
                <span className="hm-paid-name">
                  {c.connector}
                  <span className={`hm-paid-tag ${on ? "hm-paid-on" : ""}`}>
                    {on ? "Connected" : "Not connected"}
                  </span>
                </span>
                <span className="hm-note">
                  {c.answers.toLocaleString()} {c.answers === 1 ? "answer" : "answers"} in{" "}
                  {c.sessions.toLocaleString()} {c.sessions === 1 ? "session" : "sessions"}
                  {p.of === "everyone" && <>, {c.people.toLocaleString()} {c.people === 1 ? "person" : "people"}</>}
                  {c.tools.length > 0 && <> {"\u00b7"} </>}
                  <span className="mono">{c.tools.map((t) => t.tool).join(", ")}</span>
                </span>
              </span>
              <span className="hm-paid-cost">
                <span className="hm-fig">{tokens(c.tokens)}</span>
                <span className="hm-note">tokens{c.usd != null && <> {"\u00b7"} {usd(c.usd)}</>}</span>
              </span>
              {!on && connectAt ? (
                <a className="btn btn-primary hm-paid-act" href={connectAt}>
                  Connect
                </a>
              ) : (
                <span className="hm-paid-act" />
              )}
            </li>
          );
        })}
      </ul>
      {!connectAt && p.connectors.some((c) => !connected(c)) && (
        <p className="hm-foot">Connect these where your memory&apos;s sources are set up.</p>
      )}
    </section>
  );
}

/**
 * What the holdout comparison says, as Home shows it, or nothing to show: none while no session is held out, nor while
 * neither cost nor outcomes compare. `worse`: tasks succeeded less often with memory and the comparison is settled
 * (past early, its whole range below no difference), which then leads the figure instead of the dollars. `tally`: the
 * sessions behind the rates while they are too few to tell, said as counts instead.
 */
type Effect = {
  /** The share of graded requests the person corrected, with the team's notes against without (none from an older
   * engine, which shows the routed figures as before). */
  corrected: IttFigure | null;
  /** Under the engine's early bar of sessions held out, over every person session by arm. */
  correctedEarly: boolean;
  saved: Savings["saved"];
  rate: { advice: number; holdout: number } | null;
  worse: boolean;
  tally: { advice: [number, number]; holdout: [number, number] } | null;
  early: boolean;
  held: number;
  state: Savings["state"];
};

function effectOf(s: Savings | undefined): Effect | null {
  if (!s || s.state === "off") return null;
  const r = s.quality?.success_rate;
  const rate = r && r.advice != null && r.holdout != null ? { advice: r.advice, holdout: r.holdout } : null;
  // Settled: past early, with a range. Before that a session or two decides the rates, so they are counts, not a verdict.
  const high = r?.diff?.high;
  const settled = s.quality?.state === "estimate" && high != null;
  const n = s.quality?.with_outcome;
  const of = (rate: number, n: number): [number, number] => [Math.round(rate * n), n];
  const p = s.itt?.primary;
  const corrected = p && p.advice != null && p.holdout != null && p.diff != null ? p : null;
  return {
    corrected,
    correctedEarly: s.itt?.state !== "estimate",
    saved: s.saved,
    rate,
    worse: !!rate && settled && high! < 0,
    tally: rate && n && !settled ? { advice: of(rate.advice, n.advice), holdout: of(rate.holdout, n.holdout) } : null,
    early: s.state === "early",
    held: s.holdout.sessions.holdout,
    state: s.state,
  };
}

/** Dollars as a headline says them: whole from $10, else to the cent. */
function dollars(n: number): string {
  return Math.abs(n) >= 10 ? `${n < 0 ? "−" : ""}$${Math.round(Math.abs(n)).toLocaleString()}` : usd(n);
}

const pct = (r: number) => `${Math.round(r * 100)}%`;

/** The page's one sentence: how often agents used memory this month, and what it saved where that is known. */
function Headline({ times, effect }: { times?: number; effect: Effect | null }) {
  if (times === undefined)
    return (
      <h1 className="hm-lede" aria-busy="true">
        <span className="sk hm-lede-sk" />
      </h1>
    );
  // Said in the headline only once the comparison is past early: a handful of sessions is the tile's to qualify. With
  // every session compared by its arm (`corrected`), only a difference whose whole interval is below zero is said; the
  // dollars, from routed sessions alone, never are.
  const c = effect?.corrected;
  const fewer = c && !effect!.correctedEarly && c.high != null && c.high < 0 ? c : null;
  const saved =
    effect && !c && !effect.worse && !effect.early && effect.saved && effect.saved.cost_usd.mid > 0
      ? effect.saved.cost_usd.mid
      : null;
  return (
    <h1 className="hm-lede">
      {times === 0
        ? "Your agents haven't used memory in the last 30 days."
        : `Your agents used memory ${times.toLocaleString()} ${times === 1 ? "time" : "times"} this month${
            fewer
              ? `, and people corrected their work less often with the team's notes (${pct(fewer.advice!)} of requests, ${pct(fewer.holdout!)} without)`
              : saved != null
                ? ` and saved about ${dollars(saved)}`
                : ""
          }.`}
    </h1>
  );
}

/** What waits on the reader: a chip each, into where it waits; nothing at all when nothing does. */
function Waiting({ rows, all }: { rows: NeedRow[]; all?: string }) {
  if (!rows.length) return null;
  return (
    <section className="hm-wait" aria-labelledby="hm-wait">
      <h2 className="hm-wait-h" id="hm-wait">
        Waiting on you
      </h2>
      {rows.map(({ key, href, n, one, many, short }) => (
        <a key={key} className="hm-chip" href={href} title={`${n.toLocaleString()} ${n === 1 ? one : many}`}>
          <b className="hm-fig">{n.toLocaleString()}</b> {n === 1 ? short[0] : short[1]}
        </a>
      ))}
      {all && (
        <a className="hm-wait-all" href={all}>
          Review all <Icon name="chevron" size={12} />
        </a>
      )}
    </section>
  );
}

/** Where a box's figures will be, while its read is out. */
function BoxSkeleton() {
  return (
    <div className="hm-box-sk" aria-hidden="true">
      <span className="sk sk-n" />
      <span className="sk sk-label" />
    </div>
  );
}

/** What agents are given: the advice and the skills, split, and what the memory learned them from. */
function InMemory({
  advice,
  skills,
  imported,
  adviceAt,
  skillsAt,
  traces,
  tracesAt,
  episodes,
  entities,
  weekFacts,
  episodesAt,
  factsAt,
  held,
}: {
  advice: number;
  skills: number;
  /** How many of the skills were imported, not learned here. */
  imported: number;
  adviceAt: string;
  skillsAt: string;
  traces?: number;
  tracesAt: string;
  episodes?: number;
  entities?: number;
  weekFacts?: number;
  episodesAt?: string;
  factsAt: string;
  /** On an open that held these two counts back: whether each has answered (or failed). Until then a shimmer has its
   * place, and one that failed keeps it, so nothing under them moves. */
  held?: { traces: boolean; episodes: boolean };
}) {
  const all = advice + skills;
  const share = all ? (advice / all) * 100 : 0;
  return (
    <>
      <p className="hm-big">
        <span className="hm-big-n">{all.toLocaleString()}</span>
        <span className="hm-big-of">skills and advice</span>
      </p>
      {all > 0 && (
        <div className="hm-split" aria-hidden="true">
          <span className="hm-split-a" style={{ width: `${share}%` }} />
          <span className="hm-split-s" style={{ width: `${100 - share}%` }} />
        </div>
      )}
      <p className="hm-keys">
        <a href={adviceAt}>
          <span className="hm-key hm-key-a" aria-hidden="true" />
          <b className="hm-fig">{advice.toLocaleString()}</b> advice
        </a>
        <a href={skillsAt}>
          <span className="hm-key hm-key-s" aria-hidden="true" />
          <b className="hm-fig">{skills.toLocaleString()}</b> {skills === 1 ? "skill" : "skills"}
          {imported > 0 && ` (${imported.toLocaleString()} imported)`}
        </a>
      </p>
      {traces == null && held && (
        <p className="hm-line" aria-hidden={!held.traces}>
          {held.traces ? (
            "Couldn't count the sessions"
          ) : (
            <>
              <span className="sk hm-fig-sk" /> sessions in the last {MONTH_DAYS} days
            </>
          )}
        </p>
      )}
      {traces != null && (
        <p className="hm-line">
          <a href={tracesAt}>
            <b>{traces.toLocaleString()}</b> {traces === 1 ? "session" : "sessions"}
          </a>{" "}
          in the last {MONTH_DAYS} days
        </p>
      )}
      <p className={held ? "hm-small hm-small-held" : "hm-small"}>
        {episodes == null && held && !held.episodes && (
          <>
            <span className="sk hm-fig-sk" aria-hidden="true" /> episodes{" · "}
          </>
        )}
        {episodes != null && (
          <>
            {episodesAt ? <a href={episodesAt}>{episodes.toLocaleString()} {episodes === 1 ? "episode" : "episodes"}</a> : `${episodes.toLocaleString()} ${episodes === 1 ? "episode" : "episodes"}`}
            {" · "}
          </>
        )}
        {entities != null && <a href={factsAt}>{entities.toLocaleString()} {entities === 1 ? "entity" : "entities"}</a>}
        {weekFacts != null && <> {"·"} {weekFacts.toLocaleString()} {weekFacts === 1 ? "new fact" : "new facts"} this week</>}
      </p>
    </>
  );
}

/** The bars' place while their days are read, as tall as they and their dates. */
function BarsSkeleton() {
  return (
    <div className="hm-bars" aria-hidden="true">
      <div className="hm-bars-cols">
        <span className="sk hm-bars-sk" />
      </div>
      <div className="hm-bars-axis">
        <span>&nbsp;</span>
      </div>
    </div>
  );
}

/** A bar a day, oldest on the left, today's dark; each bar's day and count on hover. */
function Bars({ what, days }: { what: string; days: [number, number][] }) {
  const max = Math.max(1, ...days.map(([, n]) => n));
  const date = (us: number) =>
    new Date(us / 1000).toLocaleDateString(undefined, { month: "short", day: "numeric", timeZone: "UTC" });
  const first = days[0];
  const last = days[days.length - 1];
  if (!first || !last) return null;
  const What = what.charAt(0).toUpperCase() + what.slice(1);
  return (
    <figure className="hm-bars">
      <div
        className="hm-bars-cols"
        role="img"
        aria-label={`${What} each day over the last ${days.length} days, ${last[1]} today`}
      >
        {days.map(([day, n], i) => (
          <span
            key={day}
            className={`hm-bar ${i === days.length - 1 ? "hm-bar-now" : ""}`}
            style={{ height: `${Math.max(n ? 4 : 0, (n / max) * 100)}%` }}
            title={`${date(day)}: ${n.toLocaleString()} ${what}`}
          />
        ))}
      </div>
      <figcaption className="hm-bars-axis">
        <span>{date(first[0])}</span>
        <span>
          {What} a day · today, {last[1].toLocaleString()}
        </span>
      </figcaption>
    </figure>
  );
}

/** How it's measured, beside the Saved figure. */
function EffectHow({ e }: { e: Effect }) {
  if (e.corrected)
    return (
      <InfoTip label="How it's measured">
        <p>
          A share of sessions, picked at random as they open, is served none of the team&rsquo;s notes. Every
          person&rsquo;s session of the last 30 days counts in the arm it was drawn into (programs, evals and shared
          accounts left out), and each request in it is graded by the person&rsquo;s next message: accepted or
          corrected.
        </p>
        <p>
          The range is a 95% interval from resampling people, as one person&rsquo;s sessions aren&rsquo;t independent.
          Cost is compared only over the sessions a note was routed in, so it is a guide, not the measure.{" "}
          {e.held.toLocaleString()} {e.held === 1 ? "session was" : "sessions were"} held out.
        </p>
      </InfoTip>
    );
  return (
    <InfoTip label="How it's measured">
      <p>
        A share of sessions, picked at random as they open, is served none of the team&rsquo;s advice. Per kind of task,
        the median cost of one of those less the median of one with advice, times the sessions with advice; added up
        over the last 30 days at list price.
      </p>
      <p>
        Success is what came of each session (its pull requests, the person&rsquo;s rating, or whether they accepted
        its work). {e.held.toLocaleString()} {e.held === 1 ? "session was" : "sessions were"} held out.
      </p>
    </InfoTip>
  );
}

/** The holdout comparison: dollars saved against the sessions held out from memory, or, where tasks succeeded less
 * often with memory, that first. */
function Effect({ e }: { e: Effect }) {
  if (e.corrected) return <Corrected e={e} c={e.corrected} />;
  const s = e.saved;
  const per = s?.per_session.cost_usd;
  const widest = per && per.advice != null && per.holdout != null ? Math.max(per.advice, per.holdout) : 0;
  const t = e.tally;
  const rateLine = t ? (
    <>
      Too few sessions to tell yet: {t.advice[0]} of {t.advice[1]} tasks succeeded with memory, {t.holdout[0]} of{" "}
      {t.holdout[1]} without.
    </>
  ) : (
    e.rate && (
      <>
        Tasks succeeded {pct(e.rate.advice)} of the time with memory, {pct(e.rate.holdout)} without.
      </>
    )
  );
  if (e.worse && e.rate)
    return (
      <>
        <p className="hm-big">
          <span className="hm-big-n hm-bad">{pct(e.rate.advice)}</span>
          <span className="hm-big-of">of tasks succeeded with memory, {pct(e.rate.holdout)} without</span>
        </p>
        {s && (
          <p className="hm-line">
            Cost {s.cost_usd.mid >= 0 ? "saved" : "added"}: about {dollars(Math.abs(s.cost_usd.mid))}
          </p>
        )}
        <p className="hm-small hm-split-line">
          <span>Tasks went worse with memory: look before counting the savings</span>
          <EffectHow e={e} />
        </p>
      </>
    );
  if (!s)
    return (
      <>
        <p className="hm-line">Not measurable yet: the sessions held out from memory haven&rsquo;t been priced.</p>
        {rateLine && <p className="hm-small">{rateLine}</p>}
        <p className="hm-small hm-split-line">
          <span>
            {e.held.toLocaleString()} {e.held === 1 ? "session" : "sessions"} held out so far
          </span>
          <EffectHow e={e} />
        </p>
      </>
    );
  const range = s.cost_usd.low != null && s.cost_usd.high != null ? s.cost_usd : null;
  return (
    <>
      <p className="hm-big">
        <span className={`hm-big-n ${s.cost_usd.mid >= 0 ? "hm-good" : "hm-bad"}`}>
          {s.cost_usd.mid < 0 && "−"}
          {dollars(Math.abs(s.cost_usd.mid))}
        </span>
        <span className="hm-big-of">{s.cost_usd.mid >= 0 ? "vs. without memory" : "more than without memory"}</span>
      </p>
      {per && per.advice != null && per.holdout != null && widest > 0 && (
        <div className="hm-arms">
          <span>With memory</span>
          <span className="hm-arm hm-arm-a" style={{ width: `${(per.advice / widest) * 100}%` }} aria-hidden="true" />
          <b className="hm-fig">{usd(per.advice)}</b>
          <span>Without</span>
          <span className="hm-arm hm-arm-h" style={{ width: `${(per.holdout / widest) * 100}%` }} aria-hidden="true" />
          <b className="hm-fig">{usd(per.holdout)}</b>
        </div>
      )}
      <p className="hm-small">
        Cost a session.{rateLine && <> {rateLine}</>}
        {e.early && <> Early: few sessions held out so far.</>}
      </p>
      <p className="hm-small hm-split-line">
        <span>
          {range ? (
            <>
              Likely {dollars(range.low!)} to {dollars(range.high!)}
            </>
          ) : (
            "No range yet"
          )}
        </span>
        <EffectHow e={e} />
      </p>
    </>
  );
}

/** Points, signed: `−5.3 points`. */
const points = (d: number) => `${d < 0 ? "−" : d > 0 ? "+" : ""}${Math.abs(d * 100).toFixed(1)}`;

/** The intention-to-treat comparison: how often people corrected their agents' work with the team's notes and
 * without, the difference and its interval, and whether that interval settles it. The routed cost below it, a guide. */
function Corrected({ e, c }: { e: Effect; c: IttFigure }) {
  const range = c.low != null && c.high != null ? { low: c.low, high: c.high } : null;
  const verdict = !range
    ? "Too few people to give a range yet"
    : range.high < 0
      ? "Fewer corrections with the team's notes"
      : range.low > 0
        ? "More corrections with the team's notes: look at what they serve"
        : "Not settled yet: the range includes no difference";
  const s = e.saved;
  return (
    <>
      <p className="hm-big">
        <span className={`hm-big-n ${range && range.high < 0 ? "hm-good" : range && range.low > 0 ? "hm-bad" : ""}`}>
          {pct(c.advice!)}
        </span>
        <span className="hm-big-of">of requests corrected with the team&rsquo;s notes, {pct(c.holdout!)} without</span>
      </p>
      <p className="hm-line">
        {points(c.diff!)} points
        {range && (
          <>
            {" "}
            (95%: {points(range.low)} to {points(range.high)})
          </>
        )}
      </p>
      <p className="hm-small">
        {verdict}. {c.n.advice.toLocaleString()} and {c.n.holdout.toLocaleString()} graded requests, from{" "}
        {c.people.advice} and {c.people.holdout} people.
        {e.correctedEarly && <> Early: few sessions held out so far.</>}
      </p>
      {s && (
        <p className="hm-small">
          Routed sessions only: cost {s.cost_usd.mid >= 0 ? "saved" : "added"} about {dollars(Math.abs(s.cost_usd.mid))}
          {s.cost_usd.low != null && s.cost_usd.high != null && (
            <>
              {" "}
              ({dollars(s.cost_usd.low)} to {dollars(s.cost_usd.high)})
            </>
          )}
          , a guide.
        </p>
      )}
      <p className="hm-small hm-split-line">
        <span>
          {e.held.toLocaleString()} {e.held === 1 ? "session" : "sessions"} held out
        </span>
        <EffectHow e={e} />
      </p>
    </>
  );
}

/** One of the month's most used: what it is, how often it was used against the most used, and by how many. */
function MostRow({ a, max, href }: { a: AdviceUsage["advice"][number]; max: number; href: string }) {
  const name = a.situation || a.key.split("/").pop() || a.key;
  return (
    <li>
      <a className="hm-most-row" href={href}>
        <span className="hm-most-name">
          <span className={`hm-tag ${a.mine ? "hm-tag-mine" : ""}`}>
            {a.mine ? "Yours" : a.skill ? "Skill" : "Advice"}
          </span>
          <span className="hm-most-title">{name}</span>
        </span>
        <span className="hm-most-use">
          <span className="hm-most-bar" aria-hidden="true">
            <span style={{ width: `${(a.used / max) * 100}%` }} />
          </span>
          <span className="hm-most-n">
            <b className="hm-fig">{a.used.toLocaleString()}</b> {a.used === 1 ? "time" : "times"}
            {a.people != null && (
              <>
                {" · "}
                {a.people.toLocaleString()} {a.people === 1 ? "teammate" : "teammates"}
              </>
            )}
          </span>
        </span>
      </a>
    </li>
  );
}

/** A memory with nothing in it yet: how to put something in, and what to connect. */
function NewMemory({
  addToMemory,
  connect,
}: {
  addToMemory?: React.ReactNode;
  connect?: { sources?: string; agents?: string };
}) {
  return (
    <div className="hm-new">
      <EmptyState icon="database" title="Nothing in this memory yet">
        It fills from what you add, the sources you connect, and the agents that use it. Each turns
        into episodes, and the facts, entities and advice learned from them show up here.
      </EmptyState>
      <ol className="hm-steps">
        <li className="card card-pad">
          <h3>Add to memory</h3>
          <p className="muted">
            A document, a note or a decision: the memory keeps it as an episode and learns its
            facts.
          </p>
          {addToMemory ?? (
            <p className="muted">
              Agents add with the <span className="mono">remember_memory</span> tool, scripts with{" "}
              <span className="mono">POST /remember</span>.
            </p>
          )}
        </li>
        <li className="card card-pad">
          <h3>Connect a source</h3>
          <p className="muted">
            Slack, a CRM, meetings or a repository, read on a schedule as new episodes.
          </p>
          {connect?.sources ? (
            <a className="btn" href={connect.sources}>
              <Icon name="database" size={14} /> Connect a source
            </a>
          ) : (
            <p className="muted">Sources are connected where the memory is administered.</p>
          )}
        </li>
        <li className="card card-pad">
          <h3>Connect an agent</h3>
          <p className="muted">
            An agent with the memory's MCP tools searches it as it works, is given advice, and
            leaves what it learned behind.
          </p>
          {connect?.agents ? (
            <a className="btn" href={connect.agents}>
              <Icon name="tools" size={14} /> Connect an agent
            </a>
          ) : (
            <p className="muted">
              Point it at this memory's <span className="mono">/mcp</span> endpoint, or install the
              Claude Code plugin: <span className="mono">/plugin marketplace add A79-ai/ampup-memory</span>{" "}
              in Claude Code, or in the Claude app <b>Add</b> → <b>Add marketplace</b> with{" "}
              <span className="mono">https://github.com/A79-ai/ampup-memory</span>.
            </p>
          )}
        </li>
      </ol>
    </div>
  );
}
