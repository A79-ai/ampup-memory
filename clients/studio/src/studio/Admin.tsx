import "./studio.css";
import { Fragment, useCallback, useEffect, useState } from "react";
import { ApiError, errorText, transport, type AreaOwner, type AreaOwnerKind } from "../transport";
import { call, changed } from "../memory/api";
import { day, when } from "../memory/format";
import { useChoice, useOption } from "../memory/hashOptions";
import { EPISODE_TYPES } from "../memory/inspector";
import { useOrgLabel } from "../memory/orgLabel";
import { review, type Owner as EntityOwner } from "../memory/review-api";
import type { Selection } from "../memory/types";
import type { Lookup } from "./lookups";

// Studio's admin panes on the org's memory (the transport's `admin`, memstore's /admin): Not answered (the entries
// of people's activity that went without an answer) and Owners (who answers for each area). memstore withholds the
// words of anything the admin can't read, and refuses the activity while the org's `activity` setting is off.

export function admin<T>(sel: Selection, body: Record<string, unknown>): Promise<T> {
  // The team read, never the branch.
  const team = body.op !== "set_activity" ? sel.team : undefined;
  return call<T>({ org: sel.org, team }, "admin", body);
}

/** One read, refreshed when its key changes; none while `body` is null. */
function useAdmin<T>(sel: Selection, body: Record<string, unknown> | null) {
  const key = JSON.stringify([sel.org, sel.team, body]);
  const [got, setGot] = useState<{ key: string; data?: T; error?: unknown } | null>(null);
  const [n, setN] = useState(0);
  useEffect(() => {
    if (!body) return;
    let live = true;
    admin<T>(sel, body).then(
      (data) => live && setGot({ key, data }),
      (error: unknown) => live && setGot({ key, error }),
    );
    return () => {
      live = false;
    };
  }, [key, n]);
  const reload = useCallback(() => setN((x) => x + 1), []);
  const cur = got?.key === key ? got : null;
  return { data: cur?.data, error: cur?.error, loading: !cur, reload };
}

function Sheet({
  title,
  facts,
  children,
  tools,
}: {
  title: string;
  facts?: [string, React.ReactNode][];
  children: React.ReactNode;
  tools?: React.ReactNode;
}) {
  return (
    <div className="studio st-admin">
      <header className="st-banner">
        <div className="st-banner-who">
          <h1>{title}</h1>
        </div>
        {facts && (
          <dl className="st-banner-facts">
            {facts.map(([k, v]) => (
              <div key={k}>
                <dt>{k}</dt>
                <dd className="st-fig">{typeof v === "number" ? fig(v) : v}</dd>
              </div>
            ))}
          </dl>
        )}
        {tools}
      </header>
      {children}
    </div>
  );
}

function Failed({ error, onRetry }: { error: unknown; onRetry: () => void }) {
  return (
    <p className="st-error" role="alert">
      {errorText(error)}{" "}
      <button className="st-btn" onClick={onRetry}>
        Try again
      </button>
    </p>
  );
}

const ago = (us: number | null | undefined) => (us ? when(us) : "—");

/** A count with its thousands marked: 1,628, not 1628. */
const fig = (n: number) => n.toLocaleString();

/**
 * A question as a person reads it. A harness wraps some prompts in a tag of its own at the start
 * (`<scheduled-task name="triage" file="…">…</scheduled-task>`, `<command-name>/review</command-name>`): a wrapping
 * tag naming something is said in words ("Scheduled task “triage”: …"), and a harness's tags elsewhere (hyphenated:
 * `<command-name>`) dropped, what they hold kept. Any other tag is the person's own words (`Promise<string>`).
 */
export function plainQuestion(q: string): string {
  let rest = q.trim();
  const said: string[] = [];
  for (;;) {
    // A harness's tag: hyphenated (`scheduled-task`), or naming something (`name="…"`).
    const m = /^<([a-z]+(?:[-_][a-z]+)+|[a-z]+(?=\s[^>]*\bname="))(\s[^>]*)?>/i.exec(rest);
    if (!m) break;
    const [open, tag = "", attrs = ""] = m;
    const name = /\bname="([^"]*)"/.exec(attrs)?.[1];
    if (name) {
      const what = tag.replace(/[-_]+/g, " ");
      said.push(`${what.charAt(0).toUpperCase()}${what.slice(1)} “${name}”`);
    }
    rest = rest.slice(open.length).replace(`</${tag}>`, " ").trim();
  }
  rest = rest
    .replace(/<\/?[a-z]+(?:[-_][a-z]+)+(\s[^>]*)?>/gi, " ")
    .replace(/\s+/g, " ")
    .trim();
  return [said.join(", "), rest].filter(Boolean).join(": ");
}

