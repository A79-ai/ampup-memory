import "./advice-page.css";
import "./learned.css";
import "./facts-page.css";
import "./episodes-page.css";
import { useEffect, useMemo, useState } from "react";
import { errorText } from "../transport";
import { browse, searchAll } from "../memory/api";
import { ago, displayName, humanize, sourceKind, sourceTitle, when } from "../memory/format";
import { Inspector } from "../memory/inspector";
import { refOf } from "../memory/sourceLinks";
import { Icon } from "../memory/ui";
import { quoteOf, titleOf, type Answer, type Item } from "../memory/universal";
import {
  FilterSection,
  ListBar,
  ListHead,
  ListSplit,
  Pick,
  SearchBox,
  Seg,
  SidePanel,
  SidePanelBar,
  SortFilter,
  useSidePanel,
  type HeadCol,
} from "./listKit";
import type { EpisodeList, EpisodeRow, Focus, OrgType, Selection } from "../memory/types";

// Studio's Episodes page: the source records the memory was given (a meeting's transcript, a Slack thread, an email,
// a pull request, a ticket, a document), newest first, each read whole beside the list. The list is the memory's own
// (`/browse {op: "episodes"}`): only what the reader may read, a page at a time, with how many there are of each kind
// (the tabs), which places hold the most (the tile, the filter) and how many facts cite each. Typing in the search
// asks the memory's search instead and lists the records it finds, best match first. Laid out as Facts and Advice
// are: a search, sort and filter (listKit.tsx) over the tiles, then the list, and the record picked beside it.

/** A tab: the kinds of source it holds, as the memory names them (what a source starts with). */
type Tab = { id: string; label: string; kinds: string[] };
const TABS: Tab[] = [
  { id: "meetings", label: "Meetings", kinds: ["ampup", "meeting", "call", "gong", "zoom", "recall", "granola", "fireflies"] },
  { id: "slack", label: "Slack", kinds: ["slack"] },
  { id: "code", label: "Code", kinds: ["github", "gitlab", "git"] },
  { id: "tickets", label: "Tickets", kinds: ["linear", "jira"] },
  { id: "email", label: "Email", kinds: ["gmail", "email", "outlook"] },
  { id: "crm", label: "CRM", kinds: ["hubspot", "salesforce", "dynamicscrm", "crm"] },
  { id: "incidents", label: "Incidents", kinds: ["sentry", "incident", "pagerduty"] },
];
/** Every other kind (a document someone added, a wiki page, a program's feed): one tab, which names no kind itself. */
const OTHER: Tab = { id: "documents", label: "Documents", kinds: [] };
const tabOf = (kind: string) => TABS.find((t) => t.kinds.includes(kind)) ?? OTHER;

type SortBy = "happened" | "added";
const SORTS: [SortBy, string, string][] = [
  ["happened", "Newest", "when it happened"],
  ["added", "Recently added", "when it reached memory"],
];

/** How far back the list goes: a number of days, or all of it. */
const WINDOWS: [string, string][] = [
  ["", "Any time"],
  ["7", "7 days"],
  ["30", "30 days"],
  ["90", "90 days"],
];

/** A page of the list, and how many each "Show more" adds. */
const PAGE = 50;
/** The entities the About filter offers, at most: those the rows read so far are about, most common first. */
const ABOUT = 30;
/** The entities a row names before "+n". */
const ROW_ABOUT = 2;
/** What the search finds that is no source record: the memory's own writing and an agent's sessions. */
const NOT_RECORDS = new Set(["fact", "advice", "skill", "session"]);

/** Whether a source the search found is a source record, as the list takes one: of a person's own filings, only text
 * or a recording they added in Studio and what a program filed with a service key, never an agent's notes. */
const isRecord = (source: string) =>
  !source.startsWith("mcp:remember_memory:") ||
  source.startsWith("mcp:remember_memory:key:") ||
  /:memstore:(learn|recording)(:|$)/.test(source);

/** A source's kind as the memory names it: what it starts with; text or a recording someone added by hand is a
 * document. */
const kindOf = (source: string) =>
  source.startsWith("mcp:remember_memory:") ? "memstore" : (source.split(":")[0] ?? "").toLowerCase();

/** Where a record came from, as a row says it: its kind and, where its source says, its channel, repository or
 * ticket ("Slack · #support", "GitHub · acme/api #12"). */
