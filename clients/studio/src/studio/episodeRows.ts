// What the Episodes page shows of a source record: its name as a person would say it, where it came from, who is in it,
// and the records that are one thing (an email exchange, a run of dependency updates) as one row.
import { useEffect, useMemo, useState } from "react";
import { browse, keptBrowse } from "../memory/api";
import { displayName, humanize, named, opaqueKey, personName, plain, sourceKind, sourceTitle } from "../memory/format";
import { groupOf } from "../memory/sourceLinks";
import type { EpisodeList, EpisodeRow, Named, Selection } from "../memory/types";

/** A tab: the kinds of source it holds, as the memory names them (what a source starts with), and what they are called. */
type Tab = { id: string; label: string; what: string; kinds: string[] };
export const TABS: Tab[] = [
  { id: "meetings", label: "Meetings", what: "meetings", kinds: ["ampup", "meeting", "call", "gong", "zoom", "recall", "granola", "fireflies"] },
  { id: "slack", label: "Slack", what: "Slack episodes", kinds: ["slack"] },
  { id: "code", label: "Code", what: "code episodes", kinds: ["github", "gitlab", "git"] },
  { id: "tickets", label: "Tickets", what: "tickets", kinds: ["linear", "jira"] },
  { id: "email", label: "Email", what: "emails", kinds: ["gmail", "email", "outlook"] },
  { id: "crm", label: "CRM", what: "CRM episodes", kinds: ["hubspot", "salesforce", "dynamicscrm", "crm"] },
  { id: "incidents", label: "Incidents", what: "incidents", kinds: ["sentry", "incident", "pagerduty"] },
];
/** Every other kind (a document someone added, a wiki page, a program's feed): one tab, which names no kind itself. */
export const OTHER: Tab = { id: "documents", label: "Documents", what: "documents", kinds: [] };
export const tabOf = (kind: string) => TABS.find((t) => t.kinds.includes(kind)) ?? OTHER;

/** Someone or some company in a record; `id`, what the list is filtered by: their entity, or their name as the text has it. */
export type Who = { name: string; id?: string; outside?: boolean };

export type Thing = {
  /** Its records' ids: the one that names it, then its parts. */
  ids: string[];
  source: string;
  at: number;
  /** A ticket's id, before its name. */
  pre?: string;
  name: string;
  /** Where it came from (`GitHub`, `#deals`) and the source prefix that is. */
  app: string;
  from: string;
  who: Who[];
  deal?: Who;
  /** The company a ticket was reported by ("Product Bug / Globex: …"). */
  org?: Who;
  state?: string;
  /** A GitHub or GitLab issue, not a pull request. */
  issue?: boolean;
  priority?: string;
  minutes?: number;
  amount?: number;
  /** The dependency updates this row stands for. */
  bumps?: Thing[];
  /** One of those, or of a row's records, shown under its row. */
  kid?: boolean;
};

/** What names are read against: the reader's own company, and the channels' names by source prefix. */
export type Known = { own: Set<string>; domains: Set<string>; channels: Map<string, string> };

export const kindIn = (source: string) => (source.split(":")[0] ?? "").toLowerCase();
/** A source's kind as the memory names it; text or a recording someone added by hand is a document. */
export const kindOf = (source: string) => (source.startsWith("mcp:remember_memory:") ? "memstore" : kindIn(source));
const EMAIL = new Set(["email", "gmail", "outlook"]);
const isEmail = (source: string) => EMAIL.has(kindIn(source));

