import "./home.css";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { ApiError, browse, call } from "./api";
import { ago, when } from "./format";
import { appliedSaid, DreamSaid, dreamState } from "./review";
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
  /** What the memory read is called: the org's name, or its team's. */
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
    /** Sessions, runs and answers begun on each of the last 30 days (UTC day start, µs), oldest first. */
    by_day?: [number, number][];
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

/** How many times Home asks again for a part still worked out (an ask that failed included), before it leaves it
 * out. */
const ASK_AGAIN = 5;

/** The days the reuse panel counts back over: as Home's chart. */
const REUSE_DAYS = 30;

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
 * it answered, failed, or isn't made.
 */
function useGot<T>(key: string, on: boolean, load: () => Promise<T>): { data?: T; done: boolean } {
  const [got, setGot] = useState<Got<T> | null>(null);
  useEffect(() => {
    if (!on) return;
    let live = true;
    load().then(
      (data) => live && setGot({ key, data }),
      () => live && setGot({ key, failed: true }),
    );
    return () => {
      live = false;
    };
  }, [key, on]);
  const mine = got?.key === key ? got : null;
  return { data: mine?.data, done: !on || mine !== null };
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
  advice: { used: number; people: number; ratified: boolean; held?: boolean; mine?: boolean }[];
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
  // What reuse saved (the admins'): its own read, not a Home part, so a server without it only leaves the panel out.
  const reuseGot = useGot(key, admin, () => browse<Reuse>({ op: "reuse", days: REUSE_DAYS }, sel));
  const reuse = reuseGot.data;
  // What agents paid connectors to read: its own read, so a server without it only leaves the panel out.
  const paidGot = useGot(key, true, () =>
    browse<ConnectorAnswers>({ op: "connector_answers", days: REUSE_DAYS }, sel),
  );
  const paid = paidGot.data;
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
  // The dream's (an org admin's): its last pass, what waits, and what it applied this week, from one decision's read.
  const dreamGot = useGot(key, each && admin && can.review, () =>
    review.dream(sel, { status: "applied", since, limit: 1 }),
  );
  const dream = !(admin && can.review) ? undefined : one ? (one.dream ?? undefined) : dreamGot.data;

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
      waiting: advice.advice.filter((a) => !a.mine && a.used > 0 && !a.ratified && !a.held).length,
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

  const ask = can.agent ? { kind: "agent" as const } : { kind: "ask" as const, question: "" };
  const actions = (
    <div className="hm-actions" aria-label="Quick actions">
      {addToMemory}
      <Out to={connect?.sources} icon="database" label="Connect a source" />
      <a className="btn" href={href(ask)}>
        <Icon name="chat" size={14} /> Ask
      </a>
      <a className="btn hm-search" href={href({ kind: "search", query: "" })}>
        <Icon name="search" size={14} /> Search
      </a>
    </div>
  );

  const needs: (NeedRow | false | undefined)[] = [
    waiting !== undefined && {
      key: "held",
      href: href({ kind: "held" }),
      n: waiting,
      one: "thing an app asked to remember waits for your approval",
      many: "things apps asked to remember wait for your approval",
    },
    mine !== undefined && {
      key: "proposals",
      href: href({ kind: "review" }, { tab: "proposals", filter: "mine" }),
      n: mine,
      one: "proposal needs your review",
      many: "proposals need your review",
    },
    dream !== undefined && {
      key: "dream",
      // The whole org's, as Org review lists them.
      href: href({ kind: "review" }, { tab: "org" }),
      n: dream.counts.waiting,
      one: "dream decision waits for the org's review",
      many: "dream decisions wait for the org's review",
    },
    conflicts !== undefined && {
      key: "conflicts",
      href: href({ kind: "review" }, { tab: "conflicts", mine: "1" }),
      n: conflicts.total,
      one: "conflict on what you own",
      many: "conflicts on what you own",
    },
    admin &&
      !!served && {
        key: "advice",
        href: href({ kind: "advice" }),
        n: served.waiting,
        one: "piece of team advice served this week waits for ratifying",
        many: "pieces of team advice served this week wait for ratifying",
      },
  ];
  const banners = needs.filter((r): r is NeedRow => !!r && r.n > 0);

  // The last 30 days, a bar each: the facts learned (everyone who reads the memory) and, for the org's admins, the
  // sessions, runs and answers begun. From a server before the month was counted, none.
  const days = useMemo(() => {
    const facts = one?.month?.facts;
    if (!facts?.length) return null;
    const asks = new Map((admin ? (one?.activity?.by_day ?? []) : []).map(([d, n]) => [d, n]));
    return facts.map(([day, n]) => ({ day, facts: n, asks: asks.get(day) ?? 0 }));
  }, [one, admin]);
  const withAsks = admin && !!one?.activity?.by_day;

  // The memory's totals, one figure each: the folders a reader fills first (notes are left out: Advice is
  // what the reader acts on). Each opens the page that lists it: entities on Facts, advice on Advice (its lessons,
  // where the transport reads them), and episodes on the host's Sources, as no memory page lists them (without
  // one, the figure is no link).
  const totals: { name: "sources" | "entities" | "advice"; label: string; to?: string }[] = [
    { name: "sources", label: "Episodes", to: connect?.sources },
    { name: "entities", label: "Entities", to: href({ kind: "facts" }) },
    {
      name: "advice",
      label: "Advice",
      to: href(can.lessons ? { kind: "learned" } : { kind: "advice" }),
    },
  ];

  return (
    <div className="hm">
      <header className="hm-head">
        <div>
          <h1 className="hm-title">{scope}</h1>
          <p className="subtitle">
            What your memory holds, and its last 30 days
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
        </div>
        {!empty && actions}
      </header>

      {why && !kept && (
        <ErrorState title="Couldn't read this memory's numbers" message={why} onRetry={retry} />
      )}

      {/* Only what waits on the reader, one full-width banner each; nothing at all when nothing does. */}
      {banners.length > 0 && (
        <ul className="hm-banners" aria-label="Needs you">
          {banners.map((r) => (
            <Need key={r.key} row={r} />
          ))}
        </ul>
      )}
      {dream && <DreamSummary list={dream} href={href} />}

      {why && !kept ? null : empty ? (
        <NewMemory addToMemory={addToMemory} connect={connect} />
      ) : (
        <>
          <div className="hm-stats">
            {totals.map(({ name, label, to }) =>
              // Counting: no counts yet, or (episodes and entities, counted in the background) not this one yet. A
              // folder the memory doesn't have counts 0.
              counts && !((name === "sources" || name === "entities") && counts[name] == null) ? (
                <Stat
                  key={name}
                  href={to}
                  label={label}
                  n={count(name)}
                  note="in memory"
                />
              ) : (
                <StatSkeleton key={name} />
              ),
            )}
          </div>

          {admin && reuse && (reuse.asked.reread_usd ?? 0) >= SHOWN_FROM_USD && <Saved r={reuse} />}
          {paid && paid.connectors.length > 0 && (
            <ConnectorsPaid
              p={paid}
              sources={recent.map((r) => r.c.name)}
              connectAt={connect?.sources}
            />
          )}

          <div className="hm-panels">
            <section className="hm-panel" aria-labelledby="hm-month">
              <h2 className="hm-panel-h" id="hm-month">
                Last 30 days
                {days && (
                  <span className="hm-legend">
                    <span className="hm-key hm-key-facts" /> New facts
                    {withAsks && (
                      <>
                        <span className="hm-key hm-key-asks" /> Sessions
                      </>
                    )}
                  </span>
                )}
              </h2>
              {days ? (
                <DailyChart days={days} asks={withAsks} />
              ) : done("week", factsGot) ? (
                <p className="hm-quiet-line">Nothing to chart yet</p>
              ) : (
                <div className="sk hm-chart-sk" aria-hidden="true" />
              )}
            </section>

            <section className="hm-panel" aria-labelledby="hm-sources">
              <h2 className="hm-panel-h" id="hm-sources">
                Sources
                {connect?.sources && (
                  <a className="hm-all" href={connect.sources}>
                    View all <Icon name="chevron" size={12} />
                  </a>
                )}
              </h2>
              {recent.length > 0 ? (
                <ul className="hm-sources" aria-label="Sources">
                  {recent.slice(0, 6).map(({ c, at }) => (
                    <SourceRow key={c.name} c={c} at={at} since={since} to={connect?.sources} />
                  ))}
                </ul>
              ) : done("week", sourcesGot) ? (
                <p className="hm-quiet-line">No sources yet</p>
              ) : (
                <div className="hm-sources" aria-hidden="true">
                  {[0, 1, 2, 3].map((i) => (
                    <span key={i} className="sk hm-source-sk" />
                  ))}
                </div>
              )}
            </section>
          </div>
        </>
      )}
    </div>
  );
}

