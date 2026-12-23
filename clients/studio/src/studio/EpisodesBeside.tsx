import "./episodes-page.css";
import { useEffect, useMemo, useState } from "react";
import { errorText } from "../transport";
import { ago, displayName, humanize, sourceKind, sourceTitle, when } from "../memory/format";
import { refOf } from "../memory/sourceLinks";
import { Icon } from "../memory/ui";
import { quoteOf, titleOf, type Item } from "../memory/universal";
import { kindOf, NO_LIST, OTHER, PAGE, tabOf, TABS, useEpisodeList, type Got } from "./episodeRows";
import { FilterSection, ListBar, ListHead, Pick, SearchBox, Seg, SortFilter, type HeadCol } from "./listKit";
import type { EpisodeList, EpisodeRow, Focus, Selection } from "../memory/types";

// The list beside an open record: its search, its tabs and every record a row of its own, as the page had before its
// table (EpisodesPage.tsx) was redesigned. What narrows the table narrows it too.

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

/** The entities the About filter offers, at most: those the rows read so far are about, most common first. */
const ABOUT = 30;
/** The entities a row names before "+n". */
const ROW_ABOUT = 2;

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
export function groupName(group: string): string {
  // A whole app, as the table's Source picks one.
  if (/^[^:]+:$/.test(group)) return sourceKind(group).label;
  const said = refOf(`${group}:`).ref.replace(/^slack · /, "").replace(/[:/#]+$/, "");
  const kind = sourceKind(group).label;
  return said && said.length <= 48 && !said.includes("://") ? `${kind} · ${said}` : sourceTitle(group);
}

export function useEpisodesBeside({
  sel,
  on,
  episode,
  search,
  tab,
  setTab,
  place,
  setPlace,
  days,
  setDays,
  about,
  aboutName,
  setAbout,
  occurred,
  narrow,
  only,
  narrowed,
  onClear,
  table,
  show,
  onPick,
  onFocus,
}: {
  sel: Selection;
  /** Whether to read the list: a record is open, or about to be. */
  on: boolean;
  /** The record open, or about to be. */
  episode?: string;
  search: { query: string; setQuery: (v: string) => void; q: string; hits: { items?: Item[]; error?: unknown } | null; retry: () => void };
  tab: string;
  setTab: (id: string) => void;
  place: string;
  setPlace: (v: string) => void;
  /** null while a range of dates is on instead. */
  days: string | null;
  setDays: (v: string) => void;
  /** Every id the name goes by, a line each. */
  about: string;
  aboutName: string;
  setAbout: (v: string) => void;
  occurred: object | null;
  /** What else narrows the table, as the request says it. */
  narrow: object;
  /** The records a tile shows, already read. */
  only?: EpisodeRow[];
  narrowed: boolean;
  onClear: () => void;
  /** What the table has read. */
  table: { list?: EpisodeList; rows: EpisodeRow[]; kinds: EpisodeList["kinds"] };
  show: () => void;
  onPick: (id: string) => void;
  onFocus: (f: Focus) => void;
}) {
  const { query, setQuery, q, hits } = search;
  const [sort, setSort] = useState<SortBy>("happened");
  const [desc, setDesc] = useState(true);
  const [n, setN] = useState(0);
  const clearAll = () => {
    setSort("happened");
    setDesc(true);
    onClear();
  };

  // The kinds the memory holds, as its last answer counted them: a tab asks for those of its kinds.
  const [counted, setKinds] = useState<EpisodeList["kinds"] | null>(null);
  const kinds = counted ?? table.kinds;
  const tabKinds = useMemo(() => {
    if (!tab) return [];
    return kinds.map((k) => k.kind).filter((k) => tabOf(k).id === tab);
  }, [tab, kinds]);
  const req = useMemo(
    () => ({
      op: "episodes",
      limit: PAGE,
      ...(tabKinds.length ? { kind: tabKinds } : {}),
      ...(place ? { source: place } : {}),
      ...(about ? { about: about.split("\n") } : {}),
      ...(occurred ? { occurred } : {}),
      ...narrow,
      ...(desc ? {} : { order: "oldest" }),
      ...(sort === "added" ? { by: "recorded" } : {}),
    }),
    [tabKinds.join(","), place, about, JSON.stringify([occurred, narrow]), desc, sort],
  );
  const key = JSON.stringify([sel.org, sel.team, sel.branch, req, n]);
  // A tab with none of its kinds left (the filters changed) lists nothing: no read asks for every kind instead.
  const { cur: own, showMore } = useEpisodeList(key, req, sel, {
    on: on && !only,
    held: tab && !tabKinds.length && kinds.length ? { ...NO_LIST, kinds } : undefined,
    onRead: (list) => setKinds(list.kinds ?? []),
  });
  // Until its own are read, and down to the record opened, the table's.
  const short =
    !!own?.list?.cursor &&
    table.rows.some((r) => r.episode_id === episode) &&
    !own.rows.some((r) => r.episode_id === episode);
  const cur: Got | null = only
    ? { key, rows: only, list: { ...NO_LIST, count: only.length, kinds } }
    : own && !short
      ? own
      : table.list
        ? { key: "", list: { ...table.list, cursor: null }, rows: table.rows }
        : null;
  const list = cur?.list;
  const rows = cur?.rows ?? [];
  useEffect(() => {
    if (short) showMore();
  }, [short, own?.rows.length]);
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

  const sections = (
    <>
      <FilterSection title="When it happened">
        <Seg<string | null> label="When it happened" items={WINDOWS} on={days} set={(d) => setDays(d ?? "")} />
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
            items={[["", "Anyone or anything"], ...abouts.map((a): [string, string] => [a, a === about ? aboutName : displayName(a)])]}
            on={about}
            set={setAbout}
          />
        </FilterSection>
      ) : null}
    </>
  );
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
          onClear={clearAll}
        >
          {sections}
        </SortFilter>
      )}
    </ListBar>
  );

  const cols: HeadCol[] = [
    { label: "Episode" },
    { label: "Source" },
    { label: "About" },
    { label: q ? "When" : sort === "added" ? "Added" : "When" },
  ];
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

  return {
    /** Its rows are read, the record's own among them. */
    ready: !!q || !!only || (!!own && !short),
    /** The table's Filter: the same without its orders, as the table is newest first. */
    filter: (
      <SortFilter narrowed={narrowed} onClear={onClear}>
        {sections}
      </SortFilter>
    ),
    bar,
    tabs: kindTabs,
    list: (
      <>
          {failed ? (
            <p className="lv-pad ap-error" role="alert">
              {errorText(failed)}{" "}
              <button className="ap-btn2" onClick={() => (q ? search.retry() : setN((x) => x + 1))}>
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
                      id={i.episode_id}
                      source={i.source}
                      title={titleOf(i) || sourceTitle(i.source)}
                      line={quoteOf(i.text, 160)}
                      about={[]}
                      at={i.occurred_at}
                      on={episode === i.episode_id}
                      pick={() => {
                        show();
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
                    id={r.episode_id}
                    source={r.source}
                    title={r.title || sourceTitle(r.source)}
                    line={r.line ?? ""}
                    about={r.about}
                    facts={r.facts}
                    at={sort === "added" ? r.recorded_at : r.occurred_at}
                    on={episode === r.episode_id}
                    pick={() => {
                      show();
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
                      clearAll();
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
      </>
    ),
  };
}

/** One record in the list: what it is (and its first line), where it came from, who it is about, and when. */
function Row({
  id,
  source,
  title,
  line,
  about,
  facts,
  at,
  on,
  pick,
}: {
  id: string;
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
      <button data-id={id} className={`lv-item ep-row${on ? " on" : ""}`} aria-current={on || undefined} onClick={pick}>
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