function placeOf(source: string): string {
  const kind = sourceKind(source).label;
  const { ref } = refOf(source);
  const said = ref.replace(/^slack · /, "");
  // A reference that is only an id (a meeting's, a note's) says nothing a person reads.
  const readable = said.length <= 48 && !said.includes("://") && !/[0-9a-f]{12,}/i.test(said);
  return readable && said && said.toLowerCase() !== kind.toLowerCase() ? `${kind} · ${said}` : kind;
}

/** A group of sources (a channel, a repository) as the filter and the tile name it. */
function groupName(group: string): string {
  const said = refOf(`${group}:`).ref.replace(/^slack · /, "").replace(/[:/#]+$/, "");
  const kind = sourceKind(group).label;
  return said && said.length <= 48 && !said.includes("://") ? `${kind} · ${said}` : sourceTitle(group);
}

type Got = {
  key: string;
  list?: EpisodeList;
  rows: EpisodeRow[];
  /** Whether the next page is being read. */
  more?: boolean;
  error?: unknown;
};

type Found = { key: string; items?: Item[]; error?: unknown };

export function EpisodesPage({
  sel,
  admin,
  me,
  schema,
  episode,
  canImport,
  onPick,
  onClose,
  onFocus,
}: {
  sel: Selection;
  admin: boolean;
  /** The signed-in person as memstore names them, for who may read a record ("Only you"). */
  me?: string;
  schema?: Map<string, OrgType>;
  /** The record the link names (`#/episode/<id>`). */
  episode?: string;
  /** Whether the reader can add files or text here (Import): the empty page offers it. */
  canImport?: boolean;
  onPick: (id: string) => void;
  /** Closes the record open, back to the list alone (`#/episodes`). */
  onClose: () => void;
  /** Anything else a record's page links to (an entity, a search): opened where it lives. */
  onFocus: (f: Focus) => void;
}) {
  const [query, setQuery] = useState("");
  const [tab, setTab] = useState("");
  const [place, setPlace] = useState("");
  const [days, setDays] = useState("");
  const [about, setAbout] = useState("");
  const [sort, setSort] = useState<SortBy>("happened");
  const [desc, setDesc] = useState(true);
  const [n, setN] = useState(0);
  const panel = useSidePanel(episode);

  // The search waits for the typing to pause.
  const [q, setQ] = useState("");
  useEffect(() => {
    const t = setTimeout(() => setQ(query.trim()), 300);
    return () => clearTimeout(t);
  }, [query]);

  // The kinds the memory holds, as its last answer counted them: a tab asks for those of its kinds.
  const [kinds, setKinds] = useState<EpisodeList["kinds"]>([]);
  const tabKinds = useMemo(() => {
    if (!tab) return [];
    return kinds.map((k) => k.kind).filter((k) => tabOf(k).id === tab);
  }, [tab, kinds]);
  const since = days ? Math.floor(Date.now() / 86_400_000 - Number(days)) * 86_400_000_000 : null;
  const req = useMemo(
    () => ({
      op: "episodes",
      limit: PAGE,
      ...(tabKinds.length ? { kind: tabKinds } : {}),
      ...(place ? { source: place } : {}),
      ...(about ? { about } : {}),
      ...(since != null ? { occurred: { gte: since } } : {}),
      ...(desc ? {} : { order: "oldest" }),
      ...(sort === "added" ? { by: "recorded" } : {}),
    }),
    [tabKinds.join(","), place, about, since, desc, sort],
  );
  const key = JSON.stringify([sel.org, sel.team, sel.branch, req, n]);
  const [got, setGot] = useState<Got | null>(null);
  useEffect(() => {
    // A tab with none of its kinds left (the filters changed) lists nothing: no read asks for every kind instead.
    if (tab && !tabKinds.length && kinds.length) {
      setGot({ key, rows: [], list: { episodes: [], count: 0, week: 0, latest: null, kinds, groups: [], cursor: null } });
      return;
    }
    let live = true;
    browse<EpisodeList>(req, sel).then(
      (list) => {
        if (!live) return;
        setKinds(list.kinds ?? []);
        setGot({ key, list, rows: list.episodes ?? [] });
      },
      (error) => live && setGot({ key, rows: [], error }),
    );
    return () => {
      live = false;
    };
  }, [key]);
  const cur = got?.key === key ? got : null;
  const list = cur?.list;
  const rows = cur?.rows ?? [];
  const showMore = () => {
    if (!cur?.list?.cursor || cur.more) return;
    const at = cur.list.cursor;
    setGot({ ...cur, more: true });
    browse<EpisodeList>({ ...req, cursor: at }, sel).then(
      (next) =>
        setGot((g) =>
          g?.key === key && g.list
            ? { ...g, more: false, rows: [...g.rows, ...(next.episodes ?? [])], list: { ...g.list, cursor: next.cursor } }
            : g,
        ),
      () => setGot((g) => (g?.key === key ? { ...g, more: false } : g)),
    );
  };

  // Searching: the memory's search, its source records alone, best match first.
  const searchKey = JSON.stringify([sel.org, sel.team, sel.branch, q]);
  const [found, setFound] = useState<Found | null>(null);
  useEffect(() => {
    if (!q) return;
    let live = true;
    searchAll<Answer>(q, {}, sel).then(
      (a) => {
        if (!live) return;
        const seen = new Set<string>();
        const items = [...(a.named ?? []), ...(a.passages ?? [])].filter((i) => {
          if (NOT_RECORDS.has(i.kind) || !isRecord(i.source) || !i.episode_id || seen.has(i.episode_id)) return false;
          seen.add(i.episode_id);
          return true;
        });
        setFound({ key: searchKey, items });
      },
      (error) => live && setFound({ key: searchKey, error }),
    );
    return () => {
      live = false;
    };
  }, [searchKey]);
  const hits = q && found?.key === searchKey ? found : null;
  const matched = useMemo(
    () => (hits?.items ?? []).filter((i) => !tab || tabOf(kindOf(i.source)).id === tab),
    [hits, tab],
  );

  // The tabs: every kind the memory holds (or the search found), most first, each with its count.
  const tabs = useMemo(() => {
    const count = new Map<string, number>();
    if (q) for (const i of hits?.items ?? []) count.set(tabOf(kindOf(i.source)).id, (count.get(tabOf(kindOf(i.source)).id) ?? 0) + 1);
    else for (const k of kinds) count.set(tabOf(k.kind).id, (count.get(tabOf(k.kind).id) ?? 0) + k.count);
    const all = [...count.values()].reduce((a, b) => a + b, 0);
    return [
      { id: "", label: "All", n: all },
      ...[...TABS, OTHER].filter((t) => count.has(t.id)).map((t) => ({ id: t.id, label: t.label, n: count.get(t.id)! })),
    ];
  }, [q, hits, kinds]);

  // Who the rows read so far are about, most common first: what the About filter offers.
  const abouts = useMemo(() => {
    const count = new Map<string, number>();
    for (const r of rows) for (const a of r.about) count.set(a, (count.get(a) ?? 0) + 1);
    const top = [...count.entries()].sort((a, b) => b[1] - a[1]).slice(0, ABOUT).map(([a]) => a);
    return about && !top.includes(about) ? [about, ...top] : top;
  }, [rows, about]);
  const places = useMemo(() => {
    const groups = list?.groups ?? [];
    return place && !groups.some((g) => g.source === place) ? [{ source: place, count: list?.count ?? 0 }, ...groups] : groups;
  }, [list, place]);

  const narrowed = !!(place || days || about);
  const clear = () => {
    setSort("happened");
    setDesc(true);
    setPlace("");
    setDays("");
    setAbout("");
  };
  const bar = (
    <ListBar title="Episodes">
      <SearchBox value={query} onChange={setQuery} label="Search episodes" />
      {!q && (
        <SortFilter
          sorts={SORTS}
          sort={sort}
          setSort={setSort}
          desc={desc}
          setDesc={setDesc}
          narrowed={narrowed}
          onClear={clear}
        >
          <FilterSection title="When it happened">
            <Seg label="When it happened" items={WINDOWS} on={days} set={setDays} />
          </FilterSection>
          {places.length > 1 || place ? (
            <FilterSection title="Channel, repository or place">
              <Pick
                label="Channel, repository or place"
                items={[
                  ["", "Everywhere"],
                  ...places.map((g): [string, string] => [g.source, `${groupName(g.source)} (${g.count.toLocaleString()})`]),
                ]}
                on={place}
                set={setPlace}
              />
            </FilterSection>
          ) : null}
          {abouts.length ? (
            <FilterSection title="About">
              <Pick
                label="About"
                items={[["", "Anyone or anything"], ...abouts.map((a): [string, string] => [a, displayName(a)])]}
                on={about}
                set={setAbout}
              />
            </FilterSection>
          ) : null}
        </SortFilter>
      )}
    </ListBar>
  );

  const top = list?.groups?.[0];
  const cols: HeadCol[] = [
    { label: "Episode" },
    { label: "Source" },
    { label: "About" },
    { label: q ? "When" : sort === "added" ? "Added" : "When" },
  ];
  // Nothing at all, with nothing narrowing it: a memory no source has reached yet.
  const empty = !q && !narrowed && !tab && !!list && list.count === 0 && kinds.length === 0;
  const failed = q ? hits?.error : cur?.error;
  const reading = q ? !hits : !cur;

  // The tabs by kind: over the list, and in its column while a record is open beside it.
  const kindTabs =
    tabs.length > 2 ? (
      <div className="lv-tabs ep-tabs" role="tablist" aria-label="Kind of source">
        {tabs.map((t) => (
          <button
            key={t.id}
            role="tab"
            aria-selected={tab === t.id}
            className={`lv-tab${tab === t.id ? " on" : ""}`}
            onClick={() => setTab(t.id)}
          >
            {t.label}
            <span className="lv-tab-n">{t.n.toLocaleString()}</span>
          </button>
        ))}
      </div>
    ) : null;

  return (
    <div className="studio ap lr ad">
      <header className="lv-top">
        <div>
          <h1>Episodes</h1>
          <p className="ap-muted">
            The raw records the memory was given: a meeting, a Slack thread, an email, a pull request, a ticket. Each
            is kept word for word.
          </p>
        </div>
      </header>
      {empty && !episode ? (
        <div className="ep-empty">
          <h2>No episodes yet</h2>
          <p className="ap-muted">
            Nothing has reached this memory, or nothing you may read. An episode shows here as soon as a connected
            source sends one or someone imports a file.
          </p>
          <ul className="ep-empty-kinds">
            <li>
              <b>Meetings</b> A call’s transcript, with who was on it.
            </li>
            <li>
              <b>Slack</b> A thread or a message from a connected channel.
            </li>
            <li>
              <b>Code</b> A pull request with its description and review threads.
            </li>
            <li>
              <b>Tickets</b> An issue with its description and comments.
            </li>
            <li>
              <b>Documents</b> A file or text someone added.
            </li>
          </ul>
          {canImport && (
            <button className="ap-btn" onClick={() => onFocus({ kind: "import" })}>
              Import a file or text
            </button>
          )}
        </div>
      ) : (
        <ListSplit
          state={panel}
          bar={bar}
          above={
            <>
              {!q && list ? (
                <dl className="lv-tiles">
                  <div>
                    <dt>Episodes</dt>
                    <dd>
                      {list.count.toLocaleString()} <small>you may read</small>
                    </dd>
                  </div>
                  <div>
                    <dt>Last 7 days</dt>
                    <dd>
                      {list.week.toLocaleString()} <small>happened</small>
                    </dd>
                  </div>
                  {top ? (
                    <div>
                      <dt>Most from</dt>
                      <dd>
                        {groupName(top.source)} <small>{top.count.toLocaleString()}</small>
                      </dd>
                    </div>
                  ) : null}
                  {list.latest != null ? (
                    <div>
                      <dt>Latest</dt>
                      <dd title={when(list.latest)}>{ago(list.latest)}</dd>
                    </div>
                  ) : null}
                </dl>
              ) : null}
              {!panel.beside && kindTabs}
            </>
          }
          list={{ label: "Episodes", className: "lv-cols-episodes ep-list" }}
          panel={
            episode ? (
              <SidePanel label="Episode" className="fp-detail">
                <SidePanelBar className="fp-detail-bar" what="episodes" onBack={panel.back} onClose={onClose} />
                {/* The memory browser's episode page, in its styles (scoped to `.memory`). */}
                <div className="memory fp-entity">
                  <Inspector
                    key={episode}
                    focus={{ kind: "episode", id: episode }}
                    sel={sel}
                    // Another record it names opens here too; anything else where it lives.
                    onFocus={(f) => (f.kind === "episode" ? onPick(f.id) : onFocus(f))}
                    schema={schema}
                    admin={admin}
                    me={me}
                    listed
                  />
                </div>
              </SidePanel>
            ) : null
          }
        >
          {panel.beside && kindTabs}
          {failed ? (
            <p className="lv-pad ap-error" role="alert">
              {errorText(failed)}{" "}
              <button className="ap-btn2" onClick={() => (q ? setFound(null) : setN((x) => x + 1))}>
                Try again
              </button>
            </p>
          ) : reading ? (
            <p className="ap-muted lv-pad">{q ? "Searching…" : "Reading the episodes…"}</p>
          ) : q ? (
            matched.length ? (
              <>
                <ListHead cols={cols} />
                <ul className="lv-items">
                  {matched.map((i) => (
                    <Row
                      key={i.episode_id}
                      source={i.source}
                      title={titleOf(i) || sourceTitle(i.source)}
                      line={quoteOf(i.text, 160)}
                      about={[]}
                      at={i.occurred_at}
                      on={episode === i.episode_id}
                      pick={() => {
                        panel.show();
                        onPick(i.episode_id);
                      }}
                    />
                  ))}
                </ul>
                <p className="ap-muted ap-small lv-pad">
                  The best matches for “{q}”, best first. Clear the search to see every episode.
                </p>
              </>
            ) : (
              <p className="ap-muted lv-pad">No episode matches “{q}”.</p>
            )
          ) : rows.length ? (
            <>
              <ListHead cols={cols} />
              <ul className="lv-items">
                {rows.map((r) => (
                  <Row
                    key={r.episode_id}
                    source={r.source}
                    title={r.title || sourceTitle(r.source)}
                    line={r.line ?? ""}
                    about={r.about}
                    facts={r.facts}
                    at={sort === "added" ? r.recorded_at : r.occurred_at}
                    on={episode === r.episode_id}
                    pick={() => {
                      panel.show();
                      onPick(r.episode_id);
                    }}
                  />
                ))}
              </ul>
              <p className="ap-muted ap-small lv-pad">
                {rows.length.toLocaleString()} of {(list?.count ?? rows.length).toLocaleString()}
                {list?.cursor ? (
                  <>
                    {" · "}
                    <button className="ap-link" disabled={cur?.more} onClick={showMore}>
                      {cur?.more ? "Reading…" : "Show more"}
                    </button>
                  </>
                ) : null}
                {" · "}An agent’s own sessions are under{" "}
                <button className="ap-link" onClick={() => onFocus({ kind: "folder", path: ["sessions"] })}>
                  Traces
                </button>
                .
              </p>
            </>
          ) : (
            <p className="ap-muted lv-pad">
              {narrowed || tab ? (
                <>
                  Nothing matches these filters.{" "}
                  <button
                    className="ap-link"
                    onClick={() => {
                      clear();
                      setTab("");
                    }}
                  >
                    Clear them
                  </button>
                </>
              ) : (
                "No episodes in this view."
              )}
            </p>
          )}
        </ListSplit>
      )}
    </div>
  );
}

/** One record in the list: what it is (and its first line), where it came from, who it is about, and when. */
function Row({
  source,
  title,
  line,
  about,
  facts,
  at,
  on,
  pick,
}: {
  source: string;
  title: string;
  line: string;
  about: string[];
  facts?: number;
  at: number;
  on: boolean;
  pick: () => void;
}) {
  const k = sourceKind(source);
  const shown = about.slice(0, ROW_ABOUT);
  return (
    <li>
      <button className={`lv-item ep-row${on ? " on" : ""}`} aria-current={on || undefined} onClick={pick}>
        <span className="lv-item-top">
          <span className="lv-item-title ep-title">
            <span className={`ep-kind ep-k-${k.kind}`} aria-hidden>
              <Icon name={k.kind} size={14} />
            </span>
            <span className="lv-item-main">
              <span className="ep-name">{title}</span>
              {line && <span className="ep-line">{line}</span>}
            </span>
          </span>
          <span className="lv-item-ago" title={when(at)}>
            {ago(at)}
          </span>
        </span>
        <span className="lv-item-meta">
          <span className="lv-c ap-muted" title={source}>
            {placeOf(source)}
            {facts ? ` · ${facts.toLocaleString()} ${facts === 1 ? "fact" : "facts"}` : null}
          </span>
          <span className="lv-c ap-muted ep-about" title={about.map((a) => displayName(a)).join(", ")}>
            {shown.map((a) => {
              const type = a.includes(":") ? a.slice(0, a.indexOf(":")) : "";
              return (
                <span key={a} className="ep-chip">
                  {type && <span className="ep-chip-type">{humanize(type).toLowerCase()}</span>}
                  {displayName(a)}
                </span>
              );
            })}
            {about.length > shown.length && <span className="ep-more">+{about.length - shown.length}</span>}
          </span>
        </span>
      </button>
    </li>
  );
}
