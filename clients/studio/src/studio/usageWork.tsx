// How the work went, in full: the panel "Went well" and "PRs merged" open in from Usage's top card (TeamUsage.tsx). Each
// has its trend, who and which repositories are behind it, and what to open next: the sessions that went wrong, or the
// pull requests undone. The counts are the page's own answer (usageData.ts), so they follow its period and filters; the
// lists are read for the panel, over all the period's sessions.
import { useEffect, useMemo, useState } from "react";
import { browse } from "../memory/api";
import { ago, when } from "../memory/format";
import type { Selection } from "../memory/types";
import { n0, dayName, metric, pc } from "./usageCharts";
import { RATE_MIN, prsUnsplit, sideOf, usageLink, type Book, type Filter, type Side, type View } from "./usageData";
import { Dash, MetricPanel, PartsTable, Table, TrendChart } from "./usageMemory";

export type Work = "well" | "merged";

/** What PRs merged counts where the pull requests are GitHub's. */
export const MERGED_GITHUB = "Pull requests these people wrote that were merged, with an agent or without.";

const same = (a: string, b: string) => a.toLowerCase() === b.toLowerCase();
const traceOf = (id: string) => `#/sessions?${new URLSearchParams({ show: "all", open: id })}`;
const nameOf = (b: Book, user: string) => b.people.find((p) => same(p.user, user))?.name ?? user.split("@")[0]!;

/* ---------- Reverts and regressions ---------- */

export type Undone = { repo: string; number: number | null; branch?: string | null; kind: "reverted" | "regression"; at: number; by: number | null; user: string; session: string };

/** The newest reverts and regressions: an org admin's, read only where the page already counts some. */
export function useUndone(sel: Selection, b: Book, days: number): Undone[] {
  const some = b.of === "everyone" && b.people.some((p) => p.prs.some((r) => r.state === "reverted" || r.state === "regression"));
  const [got, setGot] = useState<{ days: number; rows: Undone[] } | null>(null);
  useEffect(() => {
    if (!some) return;
    let live = true;
    browse<{ prs?: { reverts?: Undone[] } | null }>({ op: "agent_sessions", whose: "all", days, limit: 1, automated: false }, sel).then(
      (a) => live && setGot({ days, rows: a.prs?.reverts ?? [] }),
      () => live && setGot(null),
    );
    return () => {
      live = false;
    };
  }, [some, days, sel]);
  return some && got?.days === days ? got.rows : [];
}

