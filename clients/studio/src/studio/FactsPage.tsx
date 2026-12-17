import "./advice-page.css";
import "./learned.css";
import "./facts-page.css";
import { useEffect, useMemo, useRef, useState } from "react";
import { errorText } from "../transport";
import { browse } from "../memory/api";
import { displayName, humanize } from "../memory/format";
import { Inspector } from "../memory/inspector";
import { Icon } from "../memory/ui";
import { CloseButton, FilterSection, ListBar, Pick, SearchBox, SortFilter, SplitResizer, splitClass, useFill } from "./listKit";
import type {
  Child,
  Focus,
  Listing,
  OrgType,
  Selection,
} from "../memory/types";

// Studio's Facts page: what the memory knows, rolled up by the entity each fact is about. The list is every entity
// the reader may read (`/browse {op: "ls"}` at `entities`, then at each `entities/<type>`), each with how many facts
// it holds, grouped by its type as the Explorer's `entities/` folder is: a row per type, opened to its entities. A
// type's entities are read only once it is wanted (opened, filtered to, holding the entity picked, or every type while
// searching): the page shows from the types' listing alone, and a large memory's tens of thousands of entities
// (dozens of reads of a few hundred KB) aren't read for a list that shows none of them until a type is opened. The
// one picked (`#/facts/<type>/<key>`) is read beside it as the Explorer reads it. The numbers (the tiles, each
// type's facts) come with the types (`ls entities` adds up each type's entities), so they show at once; an engine
// that doesn't send them is added up from the entities as they are read. Laid out as Advice is: a search,
// sort and filter by type (listKit.tsx) over the tiles, then the list, and the entity picked beside it; with none
// picked, the list is the page.

/** An entity as the list shows it: `entities/<type>/<key>`, its name, how many facts it holds. */
type Row = {
  type: string;
  key: string;
  path: string[];
  title: string;
  facts: number;
  /** When its first naming fact holds from (µs), when it has one. */
  since: number | null;
};

type SortBy = "facts" | "newest" | "name";
const SORTS: [SortBy, string, string][] = [
  ["facts", "Most facts", "facts"],
  ["newest", "Newest", "first named"],
  ["name", "Name", "A to Z"],
];

/** How many of a type's entities the list draws when the type is opened, and how many each "Show more" adds. */
const FIRST = 100;
const MORE = 300;

/** The most entities read for one type: a page of the engine's largest, five times over. */
const PER_TYPE = 5000;

/** The folder `ls entities` files untyped entities under: those whose id names no type (`billing deploy`, not
 *  `deal:42`), as goal-blind extraction names what it reads where no schema types it. It is no type. */
const UNTYPED = "_";
/** A type as the page names it: the untyped folder as "Untyped" (the Schema page's word), not as `_`. */
const typeName = (t: string) => (t === UNTYPED ? "Untyped" : humanize(t));

/** Every entity of a type the reader may read, page by page (the engine lists at most 1,000 at once). */
async function entitiesOf(type: string, sel: Selection): Promise<Row[]> {
  const rows: Row[] = [];
  let after: string | undefined;
  do {
    const l = await browse<Listing>(
      {
        op: "ls",
        path: ["entities", type],
        limit: 1000,
        ...(after ? { after } : {}),
      },
      sel,
    );
    for (const c of l.children as (Child & { since?: number | null })[]) {
      if (c.kind !== "entity") continue;
      rows.push({
        type,
        key: c.name,
        path: c.path,
        // The server's name, else the key read as words (an opaque id as its type and date), as the Explorer names it.
        title: displayName(c.entity ?? `${type}:${c.name}`, { title: c.title, since: c.since }),
        facts: c.count ?? 0,
        since: c.since ?? null,
      });
    }
    after = l.next ?? undefined;
  } while (after && rows.length < PER_TYPE);
  return rows;
}

/** An entity type as `ls entities` lists it: how many entities it holds and, from an engine that adds them up,
 * how many facts they hold, when the newest was first recorded (µs) and how many were in the last week. */
type TypeRow = {
  name: string;
  entities: number;
  facts?: number;
  newest?: number;
  week?: number;
};

/** What the page has read: the types, then each type's entities as they come. */
type Got = {
  key: string;
  types?: TypeRow[];
  rows?: Row[];
  /** The types whose entities are read. */
  read?: string[];
  /** The types whose entities couldn't be read (each with a "Try again"). */
  failed?: string[];
  /** Whether every type is read or failed. */
  done: boolean;
  error?: unknown;
};