/** Where a figure will be, while its read is out: its shape, shimmering. */
function StatSkeleton() {
  return (
    <div className="hm-stat hm-stat-sk" aria-hidden="true">
      <span className="sk sk-label" />
      <span className="sk sk-n" />
    </div>
  );
}

/** A link out of Studio, to the host's page; nothing where the host gives none. */
function Out({ to, icon, label }: { to?: string; icon: string; label: string }) {
  if (!to) return null;
  return (
    <a className="btn" href={to}>
      <Icon name={icon} size={14} /> {label}
    </a>
  );
}

interface NeedRow {
  key: string;
  href: string;
  n: number;
  one: string;
  many: string;
}

/** One thing waiting on the reader, as a full-width banner into where it waits. */
function Need({ row: { href, n, one, many } }: { row: NeedRow }) {
  return (
    <li className="hm-banner">
      <a href={href}>
        <Icon name="alert" size={14} />
        <span>
          <span className="hm-fig">{n.toLocaleString()}</span> {n === 1 ? one : many}
        </span>
        <span className="hm-banner-go">
          Review <Icon name="chevron" size={12} />
        </span>
      </a>
    </li>
  );
}

/**
 * The dream, for its builders (an org admin): when it last ran and what it did, as Review's banner says it, and what
 * it did on its own, this week and in all, a link into Review's Done automatically. What waits on them is a row of
 * Needs you. Nothing for a memory it hasn't touched.
 */
