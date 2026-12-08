import "./advice-page.css";
import "./learned.css";
import "./facts-page.css";
import { useEffect, useMemo, useRef, useState } from "react";
import { errorText } from "../transport";
import { browse } from "../memory/api";
import { ago, displayName, humanize, when } from "../memory/format";
import { Inspector } from "../memory/inspector";
import { CloseButton, FilterSection, ListBar, Pick, SearchBox, SortFilter, splitClass, useFill } from "./listKit";
import type {
  Child,
  Focus,
  Listing,
  OrgType,
  Selection,
} from "../memory/types";

// Studio's Facts page: what the memory knows, rolled up by the entity each fact is about. The list is every entity
// the reader may read (`/browse {op: "ls"}` at `entities`, then at each `entities/<type>`), each with how many facts
// it holds; the one picked (`#/facts/<type>/<key>`) is read beside it as the Explorer reads it. Laid out as Advice
// is: a search, sort and filter by type (listKit.tsx) over the tiles, then the list, and the entity picked beside it;
// with none picked, the list is the page.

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

/** How many entities the list draws at first, and each "Show more" adds. */
const SHOWN = 300;

/** The most entities read for one type: a page of the engine's largest, five times over. */
const PER_TYPE = 5000;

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
  const [got, setGot] = useState<{
    key: string;
    types?: { name: string; entities: number }[];
    rows?: Row[];
    done: boolean;
    error?: unknown;
  } | null>(null);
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
          .map((c) => ({ name: c.name, entities: c.count ?? 0 }));
        if (!live) return;
        setGot({ key, types, rows: [], done: types.length === 0 });
        // Each type's entities, read side by side; the list fills in as each comes (some types take half a minute).
        let rows: Row[] = [];
        let left = types.length;
        await Promise.all(
          types.map(async (t) => {
            const got = await entitiesOf(t.name, sel).catch(() => [] as Row[]);
            rows = [...rows, ...got];
            left -= 1;
            if (live) setGot({ key, types, rows, done: left === 0 });
          }),
        );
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
  const types = cur?.types ?? [];

  const [query, setQuery] = useState("");
  const [type, setType] = useState("");
  const [sort, setSort] = useState<SortBy>("facts");
  const [desc, setDesc] = useState(true);
  // Narrow, a picked entity takes the page; its back link returns to the list until another is picked.
  const [listOnly, setListOnly] = useState(false);
  useEffect(() => setListOnly(false), [entity?.join("/")]);

  const list = useMemo(() => {
    const q = query.trim().toLowerCase();
    const kept = rows.filter(
      (r) =>
        (!type || r.type === type) &&
        (!q || `${r.title} ${r.key} ${r.type}`.toLowerCase().includes(q)),
    );
    const by: Record<SortBy, (a: Row, b: Row) => number> = {
      facts: (a, b) => b.facts - a.facts,
      newest: (a, b) => (b.since ?? 0) - (a.since ?? 0),
      name: (a, b) => a.title.localeCompare(b.title),
    };
    const way = desc ? 1 : -1;
    return [...kept].sort(
      (a, b) => way * by[sort](a, b) || a.title.localeCompare(b.title),
    );
  }, [rows, query, type, sort, desc]);

  const totals = useMemo(
    () => ({
      facts: rows.reduce((t, r) => t + r.facts, 0),
      entities: types.reduce((t, x) => t + x.entities, 0),
      week: rows.filter(
        (r) => r.since && r.since > (Date.now() - 7 * 86_400_000) * 1000,
      ).length,
    }),
    [rows, types],
  );
  const top = [...types].sort((a, b) => b.entities - a.entities)[0];

  // The entity the link names; none, the list alone.
  const picked = entity;
  const pickedRow = picked ? rows.find((r) => same(picked, r.path)) : undefined;
  const split = useRef<HTMLDivElement>(null);
  useFill(split, !!cur && !cur.error && types.length > 0);
  // A page of the list at a time: an org's entities run to tens of thousands.
  const [shown, setShown] = useState(SHOWN);
  useEffect(() => setShown(SHOWN), [query, type, sort, desc]);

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
          <ListBar open={!!picked && !listOnly}>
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
              <FilterSection title="Type">
                <Pick
                  label="Type"
                  items={[
                    ["", "All types"],
                    ...types.map(
                      (t): [string, string] => [
                        t.name,
                        `${humanize(t.name)} (${t.entities.toLocaleString()})`,
                      ],
                    ),
                  ]}
                  on={type}
                  set={setType}
                />
              </FilterSection>
            </SortFilter>
          </ListBar>
          <dl className="lv-tiles">
            <div>
              <dt>Facts</dt>
              <dd>
                {cur.done ? totals.facts.toLocaleString() : "…"}{" "}
                <small>you may read</small>
              </dd>
            </div>
            <div>
              <dt>Entities</dt>
              <dd>
                {totals.entities.toLocaleString()}{" "}
                <small>
                  of {types.length.toLocaleString()}{" "}
                  {types.length === 1 ? "type" : "types"}
                </small>
              </dd>
            </div>
            <div>
              <dt>Most entities</dt>
              <dd>
                {top ? humanize(top.name) : "—"}{" "}
                <small>{top ? top.entities.toLocaleString() : ""}</small>
              </dd>
            </div>
            <div>
              <dt>New this week</dt>
              <dd>
                {cur.done ? totals.week.toLocaleString() : "…"}{" "}
                <small>entities named</small>
              </dd>
            </div>
          </dl>
          <div ref={split} className={splitClass(!!picked, !!picked && !listOnly)}>
            <aside className="lv-list lv-cols-facts fp-list" aria-label="Entities">
              {list.length ? (
                <div className="lv-thead" aria-hidden>
                  <span>Entity</span>
                  <span>Type</span>
                  <span className="lv-c-num">Facts</span>
                  <span>First named</span>
                </div>
              ) : null}
              {list.length ? (
                <ul className="lv-items">
                  {list.slice(0, shown).map((r) => {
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
                            {r.since ? (
                              <span
                                className="lv-item-ago"
                                title={when(r.since)}
                              >
                                {ago(r.since)}
                              </span>
                            ) : null}
                          </span>
                          <span className="lv-item-meta">
                            <span className="lv-c">
                              <span className="lv-tag">{humanize(r.type)}</span>
                            </span>
                            <span className="lv-c lv-c-num ap-muted">
                              {r.facts.toLocaleString()}
                              <span className="lv-k"> {r.facts === 1 ? "fact" : "facts"}</span>
                            </span>
                          </span>
                        </button>
                      </li>
                    );
                  })}
                  {list.length > shown && (
                    <li className="lv-pad">
                      <button className="ap-link" onClick={() => setShown((n) => n + SHOWN)}>
                        Show more ({(list.length - shown).toLocaleString()} left)
                      </button>
                    </li>
                  )}
                </ul>
              ) : (
                <p className="ap-muted lv-pad">
                  {cur.done ? (query || type ? "Nothing matches." : "No entities in this view.") : ""}
                </p>
              )}
              {!cur.done && (
                <p className="ap-muted ap-small lv-pad">
                  Reading {rows.length.toLocaleString()} of {totals.entities.toLocaleString()}…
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