/** The app a source prefix is, or its Slack channel. */
export function appOf(prefix: string, channels: Known["channels"]): string {
  const kind = kindIn(prefix);
  if (kind === "slack") {
    const said = prefix.split(":").find((s) => /^#./.test(s)) ?? channels.get(prefix) ?? channels.get(groupOf(prefix));
    return said ? `#${said.replace(/^#/, "")}` : "Slack";
  }
  if (kind === "ampup" || prefix.startsWith("doc:agentapp/")) return "AmpUp";
  const k = sourceKind(prefix);
  return k.kind === "call" ? humanize(kind) : k.label;
}

/** The channel a Slack record's title opens with, where its source is a permalink (`#deals · thread: …`). */
export const channelIn = (r: { source: string; title?: string | null }) =>
  /^slack:https?:/.test(r.source) ? /^#*\s*(\S+) · (?:thread|channel posts)\b/.exec(r.title ?? "")?.[1] : undefined;

/** The source prefix a row's Source filters by: its Slack channel, else its app. */
function fromOf(source: string): string {
  if (kindIn(source) === "slack") return groupOf(source);
  if (source.startsWith("doc:agentapp/")) return "doc:agentapp/";
  return `${source.split(":")[0]}:`;
}

const cap = (s: string) => s.charAt(0).toUpperCase() + s.slice(1);
/** A company's name; where only its id is known, that as a name. */
const companyName = (id: string) => cap(displayName(id));
/** Someone's first name; whole where it starts with an initial. */
export const short = (name: string) => {
  const first = name.split(" ")[0]!;
  return first.endsWith(".") ? name : first;
};
const readable = (id: string) => named(id) || !opaqueKey(id.slice(id.lastIndexOf(":") + 1));
const TYPE = /^(?:\[[A-Z]+-\d+\]\s*)?(?:(?:feat|fix|bug|chore|docs|refactor|perf|test|ci|build|style|revert)(?:\([^)]*\))?!?:\s*)?/i;
const GREETING = /^(?:hi|hey|hello)\b[\s,!]*(?:(?:all|team|everyone|folks|guys)\b)?[\s,!:-]*/i;
// A mention may be left as its id (`@U01ABCDEFGH`).
// ponytail: a mention is one or two capitalised words, so a capitalised first word right after a one-word name goes too.
const MENTIONS = /^(?:@(?:[UW][A-Z\d]{8,}\b|\p{Lu}[\p{L}.'-]*(?: \p{Lu}[\p{L}.'-]*)?|\S+)[\s,:]*)+/u;

/** A meeting led by the company it was with: "Globex <> AmpUp | Rollout plan" is "Globex: Rollout plan". */
function meetingName(title: string, account: string | undefined, own: Set<string>): string {
  const said = title.replace(/^\s*\[[^\]]+\]\s*/, "");
  const all = said.split(/\s*(?:<>|\||↔)\s*|\s+[-–—x/]\s+|:\s+/).filter(Boolean);
  const theirs = all.filter((p) => !own.has(plain(p)));
  if (!account) {
    if (theirs.length === all.length || !theirs.length) return said;
    return [theirs[0], theirs.slice(1).join(", ")].filter(Boolean).join(": ");
  }
  const rest = theirs.filter((p) => plain(p) !== plain(account)).join(", ");
  if (!rest) return account;
  return plain(rest).includes(plain(account)) ? rest : `${account}: ${rest}`;
}

/** A name written in capitals, as a name: "RED AIRCRAFT" is "Red Aircraft". */
const unshout = (s: string) => (s === s.toUpperCase() ? s.toLowerCase().replace(/(^|[\s-])\p{L}/gu, (c) => c.toUpperCase()) : s);

function crmName(name: string, stage: string | undefined): string {
  if (!stage || /^\d+$/.test(stage)) return name;
  if (/lost/i.test(stage)) return `${name} was lost`;
  if (/won/i.test(stage)) return `${name} was won`;
  return `${name} moved to ${humanize(stage)}`;
}

type Record = Pick<EpisodeRow, "episode_id" | "source" | "occurred_at" | "about"> &
  Partial<Pick<EpisodeRow, "title" | "says" | "parts">>;

/** Whether a record is with any of `about` (a line each), as the server tells it. */
export const isWith = (r: Record, about: string) =>
  !about ||
  about.split("\n").some((a) => r.about.includes(a) || r.says?.people?.some((p) => p.name.toLowerCase() === a.toLowerCase()));