/** An entry's question for its row: in words, or, for a session that kept none, its goal or that none was kept. */
function QuestionText({ e }: { e: Entry }) {
  const q = e.question ? plainQuestion(e.question) : "";
  if (q) return <>{q}</>;
  if (e.goal) return <>{plainQuestion(e.goal)}</>;
  return <span className="st-quiet">No question was kept</span>;
}

/* ---------- Owners ---------- */

type OwnerKind = AreaOwnerKind;
type Owner = AreaOwner;
const KIND_LABEL: Record<OwnerKind, string> = {
  episode_type: "Episode type",
  category: "Advice category",
  entity_type: "Entity type",
};

/**
 * The org's area owners, where the host keeps them (`Transport.owners`), and a change to them. `kept` is false
 * where it keeps none: there are none to show or set.
 */
function useOwners(org: string) {
  const store = transport().owners;
  const [owners, setOwners] = useState<Owner[] | null>(store ? null : []);
  useEffect(() => {
    if (!store) return;
    let live = true;
    store.list(org).then(
      (r) => live && setOwners(r),
      () => live && setOwners([]),
    );
    return () => {
      live = false;
    };
  }, [org, store]);
  const change = async (kind: OwnerKind, area: string, owner: string | null) => {
    if (!store) return;
    setOwners(await store.set(org, kind, area, owner).finally(changed));
  };
  return { owners, change, kept: Boolean(store) };
}