function DreamSummary({ list, href }: { list: DreamList; href: HrefOf }) {
  const st = dreamState(list);
  if (st.ran === null && !list.counts.waiting && !list.counts.applied && !list.counts.history) return null;
  // A server before it counts the week answers the filtered read's total, which is the week's.
  const shown = st.week === undefined && list.total !== undefined ? { ...st, week: list.total } : st;
  return (
    <div className="hm-dream" role="status">
      <Icon name="moon" size={14} />
      <span className="hm-dream-text">
        <DreamSaid st={st} whenClass="hm-dream-when" />
      </span>
      {shown.applied > 0 && (
        <a className="link hm-dream-done" href={href({ kind: "review" }, { tab: "done" })}>
          Done automatically: {appliedSaid(shown)}
          <Icon name="chevron" size={12} />
        </a>
      )}
    </div>
  );
}

/** Dollars as Home shows them: to the cent, or to two significant digits under one. */
function usd(n: number): string {
  const a = Math.abs(n);
  const sign = n < 0 ? "\u2212" : "";
  // Under a cent (a new memory's first days): its first two digits that aren't zero, not a rounded $0.00.
  const digits = a > 0 && a < 0.01 ? Math.min(6, 1 - Math.floor(Math.log10(a))) : 2;
  return `${sign}$${a.toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: digits })}`;
}

/** Below this the figure is too small to mean much, so the panel stays off the page until reuse has saved it. */
const SHOWN_FROM_USD = 1;

/**
 * What reuse saved in the window: the episodes agents didn't read again because memory served them facts, at a
 * reading model's input list price. An estimate, said so beside it; a hook's recall apart.
 */
