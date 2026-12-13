import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { ApiError, browse, call, keptBrowse } from "./api";
import { displayName } from "./format";
import type { Child, Focus, Listing, Selection } from "./types";
import { groupOf, groupOrder } from "./repoSkills";
import { repoOfKey } from "../studio/forge";
import { Icon } from "./ui";

/** `kept`: what the folder's first page last listed on this page, shown until it is read again. */
type Loaded = { children: Child[]; next: string | null; error?: string; kept?: boolean };

const key = (path: string[]) => JSON.stringify(path);

/** One page of a folder; a folder that can't be listed is shown with why. */
async function listing(path: string[], after: string | undefined, sel: Selection): Promise<Loaded> {
  try {
    const l = await browse<Listing>({ op: "ls", path, after }, sel);
    return { children: l.children, next: l.next };
  } catch (e) {
    const msg =
      e instanceof ApiError && e.status === 404 ? "nothing here" : String((e as Error).message);
    return { children: [], next: null, error: msg };
  }
}

/** A folder's first page as last listed on this page, if it was. */
function keptListing(path: string[], sel: Selection): Loaded | undefined {
  const l = keptBrowse<Listing>({ op: "ls", path }, sel);
  return l && { children: l.children, next: l.next, kept: true };
}

const SKILLS = key(["skills"]);

/** A skill as Skills' list (`skills` `list`) names it. */
type Listed = {
  key: string;
  name: string;
  title?: string | null;
  repo: string | null;
  origin: string;
  path?: string | null;
};

/** `skills/` where the host grades skills: a folder for each repository whose SKILL.md files it reads, then one for
 * those an admin imported and one for those the memory compiled, each holding its skills, as Skills' list groups them. Every folder is filled at once
 * (the list is one read, kept on the server), so opening a repository's folder reads nothing more. */
async function skillFolders(sel: Selection): Promise<Record<string, Loaded>> {
  try {
    const { skills } = await call<{ skills: Listed[] }>(sel, "skills", { op: "list" });
    const groups = new Map<string, Child[]>();
    for (const s of skills) {
      const g = groupOf(s);
      groups.set(g, [
        ...(groups.get(g) ?? []),
        {
          name: s.name,
          title: s.title ?? s.name,
          kind: "skill",
          path: ["skills", g, s.key],
          skill: s.key,
          // On hover, the file a repository's skill is read from: two of a repository's can share a name.
          when: s.path,
        },
      ]);
    }
    const names = [...groups.keys()].sort(groupOrder);
    const out: Record<string, Loaded> = {
      [SKILLS]: {
        children: names.map((g) => ({
          name: repoOfKey(g).name,
          kind: "folder",
          path: ["skills", g],
          count: groups.get(g)!.length,
        })),
        next: null,
      },
    };
    for (const g of names)
      out[key(["skills", g])] = {
        children: groups.get(g)!.sort((a, b) => a.title!.localeCompare(b.title!)),
        next: null,
      };
    return out;
  } catch (e) {
    return { [SKILLS]: { children: [], next: null, error: String((e as Error).message) } };
  }
}

/** Whether `path` is the sessions' day folders, `sessions/ended/<day>`, each day as UTC names it. */
export const isSessionDays = (path: string[]) =>
  path.length === 2 && path[0] === "sessions" && path[1] === "ended";

/** A folder's children in the order to show them: the sessions' days newest first (the memory lists every folder
 * by name, so the oldest day comes first). Only a whole listing is turned; one still paging keeps the memory's
 * order, so "Show more" carries on from where it stopped. */
export function ordered(path: string[], children: Child[], next: string | null): Child[] {
  return isSessionDays(path) && !next ? [...children].reverse() : children;
}

/** The memory as a tree: folders load their children when first opened, a page at a time. Mounted
 * afresh for each org or team selected. Hidden (`shown` false: a closed drawer), it reads nothing: the folders on
 * the way to `reveal` are read once it shows. */
