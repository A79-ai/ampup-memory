import { useEffect, useMemo, useRef, useState } from "react";
import { ApiError, call, keep, keptAs, refused } from "./api";
import { Markdown } from "./markdown";
import type { Focus, Selection } from "./types";
import { transport, type RepoConnection } from "../transport";
import { forgeName, GITLAB_MARK, repoOfKey } from "../studio/forge";
import { usePoll } from "./poll";
import { Icon, Logo } from "./ui";
import { useOrgLabel } from "./orgLabel";
import { Modal, useConfirm } from "./modal";
import { ImportSkills } from "./importSkills";
import { audience } from "./entity";
import "./playground.css";
import { useOption } from "./hashOptions";
import { personLabel, SessionTable, WentChip } from "../studio/sessionTable";
import {
  BackLink,
  FilterSection,
  ListBar,
  ListHead,
  ListSplit,
  Pick,
  SearchBox,
  Seg,
  SidePanel,
  SidePanelBar,
  SidePanelHead,
  SortFilter,
  TileFilter,
  MetaList,
  MetaStyle,
  useCardMeta,
  useSidePanel,
  type HeadCol,
  type MetaField,
} from "../studio/listKit";

// Skills (memstore's `/skills/review`): a connected repository's own SKILL.md files and the ones the memory compiled,
// how the sessions that loaded each one went (what became of their pull requests, the person's next moves), the
// votes people gave it, its versions, and the revision the learning model proposes from that. Nothing is written to
// a repository from here: a revision reaches one as a pull request an admin approves.

type Tally = { positive: number; negative: number; very_negative: number };
type Graded = {
  uses: number;
  people: number;
  succeeded: number;
  failed: number;
  unknown: number;
  last_used: number | null;
  /** Sessions in the last 7 days. */
  recent?: number;
};
/** One change of a revision: its short `title` (none on one made before titles), its full text, why, and the sessions
 * it came from (their ids in the skill's `uses`). */
type Change = { title?: string | null; what?: string; why?: string; sessions?: string[] };
type Proposal = {
  /** An imported skill's revision, approved: agents are served it, unless undone since (a list says only whether). */
  applied?: { at?: number } | boolean | null;
  undone?: object | null;
  /** The revision approved before this one, which agents are served while this one waits. */
  accepted?: Pick<Proposal, "skill_md" | "applied"> | null;
  verdict: "revise" | "keep";
  summary: string;
  stale?: boolean;
  proposed_at?: number;
  /** When a review last read the skill (µs), whether or not it proposed anything new. */
  passed_at?: number;
  changes?: Change[];
  skill_md?: string | null;
  evidence?: { reviewed?: number; excerpts?: boolean };
  model?: string;
  /** The pull request opened for it (an org's connector opens them), and what became of it. */
  pr?: Pr | null;
  /** An admin approved it for a pull request, which the connector opens next. */
  approved?: { by: string; at: number } | null;
};
type Pr = {
  number?: number;
  url?: string;
  state: "open" | "merged" | "closed";
  /** Why its reviewers closed it; for an open one, why the approved revision wasn't written to it. */
  reason?: string;
  /** When it was last opened or updated (µs). */
  at?: number;
  /** The revision written to it: its proposal's `proposed_at`. */
  holds?: { proposed_at?: number };
};
type Summary = {
  key: string;
  name: string;
  description?: string | null;
  origin: "repo" | "compiled" | "imported";
  title?: string | null;
  repo: string | null;
  path: string | null;
  /** An imported skill kept as its importer's own: who imported it. */
  owner?: string | null;
  /** When the version read was written (µs). */
  at?: number;
  graded: Graded;
  feedback: Tally;
  proposal: Pick<
    Proposal,
    "verdict" | "summary" | "stale" | "proposed_at" | "pr" | "approved" | "applied"
  > | null;
};
/** A skill's row in a list: what the row shows, the rest read when it is opened ([`Detail`]). */
type Row = Pick<
  Summary,
  | "key"
  | "name"
  | "owner"
  | "origin"
  | "title"
  | "repo"
  | "path"
  | "feedback"
  | "description"
> & {
  graded: Pick<
    Graded,
    "uses" | "succeeded" | "failed" | "last_used" | "recent"
  >;
  proposal: Pick<Proposal, "verdict" | "stale" | "pr" | "approved" | "applied" | "undone"> | null;
  /** An imported skill's readers: "me" (its importer), "org" or "group:<g>". */
  share?: string;
};
/** A session that used a skill. Who ran it and its task are absent where the reader may not see them. */
type Use = {
  id: string;
  at: number;
  outcome: "succeeded" | "failed" | "unknown";
  graded_by?: string | null;
  person?: string | null;
  task?: string | null;
  mine?: boolean;
};
/** One day of sessions (`day`, its start in µs) and how they went. */
export type Day = { day: number; succeeded: number; failed: number; unknown: number };
type Version = { episode_id: string; at: number; body: string; live: boolean };
type Detail = Omit<Summary, "proposal"> & {
  body: string;
  proposal: Proposal | null;
  may_review: boolean;
  /** Whether this reader decides on its revision: an admin, or whoever imported it. */
  may_approve?: boolean;
  /** An imported skill this reader may delete: they imported it, or they are an admin. */
  may_delete?: boolean;
  /** An imported skill's readers (its ACL), and who reads it as an import says it: `me`, `group:<g>` or `org`. */
  readers?: string[];
  share?: string;
  /** Whether this reader may change who reads it (by importing it again): they imported it. */
  may_share?: boolean;
  /** A repository's skill the team imported a copy of too (both read by this reader): the copy, and whether it is the
   * same file. The repository's comes first: the copy is hidden from this reader's list. */
  imported_copy?: {
    key: string;
    same: boolean;
    at: number;
    /** Sessions outside the repository that used the copy (there, it is the one on disk), and their people. */
    uses_outside?: number;
    people_outside?: number;
  };
  uses?: { sessions: Use[]; daily: Day[] };
  versions?: Version[];
};

/** A page of the list, and the counts the tabs show (an engine before paging sends every skill and no counts). */
type Paged = {
  skills: Row[];
  may_review?: boolean;
  /** Who reads it, as a row's `owner` names them. */
  me?: string;
  total?: number;
  attention_total?: number;
  repo_total?: number;
  /** How many skills of each origin `q` names (an engine before the type filter sends none). */
  origin_totals?: Partial<Record<Summary["origin"], number>>;
  /** How many skills of each source (a repository's `OWNER/REPO`, else `compiled` or `imported`) of the type asked. */
  source_totals?: Record<string, number>;
  /** Over the skills listed (of the origin asked for): their uses, those in the last 7 days, and how they went. */
  uses_total?: number;
  recent_total?: number;
  succeeded_total?: number;
  failed_total?: number;
  next_offset?: number | null;
  /** An answer from before a session, vote or skill that came since, while the server works out the next. */
  refreshing?: boolean;
};
/** Skills a page reads. */
const PAGE = 50;
/** A first page answered while the server works out the next is read again after this long, at most this often. */
const AGAIN_MS = 3000;
const AGAIN_TRIES = 5;

const ago = (micros?: number | null) => {
  if (!micros) return "never";
  const s = Math.max(0, (Date.now() - micros / 1000) / 1000);
  if (s < 60) return "just now";
  if (s < 3600) return `${Math.floor(s / 60)}m ago`;
  if (s < 86400) return `${Math.floor(s / 3600)}h ago`;
  return `${Math.floor(s / 86400)}d ago`;
};
const when = (micros: number) =>
  new Date(micros / 1000).toLocaleDateString(undefined, {
    month: "short",
    day: "numeric",
    year: "numeric",
  });

/** GitHub's mark: a skill read from a repository. */
function GitHubMark({ size = 14 }: { size?: number }) {
  return (
    <svg
      viewBox="0 0 16 16"
      width={size}
      height={size}
      aria-hidden
      className="rs-mark"
    >
      <path
        fill="currentColor"
        d="M8 0C3.58 0 0 3.58 0 8c0 3.54 2.29 6.53 5.47 7.59.4.07.55-.17.55-.38 0-.19-.01-.82-.01-1.49-2.01.37-2.53-.49-2.69-.94-.09-.23-.48-.94-.82-1.13-.28-.15-.68-.52-.01-.53.63-.01 1.08.58 1.23.82.72 1.21 1.87.87 2.33.66.07-.52.28-.87.51-1.07-1.78-.2-3.64-.89-3.64-3.95 0-.87.31-1.59.82-2.15-.08-.2-.36-1.02.08-2.12 0 0 .67-.21 2.2.82.64-.18 1.32-.27 2-.27.68 0 1.36.09 2 .27 1.53-1.04 2.2-.82 2.2-.82.44 1.1.16 1.92.08 2.12.51.56.82 1.27.82 2.15 0 3.07-1.87 3.75-3.65 3.95.29.25.54.73.54 1.48 0 1.07-.01 1.93-.01 2.2 0 .21.15.46.55.38A8.013 8.013 0 0016 8c0-4.42-3.58-8-8-8z"
      />
    </svg>
  );
}

/** GitLab's mark: a skill read from a GitLab project. */
function GitLabMark({ size = 14 }: { size?: number }) {
  return (
    <svg viewBox="0 0 24 24" width={size} height={size} aria-hidden className="rs-mark">
      <path fill="currentColor" d={GITLAB_MARK} />
    </svg>
  );
}

/** A skill's repository by its key: GitHub's `owner/repo` as is, a GitLab project's `gitlab~a~b/c` as `a/b/c`. */
const repoName = (repo: string | null | undefined) => (repo ? repoOfKey(repo).name : "");
/** Where a skill's repository is, in the page's words: GitHub or GitLab. */
const forgeOf = (repo: string | null | undefined) => forgeName(repoOfKey(repo ?? "").forge);

/** The mark of where a skill comes from: GitHub's (or GitLab's) for a repository's, the host's brand (else the
 * Studio's) for one the memory compiled. */
function SourceMark({
  origin,
  repo,
  size = 14,
}: {
  origin: "repo" | "compiled" | "imported";
  /** The repository's key, for a repository's skill. */
  repo?: string | null;
  size?: number;
}) {
  if (origin === "repo")
    return repoOfKey(repo ?? "").forge === "gitlab" ? <GitLabMark size={size} /> : <GitHubMark size={size} />;
  if (origin === "imported")
    return (
      <span className="rs-mark">
        <Icon name="upload" size={size} />
      </span>
    );
  const host = transport().compiledMark?.();
  return host ? (
    <span className="rs-mark rs-host-mark">{host}</span>
  ) : (
    <Logo size={size + 2} />
  );
}

/** Where the list groups compiled skills: they belong to no repository. */
export const COMPILED = "Compiled by the memory";
/** Where the list groups the skills an admin imported (an upload, `skills push`). */
export const IMPORTED = "Imported";

/** The group a skill is listed in: its repository, else where it came from. */
export const groupOf = (s: { repo: string | null; origin: string }) =>
  s.repo ?? (s.origin === "imported" ? IMPORTED : COMPILED);
/** The groups in the order a list shows them: the repositories by name, then the imported, then the compiled. */
export const groupOrder = (a: string, b: string) => {
  const rank = (g: string) => (g === COMPILED ? 2 : g === IMPORTED ? 1 : 0);
  return rank(a) - rank(b) || a.localeCompare(b);
};
/** The Skills list's type filter (`type` in the link): where a skill comes from, in the words the page uses. */
const TYPES: { id: Summary["origin"]; label: string }[] = [
  { id: "repo", label: "Repository" },
  { id: "compiled", label: "Compiled" },
  { id: "imported", label: "Imported" },
];
const typeLabel = (o: Summary["origin"]) =>
  TYPES.find((t) => t.id === o)?.label ?? o;
/** A skill's source, as the source filter names it: its repository, else its origin. */
const sourceOf = (s: { repo: string | null; origin: string }) =>
  s.repo ?? s.origin;
const sourceLabel = (src: string) =>
  TYPES.some((t) => t.id === src) ? typeLabel(src as Summary["origin"]) : repoName(src);
/** The sources in the order the filter lists them: the repositories by name, then Imported, then Compiled. */
const sourceOrder = (a: string, b: string) => {
  const rank = (x: string) => (x === "compiled" ? 2 : x === "imported" ? 1 : 0);
  return rank(a) - rank(b) || a.localeCompare(b);
};
const down = (t: Tally) => t.negative + t.very_negative;