/** Someone the server lists to filter by, as a row says them; none where their id says nothing to a person. */
export function whoOf({ id, name, company }: Named, known: Known): Who | undefined {
  if (id.includes(":") && !name && !readable(id)) return;
  const org = company || /^(account|deal):/.test(id);
  const said = id !== name && org ? companyName(id) : name || displayName(id);
  const at = id.split("@")[1]?.toLowerCase();
  return {
    id,
    name: said.includes("@") ? personName(`_:${said}`) : /^dependabot(\[bot\])?$/i.test(said) ? "Dependabot" : said,
    outside: org || (!!at && !id.startsWith("rep:") && !known.domains.has(at)),
  };
}

export function thingOf(r: Record, known: Known): Thing {
  const { source, about } = r;
  const kind = kindIn(source);
  const says = r.says ?? {};
  // A heading's own reference and state, where the server doesn't leave them out.
  let name = (says.title ?? r.title ?? "").replace(/\s\((?:pr|mr|issue|linear|commit) [^)]*\)$/, "").trim();
  let pre: string | undefined;
  const org = says.customer && cap(says.customer);
  let deal: string | undefined;
  const companies = about.filter((a) => /^(account|deal):/.test(a) && readable(a));
  const company = companies.find((a) => a.startsWith("account:")) ?? companies[0];
  if (kind === "github" || kind === "gitlab") {
    const reviews = /^Reviews of pr [^#\s]*?([^/#\s]+)#(\d+)/.exec(name);
    name = reviews ? `Reviews of ${reviews[1]} #${reviews[2]}` : name.replace(TYPE, "");
  } else if (kind === "linear") {
    const id = /^([A-Z][A-Z0-9]*-\d+)\s+(.*)$/s.exec(name);
    if (id) [pre, name] = [id[1], id[2]!];
  } else if (kind === "slack") {
    name = name
      // What the search finds is titled by its first line, its time and author with it.
      .replace(/^\[\d{4}-\d{2}-\d{2} \d{2}:\d{2}\] [^:]+: /, "")
      .replace(/<?https?:\/\/[^\s>]+>?/g, "")
      .trim()
      .replace(GREETING, "")
      .replace(MENTIONS, "")
      .replace(GREETING, "");
  } else if (isEmail(source)) {
    name = name.replace(/^(?:(?:re|fwd?)\s*:\s*)+/i, "");
  } else if (sourceKind(source).kind === "crm" && says.title) {
    deal = name;
    name = crmName(name, says.state);
  } else if (sourceKind(source).kind === "call") {
    name = meetingName(name, company && companyName(company), known.own);
  }
  if (source.startsWith("doc:agentapp/")) {
    const stage = /^Pipeline stage: (.+?) → (.+?) — (.+)$/.exec(name);
    name = stage ? crmName(unshout(stage[3]!), stage[2]) : name.replace(" — ", ": ");
  }
  name = name.replace(/\s+/g, " ").trim() || sourceTitle(source);

  let who: Who[] = [];
  const people = says.people?.length
    ? says.people
    : about.filter((a) => (isEmail(source) ? /^(person|rep|contact):/ : /^(person|rep|contact|account):/).test(a) && readable(a)).map((id) => ({ id, name: "" }));
  for (const p of org ? [] : people) {
    const at = p.id?.split("@")[1]?.toLowerCase();
    const said = p.name || (!p.id ? "" : p.id.startsWith("account:") ? companyName(p.id) : displayName(p.id));
    const one = said.includes("@") ? personName(`_:${said}`) : /^dependabot(\[bot\])?$/i.test(said) ? "Dependabot" : said;
    if (!one || who.some((w) => w.name === one)) continue;
    who.push({
      name: one,
      // The server finds an entity the record is about, and a name in the text of these kinds.
      id: p.id && about.includes(p.id) ? p.id : (["github", "gitlab", "linear", "slack"].includes(kind) && p.name) || undefined,
      outside: !!p.id?.startsWith("account:") || (!!at && !p.id!.startsWith("rep:") && !known.domains.has(at)),
    });
  }
  const reported: Who | undefined = org ? { name: org, outside: true, id: company ?? org } : undefined;
  // Those from outside first: they are who a meeting or an email was with.
  if (deal) who = [{ name: deal, outside: true, id: company ?? about.find((a) => /^(account|deal):/.test(a)) }];
  who = reported ? [reported] : [...who.filter((w) => w.outside), ...who.filter((w) => !w.outside)];
  const channel = channelIn(r);
  const app = channel ? `#${channel}` : appOf(source, known.channels);
  return {
    ids: [r.episode_id, ...(r.parts ?? [])],
    source,
    at: r.occurred_at,
    pre,
    name: cap(name),
    app,
    from: fromOf(source),
    who,
    deal: company ? { name: companyName(company), id: company, outside: true } : undefined,
    org: reported,
    state: says.state,
    issue: about.some((a) => a.startsWith("issue:")),
    priority: says.priority,
    minutes: says.minutes,
    amount: says.amount,
  };
}

