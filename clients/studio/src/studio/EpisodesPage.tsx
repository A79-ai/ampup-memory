import "./advice-page.css";
import "./learned.css";
import "./facts-page.css";
import "./episodes-page.css";
import "./episodes-table.css";
import { useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { errorText } from "../transport";
import { browse, keptBrowse, searchAll } from "../memory/api";
import { day, displayName, plain, sourceKind, sourceTitle, when } from "../memory/format";
import { optionsOf, setOptions, subscribe } from "../memory/hashOptions";
import { initials, Inspector } from "../memory/inspector";
import { groupOf, refOf } from "../memory/sourceLinks";
import type { EpisodeList, EpisodeRow, Focus, Listing, Named, OrgType, Selection } from "../memory/types";
import { Icon } from "../memory/ui";
import type { Answer, Item } from "../memory/universal";
import {
  appOf,
  channelIn,
  fold,
  kindIn,
  isWith,
  kindMark,
  kindOf,
  length,
  markOf,
  NO_LIST,
  OTHER,
  PAGE,
  short,
  tabOf,
  TABS,
  thingOf,
  useEpisodeList,
  whoOf,
  type Known,
  type MarkOf,
  type Thing,
  type Who,
} from "./episodeRows";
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
import { stamp } from "./Trace";
import { WorthALook, type Worth } from "./worthLook";
import "./traces.css";

// Studio's Episodes page: the source records the memory was given (a meeting's transcript, a Slack thread, an email,
// a pull request, a ticket, a document), newest first, each read whole beside the list. The list is the memory's own
// (`/browse {op: "episodes"}`): only what the reader may read, a page at a time. Typing in the search asks the
// memory's search instead and lists the records it finds, best match first. The kinds as tabs, what is worth a look,
// then the search and the table Traces has (listKit.tsx), whose headings and cells filter it too.

const PRIORITIES = ["Urgent", "High", "Medium", "Low"];

const DAY_MS = 86_400_000;
/** A feed that has sent this many, and none for this many days, is one that went quiet. */
const FEED = 100;
const QUIET_DAYS = 14;
/** The least a week's busiest company is about to be worth saying. */
const BUSY = 3;

/** What the search finds that is no source record: the memory's own writing and an agent's sessions. */
const NOT_RECORDS = new Set(["fact", "advice", "skill", "session"]);
/** Whether a source the search found is a source record, as the list takes one: of a person's own filings, only text
 * or a recording they added in Studio and what a program filed with a service key, never an agent's notes. */
const isRecord = (source: string) =>
  !source.startsWith("mcp:remember_memory:") ||
  source.startsWith("mcp:remember_memory:key:") ||
  /:memstore:(learn|recording)(:|$)/.test(source);

/** The filters, each "" where it is off. `about` is every id one name goes by, a line each. */
type Filters = { from: string; about: string; aboutName: string; days: string; since: string; until: string; priority: string };
const NONE: Filters = { from: "", about: "", aboutName: "", days: "", since: "", until: "", priority: "" };
/** The link's options, where the tab and the filters are kept: a reload or a shared link opens on the same list. */
const readOptions = () => optionsOf(location.hash).toString();
/** The dates picked, the earlier first whichever box each is in. */
const datesOf = (f: Filters) => (f.since && f.until && f.since > f.until ? [f.until, f.since] : [f.since, f.until]);
/** A `YYYY-MM-DD` as the start of that day here (µs), `plus` days on. */
function dayAt(date: string, plus = 0): number {
  const [y = 0, m = 1, d = 1] = date.split("-").map(Number);
  return new Date(y, m - 1, d + plus).getTime() * 1000;
}
/** Today here, as a date input says it. */
const today = () => new Date().toLocaleDateString("en-CA");
const niceDay = (date: string) =>
  new Date(dayAt(date) / 1000).toLocaleDateString(undefined, { month: "short", day: "numeric" });
function rangeSaid(f: Filters): string {
  const [since, until] = datesOf(f);
  if (since && until) return since === until ? niceDay(since) : `${niceDay(since)} to ${niceDay(until)}`;
  return since ? `Since ${niceDay(since)}` : until ? `Up to ${niceDay(until)}` : "";
}
/** How far back the list goes: a number of days, or all of it. */
const WINDOWS: [string, string][] = [
  ["", "Any time"],
  ["7", "7 days"],
  ["30", "30 days"],
  ["90", "90 days"],
];

/** The entities the About filter offers, at most: those the rows read so far are about, most common first. */
const ABOUT = 30;
/** A group of sources (a channel, a repository) as the filter and the tile name it. */
function groupName(group: string): string {
  // A whole app, as the table's Source picks one.
  if (/^[^:]+:$/.test(group)) return sourceKind(group).label;
  const said = refOf(`${group}:`).ref.replace(/^slack · /, "").replace(/[:/#]+$/, "");
  const kind = sourceKind(group).label;
  return said && said.length <= 48 && !said.includes("://") ? `${kind} · ${said}` : sourceTitle(group);
}
/** What a source to filter by is called: an app, a channel, or the repository or place the Filter offers. */
function placeName(from: string, channels: Known["channels"]): string {
  const app = appOf(from, channels);
  return /[:/]$/.test(from) || app.startsWith("#") ? app : groupName(from);
}
/** The window the filters ask for (µs), if any. */
function windowOf(f: Filters): { gte?: number; lt?: number } | null {
  if (f.days) return { gte: (Math.floor(Date.now() / DAY_MS) - Number(f.days)) * DAY_MS * 1000 };
  const [since, until] = datesOf(f);
  if (!since && !until) return null;
  return { ...(since ? { gte: dayAt(since) } : {}), ...(until ? { lt: dayAt(until, 1) } : {}) };
}
const within = (at: number, w: ReturnType<typeof windowOf>) => !w || (at >= (w.gte ?? -Infinity) && at < (w.lt ?? Infinity));
/** 1,418 as "1.4k", so the tabs stay in a line. */
const few = (n: number) => (n < 1000 ? String(n) : `${(n / 1000).toFixed(1).replace(/\.0$/, "")}k`);

type Found = { key: string; items?: EpisodeRow[]; error?: unknown };
/** What is worth a look: a click shows its episodes, those already read (`rows`) or all of a kind. */
type Tile = Omit<Worth, "go" | "on"> & {
  token: string;
  /** The episodes it is about, already read; else every one of `kind`. */
  rows?: EpisodeRow[];
  kind?: string;
};
/** The tiles last read, by whose memory: shown at once on coming back, while they are read again. */
const seenTiles = new Map<string, Tile[]>();
/** The memory with nothing narrowing it: the list as the page opens, and what its tabs count. */
const WHOLE = { op: "episodes", grouped: true, limit: PAGE };
/** A choice in a heading's or a cell's list. */
type Choice = { key: string; label: string; on: boolean; face?: boolean; outside?: boolean; square?: boolean; pick: () => void };
/** `live`: a heading's people, deals or sources, more of them read while it is open. */
type PopAt = { title: string; find?: string; items: Choice[]; live?: "people" | "deals" | "sources"; dates?: boolean; x: number; y: number };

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
  /** Anything else the page links to: opened where it lives. */
  onFocus: (f: Focus) => void;
}) {
  const [query, setQuery] = useState("");
  const options = useSyncExternalStore(subscribe, readOptions);
  const tab = new URLSearchParams(options).get("tab") ?? "";
  const f = useMemo(() => {
    const p = new URLSearchParams(options);
    return Object.fromEntries(Object.keys(NONE).map((k) => [k, p.get(k) ?? ""])) as Filters;
  }, [options]);
  const [tile, setTile] = useState("");
  const [sorted, setSorted] = useState<{ by: "minutes" | "amount"; desc: boolean } | null>(null);
  const [grown, setGrown] = useState(false);
  // The records of each row opened out, by its first's id; null where they couldn't be read.
  const [kids, setKids] = useState<{ [id: string]: EpisodeRow[] | null }>({});
  const [pop, setPop] = useState<PopAt | null>(null);
  const [n, setN] = useState(0);
  const panel = useSidePanel(episode);
  const narrow = (change: Partial<Filters>) => setOptions(change);
  const pickTab = (id: string) => {
    setOptions({ tab: id, priority: "" });
    setTile("");
    setSorted(null);
  };
  // Escape closes the record open; first what is over it, or what is typed in a box.
  useEffect(() => {
    if (!episode) return;
    const esc = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || e.defaultPrevented || document.querySelector("dialog[open], [role=dialog]")) return;
      if (!(e.target as HTMLInputElement).value) onClose();
    };
    addEventListener("keydown", esc, true);
    return () => removeEventListener("keydown", esc, true);
  });

  // The search waits for the typing to pause.
  const [q, setQ] = useState("");
  useEffect(() => {
    const t = setTimeout(() => setQ(query.trim()), 300);
    return () => clearTimeout(t);
  }, [query]);

  // What is worth a look, from the whole memory rather than what the filters leave: read once, its place
  // held meanwhile so the list doesn't move when it comes.
  const who = [sel.org, sel.team, sel.branch].join("|");
  const [tiles, setTiles] = useState<Tile[] | null>(() => seenTiles.get(who) ?? null);
  // The memory with nothing narrowing it: the tabs' counts and what there is to filter by stay its own.
  const [whole, setWhole] = useState<EpisodeList | null>(() => keptBrowse<EpisodeList>(WHOLE, sel) ?? null);
  const kinds = useMemo(() => whole?.kinds ?? [], [whole]);
  const [channels, setChannels] = useState<Known["channels"]>(new Map());
  useEffect(() => {
    let live = true;
    const all = browse<EpisodeList>(WHOLE, sel).catch(() => null);
    // The tabs and filters wait on this read alone, not on the tiles' others.
    void all.then((read) => live && setWhole((w) => read ?? w ?? NO_LIST));
    void Promise.all([all, tilesOf(all, sel)]).then(([read, found]) => {
      if (read) seenTiles.set(who, found);
      if (live) setTiles(found);
    });
    return () => {
      live = false;
    };
  }, [who]);
  const lit = tiles?.find((t) => t.key === tile);

  // Documents is what no other tab names: its kinds are known once the memory's are.
  const tabKinds = useMemo(
    () => (tab ? (TABS.find((t) => t.id === tab)?.kinds ?? kinds.map((k) => k.kind).filter((k) => tabOf(k) === OTHER)) : []),
    [tab, kinds],
  );
  const occurred = windowOf(f);
  const req = useMemo(
    () => ({
      op: "episodes",
      grouped: true,
      limit: PAGE,
      ...(tabKinds.length ? { kind: tabKinds } : {}),
      ...(f.from ? { source: f.from } : {}),
      ...(f.about ? { about: f.about.split("\n") } : {}),
      ...(occurred ? { occurred } : {}),
      ...(f.priority ? { ticket: { priority: f.priority } } : {}),
      ...(lit?.kind ? { kind: lit.kind } : {}),
    }),
    [tabKinds.join(","), f, lit],
  );
  const key = JSON.stringify([who, req, n, tile]);
  // A tile's own episodes are read already: the filters narrow those. A tab with none of its kinds
  // lists nothing: no read asks for every kind instead.
  const kept = lit?.rows?.filter((e) => e.source.startsWith(f.from) && isWith(e, f.about) && within(e.occurred_at, occurred));
  const none = !!tab && !tabKinds.length;
  const { cur, showMore } = useEpisodeList(none && !whole ? null : key, req, sel, {
    held: kept || none ? { ...NO_LIST, episodes: kept ?? [], count: kept?.length ?? 0, kinds } : undefined,
    onRead: (list) => !tab && !lit && Object.values(f).every((v) => !v) && setWhole(list),
  });
  const list = cur?.list;
  const rows = cur?.rows ?? [];

  // Reaching the last row reads the next page: not a search's last row, nor again by itself once a read has failed.
  const column = useRef<HTMLElement>(null);
  const end = useRef<HTMLLIElement>(null);
  useEffect(() => {
    if (q || !end.current || !cur?.list?.cursor || cur.more || cur.stuck) return;
    const seen = new IntersectionObserver((es) => es.some((e) => e.isIntersecting) && showMore(), {
      root: column.current,
      rootMargin: "400px",
    });
    seen.observe(end.current);
    return () => seen.disconnect();
  });

  // Sorted, the rest is read too: the longest call may be the oldest.
  useEffect(() => {
    if (sorted && !q && !cur?.stuck) showMore(200);
  }, [sorted, q, cur]);

  // The channels' names (their sources carry only an id): a permalink's from its records' titles, those read already
  // first; else where the host gives their folders one.
  const learn = (records: EpisodeRow[]) => {
    const said = records.flatMap((r): [string, string][] => {
      const name = channelIn(r);
      return name ? [[groupOf(r.source), name]] : [];
    });
    if (said.some(([s]) => !channels.has(s))) setChannels((was) => new Map([...said.reverse(), ...was]));
    return new Set(said.map(([s]) => s));
  };
  useEffect(() => void learn([...(whole?.episodes ?? []), ...(cur?.rows ?? [])]), [whole, cur]);
  const slack = [...new Set([...(whole?.groups ?? []), ...(list?.groups ?? [])].map((g) => g.source))].filter((s) => kindIn(s) === "slack");
  const unnamed = [...new Set(slack.filter((s) => !/:#|:\/\//.test(s)).map(groupOf))].sort();
  useEffect(() => {
    if (!unnamed.length) return;
    let live = true;
    Promise.allSettled(unnamed.map((p) => browse<Listing>({ op: "ls", path: ["sources", ...p.split(":")] }, sel))).then((read) => {
      if (!live) return;
      const folders = read.flatMap((r) => (r.status === "fulfilled" ? (r.value.children ?? []) : []));
      const said = folders.flatMap((c): [string, string][] => (c.title ? [[c.path.slice(1).join(":"), c.title]] : []));
      if (said.length) setChannels((was) => new Map([...was, ...said]));
    });
    return () => {
      live = false;
    };
  }, [who, unnamed.join(",")]);
  // Permalinks' channels no row has named, read once the Source list is opened: the newest Slack records and the busiest
  // channels, then the newest of those still unnamed. One read at a time: each goes over the whole memory on the server.
  const linked = slack.filter((s) => s.includes("://"));
  const linksRead = useRef(false);
  const [naming, setNaming] = useState(false);
  useEffect(() => {
    if (pop?.live !== "sources" || !whole || !linked.length || linksRead.current) return;
    linksRead.current = true;
    setNaming(true);
    const read = async () => {
      let left: string[] | undefined;
      for (;;) {
        const l = await browse<EpisodeList>({ op: "episodes", limit: 200, ...(left ? { source: left } : { kind: "slack" }) }, sel);
        const said = learn(l.episodes);
        const next = (left ?? [...new Set([...linked, ...l.groups.map((g) => g.source).filter((s) => s.includes("://"))])].slice(0, 50)).filter(
          (s) => !said.has(s) && !channels.has(s),
        );
        if (!next.length || next.length === left?.length) return;
        left = next;
      }
    };
    read()
      .catch(() => (linksRead.current = false))
      .finally(() => setNaming(false));
  }, [pop?.live, whole, linked.length]);

  // Searching: the memory's search, its source records alone, best match first.
  const searchKey = JSON.stringify([who, q]);
  const [found, setFound] = useState<Found | null>(null);
  const [asked, setAsked] = useState(0);
  useEffect(() => {
    if (!q) return;
    let live = true;
    searchAll<Answer>(q, {}, sel).then(
      async (a) => {
        const seen = new Set<string>();
        const items = [...(a.named ?? []), ...(a.passages ?? [])].filter((i) => {
          if (NOT_RECORDS.has(i.kind) || !isRecord(i.source) || !i.episode_id || seen.has(i.episode_id)) return false;
          seen.add(i.episode_id);
          return true;
        });
        // The same records as the list has them, for what a hit doesn't say: who is in them, their state, their length.
        const ids = items.map((i) => i.episode_id!);
        const listed = ids.length
          ? await browse<EpisodeList>({ op: "episodes", ids, limit: 200 }, sel).catch(() => null)
          : null;
        const rows = new Map((listed?.episodes ?? []).map((e) => [e.episode_id, e]));
        if (live) setFound({ key: searchKey, items: items.map((i) => rows.get(i.episode_id!) ?? asRow(i)) });
      },
      (error) => live && setFound({ key: searchKey, error }),
    );
    return () => {
      live = false;
    };
  }, [searchKey, asked]);
  const hits = q && found?.key === searchKey ? found : null;
  const matched = useMemo(() => {
    const w = windowOf(f);
    return (hits?.items ?? []).filter(
      (i) =>
        i.source.startsWith(f.from) &&
        isWith(i, f.about) &&
        (!f.priority || i.says?.priority === f.priority) &&
        within(i.occurred_at, w) &&
        (!lit || (lit.rows ? lit.rows.some((r) => [r.episode_id, ...(r.parts ?? [])].includes(i.episode_id)) : i.kind === lit.kind)),
    );
  }, [hits, f, lit]);

  // The tabs: every kind the memory holds, each with its count, whatever narrows the list.
  const tabs = useMemo(() => {
    const count = new Map<string, number>();
    const add = (kind: string, by: number) => count.set(tabOf(kind).id, (count.get(tabOf(kind).id) ?? 0) + by);
    for (const k of kinds) add(k.kind, k.count);
    const all = [...count.values()].reduce((a, b) => a + b, 0);
    return [
      { id: "", label: "All", what: "episodes", n: all },
      ...[...TABS, OTHER].filter((t) => count.has(t.id) || t.id === tab).map((t) => ({ ...t, n: count.get(t.id) ?? 0 })),
    ];
  }, [kinds, tab]);
  const onTab = tabs.find((t) => t.id === tab) ?? tabs[0]!;

  // The rows as a person would say them.
  const known = useMemo<Known>(() => {
    const domains = new Set(me?.includes("@") ? [me.split("@")[1]!.toLowerCase()] : []);
    for (const r of [...(whole?.episodes ?? []), ...rows, ...matched])
      for (const p of r.says?.people ?? []) if (p.id?.startsWith("rep:") && p.id.includes("@")) domains.add(p.id.split("@")[1]!.toLowerCase());
    return { domains, own: new Set([sel.org ?? "", ...[...domains].map((d) => d.split(".")[0]!)].map(plain).filter(Boolean)), channels };
  }, [whole, rows, matched, me, sel.org, channels]);
  const things = useMemo(() => {
    const said = (q ? matched.filter((i) => !tab || tabOf(kindOf(i.source)).id === tab) : rows).map((r) => thingOf(r, known));
    const one = fold(said);
    if (!sorted) return one;
    const { by, desc } = sorted;
    return [...one].sort((a, b) => {
      const [x, y] = [a[by], b[by]];
      if (x == null || y == null) return Number(x == null) - Number(y == null);
      return desc ? y - x : x - y;
    });
  }, [q, matched, tab, rows, known, sorted]);
  const kidsOf = (t: Thing): Thing[] =>
    t.bumps
      ? grown ? t.bumps : []
      : (kids[t.ids[0]!] ?? []).map((r) => {
          const one = thingOf(r, known);
          // A review thread is called by its request elsewhere: here, by where it is.
          return { ...one, name: /^Review thread on .+?(?= in [pm]r |$)/.exec(r.title ?? "")?.[0] ?? one.name, kid: true };
        });
  const shown = things.flatMap((t) => [t, ...kidsOf(t)]);
  // Opened out, a row leaves it to the record's own.
  const isOpen = (t: Thing) => !!episode && t.ids.includes(episode) && (t.kid || !kids[t.ids[0]!]);
  const unfold = ({ ids }: Thing) => {
    const id = ids[0]!;
    const put = (rows?: EpisodeRow[] | null) => setKids(({ [id]: _, ...rest }) => (rows === undefined ? rest : { ...rest, [id]: rows }));
    if (kids[id]) return put();
    // ponytail: the first 200, the most the server takes at once.
    browse<EpisodeList>({ op: "episodes", ids: ids.slice(0, 200), limit: 200 }, sel).then((l) => put(l.episodes), () => put(null));
  };

  const open = (t: Thing) => {
    panel.show();
    onPick(t.ids[0]!);
  };

  // Who else there is to filter by, read when their list is first opened on a tab, once the memory's kinds are known: in
  // one read, from the server. A server that doesn't list them is asked for the newest records of each kind, and every
  // meeting's (a tab's own, on it), up to 1,000. A read that fails is made again on the next open.
  const [told, setTold] = useState<{ [tab: string]: Named[] }>({});
  const [met, setMet] = useState<{ [tab: string]: EpisodeRow[] }>({});
  const [meeting, setMeeting] = useState(0);
  const metOn = useRef(new Set<string>());
  useEffect(() => {
    if (!pop?.live || pop.live === "sources" || !kinds.length || metOn.current.has(tab)) return;
    metOn.current.add(tab);
    const of = (t: (typeof TABS)[number]) => kinds.map((k) => k.kind).filter((k) => tabOf(k) === t);
    const pages = async (t: (typeof TABS)[number]) => {
      const kind = of(t);
      let cursor: string | null | undefined = kind.length ? undefined : null;
      for (let page = 0; page < (tab || t.id === "meetings" ? 5 : 1) && cursor !== null; page++) {
        const l: EpisodeList = await browse<EpisodeList>({ op: "episodes", grouped: true, kind, limit: 200, ...(cursor ? { cursor } : {}) }, sel);
        setMet((was) => ({ ...was, [tab]: [...(was[tab] ?? []), ...l.episodes] }));
        cursor = l.cursor ?? null;
      }
    };
    const read = async () => {
      const on = [...TABS, OTHER].filter((t) => !tab || t.id === tab);
      // No kind named would be every kind's.
      if (tab && !on.some((t) => of(t).length)) return;
      const l = await browse<EpisodeList>({ op: "episodes", grouped: true, people: true, limit: 1, ...(tab ? { kind: on.flatMap(of) } : {}) }, sel);
      if (l.people) setTold((was) => ({ ...was, [tab]: l.people! }));
      else await Promise.all(on.map(pages));
    };
    setMeeting((n) => n + 1);
    read().catch(() => metOn.current.delete(tab)).finally(() => setMeeting((n) => n - 1));
  }, [pop?.live, tab, kinds]);
  const metThings = useMemo(() => (met[tab] ?? []).map((r) => thingOf(r, known)), [met, tab, known]);
  const toldWho = useMemo(() => (told[tab] ?? []).flatMap((p) => whoOf(p, known) ?? []), [told, tab, known]);

  /* ---------- What the headings, the cells and the Filter offer ---------- */

  // Someone may be known by more than one id (their email, their CRM record): one name is one choice, of all of them.
  const all = [...(whole?.episodes ?? []).map((r) => thingOf(r, known)), ...things, ...metThings];
  const about = all.filter((t) => !tab || tabOf(kindIn(t.source)).id === tab);
  const ids = new Map<string, Set<string>>();
  for (const t of all)
    for (const w of [...t.who, ...(t.deal ? [t.deal] : [])])
      if (w.id) ids.set(w.name, (ids.get(w.name) ?? new Set()).add(w.id));
  // Whom the server listed, called as the rows here call them.
  const called = new Map([...ids].flatMap(([name, of]) => [...of].map((id) => [id, name] as const)));
  const others = toldWho.map((w) => ({ ...w, name: called.get(w.id!) ?? w.name }));
  for (const w of others) ids.set(w.name, (ids.get(w.name) ?? new Set()).add(w.id!));
  const byWho = (w: Who, square = false): Choice => {
    const on = !!f.about && f.aboutName === w.name;
    const key = on ? f.about : [...(ids.get(w.name) ?? [w.id!])].join("\n");
    return {
      key,
      label: w.name,
      on,
      face: true,
      outside: w.outside,
      square,
      pick: () => narrow(on ? { about: "", aboutName: "" } : { about: key, aboutName: w.name }),
    };
  };
  const bySource = (from: string, label = placeName(from, channels)): Choice => ({
    key: from,
    label,
    on: f.from === from,
    pick: () => narrow({ from: f.from === from ? "" : from }),
  });
  const once = (all: Choice[]) => {
    const seen = new Set<string>();
    return all
      .filter((c) => !seen.has(c.key) && seen.add(c.key))
      .sort((a, b) => Number(b.on) - Number(a.on) || a.label.replace("#", "").localeCompare(b.label.replace("#", "")));
  };
  const picked: Who[] = f.about ? [{ id: f.about, name: f.aboutName }] : [];
  const sources = once([
    ...(f.from ? [bySource(f.from)] : []),
    ...kinds.filter((k) => k.kind !== "slack" && (!tab || tabOf(k.kind).id === tab)).map((k) => bySource(`${k.kind}:`)),
    // The busiest channels; on their own tab, every one whose name is known.
    ...[...(whole?.groups ?? []).map((g) => g.source), ...(tab === "slack" ? channels.keys() : [])]
      .filter((s) => (!tab || tab === "slack") && kindIn(s) === "slack" && appOf(s, channels) !== "Slack")
      .map((s) => bySource(s)),
    ...(kinds.some((k) => k.kind === "slack") && (!tab || tab === "slack") ? [bySource("slack:", "Slack, every channel")] : []),
  ]);
  const people = once([...picked, ...about.flatMap((t) => [...t.who, ...(t.deal && !t.who.some((w) => w.id === t.deal!.id) ? [t.deal] : [])]).filter((w) => w.id), ...others].map((w) => byWho(w)));
  const deals = once([...about.flatMap((t) => t.deal ?? []), ...others.filter((w) => /^(account|deal):/.test(w.id!))].map((w) => byWho(w, true)));
  const priorities = PRIORITIES.map((p) => ({
    key: p,
    label: p,
    on: f.priority === p,
    pick: () => narrow({ priority: f.priority === p ? "" : p }),
  }));

  const popFrom = (e: React.MouseEvent<HTMLElement>, pop: Omit<PopAt, "x" | "y">, head = false) => {
    const box = e.currentTarget.getBoundingClientRect();
    const tall = pop.dates ? 122 : pop.live ? 372 : Math.min(372, 44 + 34 * pop.items.length + (pop.find && pop.items.length > 5 ? 42 : 0));
    const under = box.bottom + (head ? 6 : 4);
    setPop({
      ...pop,
      x: Math.max(8, Math.min(box.left - (head ? 10 : 0), innerWidth - 272)),
      y: under + tall > innerHeight ? Math.max(8, box.top - tall - 4) : under,
    });
  };
  const filterHead = (label: string, pop: Omit<PopAt, "x" | "y">, on = pop.items.some((c) => c.on)) => (
    <button
      type="button"
      className={`tt-sort${on ? " on" : ""}`}
      aria-haspopup="dialog"
      aria-label={`${label}. ${pop.title}${on ? ", on" : ""}`}
      onClick={(e) => popFrom(e, pop, true)}
    >
      <span className="tt-sort-t">{label}</span>
      <svg viewBox="0 0 10 6" width="8" height="5" aria-hidden>
        <path d="M0 0h10L5 6z" fill="currentColor" />
      </svg>
    </button>
  );
  // Highest first, then lowest, then back to newest.
  const sortHead = (label: string, by: "minutes" | "amount") => {
    const way = sorted?.by !== by ? "" : sorted.desc ? "down" : "up";
    const d = { "": "M3.5 2v8M1.5 4l2-2 2 2M8.5 10V2M6.5 8l2 2 2-2", down: "M6 2v8M3 7l3 3 3-3", up: "M6 10V2M3 5l3-3 3 3" }[way];
    const next = { "": "Sort highest first", down: "Sort lowest first", up: "Go back to newest first" }[way];
    return (
      <button
        type="button"
        className={`tt-sort${way ? " on" : ""}`}
        aria-label={`${label}. ${next}`}
        onClick={() => setSorted(way === "" ? { by, desc: true } : way === "down" ? { by, desc: false } : null)}
      >
        <span className="tt-sort-t">{label}</span>
        <svg viewBox="0 0 12 12" width="12" height="12" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
          <path d={d} />
        </svg>
      </button>
    );
  };

  const HEADS: Record<string, HeadCol<string>> = {
    minutes: { id: "minutes", label: sortHead("Duration", "minutes") },
    amount: { id: "amount", label: sortHead("Amount", "amount") },
    priority: { label: filterHead("Priority", { title: "Filter by priority", items: priorities }) },
    deal: { label: filterHead("Deal", { title: "Filter by deal", find: "Filter deals", items: deals, live: "deals" }) },
    source: { label: filterHead("Source", { title: "Filter by source", find: "Filter sources", items: sources, live: "sources" }) },
    who: { label: filterHead("People", { title: "Filter by person or company", find: "Filter people", items: people, live: "people" }) },
  };
  const cols =
    { meetings: ["minutes", "source", "who"], tickets: ["priority", "source", "who"], email: ["deal", "who"], crm: ["amount", "source"] }[tab] ??
    ["source", "who"];
  const heads: HeadCol<string>[] = [
    { label: "Episode" },
    ...cols.map((c) => HEADS[c]!),
    { label: filterHead("Time", { title: "Filter by date", items: [], dates: true }, !!(f.since || f.until)) },
  ];
  // The title takes its share of the table and the time its own width; of the rest, names take the most.
  const widths = `${tab === "meetings" ? 38 : 47}cqi ${cols.map((c) => `minmax(0, ${c === "who" || c === "deal" ? 1.7 : 1}fr)`).join(" ")} 148px`;

  const cell = (t: Thing, c: string) => {
    if (c === "minutes") return t.minutes ? length(t.minutes) : "—";
    if (c === "amount") return t.amount?.toLocaleString() ?? "—";
    if (c === "priority") return t.priority ?? "—";
    if (c === "source")
      return (
        <button
          className="ep-cell"
          aria-haspopup="dialog"
          aria-label={`Source, ${t.app}. Filter by it`}
          onClick={(e) => popFrom(e, { title: "Show only episodes from", items: [bySource(t.from, t.app)] })}
        >
          <span className="ep-cut">{t.app}</span>
        </button>
      );
    const square = c === "deal";
    // Who the list is narrowed to comes first: a row names one, and counts the rest.
    const asked = (w: Who) => Number(!!f.about && (w.name === f.aboutName || f.about.split("\n").includes(w.id ?? "")));
    const all = square ? (t.deal ? [t.deal] : []) : [...t.who].sort((a, b) => asked(b) - asked(a));
    const first = all[0];
    if (!first) return "—";
    const text = (
      <>
        <Face name={first.name} outside={first.outside} square={square} />
        <span className="ep-cut">{all.length > 1 ? short(first.name) : first.name}</span>
        {all.length > 1 && <span className="ep-plus">+{all.length - 1}</span>}
      </>
    );
    const names = all.map((w) => w.name).join(", ");
    const pickable = all.filter((w) => w.id).map((w) => byWho(w, square));
    return pickable.length ? (
      <button
        className="ep-cell"
        title={all.length > 1 ? names : undefined}
        aria-haspopup="dialog"
        aria-label={`${square ? "Deal" : "People"}, ${names}. Filter by one`}
        onClick={(e) => popFrom(e, { title: "Show only episodes with", items: pickable })}
      >
        {text}
      </button>
    ) : (
      <span className="ep-cell" title={all.length > 1 ? names : undefined}>
        {text}
      </span>
    );
  };

  /* ---------- The page ---------- */

  const clear = () => {
    setOptions(NONE);
    setTile("");
  };
  const range = rangeSaid(f);
  const tokens: { label: string; off: () => void }[] = [
    ...(lit ? [{ label: lit.token, off: () => setTile("") }] : []),
    ...(f.days ? [{ label: `Last ${f.days} days`, off: () => narrow({ days: "" }) }] : []),
    ...(range ? [{ label: range, off: () => narrow({ since: "", until: "" }) }] : []),
    ...(f.from ? [{ label: placeName(f.from, channels), off: () => narrow({ from: "" }) }] : []),
    ...(f.about ? [{ label: picked[0]!.name, off: () => narrow({ about: "", aboutName: "" }) }] : []),
    ...(f.priority ? [{ label: f.priority, off: () => narrow({ priority: "" }) }] : []),
  ];
  const narrowed = tokens.length > 0;
  // Nothing at all, with nothing narrowing it: a memory no source has reached yet.
  const empty = !q && !narrowed && !tab && !!list && list.count === 0 && kinds.length === 0;
  const failed = q ? hits?.error : cur?.error;
  const reading = q ? !hits : !cur;

  const kindTabs = (
    <div className="lv-tabs ep-tabs" role="tablist" aria-label="Type">
      {tabs.map((t) => (
        <button
          key={t.id}
          role="tab"
          aria-selected={tab === t.id}
          aria-label={`${t.label}, ${t.n.toLocaleString()} ${t.n === 1 ? "episode" : "episodes"}`}
          className={`lv-tab${tab === t.id ? " on" : ""}`}
          onClick={() => pickTab(t.id)}
        >
          {t.label}
          <span className="lv-tab-n">{few(t.n)}</span>
        </button>
      ))}
    </div>
  );

  // The Filter: when, where and about whom, as main's; of what the rows read so far are about, most common first.
  const abouts = useMemo(() => {
    const count = new Map<string, number>();
    for (const r of rows) for (const a of r.about) count.set(a, (count.get(a) ?? 0) + 1);
    const top = [...count.entries()].sort((a, b) => b[1] - a[1]).slice(0, ABOUT).map(([a]) => a);
    return f.about && !top.includes(f.about) ? [f.about, ...top] : top;
  }, [rows, f.about]);
  const groups = list?.groups ?? [];
  const places = f.from && !groups.some((g) => g.source === f.from) ? [{ source: f.from, count: list?.count ?? 0 }, ...groups] : groups;
  const filter = (
    <SortFilter narrowed={narrowed} onClear={clear}>
      <FilterSection title="When it happened">
        <Seg<string | null>
          label="When it happened"
          items={WINDOWS}
          on={range ? null : f.days}
          set={(d) => narrow({ days: d ?? "", since: "", until: "" })}
        />
      </FilterSection>
      {places.length > 1 || f.from ? (
        <FilterSection title="Channel, repository or place">
          <Pick
            label="Channel, repository or place"
            items={[
              ["", "Everywhere"],
              ...places.map((g): [string, string] => [g.source, `${groupName(g.source)} (${g.count.toLocaleString()})`]),
            ]}
            on={f.from}
            set={(from) => narrow({ from })}
          />
        </FilterSection>
      ) : null}
      {abouts.length ? (
        <FilterSection title="About">
          <Pick
            label="About"
            items={[["", "Anyone or anything"], ...abouts.map((a): [string, string] => [a, a === f.about ? f.aboutName : displayName(a)])]}
            on={f.about}
            set={(about) => narrow({ about, aboutName: about && displayName(about) })}
          />
        </FilterSection>
      ) : null}
    </SortFilter>
  );

  const bar = (
    <ListBar title="Episodes">
      <SearchBox
        value={query}
        onChange={setQuery}
        label={narrowed ? "Search episodes" : `Search ${onTab.n.toLocaleString()} ${onTab.what}`}
        hint={!narrowed}
      >
        {tokens.map((t) => (
          <button key={t.label} type="button" className="ep-token" aria-label={`Remove ${t.label}`} onClick={t.off}>
            {t.label}
            <svg viewBox="0 0 16 16" width="10" height="10" stroke="currentColor" strokeWidth="2" strokeLinecap="round" aria-hidden>
              <path d="M4 4l8 8M12 4l-8 8" />
            </svg>
          </button>
        ))}
      </SearchBox>
      {filter}
    </ListBar>
  );

  return (
    // The page's own look is the table's: beside an open record its rows are the lists' cards.
    <div className={`studio ap lr ad${panel.beside ? "" : " ep-page"}`}>
      <header className="lv-top ep-top">
        <div>
          <h1>Episodes</h1>
          <p className="ap-muted">Everything your memory was given, kept word for word.</p>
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
          data={{ "data-flush": "" }}
          bar={panel.beside ? bar : null}
          above={
            panel.beside ? null : (
              <>
                {kindTabs}
                {!tab && !tiles && (
                  <div className="ep-hold" aria-hidden>
                    <WorthALook list={HOLD} />
                  </div>
                )}
                {!tab && !!tiles?.length && (
                  <WorthALook
                    what="these episodes"
                    list={tiles.map((t) => ({ ...t, on: tile === t.key, go: () => setTile(tile === t.key ? "" : t.key) }))}
                  />
                )}
                {bar}
              </>
            )
          }
          list={{
            label: "Episodes",
            ref: column,
            className: "ep-table",
            style: { "--lv-cols": widths } as React.CSSProperties,
          }}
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
          <ListHead cols={heads} sort={{ by: sorted?.by ?? "", desc: sorted?.desc ?? true, sortBy: () => undefined }} />
          {failed ? (
            <p className="ep-note ap-error" role="alert">
              {errorText(failed)}{" "}
              <button
                className="ap-btn2"
                onClick={() => {
                  setFound(null);
                  if (q) setAsked((x) => x + 1);
                  else setN((x) => x + 1);
                }}
              >
                Try again
              </button>
            </p>
          ) : reading ? (
            <p className="ep-note">{q ? "Searching…" : "Reading the episodes…"}</p>
          ) : shown.length ? (
            <>
              <ul className="lv-items">
                {shown.map((t) => (
                  <li key={t.bumps ? "bumps" : `${t.kid ? "kid " : ""}${t.ids[0]}`}>
                    <div data-id={t.ids[0]} className={`lv-item ep-row${t.kid ? " ep-kid" : ""}${isOpen(t) ? " on" : ""}`}>
                      <span className="lv-item-top">
                        <span className="lv-item-title ep-what">
                          <Mark mark={markOf(t)} />
                          <button
                            className="ep-open"
                            aria-current={isOpen(t) || undefined}
                            aria-expanded={t.bumps ? grown : t.ids.length > 1 ? !!kids[t.ids[0]!] : undefined}
                            onClick={() => (t.bumps ? setGrown(!grown) : t.ids.length > 1 ? unfold(t) : open(t))}
                          >
                            {t.pre && <span className="ep-pre">{t.pre}</span>}
                            <span className="ep-cut">{t.name}</span>
                            {t.ids.length > 1 && (
                              <span className="ep-n" aria-label={`${t.ids.length} records`}>
                                {t.ids.length}
                              </span>
                            )}
                            {t.bumps && <span className="ep-all">{grown ? "Hide them" : `Show all ${t.bumps.length}`}</span>}
                          </button>
                        </span>
                        <span className="lv-item-ago" title={when(t.at)}>
                          {isThisYear(t.at) ? stamp(t.at) : when(t.at)}
                        </span>
                      </span>
                      <span className="lv-item-meta">
                        {cols.map((c) => (
                          <span key={c} className="lv-c">
                            {cell(t, c)}
                          </span>
                        ))}
                      </span>
                    </div>
                    {!t.kid && kids[t.ids[0]!] === null && (
                      <p className="ep-note ap-error" role="alert">
                        Couldn’t read its records. Click it to try again.
                      </p>
                    )}
                  </li>
                ))}
                <li ref={end} aria-hidden />
              </ul>
              {!q && cur?.more && <p className="ep-note">{sorted ? "Reading the rest to sort them…" : "Reading more…"}</p>}
              {!q && cur?.stuck && (
                <p className="ep-note ap-error" role="alert">
                  Couldn’t load more.{" "}
                  <button className="ap-btn2" onClick={() => showMore()}>
                    Try again
                  </button>
                </p>
              )}
            </>
          ) : (
            <div className="ep-none" role="status">
              <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" aria-hidden>
                <circle cx="7" cy="7" r="4.5" />
                <path d="M10.5 10.5L14 14M5.3 7h3.4" />
              </svg>
              <h2>{q ? `No ${onTab.what} match “${q}”` : `No ${onTab.what} match these filters`}</h2>
              <p>
                {datesOf(f)[0]! > today()
                  ? `${niceDay(datesOf(f)[0]!)} is still to come. Pick an earlier date, or clear`
                  : range || f.days
                    ? "Try a wider range of dates, or clear"
                    : "Clear"}{" "}
                {!q ? "the filters" : narrowed ? "the search and the filters" : "the search"} to see{" "}
                {onTab.n === 1 ? "the one there is" : `all ${onTab.n.toLocaleString()}`}.
              </p>
              <button
                onClick={() => {
                  clear();
                  setQuery("");
                }}
              >
                {!q ? "Clear the filters" : narrowed ? "Clear everything" : "Clear the search"}
              </button>
            </div>
          )}
        </ListSplit>
      )}
      {pop && (
        <Pop
          at={pop.live ? { ...pop, items: { people, deals, sources }[pop.live] } : pop}
          reading={!!pop.live && ((pop.live === "sources" ? naming : meeting > 0) || !whole)}
          onClose={() => setPop(null)}
        >
          {pop.dates && (
            <div className="ep-dates">
              {(["since", "until"] as const).map((k) => (
                <label key={k} className="ep-date">
                  <span>{k === "since" ? "From" : "To"}</span>
                  <input
                    type="date"
                    value={f[k]}
                    min={k === "until" ? f.since : undefined}
                    max={(k === "since" && f.until) || today()}
                    onChange={(e) => narrow({ [k]: e.target.value, days: "" })}
                  />
                </label>
              ))}
            </div>
          )}
        </Pop>
      )}
    </div>
  );
}