function Saved({ r }: { r: Reuse }) {
  const a = r.asked;
  return (
    <section className="hm-panel hm-saved" aria-labelledby="hm-saved">
      <h2 className="hm-panel-h" id="hm-saved">
        Saved by reuse
        <span className="hm-when">last {r.days} days</span>
      </h2>
      <div className="hm-saved-fig">
        <span className="hm-stat-label hm-label-tip">
          Re-reading avoided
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
              Each episode a served fact came from, counted once per person a day, at {r.read_as}&rsquo;s list
              price. An estimate, not a comparison with sessions without memory.
            </p>
            {a.unsized_uses > 0 && (
              <p>
                {a.unsized_uses.toLocaleString()} unsized {a.unsized_uses === 1 ? "read" : "reads"} left out.
              </p>
            )}
            {r.recall.reads > 0 && (
              <p>Hooks also recalled {r.recall.facts_served.toLocaleString()} facts unasked; not counted.</p>
            )}
          </InfoTip>
        </span>
        <span className="hm-n">{usd(a.reread_usd ?? 0)}</span>
      </div>
    </section>
  );
}

/**
 * An info button that opens a small card of detail (the toggletip pattern): hover or focus shows it, a click pins
 * it, Escape or a click elsewhere closes it. Its content is announced when it opens.
 */
function InfoTip({ label, children }: { label: string; children: React.ReactNode }) {
  const [hover, setHover] = useState(false);
  const [pinned, setPinned] = useState(false);
  const [at, setAt] = useState<React.CSSProperties>({});
  const ref = useRef<HTMLSpanElement>(null);
  const open = hover || pinned;
  // Fixed to the viewport, so a scrolling panel never clips it: under the button, or above it when there's no room.
  useLayoutEffect(() => {
    if (!open || !ref.current) return;
    const b = ref.current.getBoundingClientRect();
    const left = Math.max(8, Math.min(b.left - 8, window.innerWidth - 308));
    setAt(
      window.innerHeight - b.bottom > 260
        ? { position: "fixed", left, top: b.bottom + 8 }
        : { position: "fixed", left, bottom: window.innerHeight - b.top + 8 },
    );
  }, [open]);
  useEffect(() => {
    if (!open) return;
    const away = (e: Event) => {
      if (ref.current && !ref.current.contains(e.target as Node)) {
        setPinned(false);
        setHover(false);
      }
    };
    const esc = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setPinned(false);
        setHover(false);
      }
    };
    const close = () => {
      setPinned(false);
      setHover(false);
    };
    document.addEventListener("pointerdown", away);
    document.addEventListener("keydown", esc);
    window.addEventListener("scroll", close, true);
    window.addEventListener("resize", close);
    return () => {
      document.removeEventListener("pointerdown", away);
      document.removeEventListener("keydown", esc);
      window.removeEventListener("scroll", close, true);
      window.removeEventListener("resize", close);
    };
  }, [open]);
  return (
    <span
      className="hm-info"
      ref={ref}
      onMouseEnter={() => setHover(true)}
      onMouseLeave={() => setHover(false)}
    >
      <button
        type="button"
        className="hm-info-btn"
        aria-label={label}
        aria-expanded={open}
        onClick={() => setPinned((p) => !p)}
        onFocus={() => setHover(true)}
        onBlur={() => setHover(false)}
      >
        <Icon name="info" size={14} />
      </button>
      <span role="status" className="hm-info-live">
        {open && (
          <span className="hm-pop" style={at}>
            {children}
          </span>
        )}
      </span>
    </span>
  );
}

/** Tokens as Home shows a large count: 3.1M, 48k, 900. */
function tokens(n: number): string {
  if (n >= 1e6) return `${(n / 1e6).toFixed(n >= 1e7 ? 0 : 1)}M`;
  if (n >= 1e3) return `${Math.round(n / 1e3)}k`;
  return n.toLocaleString();
}

/** A connector's name and a source's, as the two are matched: letters and digits only, lower case. */
const plain = (s: string) => s.toLowerCase().replace(/[^a-z0-9]/g, "");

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

/** A figure, opening the page that lists what it counts; with nowhere to open, just the figure. */
function Stat({ href, label, n, note }: { href?: string; label: string; n: number; note?: string }) {
  const parts = (
    <>
      <span className="hm-stat-label">{label}</span>
      <span className="hm-n">{n.toLocaleString()}</span>
      {note && <span className="hm-note">{note}</span>}
    </>
  );
  return href ? (
    <a className="hm-stat" href={href}>
      {parts}
    </a>
  ) : (
    <div className="hm-stat">{parts}</div>
  );
}

