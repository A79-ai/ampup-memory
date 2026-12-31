// What Review reads, shared by its tabs: a read done again on reload, kept between visits under a name, and the skills
// whose revision waits on someone.
import { useCallback, useEffect, useState } from "react";
import { ApiError, call, keep, keptAs, refused } from "./api";
import type { Selection } from "./types";

export const errorOf = (e: unknown) =>
  e instanceof ApiError && e.status === 404
    ? "It isn't here, or you can't read it."
    : e instanceof Error
      ? e.message
      : String(e);

/**
 * A read, done again on `reload`; `data` stays while a fresh read replaces it. With a `name`, what this page last read
 * under it (and `deps`) shows until then, when it is opened again.
 */
export function useRead<T>(load: () => Promise<T>, deps: unknown[], name?: string) {
  const as = name && `review:${name}:${JSON.stringify(deps)}`;
  const [s, setS] = useState<{ data?: T; error?: string; loading: boolean }>(() => ({
    data: as ? keptAs<T>(as) : undefined,
    loading: true,
  }));
  const [n, setN] = useState(0);
  useEffect(() => {
    let live = true;
    setS((x) => ({ ...x, loading: true }));
    (as ? keep(as, load) : load()).then(
      (data) => live && setS({ data, loading: false }),
      (e: unknown) => live && setS((x) => ({ data: refused(e) ? undefined : x.data, error: errorOf(e), loading: false })),
    );
    return () => {
      live = false;
    };
  }, [...deps, n]);
  return { ...s, reload: useCallback(() => setN((x) => x + 1), []) };
}

export type Read<T> = ReturnType<typeof useRead<T>>;

/** A skill whose newest revision (the dream's, or one an admin asked for) nobody has acted on: the Skills page's
 * Needs attention. */
export type SkillWaiting = {
  key: string;
  name: string;
  origin: "repo" | "imported" | "compiled";
  repo?: string | null;
  path?: string | null;
  /** An imported skill kept as its importer's own: who imported it, who decides on it beside the admins. */
  owner?: string | null;
  proposal?: {
    verdict?: string;
    stale?: boolean;
    pr?: { state?: string } | null;
    /** When it was proposed (µs) and how many changes it makes (a server before them answers neither). */
    proposed_at?: number | null;
    changes?: number | null;
  } | null;
};
export type SkillsWaiting = { skills: SkillWaiting[]; total: number };
const SKILLS_SHOWN = 50;
const waits = (p: SkillWaiting["proposal"]) =>
  !!p && p.verdict === "revise" && !p.stale && p.pr?.state !== "merged";
/** The skills waiting, the newest page of them, and how many in all. An engine before the list's paging answers
 * every skill and no count: those it would list are kept. */
export const skillsWaiting = (sel: Selection): Promise<SkillsWaiting> =>
  call<{ skills: SkillWaiting[]; attention_total?: number }>(sel, "skills", {
    op: "list",
    attention: true,
    limit: SKILLS_SHOWN,
  }).then((r) => {
    const skills = typeof r.attention_total === "number" ? r.skills : r.skills.filter((x) => waits(x.proposal));
    return { skills: skills.slice(0, SKILLS_SHOWN), total: r.attention_total ?? skills.length };
  });