/** A hit of the search as a row, for what the list doesn't have. */
const asRow = (i: Item): EpisodeRow => ({
  episode_id: i.episode_id!,
  source: i.source,
  kind: kindOf(i.source),
  occurred_at: i.occurred_at,
  recorded_at: i.occurred_at,
  title: i.title,
  line: null,
  about: [],
  facts: 0,
  says: i.state ? { state: i.state } : null,
});

const isThisYear = (us: number) => new Date(us / 1000).getFullYear() === new Date().getFullYear();
const daysSince = (at: number) => Math.floor((Date.now() - at / 1000) / DAY_MS);
const count = (n: number, one: string, many = `${one}s`) => `${n.toLocaleString()} ${n === 1 ? one : many}`;
const CLOSED = /done|complete|released|cancel|duplicate/i;
/** What a row is called when a tile counts it. */
const nounOf = (t: Thing): [string, string] => {
  const nouns: { [tone: string]: [string, string] } = {
    ticket: t.org ? ["report", "reports"] : ["ticket", "tickets"],
    call: ["call", "calls"],
    slack: ["Slack thread", "Slack threads"],
    email: ["email", "emails"],
    code: t.issue ? ["issue", "issues"] : t.state ? ["pull request", "pull requests"] : ["code record", "code records"],
    crm: ["CRM change", "CRM changes"],
  };
  return nouns[kindMark(t.source).tone] ?? ["document", "documents"];
};

