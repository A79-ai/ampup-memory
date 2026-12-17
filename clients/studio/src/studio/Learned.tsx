import "./advice-page.css";
import "./learned.css";
import { useEffect, useMemo, useRef, useState } from "react";
import { ApiError, errorText } from "../transport";
import { browse, call } from "../memory/api";
import { ago, when } from "../memory/format";
import { Icon } from "../memory/ui";
import { Modal } from "../memory/modal";
import { Vote, type Votes } from "../memory/vote";
import { ActivityCard, counted, Diff, type Day } from "../memory/repoSkills";
import { useChoice, useOption } from "../memory/hashOptions";
import { useOrgLabel } from "../memory/orgLabel";
import type { DocVersion, Selection } from "../memory/types";
import { RangeSeg, useAdviceScope } from "./adviceScope";
import { CloseButton, FilterSection, ListBar, MetaList, MetaStyle, SearchBox, Seg, SortFilter, SplitResizer, splitClass, TileFilter, useCardMeta, useFill, type CardMeta, type MetaField } from "./listKit";
import { Avatar, Person, personLabel, SessionTable, WentChip } from "./sessionTable";
import { prHref, prNumber } from "./forge";

// Studio's Learned page: each lesson AmpUp Memory learned from how runs went (memstore's `/lessons`, through
// `Transport.call(sel, "lessons")`), its text first, then the runs it was learned from and the sessions it was
// handed in since, with how each went and who said so. A person reads their own lessons and the team's; an org's
// admin, everyone's (memstore decides). The Advice page is the other side of the team's lessons: how often each is
// served, to whom, and ratifying it; a team lesson links there, and Advice links back here. Both count the same
// notes over the same window (adviceScope.tsx): the team's and the reader's own (an admin may pick a person's own in
// their place), and the runs and sessions asked in the window the link names. An admin who picks no one reads every
// person's own here (memstore's `as_usage` for a reader of everyone's), where Serving counts the team's and theirs.

/** How a run or a session went (`/lessons`). */
type Outcome = "right" | "wrong" | "good" | "bad" | "unclear" | "open";
/** Who said how it went. */
type SaidBy = "person" | "pr" | "reward" | "judge" | "none" | "unknown";

/** A run or session a lesson was learned from. */
interface LearnedFrom {
  id: string;
  kind: "run" | "session";
  user: string;
  question: string;
  at: number;
  runs: number;
  right: number;
  wrong: number;
  outcome: Outcome;
  by: SaidBy;
}

/** A PR a session opened or pushed to, as `/lessons` names it. */
interface ServedPr {
  repo: string;
  /** A GitLab merge request's instance; none for a GitHub PR. */
  host?: string | null;
  number: number | null;
  state: string;
}

/** A session a lesson was served in. */
interface ServedIn {
  id: string;
  user: string;
  question: string;
  at: number;
  moment: string | null;
  /** Only its learned preferences were passed on (with a session's first ask), not the lesson routed here. */
  recalled?: boolean;
  harness: string | null;
  applied: boolean | null;
  helped: boolean | null;
  outcome: Outcome;
  by: SaidBy;
  reward: number | null;
  prs: ServedPr[];
  ended_at: number | null;
}

/** One learned advice note with its trails. A list read `light` leaves out its text (`lesson`), which a read of the
 * lesson itself (`key`) brings. */
interface Lesson {
  key: string;
  space: "mine" | "team";
  owner: string | null;
  category: string;
  situation: string;
  when: string;
  title: string;
  lesson?: string;
  note_id: string;
  learned_at: number;
  /** `served`, `held` or `not served`. */
  status: string;
  /** A team lesson that outcomes or people's responses don't back yet: why it isn't ratified. */
  needs_backing?: string;
  /** A team lesson's: ratified by an admin, or backed and past the evidence bar. */
  ratified?: boolean;
  /** A note an org admin wrote rather than one learned from runs, with the label they gave where it came from. */
  written_by?: { admin: boolean; label: string; at: number };
  /** A note a repository seeded from its documents rather than one learned from runs, with which repository. */
  seeded_from?: { repo: string };
  /** What last wrote the note's text: its date (`learned_at`) is that write's. Absent on older engines and notes. */
  wrote?: { by: string; at: number; runs: number };
  learned_from: {
    runs: number;
    right: number;
    wrong: number;
    people: number;
    trail: LearnedFrom[];
    /** Older entries the trail leaves out. */
    more: number;
    /** Entries a page's `trail` left out of it, which a read of the lesson lists. */
    cut?: number;
    /** Other people's, counted and not listed. */
    hidden: number;
  };
  served_in: {
    sessions: number;
    people: number;
    helped: number;
    good: number;
    bad: number;
    trail: ServedIn[];
    more: number;
    cut?: number;
    hidden: number;
  };
  /** The team note's evidence: the sessions it was served in and withheld from, and how they went. */
  evidence?: Evidence;
  /** How many said it helped and didn't, and the reader's own vote. */
  votes?: Votes;
  /** What people did to it by hand, oldest first. */
  edits?: NoteEdit[];
  /** Taken out of what agents are served. */
  held?: boolean;
}

interface Evidence {
  ratified?: boolean;
  served: number;
  applied: number;
  helped: number;
  not_helped: number;
  served_succeeded: number;
  served_failed: number;
  withheld: number;
  withheld_succeeded: number;
  withheld_failed: number;
}

/** A change a person made to a note: edited, restored (`from` the version), shared (`from` its owner) or removed. */
interface NoteEdit {
  at: number;
  by: string;
  kind: "edited" | "restored" | "shared" | "removed";
  summary?: string;
  from?: string;
}

/** The lessons of one whose (the team's, `owner` null, or a person's own), with their trails' totals. */
interface Group {
  owner: string | null;
  lessons: number;
  runs: number;
  sessions: number;
  helped: number;
}

interface Lessons {
  /** `everyone`: the reader reads every person's lessons and trails (an org admin). */
  reader: { user: string; everyone: boolean };
  /** The people with lessons of their own. */
  people: string[];
  /** How many lessons the view shows, over every page. */
  count: number;
  lessons: Lesson[];
  /** Every lesson the reader reads, by whose (an engine that pages lessons says it). */
  groups?: Group[];
  /** Where the next page starts; null on the last (an engine that pages lessons says it). */
  next?: string | null;
  /** The window the runs and sessions were counted over, in days; null, all of them (an engine that counts by
   * window echoes it). */
  days?: number | null;
  /** Read as the Advice page reads its notes (an engine that can echoes it). */
  as_usage?: boolean;
}

/** What Learned asks `/lessons` for, beside its page: the notes and window Served counts. */
function scoped(days: number | null, person: string): Record<string, unknown> {
  return { as_usage: true, ...(days ? { days } : {}), ...(person ? { person } : {}) };
}

/** Lessons a page asks for at a time. */
const PAGE = 12;

/**
 * A lesson as a link names it: a team lesson by its key, a person's own by its key and its owner (two people's
 * lessons for the same kind of task share a key).
 */
export const lessonId = (l: { key: string; owner: string | null }) =>
  l.owner ? `${l.key}@${l.owner}` : l.key;

/** Trail entries shown per side before "show all". */
const SHOWN = 4;

const plural = (n: number, one: string, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;
const same = (a: string | null | undefined, b: string | null | undefined) =>
  (a ?? "").toLowerCase() === (b ?? "").toLowerCase();

/** Who said how it went, in words. */
const SAID: Record<SaidBy, string> = {
  person: "graded by the person",
  pr: "by what came of its PR",
  reward: "scored by its reward",
  judge: "judged by a model",
  none: "",
  unknown: "",
};

/** Where in a session a lesson was handed. */
const MOMENT: Record<string, string> = {
  start: "at the start",
  prompt: "on a prompt",
  agent: "when the agent asked",
  next: "at the next step",
  fork: "at a fork",
  stuck: "when stuck",
  done: "before finishing",
};

function good(o: Outcome): boolean | null {
  if (o === "right" || o === "good") return true;
  if (o === "wrong" || o === "bad") return false;
  return null;
}

/** How one run or session went: ✓, ✕, open (a hollow ring) or unclear (a dot). */
function Mark({ outcome, by }: { outcome: Outcome; by: SaidBy }) {
  const g = good(outcome);
  const tone = g === true ? "ok" : g === false ? "bad" : outcome === "open" ? "open" : "none";
  const said = SAID[by] ? `, ${SAID[by]}` : "";
  return (
    <span className={`lr-mark lr-mark-${tone}`} title={`${outcome}${said}`}>
      <span aria-hidden>{g === true ? "✓" : g === false ? "✕" : ""}</span>
      <span className="st-sr">{outcome}</span>
    </span>
  );
}

/** A row of dots, one per run or session, as they went. */
function Dots({ ok, bad, other }: { ok: number; bad: number; other: number }) {
  const cap = 24;
  const all = [
    ...Array<string>(ok).fill("ok"),
    ...Array<string>(bad).fill("bad"),
    ...Array<string>(Math.max(0, other)).fill("other"),
  ];
  if (!all.length) return null;
  return (
    <span className="lr-dots" aria-hidden>
      {all.slice(0, cap).map((k, i) => (
        <i key={i} className={`lr-dot lr-dot-${k}`} />
      ))}
      {all.length > cap && <span className="ap-muted ap-small">+{all.length - cap}</span>}
    </span>
  );
}

/** Inline `code` and **bold**, as elements: the text is data, never HTML. */
function inline(s: string): React.ReactNode[] {
  return s.split(/(\*\*[^*]+\*\*|`[^`]+`)/).map((part, i) => {
    if (part.startsWith("**") && part.endsWith("**") && part.length > 4)
      return <b key={i}>{part.slice(2, -2)}</b>;
    if (part.startsWith("`") && part.endsWith("`") && part.length > 2)
      return <code key={i}>{part.slice(1, -1)}</code>;
    return part;
  });
}

interface Item {
  kind: string | null;
  text: string;
}
interface NoteSection {
  name: string;
  items: Item[];
  prose: string[];
}

/** A note's sections and their items, each item's `[kind]` apart and its `(runs: …)` citation dropped. */
export function sections(note: string): NoteSection[] {
  const out: NoteSection[] = [];
  let cur: NoteSection | null = null;
  for (const raw of note.split("\n")) {
    const h = /^##\s+(.*)$/.exec(raw);
    if (h) {
      cur = { name: (h[1] ?? "").trim(), items: [], prose: [] };
      out.push(cur);
      continue;
    }
    if (!cur || !raw.trim() || /^#\s/.test(raw)) continue;
    const li = /^(?:\d+[.)]|[-*])\s+(.*)$/.exec(raw);
    const text = (li ? (li[1] ?? "") : raw.trim()).replace(/\s*\(runs:[^)]*\)\s*\.?$/i, "").trim();
    const last = cur.items[cur.items.length - 1];
    if (li) {
      const k = /^\[([a-z-]+)(?:\s[^\]]*)?\]\s*(.*)$/i.exec(text);
      cur.items.push(
        k ? { kind: (k[1] ?? "").toLowerCase(), text: k[2] ?? "" } : { kind: null, text },
      );
    } else if (/^\s/.test(raw) && last) {
      last.text += ` ${text}`;
    } else {
      cur.prose.push(text);
    }
  }
  return out.filter((s) => s.items.length || s.prose.length);
}

/** What a section is called on the page. */
const HEADING: Record<string, string> = {
  Steps: "Do",
  Pitfalls: "Avoid",
  Verification: "Check",
  "Withhold when": "Not for",
  Triggers: "Watch for",
};
/** Shown open; the rest fold away under their names. */
const MAIN = ["Steps", "Pitfalls", "Verification", "Withhold when"];

function NoteSec({ s }: { s: NoteSection }) {
  const Tag = s.name === "Steps" ? "ol" : "ul";
  return (
    <section className={`lr-sec lr-sec-${s.name.toLowerCase().replace(/\s+/g, "-")}`}>
      <h4>{HEADING[s.name] ?? s.name}</h4>
      {s.prose.map((p, i) => (
        <p key={i}>{inline(p)}</p>
      ))}
      {s.items.length > 0 && (
        <Tag className="lr-items">
          {s.items.map((it, i) => (
            <li key={i}>
              {it.kind && <span className={`lr-kind lr-kind-${it.kind}`}>{it.kind}</span>}
              <span>{inline(it.text)}</span>
            </li>
          ))}
        </Tag>
      )}
    </section>
  );
}

function NoteBody({ note }: { note: string }) {
  const all = sections(note);
  const main = MAIN.flatMap((n) => all.filter((s) => s.name === n));
  const rest = all.filter((s) => s.name !== "When" && !MAIN.includes(s.name));
  return (
    <div className="lr-body">
      {main.map((s) => (
        <NoteSec key={s.name} s={s} />
      ))}
      {rest.length > 0 && (
        <details className="lr-more">
          <summary className="ap-muted ap-small">
            {rest.map((s) => HEADING[s.name] ?? s.name).join(" · ")}
          </summary>
          {rest.map((s) => (
            <NoteSec key={s.name} s={s} />
          ))}
        </details>
      )}
    </div>
  );
}

/** The person a trail entry names, as the reader knows them. */
const who = (user: string, me: string) => (same(user, me) ? "you" : user);

/** A session's PRs, each once: a PR whose number wasn't caught has none, so two can read the same. */
export function distinctPrs(prs: ServedPr[]): ServedPr[] {
  return prs.filter(
    (p, i) =>
      prs.findIndex((q) => q.repo === p.repo && q.number === p.number && q.state === p.state) === i,
  );
}

function PrChip({ p }: { p: ServedPr }) {
  const name = `${p.repo}${p.number != null ? prNumber(p.number, p.host) : ""}`;
  const href = p.number != null ? prHref(p.repo, p.number, p.host) : undefined;
  const tone =
    p.state === "merged" ? "ok" : p.state === "reverted" || p.state === "regression" ? "bad" : "";
  const label = (
    <>
      <span className="mono">{name}</span> {p.state}
    </>
  );
  return href ? (
    <a
      className={`lr-pr ${tone && `lr-pr-${tone}`}`}
      href={href}
      target="_blank"
      rel="noreferrer"
    >
      {label}
    </a>
  ) : (
    <span className={`lr-pr ${tone && `lr-pr-${tone}`}`}>{label}</span>
  );
}

function Question({
  text,
  id,
  onTrace,
}: {
  text: string;
  id: string;
  onTrace: (id: string) => void;
}) {
  return (
    <button className="ap-link lr-q" onClick={() => onTrace(id)} title="Open its transcript">
      <span className="lr-q-text">
        {text ? inline(text) : <span className="ap-muted">(no request text)</span>}
      </span>
    </button>
  );
}

function FromRow({
  e,
  me,
  onTrace,
}: {
  e: LearnedFrom;
  me: string;
  onTrace: (id: string) => void;
}) {
  return (
    <li className="lr-row">
      <Mark outcome={e.outcome} by={e.by} />
      <div className="lr-row-text">
        <Question text={e.question} id={e.id} onTrace={onTrace} />
        <div className="ap-muted ap-small">
          {e.kind === "session" ? "session" : "run"} · {who(e.user, me)} ·{" "}
          <span title={when(e.at)}>{ago(e.at)}</span>
          {SAID[e.by] ? ` · ${SAID[e.by]}` : ""}
          {e.runs > 1 ? ` · ${e.right} right, ${e.wrong} wrong of ${e.runs} requests` : ""}
        </div>
      </div>
    </li>
  );
}

function ServedRow({ e, me, onTrace }: { e: ServedIn; me: string; onTrace: (id: string) => void }) {
  const prs = distinctPrs(e.prs);
  return (
    <li className="lr-row">
      <Mark outcome={e.outcome} by={e.by} />
      <div className="lr-row-text">
        <div className="lr-row-q">
          <Question text={e.question} id={e.id} onTrace={onTrace} />
          {e.helped === true && <span className="lr-pill lr-pill-ok">helped</span>}
          {e.helped !== true && e.applied === true && <span className="lr-pill">applied</span>}
        </div>
        <div className="ap-muted ap-small">
          {who(e.user, me)} · <span title={when(e.at)}>{ago(e.at)}</span>
          {e.recalled
            ? " · only its preferences passed on"
            : e.moment
              ? ` · handed ${MOMENT[e.moment] ?? `at ${e.moment}`}`
              : ""}
          {e.outcome === "open" ? " · still open" : SAID[e.by] ? ` · ${SAID[e.by]}` : ""}
        </div>
        {prs.length > 0 && (
          <div className="lr-prs">
            {prs.map((p) => (
              <PrChip key={`${p.repo}#${p.number}#${p.state}`} p={p} />
            ))}
          </div>
        )}
      </div>
    </li>
  );
}

