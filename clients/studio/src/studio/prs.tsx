import { when } from "../memory/format";
import { GITLAB_MARK, prHref, prNumber, repoHref } from "./forge";

// The pull requests a session opened or pushed to (memstore's `crate::session_prs`), read from its transcript and
// kept on its row, each with what later came of it. What came of them is the session's outcome advice learns from
// first: a PR reverted, or one a later PR fixed a regression of, is a failure; one merged a success.

/** What came of a PR. */
export interface PrEvent {
  /** `merged`, `closed` (unmerged), `reverted` or `regression`. */
  kind: string;
  /** When (µs). */
  at: number;
  /** The PR that reverted it, or fixed a regression it caused. */
  by?: number;
}

/** A PR a session opened or pushed to. */
export interface SessionPr {
  /** `owner/repo`; a GitLab merge request's project, `group/…/project`. */
  repo: string;
  /** A GitLab merge request's instance (`gitlab.com`); none for a GitHub PR. */
  host?: string | null;
  number?: number;
  /** The branch pushed to, for a push that named no PR. */
  branch?: string;
  /** `created`, `pushed` or `said` (the agent said it opened it). */
  how: string;
  events?: PrEvent[];
  /** Its title, its lines added and removed, and whether it is still open, where the engine knows them (none
   * sends them yet: each is shown once it does). */
  title?: string;
  additions?: number;
  deletions?: number;
  state?: string;
}

const HOW: Record<string, string> = {
  created: "opened",
  pushed: "pushed to",
  said: "said it opened",
};
/** Which of a PR's links says most of how the session came to it. */
const HOW_RANK: Record<string, number> = { created: 3, pushed: 2, said: 1 };

function eventText(e: PrEvent): string {
  const by = e.by != null ? ` #${e.by}` : "";
  switch (e.kind) {
    case "merged":
      return `merged ${when(e.at)}`;
    case "closed":
      return `closed unmerged ${when(e.at)}`;
    case "reverted":
      return `reverted${by ? ` by${by}` : ""} ${when(e.at)}`;
    case "regression":
      return `a regression fixed${by ? ` by${by}` : ""} ${when(e.at)}`;
    default:
      return `${e.kind} ${when(e.at)}`;
  }
}

/** Where a PR stands, by what came of it: a revert or a regression over its merge, its merge over nothing. */
export type PrState = "reverted" | "regression" | "merged" | "closed" | "open" | "none";
const STATE: Record<PrState, { label: string; tone: string }> = {
  reverted: { label: "Reverted", tone: "bad" },
  regression: { label: "Caused a regression", tone: "bad" },
  merged: { label: "Merged", tone: "ok" },
  closed: { label: "Closed", tone: "quiet" },
  open: { label: "Open", tone: "quiet" },
  none: { label: "No updates yet", tone: "quiet" },
};

export function prState(p: SessionPr): PrState {
  const kinds = new Set((p.events ?? []).map((e) => e.kind));
  if (kinds.has("reverted")) return "reverted";
  if (kinds.has("regression")) return "regression";
  if (kinds.has("merged")) return "merged";
  if (kinds.has("closed")) return "closed";
  return p.state === "open" ? "open" : "none";
}

/** A conversation's PR links as its PRs: one per repository and number (a PR pushed to and then said opened is one
 * PR), with every event any of its links has; a push that named no PR stays its own. */
export function distinctPrs(links: SessionPr[]): SessionPr[] {
  const out: SessionPr[] = [];
  const by = new Map<string, SessionPr>();
  for (const l of links) {
    if (l.number == null) {
      if (!out.some((o) => o.number == null && o.repo === l.repo && o.branch === l.branch)) out.push({ ...l });
      continue;
    }
    const k = `${l.repo}#${l.number}`;
    const had = by.get(k);
    if (!had) {
      const p = { ...l, events: [...(l.events ?? [])] };
      by.set(k, p);
      out.push(p);
      continue;
    }
    for (const e of l.events ?? [])
      if (!had.events!.some((x) => x.kind === e.kind && x.at === e.at)) had.events!.push(e);
    if ((HOW_RANK[l.how] ?? 0) > (HOW_RANK[had.how] ?? 0)) had.how = l.how;
    had.branch ??= l.branch;
    had.title ??= l.title;
    had.additions ??= l.additions;
    had.deletions ??= l.deletions;
    had.state ??= l.state;
  }
  for (const p of out) p.events?.sort((a, b) => a.at - b.at);
  return out;
}