export function Owners({ sel }: { sel: Selection }) {
  const { owners, change, kept } = useOwners(sel.org);
  const [kind, setKind] = useState<OwnerKind>("category");
  const [area, setArea] = useState("");
  const [owner, setOwner] = useState("");
  const [said, setSaid] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  // What memstore already names, to pick from: its advice categories and the schema's types.
  // Only the categories' names: the whole trail reads every session. A server before `categories_only` sends the
  // trail, whose notes name them.
  const trail = useAdmin<{ categories?: string[]; notes?: { category: string }[] }>(sel, {
    op: "advice_trail",
    categories_only: true,
  });
  const categories = [
    ...new Set(trail.data?.categories ?? (trail.data?.notes ?? []).map((n) => n.category)),
  ].sort();
  const suggestions =
    kind === "episode_type" ? EPISODE_TYPES.map(([k]) => k) : kind === "category" ? categories : [];

  const act = async (k: OwnerKind, a: string, o: string | null) => {
    setBusy(true);
    setSaid(null);
    try {
      await change(k, a, o);
      if (o) {
        setArea("");
        setOwner("");
      }
    } catch (e) {
      setSaid(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  // A host that keeps no area owners (the local server): the entities' owners, which the memory keeps itself.
  if (!kept) {
    return (
      <Sheet title="Owners">
        <EntityOwners sel={sel} />
      </Sheet>
    );
  }

  return (
    <Sheet title="Owners" facts={owners ? [["Owned areas", owners.length]] : undefined}>
      <p className="st-lede st-quiet">
        An area's owner decides for an area of the memory: the conflicts on a branch that diverged
        from main, and the advice learned in it. Studio names them beside both. An entity's owner
        approves each change to it before it reaches main: those are below.
      </p>
      <form
        className="st-owner-form"
        onSubmit={(e) => {
          e.preventDefault();
          if (area.trim() && owner.trim()) void act(kind, area.trim(), owner.trim());
        }}
      >
        <label>
          <span>Area</span>
          <select value={kind} onChange={(e) => setKind(e.target.value as OwnerKind)}>
            {(Object.keys(KIND_LABEL) as OwnerKind[]).map((k) => (
              <option key={k} value={k}>
                {KIND_LABEL[k]}
              </option>
            ))}
          </select>
        </label>
        <label>
          <span>Name</span>
          <input
            list="st-owner-areas"
            value={area}
            required
            maxLength={128}
            placeholder={
              kind === "episode_type" ? "sales_call" : kind === "category" ? "dev-ops" : "deal"
            }
            onChange={(e) => setArea(e.target.value)}
          />
          <datalist id="st-owner-areas">
            {suggestions.map((s) => (
              <option key={s} value={s} />
            ))}
          </datalist>
        </label>
        <label>
          <span>Owner</span>
          <input
            type="email"
            value={owner}
            required
            placeholder="dana@acme.com"
            onChange={(e) => setOwner(e.target.value)}
          />
        </label>
        <button className="st-btn st-btn-strong" disabled={busy}>
          Set owner
        </button>
      </form>
      {said && (
        <p className="st-error" role="alert">
          {said}
        </p>
      )}
      {owners === null ? (
        <p className="st-quiet st-pad">Reading owners…</p>
      ) : owners.length === 0 ? (
        <p className="st-quiet st-pad">No area has an owner yet.</p>
      ) : (
        <div className="st-table-wrap st-pad-x">
          <table className="st-table">
            <thead>
              <tr>
                <th scope="col">Area</th>
                <th scope="col">Kind</th>
                <th scope="col">Owner</th>
                <th scope="col">Set by</th>
                <th scope="col" className="st-act">
                  <span className="st-sr">Actions</span>
                </th>
              </tr>
            </thead>
            <tbody>
              {owners.map((o) => (
                <tr key={`${o.kind}/${o.area}`}>
                  <td className="mono">{o.area}</td>
                  <td>{KIND_LABEL[o.kind]}</td>
                  <td>{o.owner}</td>
                  <td className="st-quiet">
                    {o.setBy}, {day(Date.parse(o.setAt) * 1000)}
                  </td>
                  <td className="st-act">
                    <button
                      className="st-btn"
                      disabled={busy}
                      aria-label={`Remove ${o.owner} as owner of ${o.area}`}
                      onClick={() => void act(o.kind, o.area, null)}
                    >
                      Remove
                    </button>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      <EntityOwners sel={sel} />
    </Sheet>
  );
}

/** The entities that have an owner, as Review's rail lists them: assigned, handed on and removed there. */
function EntityOwners({ sel }: { sel: Selection }) {
  const [owners, setOwners] = useState<EntityOwner[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const { org, team } = sel;
  useEffect(() => {
    let live = true;
    review.owners({ org, team } as Selection).then(
      (o) => live && setOwners([...o].sort((a, b) => a.entity.localeCompare(b.entity))),
      (e: unknown) => live && setError(errorText(e)),
    );
    return () => {
      live = false;
    };
  }, [org, team]);
  return (
    <section className="st-subsection" aria-labelledby="st-owned-entities">
      <h2 className="st-subhead" id="st-owned-entities">
        Owned entities {owners && <span className="st-quiet st-num">{owners.length}</span>}
      </h2>
      <p className="st-lede st-quiet">
        A change to an owned entity waits in Review until its owner approves it. Owners are
        assigned, handed on and removed in <a href="#/review">Review</a> and on each entity&rsquo;s
        page.
      </p>
      {error ? (
        <p className="st-error st-pad">{error}</p>
      ) : owners === null ? (
        <p className="st-quiet st-pad">Reading owners…</p>
      ) : owners.length === 0 ? (
        <p className="st-quiet st-pad">No entity has an owner yet.</p>
      ) : (
        <div className="st-table-wrap st-pad-x">
          <table className="st-table">
            <thead>
              <tr>
                <th scope="col">Entity</th>
                <th scope="col">Owner</th>
                <th scope="col">Since</th>
              </tr>
            </thead>
            <tbody>
              {owners.map((o) => {
                const i = o.entity.indexOf(":");
                const href = `#/entity/entities/${encodeURIComponent(o.entity.slice(0, i))}/${encodeURIComponent(o.entity.slice(i + 1))}`;
                return (
                  <tr key={o.entity}>
                    <td className="mono">
                      <a href={href}>{o.entity}</a>
                    </td>
                    <td>{o.user}</td>
                    <td className="st-quiet">
                      {o.since ? day(o.since) : "—"}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}
    </section>
  );
}

/* ---------- People ---------- */

export interface Person {
  user: string;
  sessions: number;
  runs: number;
  answers: number;
  helpful: number;
  not_helpful: number;
  facts: number;
  episodes: number;
  advice: number;
  last_active: number;
}
export interface Entry {
  id: string;
  kind: "session" | "run" | "answer";
  user: string;
  asked_at: number;
  updated_at: number;
  cited: number | string[];
  episodes: string[];
  episodes_hidden: number;
  withheld?: boolean;
  /** A session or run that kept a transcript (`/admin {op: "conversation"}` reads it). */
  transcript?: boolean;
  question?: string;
  /** A light entry's (read with `light: true`): its question and goal are their start, and its answer is left out. */
  light?: boolean;
  question_cut?: boolean;
  goal_cut?: boolean;
  has_answer?: boolean;
  answer?: string;
  answer_cut?: boolean;
  goal?: string;
  rating?: string;
  reward?: number;
  reward_reason?: string;
  /** How it went, settled by people alone (a server before it sent none). */
  outcome?: "went_well" | "went_wrong" | "none";
  /** A light entry's topic, for a session that has one: its kind of task and situation (none for a kind alone). */
  topic?: { key: string; category: string; situation: string };
  session?: {
    harness?: string;
    arm?: string;
    served?: string[];
    withheld?: string[];
    ended_at?: number | null;
    /** The harness's own session id, shared by every session of one conversation. */
    thread?: string | null;
    verdicts?: { notes?: Record<string, { helped?: boolean | null }> } | null;
    /** What each advice lookup in it came to (absent from sessions kept before lookups were). */
    lookups?: Lookup[];
  };
  /** Why it wasn't answered well (a `gaps_only` read's). */
  why?: "unhelpful" | "went_wrong" | "no_facts";
  /** Its place in its conversation, one of several parts, over the whole window (a light read's, `parts`). */
  part?: Part;
}
/** An entry's place in its conversation: its part, how many, and (for a later part) the conversation's start. */
interface Part {
  k: number;
  n: number;
  task?: string;
}
export interface Activity {
  people: Person[];
  entries: Entry[];
  more: boolean;
  /** Where the next page starts (`after`); null on the last (an engine that pages the activity says it). */
  next?: string | null;
  /** The entries carry their `part`, worked out over the window (an engine that does says it). */
  parts?: boolean;
  /** Only the entries not answered well were listed (an engine that can echoes it). */
  gaps_only?: boolean;
  /** The entries in the window not answered well, all of them, by why (absent from older engines). */
  gaps?: { unhelpful: number; went_wrong: number; no_facts: number };
}

const WINDOWS = [7, 30, 90] as const;
/** Most entries one activity read lists (the server's cap): Not answered's read where the engine can't list only
 * the gaps. */
const READ_AT_MOST = 500;
/** Entries a page of Traces or Not answered lists at a time; "Show more" reads the next. */
const PAGE = 40;

/** A session a harness opened before anything was asked, with nothing kept yet: the start hook opens one as the
 * harness starts, and its first prompt names it. Most end empty, out of the activity; until then they'd show as rows
 * with no question and nothing to open. */
const unasked = (e: Entry) =>
  e.kind === "session" && !e.withheld && !e.question?.trim() && !e.transcript;


/**
 * An opened row's entry: read whole (`activity` with its `id`) where the list sent it light, without what an opened
 * row shows (its answer, the reward's reason, its advice lookups); else as listed.
 */
function useWhole(sel: Selection, e: Entry): { e?: Entry; error?: unknown; reload: () => void } {
  const got = useAdmin<{ entries: Entry[] }>(sel, e.light ? { op: "activity", id: e.id } : null);
  if (!e.light) return { e, reload: got.reload };
  return { e: got.data?.entries.find((x) => x.id === e.id), error: got.error, reload: got.reload };
}

/** The entries worth a row: all but the [unasked] sessions. */
export const asked = (entries: Entry[]) => entries.filter((e) => !unasked(e));

/** Where each entry stands in its conversation, among the entries read: its part and the conversation's first
 * question, for a session that is one of several (a harness ends one at a compaction or when idle, and opens the
 * next for the same conversation). */
function threads(entries: Entry[]): Map<string, Part> {
  const by = new Map<string, Entry[]>();
  for (const e of entries) {
    const t = e.session?.thread;
    if (t) by.set(t, [...(by.get(t) ?? []), e]);
  }
  const out = new Map<string, Part>();
  for (const parts of by.values()) {
    if (parts.length < 2) continue;
    parts.sort((a, b) => a.asked_at - b.asked_at);
    const task = parts.find((p) => p.goal || p.question);
    parts.forEach((p, i) =>
      out.set(p.id, { k: i + 1, n: parts.length, task: task?.goal ?? task?.question ?? "" }),
    );
  }
  return out;
}

/** Where each entry stands in its conversation: as the engine worked it out over the window where it says so
 * (`parts`), else among the entries read. */
function partsOf(data: Activity | undefined, entries: Entry[]): Map<string, Part> {
  if (!data?.parts) return threads(entries);
  return new Map(entries.flatMap((e) => (e.part ? [[e.id, e.part] as [string, Part]] : [])));
}

/**
 * An activity list read a page at a time: the first page as `body` asks, then each next one on demand (`after` the
 * last page's `next`), appended. An entry already listed (a live session that moved up while paging) is kept once.
 */
export function usePages(sel: Selection, body: Record<string, unknown> | null) {
  const first = useAdmin<Activity>(sel, body);
  const [more, setMore] = useState<{
    base: Activity;
    entries: Entry[];
    next: string | null;
    busy: boolean;
    error?: unknown;
  } | null>(null);
  const base = first.data;
  const cur = base && more?.base === base ? more : null;
  const next = cur ? cur.next : (base?.next ?? null);
  const entries = (() => {
    const all = [...(base?.entries ?? []), ...(cur?.entries ?? [])];
    const seen = new Set<string>();
    return all.filter((e) => !seen.has(e.id) && (seen.add(e.id), true));
  })();
  const loadMore = () => {
    if (!base || !body || !next || cur?.busy) return;
    setMore({ base, entries: cur?.entries ?? [], next, busy: true });
    admin<Activity>(sel, { ...body, after: next }).then(
      (page) =>
        setMore((m) =>
          m?.base === base
            ? { base, entries: [...m.entries, ...page.entries], next: page.next ?? null, busy: false }
            : m,
        ),
      (error: unknown) =>
        setMore((m) => (m?.base === base ? { ...m, busy: false, error } : m)),
    );
  };
  return { ...first, entries, next, loadMore, busy: !!cur?.busy, moreError: cur?.error };
}

/** "Show more", under a paged list: how many are left where that is known. */
function ShowMore({
  pages,
  left,
}: {
  pages: { next: string | null; loadMore: () => void; busy: boolean; moreError?: unknown };
  left?: number;
}) {
  if (!pages.next) return null;
  return (
    <p className="st-pad">
      {!!pages.moreError && (
        <span className="st-out" role="alert">
          {errorText(pages.moreError)}{" "}
        </span>
      )}
      <button className="st-btn" disabled={pages.busy} onClick={pages.loadMore}>
        {pages.busy ? "Reading more…" : left ? `Show more (${fig(left)} left)` : "Show more"}
      </button>
    </p>
  );
}

/** The entry a link opens (`open`) that isn't among the rows read yet: read whole, above the list. */
function Linked({
  sel,
  id,
  children,
}: {
  sel: Selection;
  id: string;
  children: (e: Entry) => React.ReactNode;
}) {
  const got = useAdmin<{ entries: Entry[] }>(sel, { op: "activity", id });
  const e = got.data?.entries.find((x) => x.id === id);
  return (
    <div className="st-detail st-pad-x">
      {got.error ? (
        <Failed error={got.error} onRetry={got.reload} />
      ) : !e ? (
        <p className="st-quiet">{got.loading ? "Reading it…" : "This link's entry isn't in the answer log."}</p>
      ) : (
        <>
          <p>
            <b>
              <QuestionText e={e} />
            </b>{" "}
            <span className="st-quiet">
              {e.user} · {ago(e.updated_at || e.asked_at)}
            </span>
          </p>
          {children(e)}
        </>
      )}
    </div>
  );
}

/** An entry's place in its conversation, under its question. */
function PartOf({ part }: { part?: Part }) {
  if (!part) return null;
  const task = plainQuestion(part.task ?? "");
  return (
    <div className="st-small st-quiet">
      Part {part.k} of {part.n} of one conversation
      {part.k > 1 && task ? `: ${task.slice(0, 120)}${task.length > 120 ? "…" : ""}` : ""}
    </div>
  );
}

/* ---------- Not answered ---------- */

/**
 * Why an entry counts as not answered: rated unhelpful, or answered without a fact from the memory
 * (unless the asker rated it helpful).
 */
function gapOf(e: Entry): "unhelpful" | "went wrong" | "no facts" | null {
  if (e.rating === "not_helpful") return "unhelpful";
  // A session or run whose outcome was scored below zero: it went wrong for its asker.
  if (e.reward != null && e.reward < 0) return "went wrong";
  if (e.rating === "helpful") return null;
  const cited = Array.isArray(e.cited) ? e.cited.length : e.cited;
  return e.kind === "answer" && cited === 0 && e.episodes.length === 0 && !e.episodes_hidden
    ? "no facts"
    : null;
}

export function NotAnswered({
  sel,
  onUser,
  onEpisode,
  onTrace,
}: {
  sel: Selection;
  onUser: (u: string) => void;
  onEpisode: (id: string) => void;
  onTrace: (id: string) => void;
}) {
  const orgName = useOrgLabel(sel.org);
  const [days, setDays] = useChoice("days", WINDOWS, 30);
  // Only the gaps, a page at a time, each entry as its row shows it: an opened row reads the rest.
  const pages = usePages(sel, {
    op: "activity",
    sinceDays: days,
    limit: PAGE,
    light: true,
    gaps_only: true,
  });
  // An engine that can't list only the gaps (it doesn't echo `gaps_only`): its newest entries, the gaps among them.
  const fallback = useAdmin<Activity>(
    sel,
    pages.data && !pages.data.gaps_only
      ? { op: "activity", sinceDays: days, limit: READ_AT_MOST, light: true }
      : null,
  );
  const onlyGaps = !!pages.data?.gaps_only;
  const { data, error, loading, reload } = onlyGaps || !pages.data ? pages : fallback;
  const [open, setOpen] = useOption("open");
  // The window's totals: `people` counts every entry in it, however few the read lists.
  const people = data?.people ?? [];
  const sessions = people.reduce((n, p) => n + p.sessions + p.runs, 0);
  const answers = people.reduce((n, p) => n + p.answers, 0);
  const read = data?.entries.length ?? 0;
  const all = asked(onlyGaps ? pages.entries : (data?.entries ?? []));
  const gaps = all
    .map((e) => ({ e, why: onlyGaps && e.why ? WHY[e.why] : gapOf(e) }))
    .filter((g) => g.why);
  const parts = partsOf(data, all);
  const linked = open && !gaps.some((g) => g.e.id === open) ? open : null;
  // What wasn't answered well in all, where the engine counts it over the window; else among the entries read,
  // which are all of the window's unless `more`.
  const counted = data?.gaps;
  const sampled = !counted && Boolean(data?.more);
  const unhelpful = counted
    ? counted.unhelpful + counted.went_wrong
    : gaps.filter((g) => g.why !== "no facts").length;
  const noFacts = counted ? counted.no_facts : gaps.length - unhelpful;
  const inAll = unhelpful + noFacts;
  const entriesInWindow = sessions + answers;
  const off = error instanceof ApiError && error.status === 403 && /activity/i.test(error.message);
  return (
    <Sheet
      title="Not answered"
      facts={
        data
          ? [
              [`Sessions and runs, ${days} days`, sessions],
              ["Answers", answers],
              [
                sampled
                  ? `Unhelpful or went wrong, newest ${fig(read)}`
                  : "Unhelpful or went wrong",
                unhelpful,
              ],
              [
                sampled ? `Answered with no facts, newest ${fig(read)}` : "Answered with no facts",
                noFacts,
              ],
            ]
          : undefined
      }
      tools={
        <div className="st-seg" role="group" aria-label="Window">
          {WINDOWS.map((d) => (
            <button
              key={d}
              className={`st-seg-b ${d === days ? "on" : ""}`}
              aria-pressed={d === days}
              onClick={() => setDays(d)}
            >
              {d} days
            </button>
          ))}
        </div>
      }
    >
      <p className="st-lede st-quiet">
        Questions the memory didn't answer well: the asker rated it unhelpful, a session or run went
        wrong (the judge found it failed, or its reward is below zero), or a logged answer used no
        fact or episode from the memory. Sessions are judged by how they went, not by what they
        cited. Each is a gap to fill, with a source to connect or a goal to extract for.
      </p>
      {off ? (
        <p className="st-quiet st-pad">
          Activity is off for {orgName}, so its questions stay with their askers. Turn it on in
          People.
        </p>
      ) : error ? (
        <Failed error={error} onRetry={reload} />
      ) : loading ? (
        <p className="st-quiet st-pad">Reading the answer log…</p>
      ) : inAll === 0 && !linked ? (
        <p className="st-quiet st-pad">
          {sampled
            ? `None of the newest ${fig(read)} of the ${fig(entriesInWindow)} sessions, runs and answers in the last ${days} days went wrong, was rated unhelpful or was answered without facts. The older ones weren't checked.`
            : entriesInWindow
              ? [
                  sessions &&
                    (sessions === 1
                      ? "The one session or run didn't go wrong and wasn't rated unhelpful."
                      : `None of the ${fig(sessions)} sessions and runs went wrong or was rated unhelpful.`),
                  answers &&
                    (answers === 1
                      ? "The one logged answer used the memory."
                      : `Every one of the ${fig(answers)} logged answers used the memory.`),
                ]
                  .filter(Boolean)
                  .join(" ")
              : `No questions in the last ${days} days.`}
        </p>
      ) : (
        <div className="st-table-wrap st-pad-x">
          {linked && (
            <Linked key={linked} sel={sel} id={linked}>
              {(e) => <GapOpened sel={sel} entry={e} onEpisode={onEpisode} onTrace={onTrace} />}
            </Linked>
          )}
          {gaps.length > 0 && (
            <table className="st-table">
              <thead>
                <tr>
                  <th scope="col">When</th>
                  <th scope="col">Asked by</th>
                  <th scope="col">Question</th>
                  <th scope="col">Why</th>
                </tr>
              </thead>
              <tbody>
                {gaps.map(({ e, why }) => {
                  const isOpen = open === e.id;
                  return (
                    <Fragment key={e.id}>
                      <tr>
                        <td className="st-quiet st-nowrap">{ago(e.updated_at || e.asked_at)}</td>
                        <td>
                          <button className="st-link" onClick={() => onUser(e.user)}>
                            {e.user}
                          </button>
                        </td>
                        <td>
                          {e.withheld ? (
                            <span
                              className="st-quiet"
                              title="Kept to its asker, or resting on episodes you can't read"
                            >
                              Withheld
                            </span>
                          ) : (
                            <button
                              className="st-name-btn st-q"
                              aria-expanded={isOpen}
                              onClick={() => setOpen(isOpen ? null : e.id)}
                            >
                              <QuestionText e={e} />
                            </button>
                          )}
                          <PartOf part={parts.get(e.id)} />
                        </td>
                        <td className={why === "no facts" ? "st-watch" : "st-out"}>
                          {why === "unhelpful"
                            ? "Rated unhelpful"
                            : why === "went wrong"
                              ? "Went wrong"
                              : "No facts used"}
                        </td>
                      </tr>
                      {isOpen && (
                        <tr className="st-detail">
                          <td colSpan={4}>
                            <GapOpened
                              sel={sel}
                              entry={e}
                              onEpisode={onEpisode}
                              onTrace={onTrace}
                            />
                          </td>
                        </tr>
                      )}
                    </Fragment>
                  );
                })}
              </tbody>
            </table>
          )}
          {onlyGaps && <ShowMore pages={pages} left={inAll - gaps.length} />}
        </div>
      )}
    </Sheet>
  );
}

/** A `gaps_only` read's `why`, as the page names it. */
const WHY = {
  unhelpful: "unhelpful",
  went_wrong: "went wrong",
  no_facts: "no facts",
} as const;

/** An opened row of Not answered: the entry's answer, why it went wrong, its trace and episodes. */
function GapOpened({
  sel,
  entry,
  onEpisode,
  onTrace,
}: {
  sel: Selection;
  entry: Entry;
  onEpisode: (id: string) => void;
  onTrace: (id: string) => void;
}) {
  const whole = useWhole(sel, entry);
  if (whole.error) return <Failed error={whole.error} onRetry={whole.reload} />;
  const e = whole.e;
  if (!e) return <p className="st-detail-in st-quiet">Reading it…</p>;
  return (
    <div className="st-detail-in">
      {e.answer ? (
        <p className="st-answer">
          {e.answer}
          {e.answer_cut ? "…" : ""}
        </p>
      ) : (
        <p className="st-quiet">No answer was logged.</p>
      )}
      {e.reward_reason && <p className="st-quiet">{e.reward_reason}</p>}
      {e.transcript && (
        <p>
          <button className="st-link" onClick={() => onTrace(e.id)}>
            Trace the conversation
          </button>
        </p>
      )}
      {e.episodes.length > 0 && (
        <p className="st-chips">
          <b>Episodes</b>
          {e.episodes.map((id) => (
            <button key={id} className="st-chip mono" onClick={() => onEpisode(id)}>
              {id.slice(0, 12)}
            </button>
          ))}
        </p>
      )}
    </div>
  );
}