function Trail<T>({
  title,
  summary,
  dots,
  rows: listed,
  cut = 0,
  whole,
  hidden,
  more,
  empty,
  render,
  bare,
}: {
  title: string;
  /** Under a card's provenance row, which names and counts it already: the entries alone. */
  bare?: boolean;
  summary: React.ReactNode;
  dots: { ok: number; bad: number; other: number };
  rows: T[];
  /** Entries the page left out of `rows`, which `whole` reads. */
  cut?: number;
  whole?: () => Promise<T[] | undefined>;
  hidden: string | null;
  more: number;
  empty: string;
  render: (r: T) => React.ReactNode;
}) {
  const [all, setAll] = useState(false);
  const [read, setRead] = useState<{ rows?: T[]; busy: boolean; error?: unknown } | null>(null);
  const rows = read?.rows ?? listed;
  // Every entry the lesson lists, where the page cut some: read on "show all", once.
  const total = read?.rows ? rows.length : listed.length + (whole ? cut : 0);
  const showAll = () => {
    if (all) return setAll(false);
    if (read?.rows || !whole || !cut) return setAll(true);
    setRead({ busy: true });
    whole().then(
      (r) => {
        setRead({ rows: r ?? listed, busy: false });
        setAll(true);
      },
      (error: unknown) => setRead({ busy: false, error }),
    );
  };
  const shown = all ? rows : rows.slice(0, SHOWN);
  return (
    <section className="lr-trail">
      {bare ? (
        <h3 className="lr-sr">{title}</h3>
      ) : (
        <>
          <header className="lr-trail-head">
            <h3>{title}</h3>
            <span className="ap-muted ap-small">{summary}</span>
          </header>
          <Dots {...dots} />
        </>
      )}
      {rows.length ? (
        <ul className="lr-rows">{shown.map(render)}</ul>
      ) : (
        !hidden && <p className="ap-muted ap-small">{empty}</p>
      )}
      {(total > SHOWN || more > 0 || hidden) && (
        <p className="ap-muted ap-small lr-trail-foot">
          {total > SHOWN && (
            <button className="ap-link" disabled={read?.busy} onClick={showAll}>
              {read?.busy ? "reading…" : all ? "show fewer" : `show all ${total}`}
            </button>
          )}
          {!!read?.error && <span className="ap-error"> {errorText(read.error)}</span>}
          {more > 0 && (
            <span>
              {total > SHOWN ? " · " : ""}
              {more} older not listed
            </span>
          )}
          {hidden && (
            <span>
              {total > SHOWN || more > 0 ? " · " : ""}
              {hidden}
            </span>
          )}
        </p>
      )}
    </section>
  );
}

/**
 * Where a lesson came from, in one line at its card's foot: the runs it was learned from (a button that lists them),
 * the repository's documents it was compiled from, or the admin who wrote it. Never "0 runs": a note with no runs
 * says where it came from instead.
 */
/** What last wrote a lesson's note, said beside its date: "learned from past sessions", "tidied by curation". */
function lastWrite(l: Lesson, seeded?: string): { text: string; why: string } {
  switch (l.wrote?.by) {
    case "compiled":
      return { text: "compiled from the repo's docs", why: `Compiled from ${seeded ?? "a repository"}'s docs and pull requests` };
    case "learned":
      return { text: "learned from past sessions", why: "Written whole from past sessions of this kind of task" };
    case "edited":
      return { text: "updated from new sessions", why: "Updated from new sessions of this kind of task" };
    case "trial":
      return {
        text: "rewritten after a trial",
        why: "A rewrite that did better than the advice it replaced, in a trial over real sessions,",
      };
    case "tidied":
      return {
        text: "tidied by curation",
        why: "Tidied, with no new sessions: items agents were doing anyway, or past its length budget, were dropped",
      };
    case "admin":
      return { text: "written by an admin", why: "Written by an org admin" };
  }
  // A note last written before writes were recorded: only what it is says where it came from.
  if (l.written_by) return { text: "written by an admin", why: "Written by an org admin" };
  if (seeded) return { text: "compiled from the repo's docs", why: `Compiled from ${seeded}'s docs and pull requests` };
  return { text: "updated", why: "This version was written" };
}

function Provenance({
  l,
  seeded,
  open,
  onToggle,
}: {
  l: Lesson;
  seeded?: string;
  open: boolean;
  onToggle: () => void;
}) {
  const f = l.learned_from;
  // Counted in sessions, as the trail lists them: a session holds one run per graded request, which read as missing rows.
  const sessions = f.trail.length + f.more + (f.cut ?? 0) + f.hidden;
  // Runs sorted under its kind of task: they didn't write this note (documents or an admin did), they are runs of it.
  const since = sessions ? ` · ${plural(sessions, "session")} of this task` : "";
  if (l.written_by || seeded) {
    const text = l.written_by ? `Written by an admin: ${l.written_by.label}` : `Compiled from ${seeded}'s docs and pull requests`;
    const icon = l.written_by ? "notes" : "doc";
    return f.runs ? (
      <button className="lr-prov-btn" aria-expanded={open} onClick={onToggle}>
        <Icon name={icon} size={13} />
        <span>
          {text}
          {since}
        </span>
        <Icon name="down" size={12} className="lr-prov-chev" />
      </button>
    ) : (
      <span className="lr-prov-text">
        <Icon name={icon} size={13} />
        <span>{text}</span>
      </span>
    );
  }
  if (!f.runs && !f.hidden)
    return (
      <span className="lr-prov-text">
        <Icon name="history" size={13} />
        <span>Learned from earlier sessions</span>
      </span>
    );
  return (
    <button className="lr-prov-btn" aria-expanded={open} onClick={onToggle} disabled={!f.trail.length && !f.cut}>
      <Icon name="history" size={13} />
      <span>
        Learned from <b className="lr-prov-n">{sessions}</b> {sessions === 1 ? "session" : "sessions"}
        {f.people > 1 ? ` · ${f.people} people` : ""}
      </span>
      {(f.trail.length > 0 || !!f.cut) && <Icon name="down" size={12} className="lr-prov-chev" />}
    </button>
  );
}

