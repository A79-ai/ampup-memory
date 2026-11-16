// How memory's names and times read on the page. Nothing here changes what is shown, only how: the raw id or
// predicate is always kept beside it (in a title, or in mono under it).

/** `close_date` as "Close date", `seats-target` as "Seats target"; a compiled skill's `review-a-pr~847aa47c` as
 * "Review a pr" (the `~` and hash after it tell versions apart, not what it is). */
export function humanize(s: string): string {
  const t = s
    .replace(/~[0-9a-f]{6,}$/, "")
    .replace(/[_-]+/g, " ")
    .trim();
  return t ? t.charAt(0).toUpperCase() + t.slice(1) : s;
}

/** An entity id, `deal:globex-expansion`, as its type and a name to read ("Globex expansion"). Keys that aren't
 * a plain slug (an email, a number, an id) are shown as they are. */
export function entityName(entity: string): { type: string; key: string; name: string } {
  const i = entity.indexOf(":");
  const type = i < 0 ? "" : entity.slice(0, i);
  const key = i < 0 ? entity : entity.slice(i + 1);
  const named = names.get(entity);
  if (named) return { type, key, name: named };
  const slug = /^[a-z][a-z0-9]*(?:[-_][a-z0-9]+)+$/.test(key);
  return { type, key, name: slug ? humanize(key) : key };
}

// Entities' names the memory has given, for as long as the page is open: an id that says nothing to a person
// (`meeting:7d3f…`) reads as its name (the call's title) wherever it is shown. The memory sends them as `names`
// beside what it answers.
const names = new Map<string, string>();
const MAX_NAMES = 20_000;

/** Whether the memory has named `id`: a value that is a named entity's id is that entity. */
export const named = (id: string): boolean => names.has(id);

/** Keep the `names` an answer carries (`{names: {id: name}}`, at its top or under `result`). */
export function rememberNames(answer: unknown): void {
  for (const at of [answer, (answer as { result?: unknown } | null)?.result]) {
    const n = (at as { names?: unknown } | null)?.names;
    if (!n || typeof n !== "object") continue;
    if (names.size > MAX_NAMES) names.clear();
    for (const [id, name] of Object.entries(n as Record<string, unknown>))
      if (typeof name === "string" && name.trim()) names.set(id, name);
  }
}

/** A person's id as their name: `rep:jane_doe` reads "Jane Doe", `rep:sam.l@example.com` "Sam L". */
export function personName(entity: string): string {
  const { key } = entityName(entity);
  const words = (key.split("@")[0] ?? key).split(/[._\s-]+/).filter(Boolean);
  return words.length ? words.map((w) => w.charAt(0).toUpperCase() + w.slice(1)).join(" ") : key;
}

export type SourceKind = { kind: string; label: string };

/** What kind of source an episode came from, by its source's prefix (as memstore's episode types read it). */
export function sourceKind(source: string): SourceKind {
  const p = source.split(":")[0]?.toLowerCase() ?? "";
  if (addedBy(source)) return { kind: "notes", label: "Studio" };
  if (p === "slack") return { kind: "chat", label: "Slack" };
  if (["ampup", "meeting", "gong", "zoom", "recall"].includes(p))
    return { kind: "call", label: "Call" };
  if (["hubspot", "salesforce", "dynamicscrm", "crm"].includes(p))
    return { kind: "crm", label: "CRM" };
  if (p === "github") return { kind: "code", label: "GitHub" };
  if (p === "granola") return { kind: "notes", label: "Notes" };
  if (p === "doc") return { kind: "doc", label: "Document" };
  if (p === "skill" || p === "aip") return { kind: "skill", label: "Skill" };
  return { kind: "doc", label: p ? humanize(p) : "Episode" };
}

/** Who added a fact themselves (Review's "Add a fact", or "This is wrong" on a fact), from its episode's source:
 * `mcp:remember_memory:<them>:memstore:fact:<label>`, the server's `origin::ADDED`. Undefined for any other source,
 * and for a service key's (`key:<org>/<name>`), which is a program's. */
export function addedBy(source: string): string | undefined {
  const m = /^mcp:remember_memory:(.+?):memstore:fact(?::|$)/.exec(source);
  return m?.[1] && !m[1].startsWith("key:") ? m[1] : undefined;
}

/** A source as a title: `slack:C04DEALS:1727790000.1` reads "Slack · C04DEALS", `hubspot:deal:globex-expansion`
 * reads "HubSpot deal · globex-expansion". */
export function sourceTitle(source: string): string {
  const by = addedBy(source);
  if (by) return `${by} added it in Studio`;
  const [p = "", ...rest] = source.split(":");
  const brand: Record<string, string> = {
    slack: "Slack",
    hubspot: "HubSpot",
    salesforce: "Salesforce",
    github: "GitHub",
    granola: "Granola",
    ampup: "AmpUp",
    gong: "Gong",
    zoom: "Zoom",
    doc: "Document",
  };
  const head = brand[p.toLowerCase()] ?? humanize(p);
  if (!rest.length) return head;
  if (rest.length >= 2 && /^[a-z]+$/.test(rest[0] ?? ""))
    return `${head} ${rest[0]} · ${rest.slice(1).join(":")}`;
  return `${head} · ${rest.join(":")}`;
}

const toDate = (us: number | null | undefined): Date | null => {
  if (us == null) return null;
  const d = new Date(us / 1000);
  return Number.isNaN(d.getTime()) ? null : d;
};

/** Microseconds since the epoch, as a short local date and time. */
export function when(us: number | null | undefined): string {
  const d = toDate(us);
  if (!d) return "";
  return d.toLocaleString(undefined, {
    year: "numeric",
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
}

/** Microseconds since the epoch, as a date. */
export function day(us: number | null | undefined): string {
  const d = toDate(us);
  if (!d) return "";
  return d.toLocaleDateString(undefined, { year: "numeric", month: "short", day: "numeric" });
}

/** "3 days ago", "in 2 months"; the date itself past a year. */
export function ago(us: number | null | undefined): string {
  const d = toDate(us);
  if (!d) return "";
  const s = (d.getTime() - Date.now()) / 1000;
  const abs = Math.abs(s);
  const rtf = new Intl.RelativeTimeFormat(undefined, { numeric: "auto" });
  if (abs < 60) return "just now";
  if (abs < 3600) return rtf.format(Math.round(s / 60), "minute");
  if (abs < 86400) return rtf.format(Math.round(s / 3600), "hour");
  if (abs < 86400 * 30) return rtf.format(Math.round(s / 86400), "day");
  if (abs < 86400 * 365) return rtf.format(Math.round(s / (86400 * 30)), "month");
  return day(us);
}

/** An id cut short for a chip: its first characters. */
export const short = (id: string, n = 8) => (id.length > n + 2 ? id.slice(0, n) : id);