/** Unseen tiles as tall as the real ones, in their place until those are read. */
const HOLD: Worth[] = ["a", "b", "c"].map((key) => ({
  key,
  tone: "plain",
  big: "0",
  bigSay: "reports waiting",
  title: "Customer reports in triage",
  line: "2 from one company, 1 from another. The oldest one has waited 2 days.",
  go: () => undefined,
}));

/**
 * What is worth a look in the whole memory: customers' reports nobody picked up, the company the week was about, a feed
 * that stopped. A tile's number is the rows a click on it shows. Its reads start together: only the one of the week's
 * busiest companies waits on `whole`, which names them.
 */
async function tilesOf(whole: Promise<EpisodeList | null>, sel: Selection): Promise<Tile[]> {
  const read = (req: { [field: string]: unknown }) =>
    browse<EpisodeList>({ op: "episodes", limit: 200, ...req }, sel).catch(() => null);
  const occurred = { gte: (Date.now() - 7 * DAY_MS) * 1000 };
  const tickets = TABS.find((t) => t.id === "tickets")!.kinds;
  const [all, triage, met, filed] = await Promise.all([
    whole,
    read({ ticket: { state: "Triage" } }),
    whole.then((w) => (w?.busiest?.about.length ? read({ occurred, grouped: true, about: w.busiest.about }) : null)),
    // ponytail: the week's newest 200 tickets; read on by cursor if a week ever has more.
    read({ occurred, kind: tickets }),
  ]);
  const nothing: Known = { own: new Set(), domains: new Set(), channels: new Map() };
  const out: Tile[] = [];
  // A host that doesn't pass the ticket filter on answers with every kind: only what says it is in triage counts.
  // ponytail: of the newest 200 in triage; read on by cursor if a queue is ever longer.
  const reports = (triage?.episodes ?? []).filter((r) => r.says?.state === "Triage" && thingOf(r, nothing).org);
  if (reports.length) {
    const by = new Map<string, number>();
    for (const r of reports) {
      const { name } = thingOf(r, nothing).org!;
      by.set(name, (by.get(name) ?? 0) + 1);
    }
    const from = [...by].sort((a, b) => b[1] - a[1]).slice(0, 3).map(([o, k]) => `${k} from ${o}`);
    const waited = daysSince(Math.min(...reports.map((r) => r.occurred_at)));
    out.push({
      key: "reports",
      tone: "bad",
      big: reports.length.toLocaleString(),
      bigSay: reports.length === 1 ? "report waiting" : "reports waiting",
      title: "Customer reports in triage",
      line: `${from.join(", ")}.${waited ? ` The oldest has waited ${count(waited, "day")}.` : ""}`,
      token: "Customer reports in triage",
      rows: reports,
    });
  }

  // The server counts records, an exchange's every email: of the few it names, the one with the most rows here.
  // A customer's report says whose it is in its title alone, so the week's tickets are read beside those.
  const busy = all?.busiest?.about ?? [];
  const companies = new Map<string, { name: string; rows: Map<string, EpisodeRow> }>();
  const add = (name: string | undefined, r: EpisodeRow) => {
    if (!name) return;
    const at = companies.get(name.toLowerCase()) ?? { name, rows: new Map() };
    companies.set(name.toLowerCase(), at);
    at.rows.set(r.episode_id, r);
  };
  for (const id of busy) {
    const name = thingOf({ episode_id: "", source: "", occurred_at: 0, about: [id] }, nothing).deal?.name;
    for (const r of met?.episodes ?? []) if (r.about.includes(id)) add(name, r);
  }
  for (const r of filed?.episodes ?? []) add(thingOf(r, nothing).org?.name, r);
  const [top] = [...companies.values()]
    .map((c) => {
      const rows = [...c.rows.values()].sort((a, b) => b.occurred_at - a.occurred_at);
      return { name: c.name, rows, things: fold(rows.map((r) => thingOf(r, nothing))) };
    })
    .filter((c) => c.things.length >= BUSY)
    .sort((a, b) => b.things.length - a.things.length);
  if (top) {
    const { name, rows, things } = top;
    const by = new Map<string, { n: number; many: string }>();
    for (const t of things) {
      const [one, many] = nounOf(t);
      by.set(one, { n: (by.get(one)?.n ?? 0) + 1, many });
    }
    const said = [...by].sort((a, b) => b[1].n - a[1].n).map(([one, { n, many }]) => count(n, one, many));
    const filed = things.filter((t) => t.org);
    const open = filed.filter((t) => !CLOSED.test(t.state ?? "")).length;
    const list = said.length > 1 ? `${said.slice(0, -1).join(", ")} and ${said[said.length - 1]}` : said[0];
    out.push({
      key: "busiest",
      tone: "plain",
      big: things.length.toLocaleString(),
      bigSay: "episodes this week",
      title: `${name} came up most this week`,
      line: `${list}.${open ? ` ${open} of the reports ${open === 1 ? "is" : "are"} still open.` : ""}`,
      token: name,
      rows,
    });
  }
  // Only against others still coming in: a memory that is quiet as a whole says so by its list.
  const quiet =
    all?.latest && daysSince(all.latest) < 7
      ? all.kinds.filter((k) => k.count >= FEED && daysSince(k.latest) >= QUIET_DAYS).sort((a, b) => b.count - a.count)[0]
      : undefined;
  if (quiet) {
    const of = all!.groups.find((g) => kindIn(g.source) === quiet.kind)?.source ?? `${quiet.kind}:`;
    const label = of.startsWith("doc:agentapp/") ? "CRM notes and deal changes" : `${appOf(of, nothing.channels)} episodes`;
    out.push({
      key: "quiet",
      tone: "warn",
      big: count(daysSince(quiet.latest), "day"),
      bigSay: "since the last one",
      title: `${label} went quiet`,
      line: `${quiet.count.toLocaleString()} arrived up to ${day(quiet.latest)}, and none since. Is it still connected?`,
      token: label,
      kind: quiet.kind,
    });
  }
  return out;
}