function LessonCard({
  l,
  me,
  focused,
  onLesson,
  onTrace,
  onAdvice,
  days,
  whole,
}: {
  l: Lesson;
  me: string;
  focused: boolean;
  /** The lesson whole, every trail entry it lists, where the page cut its trails (`trail`). */
  whole?: () => Promise<Lesson | undefined>;
  /** The window its runs and sessions were counted over, as the server applied it (null: all of them). */
  days?: number | null;
  onLesson: (id: string) => void;
  onTrace: (id: string) => void;
  /** Opens the lesson on the Serving tab; absent where it is shown there already. */
  onAdvice?: (key: string) => void;
}) {
  const f = l.learned_from;
  const s = l.served_in;
  // The runs behind it and the sessions it was served in open from the card's foot, one at a time, when asked for.
  const [open, setOpen] = useState<"from" | "served" | null>(null);
  const toggle = (which: "from" | "served") => setOpen((o) => (o === which ? null : which));
  const seeded = l.written_by ? undefined : l.seeded_from?.repo;
  const mine = l.space === "mine";
  const id = lessonId(l);
  const whose = mine ? (l.owner && !same(l.owner, me) ? l.owner : "Yours") : "Team";
  const ratified = l.ratified ?? l.evidence?.ratified;
  const applies = sections(l.lesson ?? "").find((x) => x.name === "When");
  const whenText = applies
    ? [...applies.prose, ...applies.items.map((i) => i.text)].join(" ")
    : l.when;
  // Other people's runs and sessions are counted and never listed, unless the reader reads everyone's.
  const others = (n: number, what: string) =>
    n ? `+ ${plural(n, what)} by other people (counted, not listed)` : null;
  return (
    <article className={`lr-card${focused ? " lr-focused" : ""}`} id={`lesson-${id}`}>
      <div className="lr-top">
        <span className={`ap-badge ${mine ? "lr-badge-mine" : "lr-badge-team"}`}>{whose}</span>
        <span className="ap-muted ap-small ap-caps">{l.category}</span>
        {l.status !== "served" && <span className="ap-badge ap-badge-held">{l.status}</span>}
        {!mine &&
          (ratified ? (
            <span className="ap-badge ap-badge-ok">✓ Ratified</span>
          ) : (
            <span className="ap-badge" title={l.needs_backing}>
              Not ratified
            </span>
          ))}
        {l.written_by && (
          <span className="ap-badge" title={`Written by an admin: ${l.written_by.label}`}>
            Written by an admin
          </span>
        )}
        <span
          className="ap-muted ap-small lr-date"
          title={`${lastWrite(l, seeded).why} (${when(l.learned_at)}). What it came from can be older.`}
        >
          {lastWrite(l, seeded).text} · {ago(l.learned_at)}
        </span>
      </div>
      <h2 className="lr-title">
        <button className="lr-title-link" onClick={() => onLesson(id)} title="Link to this advice">
          {l.title || l.situation}
        </button>
      </h2>
      {whenText && <p className="lr-when">{inline(whenText)}</p>}
      {!mine && l.needs_backing && <p className="ap-muted ap-small">{l.needs_backing}</p>}
      {l.written_by && (
        <p className="ap-muted ap-small">
          Written by an admin, not learned from runs: {l.written_by.label}
        </p>
      )}
      <NoteBody note={l.lesson ?? ""} />
      {!mine && onAdvice && (
        <p className="ap-small lr-advice">
          <button className="ap-link" onClick={() => onAdvice(l.key)}>
            How often it is served, and ratifying it: Advice →
          </button>
        </p>
      )}
      <footer className="lr-prov">
        <Provenance l={l} seeded={seeded} open={open === "from"} onToggle={() => toggle("from")} />
        <button
          className="lr-prov-btn lr-prov-served"
          aria-expanded={open === "served"}
          onClick={() => toggle("served")}
        >
          <Icon name="play" size={13} />
          {s.sessions ? (
            <span>
              Served in <b className="lr-prov-n">{s.sessions}</b> {s.sessions === 1 ? "session" : "sessions"}
            </span>
          ) : (
            <span>Where it&apos;s served</span>
          )}
          <Icon name="down" size={12} className="lr-prov-chev" />
        </button>
      </footer>
      {open === "from" && (
        <div className="lr-panel">
          {(l.written_by || seeded) && (
            <p className="ap-muted ap-small lr-panel-sum">
              Runs of this kind of task. They didn&apos;t write this advice
              {l.written_by ? "; an admin did" : `; it was compiled from ${seeded}'s docs`}. Once enough runs show
              what works, learning rewrites it from them.
            </p>
          )}
          <Trail
            bare
            title="Runs it was learned from"
            summary={null}
            dots={{ ok: 0, bad: 0, other: 0 }}
            rows={f.trail}
            cut={f.cut}
            whole={whole && (() => whole().then((w) => w?.learned_from.trail))}
            hidden={others(f.hidden, "run")}
            more={f.more}
            empty="No sessions left in the log."
            render={(e) => <FromRow key={e.id} e={e} me={me} onTrace={onTrace} />}
          />
        </div>
      )}
      {open === "served" && (
        <div className="lr-panel">
          {s.sessions > 0 && (
            <p className="ap-muted ap-small lr-panel-sum">
              {s.helped ? `Helped in ${s.helped}` : ""}
              {s.helped && s.good + s.bad ? " · " : ""}
              {s.good + s.bad ? `${s.good} went well, ${s.bad} didn't` : ""}
              <Dots ok={s.good} bad={s.bad} other={s.sessions - s.good - s.bad} />
            </p>
          )}
          <Trail
            bare
            title="Sessions it was served in"
            summary={null}
            dots={{ ok: 0, bad: 0, other: 0 }}
            rows={s.trail}
            cut={s.cut}
            whole={whole && (() => whole().then((w) => w?.served_in.trail))}
            hidden={others(s.hidden, "session")}
            more={s.more}
            empty={
              days
                ? `Not handed in the last ${days} days.`
                : mine
                ? "Not handed yet: it will be the next time this kind of task starts."
                : "Not handed yet: agents get it the next time someone starts this kind of task."
            }
            render={(e) => <ServedRow key={e.id} e={e} me={me} onTrace={onTrace} />}
          />
        </div>
      )}
    </article>
  );
}

/**
 * The lessons behind one piece of advice (its key): the runs it was learned from and the sessions it was served in,
 * for Advice's "Learned from" tab. `mine`: the reader's own note, else the team's.
 */
export function LessonsFor({
  sel,
  adviceKey,
  mine,
  owner,
  days,
  onLesson,
  onTrace,
}: {
  sel: Selection;
  adviceKey: string;
  mine: boolean;
  /** Whose own note it is, where not the reader's (an admin's view of a person). */
  owner?: string;
  /** The window the note's page counts (null: all), so its trails count what its tiles do. */
  days: number | null;
  onLesson: (id: string) => void;
  onTrace: (id: string) => void;
}) {
  const [got, setGot] = useState<{ key: string; data?: Lessons; error?: unknown } | null>(null);
  const key = JSON.stringify([sel.org, sel.team, sel.branch, adviceKey, owner, days]);
  useEffect(() => {
    let live = true;
    call<Lessons>(sel, "lessons", { key: adviceKey, ...scoped(days, owner ?? "") }).then(
      (data) => live && setGot({ key, data }),
      (error: unknown) => live && setGot({ key, error }),
    );
    return () => {
      live = false;
    };
  }, [key]);
  const cur = got?.key === key ? got : null;
  if (!cur) return <p className="ap-muted ap-pad-y">Reading where it was learned…</p>;
  if (cur.error) return <p className="ap-error ap-pad-y">{errorText(cur.error)}</p>;
  const me = cur.data?.reader.user ?? "";
  const all = (cur.data?.lessons ?? []).filter((l) => l.key === adviceKey);
  // The reader's own note is their lesson; the team's, the team's (an admin also reads other people's own).
  const these = all.filter((l) =>
    mine ? l.space === "mine" && same(l.owner, owner ?? me) : l.owner === null,
  );
  const shown = these.length ? these : all;
  if (!shown.length) {
    return (
      <p className="ap-muted ap-pad-y">
        Nothing behind it is left to read: the runs it was learned from may have aged out of the log.
      </p>
    );
  }
  return (
    <div className="lr lr-for">
      {shown.map((l) => (
        <LessonCard
          key={lessonId(l)}
          l={l}
          me={me}
          focused={false}
          days={cur.data?.days ?? null}
          onLesson={onLesson}
          onTrace={onTrace}
        />
      ))}
    </div>
  );
}

/** No lessons yet: how they come to be. */
function Empty({ filtered }: { filtered: boolean }) {
  if (filtered) return <p className="ap-pad ap-muted">No advice here. Pick another view above.</p>;
  return (
    <div className="lr-card lr-empty">
      <h2 className="lr-title">Nothing learned yet</h2>
      <p className="ap-muted">
        Advice comes from how your agents&apos; work turned out. AmpUp Memory sorts each finished
        run or session by the kind of task it was, and once a kind has enough that went right and
        wrong, it writes down what separates them.
      </p>
      <ol>
        <li>
          <b>Work.</b> Agents open a session (<code>start_session</code>) or record a run (
          <code>POST /runs</code>).
        </li>
        <li>
          <b>Say how it went.</b> End it with a reward, rate it, or just reply: the next message
          grades the request before it. What came of a PR counts too.
        </li>
        <li>
          <b>Learn.</b> Each round writes or updates the advice for each kind of task: yours from your own
          work, the team&apos;s once several people&apos;s runs back it. It is handed to agents the
          next time that task comes up, and shows here with where it came from.
        </li>
      </ol>
    </div>
  );
}

/** Waiting for an admin, as Serving's queue counts it: a team note served in the window, neither ratified nor held. */
const needsReview = (l: Lesson) =>
  l.space === "team" &&
  l.served_in.sessions > 0 &&
  !(l.ratified ?? l.evidence?.ratified) &&
  l.status !== "held";

/** A person's name from their id: the email's first part, capitalised. */


/** A person: their initials and name. */

type SortBy = "newest" | "served" | "helpful";
type Filter = "all" | "review" | "unserved" | "served" | "held" | "ratified";
type Range = Parameters<typeof RangeSeg>[0]["range"];
const SORTS: [SortBy, string, string][] = [
  ["newest", "Most recent", "learned"],
  ["served", "Most served", "sessions"],
  ["helpful", "Most helpful", "helped %"],
];
const FILTERS: [Filter, string][] = [
  ["all", "All"],
  ["review", "Needs review"],
  ["unserved", "Not served"],
  ["served", "Served"],
  ["held", "Held"],
  ["ratified", "Ratified"],
];
const FILTER_IDS = FILTERS.map(([f]) => f);
const WHOSE: [string | null, string][] = [
  [null, "All"],
  ["mine", "Mine"],
  ["team", "Team"],
];
const PERIODS: [Range, string][] = [
  ["7", "7d"],
  ["30", "30d"],
  ["90", "90d"],
  ["all", "All"],
];

/** The share of the sessions a note was served in that it helped. */
const helpedShare = (l: Lesson) =>
  l.served_in.sessions ? l.served_in.helped / l.served_in.sessions : -1;

/** Its readers' votes: 👍 less 👎. */
const net = (l: Lesson) => (l.votes?.up ?? 0) - (l.votes?.down ?? 0);

/** One row of choices, as a segmented control. */
/** How the list is sorted (and which way), and which notes it shows: whose, how served, over which period. */
function AdviceFilter({
  sort,
  setSort,
  desc,
  setDesc,
  filter,
  setFilter,
  show,
  setShow,
  range,
  setRange,
  meta,
}: {
  sort: SortBy;
  setSort: (s: SortBy) => void;
  desc: boolean;
  setDesc: (d: boolean) => void;
  filter: Filter;
  setFilter: (f: Filter) => void;
  show: string | null;
  setShow: (s: string | null) => void;
  range: Range;
  setRange: (r: Range) => void;
  meta?: CardMeta;
}) {
  // A person an admin picked is neither: All stays lit only for everyone's.
  const whose = show === "mine" || show === "team" ? show : null;
  return (
    <SortFilter
      meta={meta && <MetaList meta={meta} />}
      sorts={SORTS}
      sort={sort}
      setSort={setSort}
      desc={desc}
      setDesc={setDesc}
      narrowed={filter !== "all" || !!show || range !== "30"}
      onClear={() => {
        setSort("helpful");
        setDesc(true);
        setFilter("all");
        setShow(null);
        setRange("30");
      }}
    >
      <FilterSection title="Whose">
        <Seg label="Whose" items={WHOSE} on={whose} set={setShow} />
      </FilterSection>
      <FilterSection title="Serving">
        <Seg label="Serving" items={FILTERS} on={filter} set={setFilter} />
      </FilterSection>
      <FilterSection title="Period">
        <Seg label="Period" items={PERIODS} on={range} set={setRange} />
      </FilterSection>
    </SortFilter>
  );
}

/**
 * Who a row's note was learned from, by email: the person, or the newest of them and how many more (the list reads
 * one entry of each note's trail). A note written by an admin or compiled from a repository's docs says so instead.
 */
function learnedFrom(l: Lesson, me: string): { lead: string; text: string } | null {
  if (l.written_by) return { lead: "", text: "written by an admin" };
  const repo = seededRepo(l);
  if (repo) return { lead: "", text: `compiled from ${repo}'s docs` };
  const f = l.learned_from;
  const first = f.trail[0]?.user || (l.space === "mine" ? l.owner : null);
  if (!first)
    return f.people > 0 ? { lead: "learned from ", text: plural(f.people, "person", "people") } : null;
  const more = f.people - 1;
  return {
    lead: "learned from ",
    text: `${same(first, me) ? "you" : first}${more > 0 ? ` and ${plural(more, "other")}` : ""}`,
  };
}

/** What an advice card can say under its title beside an open note (the Metadata tab). */
const ADVICE_FIELDS: MetaField[] = [
  { id: "belongs", label: "Belongs to" },
  { id: "from", label: "Learned from" },
  { id: "served", label: "Served" },
  { id: "status", label: "Status" },
];

/** The list's column headings, shown when it is wide enough to be a table (learned.css). */
function AdviceHead() {
  return (
    <div className="lv-thead" aria-hidden>
      <span>Advice</span>
      <span>Belongs to</span>
      <span>Learned from</span>
      <span className="lv-c-num">Served</span>
      <span>Status</span>
      <span>Learned</span>
    </div>
  );
}

