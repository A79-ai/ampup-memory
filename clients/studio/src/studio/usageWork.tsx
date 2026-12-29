// How the work went, in full: the panel "Sessions", "Went well" and "PRs merged" open in from Usage (TeamUsage.tsx), one
// layout for the three: the figure, its days split by person, repo or agent, what is behind it, everyone's own, and the
// counts it is worked out from. All of it is the page's own answer (usageData.ts), so it follows the page's period and
// filters; only Went well reads more for the panel: the sessions behind its figure.
import { useEffect, useMemo, useRef, useState } from "react";
import { browse } from "../memory/api";
import { ago, when } from "../memory/format";
import { InfoTip } from "../memory/InfoTip";
import type { Selection } from "../memory/types";
import { WentChip } from "./sessionTable";
import { redact } from "./traceTable";
import type { AgentRow, Totals } from "./traceStats";
import { countsOf, DayChart, Face, metric, n0, pc, Ranked, type Bar } from "./usageCharts";
import { prsIn, prsUnsplit, RATE_MIN, runsOf, usageLink, type Book, type Filter, type Side, type View } from "./usageData";
import { MetricPanel, PartsTable, Table } from "./usageMemory";

/** The panels, in the order its arrows step through them. */
const WORKS = ["sessions", "well", "merged"] as const;
export type Work = (typeof WORKS)[number];
export const isWork = (id: string): id is Work => (WORKS as readonly string[]).includes(id);

/** What PRs merged counts where the pull requests are GitHub's. */
export const MERGED_GITHUB = "Pull requests these people wrote that were merged, with an agent or without.";
const MERGED = "Pull requests merged that an agent session opened or pushed to. One that several sessions touched counts once.";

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

/* ---------- Worth a look ---------- */

/** Something well outside the rest of the team's, and what to do about it; `of`, the panel it is about. */
export type Look = { tone: "bad" | "warn"; big: string; title: string; text: string; act: string; go: () => void; of?: Work };
export const LookList = ({ looks }: { looks: Look[] }) => (
  <ul className="tu-looks">
    {looks.map((w) => (
      <li key={w.title}>
        <button type="button" onClick={w.go}>
          <b className={`tu-${w.tone}`}>{w.big}</b>
          <span>
            <strong>{w.title}</strong>
            <span>{w.text}</span>
            <em>{w.act} →</em>
          </span>
        </button>
      </li>
    ))}
  </ul>
);

/* ---------- The sessions behind Went well ---------- */

const OUTCOMES = [
  ["went_well", "Went well", true],
  ["went_wrong", "Went wrong", false],
  ["none", "No outcome yet", null],
] as const;
type Outcome = (typeof OUTCOMES)[number][0];
/** How many of them show at first, and how many more each time. */
const SHOWN = 8;

/** The newest sessions of one outcome, each with what settled it; `counts`, how many of each the panel counts. An org
 * admin's alone, as the server lists everyone's to no one else. */