/** How many of a list's choices are drawn; the rest are found by typing. */
const DRAWN = 300;

/** The list a heading or a cell opens: what to filter by, found by typing when there are many. */
function Pop({ at, reading, onClose, children }: { at: PopAt; reading?: boolean; onClose: () => void; children?: React.ReactNode }) {
  const ref = useRef<HTMLDialogElement>(null);
  const [find, setFind] = useState("");
  // The browser's own dialog: over everything, Escape closes it, and the focus goes back where it was.
  useEffect(() => ref.current?.showModal(), []);
  const items = at.items.filter((c) => c.label.toLowerCase().includes(find.trim().toLowerCase()));
  return (
    <dialog
      ref={ref}
      className="ep-pop"
      aria-label={at.title}
      style={{ left: at.x, top: at.y }}
      onClose={onClose}
      onClick={(e) => e.target === ref.current && ref.current.close()}
    >
      <div>
        <p>{at.title}</p>
        {at.find && at.items.length > 5 && (
          <input type="search" aria-label={at.find} placeholder={at.find} value={find} onChange={(e) => setFind(e.target.value)} />
        )}
        <div className="ep-opts">
          {items.slice(0, DRAWN).map((c) => (
            <button
              key={c.key}
              type="button"
              className="ep-opt"
              aria-pressed={c.on}
              onClick={() => {
                c.pick();
                ref.current?.close();
              }}
            >
              {c.face && <Face name={c.label} outside={c.outside} square={c.square} />}
              <span className="ep-cut">{c.label}</span>
              {c.on && <span className="ep-off">Remove</span>}
            </button>
          ))}
          {items.length > DRAWN && <p className="ep-nope">Type a name to find {(items.length - DRAWN).toLocaleString()} more</p>}
          {reading && <p className="ep-nope" role="status">Looking for more…</p>}
          {!at.dates && !reading && !items.length && <p className="ep-nope">{at.items.length ? "No matches" : "None here"}</p>}
        </div>
        {children}
      </div>
    </dialog>
  );
}

/** Someone's initials; a company's or an outside person's in its own tone. */
const Face = ({ name, outside, square }: { name: string; outside?: boolean; square?: boolean }) => (
  <span className={`ep-face${outside ? " ep-out" : ""}${square ? " ep-square" : ""}`} aria-hidden>
    {initials(name).toUpperCase()}
  </span>
);

/** A row's mark: what it is and how it stands, said aloud too. */
const Mark = ({ mark }: { mark: MarkOf }) => (
  <span className={`ep-mark ep-t-${mark.tone}`} role="img" aria-label={mark.say}>
    <Icon name={mark.icon} size={15} />
  </span>
);