/** Each opens the session behind it. */
export const UndoneList = ({ b, rows }: { b: Book; rows: Undone[] }) => (
  <ul className="tu-undone">
    {rows.map((r) => (
      <li key={`${r.repo}${r.number ?? r.branch}${r.kind}`}>
        <a href={traceOf(r.session)}>
          <b>{r.number != null ? `${r.repo}#${r.number}` : `${r.repo} (${r.branch ?? "branch"})`}</b>
          <span>{r.kind === "reverted" ? `Reverted${r.by != null ? ` by #${r.by}` : ""}` : `Broke something${r.by != null ? `, fixed by #${r.by}` : ""}`}</span>
          <span>{nameOf(b, r.user)}</span>
          <time title={when(r.at)}>{ago(r.at)}</time>
        </a>
      </li>
    ))}
  </ul>
);

/* ---------- Sessions that went wrong ---------- */

const WRONG = 10;
type Wrong = { id: string; title: string; asked_at: number; user?: string; repo?: string | null };

/** The newest sessions that went wrong, each opening its trace. */
function WentWrong({ sel, b, days }: { sel: Selection; b: Book; days: number }) {
  const [got, setGot] = useState<{ days: number; rows?: Wrong[]; more?: boolean } | null>(null);
  const [n, setN] = useState(0);
  useEffect(() => {
    let live = true;
    browse<{ of?: string; rows: Wrong[]; next: string | null }>(
      { op: "agent_sessions", whose: "all", days, outcome: "went_wrong", automated: false, limit: WRONG },
      sel,
    ).then(
      // A server from before `whose` lists the reader's own, whatever was asked.
      (a) => live && setGot(a.of === "everyone" ? { days, rows: a.rows, more: !!a.next } : { days }),
      () => live && setGot({ days }),
    );
    return () => {
      live = false;
    };
  }, [sel, days, n]);
  if (got?.days !== days) return <p className="tu-none">Reading the sessions…</p>;
  if (!got.rows)
    return (
      <p className="tu-none">
        The sessions couldn&apos;t be read.{" "}
        <button type="button" className="tu-link tu-under" onClick={() => setN(n + 1)}>
          Try again
        </button>
      </p>
    );
  if (!got.rows.length) return <p className="tu-none">None went wrong in this period.</p>;
  return (
    <>
      <ul className="tu-undone tu-wrong">
        {got.rows.map((r) => (
          <li key={r.id}>
            <a href={traceOf(r.id)}>
              <b>{r.title || "(no request)"}</b>
              <span>{r.repo?.split("/").pop() ?? ""}</span>
              <span>{r.user ? nameOf(b, r.user) : ""}</span>
              <time title={when(r.asked_at)}>{ago(r.asked_at)}</time>
            </a>
          </li>
        ))}
      </ul>
      {got.more && (
        <a className="tu-all" href={`#/sessions?${new URLSearchParams({ show: "all", outcome: "went_wrong", days: String(days) })}`}>
          See them all in Traces
        </a>
      )}
    </>
  );
}

/* ---------- The panel ---------- */

/** The window in equal steps, oldest first: its days, or for a longer one every five, as a week would leave a short
 * step at one end that reads as a drop. */
function stepsOf(days: number): { size: number; steps: { from: number; to: number }[] } {
  const size = days <= 14 ? 1 : 5;
  const steps: { from: number; to: number }[] = [];
  for (let to = days; to > 0; to -= size) steps.unshift({ from: Math.max(0, to - size), to });
  return { size, steps };
}

type Line = { key: string; name: string; s: Side; href?: string; go?: () => void };

export function WorkDetail({
  id,
  sel,
  b,
  before,
  f,
  v,
  now,
  was,
  onClose,
}: {
  id: Work;
  sel: Selection;
  b: Book;
  before?: Book;
  f: Filter;
  v: View;
  now: Side;
  /** The period before, where it can be told. */
  was?: Side;
  onClose: () => void;
}) {
  const well = id === "well";
  const m = metric("well");
  const unsplit = !well && prsUnsplit(b.people, f);
  // GitHub's are each closed pull request on the day it closed; else they are the sessions', on the day the first began.
  const github = b.prsFrom === "github";
  const { size, steps } = useMemo(() => stepsOf(b.days), [b.days]);
  const points = useMemo(
    () => steps.map((x) => ({ ...x, s: sideOf("", b.people, { ...f, from: x.from, to: x.to }, b) })),
    [steps, b, f],
  );
  const people = useMemo<Line[]>(
    () => b.people.map((p) => ({ key: p.user, name: p.name, s: sideOf(p.name, [p], f, b), href: usageLink(p.user) })),
    [b, f],
  );
  const repos = useMemo<Line[]>(
    () =>
      b.names.repo.flatMap((name, i) =>
        f.repo != null && f.repo !== i ? [] : [{ key: name, name, s: sideOf(name, b.people, { ...f, repo: i }, b), go: () => v.narrow("repo", name) }],
      ),
    [b, f, v],
  );
  const undone = useUndone(sel, b, v.days);

  const facts = (s: Side) => {
    const x = s.facts!;
    return {
      of: x.sessions_with_outcome,
      well: x.sessions_went_well,
      wrong: x.sessions_with_outcome - x.sessions_went_well,
      merged: x.prs_merged,
      undone: Math.max(0, x.prs_merged - x.prs_kept),
      closed: Math.max(0, x.prs_finished - x.prs_merged),
    };
  };
  const t = facts(now);
  // Pull requests counted from GitHub in one period and from the sessions in the other don't compare.
  const t0 = was && (well || before?.prsFrom === b.prsFrom) ? facts(was) : undefined;
  const rate = (x: { of: number; well: number }) => (x.of >= RATE_MIN ? x.well / x.of : null);
  const [r, r0] = [rate(t), t0 ? rate(t0) : null];
  // Between the two as they are shown, or 74% to 64% could read as 9 points.
  const moved = well ? (r != null && r0 != null ? Math.round(100 * r) - Math.round(100 * r0) : null) : t0 && !unsplit ? t.merged - t0.merged : null;
  const change =
    moved == null
      ? "—"
      : moved === 0
        ? "No change"
        : `${moved > 0 ? "+" : "−"}${n0(Math.abs(moved))}${well ? ` ${Math.abs(moved) === 1 ? "point" : "points"}` : ""}`;
  // More merged isn't better work by itself, so only the rate is called good or bad.
  const tone = !well || !moved ? "" : moved > 0 ? "good" : "bad";
  const title = well ? m.name : "PRs merged";
  const span = (x: { from: number; to: number }) => (x.to - x.from === 1 ? dayName(b, x.from) : `${dayName(b, x.from)} – ${dayName(b, x.to - 1)}`);
  const by = size === 1 ? "day" : `${size} days`;
  const allSessions = Object.keys(v.on).length > 0 ? `All sessions, ${v.days} days` : `Last ${v.days} days`;

  const lines = (rows: Line[], head: string) => {
    const some = rows.filter((x) => (well ? facts(x.s).of : facts(x.s).merged + facts(x.s).closed) > 0);
    if (!some.length) return <p className="tu-none">Nothing in this view.</p>;
    const name = {
      id: "name",
      head,
      by: (x: Line) => x.name.toLowerCase(),
      cell: (x: Line) =>
        x.href ? (
          <a className="tu-open-name" href={x.href}>
            {x.name}
          </a>
        ) : (
          <button type="button" className="tu-open-name" aria-pressed={f.repo != null} title={f.repo != null ? "Show every repo" : `Show ${x.name} alone`} onClick={x.go}>
            {x.name}
          </button>
        ),
    };
    const num = (colId: string, colHead: string, of: (x: ReturnType<typeof facts>) => number) => ({
      id: colId,
      head: colHead,
      num: true,
      by: (x: Line) => of(facts(x.s)),
      cell: (x: Line) => n0(of(facts(x.s))),
    });
    return (
      <Table<Line>
        label={`${title} by ${head.toLowerCase()}`}
        rows={some}
        sort={well ? "wrong" : "merged"}
        rowKey={(x) => x.key}
        cols={
          well
            ? [
                name,
                num("of", "With an outcome", (x) => x.of),
                num("wrong", "Went wrong", (x) => x.wrong),
                {
                  id: "rate",
                  head: "Went well",
                  num: true,
                  by: (x) => rate(facts(x.s)) ?? -1,
                  cell: (x) => {
                    const y = rate(facts(x.s));
                    return y == null ? <Dash /> : pc(y);
                  },
                },
              ]
            : [name, num("merged", "Merged", (x) => x.merged), num("undone", "Undone later", (x) => x.undone), num("closed", "Closed unmerged", (x) => x.closed)]
        }
      />
    );
  };

  return (
    <div className="studio ap lr ad trc tu-detail">
      <MetricPanel label="Did the work land?" onClose={onClose}>
        <article className="tov-detail">
          <header className="tr-head">
            <div className="tr-head-top">
              <h1 className="tr-title tov-detail-title">{title}</h1>
              {!!moved && (
                <div className="tr-head-pills">
                  <span className={`tov-pill-verdict ${tone}`}>{change}</span>
                </div>
              )}
            </div>
            <p className="tr-prompt">{well ? `${m.what} Higher is better.` : github ? MERGED_GITHUB : "Pull requests merged that an agent session opened or pushed to."}</p>
            <div className="tr-meta">
              <span>Last {v.days} days</span>
              {Object.values(v.on).map((name) => (
                <span key={name}>{name}</span>
              ))}
            </div>
            {f.model != null && <p className="ap-muted ap-small">A session can use several models, so this isn&apos;t split by one.</p>}
          </header>
          {unsplit ? (
            <p className="tu-none">Some pull requests can&apos;t be told by agent, so they aren&apos;t counted for one alone. Choose all agents to see them.</p>
          ) : (
            <>
              <section className="tr-card" aria-labelledby="tu-w-sum">
                <div className="tr-card-head">
                  <h2 id="tu-w-sum">Against the {v.days} days before</h2>
                </div>
                <div className="tov-sum">
                  <div>
                    <span className="tov-ab-name">Last {v.days} days</span>
                    <b>{well ? (r == null ? "—" : pc(r)) : n0(t.merged)}</b>
                    <small className="ap-muted">{well ? `${n0(t.well)} of ${n0(t.of)} sessions with an outcome` : `${n0(t.undone)} undone later`}</small>
                  </div>
                  <div>
                    <span className="tov-ab-name">Before</span>
                    <b>{!t0 ? "—" : well ? (r0 == null ? "—" : pc(r0)) : n0(t0.merged)}</b>
                    <small className="ap-muted">
                      {!t0 ? "Can't be compared" : well ? `${n0(t0.well)} of ${n0(t0.of)} sessions with an outcome` : `${n0(t0.undone)} undone later`}
                    </small>
                  </div>
                  <div className={tone}>
                    <span className="tov-ab-name">Change</span>
                    <b>{change}</b>
                  </div>
                </div>
              </section>
              <section className="tr-card" aria-labelledby="tu-w-trend">
                <div className="tr-card-head">
                  <h2 id="tu-w-trend">By {by}</h2>
                </div>
                {!well && !github && (
                  <p className="ap-muted ap-small tov-lede">Each is on the day its first session began, not the day it merged, so the newest can still go up.</p>
                )}
                <TrendChart
                  unit={well ? "% of sessions with an outcome that went well" : "Pull requests merged"}
                  labels={points.map((x) => dayName(b, x.from))}
                  show={well ? pc : n0}
                  of={well ? "sessions" : "finished"}
                  lines={[
                    {
                      name: title,
                      cls: "served",
                      values: points.map((x) => (well ? rate(facts(x.s)) : facts(x.s).merged)),
                      sessions: points.map((x) => (well ? facts(x.s).of : facts(x.s).merged + facts(x.s).closed)),
                    },
                  ]}
                />
                <PartsTable
                  head={well ? [size === 1 ? "Day" : "Days", "With an outcome", "Went wrong", "Went well"] : [size === 1 ? "Day" : "Days", "Merged", "Undone later", "Closed unmerged"]}
                  rows={points.map((x) => {
                    const y = facts(x.s);
                    const share = rate(y);
                    return well
                      ? [span(x), n0(y.of), n0(y.wrong), share == null ? "—" : pc(share)]
                      : [span(x), n0(y.merged), n0(y.undone), n0(y.closed)];
                  })}
                />
              </section>
              <section className="tr-card" aria-labelledby="tu-w-people">
                <div className="tr-card-head">
                  <h2 id="tu-w-people">By person</h2>
                </div>
                {!well && <p className="ap-muted ap-small tov-lede">A pull request several people worked on counts for each of them, so these can add up to more than the total.</p>}
                {lines(people, "Person")}
              </section>
              <section className="tr-card" aria-labelledby="tu-w-repos">
                <div className="tr-card-head">
                  <h2 id="tu-w-repos">By repo</h2>
                </div>
                {lines(repos, "Repo")}
              </section>
              {b.of === "everyone" && (well || undone.length > 0) && (
                <section className="tr-card" aria-labelledby="tu-w-list">
                  <div className="tr-card-head">
                    <h2 id="tu-w-list">{well ? "Newest sessions that went wrong" : "Reverts and regressions"}</h2>
                    <span className="tu-aside">{allSessions}</span>
                  </div>
                  {well ? <WentWrong sel={sel} b={b} days={v.days} /> : <UndoneList b={b} rows={undone} />}
                </section>
              )}
              {well && (
                <section className="tr-card" aria-labelledby="tu-w-how">
                  <div className="tr-card-head">
                    <h2 id="tu-w-how">How it&apos;s counted</h2>
                  </div>
                  <p className="ap-muted ap-small tov-lede">{m.how}</p>
                </section>
              )}
            </>
          )}
        </article>
      </MetricPanel>
    </div>
  );
}