function Behind({ sel, b, f, days, counts }: { sel: Selection; b: Book; f: Filter; days: number; counts: Record<Outcome, number> }) {
  const [outcome, setOutcome] = useState<Outcome>("went_well");
  const [most, setMost] = useState(SHOWN);
  const [n, setN] = useState(0);
  // The server narrows by neither repo nor every name of an agent, so a narrowed list is picked from its largest page.
  const narrowed = f.repo != null || f.harness != null;
  const limit = narrowed ? 200 : 50;
  const key = `${days} ${outcome} ${limit}`;
  const [got, setGot] = useState<{ key: string; sel: Selection; rows?: AgentRow[]; all?: number } | null>(null);
  useEffect(() => {
    let live = true;
    browse<{ of?: string; rows: AgentRow[]; totals: Totals }>({ op: "agent_sessions", whose: "all", days, limit, automated: false, outcome }, sel).then(
      (a) => live && setGot({ key, sel, ...(a.of === "everyone" && { rows: a.rows, all: a.totals.sessions }) }),
      () => live && setGot({ key, sel }),
    );
    return () => {
      live = false;
    };
  }, [sel, days, limit, outcome, key, n]);
  const read = got?.key === key && got.sel === sel ? got : null;
  const rows = read?.rows?.filter((r) => {
    const at = b.placeOf(r.repo, r.harness);
    return at && (f.repo == null || at.repo === f.repo) && (f.harness == null || at.harness === f.harness);
  });
  const shown = rows?.slice(0, most) ?? [];
  const [, name, went] = OUTCOMES.find(([o]) => o === outcome)!;
  return (
    <>
      <div className="tu-wd-h">
        <h3>The sessions behind it</h3>
        {shown.length > 0 && (
          <small>
            {n0(shown.length)} of {n0(counts[outcome])} shown, newest first
          </small>
        )}
      </div>
      <p className="tu-wd-note">
        What became of a session&apos;s pull requests settles it first, then the person&apos;s rating, then how they answered its requests.
      </p>
      <div className="tu-wd-pick" role="group" aria-label="Show sessions by outcome">
        {OUTCOMES.map(([o, label]) => (
          <button
            key={o}
            type="button"
            aria-pressed={o === outcome}
            onClick={() => {
              setOutcome(o);
              setMost(SHOWN);
            }}
          >
            <i className={`tu-wd-${o}`} />
            {label} <b>{n0(counts[o])}</b>
          </button>
        ))}
      </div>
      {!read ? (
        <p className="tu-none">Reading the sessions…</p>
      ) : !rows ? (
        <p className="tu-none">
          The sessions couldn&apos;t be read.{" "}
          <button
            type="button"
            className="tu-link tu-under"
            onClick={() => {
              setGot(null);
              setN(n + 1);
            }}
          >
            Try again
          </button>
        </p>
      ) : !rows.length ? (
        <p className="tu-none">{counts[outcome] ? (outcome === "none" ? "They are all still running." : "None of the newest sessions are in this view.") : "None in this period."}</p>
      ) : (
        <div className="tu-wd-behind">
          <Table
            label={`Sessions: ${name}`}
            sort=""
            rows={shown}
            rowKey={(r) => r.id}
            onRow={(r) => {
              location.hash = traceOf(r.id);
            }}
            cols={[
              {
                id: "t",
                head: "Session",
                cell: (r) => (
                  <a href={traceOf(r.id)} title={redact(r.title)} onClick={(e) => e.stopPropagation()}>
                    {redact(r.title || "(no request)")}
                  </a>
                ),
              },
              { id: "p", head: "Person", cell: (r) => nameOf(b, r.user ?? "") },
              { id: "w", head: "When", cell: (r) => <time title={when(r.asked_at)}>{ago(r.asked_at)}</time> },
              { id: "o", head: "Outcome", cell: () => (went == null ? "None yet" : <WentChip went={went} />) },
              { id: "b", head: "Settled by", cell: (r) => <small>{r.outcome_by ? r.outcome_by[0]!.toUpperCase() + r.outcome_by.slice(1) : "Not settled yet"}</small> },
            ]}
          />
        </div>
      )}
      {outcome === "none" && shown.length > 0 && <p className="tu-wd-note">Sessions still running count here but aren&apos;t listed.</p>}
      {narrowed
        ? rows &&
          rows.length > most && (
            <button type="button" className="tu-wd-link" onClick={() => setMost(most + SHOWN)}>
              Show more
            </button>
          )
        : !!read?.all && (
            <a className="tu-wd-link" href={`#/sessions?${new URLSearchParams({ show: "all", outcome, days: String(days) })}`}>
              Show all {n0(read.all)} in Traces
            </a>
          )}
    </>
  );
}

/* ---------- The panel ---------- */

type By = "person" | "repo" | "harness";
const BYS: [By, string][] = [
  ["person", "Person"],
  ["repo", "Repo"],
  ["harness", "Agent"],
];
/** A day's sessions of one person in one repo and agent, or one pull request: what the panel counts (`v`), and for a rate,
 * of how many. */
type Cell = { day: number; person: number; repo: number; harness: number; v: number; of: number };
const add = (xs: Cell[], k: "v" | "of") => xs.reduce((a, x) => a + x[k], 0);

const Chevron = ({ d }: { d: string }) => (
  <svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
    <path d={d} />
  </svg>
);