/** A dependency update in few words: "Bump vite from 6.4.6 to 8.4.4" is "vite, 6.4.6 to 8.4.4". */
const bumpName = (name: string) =>
  name
    .replace(/^bump the (\S+) group.* with (\d+ updates?).*$/i, "The $1 group, $2")
    .replace(/^bump (.+?) from (\S+) to (\S+?)(?: (in \S+))?$/i, (_, what, from, to, where) =>
      [what, `${from} to ${to}`, where].filter(Boolean).join(", "),
    )
    .replace(/^bump /i, "");
const isBump = (t: Thing) => t.who[0]?.name === "Dependabot" && t.state !== "merged" && t.state !== "closed";

/**
 * The rows as things: an email exchange (one subject, one deal, else the same people) and an app's notes of the same name and day are one row
 * each, at the newest's place, and open dependency updates are one row that stands for them.
 * ponytail: over the rows read so far, so an exchange running past the last page joins up as more is read.
 */
export function fold(things: Thing[]): Thing[] {
  const out: Thing[] = [];
  const at = new Map<string, number>();
  const bumps = things.filter(isBump);
  for (const t of things) {
    if (bumps.length > 1 && isBump(t)) {
      if (t === bumps[0]) 
        out.push({
          ...t,
          ids: [],
          name: "Dependency updates",
          bumps: bumps.map((b) => ({ ...b, name: bumpName(b.name), kid: true })),
        });
      continue;
    }
    const key = isEmail(t.source)
      ? `email|${t.name.toLowerCase()}|${t.deal?.id ?? t.who.map((w) => w.id ?? w.name).sort().join()}`
      : kindIn(t.source) === "doc"
        ? `doc|${t.from}|${t.name}|${new Date(t.at / 1000).toDateString()}`
        : null;
    const i = key ? at.get(key) : undefined;
    if (key == null || i == null) {
      if (key) at.set(key, out.length);
      out.push(t);
      continue;
    }
    const head = out[i]!;
    const more = t.who.filter((w) => !head.who.some((h) => h.name === w.name));
    out[i] = { ...head, ids: [...head.ids, ...t.ids], who: [...head.who, ...more] };
  }
  return out;
}

export const length = (min: number) =>
  min < 60 ? `${min} min` : `${Math.floor(min / 60)} h${min % 60 ? ` ${min % 60} min` : ""}`;

/* ---------- Marks: what a record is and, in shape and colour, how it stands ---------- */

/** `icon`: one of the shared icons (memory/ui.tsx). */
export type MarkOf = { icon: string; tone: string; say: string };
const DOC: MarkOf = { icon: "doc", tone: "doc", say: "Document" };
const KIND: { [tab: string]: MarkOf } = {
  code: { icon: "code", tone: "code", say: "Code" },
  slack: { icon: "chat", tone: "slack", say: "Slack" },
  tickets: { icon: "ticket", tone: "ticket", say: "Ticket" },
  meetings: { icon: "call", tone: "call", say: "Call" },
  email: { icon: "mail", tone: "email", say: "Email" },
  crm: { icon: "crm", tone: "crm", say: "CRM" },
};
/** What kind of record a source is. */
export const kindMark = (source: string): MarkOf => KIND[tabOf(kindIn(source)).id] ?? DOC;