/** `g` with `done` as its types say: every one read or failed. */
const settle = (g: Got): Got => ({
  ...g,
  done: (g.read?.length ?? 0) + (g.failed?.length ?? 0) >= (g.types?.length ?? 0),
});

const same = (a: string[] | undefined, b: string[]) =>
  !!a && a.length === b.length && a.every((x, i) => x === b[i]);

export function FactsPage({
  sel,
  admin,
  me,
  schema,
  entity,
  onPick,
  onClose,
  onFocus,
}: {
  sel: Selection;
  admin: boolean;
  /** The signed-in person as memstore names them, for an entity's owner panel. */
  me?: string;
  /** The org's schema, for each entity's typed fields; absent until read. */
  schema?: Map<string, OrgType>;
  /** The entity the link names (`entities/<type>/<key>`). */
  entity?: string[];
  onPick: (path: string[]) => void;
  /** Closes the entity open, back to the list alone (`#/facts`). */
  onClose: () => void;
  /** Anything else an entity's page links to (an episode, a search): opened where it lives. */
  onFocus: (f: Focus) => void;
}) {
  const [n, setN] = useState(0);
  const key = JSON.stringify([sel.org, sel.team, sel.branch, n]);
  const [got, setGot] = useState<Got | null>(null);
  // The types whose entities were asked for under the view's key (each is read once, whether it comes or fails).
  const asked = useRef<{ key: string; types: Set<string> }>({ key: "", types: new Set() });
  // A type's entities, added to what is read once they come; a type that can't be read is marked so, to try again.
  const readType = (name: string, k: string) => {
    if (asked.current.key !== k) asked.current = { key: k, types: new Set() };
    asked.current.types.add(name);
    return entitiesOf(name, sel).then(
      (more) =>
        setGot((g) =>
          g?.key === k ? settle({ ...g, rows: [...(g.rows ?? []), ...more], read: [...(g.read ?? []), name] }) : g,
        ),
      () =>
        setGot((g) => (g?.key === k ? settle({ ...g, failed: [...(g.failed ?? []), name] }) : g)),
    );
  };
  const retryType = (name: string) => {
    setGot((g) => (g?.key === key ? { ...g, failed: g.failed?.filter((t) => t !== name), done: false } : g));
    void readType(name, key);
  };
  useEffect(() => {
    let live = true;
    (async () => {
      try {
        const top = await browse<Listing>(
          { op: "ls", path: ["entities"] },
          sel,
        );
        const types = top.children
          .filter((c) => c.kind === "folder")
          .map((c) => {
            const t = c as Child & { facts?: number; newest?: number; named_week?: number };
            return {
              name: t.name,
              entities: t.count ?? 0,
              facts: t.facts,
              newest: t.newest,
              week: t.named_week,
            };
          });
        if (!live) return;
        // Each type's entities are read once wanted (below), side by side; the list fills in as each comes.
        setGot({ key, types, rows: [], read: [], failed: [], done: types.length === 0 });
      } catch (error) {
        if (live) setGot({ key, error, done: true });
      }
    })();
    return () => {
      live = false;
    };
  }, [key]);
  const cur = got?.key === key ? got : null;
  const rows = useMemo(() => cur?.rows ?? [], [cur]);
  const types = useMemo(() => cur?.types ?? [], [cur]);
  const read = useMemo(() => new Set(cur?.read ?? []), [cur]);
  const failed = useMemo(() => new Set(cur?.failed ?? []), [cur]);

  const [query, setQuery] = useState("");
  const [type, setType] = useState("");
  const [sort, setSort] = useState<SortBy>("facts");
  const [desc, setDesc] = useState(true);
  // Narrow, a picked entity takes the page; its back link returns to the list until another is picked.
  const [listOnly, setListOnly] = useState(false);
  useEffect(() => setListOnly(false), [entity?.join("/")]);

  const q = query.trim().toLowerCase();
  // Whether the types' listing adds up what each holds (an engine from before it doesn't).
  const summed = types.length > 0 && types.every((t) => t.facts != null);
  // A group per type, as the Explorer's `entities/` lists them: each with its entities the search leaves, in the
  // sort's order. The types come in the sort's order of what the types' listing says of them (most facts, newest, A to
  // Z), known before any type's entities are read, so a type read late doesn't move the others; from an engine that
  // doesn't add them up, by how many entities each holds. Searching, a type with nothing that matches (or not read
  // yet) is left out.
  const groups = useMemo(() => {
    const by: Record<SortBy, (a: Row, b: Row) => number> = {
      facts: (a, b) => b.facts - a.facts,
      newest: (a, b) => (b.since ?? 0) - (a.since ?? 0),
      name: (a, b) => a.title.localeCompare(b.title),
    };
    const way = desc ? 1 : -1;
    const of = new Map<string, Row[]>();
    for (const r of rows) {
      if (q && !`${r.title} ${r.key} ${r.type}`.toLowerCase().includes(q)) continue;
      of.set(r.type, [...(of.get(r.type) ?? []), r]);
    }
    return types
      .filter((t) => (!type || t.name === type) && (!q || of.has(t.name)))
      .sort((a, b) => {
        if (sort === "name") return way * typeName(a.name).localeCompare(typeName(b.name));
        const of = (t: TypeRow) =>
          (sort === "facts" ? t.facts : t.newest) ?? (summed ? 0 : t.entities);
        return way * (of(b) - of(a)) || b.entities - a.entities || a.name.localeCompare(b.name);
      })
      .map((t) => {
        const items = (of.get(t.name) ?? []).sort(
          (a, b) => way * by[sort](a, b) || a.title.localeCompare(b.title),
        );
        const matched = items.reduce((n, r) => n + r.facts, 0);
        return {
          ...t,
          items,
          read: read.has(t.name),
          failed: failed.has(t.name),
          // Its facts: the type's whole count where the listing gave it (the search aside), else those read.
          facts: !q && t.facts != null ? t.facts : read.has(t.name) ? matched : undefined,
        };
      });
  }, [rows, types, summed, read, failed, q, type, sort, desc]);

  // The tiles: from the types' listing where it adds them up, else from the entities read (once every type is).
  const totals = useMemo(
    () => ({
      facts: summed
        ? types.reduce((t, x) => t + (x.facts ?? 0), 0)
        : rows.reduce((t, r) => t + r.facts, 0),
      entities: types.reduce((t, x) => t + x.entities, 0),
      week: summed
        ? types.reduce((t, x) => t + (x.week ?? 0), 0)
        : rows.filter((r) => r.since && r.since > (Date.now() - 7 * 86_400_000) * 1000).length,
    }),
    [rows, types, summed],
  );
  // The types an id names: untyped entities aren't one (a memory no schema types holds only those).
  const typed = types.filter((t) => t.name !== UNTYPED);
  const untyped = typed.length < types.length;
  const top = [...typed].sort((a, b) => b.entities - a.entities)[0];
  // With no type to group by, the untyped entities are the list itself: no `Untyped` row to open them under.
  const flat = typed.length === 0;

  // The entity the link names; none, the list alone.
  const picked = entity;
  const pickedRow = picked ? rows.find((r) => same(picked, r.path)) : undefined;
  const split = useRef<HTMLDivElement>(null);
  useFill(split, !!cur && !cur.error && types.length > 0);
  // Which types are open: one opened or closed by hand stays so until the search or the type filter changes; the
  // rest are open while searching, when one type is all the list holds, and for the entity picked; a flat list always.
  const [toggled, setToggled] = useState<Record<string, boolean>>({});
  useEffect(() => setToggled({}), [q, type]);
  const isOpen = (t: string) =>
    flat || (toggled[t] ?? (!!q || groups.length === 1 || picked?.[1] === t));
  // The types whose entities the page needs now: those open (each type while searching), the one filtered to and the
  // picked entity's; every type from an engine that doesn't add up each type's facts (the tiles are added up from
  // the entities then).
  const wanted = useMemo(
    () =>
      types
        .map((t) => t.name)
        .filter(
          (t) =>
            !summed ||
            flat ||
            !!q ||
            t === type ||
            picked?.[1] === t ||
            (toggled[t] ?? groups.length === 1),
        ),
    [types, summed, flat, q, type, picked?.join("/"), toggled, groups.length],
  );
  useEffect(() => {
    if (!cur || cur.error) return;
    for (const t of wanted) {
      if (asked.current.key === key && asked.current.types.has(t)) continue;
      void readType(t, key);
    }
  }, [wanted, cur?.key]);
  // Whether a type the page needs is still being read.
  const reading = wanted.some((t) => !read.has(t) && !failed.has(t));
  // A page of a type's entities at a time: one type can hold thousands.
  const [shown, setShown] = useState<Record<string, number>>({});
  useEffect(() => setShown({}), [q, type, sort, desc]);

  // The search and filter: over the tiles, and beside an open entity over the list's column alone.
  const bar = (
          <ListBar open={!!picked && !listOnly} title="Facts">
            <SearchBox value={query} onChange={setQuery} label="Search entities" />
            <SortFilter
              sorts={SORTS}
              sort={sort}
              setSort={setSort}
              desc={desc}
              setDesc={setDesc}
              narrowed={!!type}
              onClear={() => {
                setSort("facts");
                setDesc(true);
                setType("");
              }}
            >
              {typed.length ? (
                <FilterSection title="Type">
                  <Pick
                    label="Type"
                    items={[
                      ["", "All types"],
                      ...types.map(
                        (t): [string, string] => [
                          t.name,
                          `${typeName(t.name)} (${t.entities.toLocaleString()})`,
                        ],
                      ),
                    ]}
                    on={type}
                    set={setType}
                  />
                </FilterSection>
              ) : null}
            </SortFilter>
          </ListBar>
  );

  return (
    <div className="studio ap lr ad">
      <header className="lv-top">
        <div>
          <h1>Facts</h1>
          <p className="ap-muted">
            What the memory knows, rolled up by the person, deal, repo or thing
            each fact is about.
          </p>
        </div>
      </header>
      {cur?.error ? (
        <p className="ap-pad ap-error" role="alert">
          {errorText(cur.error)}{" "}
          <button className="ap-btn2" onClick={() => setN((x) => x + 1)}>
            Try again
          </button>
        </p>
      ) : !cur ? (
        <p className="ap-pad ap-muted">Reading what it knows…</p>
      ) : types.length === 0 ? (
        <p className="ap-pad ap-muted">
          No facts here yet, or none you may read. Facts are learned from what
          the memory reads: connect a source or import a file, and what it says
          about each entity shows here.
        </p>
      ) : (
        <>
          {!(picked && !listOnly) && bar}
          <dl className="lv-tiles">
            <div>
              <dt>Facts</dt>
              <dd>
                {summed || cur.done ? totals.facts.toLocaleString() : "…"}{" "}
                <small>you may read</small>
              </dd>
            </div>
            <div>
              <dt>Entities</dt>
              <dd>
                {totals.entities.toLocaleString()}{" "}
                <small>
                  {typed.length
                    ? `of ${typed.length.toLocaleString()} ${typed.length === 1 ? "type" : "types"}${
                        untyped ? " and untyped" : ""
                      }`
                    : "untyped"}
                </small>
              </dd>
            </div>
            {top ? (
              <div>
                <dt>Most entities</dt>
                <dd>
                  {humanize(top.name)} <small>{top.entities.toLocaleString()}</small>
                </dd>
              </div>
            ) : null}
            <div>
              <dt>New this week</dt>
              <dd>
                {summed || cur.done ? totals.week.toLocaleString() : "…"}{" "}
                <small>entities named</small>
              </dd>
            </div>
          </dl>
          <div ref={split} className={splitClass(!!picked, !!picked && !listOnly)}>
            <SplitResizer />
            <aside className="lv-list lv-cols-facts fp-list" aria-label="Entities">
              {picked && !listOnly && bar}
              {groups.length ? (
                <div className="lv-thead" aria-hidden>
                  <span>Entity</span>
                  <span className="lv-c-num">Facts</span>
                </div>
              ) : null}
              {groups.length ? (
                <ul className="lv-items">
                  {groups.map((g) => {
                    const open = isOpen(g.name);
                    const n = shown[g.name] ?? FIRST;
                    const id = `fp-type-${g.name}`;
                    return (
                      <li key={g.name} className="fp-group">
                        {flat ? null : (
                          <button
                            className="lv-item fp-type"
                            aria-expanded={open}
                            aria-controls={id}
                            onClick={() => setToggled((t) => ({ ...t, [g.name]: !open }))}
                          >
                            <span className="lv-item-top">
                              <span className="lv-item-title">
                                <span className={`fp-caret${open ? " open" : ""}`} aria-hidden>
                                  <Icon name="chevron" size={12} />
                                </span>
                                {typeName(g.name)}
                                <span className="fp-type-count">
                                  {(q ? g.items.length : g.entities).toLocaleString()}
                                </span>
                              </span>
                            </span>
                            <span className="lv-item-meta">
                              <span className="lv-c lv-c-num ap-muted">
                                {g.facts != null ? (
                                  <>
                                    {g.facts.toLocaleString()}
                                    <span className="lv-k"> {g.facts === 1 ? "fact" : "facts"}</span>
                                  </>
                                ) : g.failed ? (
                                  "—"
                                ) : (
                                  "…"
                                )}
                              </span>
                            </span>
                          </button>
                        )}
                        {open && (
                          <ul className={`fp-type-items${flat ? " fp-flat" : ""}`} id={id}>
                            {g.failed ? (
                              <li className="ap-small fp-type-note">
                                <span className="ap-error">Couldn’t read these.</span>{" "}
                                <button className="ap-link" onClick={() => retryType(g.name)}>
                                  Try again
                                </button>
                              </li>
                            ) : !g.read ? (
                              <li className="ap-muted ap-small fp-type-note">Reading…</li>
                            ) : (
                              g.items.slice(0, n).map((r) => {
                                const on = !!picked && same(picked, r.path);
                                return (
                                  <li key={r.path.join("/")}>
                                    <button
                                      className={`lv-item${on ? " on" : ""}`}
                                      aria-current={on || undefined}
                                      onClick={() => {
                                        setListOnly(false);
                                        onPick(r.path);
                                      }}
                                    >
                                      <span className="lv-item-top">
                                        <span className="lv-item-title">{r.title}</span>
                                      </span>
                                      <span className="lv-item-meta">
                                        <span className="lv-c lv-c-num ap-muted">
                                          {r.facts.toLocaleString()}
                                          <span className="lv-k"> {r.facts === 1 ? "fact" : "facts"}</span>
                                        </span>
                                      </span>
                                    </button>
                                  </li>
                                );
                              })
                            )}
                            {g.read && g.items.length > n && (
                              <li className="fp-type-note">
                                <button
                                  className="ap-link"
                                  onClick={() => setShown((m) => ({ ...m, [g.name]: n + MORE }))}
                                >
                                  Show more ({(g.items.length - n).toLocaleString()} left)
                                </button>
                              </li>
                            )}
                            {/* Read up to PER_TYPE: a type holding more says the list is short (the search
                                reads only what is listed, so it can't find the rest). */}
                            {g.read && !q && g.items.length < g.entities && (
                              <li className="ap-muted ap-small fp-type-note">
                                {g.items.length.toLocaleString()} of {g.entities.toLocaleString()} are read here; the
                                Explorer lists every one.
                              </li>
                            )}
                          </ul>
                        )}
                      </li>
                    );
                  })}
                </ul>
              ) : (
                <p className="ap-muted lv-pad">
                  {!reading ? (query || type ? "Nothing matches." : "No entities in this view.") : ""}
                </p>
              )}
              {reading && (
                <p className="ap-muted ap-small lv-pad">
                  Reading {rows.length.toLocaleString()} of{" "}
                  {types
                    .filter((t) => wanted.includes(t.name))
                    .reduce((n, t) => n + t.entities, 0)
                    .toLocaleString()}
                  …
                </p>
              )}
            </aside>
            {picked ? (
              <article
                className="lv-detail fp-detail"
                aria-label={pickedRow?.title ?? picked.join("/")}
              >
                <div className="fp-detail-bar">
                  <button
                    className="ap-link lv-back"
                    onClick={() => setListOnly(true)}
                  >
                    ← All entities
                  </button>
                  <CloseButton onClose={onClose} />
                </div>
                {/* The Explorer's entity page, in the memory browser's styles (scoped to `.memory`). */}
                <div className="memory fp-entity">
                  <Inspector
                    key={picked.join("/")}
                    focus={{ kind: "entity", path: picked }}
                    sel={sel}
                    // Another entity it links to opens here too; anything else where it lives.
                    onFocus={(f) =>
                      f.kind === "entity" ? onPick(f.path) : onFocus(f)
                    }
                    schema={schema}
                    admin={admin}
                    me={me}
                  />
                </div>
              </article>
            ) : null}
          </div>
        </>
      )}
    </div>
  );
}