/** A skill whose newest review proposes a change nobody has acted on yet: what "Needs attention" lists. */
const needsAttention = (p: Row["proposal"]) =>
  !!p && p.verdict === "revise" && !p.stale && !isLive(p) && p.pr?.state !== "merged";

/** An imported skill's revision agents are served: approved, and not undone since. */
const isLive = (p: Pick<Proposal, "applied" | "undone">) => !!p.applied && !p.undone;

/** Someone approved or rejected its newest review, or it proposed no change: the next review is the dream's, once there
 * is new evidence. A compiled skill's is never decided on, and the dream leaves those out. */
const isDecided = ({ origin, proposal: p }: Detail) =>
  origin !== "compiled" &&
  !!p &&
  (p.verdict === "keep" || !!p.applied || !!p.approved || p.pr?.state === "merged" || p.pr?.state === "closed");

/** How long a review the server gave up answering is waited for (ms). */
const REVIEW_WAIT_MS = 5 * 60_000;

/** An imported skill's approved revision, which agents are served in place of what was imported: its newest, else the
 * one approved before it. */
const approvedOf = ({ proposal: p }: Detail) => {
  const from = !p || p.stale ? null : isLive(p) ? p : p.accepted;
  return from?.applied && from.skill_md ? from : null;
};

/** The text agents are served now. */
const served = (d: Detail) => approvedOf(d)?.skill_md ?? d.body;

/** Its versions, newest first, an approved revision the live one of them. */
const versionsOf = (d: Detail) => {
  const vs = d.versions ?? [];
  const p = approvedOf(d);
  if (!p?.skill_md) return vs;
  const at = typeof p.applied === "object" ? (p.applied?.at ?? 0) : 0;
  return [
    { episode_id: APPROVED, at, live: true, body: p.skill_md },
    ...vs.map((v) => ({ ...v, live: false })),
  ];
};
const APPROVED = "approved";

/** How long an approval waits for the connector to say it opened or updated the pull request: past it, the
 * approval failed (the file changed since, say) and may be asked again. */
const PR_WAIT_US = 5 * 60 * 1_000_000;

/** An approval the connector hasn't yet answered with the pull request it opened or updated (the pull request it
 * last said is from before it), within [`PR_WAIT_US`]. */
const awaitingPr = (p: Pick<Proposal, "approved" | "pr">) =>
  !!p.approved &&
  (p.pr?.at ?? 0) < p.approved.at &&
  Date.now() * 1000 - p.approved.at < PR_WAIT_US;

