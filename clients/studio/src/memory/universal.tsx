// Search: one search for everything (memstore's `/search` with options). What the query names comes first, as a
// card, with an overview written from the memory (`ask_memory`); then every kind of thing it found, a group per
// kind: facts, advice, pull requests, tickets, threads, sessions, skills. A tab asks the server for its kinds
// alone, so "Code" is a full page of pull requests, not the few the first answer held.
import {
  useEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import { browse, keptSearchAll, searchAll } from "./api";
import { day, entityName, humanize } from "./format";
import { optionsOf, setOptions, subscribe } from "./hashOptions";
import { personSearch, usePeople, type Facets } from "./inspector";
import { transport } from "../transport";
import { mcp } from "./tools";
import type { Fact, Focus, Selection } from "./types";
import { EmptyState, ErrorState, Icon, Logo, Skeleton } from "./ui";
import "./vote.css";
import "./universal.css";

/** An item: one episode the search found by name or by its source text, a row of its kind. */
type Item = {
  kind: string;
  episode_id: string;
  source: string;
  source_kind?: string;
  occurred_at: number;
  title: string;
  text: string;
  score?: number;
  judged?: number;
  named?: boolean;
  /** The document it is a version of (`skills/<slug>`, `repo-skills/OWNER/REPO/<path>`), where it is one. */
  document?: string;
  /** A pull request's state, as its record says it. */
  state?: "open" | "merged" | "closed";
};

/** A fact as the search answers it: its kind, and its first episode's source. */
type FactHit = Fact & {
  kind?: "fact";
  judged?: number;
  source_kind?: string;
  source?: { episode_id: string; source: string; occurred_at: number };
  facts?: Fact[];
};

type Answer = {
  named?: Item[];
  hits?: FactHit[];
  passages?: Item[];
  groups?: string[];
  counts?: Record<string, number>;
  judged?: boolean;
  cursor?: string | null;
  partial?: { part: string; reason: string }[];
  /** From a host that doesn't pass the options on: the facts alone. */
  facts?: FactHit[];
};

/** A tab: a label, the group it heads, and the kinds it asks the server for. */
type Tab = { id: string; label: string; title: string; kinds: string[] };
const TABS: Tab[] = [
  // Its id stays "decisions": links saved with ?tab=decisions still open it.
  { id: "decisions", label: "Facts", title: "Facts", kinds: ["fact"] },
  // What the team learned to do: a section of its own, not rows after every fact, where a preview never reached it.
  { id: "advice", label: "Advice", title: "Advice", kinds: ["advice"] },
  { id: "code", label: "Code", title: "Related code", kinds: ["pr"] },
  { id: "tickets", label: "Tickets", title: "Tickets", kinds: ["ticket"] },
  {
    id: "conversations",
    label: "Conversations",
    title: "Conversations",
    kinds: ["thread"],
  },
  {
    id: "sessions",
    label: "Traces",
    title: "Traces",
    kinds: ["session"],
  },
  { id: "skills", label: "Skills", title: "Skills", kinds: ["skill"] },
];
/** Any other kind the source text names (email, meeting, …): a group of its own, which the server can't narrow to. */
const OTHER: Tab = { id: "other", label: "Other", title: "Other", kinds: [] };
const tabOf = (kind: string) =>
  TABS.find((t) => t.kinds.includes(kind)) ?? OTHER;

/** A kind's name on its badge. */
const BADGE: Record<string, [string]> = {
  fact: ["Fact"],
  advice: ["Advice"],
  pr: ["PR"],
  ticket: ["Ticket"],
  thread: ["Thread"],
  session: ["Session"],
  skill: ["Skill"],
};
/** The most items of a kind the search answers (memstore's `universal::ITEMS`): they don't page yet. */
const ITEMS = 20;
/** How many rows of each group All shows before its "Show all". */
const PREVIEW = 5;
/** Whether All is showing only some of each group. */
const preview = (shown: unknown[], tab?: Tab) => !tab && shown.length > 1;
/** Each kind's colour (the design system's `k-*`) and icon, so a list reads by kind at a glance. */
const LOOK: Record<string, [string, string]> = {
  fact: ["k-crm", "entity"],
  advice: ["k-notes", "notes"],
  pr: ["k-doc", "branch"],
  ticket: ["k-call", "doc"],
  thread: ["k-chat", "chat"],
  session: ["k-skill", "history"],
  skill: ["k-skill", "skill"],
};
const badge = (kind: string, label?: string) => {
  const [tone, icon] = LOOK[kind] ?? ["", "doc"];
  return (
    <span className={`badge us-badge ${tone}`}>
      <Icon name={icon} size={12} />
      <span className="us-badge-text">
        {label ?? BADGE[kind]?.[0] ?? humanize(kind)}
      </span>
    </span>
  );
};
/** A pull request's state, GitHub's way: its icon and word, open green, merged purple, closed red. */
const PrState = ({ state }: { state?: string }) =>
  state === "open" || state === "merged" || state === "closed" ? (
    <span className={`us-pr-state us-pr-${state}`}>
      <Icon name={`pr-${state}`} size={12} />
      {humanize(state)}
    </span>
  ) : null;

/** What a search is narrowed to, kept in the link: the tab, the dates and the person. */
type Narrow = { tab: string; from: string; to: string; person: string };

const isoDay = (d: Date) => d.toISOString().slice(0, 10);
const daysAgo = (n: number) => isoDay(new Date(Date.now() - n * 86_400_000));
/** A link's date: a day (`2026-12-01`), or a window back from today (`7d`), so a saved "Past week" keeps rolling. */
const dayOf = (v: string) => (/^\d+d$/.test(v) ? daysAgo(parseInt(v, 10)) : v);

/** Where a row opens: the page the console shows for its kind, or the thing itself where it lives outside the memory. */
type Target = { focus: Focus } | { hash: string } | { url: string };

/** A fact's subject on the Facts page (`entities/<type>/<key>`). */
const factsOf = (entity: string): Focus => {
  const i = entity.indexOf(":");
  return {
    kind: "facts",
    entity:
      i < 0
        ? ["entities", "_", entity]
        : ["entities", entity.slice(0, i), entity.slice(i + 1)],
  };
};

/**
 * Where an item opens, as the console has it (its sidebar lists Facts, Skills, Traces and Advice, not the Explorer):
 * a session's trace in Traces (its id is the answer log's entry, `?open=` there), a repository's skill on Skills, an
 * advice note on Advice; a PR, ticket or thread where it lives (GitHub, GitLab, Linear, Slack). Anything else, and a
 * session or link it can't tell, opens its episode.
 */
function targetOf(item: Item): Target {
  if (item.kind === "session") {
    const id = /:memstore:session:([A-Za-z0-9-]+)$/.exec(item.source)?.[1];
    if (id) return { hash: `#/sessions?open=${encodeURIComponent(id)}` };
  }
  if (item.kind === "skill") {
    // The Skills page keys a skill by the document it is kept as: `skills/<slug>` for a compiled one,
    // `repo-skills/OWNER/REPO/<path>` for a repository's. A server before it named the document: a repository's from
    // its source, else the list.
    if (item.document)
      return { focus: { kind: "repo-skills", skill: item.document } };
    const m = /^github:([^#\s]+)#skill\/(.+)$/.exec(item.source);
    return {
      focus: m
        ? { kind: "repo-skills", skill: `repo-skills/${m[1]}/${m[2]}` }
        : { kind: "repo-skills" },
    };
  }
  // An advice note opens on Advice by its lesson key, from the document it is kept as: `advice/<key>` is the team's
  // `<key>`, `advice-mine/<hash>/<key>` a person's own `mine:<key>`. One the server names no document for: the list.
  if (item.kind === "advice") {
    const doc = item.document ?? "";
    const mine = /^advice-mine\/[^/]+\/(.+)$/.exec(doc)?.[1];
    const lesson = doc.startsWith("advice/")
      ? doc.slice("advice/".length)
      : mine && `mine:${mine}`;
    return { focus: lesson ? { kind: "learned", lesson } : { kind: "advice" } };
  }
  const { url } = refOf(item.source);
  if (url) return { url };
  return { focus: { kind: "episode", id: item.episode_id } };
}

/** Where an outside link opens, in words: `GitHub`, `Linear`. */
const placeOf = (url: string) =>
  /github\.com/.test(url)
    ? "GitHub"
    : /gitlab\.com/.test(url)
      ? "GitLab"
      : /linear\.app/.test(url)
        ? "Linear"
        : /slack\.com/.test(url)
          ? "Slack"
          : "new tab";

/** Opens a target: a page of the Studio's, or an outside link in a new tab. */
function openTarget(t: Target, onFocus: (f: Focus) => void) {
  if ("url" in t) window.open(t.url, "_blank", "noopener,noreferrer");
  else if ("hash" in t) location.hash = t.hash;
  else onFocus(t.focus);
}

/** A pull request's or ticket's reference and link from its source (`github:owner/repo#413`). */
function refOf(source: string): { ref: string; url?: string } {
  const gh = /^(github|gitlab):([^#\s]+)#(\d+)/.exec(source);
  if (gh)
    return {
      ref: `${gh[2]} #${gh[3]}`,
      url:
        gh[1] === "gitlab"
          ? `https://gitlab.com/${gh[2]}/-/merge_requests/${gh[3]}`
          : `https://github.com/${gh[2]}/pull/${gh[3]}`,
    };
  // A Linear ticket, as its reader names it (`linear:<workspace url key>/<KEY-N>`).
  const lin = /^linear:([A-Za-z0-9_-]+)\/([A-Za-z][A-Za-z0-9]*-\d+)$/.exec(
    source,
  );
  if (lin)
    return {
      ref: lin[2] ?? source,
      url: `https://linear.app/${lin[1]}/issue/${lin[2]}`,
    };
  const slack = slackOf(source);
  if (slack) return slack;
  const i = source.indexOf(":");
  return { ref: i < 0 ? source : source.slice(i + 1) };
}

/**
 * A Slack thread's or message's link. A source that is one (`slack:https://acme.slack.com/archives/C0…/p…`) is
 * opened as it is; one that names the channel and the message (`slack:C0…:#general:1780614906.960459`,
 * `slack:<team>:thread:C0…:1780614906.960459`) only where the host names the workspace's URL.
 */
function slackOf(source: string): { ref: string; url?: string } | undefined {
  const link =
    /^slack:(https:\/\/[^/\s]+\.slack\.com\/archives\/([A-Z0-9]+)\/p\d+)/.exec(
      source,
    );
  if (link) return { ref: `slack · ${link[2] ?? ""}`, url: link[1] };
  const named =
    /^slack:(?:[^:]+:thread:)?([CGD][A-Z0-9]+):(?:#([^:]+):)?(\d+)\.(\d+)$/.exec(
      source,
    );
  if (!named) return undefined;
  const [, channel, name, secs, micros] = named;
  const base = transport().slackWorkspaceUrl?.()?.replace(/\/+$/, "");
  return {
    ref: name ? `slack · #${name}` : `slack · ${channel}`,
    url: base ? `${base}/archives/${channel}/p${secs}${micros}` : undefined,
  };
}

/**
 * An item's title as people say it: a pull request's or ticket's without the reference and state the reader adds
 * (`… (pr owner/repo#420, closed)`), and whole where the server cut it but its text's heading has it.
 */
function titleOf(item: Item): string {
  const strip = (t: string) =>
    t
      .replace(/\s*\((?:pr|issue|ticket)\s[^)]*(?:\)|…)?\s*$/i, "")
      .replace(/…$/, "")
      .trim();
  const heading = /^#\s+(.+)$/m.exec(item.text)?.[1];
  // Cut short by the server inside the title itself, not only inside the reference it ends with.
  const cut =
    item.title.trim().endsWith("…") &&
    !/\((?:pr|issue|ticket)\s/i.test(item.title);
  const title = strip(item.title);
  if (heading && strip(heading).startsWith(title)) return strip(heading);
  return cut && !title.endsWith("…") ? `${title}…` : title;
}

/** The best-matching text as a quote: plain words, without the heading, the byline, markdown or HTML, cut at a word. */
function quoteOf(text: string, max = 220): string {
  const plain = text
    .split("\n")
    .filter(
      (l) => !/^\s*#\s/.test(l) && !/^\s*By\s+\S+\s+·\s+https?:\/\//.test(l),
    )
    .join(" ")
    .replace(/<[^>]+>/g, " ")
    .replace(/^#+\s+|\s#+\s+/g, " ")
    .replace(/\*\*|__|`/g, "")
    .replace(/\s*\|[\s|-]*/g, " · ")
    .replace(/^ · | · $/g, "")
    .replace(/(^|\s)[-*]\s+/g, "$1")
    .replace(/\s+/g, " ")
    .trim();
  // The best-matching part can start inside a word: start at the next one.
  const start = /^[a-z]/.test(plain) ? plain.indexOf(" ") + 1 : 0;
  const quote = start > 0 && start < 40 ? `…${plain.slice(start)}` : plain;
  if (quote.length <= max) return quote;
  const cut = quote.slice(0, max);
  return `${cut.slice(0, Math.max(cut.lastIndexOf(" "), max - 30)).trim()}…`;
}

/** One state of a load. */
type State<T> =
  | { status: "loading" }
  | { status: "error"; message: string }
  | { status: "ok"; data: T };

function useAnswer(
  query: string,
  options: Record<string, unknown> | null,
  sel: Selection,
): State<Answer> {
  const key = JSON.stringify([query, options, sel.org, sel.team, sel.branch]);
  // Each answer with the search it answers: on the render a search changes, before the effect below has run, the
  // last search's answer is never given for the new one (a list keyed by the search would take its cursor).
  const [s, setS] = useState<{ key: string; state: State<Answer> }>({
    key,
    state: { status: "loading" },
  });
  useEffect(() => {
    if (!options) return;
    const kept = keptSearchAll<Answer>(query, options, sel);
    setS({
      key,
      state: kept ? { status: "ok", data: kept } : { status: "loading" },
    });
    let live = true;
    searchAll<Answer>(query, options, sel).then(
      (data) => live && setS({ key, state: { status: "ok", data } }),
      (e: Error) =>
        live && setS({ key, state: { status: "error", message: e.message } }),
    );
    return () => {
      live = false;
    };
  }, [key]);
  if (s.key === key) return s.state;
  // Not answered yet: what this page last answered for it, or loading.
  const kept = options && keptSearchAll<Answer>(query, options, sel);
  return kept ? { status: "ok", data: kept } : { status: "loading" };
}

export function UniversalSearch({
  query,
  sel,
  onFocus,
  admin,
}: {
  query: string;
  sel: Selection;
  onFocus: (f: Focus) => void;
  admin: boolean;
}) {
  const hash = useSyncExternalStore(subscribe, () => location.hash);
  const narrow = useMemo<Narrow>(() => {
    const o = optionsOf(hash);
    return {
      tab: o.get("tab") ?? "all",
      from: o.get("from") ?? "",
      to: o.get("to") ?? "",
      person: o.get("person") ?? "",
    };
  }, [hash]);
  const setNarrow = (p: Partial<Narrow>) => {
    const n = { ...narrow, ...p };
    setOptions({
      tab: n.tab === "all" ? null : n.tab,
      from: n.from || null,
      to: n.to || null,
      person: n.person || null,
    });
  };
  const dates = {
    ...(narrow.from ? { start_date: dayOf(narrow.from) } : {}),
    ...(narrow.to ? { end_date: dayOf(narrow.to) } : {}),
  };
  const tab = TABS.find((t) => t.id === narrow.tab);
  // Every kind (for the tabs), and the tab's own kinds when one is picked. A person narrows the
  // facts alone (memstore reads one person's facts, not their other items), so neither is asked then.
  const all = useAnswer(query, narrow.person ? null : dates, sel);
  const picked = useAnswer(
    query,
    narrow.person || !tab ? null : { ...dates, kinds: tab.kinds },
    sel,
  );
  const [byPerson, setByPerson] = useState<State<Answer>>({
    status: "loading",
  });
  useEffect(() => {
    if (!narrow.person) return;
    setByPerson({ status: "loading" });
    let live = true;
    const f: Facets = {
      from: dayOf(narrow.from),
      to: dayOf(narrow.to),
      kinds: [],
      type: "",
      newest: false,
      person: narrow.person,
    };
    personSearch(query, f, sel).then(
      (r) =>
        live &&
        setByPerson({
          status: "ok",
          data: { hits: r.facts, groups: ["fact"] },
        }),
      (e: Error) =>
        live && setByPerson({ status: "error", message: e.message }),
    );
    return () => {
      live = false;
    };
  }, [query, narrow.person, narrow.from, narrow.to, sel.org, sel.team]);
  const people = usePeople(sel, admin);

  const base = narrow.person ? byPerson : all;
  const shown = narrow.person ? byPerson : tab ? picked : all;
  // The bar stays while a search loads or fails, on the last answer's tabs: a filter being picked (its popover
  // open) or one that failed can still be changed.
  const lastBase = useRef<Answer>({});
  if (base.status === "ok") lastBase.current = base.data;

  return (
    <section className="us">
      <TabBar
        answer={base.status === "ok" ? base.data : lastBase.current}
        tab={narrow.tab}
        onTab={(t) => setNarrow({ tab: t })}
        narrow={narrow}
        setNarrow={setNarrow}
        people={people}
      />
      {narrow.person && (
        <p className="us-note">
          Narrowed to {narrow.person}: only their facts can be narrowed to a
          person for now.
        </p>
      )}
      {shown.status === "loading" ? (
        <Skeleton rows={6} />
      ) : shown.status === "error" ? (
        <ErrorState message={shown.message} />
      ) : (
        <Results
          // Its pages of facts and their cursor belong to one search: another tab or filter starts again.
          key={JSON.stringify([query, narrow])}
          query={query}
          sel={sel}
          answer={shown.data}
          options={
            narrow.person ? null : tab ? { ...dates, kinds: tab.kinds } : dates
          }
          tab={narrow.person ? undefined : tab}
          card={!tab && !narrow.person}
          // The overview is All's; ask_memory answers from all time: none for a search narrowed to dates.
          ask={!tab && !narrow.from && !narrow.to}
          onTab={(t) => {
            setNarrow({ tab: t });
            window.scrollTo({ top: 0 });
          }}
          onFocus={onFocus}
          narrowed={Boolean(narrow.from || narrow.to || narrow.person)}
        />
      )}
    </section>
  );
}

/** The rows of an answer: its facts and its items, the named ones apart. */
function rowsOf(a: Answer): { named: Item[]; facts: FactHit[]; items: Item[] } {
  return {
    named: a.named ?? [],
    facts: a.hits ?? a.facts ?? [],
    items: a.passages ?? [],
  };
}

/** How many rows each tab holds, from an answer: what the query names is its card, not a row. */
function countsOf(a: Answer): Map<string, number> {
  const out = new Map<string, number>();
  const { facts, items } = rowsOf(a);
  const add = (kind: string, n: number) => {
    const t = tabOf(kind).id;
    out.set(t, (out.get(t) ?? 0) + n);
  };
  if (facts.length) add("fact", facts.length);
  for (const i of items) add(i.kind, 1);
  return out;
}

function TabBar({
  answer,
  tab,
  onTab,
  narrow,
  setNarrow,
  people,
}: {
  answer: Answer;
  tab: string;
  onTab: (t: string) => void;
  narrow: Narrow;
  setNarrow: (p: Partial<Narrow>) => void;
  people: string[];
}) {
  const counts = countsOf(answer);
  // The tabs in the order of the answer's groups (what it names first, then by best row).
  const order: string[] = [];
  for (const k of answer.groups ?? ["fact"]) {
    const t = tabOf(k).id;
    if (!order.includes(t) && counts.get(t)) order.push(t);
  }
  for (const t of counts.keys()) if (!order.includes(t)) order.push(t);
  const [open, setOpen] = useState(false);
  const box = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!open) return;
    const away = (e: MouseEvent) =>
      !box.current?.contains(e.target as Node) && setOpen(false);
    const esc = (e: KeyboardEvent) => e.key === "Escape" && setOpen(false);
    document.addEventListener("mousedown", away);
    document.addEventListener("keydown", esc);
    return () => {
      document.removeEventListener("mousedown", away);
      document.removeEventListener("keydown", esc);
    };
  }, [open]);
  return (
    <div className="us-bar">
      <div className="us-tabs" role="tablist" aria-label="Result kinds">
        <button
          role="tab"
          aria-selected={tab === "all"}
          className={`chip ${tab === "all" ? "chip-on" : ""}`}
          onClick={() => onTab("all")}
        >
          All
        </button>
        {order
          .filter((id) => id !== "other")
          .map((id) => {
            // No count: All holds one page of every kind together, so its numbers say how many came, not how many
            // there are (All's 7 tickets are 20+ on the Tickets tab).
            const t = TABS.find((x) => x.id === id)!;
            return (
              <button
                key={id}
                role="tab"
                aria-selected={tab === id}
                className={`chip ${tab === id ? "chip-on" : ""}`}
                onClick={() => onTab(id)}
              >
                {t.label}
              </button>
            );
          })}
      </div>
      <span className="us-grow" />
      <div className="us-filters" ref={box}>
        <button
          className="btn"
          aria-expanded={open}
          onClick={() => setOpen(!open)}
        >
          <Icon name="filter" size={14} />
          Filters
          {(narrow.from || narrow.to || narrow.person) && (
            <span className="us-dot" />
          )}
        </button>
        {open && (
          <Filters narrow={narrow} setNarrow={setNarrow} people={people} />
        )}
      </div>
    </div>
  );
}

function Filters({
  narrow,
  setNarrow,
  people,
}: {
  narrow: Narrow;
  setNarrow: (p: Partial<Narrow>) => void;
  people: string[];
}) {
  const time =
    !narrow.from && !narrow.to
      ? "any"
      : narrow.from === "7d" && !narrow.to
        ? "week"
        : narrow.from === "30d" && !narrow.to
          ? "month"
          : "custom";
  const [custom, setCustom] = useState(time === "custom");
  const pill = (on: boolean, label: string, click: () => void) => (
    <button
      className={`chip ${on ? "chip-on" : ""}`}
      aria-pressed={on}
      onClick={click}
    >
      {label}
    </button>
  );
  return (
    <div className="card card-pad us-pop" role="dialog" aria-label="Filters">
      <div className="us-pop-part">
        <span className="eyebrow">Time</span>
        <div className="us-chips">
          {pill(time === "any" && !custom, "Any time", () => {
            setCustom(false);
            setNarrow({ from: "", to: "" });
          })}
          {pill(time === "week" && !custom, "Past week", () => {
            setCustom(false);
            setNarrow({ from: "7d", to: "" });
          })}
          {pill(time === "month" && !custom, "Past month", () => {
            setCustom(false);
            setNarrow({ from: "30d", to: "" });
          })}
          {pill(custom || time === "custom", "Custom", () => setCustom(true))}
        </div>
        {(custom || time === "custom") && (
          <div className="us-dates">
            <input
              type="date"
              className="field"
              aria-label="From"
              value={dayOf(narrow.from)}
              max={dayOf(narrow.to) || undefined}
              onChange={(e) => setNarrow({ from: e.target.value })}
            />
            <span className="muted">to</span>
            <input
              type="date"
              className="field"
              aria-label="To"
              value={dayOf(narrow.to)}
              min={dayOf(narrow.from) || undefined}
              onChange={(e) => setNarrow({ to: e.target.value })}
            />
          </div>
        )}
      </div>
      {people.length > 0 && (
        <label className="us-pop-part">
          <span className="eyebrow">From person</span>
          <select
            className="field"
            value={narrow.person}
            onChange={(e) => setNarrow({ person: e.target.value, tab: "all" })}
          >
            <option value="">anyone</option>
            {people.map((p) => (
              <option key={p} value={p}>
                {p}
              </option>
            ))}
          </select>
        </label>
      )}
    </div>
  );
}

function Results({
  query,
  sel,
  answer,
  options,
  tab,
  card,
  ask,
  onTab,
  onFocus,
  narrowed,
}: {
  query: string;
  sel: Selection;
  answer: Answer;
  /** The search's options, to ask for the facts' next page; none where it can't page (one person's facts). */
  options: Record<string, unknown> | null;
  tab?: Tab;
  /** Whether the box of what the query names and the overview shows (none for one person's facts). */
  card: boolean;
  /** Whether the overview is asked for (the named card shows either way). */
  ask: boolean;
  /** Opens a group in its own tab: all its rows, paged. */
  onTab: (tab: string) => void;
  onFocus: (f: Focus) => void;
  narrowed: boolean;
}) {
  const first = rowsOf(answer);
  // The facts come a page at a time (the route's cursor); the items come on the first page only, at most ITEMS.
  const [more, setMore] = useState<{
    facts: FactHit[];
    cursor: string | null;
    busy: boolean;
    error: string;
  }>({ facts: [], cursor: answer.cursor ?? null, busy: false, error: "" });
  const nextPage = () => {
    if (!options || !more.cursor) return;
    setMore({ ...more, busy: true, error: "" });
    searchAll<Answer>(query, options, sel, more.cursor).then(
      (a) =>
        setMore({
          facts: [...more.facts, ...(a.hits ?? [])],
          cursor: a.cursor ?? null,
          busy: false,
          error: "",
        }),
      (e: Error) => setMore({ ...more, busy: false, error: e.message }),
    );
  };
  const named = first.named;
  const facts = [...first.facts, ...more.facts];
  // On a tab, what the query names is its list's first row, as the others are (the search leaves it out of the
  // list); on All it is the card above the overview.
  const items = tab
    ? [
        ...named.filter(
          (n) =>
            tab.kinds.includes(n.kind) &&
            !first.items.some((i) => i.episode_id === n.episode_id),
        ),
        ...first.items,
      ]
    : first.items;
  // The groups in the answer's order, each holding its tab's rows: facts first, then advice, then the rest.
  const groups: { tab: Tab; facts: FactHit[]; items: Item[] }[] = [];
  const groupOf = (t: Tab) => {
    let g = groups.find((x) => x.tab.id === t.id);
    if (!g) groups.push((g = { tab: t, facts: [], items: [] }));
    return g;
  };
  if (facts.length) groupOf(tabOf("fact")).facts.push(...facts);
  if (items.some((i) => i.kind === "advice")) groupOf(tabOf("advice"));
  for (const i of items) groupOf(tabOf(i.kind)).items.push(i);
  // The answer's `groups` lead with what the query names, which is the card here, not a group: the groups go in
  // order of their best rated row where the decisions model rated them, else facts first, then items as found.
  const best = (g: (typeof groups)[number]) =>
    Math.max(
      -1,
      ...g.facts.map((f) => f.judged ?? -1),
      ...g.items.map((i) => i.judged ?? -1),
    );
  if (answer.judged) groups.sort((a, b) => best(b) - best(a));
  const shown = groups.filter((g) => g.facts.length || g.items.length);
  const lead = tab ? undefined : named[0];
  const partial = answer.partial?.length ? answer.partial : null;

  if (!lead && !shown.length)
    return (
      <EmptyState icon="search" title="Nothing found">
        Nothing you can read matches “{query}”
        {narrowed ? " with these filters" : ""}
        {tab ? ` among ${tab.label.toLowerCase()}` : ""}. Try fewer or different
        words.
      </EmptyState>
    );

  return (
    <div className="us-results">
      {card && (lead || ask) && (
        <section className="card card-pad us-card" aria-label="Overview">
          {lead && <NamedCard item={lead} sel={sel} onFocus={onFocus} />}
          {ask && (
            <Overview
              query={query}
              sel={sel}
              rows={{ named, facts, items }}
              onFocus={onFocus}
            />
          )}
        </section>
      )}
      {partial && (
        <p className="us-note">
          Part of the search was left out (
          {partial.map((p) => `${p.part}: ${p.reason}`).join(", ")}).
        </p>
      )}
      {shown.map((g) => {
        // All shows a few of each group; its "Show all" opens the group's tab, which shows every row and pages.
        const preview = !tab && shown.length > 1;
        const facts = preview ? g.facts.slice(0, PREVIEW) : g.facts;
        const items = preview
          ? g.items.slice(0, Math.max(0, PREVIEW - facts.length))
          : g.items;
        return (
          <section key={g.tab.id} className="us-group">
            <div className="us-group-head">
              <h3 className="h-section">{g.tab.title}</h3>
              {preview && g.tab.id !== "other" && (
                <button
                  className="link us-show-all"
                  onClick={() => onTab(g.tab.id)}
                >
                  Show all <Icon name="arrow" size={12} />
                </button>
              )}
            </div>
            <div className="list">
              {facts.map((f) => (
                <FactRow key={f.fact_id} fact={f} onFocus={onFocus} />
              ))}
              {items.map((i) => (
                <ItemRow key={i.episode_id} item={i} onFocus={onFocus} />
              ))}
            </div>
          </section>
        );
      })}
      <div className="us-end">
        {/* The cursor pages the facts: a tab of items alone gets one, and its Load more would add nothing. */}
        {tab?.kinds.includes("fact") && more.cursor && options ? (
          <>
            <button className="btn" disabled={more.busy} onClick={nextPage}>
              {more.busy ? "Loading…" : "Load more"}
            </button>
            {more.error && <span className="muted">{more.error}</span>}
          </>
        ) : tab && items.length >= ITEMS ? (
          <span className="muted">
            The {ITEMS} best matches. The search doesn't page past {ITEMS} of
            these yet.
          </span>
        ) : (
          <span className="muted">
            {preview(shown, tab) &&
            shown.some(
              (g) =>
                g.facts.length + g.items.length > PREVIEW ||
                g.items.length >= ITEMS ||
                (g.facts.length > 0 && more.cursor),
            )
              ? "Open a section's Show all to see the rest of it."
              : "That's everything this search found."}
          </span>
        )}
      </div>
    </div>
  );
}

/** A PR's or issue's state and author, as the GitHub reader writes them into its text:
 * `# <title> (pr owner/repo#N, closed)` then `By <login> · <url>`. Either is absent where the text doesn't say. */
function ghOf(text: string): { state?: string; author?: string } {
  const state =
    /^#\s.*\((?:pr|issue)\s[^,()]+,\s*([a-z]+)(?:\s[^()]*)?\)\s*$/im.exec(
      text,
    )?.[1];
  const author = /^By\s+([^\s·]+)\s+·\s+https?:\/\//m.exec(text)?.[1];
  return { state, author };
}

/** What the query names: a card at the top, pinned. */
function NamedCard({
  item,
  sel,
  onFocus,
}: {
  item: Item;
  sel: Selection;
  onFocus: (f: Focus) => void;
}) {
  const { ref, url } = refOf(item.source);
  const isPr = item.kind === "pr";
  // The search's text is the part that matched, which may not hold the heading and byline: read the whole episode.
  const [body, setBody] = useState(item.text);
  useEffect(() => {
    let live = true;
    browse<{ body?: string }>({ op: "episode", id: item.episode_id }, sel).then(
      (e) => live && e.body && setBody(e.body),
      () => {},
    );
    return () => {
      live = false;
    };
  }, [item.episode_id, sel.org, sel.team]);
  const gh = ghOf(body);
  const state = item.state ?? gh.state;
  const author = gh.author;
  return (
    <div className="us-named">
      <div className={`us-named-icon${isPr && state ? ` us-pr-${state}` : ""}`}>
        <Icon
          name={
            isPr &&
            (state === "open" || state === "merged" || state === "closed")
              ? `pr-${state}`
              : isPr
                ? "code"
                : item.kind === "session"
                  ? "chat"
                  : "doc"
          }
          size={20}
        />
      </div>
      <div className="us-named-main">
        <span className="us-named-kind">
          <span className="eyebrow">
            {isPr
              ? "Pull request"
              : (BADGE[item.kind]?.[0] ?? humanize(item.kind))}
          </span>
          <code>{ref}</code>
          {isPr ? (
            <PrState state={state} />
          ) : (
            state && <span className="badge badge-past">{humanize(state)}</span>
          )}
        </span>
        <h2 className="title">{titleOf(item)}</h2>
        <span className="subtitle">
          {[author && `By ${author}`, day(item.occurred_at)]
            .filter(Boolean)
            .join(" · ")}
        </span>
      </div>
      {url ? (
        <a className="btn" href={url} target="_blank" rel="noreferrer">
          {isPr
            ? "Open PR"
            : item.source.startsWith("linear:")
              ? "Open in Linear"
              : item.source.startsWith("slack:")
                ? "Open in Slack"
                : "Open"}{" "}
          <Icon name="arrow" size={12} />
        </a>
      ) : (
        <button
          className="btn"
          onClick={() => openTarget(targetOf(item), onFocus)}
        >
          Open <Icon name="arrow" size={12} />
        </button>
      )}
    </div>
  );
}

function FactRow({
  fact,
  onFocus,
}: {
  fact: FactHit;
  onFocus: (f: Focus) => void;
}) {
  const what = entityName(fact.entity);
  const current = fact.valid_to == null;
  // The fact alone: where it came from (a Slack thread, a PR) is a row of its own in that kind's group, so a click
  // opens what the fact is about on the Facts page, with its other facts, not the episode it was drawn from.
  return (
    <button
      className="list-row us-row"
      onClick={() => onFocus(factsOf(fact.entity))}
    >
      {badge("fact", humanize(fact.predicate))}
      <span className="us-row-main">
        <span className="us-row-title">{fact.value}</span>
        <span className="us-row-meta">
          {what.type ? `${what.type}: ` : ""}
          {what.name}
        </span>
        {fact.quote && <span className="quote">{fact.quote}</span>}
      </span>
      <span className="us-row-side">
        <span className={`badge ${current ? "badge-ok" : "badge-past"}`}>
          {current ? "Current" : "Superseded"}
        </span>
        <span className="list-meta">{day(fact.valid_from)}</span>
      </span>
    </button>
  );
}

function ItemRow({
  item,
  onFocus,
}: {
  item: Item;
  onFocus: (f: Focus) => void;
}) {
  const { ref, url } = refOf(item.source);
  // The row opens the memory's own page for it; where the item lives outside (GitHub, GitLab, Linear, Slack) only
  // its link goes there. The link sits beside the row's button, not in it (a button can't hold a link).
  const to = targetOf(item);
  const here =
    "url" in to
      ? { focus: { kind: "episode", id: item.episode_id } as Focus }
      : to;
  const out = "url" in to ? to.url : url;
  return (
    <div className="list-row us-row us-item">
      <button className="us-row-hit" onClick={() => openTarget(here, onFocus)}>
        {badge(item.kind)}
        <span className="us-row-main">
          <span className="us-row-title">{titleOf(item)}</span>
          <span className="us-row-meta">
            {item.kind === "pr" && <PrState state={item.state} />}
            {ref}
            {item.source_kind ? ` · ${item.source_kind}` : ""}
          </span>
          {quoteOf(item.text) && (
            <span className="quote">{quoteOf(item.text)}</span>
          )}
        </span>
        <span className="us-row-side">
          <span className="list-meta">{day(item.occurred_at)}</span>
        </span>
      </button>
      {out && (
        <a
          className="link us-row-open"
          href={out}
          target="_blank"
          rel="noopener noreferrer"
        >
          Open in {placeOf(out)} ↗
        </a>
      )}
    </div>
  );
}

/** A source the overview cites: the row it is, where the search found it. */
type Cited = {
  n: number;
  id: string;
  kind: string;
  label: string;
  at?: number;
  /** Where it opens, as its row does. */
  to: Target;
};

type Asked =
  | { status: "loading" }
  | { status: "off" }
  | { status: "error"; message: string }
  | { status: "ok"; text: string; cited: Cited[] };

/**
 * The overview: `ask_memory`'s answer to the query, its `[episode <id>]` citations as numbers, each naming the row
 * it is. Only where the memory has an answering model (the tool is offered then).
 */
/** ask_memory's answers on this page, by query and scope: going back to All shows the answer again, not a second
 * search and model call. Kept until the page reloads. */
const answered = new Map<string, { off: true } | { text: string }>();
/** The asks under way, by the same key: a second view of the query waits for the first one's answer. */
const asking = new Map<
  string,
  Promise<{ content?: { text?: string }[]; isError?: boolean }>
>();

function Overview({
  query,
  sel,
  rows,
  onFocus,
}: {
  query: string;
  sel: Selection;
  rows: { named: Item[]; facts: FactHit[]; items: Item[] };
  onFocus: (f: Focus) => void;
}) {
  const [a, setA] = useState<Asked>({ status: "loading" });
  const key = JSON.stringify([query, sel.org, sel.team, sel.branch]);
  useEffect(() => {
    const kept = answered.get(key);
    if (kept) {
      setA(
        "off" in kept
          ? { status: "off" }
          : { status: "ok", ...cite(kept.text, rows) },
      );
      return;
    }
    setA({ status: "loading" });
    let live = true;
    let ask = asking.get(key);
    if (!ask) {
      ask = mcp<{ content?: { text?: string }[]; isError?: boolean }>(
        sel,
        "tools/call",
        { name: "ask_memory", arguments: { question: query } },
      ).then(
        (r) => {
          if (!r.isError)
            answered.set(key, {
              text: (r.content ?? []).map((c) => c.text ?? "").join("\n"),
            });
          return r;
        },
        (e: Error) => {
          if (/unknown tool/i.test(e.message)) answered.set(key, { off: true });
          throw e;
        },
      );
      asking.set(key, ask);
      void ask.finally(() => asking.delete(key)).catch(() => {});
    }
    ask.then(
      (r) => {
        if (!live) return;
        const text = (r.content ?? []).map((c) => c.text ?? "").join("\n");
        if (r.isError)
          return setA({
            status: "error",
            message: text || "ask_memory failed",
          });
        setA({ status: "ok", ...cite(text, rows) });
      },
      (e: Error) => {
        if (!live) return;
        setA(
          /unknown tool/i.test(e.message)
            ? { status: "off" }
            : { status: "error", message: e.message },
        );
      },
    );
    return () => {
      live = false;
    };
  }, [key]);
  const [srcOpen, setSrcOpen] = useState(false);

  // No answering model on this memory: no overview at all, rather than a box saying so on every search.
  if (a.status === "off") return null;

  return (
    <div className="us-overview">
      <div className="us-overview-head">
        {/* Atlas's mark: the host's AmpUp mark, as its header shows it, else Studio's own. */}
        <span className="us-mark" aria-hidden>
          {transport().compiledMark?.() ?? <Logo size={20} />}
        </span>
        <h3>Atlas overview</h3>
        <span className="us-grow" />
        {a.status === "ok" && !unknown(a.text) && (
          <Helpful
            sel={sel}
            question={query}
            answer={a.text}
            // ask_memory reads its own facts, not the page's, and says which episodes it cites, not which
            // facts: logging the page's facts would tie the rating to facts the answer never used.
            cited={[]}
          />
        )}
      </div>
      {a.status === "loading" ? (
        <Skeleton rows={3} />
      ) : a.status === "error" ? (
        <p className="muted">The overview couldn't be written: {a.message}</p>
      ) : unknown(a.text) ? (
        <p className="us-prose">
          <b>Memory doesn't cover this.</b> The results below are the closest it
          holds.
        </p>
      ) : (
        <>
          <Prose text={a.text} />
          {a.cited.length > 0 && (
            <div className="us-sources">
              <button
                className="us-src-toggle"
                aria-expanded={srcOpen}
                onClick={() => setSrcOpen(!srcOpen)}
              >
                {srcOpen ? "Hide " : ""}
                {a.cited.length} {a.cited.length === 1 ? "source" : "sources"}
                <Icon name="down" size={12} />
              </button>
              {srcOpen && (
                <ol>
                  {a.cited.map((c) => (
                    <li key={c.id}>
                      <button
                        className="us-src"
                        onClick={() => openTarget(c.to, onFocus)}
                      >
                        <span className="us-src-n">[{c.n}]</span>
                        <span className="us-src-kind">
                          {BADGE[c.kind]?.[0] ?? humanize(c.kind)}
                        </span>
                        <span className="us-src-label">{c.label}</span>
                        <span className="list-meta">
                          {c.at ? day(c.at) : ""}
                        </span>
                      </button>
                    </li>
                  ))}
                </ol>
              )}
            </div>
          )}
        </>
      )}
    </div>
  );
}

const unknown = (t: string) => /^\W*unknown\W*$/i.test(t.trim());

/** The answer with each `[episode <id>]` as a number, and what each number names. */
function cite(
  text: string,
  rows: { named: Item[]; facts: FactHit[]; items: Item[] },
): { text: string; cited: Cited[] } {
  const cited: Cited[] = [];
  const known = [...rows.named, ...rows.items];
  const find = (id: string): Omit<Cited, "n"> => {
    const item = known.find((i) => i.episode_id.startsWith(id));
    if (item)
      return {
        id: item.episode_id,
        kind: item.kind,
        label: titleOf(item),
        at: item.occurred_at,
        // as its row's button opens: the memory's page, not the outside app
        to: (() => {
          const t = targetOf(item);
          return "url" in t
            ? { focus: { kind: "episode", id: item.episode_id } }
            : t;
        })(),
      };
    const fact = rows.facts.find((f) =>
      f.source_episodes.some((e) => e.startsWith(id)),
    );
    if (fact)
      return {
        id: fact.source_episodes.find((e) => e.startsWith(id))!,
        kind: "fact",
        label: fact.source?.source ?? fact.value,
        at: fact.source?.occurred_at ?? fact.valid_from,
        // a source the answer read through one of the page's facts: that fact's subject, as its row opens
        to: { focus: factsOf(fact.entity) },
      };
    return {
      id,
      kind: "episode",
      label: `Episode ${id}`,
      to: { focus: { kind: "episode", id } },
    };
  };
  const out = text.replace(/\[episodes? ([0-9a-f,\s]+)\]/gi, (_, ids: string) =>
    ids
      .split(/[,\s]+/)
      .filter(Boolean)
      .map((id) => {
        let c = cited.find((x) => x.id.startsWith(id));
        if (!c) cited.push((c = { n: cited.length + 1, ...find(id) }));
        return `[${c.n}]`;
      })
      .join(""),
  );
  return { text: out, cited };
}

/** The overview's words: paragraphs and lists, `**bold**`, and `[n]` as a citation. */
function Prose({ text }: { text: string }) {
  const inline = (s: string) =>
    s.split(/(\*\*[^*]+\*\*|\[\d+\])/).map((p, i) =>
      p.startsWith("**") ? (
        <strong key={i}>{p.slice(2, -2)}</strong>
      ) : /^\[\d+\]$/.test(p) ? (
        <sup key={i} className="us-cite">
          {p.slice(1, -1)}
        </sup>
      ) : (
        p
      ),
    );
  // A paragraph's lines, its text lines together and its list's apart: a model writes "Changes: - a - b" on one
  // line now and then, and a line before a list in the same paragraph.
  const bullet = /^\s*(?:[-*]|\d+\.)\s+/;
  const blocks = text
    .trim()
    .replace(/([.:;])[ \t]+-[ \t]+(?=\S)/g, "$1\n- ")
    .split(/\n\s*\n/)
    .flatMap((b) => {
      const runs: string[][] = [];
      for (const l of b.split("\n")) {
        const last = runs[runs.length - 1];
        if (last && bullet.test(l) === bullet.test(last[0] ?? "")) last.push(l);
        else runs.push([l]);
      }
      return runs;
    });
  return (
    <div className="us-prose">
      {blocks.map((lines, i) =>
        bullet.test(lines[0] ?? "") ? (
          <ol key={i} className="us-steps">
            {lines.map((l, j) => (
              <li key={j}>
                <span className="us-step-n">{j + 1}</span>
                <span>{inline(l.replace(bullet, ""))}</span>
              </li>
            ))}
          </ol>
        ) : (
          <p key={i}>{inline(lines.join("\n"))}</p>
        ),
      )}
    </div>
  );
}

/**
 * Helpful or not, for the overview: the memory's `log_answer` through the same `/mcp` route the Studio's votes take
 * (memstore-control-plane #552). The first vote logs the answer; a later one rates that answer again.
 */
function Helpful({
  sel,
  question,
  answer,
  cited,
}: {
  sel: Selection;
  question: string;
  answer: string;
  cited: string[];
}) {
  const [rating, setRating] = useState<"helpful" | "not_helpful" | null>(null);
  const [id, setId] = useState<string | null>(null);
  const [err, setErr] = useState("");
  useEffect(() => {
    setRating(null);
    setId(null);
    setErr("");
  }, [question, answer]);
  const rate = async (r: "helpful" | "not_helpful") => {
    const before = rating;
    setRating(r);
    setErr("");
    try {
      const res = await mcp<{
        content?: { text?: string }[];
        isError?: boolean;
      }>(sel, "tools/call", {
        name: "log_answer",
        arguments: id
          ? { answer_id: id, rating: r }
          : { question, answer, cited, rating: r },
      });
      const text = (res.content ?? []).map((c) => c.text ?? "").join("");
      if (res.isError) throw new Error(text || "log_answer failed");
      const got = /"answer_id"\s*:\s*"([^"]+)"/.exec(text)?.[1];
      if (got) setId(got);
    } catch (e) {
      setRating(before);
      setErr((e as Error).message);
    }
  };
  // The Studio's own vote control (vote.tsx, as memstore-control-plane #552 shows it), rating the answer.
  return (
    <span
      className="ap-vote"
      role="group"
      aria-label="Was this helpful?"
      title={err || undefined}
    >
      <span className="ap-muted">{err ? "Couldn't save" : "Helpful?"}</span>
      <button
        aria-pressed={rating === "helpful"}
        className={rating === "helpful" ? "on" : undefined}
        onClick={() => rate("helpful")}
        aria-label="Helpful"
      >
        👍
      </button>
      <button
        aria-pressed={rating === "not_helpful"}
        className={rating === "not_helpful" ? "on bad" : undefined}
        onClick={() => rate("not_helpful")}
        aria-label="Not helpful"
      >
        👎
      </button>
    </span>
  );
}