function ListItem({
  l,
  me,
  team,
  on,
  pick,
}: {
  l: Lesson;
  me: string;
  /** Whose a team note is: the team picked, or the org. */
  team: string;
  on: boolean;
  pick: () => void;
}) {
  const served = l.served_in.sessions;
  const ratified = l.ratified ?? l.evidence?.ratified;
  const from = learnedFrom(l, me);
  // A person's own note is theirs (the reader's, "you"); a team note, the team's.
  const owner = l.space === "mine" ? (l.owner && !same(l.owner, me) ? l.owner : "you") : null;
  return (
    <li>
      <button
        className={`lv-item${on ? " on" : ""}`}
        aria-current={on || undefined}
        onClick={pick}
      >
        <span className="lv-item-top">
          <span className="lv-item-title">{l.situation || l.title}</span>
          <span className="lv-item-ago" title={when(l.learned_at)}>
            {ago(l.learned_at)}
          </span>
        </span>
        <span className="lv-item-meta">
          <span className="lv-c ap-muted" data-meta="belongs">
            <span className="lv-k">belongs to </span>
            {owner ? (
              <span className="lv-tag" title={l.owner ?? undefined}>
                {owner}
              </span>
            ) : (
              <span className="lv-tag lv-tag-team">{team}</span>
            )}
          </span>
          <span className="lv-c ap-muted" title={from?.text} data-meta="from">
            {from && (
              <>
                <span className="lv-k">· {from.lead}</span>
                {from.text}
              </>
            )}
          </span>
          <span className="lv-c lv-c-num ap-muted" data-meta="served">
            {served ? (
              <>
                <span className="lv-k">· served </span>
                {served.toLocaleString()}
                <span className="lv-k"> {served === 1 ? "time" : "times"}</span>
              </>
            ) : (
              <>
                <span className="lv-k">· not served yet</span>
                <span className="lv-t">—</span>
              </>
            )}
          </span>
          <span className="lv-c lv-c-end" data-meta="status">
            {l.status === "held" ? (
              <span className="lv-chip lv-chip-held">Held</span>
            ) : needsReview(l) ? (
              <span className="lv-chip">Needs review</span>
            ) : l.space === "team" && ratified ? (
              <span className="lv-chip lv-chip-ok">Ratified</span>
            ) : null}
          </span>
        </span>
      </button>
    </li>
  );
}

/** The 30 days a note's activity charts, each its local midnight (µs), oldest first. */
function lastDays(n = 30): number[] {
  const today = new Date();
  today.setHours(0, 0, 0, 0);
  return Array.from({ length: n }, (_, i) => {
    const d = new Date(today);
    d.setDate(today.getDate() - (n - 1 - i));
    return d.getTime() * 1000;
  });
}

/**
 * How the sessions a note was served in went over the last 30 days, as a skill's page charts its uses: the counts,
 * then a bar a day split by how they went. Read on its own (the note's served-in trail over 30 days, as many entries
 * as the server lists); sessions it counts and doesn't list (another person's, past its 200) are counted, not charted.
 */
function NoteActivity({ sel, l, person }: { sel: Selection; l: Lesson; person: string }) {
  const [got, setGot] = useState<{ key: string; l: Lesson | null } | null>(null);
  const key = JSON.stringify([sel.org, sel.team, sel.branch, l.key, l.owner, person]);
  useEffect(() => {
    let live = true;
    call<Lessons>(sel, "lessons", { key: l.key, limit: 200, ...scoped(30, person) }).then(
      (w) =>
        live &&
        setGot({ key, l: w.lessons.find((x) => x.key === l.key && same(x.owner, l.owner)) ?? null }),
      () => live && setGot({ key, l: null }),
    );
    return () => {
      live = false;
    };
  }, [key]);
  const n = got?.key === key ? got.l : undefined;
  if (!n) return null;
  const s = n.served_in;
  const starts = lastDays();
  const days: Day[] = starts.map((day) => ({ day, succeeded: 0, failed: 0, unknown: 0 }));
  for (const e of s.trail) {
    let i = starts.length - 1;
    while (i > 0 && e.at < starts[i]!) i--;
    if (e.at < starts[0]!) continue;
    const g = good(e.outcome);
    const d = days[i]!;
    if (g === true) d.succeeded++;
    else if (g === false) d.failed++;
    else d.unknown++;
  }
  const unlisted = Math.max(0, s.sessions - s.trail.length);
  return (
    <div className="memory lv-activity">
      <ActivityCard
        kpis={[
          [s.sessions, "Sessions"],
          [s.people, "People"],
          [s.good, "Succeeded", "ok"],
          [s.bad, "Failed", "bad"],
          [Math.max(0, s.sessions - s.good - s.bad), "Not graded", "none"],
          [s.helped, "Helped"],
          [n.votes?.up ?? 0, "👍 votes"],
          [n.votes?.down ?? 0, "👎 votes"],
        ]}
        days={s.sessions ? days : []}
        note={
          <>
            {s.sessions
              ? "The sessions it was served in. A session succeeded or failed by what became of its pull requests, else by what the person did next."
              : "Not served in the last 30 days. Each session it is served in is graded by what became of its pull requests, else by what the person did next, and shows here day by day."}
            {unlisted > 0 && ` ${plural(unlisted, "session")} counted here aren't charted: the server doesn't list them.`}
          </>
        }
      />
    </div>
  );
}

/** A section of the note as a card that folds. */
function Fold({
  title,
  aside,
  open: initial,
  children,
}: {
  title: string;
  aside?: React.ReactNode;
  open: boolean;
  children: React.ReactNode;
}) {
  const [open, setOpen] = useState(initial);
  return (
    <section className={`lv-fold${open ? " open" : ""}`}>
      <button
        className="lv-fold-head"
        aria-expanded={open}
        onClick={() => setOpen((o) => !o)}
      >
        <svg
          className="lv-chev"
          viewBox="0 0 16 16"
          width="14"
          height="14"
          aria-hidden
        >
          <path
            d="M6 4l4 4-4 4"
            fill="none"
            stroke="currentColor"
            strokeWidth="1.6"
            strokeLinecap="round"
          />
        </svg>
        <span className="lv-fold-title">{title}</span>
        {aside && <span className="lv-fold-aside ap-muted">{aside}</span>}
      </button>
      {open && <div className="lv-fold-body">{children}</div>}
    </section>
  );
}

function Items({ s }: { s: NoteSection }) {
  const Tag = s.name === "Steps" ? "ol" : "ul";
  return (
    <>
      {s.prose.map((p, i) => (
        <p key={i}>{inline(p)}</p>
      ))}
      {s.items.length > 0 && (
        <Tag className="lr-items">
          {s.items.map((it, i) => (
            <li key={i}>
              {it.kind && (
                <span className={`lr-kind lr-kind-${it.kind}`}>{it.kind}</span>
              )}
              <span>{inline(it.text)}</span>
            </li>
          ))}
        </Tag>
      )}
    </>
  );
}

/** What the Overview names each section; the When pair is drawn on its own. */
const FOLD_TITLE: Record<string, string> = {
  Steps: "Steps",
  Pitfalls: "Avoid",
  Verification: "Check",
  Triggers: "Watch for",
};

function Overview({ l }: { l: Lesson }) {
  const all = sections(l.lesson ?? "");
  const use = all.find((s) => s.name === "When");
  const not = all.find((s) => s.name === "Withhold when");
  const useLines = use
    ? [...use.prose, ...use.items.map((i) => i.text)]
    : l.when
      ? [l.when]
      : [];
  const notLines = not ? [...not.prose, ...not.items.map((i) => i.text)] : [];
  const order = ["Steps", "Pitfalls", "Verification"];
  const main = order.flatMap((n) => all.filter((s) => s.name === n));
  const rest = all.filter(
    (s) => !["When", "Withhold when", ...order].includes(s.name),
  );
  return (
    <div className="lv-overview">
      <Fold
        title="When to use"
        open
        aside={`${plural(useLines.length, "use")} · ${notLines.length} not`}
      >
        <dl className="lv-when">
          {useLines.map((t, i) => (
            <div key={`u${i}`}>
              <dt className="lv-when-use">use when</dt>
              <dd>{inline(t)}</dd>
            </div>
          ))}
          {notLines.map((t, i) => (
            <div key={`n${i}`}>
              <dt className="lv-when-not">not when</dt>
              <dd>{inline(t)}</dd>
            </div>
          ))}
        </dl>
      </Fold>
      {main.map((s) => (
        <Fold
          key={s.name}
          title={FOLD_TITLE[s.name] ?? s.name}
          open={s.name === "Steps"}
          aside={s.items.length ? plural(s.items.length, "item") : undefined}
        >
          <Items s={s} />
        </Fold>
      ))}
      {rest.map((s) => (
        <Fold key={s.name} title={FOLD_TITLE[s.name] ?? s.name} open={false}>
          <Items s={s} />
        </Fold>
      ))}
    </div>
  );
}

/**
 * The repository a note was compiled from, when it was written from its docs and pull requests rather than from
 * runs: as the engine says it, or, from one that doesn't, as the note's category and title name it.
 */
function seededRepo(l: Lesson): string | null {
  if (l.seeded_from?.repo) return l.seeded_from.repo;
  const repo = /^(.+) repository$/.exec(l.category)?.[1];
  return repo && l.title.includes(`(from ${repo}'s docs and pull requests)`)
    ? repo
    : null;
}

/** A repository's doc or pull request, as its hooks sent it (`README.md`, `docs/api.md`, `pr/42`). */
interface RepoDoc {
  name: string;
  episode?: string;
  at?: number;
  /** A folder of its versions: the newest is read when it is opened. */
  path?: string[];
}

/**
 * What a note compiled from a repository was compiled from: the docs and pull requests its owner's hooks sent
 * (their own episodes, `mcp:remember_memory:<owner>:memstore:repo:<repo>/<name>`), listed for whoever may read them,
 * which is the owner alone; anyone else reads which repository it was.
 */