/** A repository's page, for a name that is one (`owner/repo`, or a GitLab project on `host`; a bare name names
 * none). */
export const repoUrl = (repo: string, host?: string | null) => repoHref(repo, host);

/** GitHub's mark, beside a repository's name. */
export function GitHubMark() {
  return (
    <svg className="tr-gh" width="14" height="14" viewBox="0 0 16 16" aria-hidden="true" focusable="false">
      <path
        fill="currentColor"
        d="M8 0a8 8 0 0 0-2.5 15.6c.4 0 .5-.2.5-.4v-1.5c-2.2.5-2.7-1-2.7-1-.4-.9-.9-1.2-.9-1.2-.7-.5.1-.5.1-.5.8.1 1.2.8 1.2.8.7 1.3 1.9.9 2.3.7.1-.5.3-.9.5-1.1-1.8-.2-3.6-.9-3.6-4 0-.9.3-1.6.8-2.1-.1-.2-.4-1 .1-2.1 0 0 .7-.2 2.2.8a7.5 7.5 0 0 1 4 0c1.5-1 2.2-.8 2.2-.8.4 1.1.2 1.9.1 2.1.5.6.8 1.3.8 2.1 0 3.1-1.9 3.8-3.6 4 .3.3.6.8.6 1.5v2.2c0 .2.1.5.6.4A8 8 0 0 0 8 0z"
      />
    </svg>
  );
}

/** GitLab's mark, beside a project's name. */
export function GitLabMark() {
  return (
    <svg className="tr-gh" width="14" height="14" viewBox="0 0 24 24" aria-hidden="true" focusable="false">
      <path fill="currentColor" d={GITLAB_MARK} />
    </svg>
  );
}

/** A repository as a chip: linked to its page where its name is whole. `host` names a GitLab project's instance. */
export function RepoChip({ repo, host }: { repo: string; host?: string | null }) {
  const url = repoUrl(repo, host);
  const mark = host ? <GitLabMark /> : <GitHubMark />;
  return url ? (
    <a className="tr-repo" href={url} target="_blank" rel="noreferrer">
      {mark}
      {repo}
    </a>
  ) : (
    <span className="tr-repo" title="Only the repository's name was kept, not its owner">
      {mark}
      {repo}
    </span>
  );
}

/** A conversation's PRs, one row each: its number, its title (or how the session came to it and what came of it
 * since), the lines it changed, and where it stands. `withRepo` names each one's repository, for PRs in several. */
export function PrRows({ prs, withRepo }: { prs: SessionPr[]; withRepo: boolean }) {
  return (
    <ul className={`tr-prs ${withRepo ? "tr-prs-repo" : ""}`}>
      {prs.map((p) => {
        const s = prState(p);
        const events = p.events ?? [];
        const said = [HOW[p.how] ?? p.how, ...events.map(eventText)].join(" · ");
        const url = p.number != null ? prHref(p.repo, p.number, p.host) : undefined;
        const name = `${withRepo ? p.repo : ""}${p.number != null ? prNumber(p.number, p.host) : ""}`;
        return (
          <li key={`${p.repo}#${p.number}`} className="tr-pr">
            {url ? (
              <a className="mono tr-pr-n" href={url} target="_blank" rel="noreferrer">
                {name}
              </a>
            ) : (
              <span className="mono tr-pr-n">{name}</span>
            )}
            <span className="tr-pr-title" title={p.title ? said : undefined}>
              {p.title ?? <span className="tr-muted">{said}</span>}
            </span>
            <span className="mono tr-pr-lines">
              {p.additions != null && <span className="tr-add">+{p.additions.toLocaleString()}</span>}{" "}
              {p.deletions != null && <span className="tr-del">−{p.deletions.toLocaleString()}</span>}
            </span>
            <span className={`tr-pill tr-pill-${STATE[s].tone}`} title={events.length ? said : undefined}>
              {STATE[s].label}
            </span>
          </li>
        );
      })}
    </ul>
  );
}