export function WorkDetail({
  id,
  sel,
  b,
  before,
  f,
  v,
  now,
  was,
  looks,
  kinds,
  onOpen,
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
  looks: Look[];
  kinds: Bar[];
  /** Another of the panels, or none. */
  onOpen: (id: Work | null) => void;
}) {
  const [by, setBy] = useState<By>("person");
  const top = useRef<HTMLElement>(null);
  useEffect(() => {
    top.current?.closest(".tov-panel")?.scrollTo(0, 0);
  }, [id]);
  const well = id === "well";
  const merged = id === "merged";
  const unsplit = merged && prsUnsplit(b.people, f);
  // GitHub's are each closed pull request, under who wrote it; else they are the sessions', open ones too.
  const github = b.prsFrom === "github";
  const prs = useMemo(() => prsIn(b.people, f), [b, f]);
  const cells = useMemo<Cell[]>(
    () =>
      merged
        ? prs.map((r) => ({ ...r, v: r.merged ? 1 : 0, of: 1 }))
        : b.people.flatMap((p) => runsOf(p, f).map((r) => ({ day: r.day, person: p.i, repo: r.repo, harness: r.harness, v: well ? r.wentWell : r.sessions, of: r.withOutcome }))),
    [b, f, merged, well, prs],
  );
  const name = (c: Cell, d: By) => (d === "person" ? b.people[c.person]!.name : (b.names[d][c[d]] ?? "No agent known"));
  const t = now.facts!;
  const t0 = was?.facts;
  const rate = (a: number, of: number) => (of >= RATE_MIN ? a / of : null);
  const r = rate(t.sessions_went_well, t.sessions_with_outcome);
  const people = new Set(cells.filter((c) => c.v).map((c) => c.person)).size;

  // Against the period before: pull requests counted from GitHub in one and from the sessions in the other don't compare.
  const change = (() => {
    if (!t0 || unsplit || (merged && before?.prsFrom !== b.prsFrom)) return null;
    const r0 = rate(t0.sessions_went_well, t0.sessions_with_outcome);
    const [x, y] = well ? [r, r0] : merged ? [t.prs_merged, t0.prs_merged] : [t.sessions, t0.sessions];
    if (x == null || y == null || (!well && !y)) return null;
    // Between the two rates as they are shown, or 74% to 64% could read as 9 points.
    const d = well ? Math.round(100 * x) - Math.round(100 * y) : Math.round(100 * (x / y - 1));
    if (!d) return { say: `Same as the ${v.days} days before`, tone: "" };
    const size = `${n0(Math.abs(d))}${well ? (Math.abs(d) === 1 ? " point" : " points") : "%"}`;
    // More sessions is neither good nor bad.
    return { say: `${d > 0 ? "▲" : "▼"} ${size} on the ${v.days} days before`, tone: id === "sessions" ? "" : d > 0 ? "good" : "bad" };
  })();

  const each = (d: By) => {
    const m = new Map<string, Cell[]>();
    for (const c of cells) m.set(name(c, d), [...(m.get(name(c, d)) ?? []), c]);
    return [...m];
  };
  const counts = (d: By): Bar[] => each(d).map(([k, xs]) => ({ name: k, v: add(xs, "v") }));
  const no = t.sessions - t.sessions_with_outcome;
  const outcomes: [string, number][] = [
    ["Went well", t.sessions_went_well],
    ["Went wrong", t.sessions_with_outcome - t.sessions_went_well],
    ["No outcome yet", no],
  ];
  const settled: string[][] = [["With an outcome", n0(t.sessions_with_outcome)], ...outcomes.map(([k, x]) => [k, n0(x)])];
  const kept = rate(t.prs_kept, t.prs_finished);
  const s1 = (x: number, one: string, many = `${one}s`) => `${n0(x)} ${x === 1 ? one : many}`;
  const landed = (state: string) => prs.filter((x) => x.state === state).length;

  const it = {
    sessions: {
      name: "Sessions",
      says: "Conversations with an agent that a person started. One picked up again later is the same session.",
      how: `${s1(t.sessions, "session")} by ${s1(people, "person", "people")} in the last ${v.days} days.${b.scripts ? ` Sessions opened by scripts and test runs are left out: ${n0(b.scripts)} in this period, before any filter.` : ""}`,
      big: n0(t.sessions),
      sub: `by ${s1(people, "person", "people")}`,
      chart: "Sessions by day",
      told: (x: number) => s1(x, "session"),
      lists: [
        { name: "Agents", rows: counts("harness") },
        { name: "Repos", rows: counts("repo") },
        ...(kinds.length ? [{ name: "Kinds of task", note: `Every session, ${v.days} days`, rows: kinds, most: 9 }] : []),
      ],
      value: "Sessions",
      beside: "Went well",
      note: "Select a row to open them",
      counts: [...settled, ...(b.scripts && !Object.keys(v.on).length ? [["Opened by scripts and test runs, not counted", n0(b.scripts)]] : [])],
    },
    well: {
      name: metric("well").name,
      says: "How often a session's work went well, out of the sessions with an outcome.",
      how: `${n0(t.sessions_went_well)} of ${s1(t.sessions_with_outcome, "session")} with an outcome went well; ${n0(no)} ${no === 1 ? "has" : "have"} no outcome yet. ${metric("well").how} An AI model reads their replies to tell which. With none of these, a grade from the program that ran the session decides.`,
      big: r == null ? "Too few" : pc(r),
      sub: `${n0(t.sessions_went_well)} of ${s1(t.sessions_with_outcome, "session")} with an outcome`,
      chart: "Sessions that went well, by day",
      told: (x: number) => `${n0(x)} went well`,
      lists: [],
      value: "Went well",
      beside: "Counted over",
      note: `Fewer than ${RATE_MIN} with an outcome reads "Too few"`,
      counts: null,
    },
    merged: {
      name: "PRs merged",
      says: github ? MERGED_GITHUB : MERGED,
      how: `${n0(t.prs_merged)} merged of ${n0(prs.length)} ${github ? "merged or closed" : "opened or pushed to"}. ${n0(t.prs_kept)} of the ${n0(t.prs_finished)} merged or closed were kept: not reverted, and not found to break something a later one fixed.${github ? "" : " One that two people touched is counted for the first of them. Each is on the day its first session began, not the day it merged."}`,
      big: n0(t.prs_merged),
      sub: kept == null ? "too few to say how many were kept" : `kept, not undone: ${pc(kept)}`,
      chart: "PRs merged by day",
      told: (x: number) => `${n0(x)} merged`,
      lists: [
        { name: "Repos", rows: counts("repo") },
        { name: "Agents", rows: counts("harness") },
      ],
      value: "PRs merged",
      beside: "Kept, not undone",
      note: "Select a row to open them",
      counts: [
        ...(github ? [] : [["Opened or pushed to", n0(prs.length)]]),
        ["Merged", n0(t.prs_merged)],
        ["Merged or closed", n0(t.prs_finished)],
        ["Of those, kept and not undone", n0(t.prs_kept)],
        ["CI green first time", `${n0(t.prs_ci_green)} of ${n0(t.prs_ci_known)} that reported it`],
        ["Review rounds", `${n0(t.change_requests)} over ${s1(t.prs_reviews_known, "PR")} that reported reviews`],
        ["Reverted", n0(landed("reverted"))],
        ["Caused a regression", n0(landed("regression"))],
      ],
    },
  }[id];
  const lists: { name: string; note?: string; rows: Bar[]; most?: number }[] = it.lists;

  const rows = b.people
    .map((p) => {
      const xs = cells.filter((c) => c.person === p.i);
      const [x, of] = [add(xs, "v"), add(xs, "of")];
      if (!xs.length) return null;
      const share = rate(x, of);
      if (well) return { p, v: share, say: share == null ? "Too few" : pc(share), beside: `${n0(x)} of ${n0(of)} with an outcome` };
      if (!merged) {
        const went = rate(runsOf(p, f).reduce((a, q) => a + q.wentWell, 0), of);
        return { p, v: x, say: n0(x), beside: went == null ? "too few with an outcome" : `${pc(went)} went well` };
      }
      const mine = prs.filter((q) => q.person === p.i);
      const done = mine.filter((q) => q.state !== "open").length;
      const k = rate(mine.filter((q) => q.state === "merged").length, done);
      return { p, v: x, say: n0(x), beside: k == null ? `${n0(mine.length)} ${github ? "merged or closed" : "opened"}` : `kept ${pc(k)}` };
    })
    .filter((x) => x != null)
    .sort((x, y) => (y.v ?? -1) - (x.v ?? -1));

  const step = (d: number) => onOpen(WORKS[(WORKS.indexOf(id) + d + WORKS.length) % WORKS.length]!);
  const mine = Object.keys(v.on).length ? [] : looks.filter((x) => x.of === id);
  // Went well's people open on their sessions that did, where the reader may list them; the others', on their own page.
  const linkOf = (user: string) =>
    well && b.of === "everyone" ? `#/sessions?${new URLSearchParams({ show: "all", user, outcome: "went_well", days: String(v.days) })}` : usageLink(user);
  return (
    <div className="studio ap lr ad trc tu-detail">
      <MetricPanel
        onClose={() => onOpen(null)}
        tools={
          <>
            <InfoTip label="What this is and how it's counted">
              <span className="tu-how">
                <b>What it is</b>
                <span>{it.says}</span>
                <b>How it&apos;s counted</b>
                <span>{it.how}</span>
              </span>
            </InfoTip>
            <button type="button" className="tov-panel-x" aria-label="Previous" title="Previous" onClick={() => step(-1)}>
              <Chevron d="M4 10l4-4 4 4" />
            </button>
            <button type="button" className="tov-panel-x" aria-label="Next" title="Next" onClick={() => step(1)}>
              <Chevron d="M4 6l4 4 4-4" />
            </button>
          </>
        }
      >
        <article className="tu-wd" ref={top} aria-label={it.name}>
          <header>
            <div className="tu-wd-h">
              <h2>{it.name}</h2>
              {change && <span className={`tov-pill-verdict ${change.tone}`}>{change.say}</span>}
            </div>
            <p>{it.says}</p>
            {!unsplit && (
              <div className="tu-wd-big">
                <b>{it.big}</b>
                <span>{it.sub}</span>
              </div>
            )}
            {Object.keys(v.on).length > 0 && <p className="tu-wd-note">Narrowed to {Object.values(v.on).join(", ")}.</p>}
            {f.model != null && <p className="tu-wd-note">Sessions and pull requests can&apos;t be split by model, so this shows every model.</p>}
          </header>
          {unsplit ? (
            <section>
              <p className="tu-none">Some pull requests can&apos;t be told by agent, so they aren&apos;t counted for one alone. Choose all agents to see them.</p>
            </section>
          ) : (
            <>
              <section>
                <div className="tu-wd-h">
                  <h3>{it.chart}</h3>
                  <div className="tu-wd-by">
                    By
                    <div className="ap-seg" role="group" aria-label="Split by">
                      {BYS.map(([d, label]) => (
                        <button key={d} type="button" aria-pressed={by === d} className={by === d ? "on" : ""} onClick={() => setBy(d)}>
                          {label}
                        </button>
                      ))}
                    </div>
                  </div>
                </div>
                <DayChart key={id} b={b} series={countsOf(cells.map((c) => ({ day: c.day, name: name(c, by), v: c.v })), b.days)} told={it.told} />
              </section>
              {lists.length > 0 && (
                <section className="tu-wd-lists">
                  {lists.map((l) => (
                    <div key={l.name}>
                      <div className="tu-wd-h">
                        <h3>{l.name}</h3>
                        {l.note && <small>{l.note}</small>}
                      </div>
                      <Ranked key={id} rows={l.rows.map((x) => ({ ...x, colour: "var(--muted)" }))} say={n0} most={l.most} />
                    </div>
                  ))}
                </section>
              )}
              {mine.length > 0 && (
                <section>
                  <h3>Worth a look</h3>
                  <LookList
                    looks={mine.map((x) => ({
                      ...x,
                      go: () => {
                        onOpen(null);
                        x.go();
                      },
                    }))}
                  />
                </section>
              )}
              {well && b.of === "everyone" && (
                <section>
                  <Behind sel={sel} b={b} f={f} days={v.days} counts={{ went_well: outcomes[0]![1], went_wrong: outcomes[1]![1], none: no }} />
                </section>
              )}
              <section>
                <div className="tu-wd-h">
                  <h3>By person</h3>
                  <small>{it.note}</small>
                </div>
                {rows.length ? (
                  <Table
                    label={`${it.name} by person`}
                    sort=""
                    rows={rows}
                    rowKey={(x) => x.p.user}
                    onRow={(x) => {
                      location.hash = linkOf(x.p.user);
                    }}
                    cols={[
                      {
                        id: "p",
                        head: "Person",
                        cell: (x) => (
                          <a className="tu-wd-who" href={linkOf(x.p.user)} onClick={(e) => e.stopPropagation()}>
                            <Face p={x.p} />
                            {x.p.name}
                          </a>
                        ),
                      },
                      { id: "v", head: it.value, num: true, cell: (x) => <b className={x.v == null ? "tu-few" : ""}>{x.say}</b> },
                      { id: "s", head: it.beside, num: true, cell: (x) => <small>{x.beside}</small> },
                    ]}
                  />
                ) : (
                  <p className="tu-none">Nothing in this view.</p>
                )}
              </section>
              {it.counts && (
                <section>
                  <h3>What goes into it</h3>
                  <PartsTable head={["Count", `Last ${v.days} days`]} rows={it.counts} />
                </section>
              )}
            </>
          )}
        </article>
      </MetricPanel>
    </div>
  );
}