/**
 * A bar a day, oldest on the left: the day's new facts stacked on its sessions (`asks`, the admins'), sized against
 * the busiest day. Hovering a bar (or focusing it) shows a card with its date and each count.
 */
function DailyChart({
  days,
  asks,
}: {
  days: { day: number; facts: number; asks: number }[];
  asks: boolean;
}) {
  const [on, setOn] = useState<number | null>(null);
  const max = Math.max(1, ...days.map((d) => d.facts + (asks ? d.asks : 0)));
  const date = (us: number) =>
    new Date(us / 1000).toLocaleDateString(undefined, {
      month: "short",
      day: "numeric",
      timeZone: "UTC",
    });
  const height = (d: { facts: number; asks: number }) =>
    ((d.facts + (asks ? d.asks : 0)) / max) * 100;
  const picked = on === null ? null : days[on];
  return (
    <figure className="hm-chart">
      <div
        className="hm-cols"
        role="group"
        aria-label="New facts and sessions, a bar for each of the last 30 days"
        onMouseLeave={() => setOn(null)}
      >
        {days.map((d, i) => (
          <div
            key={d.day}
            className={`hm-col ${on === i ? "on" : ""}`}
            tabIndex={0}
            aria-label={`${date(d.day)}: ${d.facts} new facts${asks ? `, ${d.asks} sessions` : ""}`}
            onMouseEnter={() => setOn(i)}
            onFocus={() => setOn(i)}
            onBlur={() => setOn(null)}
          >
            <div className="hm-stack" style={{ height: `${height(d)}%` }}>
              {d.facts > 0 && <span className="hm-seg hm-seg-facts" style={{ flexGrow: d.facts }} />}
              {asks && d.asks > 0 && <span className="hm-seg hm-seg-asks" style={{ flexGrow: d.asks }} />}
            </div>
          </div>
        ))}
        {picked && on !== null && (
          // Above a short bar, kept inside the chart at either end; beside a tall one, at the chart's top (on its
          // right, or its left in the chart's right half), so it never leaves the panel or covers the bar.
          <div
            className="hm-tip"
            role="tooltip"
            style={
              height(picked) > 45
                ? on < days.length / 2
                  ? { top: 0, left: `calc(${((on + 1) / days.length) * 100}% + 8px)` }
                  : { top: 0, right: `calc(${((days.length - on) / days.length) * 100}% + 8px)` }
                : {
                    left: `${((on + 0.5) / days.length) * 100}%`,
                    bottom: `calc(${height(picked)}% + 14px)`,
                    transform: `translateX(${on < 3 ? "-12%" : on > days.length - 4 ? "-88%" : "-50%"})`,
                  }
            }
          >
            <div className="hm-tip-date">{date(picked.day)}</div>
            {asks && (
              <div className="hm-tip-row">
                <span className="hm-key hm-key-asks" /> Sessions
                <b>{picked.asks.toLocaleString()}</b>
              </div>
            )}
            <div className="hm-tip-row">
              <span className="hm-key hm-key-facts" /> New facts
              <b>{picked.facts.toLocaleString()}</b>
            </div>
          </div>
        )}
      </div>
      <figcaption className="hm-axis">
        <span>30 days ago</span>
        <span>Today</span>
      </figcaption>
    </figure>
  );
}

/** A source on Home's list: its episodes and when it last wrote, opening the host's Sources where there is one. */
function SourceRow({ c, at, since, to }: { c: Child; at: number; since: number; to?: string }) {
  const fresh = at >= since;
  const parts = (
    <>
      <span className={`hm-dot ${fresh ? "hm-dot-on" : ""}`} aria-hidden="true" />
      <span className="hm-source-name mono">{c.name}</span>
      <span className="hm-when">{at ? ago(at) : ""}</span>
      <span className="hm-fig">{(c.count ?? 1).toLocaleString()}</span>
    </>
  );
  const title = at ? when(at) : undefined;
  return (
    <li>
      {to ? (
        <a className="hm-source" href={to} title={title}>
          {parts}
        </a>
      ) : (
        <span className="hm-source" title={title}>
          {parts}
        </span>
      )}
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