/** A proposal's pull request (a GitLab merge request), as a chip linking to it on GitHub (GitLab). */
function PrChip({
  pr,
  approved,
}: {
  pr?: Pr | null;
  approved?: Proposal["approved"];
}) {
  if (!pr) {
    return approved ? (
      <span className="rs-badge is-revise">
        Approved · opening a pull request…
      </span>
    ) : null;
  }
  const label =
    pr.state === "open"
      ? "open"
      : pr.state === "merged"
        ? "merged"
        : "closed without merging";
  const chip = (
    <span
      className={`rs-badge ${pr.state === "merged" ? "is-keep" : pr.state === "open" ? "is-revise" : ""}`}
    >
      {pr.url?.includes("/-/merge_requests/")
        ? `MR ${pr.number ? `!${pr.number}` : ""}`
        : `PR ${pr.number ? `#${pr.number}` : ""}`}{" "}
      {label}
    </span>
  );
  return pr.url ? (
    <a href={pr.url} target="_blank" rel="noreferrer">
      {chip}
    </a>
  ) : (
    chip
  );
}

/** The badge a skill's latest proposal shows beside its name. */
function badge(p: Row["proposal"]) {
  if (!p) return null;
  if (p.pr || p.approved) return <PrChip pr={p.pr} approved={p.approved} />;
  if (p.stale) return <span className="rs-badge">Changed since review</span>;
  return needsAttention(p) ? (
    <span className="rs-badge is-attention">Needs attention</span>
  ) : null;
}

/** Lines of `a` and `b` as a unified diff: each line kept, removed or added (a longest-common-subsequence walk). */
function diffLines(
  a: string,
  b: string,
): { kind: " " | "-" | "+"; text: string }[] {
  const x = a.split("\n");
  const y = b.split("\n");
  const n = x.length;
  const m = y.length;
  // A skill is a few hundred lines at most: the table fits.
  const lcs: number[][] = Array.from({ length: n + 1 }, () =>
    new Array<number>(m + 1).fill(0),
  );
  for (let i = n - 1; i >= 0; i--)
    for (let j = m - 1; j >= 0; j--)
      lcs[i]![j] =
        x[i] === y[j]
          ? lcs[i + 1]![j + 1]! + 1
          : Math.max(lcs[i + 1]![j]!, lcs[i]![j + 1]!);
  const out: { kind: " " | "-" | "+"; text: string }[] = [];
  let i = 0;
  let j = 0;
  while (i < n && j < m) {
    if (x[i] === y[j]) {
      out.push({ kind: " ", text: x[i]! });
      i++;
      j++;
    } else if (lcs[i + 1]![j]! >= lcs[i]![j + 1]!)
      out.push({ kind: "-", text: x[i++]! });
    else out.push({ kind: "+", text: y[j++]! });
  }
  while (i < n) out.push({ kind: "-", text: x[i++]! });
  while (j < m) out.push({ kind: "+", text: y[j++]! });
  return out;
}

/** How many lines a change adds and removes. */
export function counted(before: string, after: string) {
  const lines = diffLines(before, after);
  return {
    added: lines.filter((l) => l.kind === "+").length,
    removed: lines.filter((l) => l.kind === "-").length,

  };
}

/** The diff, with long runs of unchanged lines folded to a few on each side of a change. */
export function Diff({
  before,
  after,
}: {
  before: string;
  after: string;
}) {
  const lines = useMemo(() => diffLines(before, after), [before, after]);
  const CONTEXT = 3;
  const near = lines.map((_, i) =>
    lines
      .slice(Math.max(0, i - CONTEXT), i + CONTEXT + 1)
      .some((l) => l.kind !== " "),
  );
  const rows: React.ReactNode[] = [];
  let folded = 0;
  lines.forEach((l, i) => {
    if (!near[i]) {
      folded++;
      return;
    }
    if (folded) {
      rows.push(
        <div key={`f${i}`} className="rs-fold">
          ⋯ {folded} unchanged {folded === 1 ? "line" : "lines"}
        </div>,
      );
      folded = 0;
    }
    rows.push(
      <div
        key={i}
        className={`rs-line ${l.kind === "+" ? "is-add" : l.kind === "-" ? "is-del" : ""}`}
      >
        <span className="rs-sign">{l.kind}</span>
        {l.text || " "}
      </div>,
    );
  });
  if (folded)
    rows.push(
      <div key="f-end" className="rs-fold">
        ⋯ {folded} unchanged {folded === 1 ? "line" : "lines"}
      </div>,
    );
  if (!lines.some((l) => l.kind !== " "))
    return <div className="rs-diff rs-fold">No changes.</div>;
  return <div className="rs-diff">{rows}</div>;
}

/** A SKILL.md's frontmatter (`---` … `---`), apart from the rest: shown as it is written, not as prose. */
function frontmatter(body: string): { front: string | null; rest: string } {
  // A compiled skill's first line is the compiler's own record of it (its sources, its compiler): not the skill.
  body = body.replace(/^<!-- memstore skill [^\n]*-->\n?/, "");
  const m = /^---\n([\s\S]*?)\n---\n?/.exec(body);
  return m
    ? { front: m[1]!, rest: body.slice(m[0].length) }
    : { front: null, rest: body };
}

/** A source a compiled skill rests on, in words: an upload by its file's name, a repository by its name. */
function sourceInWords(id: string): string {
  const upload = /:upload:(.+)$/.exec(id);
  if (upload) return `Uploaded · ${upload[1]}`;
  const gh = /^github:([^#\s]+)/.exec(id);
  if (gh) return `GitHub · ${gh[1]}`;
  const gl = /^gitlab:([^#\s]+)/.exec(id);
  if (gl) return `GitLab · ${gl[1]}`;
  const web = /^(?:web:)?(https?:\/\/\S+)/.exec(id);
  if (web) return web[1]!;
  const kind = id.split(":")[0] ?? id;
  return kind ? `${kind[0]!.toUpperCase()}${kind.slice(1)}` : id;
}

/** A compiled skill's own lines, as a reader reads them: its sources in words, and not the compiler's AIP pointer. */
function readable(body: string): string {
  return body
    .replace(/^\*\*Sources:\*\*\s*(.+)$/m, (_, list: string) => {
      const named = [
        ...new Set(
          list
            .split(/,\s*/)
            .map((x) => sourceInWords(x.trim()))
            .filter(Boolean),
        ),
      ];
      return `**Sources:** ${named.join(", ")}`;
    })
    .replace(/^\(AIP graph: `[^`]*`\)\s*$/m, "")
    .replace(MARKERS, "");
}

/** A SKILL.md as a file shows it: its frontmatter as written, then the rest rendered. */
function SkillFile({ body }: { body: string }) {
  const { front, rest: raw } = frontmatter(body);
  const rest = readable(raw);
  return (
    <>
      {front && <pre className="rs-front">{front}</pre>}
      <Markdown text={rest} />
    </>
  );
}

/** The lines that mark where what was learned starts and ends: for the engine, not for readers. */
const MARKERS = /^<!-- (?:learned from the sessions|end of what was learned)[^\n]*-->\n?/gm;

/** A SKILL.md's `## ` sections, each with its text: the parts its Overview folds open one at a time. */
function sections(
  body: string,
): { title: string; text: string; items: number }[] {
  const out: { title: string; text: string; items: number }[] = [];
  // The frontmatter is the skill's name and description, said in the header already; a compiled skill's first
  // line, the compiler's record of it.
  const text = body
    .replace(/^<!-- memstore skill [^\n]*-->\n?/, "")
    .replace(/^---\n[\s\S]*?\n---\n?/, "")
    .replace(MARKERS, "");
  let cur: { title: string; lines: string[] } | null = null;
  for (const line of text.split("\n")) {
    const h = /^##\s+(.+)$/.exec(line);
    if (h) {
      if (cur) out.push(done(cur));
      cur = { title: h[1]!.trim(), lines: [] };
    } else if (cur) cur.lines.push(line);
  }
  if (cur) out.push(done(cur));
  return out;
  function done(c: { title: string; lines: string[] }) {
    const t = c.lines.join("\n").trim();
    return {
      title: c.title,
      text: t,
      items: c.lines.filter((l) => /^\s*(?:[-*]|\d+\.)\s+/.test(l)).length,
    };
  }
}

function Overview({
  d,
  onReview,
  onReviewNow,
  reviewing,
}: {
  d: Detail;
  onReview: () => void;
  onReviewNow: () => void;
  reviewing: boolean;
}) {
  // One with no sections of its own is shown whole, not only what was learned.
  const parts = useMemo(() => (sections(d.body).length ? sections(served(d)) : []), [d]);
  const [version, setVersion] = useState<number | null>(null);
  const [open, setOpen] = useState<number | null>(parts.length ? 0 : null);
  return (
    <div className="rs-grid">
      <div className="rs-col">
        {parts.length > 0 ? (
          <div className="card rs-acc">
            {parts.map((s, i) => (
              <div
                key={i}
                className={`rs-acc-item ${open === i ? "is-open" : ""}`}
              >
                <button
                  type="button"
                  className="rs-acc-head"
                  aria-expanded={open === i}
                  onClick={() => setOpen(open === i ? null : i)}
                >
                  <span>{s.title}</span>
                  <span className="muted rs-acc-n">
                    {s.items > 0 && s.items}
                    <Icon name={open === i ? "up" : "down"} size={12} />
                  </span>
                </button>
                {open === i && (
                  <div className="rs-acc-body rs-md">
                    <Markdown
                      text={s.text || "_Nothing under this heading._"}
                    />
                  </div>
                )}
              </div>
            ))}
          </div>
        ) : (
          <div className="card rs-md rs-pad">
            <SkillFile body={served(d)} />
          </div>
        )}
        <Activity d={d} />
      </div>
      <div className="rs-col">
        <LatestReview
          d={d}
          onReview={onReview}
          onReviewNow={onReviewNow}
          reviewing={reviewing}
        />
        <Versions d={d} onOpen={setVersion} />
      </div>
      {version !== null && (
        <VersionModal d={d} at={version} onClose={() => setVersion(null)} />
      )}
    </div>
  );
}

/** An empty part of a skill's page: what will show there, and what brings it. */
function Empty({
  icon,
  title,
  children,
  action,
}: {
  icon: string;
  title: string;
  children: React.ReactNode;
  action?: React.ReactNode;
}) {
  return (
    <div className="rs-blank">
      <span className="rs-blank-icon">
        <Icon name={icon} size={16} />
      </span>
      <strong>{title}</strong>
      <span className="muted">{children}</span>
      {action}
    </div>
  );
}

/** What counts as a session using a skill: loading it, for a repository's; being served it, for a compiled one. */
function howUsed(d: Pick<Detail, "origin">) {
  return d.origin !== "compiled"
    ? "A session counts once an agent loads this skill (Claude Code's Skill tool) in a session AmpUp Memory records through its hooks."
    : "A session counts once the memory serves this skill to an agent as advice, in a session AmpUp Memory records through its hooks.";
}

/** How the sessions that used it went: the totals, and the last 30 days, day by day. */
function Activity({ d }: { d: Detail }) {
  const g = d.graded;
  if (g.uses === 0)
    return (
      <section className="card rs-activity">
        <div className="rs-card-head">
          <h4>Activity</h4>
        </div>
        <Empty icon="clock" title="No sessions have used it yet">
          {howUsed(d)} Each one is graded by what became of its pull requests,
          else by what the person did next, and shows here day by day.
        </Empty>
      </section>
    );
  return (
    <ActivityCard
      kpis={[
        [g.uses, "Sessions"],
        [g.people, "People"],
        [g.succeeded, "Succeeded", "ok"],
        [g.failed, "Failed", "bad"],
        [g.unknown, "Not graded", "none"],
        [d.feedback.positive, "👍 votes"],
        [down(d.feedback), "👎 votes"],
      ]}
      days={d.uses?.daily ?? []}
      note={
        <>
          A session succeeded or failed by what became of its pull requests,
          else by what the person did next. Agents vote with{" "}
          <code>feedback_memory</code> on <code>skill:{d.name}</code>.
        </>
      }
    />
  );
}

/**
 * A card of how sessions went: its counts, then the last 30 days, day by day, each day's bar split by how its
 * sessions went. A skill's page draws it (its uses), and an advice note's (the sessions it was served in), inside a
 * `.memory` (these styles are its).
 */
export function ActivityCard({
  kpis,
  days,
  note,
}: {
  /** Each count, its label and its color, when it is one of the bar's. */
  kpis: [number, string, ("ok" | "bad" | "none")?][];
  days: Day[];
  note: React.ReactNode;
}) {
  const most = Math.max(
    1,
    ...days.map((x) => x.succeeded + x.failed + x.unknown),
  );
  const label = (micros: number) =>
    new Date(micros / 1000).toLocaleDateString(undefined, {
      month: "short",
      day: "numeric",
    });
  return (
    <section className="card rs-activity">
      <div className="rs-card-head">
        <h4>Activity</h4>
        <span className="muted">Last 30 days</span>
      </div>
      <div className="rs-kpis">
        {kpis.map(([n, text, dot]) => (
          <Kpi key={text} n={n} label={text} dot={dot} />
        ))}
      </div>
      {days.length > 0 && (
        <>
          <div
            className="rs-bars"
            role="img"
            aria-label="Sessions a day over the last 30 days"
          >
            {days.map((x) => {
              const total = x.succeeded + x.failed + x.unknown;
              return (
                <div
                  key={x.day}
                  className="rs-bar"
                  title={`${label(x.day)}: ${total} ${total === 1 ? "session" : "sessions"} · ${x.succeeded} succeeded · ${x.failed} failed · ${x.unknown} not graded`}
                >
                  <span
                    className="is-none"
                    style={{ height: `${(x.unknown / most) * 100}%` }}
                  />
                  <span
                    className="is-bad"
                    style={{ height: `${(x.failed / most) * 100}%` }}
                  />
                  <span
                    className="is-ok"
                    style={{ height: `${(x.succeeded / most) * 100}%` }}
                  />
                </div>
              );
            })}
          </div>
          <div className="rs-bar-axis muted">
            <span>{label(days[0]!.day)}</span>
            <span>{label(days[Math.floor(days.length / 2)]!.day)}</span>
            <span>Today</span>
          </div>
        </>
      )}
      <p className="muted rs-note">{note}</p>
    </section>
  );
}

function Kpi({
  n,
  label,
  dot,
}: {
  n: number;
  label: string;
  dot?: "ok" | "bad" | "none";
}) {
  return (
    <div className="rs-kpi">
      <strong>{n}</strong>
      <span className="muted">
        {dot && <i className={`rs-dot is-${dot}`} />}
        {label}
      </span>
    </div>
  );
}

/** The team imported a copy of this repository skill too: the repository's comes first. The same file, the copy can
 * go; a different one, an admin merges its text into the repository (a pull request) or keeps the repository's. */
function ImportedCopy({
  d,
  busy,
  onRetire,
  onMerge,
}: {
  d: Detail;
  busy: boolean;
  onRetire: () => void;
  onMerge: () => void;
}) {
  const c = d.imported_copy!;
  return (
    <section className="card rs-copy" role="status">
      <div>
        <strong>
          {c.same
            ? "The team also imported this skill, word for word"
            : "The team also imported a different version of this skill"}
        </strong>
        <p className="muted rs-small">
          This repository&apos;s file comes first: the copy is hidden from your list and isn&apos;t counted for sessions in
          this repository. Agents still load the copy everywhere else, since this file is only on disk in a checkout of
          the repository.{" "}
          {c.same
            ? "The copy is the same file, so retiring it loses nothing but its reach outside this repository."
            : "Merge its text into the repository with a pull request, or keep the repository's and retire the copy."}{" "}
          <a href={`#/repo-skills/${encodeURIComponent(c.key)}`}>See the imported copy</a>
        </p>
        {d.may_review && (
          <p className="muted rs-small">
            {`Used ${c.uses_outside ?? 0} ${(c.uses_outside ?? 0) === 1 ? "time" : "times"} outside this repository`}
            {c.people_outside ? ` by ${c.people_outside} ${c.people_outside === 1 ? "person" : "people"}` : ""}
            . Retiring it is for good: it goes from everyone&apos;s agents outside this repository, and its votes move here.
          </p>
        )}
      </div>
      {d.may_review && (
        <div className="rs-copy-actions">
          {!c.same && (
            <button type="button" className="btn btn-primary" disabled={busy} onClick={onMerge}>
              <Icon name="branch" size={13} /> Merge into the repository
            </button>
          )}
          <button type="button" className="btn" disabled={busy} onClick={onRetire}>
            {c.same ? "Retire the copy" : "Keep the repository's"}
          </button>
        </div>
      )}
    </section>
  );
}

/** Its newest review: what it found, and the way into its changes. */
function LatestReview({
  d,
  onReview,
  onReviewNow,
  reviewing,
}: {
  d: Detail;
  onReview: () => void;
  /** An admin asks for a review now. */
  onReviewNow?: () => void;
  reviewing?: boolean;
}) {
  const p = d.proposal;
  if (!p)
    return (
      <section className="card rs-side">
        <div className="rs-card-head">
          <h4>Latest review</h4>
        </div>
        <Empty
          icon="compare"
          title="Not reviewed yet"
          action={
            d.may_review && onReviewNow && d.graded.uses > 0 ? (
              <button
                type="button"
                className="btn"
                disabled={reviewing}
                onClick={onReviewNow}
              >
                <Icon name="refresh" size={13} />{" "}
                {reviewing ? "Reviewing…" : "Review now"}
              </button>
            ) : null
          }
        >
          {d.graded.uses === 0
            ? "A review reads how the sessions that used it went, so it waits for the first ones."
            : "It is reviewed on its own after 3 new sessions, a failed one or a 👎 vote, and proposes a revision when the evidence calls for one."}
        </Empty>
      </section>
    );
  const n = p.changes?.length ?? 0;
  return (
    <section className="card rs-side">
      <div className="rs-card-head">
        <h4>Latest review</h4>
        {p.stale ? (
          <span className="rs-badge">Changed since review</span>
        ) : p.verdict === "revise" ? (
          <span className={`rs-badge ${isLive(p) ? "is-keep" : "is-attention"}`}>
            {isLive(p) ? "Approved" : needsAttention(p) ? "Revision proposed" : "Revised"}
          </span>
        ) : (
          <span className="rs-badge is-keep">Stands as it is</span>
        )}
      </div>
      <div className="muted rs-small">
        {ago(p.proposed_at)} · {p.evidence?.reviewed ?? 0}{" "}
        {(p.evidence?.reviewed ?? 0) === 1 ? "session" : "sessions"}
      </div>
      {p.verdict === "revise" && n > 0 && (
        <strong className="rs-side-title">
          {isLive(p) ? "Made" : "Proposes"} {n} {n === 1 ? "change" : "changes"} to{" "}
          {d.origin !== "compiled" ? "SKILL.md" : "the skill"}
        </strong>
      )}
      <p className="rs-side-text">{p.summary}</p>
      <div className="rs-side-actions">
        {p.verdict === "revise" && p.skill_md && (
          <button type="button" className={isLive(p) ? "btn" : "btn btn-primary"} onClick={onReview}>
            {isLive(p) ? "See changes" : "Review changes"}
          </button>
        )}
        <PrChip pr={p.pr} approved={p.approved} />
      </div>
    </section>
  );
}

/** Its versions, newest first: what each changed, opened in [`VersionModal`]. */
function Versions({ d, onOpen }: { d: Detail; onOpen: (i: number) => void }) {
  const vs = versionsOf(d);
  if (!vs.length) return null;
  return (
    <section className="card rs-side">
      <div className="rs-card-head">
        <h4>Versions &amp; history</h4>
        <span className="muted">{vs.length}</span>
      </div>
      <ol className="rs-versions">
        {vs.map((v, i) => (
          <li key={v.episode_id}>
            <button
              type="button"
              className="rs-version"
              onClick={() => onOpen(i)}
            >
              <i className={`rs-vdot ${v.live ? "is-live" : ""}`} />
              <span>
                <span className="rs-version-what">
                  {v.episode_id === APPROVED
                    ? "Revision approved"
                    : i === vs.length - 1
                    ? d.origin === "repo"
                      ? `Read from ${forgeOf(d.repo)}`
                      : d.origin === "imported"
                        ? "Imported"
                        : "Compiled"
                    : d.origin === "repo"
                      ? `Changed on ${forgeOf(d.repo)}`
                      : d.origin === "imported"
                        ? "Imported again"
                        : "Compiled again"}{" "}
                  {v.episode_id !== APPROVED && <code>{short(v.episode_id)}</code>}
                  {v.live && <span className="rs-badge is-keep">Live</span>}
                </span>
                <span className="muted rs-small">{when(v.at)}</span>
              </span>
            </button>
          </li>
        ))}
      </ol>
      {vs.length === 1 && (
        <p className="muted rs-small rs-note">
          {d.origin === "repo"
            ? "Each change to the file on the repository's default branch shows here as a new version, with what it changed."
            : d.origin === "imported"
              ? "Each time it is imported again with changes (an upload, or skills push), the new version shows here with what it changed."
              : "Each time the memory compiles it again, the new version shows here with what it changed."}
        </p>
      )}
    </section>
  );
}

const short = (id: string) => id.replace(/[^a-z0-9]/gi, "").slice(-7);

/** One version: what it changed from the one before it, or how it differs from the live one. */
function VersionModal({
  d,
  at,
  onClose,
}: {
  d: Detail;
  at: number;
  onClose: () => void;
}) {
  const vs = versionsOf(d);
  const v = vs[at]!;
  const before = vs[at + 1];
  const live = vs.find((x) => x.live) ?? vs[0]!;
  const [against, setAgainst] = useState<"previous" | "live">(
    before ? "previous" : "live",
  );
  const from = against === "previous" ? (before?.body ?? "") : live.body;
  const { added, removed } = counted(before?.body ?? "", v.body);
  return (
    <Modal
      title={
        at === vs.length - 1
          ? d.origin === "repo"
            ? `Read from ${forgeOf(d.repo)}`
            : d.origin === "imported"
              ? "Imported"
              : "Compiled"
          : "Changed SKILL.md"
      }
      sub={
        <>
          {v.episode_id === APPROVED ? "Revision approved" : <code>{short(v.episode_id)}</code>} · {when(v.at)}
          {before && (
            <>
              {" "}
              · <span className="rs-plus">+{added}</span>{" "}
              <span className="rs-minus">−{removed}</span>
            </>
          )}
          {v.live && <span className="rs-badge is-keep">Live</span>}
        </>
      }
      onClose={onClose}
      footer={
        <span className="muted rs-small">
          {d.origin === "repo"
            ? "Agents load what's on the repository's default branch: to go back to a version, change the file there."
            : d.origin === "imported"
              ? "Every version is kept: agents load the live one. To go back to a version, import its text again."
              : "Every version is kept: the live one is what agents are served."}
        </span>
      }
    >
      {!v.live && (
        <div className="rs-tabs">
          {before && (
            <button
              type="button"
              className={`rs-tab ${against === "previous" ? "is-on" : ""}`}
              onClick={() => setAgainst("previous")}
            >
              What it changed
            </button>
          )}
          <button
            type="button"
            className={`rs-tab ${against === "live" ? "is-on" : ""}`}
            onClick={() => setAgainst("live")}
          >
            Against the live version
          </button>
        </div>
      )}
      {before || !v.live ? (
        <Diff before={from} after={v.body} />
      ) : (
        <div className="rs-md">
          <SkillFile body={v.body} />
        </div>
      )}
    </Modal>
  );
}

/** Whose conversation a session is, and its day: "Ada's conversation on 30 December". */
const conversation = (u: Use) =>
  `${u.mine || !u.person ? "Your" : `${personLabel(u.person)}'s`} conversation on ${new Date(u.at / 1000).toLocaleDateString(undefined, { day: "numeric", month: "long" })}`;

/** The sessions a change came from that the reader may read, opened from a small "Source": each opens its trace. */
function Source({
  d,
  ids,
  onTrace,
}: {
  d: Detail;
  ids?: string[];
  onTrace: (id: string) => void;
}) {
  const from = yoursToRead(d).filter((u) => ids?.includes(u.id));
  if (!from.length) return null;
  const said = from.map(conversation);
  return (
    <details className="rs-source rs-small">
      <summary>Source</summary>
      <ul>
        {from.map((u, i) => (
          <li key={u.id}>
            <button type="button" className="link" onClick={() => onTrace(u.id)}>
              {said[i]}
              {/* Two of one person's on one day are told apart by their time. */}
              {said.filter((s) => s === said[i]).length > 1 &&
                `, ${new Date(u.at / 1000).toLocaleTimeString(undefined, { hour: "numeric", minute: "2-digit" })}`}
            </button>
          </li>
        ))}
      </ul>
    </details>
  );
}

/** The revision its newest review proposes: why, each change, the diff, and the way to a pull request. */
function ReviewModal({
  d,
  onClose,
  approve,
  edit,
  reject,
  opening,
  error,
  onTrace,
}: {
  d: Detail;
  /** `unsaved`: an edit of it would be lost. */
  onClose: (unsaved: boolean) => void;
  approve: () => void;
  /** Saves the SKILL.md it proposes as edited; true once it is saved. */
  edit: (text: string) => Promise<boolean>;
  reject: () => void;
  opening: boolean;
  /** Why what was asked of it last didn't happen. */
  error: string | null;
  onTrace: (id: string) => void;
}) {
  const p = d.proposal!;
  const live = isLive(p) && !p.stale;
  // Someone may still decide on it: approve it, edit it, or reject it.
  const open = d.may_approve === true && d.origin !== "compiled" && !p.stale && !live && p.pr?.state !== "merged";
  // What it is compared with: what agents are served while it waits, and once it is live, what was imported.
  const current = live ? d.body : (p.accepted?.skill_md ?? d.body);
  const [editing, setEditing] = useState<string | null>(null);
  const revised = p.skill_md ?? "";
  // Once it is approved, the skill as it is now comes first.
  const [picked, setTab] = useState<"diff" | "proposed" | "current" | null>(null);
  const tab = picked ?? (live ? "proposed" : "diff");
  const [copied, setCopied] = useState(false);
  const { added, removed } = counted(current, revised);
  const prs = transport().capabilities.skillPrs === true;
  const holds =
    p.pr?.state === "open" && p.pr.holds?.proposed_at === p.proposed_at;
  const waiting = awaitingPr(p);
  // Approved, and not written to the open pull request: someone else's commits are in the way.
  const leftOut = p.approved && !holds && !waiting && p.pr?.state === "open" ? p.pr.reason : undefined;
  const canPr = d.may_review && d.origin === "repo" && !p.stale && !holds && !leftOut && prs;
  const canOpen = canPr && !waiting && p.pr?.state !== "open";
  return (
    <Modal
      title={
        <>
          <span className="rs-kicker">Skill revision</span>
          {d.name}
          {live && <> <span className="rs-badge is-keep">Approved</span></>}
        </>
      }
      sub={p.proposed_at ? `Proposed ${when(p.proposed_at)}` : undefined}
      onClose={() => onClose(editing !== null && editing !== revised)}
      actions={
        <a className="btn" href={`#/repo-skills/${encodeURIComponent(d.key)}`} target="_blank" rel="noreferrer">
          View skill <Icon name="external" size={13} />
        </a>
      }
      footer={
        <>
          <span className={`${leftOut ? "rs-error" : "muted"} rs-small rs-grow`} role={leftOut ? "alert" : undefined}>
            {leftOut ? (
              leftOut
            ) : d.origin === "repo" ? (
              prs ? (
                <>
                  {canOpen ? "Opens" : "Nothing changes without"} a{" "}
                  {forgeOf(d.repo) === "GitLab" ? "merge" : "pull"} request in {repoName(d.repo)}.
                </>
              ) : (
                <>
                  Nothing is written to {repoName(d.repo)}: copy it into{" "}
                  <code>{d.path}</code> and open a pull request, or leave it.
                </>
              )
            ) : d.origin === "imported" ? (
              live
                ? "Live: agents use this version."
                : p.stale
                  ? "The skill changed since. The next review starts from the new version."
                  : "Not live until it's approved."
            ) : (
              <>
                The compiled skill stays as its compile wrote it: what it
                proposes points at what its sources should say.
              </>
            )}
          </span>
          {open && p.pr?.state !== "open" && !waiting && (
            <button type="button" className="btn" disabled={opening || editing !== null} onClick={reject}>
              Reject
            </button>
          )}
          {open && d.origin === "imported" && (
            <button type="button" className="btn btn-primary" disabled={opening || editing !== null} onClick={() => (setTab(null), approve())}>
              <Icon name="check" size={13} /> {opening ? "Saving…" : "Approve"}
            </button>
          )}
          {/* Its pull request already holds this revision, or can't take it: nothing to update, only to see. */}
          {(holds || leftOut) && p.pr?.url && (
            <a
              className="btn btn-primary"
              href={p.pr.url}
              target="_blank"
              rel="noreferrer"
            >
              <Icon name="branch" size={13} /> View pull request
            </a>
          )}
          {canPr && (
            <button
              type="button"
              className="btn btn-primary"
              disabled={opening || waiting || editing !== null}
              onClick={approve}
              title={
                p.pr?.state === "closed"
                  ? "Its pull request was closed without merging: the reviewers rejected it. Open it again anyway?"
                  : `Approve this revision: a ${forgeOf(d.repo) === "GitLab" ? "merge" : "pull"} request changing this SKILL.md is opened on ${forgeOf(d.repo)}`
              }
            >
              <Icon name="branch" size={13} />{" "}
              {opening
                ? "Approving…"
                : waiting
                  ? p.pr?.state === "open"
                    ? "Updating the pull request…"
                    : "Opening a pull request…"
                  : p.pr?.state === "open"
                    ? "Update pull request"
                    : p.pr?.state === "closed"
                      ? "Open again anyway"
                      : "Open pull request"}
            </button>
          )}
        </>
      }
    >
      <p className="rs-review-summary">{p.summary}</p>
      {p.changes && p.changes.length > 0 && (
        <ol className="rs-numbered">
          {p.changes.map((c, i) => (
            <li key={i}>
              <details>
                <summary>
                  <span className="rs-num">{i + 1}</span>
                  <strong className="rs-change">{c.title ?? c.what}</strong>
                  <Icon name="chevron" size={14} />
                </summary>
                <div className="rs-change-body">
                  {c.title && c.what && <div>{c.what}</div>}
                  {c.why && (
                    <div className="muted">
                      <strong>Why:</strong> {c.why}
                    </div>
                  )}
                  <Source d={d} ids={c.sessions} onTrace={onTrace} />
                </div>
              </details>
            </li>
          ))}
        </ol>
      )}
      {error && <p className="rs-error">{error}</p>}
      <div className="rs-tabs">
        {(["diff", "proposed", "current"] as const).map((t) => (
          <button
            key={t}
            type="button"
            className={`rs-tab ${tab === t ? "is-on" : ""}`}
            disabled={editing !== null}
            onClick={() => setTab(t)}
          >
            {t === "diff" ? (
              <>
                Changes <span className="rs-plus">+{added}</span>{" "}
                <span className="rs-minus">−{removed}</span>
              </>
            ) : t === "proposed" ? (
              live ? "Live now" : "Proposed"
            ) : (
              live ? "As imported" : "Current"
            )}
          </button>
        ))}
        <span className="rs-grow" />
        <PrChip pr={p.pr} approved={p.approved} />
        {editing === null ? (
          <>
            <button
              type="button"
              className="btn rs-tab-btn"
              onClick={() =>
                navigator.clipboard.writeText(tab === "current" ? current : revised).then(() => {
                  setCopied(true);
                  setTimeout(() => setCopied(false), 1500);
                })
              }
            >
              <Icon name={copied ? "check" : "copy"} size={13} /> {copied ? "Copied" : "Copy"}
            </button>
            {open && !waiting && (
              <button type="button" className="btn rs-tab-btn" disabled={opening} onClick={() => setEditing(revised)}>
                <Icon name="edit" size={13} /> Edit
              </button>
            )}
          </>
        ) : (
          <>
            <button type="button" className="btn rs-tab-btn" disabled={opening} onClick={() => setEditing(null)}>
              Cancel
            </button>
            <button
              type="button"
              className="btn btn-primary rs-tab-btn"
              disabled={opening || !editing.trim() || editing === revised}
              onClick={() => void edit(editing).then((ok) => ok && setEditing(null))}
            >
              {opening ? "Saving…" : "Save"}
            </button>
          </>
        )}
      </div>
      {editing !== null ? (
        <textarea
          className="rs-edit"
          aria-label="The proposed SKILL.md"
          rows={18}
          spellCheck={false}
          autoFocus
          value={editing}
          onChange={(e) => setEditing(e.target.value)}
        />
      ) : tab === "diff" ? (
        <Diff before={current} after={revised} />
      ) : (
        <div className="rs-md">
          <SkillFile body={tab === "proposed" ? revised : current} />
        </div>
      )}
    </Modal>
  );
}

/**
 * A skill's revision as Review opens it, over Review itself: read, then the review modal the skill's page opens, decided
 * the same way. `onClose` says whether anything was decided, so the list behind it is read again.
 */
export function SkillRevisionModal({
  sel,
  skill,
  onClose,
  onTrace,
}: {
  sel: Selection;
  skill: string;
  onClose: (decided: boolean) => void;
  onTrace: (id: string) => void;
}) {
  const [d, setD] = useState<Detail | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [ask, askDialog] = useConfirm();
  // The revision as first read: a decision answers with it changed.
  const first = useRef<Detail["proposal"] | undefined>(undefined);
  useEffect(() => {
    let live = true;
    call<Detail>(sel, "skills", { op: "get", skill }).then(
      (v) => {
        if (!live) return;
        first.current = v.proposal;
        setD(v);
      },
      (e: Error) => live && setError(e.message),
    );
    return () => {
      live = false;
    };
  }, [sel.org, sel.team, sel.branch, skill]);
  const decided = () => !!d && first.current !== undefined && d.proposal !== first.current;
  const { approve, decide, reject, opening } = useRevisionDecisions({
    sel,
    skill,
    d,
    setD,
    setError,
    ask,
    onRejected: () => onClose(true),
  });
  const close = async (unsaved: boolean) => {
    if (askDialog) return;
    if (
      !unsaved ||
      (await ask({
        title: "Discard your edit?",
        body: "What you changed isn't saved.",
        action: "Discard",
        danger: true,
      }))
    )
      onClose(decided());
  };
  return (
    <>
      {d?.proposal?.skill_md ? (
        <ReviewModal
          d={d}
          onClose={(unsaved) => void close(unsaved)}
          approve={approve}
          edit={(text) => decide({ op: "edit", text })}
          reject={() => void reject()}
          opening={opening}
          error={error}
          onTrace={onTrace}
        />
      ) : (
        <Modal title={<><span className="rs-kicker">Skill revision</span>{d?.name ?? "Reading…"}</>} onClose={() => onClose(false)}>
          {error ? (
            <p className="rs-error">{error}</p>
          ) : d ? (
            <p className="muted">This skill has no revision waiting any more.</p>
          ) : (
            <p className="muted">Reading the revision…</p>
          )}
        </Modal>
      )}
      {askDialog}
    </>
  );
}

function Files({
  d,
  onReview,
  onReviewNow,
  reviewing,
}: {
  d: Detail;
  onReview: () => void;
  onReviewNow: () => void;
  reviewing: boolean;
}) {
  const [version, setVersion] = useState<number | null>(null);
  return (
    <div className="rs-grid">
      <div className="card rs-files">
        <div className="rs-tree">
          <div className="muted rs-small">1 file</div>
          <div className="rs-tree-item is-on">
            <Icon name="doc" size={13} /> SKILL.md
          </div>
        </div>
        <div className="rs-viewer">
          <div className="rs-viewer-head">
            <Icon name="doc" size={13} />{" "}
            <code>
              {d.origin === "repo"
                ? (d.path ?? "SKILL.md")
                : d.origin === "imported"
                  ? `${d.name}/SKILL.md`
                  : `skill:${d.name}`}
            </code>
            <span className="muted rs-small">
              {(new Blob([served(d)]).size / 1024).toFixed(1)} KB
            </span>
          </div>
          <div className="rs-md rs-file">
            <SkillFile body={served(d)} />
          </div>
        </div>
      </div>
      <div className="rs-col">
        <LatestReview
          d={d}
          onReview={onReview}
          onReviewNow={onReviewNow}
          reviewing={reviewing}
        />
        <Versions d={d} onOpen={setVersion} />
      </div>
      {version !== null && (
        <VersionModal d={d} at={version} onClose={() => setVersion(null)} />
      )}
    </div>
  );
}

/** The sessions that used it, newest first. */
/** The sessions that used the skill the reader may read (their own; an admin, everyone's): memstore names the rest
 * by none of their words, and they're left out. */
const yoursToRead = (d: Pick<Detail, "uses">) =>
  (d.uses?.sessions ?? []).filter((u) => u.task != null);

/** The sessions that used the skill the reader may read, each opening its trace (`onTrace`). */
function Sessions({ d, onTrace }: { d: Detail; onTrace: (id: string) => void }) {
  const rows = yoursToRead(d);
  if (!rows.length && (d.uses?.sessions.length ?? 0) > 0)
    return (
      <div className="card rs-pad">
        <Empty icon="clock" title="None of your sessions used it yet">
          Others' sessions used it; you see your own here, and an admin sees
          everyone's.
        </Empty>
      </div>
    );
  if (!rows.length)
    return (
      <div className="card rs-pad">
        <Empty icon="clock" title="No sessions have used it yet">
          {howUsed(d)} Each one shows here: who ran it, what it was for, and how
          it went.
        </Empty>
      </div>
    );
  // The reader, as their own rows name them: marked "(you)".
  const me = rows.find((u) => u.mine)?.person ?? "";
  return (
    <div className="lv-served">
      <SessionTable
        rows={rows.map((u) => ({
          id: u.id,
          question: u.task ?? "",
          user: u.person,
          at: u.at,
          chip:
            u.outcome === "unknown" ? undefined : (
              <WentChip went={u.outcome === "succeeded"} />
            ),
          gradedBy: u.graded_by ?? null,
        }))}
        me={me}
        chip="Outcome"
        onTrace={onTrace}
      />
    </div>
  );
}


/**
 * Deciding on a skill's revision: approve it (a pull request for a repository's, live for an imported one), save an
 * edit of its text, or reject all of it, each answered into `setD`. The skill's page and Review's modal both decide
 * through it. `ask` confirms a rejection; `onRejected` follows one.
 */
function useRevisionDecisions({
  sel,
  skill,
  d,
  setD,
  setError,
  ask,
  onRejected,
}: {
  sel: Selection;
  skill: string;
  d: Detail | null;
  setD: React.Dispatch<React.SetStateAction<Detail | null>>;
  setError: (e: string | null) => void;
  ask: ReturnType<typeof useConfirm>[0];
  onRejected: () => void;
}) {
  const [opening, setOpening] = useState(false);
  // Approving asks the host's connector to open (or update) the pull request; it says on the proposal once it has.
  const approve = () => {
    setOpening(true);
    setError(null);
    call<{ proposal: Proposal }>(sel, "skills", { op: "approve", at: d?.proposal?.proposed_at, skill })
      .then((r) => {
        setD((was) => (was ? { ...was, proposal: r.proposal } : was));
        // An imported skill's is live: there is no pull request to wait for.
        if (isLive(r.proposal)) return;
        // The connector opens it in a few seconds, and memstore's reads show it a minute or two later: read again
        // every 3 s until the proposal says it has (3 minutes at most), so the button's "Opening a pull request…" or
        // "Updating the pull request…" turns into what came of it without a reload.
        const approvedAt = r.proposal.approved?.at ?? 0;
        // Answered with it already: reading again now would show it opening until memstore's reads have it.
        if ((r.proposal.pr?.at ?? -1) >= approvedAt) return;
        let tries = 0;
        const poll = () =>
          call<Detail>(sel, "skills", { op: "get", skill })
            .then((v) => {
              setD(v);
              const pr = v.proposal?.pr;
              if (!(pr && (pr.at ?? 0) >= approvedAt) && ++tries < 60)
                setTimeout(poll, 3000);
            })
            .catch(() => {
              if (++tries < 60) setTimeout(poll, 3000);
            });
        setTimeout(poll, 3000);
      })
      .catch((e: Error) => setError(e.message))
      .finally(() => setOpening(false));
  };
  // The revision's text edited, or all of it rejected.
  const decide = (args: { op: "edit"; text: string } | { op: "reject" }) => {
    setOpening(true);
    setError(null);
    return call<{ proposal: Proposal }>(sel, "skills", { ...args, at: d?.proposal?.proposed_at, skill })
      .then((r) => {
        setD((was) => (was ? { ...was, proposal: r.proposal } : was));
        return true;
      })
      .catch((e: Error) => {
        setError(e.message);
        return false;
      })
      .finally(() => setOpening(false));
  };
  const reject = async () => {
    if (
      await ask({
        title: "Reject this revision?",
        body: "All its suggested changes are thrown away, and the skill stays as it is. A later review may suggest them again.",
        action: "Reject",
        danger: true,
      })
    )
      void decide({ op: "reject" }).then((ok) => ok && onRejected());
  };
  return { approve, decide, reject, opening };
}

function SkillPage({
  sel,
  skill,
  me,
  onBack,
  onClose,
  onTrace,
  onDeleted,
}: {
  sel: Selection;
  skill: string;
  /** Who reads the memory, as a skill's readers name them. */
  me?: string;
  /** Deleted: the list read again, the skill closed. */
  onDeleted: () => void;
  /** Narrow, back to the list. */
  onBack: () => void;
  /** Closes the skill, back to the list alone. */
  onClose: () => void;
  /** Opens a session's trace. */
  onTrace: (id: string) => void;
}) {
  const [d, setD] = useState<Detail | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [reviewing, setReviewing] = useState(false);
  const [tab, setTab] = useState<"overview" | "files" | "sessions">("overview");
  const [showReview, setShowReview] = useState(false);
  const load = () =>
    call<Detail>(sel, "skills", { op: "get", skill })
      .then((v) => {
        setD(v);
        setError(null);
      })
      .catch((e: Error) => setError(e.message));
  useEffect(() => {
    setD(null);
    load();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [sel.org, sel.team, sel.branch, skill]);

  const [ask, askDialog] = useConfirm();
  const { approve, decide, reject, opening } = useRevisionDecisions({
    sel,
    skill,
    d,
    setD,
    setError,
    ask,
    onRejected: () => setShowReview(false),
  });
  const closeReview = async (unsaved: boolean) => {
    // Escape answers the question over it first.
    if (askDialog) return;
    if (
      !unsaved ||
      (await ask({
        title: "Discard your edit?",
        body: "What you changed isn't saved.",
        action: "Discard",
        danger: true,
      }))
    )
      setShowReview(false);
  };
  // An imported copy of this repository skill, taken care of: retired (this one stays, with its votes), or its text
  // proposed into the repository as a revision, shown at once to open as a pull request.
  const [copyBusy, setCopyBusy] = useState(false);
  const copyOp = (op: "retire_copy" | "merge_copy") => {
    setCopyBusy(true);
    setError(null);
    call<{ proposal?: Proposal }>(sel, "skills", { op, skill })
      .then((r) => {
        if (op === "merge_copy" && r.proposal) {
          setD((was) => (was ? { ...was, proposal: r.proposal! } : was));
          setShowReview(true);
        }
        return call<Detail>(sel, "skills", { op: "get", skill }).then((v) =>
          setD((was) =>
            op === "merge_copy" && r.proposal ? { ...v, proposal: r.proposal! } : v,
          ),
        );
      })
      .catch((e: Error) => setError(e.message))
      .finally(() => setCopyBusy(false));
  };
  // Who reads it changed (imported again for other readers, with the same text): every version of it, from then on.
  const [sharing, setSharing] = useState(false);
  const reshare = async (share: string) => {
    if (!d || share === d.share) return;
    const others = Math.max(d.graded.people - 1, 0);
    if (
      share === "org" &&
      !(await ask({
        title: `Share ${d.title ?? d.name} with everyone?`,
        body: "Every person in this memory will see it, and their agents load it from their next session. You can make it private again later.",
        action: "Share with everyone",
      }))
    )
      return;
    if (
      share === "me" &&
      !(await ask({
        title: `Make ${d.title ?? d.name} private?`,
        body: `Only the person who imported it will use it. It is removed from everyone else's agents at their next session.${
          others ? ` ${others} other ${others === 1 ? "person has" : "people have"} used it.` : ""
        }`,
        action: "Make private",
      }))
    )
      return;
    setSharing(true);
    setError(null);
    reshareSkill(sel, skill, share)
      .then(() => call<Detail>(sel, "skills", { op: "get", skill }).then(setD))
      .catch((e: Error) => setError(e.message))
      .finally(() => setSharing(false));
  };
  const [deleting, setDeleting] = useState(false);
  const [more, setMore] = useState(false);
  const moreRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!more) return;
    const away = (e: Event) => {
      if (!(e.target instanceof Node && moreRef.current?.contains(e.target))) setMore(false);
    };
    const esc = (e: KeyboardEvent) => e.key === "Escape" && setMore(false);
    document.addEventListener("mousedown", away);
    document.addEventListener("keydown", esc);
    return () => {
      document.removeEventListener("mousedown", away);
      document.removeEventListener("keydown", esc);
    };
  }, [more]);
  const remove = async () => {
    if (
      !d ||
      !(await ask({
        title: `Delete ${d.title ?? d.name}?`,
        body: "Every version of it is gone, for everyone who reads it. This can't be undone.",
        action: "Delete",
        danger: true,
      }))
    )
      return;
    setDeleting(true);
    setError(null);
    call(sel, "skills", { op: "delete", skill })
      .then(onDeleted)
      .catch((e: Error) => setError(e.message))
      .finally(() => setDeleting(false));
  };
  // A review the server gave up answering (504) goes on there: the skill is read again until its result is kept.
  const [late, setLate] = useState<{ before?: number; until: number } | null>(null);
  usePoll(!!late, 5000, async () => {
    if (!late) return;
    const v = Date.now() < late.until ? await call<Detail>(sel, "skills", { op: "get", skill }) : null;
    if (v && (v.proposal?.passed_at ?? undefined) === late.before) return;
    if (v) setD(v);
    else setError("The review hasn't finished yet. Open this skill again in a few minutes to see it.");
    setLate(null);
    setReviewing(false);
  });
  const review = () => {
    const before = d?.proposal?.passed_at ?? undefined;
    setReviewing(true);
    setError(null);
    // The review answers with what it proposed: shown at once (a read right after it may be served the memory a
    // moment before the proposal was written).
    call<{ proposal: Proposal }>(sel, "skills", { op: "review", skill })
      .then((r) =>
        setD((was) =>
          was ? { ...was, proposal: { ...r.proposal, stale: false } } : was,
        ),
      )
      .then(() => setReviewing(false))
      .catch((e: Error) => {
        if (e instanceof ApiError && e.status === 504) {
          setLate({ before, until: Date.now() + REVIEW_WAIT_MS });
          return;
        }
        setError(e.message);
        setReviewing(false);
      });
  };

  if (!d)
    return (
      <div className="rs-page">
        <SidePanelBar className="rs-detail-bar" what="skills" onBack={onBack} onClose={onClose} />
        {error ? (
          <p className="rs-error">{error}</p>
        ) : (
          <p className="muted">Reading…</p>
        )}
      </div>
    );
  const p = d.proposal;
  const sessions = d.uses ? yoursToRead(d).length : d.graded.uses;
  return (
    <div className="rs-page">
      <BackLink what="skills" onBack={onBack} />
      <SidePanelHead className="rs-head" onClose={onClose}>
        <div className="rs-head-main">
          <h2>{d.title ?? d.name}</h2>
          <div className="rs-where">
            <span className="rs-chip">
              <SourceMark origin={d.origin} repo={d.repo} size={12} />
              {d.origin === "repo" ? `From ${forgeOf(d.repo)}` : d.origin === "imported" ? IMPORTED : COMPILED}
            </span>
            {d.origin === "repo" ? (
              <code>
                {repoName(d.repo)} · {d.path}
              </code>
            ) : (
              <code>skill:{d.name}</code>
            )}
            {d.at ? (
              <span className="muted">
                ·{" "}
                {d.origin === "repo"
                  ? "read from the default branch"
                  : d.origin === "imported"
                    ? "imported"
                    : "compiled"}{" "}
                {ago(d.at)}
              </span>
            ) : null}
          </div>
          {d.description && <p className="rs-desc">{d.description}</p>}
          {d.origin === "imported" && d.readers && (
            <div className="rs-readers">
              <Icon name={audience(d.readers, me, sel).open ? "user" : "lock"} size={12} />
              <span>Read by {audience(d.readers, me, sel).label.replace(/^Only you$/, "only you")}</span>
            </div>
          )}
        </div>
        {d.may_review && (d.graded.uses > 0 || p) && !isDecided(d) && (
          <button
            type="button"
            className="btn btn-primary"
            disabled={reviewing}
            onClick={review}
          >
            <Icon name="refresh" size={13} />{" "}
            {reviewing ? "Reviewing…" : p ? "Review again" : "Review now"}
          </button>
        )}
        {(d.may_share || d.may_delete) && (
          <div className="pg-menu-root rs-more" ref={moreRef}>
            <button
              type="button"
              className="btn"
              aria-haspopup="menu"
              aria-expanded={more}
              aria-label="More actions"
              disabled={sharing || deleting}
              onClick={() => setMore((o) => !o)}
            >
              <Icon name="more" size={20} />
            </button>
            {more && (
              <div className="pg-menu" role="menu">
                {d.may_share && (
                  <>
                    <div className="pg-menu-label">Who reads it</div>
                    {([
                      ["me", d.share === "me" ? "Only you" : "Only the person who imported it"],
                      ...(d.share?.startsWith("group:") ? [[d.share, audience(d.readers ?? [], me, sel).label]] : []),
                      ["org", "Everyone in this memory"],
                    ] as [string, string][]).map(([v, label]) => (
                      <button
                        key={v}
                        type="button"
                        role="menuitemradio"
                        aria-checked={d.share === v}
                        className="pg-menu-item"
                        onClick={() => {
                          setMore(false);
                          reshare(v);
                        }}
                      >
                        <span>
                          {label}
                          {v === "org" && <span className="pg-menu-sub">Every person's agents load it</span>}
                        </span>
                        {d.share === v && <Icon name="check" size={13} />}
                      </button>
                    ))}
                  </>
                )}
                {d.may_share && d.may_delete && <div className="pg-menu-sep" />}
                {d.may_delete && (
                  <button
                    type="button"
                    role="menuitem"
                    className="pg-menu-item rs-more-del"
                    onClick={() => {
                      setMore(false);
                      remove();
                    }}
                  >
                    Delete
                  </button>
                )}
              </div>
            )}
          </div>
        )}
      </SidePanelHead>
      {reviewing && (
        <p className="muted rs-note">
          The learning model is reading the skill against how its sessions went.
          This can take a few minutes.
        </p>
      )}
      {error && <p className="rs-error">{error}</p>}
      {d.imported_copy && (
        <ImportedCopy
          d={d}
          busy={copyBusy}
          onRetire={() => copyOp("retire_copy")}
          onMerge={() => copyOp("merge_copy")}
        />
      )}
      <div className="rs-tabs rs-page-tabs" role="tablist">
        {(
          [
            ["overview", "Overview", null],
            ["files", "Files", needsAttention(p) ? "dot" : null],
            ["sessions", "Sessions", sessions],
          ] as const
        ).map(([id, label, extra]) => (
          <button
            key={id}
            type="button"
            role="tab"
            aria-selected={tab === id}
            className={`rs-tab ${tab === id ? "is-on" : ""}`}
            onClick={() => setTab(id)}
          >
            {label}
            {extra === "dot" ? (
              <i className="rs-tab-dot" aria-label="A revision is proposed" />
            ) : extra !== null ? (
              <span className="muted rs-tab-n">{extra}</span>
            ) : null}
          </button>
        ))}
      </div>
      {tab === "overview" && (
        <Overview
          d={d}
          onReview={() => setShowReview(true)}
          onReviewNow={review}
          reviewing={reviewing}
        />
      )}
      {tab === "files" && (
        <Files
          d={d}
          onReview={() => setShowReview(true)}
          onReviewNow={review}
          reviewing={reviewing}
        />
      )}
      {tab === "sessions" && <Sessions d={d} onTrace={onTrace} />}
      {showReview && p?.skill_md && (
        <ReviewModal
          d={d}
          onClose={(unsaved) => void closeReview(unsaved)}
          approve={approve}
          edit={(text) => decide({ op: "edit", text })}
          reject={() => void reject()}
          opening={opening}
          error={error}
          onTrace={onTrace}
        />
      )}
      {/* After the review, which it may ask about: the later of two dialogs is on top. */}
      {askDialog}
    </div>
  );
}

/** The page: every skill (a connected repository's and the compiled ones), or one of them. */
export function RepoSkills({
  sel,
  skill,
  onOpen,
  proposed = false,
}: {
  sel: Selection;
  skill?: string;
  onOpen: (f: Focus) => void;
  /** Needs attention: the skills whose newest review proposes a change nobody has acted on. */
  proposed?: boolean;
}) {
  const [list, setList] = useState<Row[] | null>(null);
  // The type filter: a repository's (GitHub), extracted by the memory, or imported; none, every one.
  const [typeOpt, setType] = useOption("type");
  const type = TYPES.some((t) => t.id === typeOpt)
    ? (typeOpt as Summary["origin"])
    : null;
  // The source filter: one repository, or the extracted or imported skills; none, every one.
  const [sourceOpt, setSource] = useOption("source");
  const source = sourceOpt || null;
  // Whether the engine filters a page by type and source itself (it says so with its counts of each). One before
  // it is read whole, once, and filtered here: asking it for one type would work out a new list, slowly.
  const engineFilters = useRef<boolean | null>(null);
  const [totals, setTotals] = useState<Pick<
    Paged,
    | "origin_totals"
    | "source_totals"
    | "uses_total"
    | "recent_total"
    | "succeeded_total"
    | "failed_total"
  > | null>(null);
  const [mayReview, setMayReview] = useState(false);
  const [me, setMe] = useState<string | null>(null);
  // The skills picked to delete, by key.
  const [picked, setPicked] = useState<Set<string>>(new Set());
  const [deleting, setDeleting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [q, setQ] = useState("");
  // What the engine pages through (`limit`), and its counts: every skill `q` names, those needing attention, and
  // how many are a repository's. An engine before paging answers every skill at once, and these stay unknown.
  const [counts, setCounts] = useState<{
    total: number;
    attention: number;
    repo: number;
  } | null>(null);
  const [next, setNext] = useState<number | null>(null);
  const [loading, setLoading] = useState(false);
  // "Import skills" open (an admin's).
  const [importing, setImporting] = useState(false);
  const words = q.trim().toLowerCase();
  // The search, once typing pauses: each one reads the first page again.
  const [asked, setAsked] = useState("");
  useEffect(() => {
    const t = setTimeout(() => setAsked(words), 250);
    return () => clearTimeout(t);
  }, [words]);
  // A first page answered while the server works out the next (`refreshing`) is read again shortly, so a
  // session that just ended shows; not once more pages are read, so a list scrolled through isn't cut back.
  const again = useRef<{
    timer?: ReturnType<typeof setTimeout>;
    tries: number;
    scrolled: boolean;
  }>({ tries: 0, scrolled: false });
  const readNow = useRef<(offset: number) => Promise<void>>(() =>
    Promise.resolve(),
  );
  const show = (r: Paged, offset: number, whole: boolean) => {
    if (offset === 0) setTotals(whole ? null : r);
    setList((was) =>
      offset === 0 ? r.skills : [...(was ?? []), ...r.skills],
    );
    setMayReview(r.may_review === true);
    setMe(r.me ?? null);
    setCounts(
      typeof r.total === "number"
        ? {
            total: r.total,
            attention: r.attention_total ?? 0,
            repo: r.repo_total ?? 0,
          }
        : null,
    );
  };
  const read = (offset: number): Promise<void> => {
    if (offset > 0) again.current.scrolled = true;
    setLoading(true);
    // An engine before the filters is read whole (it keeps that list; a page of it couldn't list every source).
    const whole =
      engineFilters.current === false ||
      (!!(type || source) && engineFilters.current !== true);
    const req = whole
      ? { op: "list" }
      : {
          op: "list",
          limit: PAGE,
          offset,
          ...(asked ? { q: asked } : {}),
          ...(proposed ? { attention: true } : {}),
          ...(type ? { origin: type } : {}),
          ...(source ? { source } : {}),
        };
    // A list opened again shows what this page last read of it until it is read (its next page waits for that).
    const name = `skills:${JSON.stringify([sel.org, sel.team, sel.branch, req])}`;
    const last = offset === 0 ? keptAs<Paged>(name) : undefined;
    if (last) show(last, 0, whole);
    return keep(name, () => call<Paged>(sel, "skills", req))
      .then((r): Promise<void> | void => {
        if (!whole && typeof r.total === "number")
          engineFilters.current = r.origin_totals !== undefined;
        if (!whole && engineFilters.current === false) return read(0);
        show(r, offset, whole);
        setNext(r.next_offset ?? null);
        setError(null);
        const a = again.current;
        if (
          offset === 0 &&
          r.refreshing &&
          !a.scrolled &&
          a.tries < AGAIN_TRIES
        ) {
          a.tries += 1;
          clearTimeout(a.timer);
          a.timer = setTimeout(() => {
            if (!again.current.scrolled) void readNow.current(0);
          }, AGAIN_MS);
        }
      })
      .catch((e: Error) => {
        if (refused(e)) {
          setList(null);
          setCounts(null);
          setTotals(null);
        }
        setError(e.message);
      })
      .finally(() => setLoading(false));
  };
  readNow.current = read;
  useEffect(() => () => clearTimeout(again.current.timer), []);
  // An engine read whole is searched here: a search doesn't read it again.
  const searched = engineFilters.current === false ? "" : asked;
  // Another org, team or branch empties the list while it reads; a search or filter keeps the skills shown (and
  // the box being typed in) until the next answer replaces them.
  const scope = JSON.stringify([sel.org, sel.team, sel.branch]);
  const shownScope = useRef(scope);
  useEffect(() => {
    clearTimeout(again.current.timer);
    again.current = { tries: 0, scrolled: false };
    if (shownScope.current !== scope) setList(null);
    shownScope.current = scope;
    setNext(null);
    void read(0);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [scope, proposed, searched, type, source]);
  // No repository's skill yet: is the host's connector connected (its first syncs are reading them) or not (connect
  // it)? Asked again with each look below, so the count of repos it syncs follows a connection made just now.
  const noRepoSkills =
    list !== null &&
    (counts ? counts.repo === 0 : !list.some((s) => s.origin === "repo"));
  const [conn, setConn] = useState<RepoConnection | null>(null);
  const askConn = () =>
    (transport().repoConnection?.(sel) ?? Promise.resolve(null))
      .then(setConn)
      .catch(() => setConn(null));
  useEffect(() => {
    if (!noRepoSkills) return setConn(null);
    void askConn();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [sel.org, noRepoSkills]);
  // Connected and still none: look every 15 s whether one has arrived, by its count alone (one row), and read the
  // list again only once one has, so a list scrolled through isn't cut back to its first page meanwhile.
  usePoll(
    conn !== null && noRepoSkills && !proposed,
    15_000,
    () =>
      Promise.all([
        askConn(),
        call<Paged>(sel, "skills", { op: "list", limit: 1, offset: 0 }).then(
          (r) => {
            const repo =
              typeof r.repo_total === "number"
                ? r.repo_total
                : r.skills.filter((s) => s.origin === "repo").length;
            if (repo > 0) return read(0);
          },
        ),
      ]),
    [sel.org, sel.team, sel.branch],
  );
  // The next page as the end of the list comes into view.
  const end = useRef<HTMLLIElement | null>(null);
  const column = useRef<HTMLElement | null>(null);
  // Narrow, a picked skill takes the page; its back link returns to the list until another is picked.
  const panel = useSidePanel(skill);
  // What each skill card says beside an open skill (Metadata).
  const skillMeta = useCardMeta("skills", SKILL_FIELDS, SKILL_FIELDS.map((f) => f.id));
  useEffect(() => {
    const el = end.current;
    if (!el || next === null || loading) return;
    // The list scrolls in its own column: the next page as its end nears in that column.
    const seen = new IntersectionObserver(
      (es) => es.some((e) => e.isIntersecting) && void read(next),
      { root: column.current, rootMargin: "400px" },
    );
    seen.observe(el);
    return () => seen.disconnect();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [next, loading, list]);

  const all = list ?? [];
  const paged = counts !== null;
  // An engine before paging answered every skill: filtered and counted here, as before.
  const ofKind = paged || !type ? all : all.filter((s) => s.origin === type);
  const ofType =
    paged || !source ? ofKind : ofKind.filter((s) => sourceOf(s) === source);
  // Counted as the engine counts a page: of those the search names.
  const named = paged
    ? all
    : ofType.filter(
        (s) =>
          !words ||
          [s.name, s.title, s.description, repoName(s.repo)].some((t) =>
            t?.toLowerCase().includes(words),
          ),
      );
  const attention = paged
    ? []
    : named.filter((s) => needsAttention(s.proposal));
  // An admin deletes any imported skill, a person their own. One a person shared with the org shows its Delete on
  // its page, which asks the engine who imported it.
  // An admin reads another person's private skill, and leaves it be: only its importer deletes that one.
  const mayDelete = (s: Row) =>
    s.origin === "imported" && (!!me && s.owner === me ? true : mayReview && s.share !== "me");
  const shown = paged ? all : proposed ? attention : named;
  const deletable = shown.filter(mayDelete);
  const allPicked = deletable.length > 0 && deletable.every((s) => picked.has(s.key));
  const allCount = paged ? counts.total : named.length;
  const attentionCount = paged ? counts.attention : attention.length;
  const repoSkills = paged
    ? counts.repo
    : all.filter((s) => s.origin === "repo").length;
  // The tiles: as the engine totals them, else over the skills read so far (an engine before the totals).
  const sum = (f: (s: Row) => number) => shown.reduce((n, s) => n + f(s), 0);
  const uses = totals?.uses_total ?? sum((s) => s.graded.uses);
  const recent = totals?.recent_total ?? sum((s) => s.graded.recent ?? 0);
  const well = totals?.succeeded_total ?? sum((s) => s.graded.succeeded);
  const wrong = totals?.failed_total ?? sum((s) => s.graded.failed);
  const byType = totals?.origin_totals;
  // The sources the filter offers, with their counts: as the engine counts them, else of the skills read.
  const bySource: Record<string, number> = { ...(totals?.source_totals ?? {}) };
  if (!totals?.source_totals)
    for (const s of ofKind)
      bySource[sourceOf(s)] = (bySource[sourceOf(s)] ?? 0) + 1;
  if (source && bySource[source] === undefined) bySource[source] = 0;
  const sources = Object.keys(bySource).sort(sourceOrder);
  const open = (s: Row) =>
    onOpen({
      kind: proposed ? "skill-proposals" : "repo-skills",
      skill: s.key,
    });
  // Skills, but none a repository's: connecting GitHub is offered beside the list, not above it.
  const sideCard =
    !proposed && repoSkills === 0 && allCount > 0 && !type && !source;
  const repos = sources.filter((src) => !TYPES.some((t) => t.id === src));
  // How many of each type the filter offers: as the engine counts them, else of the skills read.
  const typeCount = (o: Summary["origin"]) =>
    byType ? (byType[o] ?? 0) : all.filter((s) => s.origin === o).length;
  const shut = () =>
    onOpen(proposed ? { kind: "skill-proposals" } : { kind: "repo-skills" });
  // ponytail: one request a skill; a bulk op on the engine if people delete hundreds at once.
  const [ask, askDialog] = useConfirm();
  const removePicked = async () => {
    const n = picked.size;
    if (
      !(await ask({
        title: `Delete ${n} ${n === 1 ? "skill" : "skills"}?`,
        body: "Every version of each is gone, for everyone who reads it. This can't be undone.",
        action: "Delete",
        danger: true,
      }))
    )
      return;
    setDeleting(true);
    setError(null);
    const failed: string[] = [];
    for (const key of picked) {
      await call(sel, "skills", { op: "delete", skill: key }).catch((e: Error) =>
        failed.push(`${key}: ${e.message}`),
      );
    }
    if (skill && picked.has(skill)) shut();
    setPicked(new Set());
    setDeleting(false);
    if (failed.length) setError(`Not deleted: ${failed.join("; ")}`);
    await read(0);
  };
  // ponytail: one request a skill, as removePicked.
  const sharePicked = async (share: "me" | "org") => {
    const n = picked.size;
    if (
      share === "org" &&
      !(await ask({
        title: `Share ${n === 1 ? "this skill" : `these ${n} skills`} with everyone?`,
        body: `Every person in this memory will see ${n === 1 ? "it" : "them"}, and their agents load ${n === 1 ? "it" : "them"} from their next session. You can make ${n === 1 ? "it" : "them"} private again later.`,
        action: "Share with everyone",
      }))
    )
      return;
    if (
      share === "me" &&
      !(await ask({
        title: `Make ${n === 1 ? "this skill" : `these ${n} skills`} private?`,
        body: `Each is used only by the person who imported it. ${n === 1 ? "It is" : "They are"} removed from everyone else's agents at their next session.`,
        action: "Make private",
      }))
    )
      return;
    setDeleting(true);
    setError(null);
    const failed: string[] = [];
    for (const key of picked) {
      await reshareSkill(sel, key, share).catch((e: Error) =>
        failed.push(`${key}: ${e.message}`),
      );
    }
    setPicked(new Set());
    setDeleting(false);
    if (failed.length) setError(`Not changed: ${failed.join("; ")}`);
    await read(0);
  };
  const reads = (s: Row) =>
    !s.share
      ? undefined
      : s.share === "org"
        ? "Everyone"
        : s.share.startsWith("group:")
          ? s.share.slice(6)
          : !!me && s.owner === me
            ? "Only you"
            : "Only its importer";
  // The search and filter: over the tiles, and beside an open skill over the list's column alone.
  const bar = list && (
          <ListBar title="Skills">
            <SearchBox value={q} onChange={setQ} label="Search skills" />
            <SortFilter
              meta={<MetaList meta={skillMeta} />}
              narrowed={proposed || !!type || !!source}
              onClear={() => {
                setType(null);
                setSource(null);
                if (proposed) onOpen({ kind: "repo-skills" });
              }}
            >
              <FilterSection title="Show">
                <Seg
                  label="Show"
                  items={[
                    ["all", `All ${allCount}`],
                    ["attention", `Needs attention ${attentionCount}`],
                  ]}
                  on={proposed ? "attention" : "all"}
                  set={(v) =>
                    onOpen({
                      kind:
                        v === "attention"
                          ? "skill-proposals"
                          : "repo-skills",
                    })
                  }
                />
              </FilterSection>
              <FilterSection title="Type">
                <Pick
                  label="Type"
                  items={[
                    ["", "Every type"],
                    ...TYPES.map(
                      (x): [string, string] => [
                        x.id,
                        `${x.label} (${typeCount(x.id)})`,
                      ],
                    ),
                  ]}
                  on={type ?? ""}
                  set={(v) => {
                    setType(v || null);
                    setSource(null);
                  }}
                />
              </FilterSection>
              {repos.length > 0 && (
                <FilterSection title="Repo">
                  <Pick
                    label="Repo"
                    items={[
                      ["", "Every repo"],
                      ...repos.map(
                        (r): [string, string] => [
                          r,
                          `${repoName(r)} (${bySource[r] ?? 0})`,
                        ],
                      ),
                    ]}
                    on={source && repos.includes(source) ? source : ""}
                    set={(v) => setSource(v || null)}
                  />
                </FilterSection>
              )}
            </SortFilter>
          </ListBar>
  );

  return (
    <div className="studio ap lr ad rs-list">
      <header className="lv-top">
        <div>
          <h1>Skills</h1>
          <p className="ap-muted">
            Instructions your agents follow to do a task the same way every
            time, graded by how their sessions went.
          </p>
        </div>
        <button
          type="button"
          className="rs-add"
          onClick={() => setImporting(true)}
        >
          <Icon name="plus" size={14} /> Add skill
        </button>
      </header>
      {askDialog}
      {importing && (
        <ImportSkills
          sel={sel}
          onClose={() => setImporting(false)}
          onImported={() => void read(0)}
        />
      )}
      {error && <p className="ap-pad ap-error">{error}</p>}
      {!list && !error && (
        <p className="ap-pad ap-muted">Reading the skills…</p>
      )}
      {list && (
        <>
          <ListSplit
            state={panel}
            bar={bar}
            above={
              <>
              <MetaStyle page="skills" meta={skillMeta} />
              <dl className="lv-tiles">
                <div>
                  <dt>Used</dt>
                  <dd>
                    {uses.toLocaleString()}{" "}
                    <small>
                      {uses === 1 ? "time" : "times"} · {recent.toLocaleString()}{" "}
                      in 7 days
                    </small>
                  </dd>
                </div>
                <div>
                  <dt>Sessions that went well</dt>
                  <dd>
                    {well + wrong ? (
                      <>
                        {Math.round((100 * well) / (well + wrong))}%{" "}
                        <small>
                          {well.toLocaleString()} of{" "}
                          {(well + wrong).toLocaleString()}
                        </small>
                      </>
                    ) : (
                      "—"
                    )}
                  </dd>
                </div>
                <div>
                  <dt>
                    {source
                      ? sourceLabel(source)
                      : type
                        ? typeLabel(type)
                        : "Skills"}
                  </dt>
                  <dd>
                    {allCount.toLocaleString()}{" "}
                    {!source && sources.length > 0 && (
                      <small>
                        from {sources.length}{" "}
                        {sources.length === 1 ? "source" : "sources"}
                      </small>
                    )}
                  </dd>
                </div>
                <TileFilter
                  label="Needs attention"
                  on={proposed}
                  toggle={() =>
                    onOpen({ kind: proposed ? "repo-skills" : "skill-proposals" })
                  }
                >
                  {attentionCount}{" "}
                  <small>
                    {attentionCount === 1 ? "revision" : "revisions"} proposed
                  </small>
                </TileFilter>
              </dl>
              </>
            }
            className="rs-split"
            list={{ label: "Skills", className: "lv-cols-skills rs-col-list", ref: column, metaPage: "skills" }}
            panel={
              skill && (
                <SidePanel label="Skill" className="rs-detail">
                  <SkillPage
                    key={skill}
                    sel={sel}
                    skill={skill}
                    me={me ?? undefined}
                    onBack={panel.back}
                    onClose={shut}
                    onTrace={(id) => onOpen({ kind: "conversation", id })}
                    onDeleted={() => {
                      shut();
                      void read(0);
                    }}
                  />
                </SidePanel>
              )
            }
          >
            {!proposed && !words && !type && !source && allCount === 0 && (
              <div className="lv-pad">
                <NoRepos sel={sel} admin={mayReview} conn={conn} />
              </div>
            )}
            {sideCard && (
              <div className="lv-pad">
                <NoRepos sel={sel} admin={mayReview} conn={conn} compact />
              </div>
            )}
            {shown.length === 0 && proposed && !words && (
              <p className="ap-muted lv-pad">
                Nothing needs attention. Skills are reviewed as sessions use
                them; one shows here when its review proposes a change.
              </p>
            )}
            {shown.length === 0 &&
              (words || ((type || source) && !proposed)) && (
                <p className="ap-muted lv-pad">
                  {words
                    ? `No skill matches “${q}”.`
                    : `No skills under ${sourceLabel(source ?? type!)} yet.`}
                </p>
              )}
            {shown.length > 0 && (
              <div className={deletable.length ? "rs-pick" : undefined}>
                {deletable.length > 0 && (
                  <div className="rs-bulk">
                    <input
                      type="checkbox"
                      aria-label="Select every skill you may delete"
                      checked={allPicked}
                      ref={(el) => {
                        if (el) el.indeterminate = picked.size > 0 && !allPicked;
                      }}
                      onChange={() =>
                        setPicked(allPicked ? new Set() : new Set(deletable.map((s) => s.key)))
                      }
                    />
                    {picked.size ? (
                      <>
                        <b>{picked.size} selected</b>
                        <button
                          type="button"
                          className="rs-icon-btn"
                          aria-label="Clear the selection"
                          onClick={() => setPicked(new Set())}
                        >
                          <Icon name="close" size={13} />
                        </button>
                        <span className="rs-bulk-acts">
                          <span className="ap-muted">Who reads it</span>
                          <button type="button" className="btn" disabled={deleting} onClick={() => sharePicked("me")}>
                            <Icon name="lock" size={12} /> Only you
                          </button>
                          <button type="button" className="btn" disabled={deleting} onClick={() => sharePicked("org")}>
                            <Icon name="user" size={12} /> Everyone
                          </button>
                          <button
                            type="button"
                            className="btn rs-bulk-del"
                            disabled={deleting}
                            onClick={removePicked}
                          >
                            {deleting ? "Deleting…" : "Delete"}
                          </button>
                        </span>
                      </>
                    ) : (
                      <span className="ap-muted">Select all</span>
                    )}
                  </div>
                )}
                <ListHead cols={SKILL_COLS} />
                <ul className="lv-items">
                  {shown.map((s) => (
                    <SkillItem
                      key={s.key}
                      s={s}
                      on={s.key === skill}
                      pick={() => {
                        panel.show();
                        open(s);
                      }}
                      checked={mayDelete(s) ? picked.has(s.key) : undefined}
                      reads={reads(s)}
                      onCheck={() =>
                        setPicked((was) => {
                          const next = new Set(was);
                          if (next.has(s.key)) next.delete(s.key);
                          else next.add(s.key);
                          return next;
                        })
                      }
                    />
                  ))}
                  {/* Reaching it reads the next page. */}
                  <li ref={end} aria-hidden />
                </ul>
              </div>
            )}
            {loading && (
              <p className="ap-muted ap-small lv-pad">Reading more…</p>
            )}
          </ListSplit>
        </>
      )}
    </div>
  );
}

/** The list's columns, as its rows lay them out. */
const SKILL_COLS: HeadCol[] = [
  { label: "Skill" },
  { label: "Source" },
  { label: "Who reads it" },
  { label: "Used", num: true },
  { label: "Went well", num: true },
  { label: "Status" },
  { label: "Last used" },
];

/** What a skill card can say under its title beside an open skill (the Metadata tab). */
const SKILL_FIELDS: MetaField[] = [
  { id: "desc", label: "Description" },
  { id: "source", label: "Source" },
  { id: "reads", label: "Who reads it" },
  { id: "used", label: "Used" },
  { id: "ok", label: "Went well" },
  { id: "status", label: "Status" },
];

/**
 * A row's description. The engine sends at most 200 characters of it, cut where they end (mid-word, often): a cut
 * one is shown to its last whole word, with "…".
 */
function rowDescription(d: string): string {
  const chars = [...d];
  if (chars.length < 200) return d;
  const kept = chars.join("");
  const end = kept.lastIndexOf(" ");
  return `${(end > 0 ? kept.slice(0, end) : kept).replace(/[\s,;:.\u2014\u2013-]+$/, "")}…`;
}

/** A skill in the list: its name, what it is for, where it's from, how much it's used and how that went, and when last. */
function SkillItem({
  s,
  on,
  pick,
  checked,
  onCheck,
  reads,
}: {
  s: Row;
  on: boolean;
  pick: () => void;
  /** Whether it is picked to delete; undefined where the reader may not delete it. */
  checked?: boolean;
  onCheck: () => void;
  /** Who reads an imported skill, as its row says. */
  reads?: string;
}) {
  const g = s.graded;
  const judged = g.succeeded + g.failed;
  const ok = judged ? Math.round((100 * g.succeeded) / judged) : null;
  return (
    <li>
      <button
        className={`lv-item${on ? " on" : ""}`}
        aria-current={on || undefined}
        onClick={pick}
      >
        <span className="lv-item-top">
          <span className="lv-item-main">
            <span className="lv-item-title">{s.title ?? s.name}</span>
            {s.description && (
              <span className="lv-item-desc" data-meta="desc">
                {rowDescription(s.description)}
              </span>
            )}
          </span>
          <span
            className="lv-item-ago"
            title={g.last_used ? when(g.last_used) : undefined}
          >
            {g.last_used ? ago(g.last_used) : "never used"}
          </span>
        </span>
        <span className="lv-item-meta">
          <span className="lv-c" data-meta="source">
            <span className="lv-tag rs-item-src" title={s.path ?? undefined}>
              <SourceMark origin={s.origin} repo={s.repo} size={12} />
              {s.origin === "repo" && s.repo ? repoName(s.repo) : typeLabel(s.origin)}
            </span>
          </span>
          <span className="lv-c ap-muted" data-meta="reads">
            {reads && (
              <span className="rs-item-reads" title="Who reads it">
                <Icon name={s.share === "me" ? "lock" : "user"} size={11} />
                {reads}
              </span>
            )}
          </span>
          <span className="lv-c lv-c-num ap-muted" data-meta="used">
            <span className="lv-k">used </span>
            {g.uses.toLocaleString()}
            <span className="lv-k"> {g.uses === 1 ? "time" : "times"}</span>
          </span>
          {ok !== null ? (
            <span className="lv-c lv-c-num ap-muted" data-meta="ok">
              <span className="lv-k">· </span>
              {ok}%<span className="lv-k"> went well</span>
            </span>
          ) : (
            <span className="lv-c lv-c-t lv-c-num ap-muted" data-meta="ok">—</span>
          )}
          <span className="lv-c lv-c-end" data-meta="status">{badge(s.proposal)}</span>
        </span>
      </button>
      {checked !== undefined && (
        <input
          type="checkbox"
          className="rs-pick-box"
          aria-label={`Select ${s.title ?? s.name}`}
          checked={checked}
          onChange={onCheck}
        />
      )}
    </li>
  );
}

/**
 * On a compiled skill's page: how the sessions it was served in went, and its newest proposal, linked to the
 * whole review. Says nothing while it reads, or where the memory doesn't answer it.
 */
export function SkillReviewCard({
  sel,
  skillKey,
  onOpen,
}: {
  sel: Selection;
  skillKey: string;
  onOpen: (f: Focus) => void;
}) {
  const [d, setD] = useState<Detail | null>(null);
  useEffect(() => {
    call<Detail>(sel, "skills", { op: "get", skill: skillKey }).then(setD, () =>
      setD(null),
    );
  }, [sel, skillKey]);
  if (!d) return null;
  const g = d.graded;
  const p = d.proposal;
  return (
    <div className="card rs-card">
      <div className="rs-card-nums">
        <span>
          <strong>{g.uses}</strong> {g.uses === 1 ? "session" : "sessions"}{" "}
          served it
        </span>
        <span className="is-ok">✓ {g.succeeded}</span>
        <span className="is-bad">✗ {g.failed}</span>
        <span>
          👍 {d.feedback.positive} · 👎 {down(d.feedback)}
        </span>
        {p && badge(p)}
      </div>
      <button
        type="button"
        className="btn"
        onClick={() => onOpen({ kind: "repo-skills", skill: skillKey })}
      >
        {p ? "See the review" : d.may_review ? "Review it" : "See how it did"} →
      </button>
    </div>
  );
}

/**
 * No repository skills yet: an admin connects GitHub where the host has a connector for it (a console); anyone else
 * is told who can. Connected already, its first syncs are still reading them, and it says that instead. A local
 * server reads a repository's skills from the command line.
 */
function NoRepos({
  sel,
  admin,
  conn,
  compact = false,
}: {
  sel: Selection;
  admin: boolean;
  /** The host's connector, when it is connected (`repoConnection`). */
  conn: RepoConnection | null;
  /** Beside a list of skills, rather than in place of one. */
  compact?: boolean;
}) {
  const orgName = useOrgLabel(sel.org);
  const href = transport().connectRepos?.(sel);
  return (
    <div className={`card ${compact ? "rs-side rs-connect" : "rs-empty"}`}>
      {conn?.provider === "gitlab" ? <GitLabMark size={20} /> : <GitHubMark size={20} />}
      <strong>
        {conn ? "Reading your repos' skills" : "No repository skills yet"}
      </strong>
      {conn ? (
        <span className="muted">
          {forgeName(conn.provider ?? "github")} is connected{conn.account ? ` (${conn.account})` : ""}.{" "}
          {conn.repos > 0
            ? `The SKILL.md files in its ${conn.repos} synced ${conn.repos === 1 ? "repo" : "repos"} show here once a repo's first sync has read them, usually within a few minutes.`
            : "Its repos are starting to sync, and their SKILL.md files show here once they are read."}{" "}
          This page looks again on its own.
        </span>
      ) : href && admin ? (
        <>
          <span className="muted">
            Connect GitHub and the SKILL.md files in your repos show here,
            graded by how the sessions that loaded them went.
          </span>
          <a className="btn btn-primary" href={href}>
            <GitHubMark size={13} /> Connect GitHub
          </a>
        </>
      ) : href ? (
        <span className="muted">
          Once an admin of {orgName} connects GitHub, the SKILL.md files in its
          repos show here. Ask one of them.
        </span>
      ) : (
        <span className="muted">
          Read a repository's SKILL.md files with{" "}
          <code>ampup-memory sources add skills OWNER/REPO</code>.
        </span>
      )}
    </div>
  );
}

/**
 * Who reads an imported skill, changed by importing its text again with `share`: the engine then sets every version's
 * readers at once (and refuses a name someone else shared). Only its importer may: an import by anyone else would be
 * their own copy.
 */
async function reshareSkill(sel: Selection, key: string, share: string) {
  const d = await call<Detail>(sel, "skills", { op: "get", skill: key });
  if (!d.may_share) throw new Error("only the person who imported it can change who reads it");
  const r = await call<{ refused: { why: string }[] }>(sel, "skills", {
    op: "import",
    skills: [{ path: `${d.name}/SKILL.md`, body: d.body }],
    share,
    duplicates: "import",
  });
  const no = r.refused[0];
  if (no) throw new Error(no.why);
}
