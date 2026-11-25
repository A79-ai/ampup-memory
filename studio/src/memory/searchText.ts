// No imports, so the tests (NodeNext, no JSX) can load it.

/** search_memory's answer, read back: one block per entity, and the episodes its markers (`[e1 m0]`) name. */
export type Found = {
  head: string;
  results: { entity: string; when: string; lines: string[] }[];
  sources: Map<string, { id: string; type: string }>;
};
export function readSearch(text: string): Found {
  const lines = text.split("\n");
  const sources = new Map<string, { id: string; type: string }>();
  for (const l of lines) {
    const m = /^(e\d+) ([0-9a-f]{16,}) (\S+)\s*$/.exec(l.trim());
    if (m) sources.set(m[1]!, { id: m[2]!, type: m[3]! });
  }
  const results: Found["results"] = [];
  for (const l of lines) {
    const start = /^\d+\. (\S+) · ([^[]+?)(?: \[e\d+\])?\s*$/.exec(l);
    if (start) results.push({ entity: start[1]!, when: start[2]!.trim(), lines: [] });
    else if (results.length && /^\s{2,}\S/.test(l))
      results[results.length - 1]!.lines.push(l.trim());
  }
  return { head: lines[0] ?? "", results, sources };
}

/** A citation an answer makes (`[e6 @347]`), read: the marker, and what it points at where a search shows it. */
export type Cited = { marker: string; entity?: string; episode?: string };

/** The parts of one citation's brackets: `[e6 @347, e2 @876]` is two. */
export const citeParts = (inside: string): string[] =>
  inside
    .split(/[,;]\s*/)
    .map((p) => p.trim())
    .filter((p) => /^e\d+\b/.test(p));

/** A marker as two citations of one quote write it alike: its episode, and the place in it where it names one
 * (`@120` an offset, `t192` a turn, `m<ts>` a message, `p3` a paragraph, a record's field). */
const markerKey = (part: string) => {
  const m = /^(e\d+)(?:\s+(\S+))?/.exec(part.trim());
  return m ? (m[2] ? `${m[1]} ${m[2]}` : m[1]!) : part.trim();
};

/**
 * What an answer's citations point at, from the search_memory answers the run got (in order): each marker by the
 * entity whose result carries it (on a fact's line, or its result's first line, which names the episode its
 * unmarked facts come from), the exact marker (`e6 @347`) first and the episode's alone (`e6`) else, and the
 * episode each names where the answer lists it. A later search's numbering wins where two use the same one.
 */
export function citeIndex(searches: string[]): (part: string) => Cited {
  const exact = new Map<string, string>();
  const byEpisode = new Map<string, string>();
  const episodes = new Map<string, string>();
  for (const text of searches) {
    for (const [e, src] of readSearch(text).sources) episodes.set(e, src.id);
    // This search's own numbering: an episode another search numbered alike no longer answers to it.
    const mine = new Map<string, string>();
    let entity: string | undefined;
    for (const line of text.split("\n")) {
      const start = /^\d+\. (\S+) · /.exec(line);
      if (start) entity = start[1]!;
      else if (line.trim() && !/^\s{2,}\S/.test(line)) entity = undefined;
      if (!entity) continue;
      for (const m of line.matchAll(/\[(e\d+)([^\]]*)\]/g))
        for (const part of citeParts(m[1]! + m[2]!)) {
          exact.set(markerKey(part), entity);
          const e = part.split(/\s/)[0]!;
          if (!mine.has(e)) mine.set(e, entity);
        }
    }
    for (const [e, ent] of mine) byEpisode.set(e, ent);
  }
  return (part) => {
    const key = markerKey(part);
    const e = key.split(" ")[0]!;
    return { marker: key, entity: exact.get(key) ?? byEpisode.get(e), episode: episodes.get(e) };
  };
}