/** A row's mark: its kind's, or a pull request's, a ticket's or a deal's state. */
export function markOf(t: Pick<Thing, "source" | "state" | "issue">): MarkOf {
  const kind = kindMark(t.source);
  const state = t.state ?? "";
  const say = state ? `${kind.say}, ${state}` : kind.say;
  const is = (re: RegExp) => re.test(state);
  switch (kind.tone) {
    case "code": {
      // A commit, or a repository's file, stands nowhere.
      if (!state) return kindIn(t.source) === "git" ? { ...kind, say: "Commit" } : kind;
      const open = is(/open/i);
      if (t.issue) return { icon: open ? "state-todo" : "state-done", tone: open ? "good" : "gone", say: `Issue, ${state}` };
      const pull = `Pull request, ${state}`;
      if (is(/merged/i)) return { icon: "pr-merged", tone: "merged", say: pull };
      return open ? { icon: "pr-open", tone: "good", say: pull } : { icon: "pr-closed", tone: "gone", say: pull };
    }
    case "ticket":
      if (is(/triage/i)) return { icon: "state-triage", tone: "triage", say };
      if (is(/done|complete|released/i)) return { icon: "state-done", tone: "good", say };
      if (is(/cancel|duplicate/i)) return { icon: "state-lost", tone: "gone", say };
      if (is(/review|progress/i)) return { icon: "state-review", tone: "review", say };
      return { icon: "state-todo", tone: "todo", say };
    case "crm":
      if (is(/lost/i)) return { icon: "state-lost", tone: "lost", say };
      if (is(/won/i)) return { icon: "state-done", tone: "good", say };
      return { icon: "state-todo", tone: "todo", say };
    default:
      return kind;
  }
}

/* ---------- Reading the list ---------- */

/** A page of the list, and how many each further read adds. */
export const PAGE = 50;
export const NO_LIST: EpisodeList = { episodes: [], count: 0, week: 0, latest: null, kinds: [], groups: [], cursor: null };
/** `stuck`: the next page could not be read. */
export type Got = { key: string; list?: EpisodeList; rows: EpisodeRow[]; more?: boolean; stuck?: boolean; error?: unknown };

/**
 * The records `req` asks for, a page at a time, read again when `key` changes (null, not read yet): null until they
 * are read, or what this page last read of them meanwhile (its next pages wait for the read). `held` is the answer where it is known already.
 */
export function useEpisodeList(
  key: string | null,
  req: { [field: string]: unknown },
  sel: Selection,
  { held, onRead }: { held?: EpisodeList; onRead: (list: EpisodeList) => void },
): { cur: Got | null; showMore: (limit?: number) => void } {
  const [got, setGot] = useState<Got | null>(null);
  useEffect(() => {
    if (key == null || got?.key === key) return;
    if (held) {
      setGot({ key, list: held, rows: held.episodes });
      return;
    }
    let live = true;
    browse<EpisodeList>(req, sel).then(
      (list) => {
        if (!live) return;
        onRead(list);
        setGot({ key, list, rows: list.episodes ?? [] });
      },
      (error) => live && setGot({ key, rows: [], error }),
    );
    return () => {
      live = false;
    };
  }, [key]);
  const last = useMemo<Got | null>(() => {
    const list = key == null || held ? undefined : keptBrowse<EpisodeList>(req, sel);
    return list ? { key: key!, list, rows: list.episodes ?? [] } : null;
  }, [key]);
  const cur = got?.key === key ? got : last;
  const showMore = (limit = PAGE) => {
    if (!cur?.list?.cursor || cur.more || cur === last) return;
    const at = cur.list.cursor;
    setGot({ ...cur, more: true, stuck: false });
    browse<EpisodeList>({ ...req, limit, cursor: at }, sel).then(
      (next) =>
        setGot((g) =>
          g?.key === key && g.list
            ? { ...g, more: false, rows: [...g.rows, ...(next.episodes ?? [])], list: { ...g.list, cursor: next.cursor } }
            : g,
        ),
      () => setGot((g) => (g?.key === key ? { ...g, more: false, stuck: true } : g)),
    );
  };
  return { cur, showMore };
}