function CompiledFrom({
  sel,
  l,
  repo,
  me,
}: {
  sel: Selection;
  l: Lesson;
  repo: string;
  me: string;
}) {
  const owner = l.owner ?? me;
  const base = ["sources", "mcp", "remember_memory", owner, "memstore", "repo"];
  const key = JSON.stringify([sel.org, sel.team, sel.branch, base, repo]);
  const [got, setGot] = useState<{ key: string; docs: RepoDoc[] } | null>(null);
  useEffect(() => {
    let live = true;
    type Child = {
      name: string;
      kind?: string;
      episode_id?: string;
      occurred_at?: number;
      path?: string[];
    };
    browse<{ children?: Child[] }>(
      { op: "ls", path: base, limit: 500 },
      sel,
    ).then(
      (r) =>
        live &&
        setGot({
          key,
          docs: (r.children ?? [])
            .filter((c) => c.name.startsWith(`${repo}/`))
            .map((c) => ({
              name: c.name.slice(repo.length + 1),
              ...(c.kind === "episode"
                ? { episode: c.episode_id, at: c.occurred_at }
                : { path: [...base, c.name] }),
            }))
            .sort(
              (a, b) =>
                Number(a.name.startsWith("pr/")) -
                  Number(b.name.startsWith("pr/")) ||
                a.name.localeCompare(b.name),
            ),
        }),
      () => live && setGot({ key, docs: [] }),
    );
    return () => {
      live = false;
    };
  }, [key]);
  const open = async (d: RepoDoc) => {
    let id = d.episode;
    if (!id && d.path) {
      const r = await browse<{
        children?: { episode_id?: string; occurred_at?: number }[];
      }>({ op: "ls", path: d.path }, sel);
      id = (r.children ?? [])
        .filter((c) => c.episode_id)
        .sort(
          (a, b) => (b.occurred_at ?? 0) - (a.occurred_at ?? 0),
        )[0]?.episode_id;
    }
    if (id) location.hash = `#/episode/${encodeURIComponent(id)}`;
  };
  const cur = got?.key === key ? got : null;
  const docs = cur?.docs.filter((d) => !/^(pr|commits)\//.test(d.name)) ?? [];
  const prs = cur?.docs.filter((d) => /^(pr|commits)\//.test(d.name)) ?? [];
  const yours = same(owner, me);
  return (
    <section className="lv-compiled" aria-label="Compiled from">
      <div className="lv-compiled-head">
        <span className="lv-compiled-icon" aria-hidden>
          <svg viewBox="0 0 16 16" width="16" height="16">
            <path
              d="M4 1.5h5.5L13 5v9.5H4z M9.5 1.5V5H13 M6 8h5 M6 10.5h5"
              fill="none"
              stroke="currentColor"
              strokeWidth="1.2"
              strokeLinejoin="round"
            />
          </svg>
        </span>
        <div>
          <strong>Compiled from {repo}&apos;s docs and pull requests</strong>
          <div className="ap-muted ap-small">
            Not learned from sessions: written from what the repository says,
            before any session of this kind was rewarded. Once runs of it are
            learned from, they rewrite it.{" "}
            <span title={when(l.learned_at)}>Compiled {ago(l.learned_at)}</span>
            .
          </div>
        </div>
      </div>
      {!cur ? (
        <p className="ap-muted ap-small">Reading its sources…</p>
      ) : cur.docs.length ? (
        <div className="lv-compiled-lists">
          {docs.length > 0 && (
            <div>
              <div className="lv-sf-h">Docs ({docs.length})</div>
              <ul className="lv-docs">
                {docs.map((d) => (
                  <li key={d.name}>
                    <button className="ap-link" onClick={() => void open(d)}>
                      <code>{d.name}</code>
                    </button>
                    {d.at ? (
                      <span className="ap-muted ap-small">{ago(d.at)}</span>
                    ) : null}
                  </li>
                ))}
              </ul>
            </div>
          )}
          {prs.length > 0 && (
            <div>
              <div className="lv-sf-h">
                Pull requests and commits ({prs.length})
              </div>
              <ul className="lv-docs">
                {prs.map((d) => (
                  <li key={d.name}>
                    <button className="ap-link" onClick={() => void open(d)}>
                      <code>{d.name.replace(/^pr\//, "#")}</code>
                    </button>
                    {d.at ? (
                      <span className="ap-muted ap-small">{ago(d.at)}</span>
                    ) : null}
                  </li>
                ))}
              </ul>
            </div>
          )}
        </div>
      ) : (
        <p className="ap-muted ap-small">
          {yours
            ? "Its sources are no longer kept: they were forgotten or replaced."
            : `The docs and pull requests are ${personLabel(owner)}'s own, sent from their checkout: only they can read them.`}
        </p>
      )}
    </section>
  );
}

/** A note version's text as written, without the item markers memstore keeps in it. */
const plain = (md: string) =>
  md.replace(/[ \t]*<!--i:[0-9a-f]+-->/g, "").trim();

/** The lines `a` and `b` share, kept, dropped and added (a longest-common-subsequence diff). */
function diffLines(
  a: string,
  b: string,
): { op: " " | "-" | "+"; line: string }[] {
  const x = a.split("\n");
  const y = b.split("\n");
  const n = x.length;
  const m = y.length;
  // t[i * w + j]: the longest run x[i..] and y[j..] share.
  const w = m + 1;
  const t = new Uint32Array((n + 1) * w);
  for (let i = n - 1; i >= 0; i--)
    for (let j = m - 1; j >= 0; j--)
      t[i * w + j] =
        x[i] === y[j]
          ? t[(i + 1) * w + j + 1]! + 1
          : Math.max(t[(i + 1) * w + j]!, t[i * w + j + 1]!);
  const out: { op: " " | "-" | "+"; line: string }[] = [];
  let i = 0;
  let j = 0;
  while (i < n && j < m) {
    if (x[i] === y[j]) {
      out.push({ op: " ", line: x[i]! });
      i++;
      j++;
    } else if (t[(i + 1) * w + j]! >= t[i * w + j + 1]!)
      out.push({ op: "-", line: x[i++]! });
    else out.push({ op: "+", line: y[j++]! });
  }
  while (i < n) out.push({ op: "-", line: x[i++]! });
  while (j < m) out.push({ op: "+", line: y[j++]! });
  return out;
}

/** `a` changed into `b` word by word: the line diff, with each run of changed lines diffed again by words, so an
 * edit inside a line shows as the words it struck and the words it put in. */
function diffWords(
  a: string,
  b: string,
): { op: " " | "-" | "+"; text: string }[] {
  const out: { op: " " | "-" | "+"; text: string }[] = [];
  const push = (op: " " | "-" | "+", text: string) => {
    if (!text) return;
    const last = out[out.length - 1];
    if (last && last.op === op) last.text += text;
    else out.push({ op, text });
  };
  const rows = diffLines(a, b);
  let i = 0;
  while (i < rows.length) {
    if (rows[i]!.op === " ") {
      push(" ", rows[i]!.line + "\n");
      i++;
      continue;
    }
    const gone: string[] = [];
    const put: string[] = [];
    while (i < rows.length && rows[i]!.op !== " ") {
      (rows[i]!.op === "-" ? gone : put).push(rows[i]!.line);
      i++;
    }
    const x = gone.length ? (gone.join("\n") + "\n").split(/(\s+)/) : [];
    const y = put.length ? (put.join("\n") + "\n").split(/(\s+)/) : [];
    if (!x.length || !y.length || x.length * y.length > 2_000_000) {
      push("-", x.join(""));
      push("+", y.join(""));
      continue;
    }
    const n = x.length;
    const m = y.length;
    const w = m + 1;
    const t = new Uint32Array((n + 1) * w);
    for (let p = n - 1; p >= 0; p--)
      for (let q = m - 1; q >= 0; q--)
        t[p * w + q] =
          x[p] === y[q]
            ? t[(p + 1) * w + q + 1]! + 1
            : Math.max(t[(p + 1) * w + q]!, t[p * w + q + 1]!);
    let p = 0;
    let q = 0;
    while (p < n && q < m) {
      if (x[p] === y[q]) {
        push(" ", x[p++]!);
        q++;
      } else if (t[(p + 1) * w + q]! >= t[p * w + q + 1]!) push("-", x[p++]!);
      else push("+", y[q++]!);
    }
    while (p < n) push("-", x[p++]!);
    while (q < m) push("+", y[q++]!);
  }
  return out;
}

/** Atlas's answer to an edit: the whole text as it changed it, and what it changed. */
export type AtlasEdit = { text: string; summary: string };

/** Atlas's button over the text and the box that asks it what to change: Enter sends, Shift or ⌘+Enter is a new
 * line. Locked (`locked`) while Atlas's last change is neither saved nor undone. */
function AtlasAsk({
  locked,
  onAsk,
}: {
  locked: boolean;
  onAsk: (instruction: string) => Promise<string | null>;
}) {
  const [open, setOpen] = useState(false);
  const [ask, setAsk] = useState("");
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const send = async () => {
    const q = ask.trim();
    if (!q || busy) return;
    setBusy(true);
    setErr(null);
    const why = await onAsk(q);
    setBusy(false);
    if (why) setErr(why);
    else {
      setAsk("");
      setOpen(false);
    }
  };
  return (
    <div className="lv-atlas">
      <button
        type="button"
        className={`lv-atlas-btn${open ? " on" : ""}`}
        disabled={locked}
        aria-expanded={open}
        onClick={() => {
          setOpen(!open);
          setErr(null);
        }}
      >
        <span aria-hidden className="lv-atlas-mark">
          Λ
        </span>{" "}
        Edit with Atlas
      </button>
      {locked && (
        <span className="lv-atlas-tip" role="tooltip">
          Save or undo Atlas's changes before editing with Atlas again.
        </span>
      )}
      {open && !locked && (
        <div className="lv-atlas-pop" role="dialog" aria-label="Edit with Atlas">
          <label htmlFor="lv-atlas-ask">What should Atlas change?</label>
          <div className="lv-atlas-row">
            <textarea
              id="lv-atlas-ask"
              autoFocus
              value={ask}
              disabled={busy}
              rows={3}
              maxLength={2000}
              placeholder="Add a pitfall, tighten step 2, …"
              onChange={(e) => setAsk(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Escape") setOpen(false);
                else if (
                  e.key === "Enter" &&
                  !e.shiftKey &&
                  !e.metaKey &&
                  !e.ctrlKey &&
                  !e.nativeEvent.isComposing
                ) {
                  e.preventDefault();
                  void send();
                }
              }}
            />
            <button
              type="button"
              className="lv-atlas-send"
              aria-label="Send to Atlas"
              disabled={!ask.trim() || busy}
              onClick={() => void send()}
            >
              {busy ? (
                <span className="lv-atlas-spin" aria-hidden />
              ) : (
                <svg
                  width="14"
                  height="14"
                  viewBox="0 0 16 16"
                  fill="none"
                  stroke="currentColor"
                  strokeWidth="2"
                  strokeLinecap="round"
                  strokeLinejoin="round"
                  aria-hidden
                >
                  <path d="M3 8h10M9 4l4 4-4 4" />
                </svg>
              )}
            </button>
          </div>
          {err ? (
            <span className="ap-error ap-small" role="alert">
              {err}
            </span>
          ) : (
            <span className="ap-muted ap-small">
              {busy
                ? "Atlas is editing…"
                : "Enter to send · ⌘+Enter for a new line"}
            </span>
          )}
        </div>
      )}
    </div>
  );
}

/** One version's text, read once per page (`/browse {op: "episode"}`). */
const versionText = new Map<string, Promise<string>>();
function readVersion(sel: Selection, id: string): Promise<string> {
  let p = versionText.get(id);
  if (!p) {
    p = browse<{ body?: string }>({ op: "episode", id }, sel).then((e) =>
      plain(e.body ?? ""),
    );
    p.catch(() => versionText.delete(id));
    versionText.set(id, p);
  }
  return p;
}

const EDIT_VERB: Record<string, string> = {
  edited: "Edited",
  restored: "Restored",
  shared: "Shared",
  removed: "Removed",
};

/** A version's edit: the one recorded as it was written (within a few seconds of it). */
function editOf(edits: NoteEdit[], at: number): NoteEdit | undefined {
  return edits.find((e) => Math.abs(e.at - at) < 5_000_000);
}

/** A version as History lists it: its episode, when it was written, and what wrote it. */
type Version = {
  id: string;
  at: number;
  n: number;
  live: boolean;
  what: string;
  by?: string;
  summary?: string;
};

/**
 * One version, opened as the skills page opens one: what it changed from the one before it, or how it differs from
 * the live one; one that isn't live may be put back.
 */
function VersionModal({
  sel,
  v,
  before,
  live,
  canEdit,
  onRestore,
  onClose,
}: {
  sel: Selection;
  v: Version;
  before?: Version;
  live: Version;
  canEdit: boolean;
  onRestore: (id: string, text: string, v: number) => Promise<void>;
  onClose: () => void;
}) {
  const [against, setAgainst] = useState<"previous" | "live">(
    before ? "previous" : "live",
  );
  const [text, setText] = useState<{
    v?: string;
    before?: string;
    live?: string;
    error?: unknown;
  } | null>(null);
  const [busy, setBusy] = useState(false);
  useEffect(() => {
    let live_ = true;
    Promise.all([
      readVersion(sel, v.id),
      before ? readVersion(sel, before.id) : Promise.resolve(""),
      readVersion(sel, live.id),
    ]).then(
      ([a, b, c]) => live_ && setText({ v: a, before: b, live: c }),
      (error: unknown) => live_ && setText({ error }),
    );
    return () => {
      live_ = false;
    };
  }, [v.id, before?.id, live.id]);
  const n =
    text?.v != null && before ? counted(text.before ?? "", text.v) : null;
  // The dialog's styles are the skills page's, which hold inside `.memory`: the studio's pages sit outside it.
  return (
    <div className="memory lv-modal-host">
      <Modal
        title={`${v.what}${v.by ? ` by ${personLabel(v.by)}` : ""}`}
        sub={
          <>
            <span>v{v.n}</span> · <span title={when(v.at)}>{ago(v.at)}</span>
            {n && (
              <>
                {" "}
                · <span className="rs-plus">+{n.added}</span>{" "}
                <span className="rs-minus">−{n.removed}</span>
              </>
            )}
            {v.live && <span className="lv-chip lv-chip-ok">Live</span>}
          </>
        }
        onClose={onClose}
        footer={
          <>
            <span className="muted rs-small rs-grow">
              {v.summary ??
                "Every version is kept: the live one is what agents are served."}
            </span>
            {canEdit && !v.live && (
              <button
                className="btn btn-primary"
                disabled={busy || text?.v == null}
                onClick={async () => {
                  setBusy(true);
                  try {
                    await onRestore(v.id, text!.v!, v.n);
                    onClose();
                  } finally {
                    setBusy(false);
                  }
                }}
              >
                {busy ? "Restoring…" : `Restore v${v.n}`}
              </button>
            )}
          </>
        }
      >
        {!v.live && (
          <div className="rs-tabs">
            {before && (
              <button
                type="button"
                className={`rs-tab ${against === "previous" ? "is-on" : ""}`}
                onClick={() => setAgainst("previous")}
              >
                What it changed
              </button>
            )}
            <button
              type="button"
              className={`rs-tab ${against === "live" ? "is-on" : ""}`}
              onClick={() => setAgainst("live")}
            >
              Against the live version
            </button>
          </div>
        )}
        {!text ? (
          <p className="ap-muted ap-small">Reading the versions…</p>
        ) : text.error ? (
          <p className="ap-error ap-small">{errorText(text.error)}</p>
        ) : before || !v.live ? (
          // Against the live version, read as "what restoring it would change": the live text, then this one.
          <Diff
            before={against === "previous" ? (text.before ?? "") : text.live!}
            after={text.v!}
          />
        ) : (
          <div className="lv-ver-text">
            <NoteBody note={text.v!} />
          </div>
        )}
      </Modal>
    </div>
  );
}

/**
 * Every version of a note the reader may read, newest first: who made it (an edit by a person, or a rewrite from
 * runs), why, and when; one opens to what it changed, and one that can be changed may be put back from there. A
 * note always has its first version: where its history can't be read, the note itself is that one.
 */
function History({
  sel,
  l,
  canEdit,
  onRestore,
}: {
  sel: Selection;
  l: Lesson;
  canEdit: boolean;
  onRestore: (id: string, text: string, v: number) => Promise<void>;
}) {
  const path = [
    "advice",
    l.space === "mine" ? "mine" : "team",
    l.category,
    l.situation,
  ];
  const key = JSON.stringify([
    sel.org,
    sel.team,
    sel.branch,
    path,
    l.owner,
    l.note_id,
  ]);
  const [got, setGot] = useState<{ key: string; v: DocVersion[] } | null>(null);
  const [open, setOpen] = useState<number | null>(null);
  useEffect(() => {
    let live = true;
    browse<{ history?: DocVersion[] }>({ op: "ls", path }, sel).then(
      (r) => live && setGot({ key, v: r.history ?? [] }),
      () => live && setGot({ key, v: [] }),
    );
    return () => {
      live = false;
    };
  }, [key]);
  const cur = got?.key === key ? got : null;
  if (!cur) return <p className="ap-muted lv-pad">Reading its versions…</p>;
  const read = cur.v.length
    ? cur.v
    : [{ episode_id: l.note_id, occurred_at: l.learned_at, title: "" }];
  const edits = l.edits ?? [];
  const f = l.learned_from;
  const repo = seededRepo(l);
  const versions: Version[] = read.map((v, i) => {
    const n = read.length - i;
    const e = editOf(edits, v.occurred_at);
    // A version's text names it: one put back is the version it restores.
    const restoredV =
      e?.kind === "restored" && e.from && e.from !== v.episode_id
        ? read.findIndex((x) => x.episode_id === e.from)
        : -1;
    const what = e
      ? `${EDIT_VERB[e.kind] ?? "Edited"}${restoredV >= 0 ? ` v${read.length - restoredV}` : ""}${e.kind === "shared" && e.from ? ` from ${personLabel(e.from)}` : ""}`
      : n === 1
        ? repo
          ? `Compiled from ${repo}'s docs`
          : l.written_by && !f.runs
            ? "Written by an admin"
            : "Learned from runs"
        : repo && !f.runs
          ? `Recompiled from ${repo}'s docs`
          : "Improved from runs";
    return {
      id: v.episode_id,
      at: v.occurred_at,
      n,
      live: i === 0,
      what,
      by: e?.by,
      summary:
        e?.summary ||
        (!e && n === 1 && f.runs
          ? `From ${plural(f.runs, "run")}${f.right + f.wrong ? ` · ${f.right} went well, ${f.wrong} went wrong` : ""}`
          : undefined),
    };
  });
  const opened = open != null ? versions[open] : undefined;
  return (
    <>
      <ol className="lv-timeline">
        {versions.map((v, i) => (
          <li key={v.id} className={v.live ? "live" : undefined}>
            <span className="lv-tl-dot" aria-hidden />
            <button
              className="lv-tl-body lv-tl-open"
              onClick={() => setOpen(i)}
              title="See what it changed"
            >
              <div className="lv-tl-head">
                <span className="lv-tl-what">
                  {v.what}
                  {v.by ? (
                    <>
                      {" "}
                      by <Person id={v.by} />
                    </>
                  ) : null}
                </span>
                <span className="lv-ver">v{v.n}</span>
                {v.live && <span className="lv-chip lv-chip-ok">Live</span>}
                <span className="lv-tl-when ap-muted" title={when(v.at)}>
                  {ago(v.at)}
                </span>
              </div>
              {v.summary && <p className="lv-tl-sum ap-muted">{v.summary}</p>}
            </button>
          </li>
        ))}
      </ol>
      {versions.length === 1 && (
        <p className="ap-muted ap-small lv-pad">
          Each time it is learned again or edited, the new version shows here
          with what it changed.
        </p>
      )}
      {opened && (
        <VersionModal
          sel={sel}
          v={opened}
          before={versions[open! + 1]}
          live={versions[0]!}
          canEdit={canEdit}
          onRestore={onRestore}
          onClose={() => setOpen(null)}
        />
      )}
    </>
  );
}

/** A note changed as text: its markdown, why it was changed, saved as its next version; or taken out. */
function Editor({
  l,
  next,
  mine,
  review,
  onSave,
  onRatify,
  onDelete,
  onCancel,
  onAtlas,
}: {
  l: Lesson;
  next: number;
  mine: boolean;
  /** Reviewed before ratifying: fixed as needed, then ratified (`onRatify`) rather than saved. */
  review: boolean;
  onSave: (text: string, summary: string) => Promise<void>;
  onRatify: (text: string, summary: string, changed: boolean) => Promise<void>;
  onDelete: () => Promise<void>;
  onCancel: () => void;
  /** Atlas's rewrite of the text as asked (`/admin {op: "atlas_edit"}`). */
  onAtlas: (text: string, instruction: string) => Promise<AtlasEdit>;
}) {
  const start = plain(l.lesson ?? "");
  const [text, setText] = useState(start);
  const [summary, setSummary] = useState("");
  // Atlas's last change, until it is saved or undone: the text before it, what it said it changed, the summary it
  // wrote (kept only while the person hasn't changed it), and whether its changes show.
  const [atlas, setAtlas] = useState<{
    before: string;
    said: string;
    summary: string;
    show: boolean;
  } | null>(null);
  const askAtlas = async (instruction: string): Promise<string | null> => {
    try {
      const r = await onAtlas(text.trim(), instruction);
      if (r.text.trim() === text.trim())
        return r.summary ? `Atlas changed nothing: ${r.summary}` : "Atlas changed nothing.";
      const said = r.summary || "Atlas edited the text";
      const sum = `Edited with Atlas: ${said.charAt(0).toUpperCase()}${said.slice(1)}`;
      setAtlas({ before: text, said, summary: sum, show: true });
      if (!summary.trim()) setSummary(sum);
      setText(r.text.trim());
      return null;
    } catch (e) {
      return errorText(e);
    }
  };
  const undoAtlas = () => {
    if (!atlas) return;
    setText(atlas.before);
    if (summary === atlas.summary) setSummary("");
    setAtlas(null);
  };
  const [busy, setBusy] = useState<"save" | "delete" | "ratify" | null>(null);
  const [sure, setSure] = useState(false);
  const changed = text.trim() !== start;
  const lines = changed
    ? diffLines(start, text.trim()).filter((r) => r.op !== " ").length
    : 0;
  const run = async (
    what: "save" | "delete" | "ratify",
    f: () => Promise<void>,
  ) => {
    setBusy(what);
    try {
      await f();
    } finally {
      setBusy(null);
    }
  };
  return (
    <div
      className={`lv-edit${review ? " lv-edit-review" : ""}`}
      role="region"
      aria-label={review ? "Review before ratifying" : "Edit this note"}
    >
      {review ? (
        <div className="lv-edit-banner">
          <strong>Review before ratifying</strong>
          <span>
            Fix anything wrong, then ratify. Agents prefer ratified advice.
          </span>
        </div>
      ) : (
        <p className="ap-muted ap-small">
          {mine
            ? "Your own advice, as agents read it. Saving makes a new version; the runs it learns from next may rewrite it."
            : "The team's advice, as agents read it. Saving makes a new version, kept as written: learning no longer rewrites it."}
        </p>
      )}
      {atlas && (
        <div className="lv-atlas-said" role="status">
          <span>
            <span aria-hidden className="lv-atlas-mark">
              Λ
            </span>{" "}
            {atlas.said.charAt(0).toUpperCase() + atlas.said.slice(1)}. Review,
            then save.
          </span>
          <span className="lv-atlas-acts">
            <button
              className="ap-link"
              onClick={() => setAtlas({ ...atlas, show: !atlas.show })}
            >
              {atlas.show ? "Hide changes" : "Show changes"}
            </button>
            <button className="ap-link" onClick={undoAtlas}>
              Undo
            </button>
          </span>
        </div>
      )}
      <div className="lv-edit-box">
        <AtlasAsk locked={atlas !== null} onAsk={askAtlas} />
        {atlas?.show ? (
          <div
            className="lv-edit-text lv-atlas-diff"
            role="button"
            tabIndex={0}
            title="Click to edit"
            aria-label="Atlas's changes: click to edit"
            onClick={() => setAtlas({ ...atlas, show: false })}
            onKeyDown={(e) => {
              if (e.key === "Enter") setAtlas({ ...atlas, show: false });
            }}
          >
            {diffWords(atlas.before.trim(), text.trim()).map((d, i) =>
              d.op === "-" ? (
                <del key={i}>{d.text}</del>
              ) : d.op === "+" ? (
                <ins key={i}>{d.text}</ins>
              ) : (
                <span key={i}>{d.text}</span>
              ),
            )}
          </div>
        ) : (
          <textarea
            className="lv-edit-text"
            value={text}
            onChange={(e) => setText(e.target.value)}
            spellCheck={false}
            aria-label="The note's markdown"
            rows={Math.min(24, Math.max(10, text.split("\n").length + 2))}
          />
        )}
      </div>
      <label className="lv-edit-sum">
        <span>Summary</span>
        <input
          value={summary}
          onChange={(e) => setSummary(e.target.value)}
          placeholder="What changed, and why"
          maxLength={200}
        />
      </label>
      <div className="lv-edit-bar">
        {sure ? (
          <span className="lv-edit-sure">
            {mine
              ? "Take your note out?"
              : "Stop serving this note to the team?"}{" "}
            <button
              className="ap-btn2 lv-danger"
              disabled={busy !== null}
              onClick={() => run("delete", onDelete)}
            >
              {busy === "delete" ? "Removing…" : "Remove"}
            </button>{" "}
            <button className="ap-link" onClick={() => setSure(false)}>
              Keep
            </button>
          </span>
        ) : (
          <button className="ap-link lv-danger" onClick={() => setSure(true)}>
            Delete
          </button>
        )}
        <span className="lv-edit-right">
          <span className="ap-muted ap-small">
            {!changed
              ? "No changes yet"
              : atlas
                ? "Unsaved changes"
                : `${plural(lines, "line")} changed`}
          </span>
          <button
            className="ap-btn2"
            onClick={onCancel}
            disabled={busy !== null}
          >
            Cancel
          </button>
          {review ? (
            <button
              className="ap-btn lv-ratify"
              disabled={!text.trim() || busy !== null}
              onClick={() =>
                run("ratify", () =>
                  onRatify(text.trim(), summary.trim(), changed),
                )
              }
            >
              <span aria-hidden>✓</span>{" "}
              {busy === "ratify" ? "Ratifying…" : "Ratify"}
            </button>
          ) : (
            <button
              className="ap-btn"
              disabled={!changed || !text.trim() || busy !== null}
              onClick={() =>
                run("save", () => onSave(text.trim(), summary.trim()))
              }
            >
              {busy === "save" ? "Saving…" : `Save as v${next}`}
            </button>
          )}
        </span>
      </div>
    </div>
  );
}

/** Each session the note was served in. */
function Served({
  l,
  me,
  days,
  onTrace,
}: {
  l: Lesson;
  me: string;
  days: number | null;
  onTrace: (id: string) => void;
}) {
  const s = l.served_in;
  const rows = s.trail;
  const left = s.more + (s.cut ?? 0);
  return (
    <div className="lv-served">
      {rows.length ? (
        <SessionTable
          rows={rows.map((r) => ({
            id: r.id,
            question: r.question,
            user: r.user,
            at: r.at,
            aside:
              good(r.outcome) === true
                ? "went well"
                : good(r.outcome) === false
                  ? "went wrong"
                  : r.outcome === "open"
                    ? "still open"
                    : undefined,
            chip:
              r.helped === true ? (
                <span className="lv-chip lv-chip-ok">Helped</span>
              ) : r.helped === false ? (
                <span className="lv-chip">
                  {r.applied ? "Applied, didn't help" : "Didn't help"}
                </span>
              ) : r.applied ? (
                <span className="lv-chip">Applied</span>
              ) : undefined,
          }))}
          me={me}
          chip="Helped"
          onTrace={onTrace}
        />
      ) : (
        <p className="ap-muted lv-pad">
          {days && s.sessions === 0
            ? `Not served in the last ${days} days.`
            : l.space === "mine"
              ? "Not handed yet: it will be the next time this kind of task starts."
              : "Not handed yet: agents get it the next time someone starts this kind of task."}
        </p>
      )}
      {(left > 0 || s.hidden > 0) && (
        <p className="ap-muted ap-small lv-pad">
          {left > 0 ? `+ ${plural(left, "older session")}` : ""}
          {left > 0 && s.hidden > 0 ? " · " : ""}
          {s.hidden > 0
            ? `${plural(s.hidden, "session")} by other people (counted, not listed)`
            : ""}
        </p>
      )}
    </div>
  );
}

/** Who said how a run went, as the Learned from table's "Graded by" names it. */
const GRADER: Record<SaidBy, string> = {
  person: "Person",
  pr: "Its PR",
  reward: "Reward",
  judge: "Model",
  none: "—",
  unknown: "—",
};

/** How a run went, as a chip: went well, went wrong, still open, or unclear. */
function OutcomeChip({ outcome }: { outcome: Outcome }) {
  const g = good(outcome);
  return <WentChip went={g ?? (outcome === "open" ? "open" : null)} />;
}

/** The runs a note was learned from, as a table: the request, whose, how it went, who said so, and when. */
function LearnedFrom({
  l,
  me,
  days,
  onTrace,
}: {
  l: Lesson;
  me: string;
  days: number | null;
  onTrace: (id: string) => void;
}) {
  const f = l.learned_from;
  const rows = f.trail;
  const left = f.more + (f.cut ?? 0);
  return (
    <div className="lv-served">
      {rows.length ? (
        <SessionTable
          rows={rows.map((r) => ({
            id: r.id,
            question: r.question,
            user: r.user,
            at: r.at,
            aside:
              r.runs > 1
                ? `${r.right} right, ${r.wrong} wrong of ${r.runs} requests`
                : undefined,
            chip: <OutcomeChip outcome={r.outcome} />,
            gradedBy: GRADER[r.by] ?? "—",
          }))}
          me={me}
          chip="Outcome"
          onTrace={onTrace}
        />
      ) : (
        <p className="ap-muted lv-pad">
          {days
            ? `No runs in the last ${days} days.`
            : "No runs left in the log."}
        </p>
      )}
      {(left > 0 || f.hidden > 0) && (
        <p className="ap-muted ap-small lv-pad">
          {plural(f.runs, "run")} in total.
          {left > 0
            ? ` ${plural(left, "older run")} ${left === 1 ? "is" : "are"} counted but not listed.`
            : ""}
          {f.hidden > 0
            ? ` ${plural(f.hidden, "run")} by other people ${f.hidden === 1 ? "is" : "are"} counted, not listed.`
            : ""}
        </p>
      )}
    </div>
  );
}

type DetailTab = "overview" | "served" | "learned" | "history";

function Detail({
  sel,
  l: listed,
  me,
  admin,
  days,
  person,
  onTrace,
  onBack,
  onClose,
  onChanged,
}: {
  sel: Selection;
  l: Lesson;
  me: string;
  admin: boolean;
  days: number | null;
  person: string;
  onTrace: (id: string) => void;
  onBack: () => void;
  /** Closes the note, back to the list alone. */
  onClose: () => void;
  onChanged: () => void;
}) {
  const id = lessonId(listed);
  const [tab, setTab] = useState<DetailTab>("overview");
  const [review, setReview] = useState(false);
  const [busy, setBusy] = useState(false);
  const [said, setSaid] = useState<{ text: string; error?: boolean } | null>(
    null,
  );
  const [whole, setWhole] = useState<{ id: string; l?: Lesson } | null>(null);
  const [editing, setEditing] = useState(false);
  const [versions, setVersions] = useState<number | null>(null);
  const [rev, setRev] = useState(0);
  useEffect(() => {
    setTab("overview");
    setReview(false);
    setEditing(false);
    setSaid(null);
  }, [id]);
  useEffect(() => {
    let live = true;
    // The lesson whole: every trail entry it lists, read as the list reads it.
    call<Lessons>(sel, "lessons", {
      key: listed.key,
      limit: 50,
      ...scoped(days, person),
    }).then(
      (w) =>
        live &&
        setWhole({
          id,
          l: w.lessons.find(
            (x) => x.key === listed.key && x.owner === listed.owner,
          ),
        }),
      () => live && setWhole({ id }),
    );
    return () => {
      live = false;
    };
  }, [id, days, person, rev]);
  const l = (whole?.id === id && whole.l) || listed;
  const mine = l.space === "mine";
  const ratified = !!(l.ratified ?? l.evidence?.ratified);
  const f = l.learned_from;
  const s = l.served_in;
  const own = mine && !!l.owner && same(l.owner, me);
  // Who may change it: its owner, their own; an org admin, the team's.
  const canEdit = mine ? own : admin;
  const path = ["advice", mine ? "mine" : "team", l.category, l.situation];
  useEffect(() => {
    if (!editing && !review) return;
    let live = true;
    browse<{ history?: DocVersion[] }>({ op: "ls", path }, sel).then(
      (r) => live && setVersions(r.history?.length ?? 1),
      () => live && setVersions(null),
    );
    return () => {
      live = false;
    };
  }, [editing, review, l.note_id]);
  /** A change sent: said, and read again once it is written (now, or by the writer within a minute). */
  const done = (r: { queued?: string }, text: string) => {
    setSaid({
      text: r.queued ? `${text}: it applies within a minute.` : `${text}.`,
    });
    const again = () => {
      setRev((x) => x + 1);
      onChanged();
    };
    if (r.queued) setTimeout(again, 45_000);
    else again();
  };
  const send = async (body: Record<string, unknown>, text: string) => {
    setSaid(null);
    try {
      done(
        await call<{ queued?: string }>(
          { org: sel.org, team: sel.team },
          "admin",
          body,
        ),
        text,
      );
      return true;
    } catch (e) {
      setSaid({ text: errorText(e), error: true });
      return false;
    }
  };
  /** The note written as `note` (with why), as its next version: the owner's own, or the team's by an admin. */
  const write = (
    note: string | null,
    extra: Record<string, unknown>,
    text: string,
  ) =>
    send(
      mine
        ? {
            op: "edit_own_advice",
            category: l.category,
            situation: l.situation,
            ...(note ? { note } : {}),
            ...extra,
          }
        : {
            op: "write_advice",
            category: l.category,
            situation: l.situation,
            when: l.when,
            note,
            label: l.written_by?.label || "edited by an admin",
            ...extra,
          },
      text,
    );
  const save = async (note: string, summary: string) => {
    if (await write(note, { summary }, "Saved")) setEditing(false);
  };
  const remove = async () => {
    const ok = mine
      ? await write(null, { summary: "Removed" }, "Removed")
      : await send(
          { op: "hold_advice", keys: [l.key], hold: true },
          "Held: no longer served to the team",
        );
    if (ok) setEditing(false);
  };
  const restore = async (episode: string, text: string, v: number) => {
    await write(
      text,
      { restored: episode, summary: `Restored v${v}` },
      `Restored v${v}`,
    );
  };
  /** Reviewed and ratified: the team note as it is, or as the admin fixed it (written as theirs, which ratifies it). */
  const ratifyAs = async (note: string, summary: string, changed: boolean) => {
    if (!changed) await ratify(true);
    else if (await write(note, { summary }, "Fixed and ratified"))
      setReview(false);
  };
  // An admin's to ratify: a note on the list Serving waits on (`needsReview`: a team note served in the window,
  // neither ratified nor held), and no other.
  const toRatify = admin && needsReview(l);
  const ratify = async (on: boolean) => {
    setBusy(true);
    try {
      const r = await call<{ queued?: string }>(
        { org: sel.org, team: sel.team },
        "admin",
        {
          op: "ratify_advice",
          keys: [l.key],
          ratify: on,
        },
      );
      setReview(false);
      done(r, on ? "Ratified for the team" : "Ratification withdrawn");
    } catch (e) {
      setSaid({ text: errorText(e), error: true });
    } finally {
      setBusy(false);
    }
  };
  const repo = seededRepo(l);
  const from = repo
    ? `Compiled from ${repo}'s docs`
    : mine
      ? `Learned from ${l.owner && !same(l.owner, me) ? personLabel(l.owner) : "you"}`
      : f.people > 0
        ? `Learned from ${plural(f.people, "person", "people")}`
        : "Learned from the team";
  const tabs: [DetailTab, string, number | null][] = [
    ["overview", "Overview", null],
    ["served", "Served", s.sessions],
    ["learned", "Learned from", repo && !f.runs ? null : f.runs],
    ["history", "History", null],
  ];
  return (
    <article className="lv-detail" aria-label={l.situation}>
      <button className="ap-link lv-back" onClick={onBack}>
        ← All advice
      </button>
      <div className="lv-head">
        <h2>{l.situation || l.title}</h2>
        {!editing && !review && (
          <>
            {/* A vote names a note by its key, which is a person's own only to them (`advice:mine:<key>`): none
                on another person's own note. */}
            {(!mine || own) && <Vote key={l.note_id} sel={sel} target={`advice:${l.key}`} votes={l.votes} />}
            {canEdit && (
              <button className="lv-ghost" onClick={() => setEditing(true)}>
                <Icon name="edit" size={14} /> Edit
              </button>
            )}
            {toRatify ? (
              <button className="lv-cta" onClick={() => setReview(true)}>
                Review to ratify <span aria-hidden>→</span>
              </button>
            ) : !mine && ratified ? (
              <span className="lv-chip lv-chip-ok lv-head-chip">
                ✓ Ratified
              </span>
            ) : null}
          </>
        )}
        <CloseButton onClose={onClose} />
      </div>
      {l.title && l.title !== l.situation && (
        <p className="lv-sub">{inline(l.title)}</p>
      )}
      <div className="lv-by">
        {mine && l.owner ? (
          <Avatar id={l.owner} />
        ) : (
          <span className="lv-tag lv-tag-team">Team</span>
        )}
        <span>
          {l.written_by ? `Written by an admin: ${l.written_by.label}` : from}
        </span>
        <span className="ap-muted">·</span>
        <span className="ap-muted" title={when(l.learned_at)}>
          {repo ? "compiled" : l.written_by ? "written" : "learned"}{" "}
          {ago(l.learned_at)}
        </span>
        <span className="ap-muted">·</span>
        <span className="ap-muted">{l.category}</span>
      </div>
      {admin && !mine && ratified && !editing && !review && (
        <p className="ap-small">
          <button
            className="ap-link"
            disabled={busy}
            onClick={() => ratify(false)}
          >
            Withdraw ratification
          </button>
        </p>
      )}
      {said && (
        <p className={said.error ? "ap-error" : "ap-said"} role="status">
          {said.text}
        </p>
      )}
      {(editing || review) && (
        <Editor
          key={`${l.note_id}${review ? "r" : "e"}`}
          l={l}
          next={(versions ?? 1) + 1}
          mine={mine}
          review={review}
          onSave={save}
          onRatify={ratifyAs}
          onDelete={remove}
          onCancel={() => {
            setEditing(false);
            setReview(false);
          }}
          onAtlas={(text, instruction) =>
            call<AtlasEdit>({ org: sel.org, team: sel.team }, "admin", {
              op: "atlas_edit",
              kind: "advice",
              text,
              instruction,
            })
          }
        />
      )}
      {!editing && !review && (
        <>
          <div className="lv-tabs" role="tablist">
            {tabs.map(([t, label, n]) => (
              <button
                key={t}
                role="tab"
                aria-selected={tab === t}
                className={`lv-tab${tab === t ? " on" : ""}`}
                onClick={() => setTab(t)}
              >
                {label}
                {n != null && <span className="lv-tab-n">{n}</span>}
              </button>
            ))}
          </div>
          <div className="lv-panel" role="tabpanel">
            {tab === "overview" && (
              <>
                <Overview key={id} l={l} />
                <NoteActivity sel={sel} l={l} person={person} />
              </>
            )}
            {tab === "learned" && repo && (
              <CompiledFrom key={id} sel={sel} l={l} repo={repo} me={me} />
            )}
            {tab === "learned" && (!repo || f.runs > 0) && (
              <LearnedFrom l={l} me={me} days={days} onTrace={onTrace} />
            )}
            {tab === "served" && (
              <Served l={l} me={me} days={days} onTrace={onTrace} />
            )}
            {tab === "history" && (
              <History
                key={l.note_id}
                sel={sel}
                l={l}
                canEdit={canEdit}
                onRestore={restore}
              />
            )}
          </div>
        </>
      )}
    </article>
  );
}

/**
 * The space a page keeps under the split: the bottom padding, border and margin of it and of everything it sits in,
 * and whatever follows it there.
 */
/**
 * Advice: every lesson the reader may read, filtered by whose (`?show=`: `team`, `mine`, or for an admin a person),
 * as a list to search, sort and filter (`?filter=`: `review` for Needs review, as Home's "wait for ratifying" opens
 * it, or another of Serving's choices); the one picked (`#/learned/<lessonId>`) opens beside it, and with none
 * picked the list is the page.
 */
export function Learned({
  sel,
  admin,
  lesson,
  onLesson,
  onClose,
  onTrace,
}: {
  sel: Selection;
  /** The org's admin: may pick a person whose own lessons stand in for theirs, and ratify team notes. */
  admin: boolean;
  /** The lesson the link names. */
  lesson?: string;
  onLesson: (id: string) => void;
  /** Closes the lesson open, back to the list alone (`#/advice`). */
  onClose: () => void;
  /** Opens a run's or session's transcript. */
  onTrace: (id: string) => void;
}) {
  const [n, setN] = useState(0);
  const { range, setRange, days, person } = useAdviceScope(admin);
  const [show, setShow] = useOption("show");
  const showAs = show === "mine" && person ? person : show;
  const [query, setQuery] = useState("");
  const [sort, setSort] = useState<SortBy>("helpful");
  const [desc, setDesc] = useState(true);
  const [filter, setFilter] = useChoice<Filter>("filter", FILTER_IDS, "all");
  // Narrow, a picked lesson takes the page; its back button returns to the list until another is picked.
  const [listOnly, setListOnly] = useState(false);
  useEffect(() => setListOnly(false), [lesson]);
  // The view; `n` reads it again (after a change), the last read kept on screen until the new one comes.
  const view = JSON.stringify([
    sel.org,
    sel.team,
    sel.branch,
    show,
    days,
    person,
  ]);
  const key = `${view}#${n}`;
  // The view's lessons in one read (the engine works every lesson out for a read and pages only cut what it sends,
  // so pages read one after another cost a round trip each for nothing); the last read stays on screen meanwhile.
  const [got, setGot] = useState<{
    key: string;
    data?: Lessons;
    error?: unknown;
    done: boolean;
  } | null>(null);
  useEffect(() => {
    let live = true;
    const ask = (after?: string) =>
      call<Lessons>(sel, "lessons", {
        trail: 1,
        // Without each lesson's text: the list doesn't show it, and it is most of a long list's bytes. The lesson
        // picked is read with it (below).
        light: true,
        ...(after ? { after } : {}),
        ...scoped(days, person),
        ...(showAs ? { show: showAs } : {}),
      });
    (async () => {
      try {
        // An engine that pages anyway (`next`): every page is read before any is drawn, so the list shows once.
        let data = await ask();
        while (live && data.next) {
          const page = await ask(data.next);
          data = {
            ...data,
            lessons: [...data.lessons, ...page.lessons],
            next: page.next,
          };
        }
        if (live) setGot({ key, data, done: true });
      } catch (error) {
        if (live)
          setGot((g) =>
            g?.key.startsWith(`${view}#`) && g.data
              ? { ...g, key, done: true }
              : { key, error, done: true },
          );
      }
    })();
    return () => {
      live = false;
    };
  }, [key]);
  const cur =
    got && got.key.slice(0, got.key.lastIndexOf("#")) === view ? got : null;
  const v = cur?.data;
  const me = v?.reader.user ?? "";
  const all = useMemo(() => v?.lessons ?? [], [v]);

  const list = useMemo(() => {
    const q = query.trim().toLowerCase();
    const kept = all.filter(
      (l) =>
        (filter === "all" ||
          (filter === "review" && needsReview(l)) ||
          (filter === "ratified" &&
            l.space === "team" &&
            !!(l.ratified ?? l.evidence?.ratified)) ||
          (filter === "unserved" && l.served_in.sessions === 0) ||
          (filter === "served" && l.served_in.sessions > 0) ||
          (filter === "held" && (l.status === "held" || !!l.held))) &&
        (!q ||
          `${l.situation} ${l.title} ${l.category} ${l.when} ${l.owner ?? ""}`
            .toLowerCase()
            .includes(q)),
    );
    // Highest first; the newest breaks a tie.
    const by: Record<SortBy, (a: Lesson, b: Lesson) => number> = {
      newest: (a, b) => b.learned_at - a.learned_at,
      served: (a, b) => b.served_in.sessions - a.served_in.sessions,
      helpful: (a, b) =>
        helpedShare(b) - helpedShare(a) ||
        net(b) - net(a) ||
        b.served_in.sessions - a.served_in.sessions,
    };
    const way = desc ? 1 : -1;
    return [...kept].sort(
      (a, b) => way * by[sort](a, b) || b.learned_at - a.learned_at,
    );
  }, [all, query, filter, sort, desc]);

  // A link names a person's own note by its key and owner; the search knows only its key (`mine:<key>`): the reader's.
  const picked = lesson
    ? (all.find((l) => lessonId(l) === lesson) ??
      all.find((l) => l.key === lesson && same(l.owner, me)) ??
      all.find((l) => l.key === lesson))
    : undefined;
  const open = !!picked && !listOnly;
  // What each advice card says beside an open note (Metadata).
  const adviceMeta = useCardMeta("advice", ADVICE_FIELDS, ADVICE_FIELDS.map((f) => f.id));
  // The lesson picked with its text: read on its own when the list came without it (an engine that reads lists light).
  const [whole, setWhole] = useState<{ id: string; at: Lesson; l: Lesson } | null>(null);
  useEffect(() => {
    if (!picked || picked.lesson != null) return;
    let live = true;
    call<Lessons>(sel, "lessons", {
      key: picked.key,
      trail: 1,
      ...scoped(days, person),
      ...(showAs ? { show: showAs } : {}),
    }).then(
      (w) => {
        const got = w.lessons.find((x) => x.key === picked.key && same(x.owner, picked.owner));
        if (live) setWhole({ id: lessonId(picked), at: picked, l: { ...picked, ...(got ?? {}), lesson: got?.lesson ?? "" } });
      },
      () => live && setWhole({ id: lessonId(picked), at: picked, l: { ...picked, lesson: "" } }),
    );
    return () => {
      live = false;
    };
  }, [picked]);
  const shownLesson =
    picked && picked.lesson != null ? picked : whole && whole.at === picked ? whole.l : undefined;

  const groups = v?.groups ?? [];
  const whose = (owner: string | null) =>
    !show ||
    (show === "team"
      ? owner === null
      : owner !== null && same(owner, show === "mine" ? person || me : show));
  const totals = groups
    .filter((g) => whose(g.owner))
    .reduce(
      (t, g) => ({
        lessons: t.lessons + g.lessons,
        runs: t.runs + g.runs,
        sessions: t.sessions + g.sessions,
        helped: t.helped + g.helped,
      }),
      { lessons: 0, runs: 0, sessions: 0, helped: 0 },
    );
  const review = all.filter(needsReview).length;
  // Whose a team note is, as its row says it: the team picked, or the org.
  const orgName = useOrgLabel(sel.org);
  const teamName = sel.team || orgName;
  const split = useRef<HTMLDivElement>(null);
  useFill(
    split,
    !!v && !cur?.error && (groups.some((g) => g.lessons > 0) || all.length > 0),
  );
  const span = days ? `in ${days} days` : "in all";

  const tooOld =
    cur?.error instanceof ApiError &&
    (cur.error.status === 404 || /unknown op/i.test(errorText(cur.error)))
      ? "This deployment's engine predates lessons: they show once the engine is updated."
      : null;

  // The search and filter: over the tiles, and beside an open note over the list's column alone.
  const bar = (
          <ListBar open={open} title="Advice">
            <SearchBox value={query} onChange={setQuery} label="Search advice" />
            <AdviceFilter
              sort={sort}
              setSort={setSort}
              desc={desc}
              setDesc={setDesc}
              filter={filter}
              setFilter={setFilter}
              show={show}
              setShow={setShow}
              range={range}
              setRange={setRange}
              meta={adviceMeta}
            />
          </ListBar>
  );

  return (
    <div className="studio ap lr ad">
      <header className="lv-top">
        <div>
          <h1>Advice</h1>
          <p className="ap-muted">
            Lessons learned from how your team&apos;s sessions went, handed to
            agents when a similar request comes up.
          </p>
        </div>
      </header>
      {cur?.error ? (
        <p className="ap-pad ap-error" role="alert">
          {tooOld ?? errorText(cur.error)}{" "}
          {!tooOld && (
            <button className="ap-btn2" onClick={() => setN((x) => x + 1)}>
              Try again
            </button>
          )}
        </p>
      ) : !v ? (
        <p className="ap-pad ap-muted">Reading what it learned…</p>
      ) : !groups.some((g) => g.lessons > 0) && !all.length ? (
        <div className="lr-list">
          <Empty filtered={false} />
        </div>
      ) : (
        <>
          {!open && bar}
          <MetaStyle page="advice" meta={adviceMeta} />
          <dl className="lv-tiles">
            <div>
              <dt>Served</dt>
              <dd>
                {totals.sessions.toLocaleString()}{" "}
                <small>sessions {span}</small>
              </dd>
            </div>
            <div>
              <dt>Advice learned</dt>
              <dd>
                {totals.lessons.toLocaleString()}{" "}
                <small>from {totals.runs.toLocaleString()} runs</small>
              </dd>
            </div>
            <TileFilter
              label="Needs review"
              on={filter === "review"}
              toggle={() => setFilter(filter === "review" ? "all" : "review")}
            >
              {cur?.done ? review.toLocaleString() : "…"}{" "}
              <small>advice to ratify</small>
            </TileFilter>
          </dl>
          <div
            ref={split}
            className={splitClass(!!picked, open)}
          >
            <SplitResizer />
            <aside className="lv-list lv-cols-advice" aria-label="Advice" data-meta-page="advice">
              {open && bar}
              {list.length ? <AdviceHead /> : null}
              {list.length ? (
                <ul className="lv-items">
                  {list.map((l) => (
                    <ListItem
                      key={lessonId(l)}
                      l={l}
                      me={me}
                      team={teamName}
                      on={picked === l}
                      pick={() => {
                        setListOnly(false);
                        onLesson(lessonId(l));
                      }}
                    />
                  ))}
                </ul>
              ) : (
                <p className="ap-muted lv-pad">
                  {query || filter !== "all"
                    ? "Nothing matches."
                    : "No advice in this view."}{" "}
                  {show && (
                    <button className="ap-link" onClick={() => setShow(null)}>
                      Show all
                    </button>
                  )}
                </p>
              )}
            </aside>
            {picked && !shownLesson && (
              <article className="lv-detail" aria-label={picked.situation}>
                <p className="ap-pad ap-muted">Reading…</p>
              </article>
            )}
            {shownLesson && (
              <Detail
                key={lessonId(shownLesson)}
                sel={sel}
                l={shownLesson}
                me={me}
                admin={admin}
                days={v.days ?? days}
                person={person}
                onTrace={onTrace}
                onBack={() => setListOnly(true)}
                onClose={onClose}
                onChanged={() => setN((x) => x + 1)}
              />
            )}
          </div>
        </>
      )}
    </div>
  );
}