export function Tree({
  sel,
  focus,
  onFocus,
  reveal,
  shown = true,
  groupSkills = false,
}: {
  sel: Selection;
  focus: Focus | null;
  onFocus: (f: Focus) => void;
  /** A path to open down to (when the inspector jumps somewhere). */
  reveal: string[] | null;
  /** Whether the tree is on screen. */
  shown?: boolean;
  /** Whether `skills/` opens on a folder per source (each repository's, then the compiled ones): where the host
   * grades skills, and a skill opens on its page there. */
  groupSkills?: boolean;
}) {
  const grouped = (path: string[]) => groupSkills && key(path) === SKILLS;
  const [loaded, setLoaded] = useState<Record<string, Loaded>>(() => {
    const seen: Record<string, Loaded> = {};
    for (const p of [[], ...(reveal ?? []).map((_, i) => reveal!.slice(0, i))]) {
      const l = !grouped(p) && keptListing(p, sel);
      if (l) seen[key(p)] = l;
    }
    return seen;
  });
  // Folders opened or closed by hand; the rest are open when on the way to `reveal`.
  const [toggled, setToggled] = useState<Record<string, boolean>>({});
  const onTheWay = useMemo(
    () => new Set((reveal ?? []).map((_, i) => key(reveal!.slice(0, i)))),
    [reveal],
  );
  const isOpen = (path: string[]) => toggled[key(path)] ?? onTheWay.has(key(path));

  // A folder's listing (or the next page of it), merged into what is loaded once it arrives. Opened by hand
  // (`chain`), a folder whose only child is a folder opens that one too, and so on down (`slack` → its workspace →
  // `thread`), so a run of single folders takes one click, not one each.
  const live = useRef(true);
  useEffect(() => {
    live.current = true;
    return () => {
      live.current = false;
    };
  }, []);
  const load = useCallback(
    (path: string[], after?: string, chain = false): Promise<void> =>
      groupSkills && key(path) === SKILLS
        ? skillFolders(sel).then((got) => {
            if (live.current) setLoaded((m) => ({ ...m, ...got }));
          })
        : listing(path, after, sel).then((l) => {
        if (!live.current) return;
        setLoaded((m) => {
          const prev = after ? (m[key(path)]?.children ?? []) : [];
          return { ...m, [key(path)]: { ...l, children: [...prev, ...l.children] } };
        });
        const only = !after && !l.next && l.children.length === 1 ? l.children[0] : undefined;
        if (chain && only?.kind === "folder") {
          setToggled((t) => (key(only.path) in t ? t : { ...t, [key(only.path)]: true }));
          return load(only.path, undefined, true);
        }
      }),
    [sel, groupSkills],
  );

  // The root, then every folder on the way to `reveal` not read yet on this mount: a kept one shown
  // meanwhile is read again, and replaced unless more of it was paged in since.
  useEffect(() => {
    if (!shown) return;
    const want = [[], ...(reveal ?? []).map((_, i) => reveal!.slice(0, i))].filter(
      (p) =>
        (!loaded[key(p)] || loaded[key(p)]!.kept) &&
        !(groupSkills && p.length === 2 && p[0] === "skills"),
    );
    Promise.all(
      want.map((p) =>
        grouped(p)
          ? skillFolders(sel).then((got) => Object.entries(got))
          : listing(p, undefined, sel).then((l) => [[key(p), l] as [string, Loaded]]),
      ),
    ).then((got) =>
      setLoaded((m) => ({
        ...m,
        ...Object.fromEntries(got.flat().filter(([k]) => !m[k] || m[k].kept)),
      })),
    );
  }, [reveal, sel, shown, groupSkills]);

  // Grouped, the skills are read with the root: `skills/` counts them, and is there when only a repository's are
  // (the memory lists `skills/` for the compiled ones alone).
  useEffect(() => {
    if (!shown || !groupSkills) return;
    skillFolders(sel).then((got) => {
      if (live.current) setLoaded((m) => (m[SKILLS] && !m[SKILLS].kept ? m : { ...m, ...got }));
    });
  }, [sel, shown, groupSkills]);

  /** A folder's children as shown: the root with `skills/` where the memory left it out but there are skills. */
  const shownChildren = (path: string[], l: Loaded): Child[] => {
    const cs = ordered(path, l.children, l.next);
    const s = loaded[SKILLS];
    if (path.length > 0 || !groupSkills || !s?.children.length || cs.some((c) => key(c.path) === SKILLS))
      return cs;
    return [...cs, { name: "skills", kind: "folder" as const, path: ["skills"] }].sort((a, b) =>
      a.name.localeCompare(b.name),
    );
  };

  const toggle = (path: string[]) => {
    const open = !isOpen(path);
    setToggled((t) => ({ ...t, [key(path)]: open }));
    if (open && (!loaded[key(path)] || loaded[key(path)]!.kept)) {
      const l = !loaded[key(path)] && !grouped(path) && keptListing(path, sel);
      if (l) setLoaded((m) => ({ ...m, [key(path)]: l }));
      load(path, undefined, true);
    }
  };

  const selected = (c: Child) =>
    focus != null &&
    ((focus.kind === "episode" && c.kind === "episode" && focus.id === c.episode_id) ||
      ((focus.kind === "folder" || focus.kind === "entity" || focus.kind === "skill") &&
        key(focus.path) === key(c.path)));

  // Grouped, `skills/` counts what its folders hold (the skills Skills lists), once they are read.
  const count = (c: Child) => {
    const g = grouped(c.path) ? loaded[SKILLS] : undefined;
    return g && !g.error ? g.children.reduce((t, f) => t + (f.count ?? 0), 0) : c.count;
  };

  const render = (path: string[], depth: number): React.ReactNode => {
    const l = loaded[key(path)];
    if (!l)
      return (
        <Row depth={depth} muted>
          Loading…
        </Row>
      );
    if (l.error)
      return (
        <Row depth={depth} muted>
          {l.error}
        </Row>
      );
    if (l.children.length === 0)
      return (
        <Row depth={depth} muted>
          Empty
        </Row>
      );
    return (
      <>
        {shownChildren(path, l).map((c) => {
          const k = key(c.path) + (c.kind === "episode" ? c.episode_id : "");
          const opened = c.kind === "folder" && isOpen(c.path);
          return (
            <div key={k}>
              <button
                className={`tree-row ${selected(c) ? "tree-row-on" : ""}`}
                style={{ paddingLeft: 6 + depth * 14 }}
                onClick={() => {
                  // A skill opens in the Explorer, the tree beside it; `skills/` and its sources' folders, the tree's
                  // own grouping, only open (`skills/` alone would leave for the Skills page).
                  if (c.skill) onFocus({ kind: "skill", path: c.path });
                  else if (c.kind === "folder" && (grouped(c.path) || grouped(path))) toggle(c.path);
                  else if (c.kind === "folder") {
                    toggle(c.path);
                    onFocus({ kind: "folder", path: c.path });
                  } else if (c.kind === "entity") onFocus({ kind: "entity", path: c.path });
                  else if (c.kind === "skill" || c.kind === "skill_index" || c.kind === "advice")
                    onFocus({ kind: "skill", path: c.path });
                  else onFocus({ kind: "episode", id: c.episode_id! });
                }}
                title={
                  c.when
                    ? `${c.name}: ${c.when}`
                    : isSessionDays(path)
                      ? `${c.name}, a day in UTC`
                      : c.name
                }
              >
                <span className={`tree-caret ${opened ? "open" : ""}`}>
                  {c.kind === "folder" && <Icon name="chevron" size={12} />}
                </span>
                <Icon name={c.kind} size={15} />
                <span className="tree-name">{label(c)}</span>
                {count(c) != null && (
                  <span className="tree-count">{count(c)!.toLocaleString()}</span>
                )}
              </button>
              {opened && render(c.path, depth + 1)}
            </div>
          );
        })}
        {l.next && (
          <button
            className="tree-more"
            style={{ paddingLeft: 28 + depth * 14 }}
            onClick={() => load(path, l.next!)}
          >
            Show more
          </button>
        )}
      </>
    );
  };

  return (
    <nav className="tree" aria-label="Memory tree">
      {render([], 0)}
    </nav>
  );
}

function Row({
  depth,
  muted,
  children,
}: {
  depth: number;
  muted?: boolean;
  children: React.ReactNode;
}) {
  return (
    <div className={`tree-note ${muted ? "muted" : ""}`} style={{ paddingLeft: 28 + depth * 14 }}>
      {children}
    </div>
  );
}

/** How a child is named in the tree: an episode listed by its id shows the id's start and its date; an entity, its
 * name (never a bare opaque id). */
export function label(c: Child): string {
  if (c.title) return c.title;
  if (c.kind === "entity" && c.entity) return displayName(c.entity, c);
  if (c.kind === "episode" && c.name === c.episode_id) {
    const d = c.occurred_at ? new Date(c.occurred_at / 1000).toISOString().slice(0, 10) : "";
    return d ? `${d} · ${c.name.slice(0, 8)}` : `${c.name.slice(0, 10)}…`;
  }
  return c.name || "∅";
}
