// What the usage pages measure people's work by: `usageMetrics.json`, read and checked. A metric is one fact divided
// by another, so a new one made of facts below is an entry there and nothing else: it shows in a person's figures, on
// the spider chart where it has a `corner`, and says what it is under its info button. A new fact is code: a line in
// `FACTS`, and where `sideOf` (usageData.ts) counts it.
//
// An entry that isn't one fails the build (vite.config.ts reads them too), saying which and why.
import definitions from "./usageMetrics.json";

/** What is counted of some people's work over the period, in what the page is narrowed to. */
export const FACTS = {
  sessions: "Their agent sessions",
  sessions_with_outcome: "Sessions that ended well or badly, as far as anything says",
  sessions_went_well: "Of those, the ones that went well",
  sessions_heard: "Sessions whose agent records what the person said to it",
  times_stepped_in: "Requests corrected, interruptions, and messages sent mid-work, in those",
  lookups: "Files read and searches made",
  lookups_repeated: "Of those, the ones made before in the same session",
  tool_calls: "Tool calls, in sessions that report failures",
  tool_calls_failed: "Of those, the ones that failed",
  prs_merged: "Pull requests merged",
  prs_finished: "Pull requests merged or closed",
  prs_kept: "Of those, the ones merged and not undone since",
  prs_ci_known: "Merged pull requests GitHub reported first-push CI for",
  prs_ci_green: "Of those, the ones whose CI passed",
  prs_reviews_known: "Merged pull requests GitHub reported reviews for",
  change_requests: "Reviews asking for changes, on those",
  tokens: "Tokens used",
  spend_known: "What the tokens would cost at list price, of the people whose use is known and priced",
  prs_merged_spend_known: "Pull requests those people merged",
} as const;
export type Fact = keyof typeof FACTS;
/** The facts that are money. */
export const MONEY: readonly Fact[] = ["spend_known"];

/** How a figure is written: `percent.1` is with one decimal. */
const FORMATS = ["percent", "percent.1", "number", "number.1", "number.2", "dollars", "count"] as const;
export type Format = (typeof FORMATS)[number];

export type Metric = {
  /** Its name in links (`?sort=-kept`): never changed once it is out. */
  id: string;
  /** What it is called, on the chart, in the table and on the team's page alike: worded so that more of it is better
   * where the figure itself is better low ("Few failed calls"). */
  name: string;
  /** What it says, in a sentence, and how it is worked out. */
  what: string;
  how: string;
  /** The figure is `count` / `of`, */
  count: Fact;
  of: Fact;
  /** once `of` is this much, */
  at_least: number;
  /** and at least this share of `fact`, where most of it may be unknown. */
  speaks_for?: { fact: Fact; share: number };
  /** Both, in words: `{count} of {of} sessions`. */
  counts: string;
  /** Said for a figure there isn't, where there is enough of `fact` (else: too few yet). */
  missing?: { fact: Fact; say: string };
  format: Format;
  /** The ends of its scale, a bar's and the spider chart's: `best` may be the lower. They stay put, so nobody's shape
   * moves because a teammate did. */
  worst: number;
  best: number;
  /** Its corner of the spider chart, where it may have one: the unit is said after the figure. With more corners than fit, those that `gives_way` go first, 1 before 2. */
  corner?: { unit?: string; gives_way?: number };
};
/** The fewest of anything behind a rate, where a metric doesn't say. */
const AT_LEAST = 5;

type Kind = "text" | "number" | "fact" | "format" | { [field: string]: Kind | [Kind] };
/** An entry's fields; one in brackets may be left out. */
const SHAPE: { [field: string]: Kind | [Kind] } = {
  id: "text",
  name: "text",
  what: "text",
  how: "text",
  count: "fact",
  of: "fact",
  at_least: ["number"],
  speaks_for: [{ fact: "fact", share: "number" }],
  counts: "text",
  missing: [{ fact: "fact", say: "text" }],
  format: "format",
  worst: "number",
  best: "number",
  corner: [{ unit: ["text"], gives_way: ["number"] }],
};

/** `raw` as metrics, or an error naming the entry and what is wrong with it. */
export function metricsOf(raw: unknown): Metric[] {
  if (!Array.isArray(raw)) throw new Error("the usage metrics are a list");
  const seen = new Set<string>();
  return raw.map((m: unknown, i) => {
    const named = (m as { id?: unknown } | null)?.id;
    const which = `usage metric ${typeof named === "string" ? `"${named}"` : i + 1}`;
    const wrong = (why: string): never => {
      throw new Error(`${which}: ${why}`);
    };
    const check = (v: unknown, kind: Kind, at: string): void => {
      const one = (of: readonly string[]) => typeof v === "string" && of.includes(v);
      if (kind === "text") return typeof v === "string" && v ? undefined : wrong(`${at} is text`);
      if (kind === "number") return typeof v === "number" && Number.isFinite(v) ? undefined : wrong(`${at} is a number`);
      if (kind === "fact") return one(Object.keys(FACTS)) ? undefined : wrong(`${at} is one of ${Object.keys(FACTS).join(", ")}`);
      if (kind === "format") return one(FORMATS) ? undefined : wrong(`${at} is one of ${FORMATS.join(", ")}`);
      if (typeof v !== "object" || v === null || Array.isArray(v)) return wrong(`${at} is an object`);
      const under = (k: string) => (at === "it" ? k : `${at}.${k}`);
      for (const k of Object.keys(v)) if (!(k in kind)) wrong(`${under(k)} isn't a field`);
      for (const [k, of] of Object.entries(kind)) {
        const x = (v as Record<string, unknown>)[k];
        if (!Array.isArray(of)) check(x, of, under(k));
        else if (x !== undefined) check(x, of[0], under(k));
      }
    };
    check(m, SHAPE, "it");
    const metric = { at_least: AT_LEAST, ...(m as Omit<Metric, "at_least">) };
    if (!/^[A-Za-z][A-Za-z0-9]*$/.test(metric.id)) wrong("id is letters and digits");
    if (seen.has(metric.id)) wrong("there are two of it");
    seen.add(metric.id);
    if (metric.worst === metric.best) wrong("worst and best are the same");
    if (metric.at_least <= 0) wrong("at_least is above 0");
    return metric;
  });
}

export const METRICS = metricsOf(definitions);

/** What one side's facts say of a metric; null with too little behind it. */
export function figureOf(m: Metric, facts: Record<Fact, number>): number | null {
  const of = facts[m.of];
  if (of < m.at_least) return null;
  if (m.speaks_for && of < facts[m.speaks_for.fact] * m.speaks_for.share) return null;
  return facts[m.count] / of;
}
