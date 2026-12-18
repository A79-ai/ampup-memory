// Traces' Overview (`#/sessions?show=overview`), an org admin's: the whole team side by side over the window. Tiles,
// then who taught advice that helped other people (`/admin {op: "contributors"}`), each person's usage and PRs
// (`agent_sessions`' `by_person` and `prs`, everyone's), and the sessions whose advice helped others most. Counts
// are shown raw; a rate only past a few sessions. A person's row opens their sessions in Traces; a session its trace.
import "./traces.css";
import { useEffect, useMemo, useState } from "react";
import { ApiError, errorText } from "../transport";
import { browse, call } from "../memory/api";
import { when } from "../memory/format";
import type { Selection } from "../memory/types";
import {
  count,
  money,
  perSession,
  repeatsPer100,
  type Arm,
  type Named,
  type Rules,
  type Stepped,
  type Totals,
} from "./traceStats";

/** The fewest sessions (or PRs) behind a rate before it is shown: under it, the raw counts alone. */
const RATE_MIN = 5;

type PrSummary = {
  opened: number;
  merged: number;
  closed: number;
  reverted: number;
  standing: number;
  median_hours_to_merge: number | null;
  repos: string[];
  /** Merged PRs whose merge said how many review rounds asked for changes, and those rounds summed. */
  reviewed?: { prs: number; rounds: number };
  /** Merged PRs whose merge said how CI ended on the first push, and those it passed on. */
  ci_first_push?: { prs: number; green: number };
};
type Person = {
  user: string;
  sessions: number;
  priced: number;
  cost_usd: number | null;
  tokens: number;
  turns: number;
  tool_calls: number;
  tool_calls_checked: number;
  tool_errors: number;
  with_outcome: number;
  went_well: number;
  kinds: (Named & { sessions: number })[];
  last_at: number;
  prs: PrSummary;
  stepped_in?: Stepped;
  rules?: Rules;
};
type Revert = {
  repo: string;
  number: number | null;
  branch?: string | null;
  kind: "reverted" | "regression";
  at: number;
  by: number | null;
  user: string;
  session: string;
};
type Sessions = {
  days: number;
  totals: Totals;
  people?: string[] | null;
  by_person?: Person[] | null;
  prs?: (PrSummary & { merged_by_day: number[]; reverts: Revert[] }) | null;
};
type Contributor = {
  user: string;
  imported: boolean;
  taught: number;
  ratified: number;
  served: number;
  helped: number;
  reach: number;
  good: number;
  bad: number;
  helped_merged: number;
};
type Helpful = {
  id: string;
  title: string;
  user: string;
  at: number;
  notes: number;
  helped: number;
  helped_merged: number;
};
type Contributors = {
  map: boolean;
  notes: number;
  notes_from_people: number;
  served_sessions: number;
  helped_sessions: number;
  people: Contributor[];
  top_sessions: Helpful[];
};

/** One read, again when its key changes. */
function useRead<T>(key: string, read: () => Promise<T>) {
  const [got, setGot] = useState<{ key: string; data?: T; error?: unknown } | null>(null);
  const [n, setN] = useState(0);
  useEffect(() => {
    let live = true;
    read().then(
      (data) => live && setGot({ key, data }),
      (error: unknown) => live && setGot({ key, error }),
    );
    return () => {
      live = false;
    };
  }, [key, n]);
  const cur = got?.key === key ? got : null;
  return { data: cur?.data, error: cur?.error, ready: !!cur, retry: () => setN((x) => x + 1) };
}

/** How often, and how many times, the page asks again for an answer the server said it is still working out. */
const ASK_AGAIN_MS = 3000;
const ASK_AGAIN_TIMES = 40;

/**
 * [`useRead`] for a read the server may answer `{working: true}` while it works the answer out (a first read of the
 * contributors since the server started takes many seconds): asked again every few seconds until it answers, at most
 * [`ASK_AGAIN_TIMES`] times, then said to be taking too long. `working`: still being worked out.
 */
function useWorkedOut<T>(key: string, read: () => Promise<T | { working: true }>) {
  const [got, setGot] = useState<{ key: string; data?: T; error?: unknown; working?: boolean } | null>(null);
  const [n, setN] = useState(0);
  useEffect(() => {
    let live = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const ask = (left: number) =>
      read().then(
        (data) => {
          if (!live) return;
          if (!(data && (data as { working?: unknown }).working === true)) return setGot({ key, data: data as T });
          if (left > 0) {
            setGot({ key, working: true });
            timer = setTimeout(() => ask(left - 1), ASK_AGAIN_MS);
          } else {
            setGot({ key, error: new Error("The server is taking longer than usual to work this out.") });
          }
        },
        (error: unknown) => live && setGot({ key, error }),
      );
    ask(ASK_AGAIN_TIMES);
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [key, n]);
  const cur = got?.key === key ? got : null;
  return {
    data: cur?.data,
    error: cur?.error,
    ready: !!cur && !cur.working,
    working: !!cur?.working,
    retry: () => setN((x) => x + 1),
  };
}

const pct = (a: number, b: number) => `${Math.round((100 * a) / b)}%`;
/** A share of `of`, once `of` is at least [`RATE_MIN`]; else the raw counts. */
const rate = (a: number, of: number) =>
  of >= RATE_MIN ? pct(a, of) : of ? <span className="ap-muted">{`${a} of ${of}`}</span> : <Dash />;
/** A credit split between co-teachers: whole where it is. */
const credit = (x: number) => (Number.isInteger(x) ? x.toLocaleString() : x.toFixed(1));
const hours = (h: number) =>
  h < 1 ? `${Math.max(1, Math.round(h * 60))} min` : h < 48 ? `${h < 10 ? h.toFixed(1) : Math.round(h)} h` : `${(h / 24).toFixed(1)} days`;
const prName = (r: { repo: string; number: number | null; branch?: string | null }) =>
  r.number != null ? `${r.repo}#${r.number}` : `${r.repo} (${r.branch ?? "branch"})`;
const day = (us: number) => new Date(us / 1000).toLocaleDateString(undefined, { month: "short", day: "numeric" });

function Dash() {
  return <span className="ap-muted">—</span>;
}

const REPEAT_RULE =
  "two rules match when their content words overlap closely: a TF-IDF cosine of 0.4 or more, as the holdout readout counts them";
const LOOKUP_RULE =
  "A file read, code search, web page or web search the agent made with the same input earlier in the same session: work done twice. Counted by the plugin from the full calls; sessions from older plugins are left out.";

/** One row of the arms' comparison: a figure for sessions given team notes, and for those held out. */
type ArmRow = { id: string; label: string; title: string; cell: (a: Arm) => React.ReactNode };

/** Sessions given team notes against those the holdout withheld them from, figure by figure. */
function Arms({ t }: { t: Totals }) {
  const rows: ArmRow[] = [
    {
      id: "interventions",
      label: "Human interventions per session",
      title: "Corrected requests, interrupts and mid-turn messages; fewer is better",
      cell: (a) => {
        const v = perSession(a.stepped_in, RATE_MIN);
        return v != null ? v.toFixed(2) : <Dash />;
      },
    },
    {
      id: "repeats",
      label: "Repeat-correction rate",
      title: `A standing rule told again after a teammate told it (${REPEAT_RULE}); fewer is better`,
      cell: (a) => {
        const v = repeatsPer100(a.rules, RATE_MIN);
        return v != null && a.rules ? (
          <span title={`${a.rules.repeats} repeats over ${a.rules.sessions} graded sessions, ${a.rules.preventable} preventable`}>
            {v.toFixed(1)}
          </span>
        ) : (
          <Dash />
        );
      },
    },
    {
      id: "spend",
      label: "Cost per session",
      title: "Average spend at list price, over the sessions whose usage was sent and priced",
      cell: (a) => (a.priced && a.priced >= RATE_MIN ? money((a.cost_usd ?? 0) / a.priced) : <Dash />),
    },
    {
      id: "tokens",
      label: "Tokens per session",
      title: "Average tokens (input, cache and output), over the sessions whose usage was sent",
      cell: (a) => (a.with_usage && a.with_usage >= RATE_MIN ? count(Math.round((a.tokens ?? 0) / a.with_usage)) : <Dash />),
    },
    {
      id: "turns",
      label: "Turns to completion",
      title: "Average model calls, over the sessions whose usage was sent",
      cell: (a) => (a.with_usage && a.with_usage >= RATE_MIN ? ((a.turns ?? 0) / a.with_usage).toFixed(1) : <Dash />),
    },
    {
      id: "pr-merged",
      label: "Pull request outcome: merged",
      title: "Of the sessions that opened or pushed to a pull request, those whose pull request merged",
      cell: (a) => (a.prs ? rate(a.prs.merged, a.prs.sessions) : <Dash />),
    },
    {
      id: "pr-kept",
      label: "Pull request outcome: merged without revert",
      title: "Of the sessions whose pull request merged, those never reverted nor found to cause a regression",
      cell: (a) => (a.prs ? rate(a.prs.kept, a.prs.merged) : <Dash />),
    },
    {
      id: "pr-rounds",
      label: "Pull request outcome: review rounds",
      title: "Reviews by people that asked for changes, averaged over the merged pull requests that reported them",
      cell: (a) => (a.prs && a.prs.reviewed >= RATE_MIN ? (a.prs.rounds / a.prs.reviewed).toFixed(1) : <Dash />),
    },
    {
      id: "pr-ci",
      label: "Pull request outcome: CI green on first push",
      title: "Of the merged pull requests that reported it, those whose CI passed on the first push",
      cell: (a) => (a.prs ? rate(a.prs.green, a.prs.ci) : <Dash />),
    },
    {
      id: "lookups",
      label: "Repeated file reads and lookups",
      title: LOOKUP_RULE,
      cell: (a) => (a.stepped_in?.lookups ? rate(a.stepped_in.lookups_again ?? 0, a.stepped_in.lookups) : <Dash />),
    },
  ];
  const applied = t.notes_applied;
  const none: Arm = { sessions: 0, with_outcome: 0, went_well: 0 };
  // Each side's session parts, the unit its rates are over.
  const parts = (a: Arm) => a.stepped_in?.sessions ?? a.sessions;
  const ad = t.advice.among_routed ?? none;
  const ho = t.holdout.among_routed ?? none;
  return (
    <Section
      id="arms"
      title="Team notes vs held out"
      lede={`Only sessions a team note matched: served it when given notes, withheld from it when held out. People's ended sessions, each part of one counted on its own; a rate shows once ${RATE_MIN} sessions are behind it. The weekly holdout readout compares every session by its group instead, so its numbers differ from these.${
        ho.leaked ? ` ${count(ho.leaked)} held-out ${ho.leaked === 1 ? "session was" : "sessions were"} served a team note anyway and ${ho.leaked === 1 ? "is" : "are"} left out.` : ""
      }${ho.sessions || ho.leaked ? "" : " No matched session has been held out yet."}`}
    >
      <Table<ArmRow>
        label="Team notes vs held out"
        rows={rows}
        sort="label"
        rowKey={(r) => r.id}
        cols={[
          { id: "label", head: "", cell: (r) => <span title={r.title}>{r.label}</span> },
          { id: "advice", head: `Given team notes (${count(parts(ad))})`, num: true, cell: (r) => r.cell(ad) },
          { id: "holdout", head: `Held out (${count(parts(ho))})`, num: true, cell: (r) => r.cell(ho) },
        ]}
      />
      {applied && (
        <p className="ap-small ap-muted">
          Share of served notes applied:{" "}
          {applied.judged
            ? `${applied.judged >= RATE_MIN ? pct(applied.applied, applied.judged) : `${applied.applied} of ${applied.judged}`} of the team notes served that the session's judge read: those it saw the agent use.`
            : "no served note judged yet."}
        </p>
      )}
    </Section>
  );
}

/** A table's columns, each sorting by its own figure; the first click on one sorts most first. */
type Col<T> = {
  id: string;
  head: string;
  title?: string;
  num?: boolean;
  cell: (r: T) => React.ReactNode;
  by?: (r: T) => number | string;
};

function Table<T>({
  rows,
  cols,
  sort: first,
  rowKey,
  onRow,
  label,
}: {
  rows: T[];
  cols: Col<T>[];
  /** The column it sorts by at first. */
  sort: string;
  rowKey: (r: T) => string;
  onRow?: (r: T) => void;
  label: string;
}) {
  const [sort, setSort] = useState<{ id: string; desc: boolean }>({ id: first, desc: true });
  const col = cols.find((c) => c.id === sort.id);
  const sorted = useMemo(() => {
    if (!col?.by) return rows;
    const by = col.by;
    return [...rows].sort((a, b) => {
      const x = by(a);
      const y = by(b);
      const c = typeof x === "number" && typeof y === "number" ? x - y : String(x).localeCompare(String(y));
      return sort.desc ? -c : c;
    });
  }, [rows, col, sort.desc]);
  return (
    <div className="tov-scroll">
      <table className="lv-table tov-table" aria-label={label}>
        <thead>
          <tr>
            {cols.map((c) => (
              <th
                key={c.id}
                className={c.num ? "lv-num" : undefined}
                title={c.title}
                aria-sort={sort.id === c.id ? (sort.desc ? "descending" : "ascending") : undefined}
              >
                {c.by ? (
                  <button
                    type="button"
                    className={`tov-sort${sort.id === c.id ? " on" : ""}`}
                    onClick={() => setSort((s) => ({ id: c.id, desc: s.id === c.id ? !s.desc : true }))}
                  >
                    {c.head}
                    {sort.id === c.id ? (sort.desc ? "\u00a0↓" : "\u00a0↑") : ""}
                  </button>
                ) : (
                  c.head
                )}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {sorted.map((r) => (
            <tr
              key={rowKey(r)}
              className={onRow ? "tov-row" : undefined}
              onClick={onRow ? () => onRow(r) : undefined}
            >
              {cols.map((c) => (
                <td key={c.id} className={c.num ? "lv-num trs-mono" : undefined}>
                  {c.cell(r)}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

/** A person's name, as a link to their sessions in Traces. */
function PersonLink({ user, onUser }: { user: string; onUser?: (u: string) => void }) {
  if (!onUser) return <span className="tov-who">{user}</span>;
  return (
    <button
      type="button"
      className="ap-link tov-who"
      title={`${user}'s sessions`}
      onClick={(e) => {
        e.stopPropagation();
        onUser(user);
      }}
    >
      {user}
    </button>
  );
}

function Section({ id, title, lede, children }: { id: string; title: string; lede?: string; children: React.ReactNode }) {
  return (
    <section className="tov-sec" aria-labelledby={`tov-${id}`}>
      <h2 id={`tov-${id}`}>{title}</h2>
      {lede && <p className="ap-muted ap-small tov-lede">{lede}</p>}
      {children}
    </section>
  );
}

export function TeamOverview({
  sel,
  days,
  started,
  q,
  onUser,
  onTrace,
}: {
  sel: Selection;
  days: number;
  /** Who started the sessions counted: a person (``), a script (`script`), or either (`all`). */
  started: string;
  /** The search: people (and sessions) whose name holds it. */
  q: string;
  /** Opens a person's sessions in Traces. */
  onUser: (user: string) => void;
  /** Opens a session's trace. */
  onTrace: (id: string) => void;
}) {
  const scope = JSON.stringify([sel.org, sel.team, sel.branch]);
  const sessions = useRead<Sessions>(`${scope}:${days}:${started}`, () =>
    browse<Sessions>(
      {
        op: "agent_sessions",
        whose: "all",
        days,
        limit: 1,
        ...(started === "all" ? {} : { automated: started === "script" }),
      },
      sel,
    ),
  );
  // Not waited on: a first read the server hasn't kept takes many seconds, so it answers `working` and is asked again.
  const contrib = useWorkedOut<Contributors>(`${scope}:${days}`, () =>
    call<Contributors | { working: true }>({ org: sel.org, team: sel.team }, "admin", {
      op: "contributors",
      days,
      wait: false,
    }),
  );

  const w = q.trim().toLowerCase();
  const keep = (user: string) => !w || user.toLowerCase().includes(w);
  const people = (sessions.data?.by_person ?? []).filter((p) => keep(p.user));
  const givers = (contrib.data?.people ?? []).filter((p) => keep(p.user));
  const helpful = (contrib.data?.top_sessions ?? []).filter(
    (s) => !w || s.user.toLowerCase().includes(w) || s.title.toLowerCase().includes(w),
  );
  const prs = sessions.data?.prs;
  const reverts = (prs?.reverts ?? []).filter((r) => keep(r.user));

  if (sessions.error) {
    const off = sessions.error instanceof ApiError && /activity/i.test(sessions.error.message);
    return off ? (
      <p className="ap-pad ap-muted">
        Activity is off for this org: admins see no one&rsquo;s sessions. An owner can turn it on in the org&rsquo;s
        settings.
      </p>
    ) : (
      <p className="ap-pad ap-error" role="alert">
        {errorText(sessions.error)}{" "}
        <button className="ap-btn2" onClick={sessions.retry}>
          Try again
        </button>
      </p>
    );
  }
  if (!sessions.ready) return <p className="ap-pad ap-muted">Reading the team&rsquo;s sessions…</p>;
  const s = sessions.data!;
  if (!s.by_person) {
    return (
      <p className="ap-pad ap-muted">
        This server doesn&rsquo;t sum sessions by person yet: the Overview shows once it does.
      </p>
    );
  }
  const t = s.totals;
  const merged = prs?.merged ?? 0;
  const withOutcome = t.with_outcome ?? 0;
  const tiles: [string, string, string, string?][] = [
    ["Sessions", t.sessions.toLocaleString(), `in ${s.days} days`],
    ["People", (s.people?.length ?? 0).toLocaleString(), "active in the window"],
    [
      "Spend",
      t.cost_usd != null ? money(t.cost_usd) : "—",
      t.priced ? `over ${t.priced.toLocaleString()} priced sessions` : "no usage sent yet",
      "At list price, over the sessions whose usage was sent and priced.",
    ],
    [
      "Went well",
      withOutcome >= RATE_MIN ? pct(t.went_well ?? 0, withOutcome) : withOutcome ? `${t.went_well} of ${withOutcome}` : "—",
      withOutcome >= RATE_MIN
        ? `of ${withOutcome.toLocaleString()} with an outcome`
        : withOutcome
          ? "with an outcome; too few for a rate"
          : "no outcome settled yet",
    ],
    ["PRs merged", merged.toLocaleString(), "PRs from agent sessions"],
    [
      "Sessions helped",
      contrib.data ? contrib.data.helped_sessions.toLocaleString() : "—",
      contrib.error ? "couldn't be read" : contrib.working ? "being worked out" : "by a teammate's advice",
      "Sessions in the window a team note helped, learned at least partly from someone else's sessions.",
    ],
    [
      "Reverted",
      (prs?.reverted ?? 0).toLocaleString(),
      "or caused a regression",
    ],
  ];
  // The person stepping in, the rules they told again, and the lookups their agents made twice.
  const st = t.stepped_in;
  const each = perSession(st, RATE_MIN);
  if (st) {
    tiles.splice(4, 0, [
      "Human interventions per session",
      each != null ? each.toFixed(2) : "—",
      each != null ? `over ${st.sessions.toLocaleString()} sessions` : "too few sessions counted yet",
      "Corrected requests, interrupts and messages sent mid-turn, a session, as the holdout readout counts them: each part of a session counted on its own, ungraded ones with no corrected requests." +
        (each != null ? ` Every message after the first: ${(st.followups / st.sessions).toFixed(2)} a session.` : ""),
    ]);
  }
  const ru = t.rules;
  if (ru) {
    const r100 = repeatsPer100(ru, RATE_MIN);
    tiles.splice(5, 0, [
      "Repeat-correction rate",
      r100 != null ? r100.toFixed(1) : "—",
      r100 != null ? `per 100 sessions, over ${ru.sessions.toLocaleString()} graded` : "too few sessions graded yet",
      `A standing rule a person told their agent that a teammate had already told theirs (${REPEAT_RULE}). ` +
        `${ru.rules} rules told, ${ru.repeats} repeats, ${ru.preventable} of them told earlier by at least two others.`,
    ]);
  }
  if (st?.lookups) {
    tiles.splice(ru ? 6 : 5, 0, [
      "Repeated file reads and lookups",
      st.lookups >= RATE_MIN ? pct(st.lookups_again ?? 0, st.lookups) : "—",
      st.lookups >= RATE_MIN ? `of ${count(st.lookups)} lookups were made before` : "too few lookups yet",
      LOOKUP_RULE,
    ]);
  }

  // Reach: the share of sessions given team notes that a team note matched and was served in.
  const adv = t.advice;
  if (adv && adv.routed != null) {
    tiles.splice(tiles.findIndex((x) => x[0] === "Sessions helped"), 0, [
      "Share of sessions served a note",
      adv.sessions >= RATE_MIN ? pct(adv.routed, adv.sessions) : adv.sessions ? `${adv.routed} of ${adv.sessions}` : "—",
      adv.sessions >= RATE_MIN ? `of ${count(adv.sessions)} given team notes` : "too few sessions yet",
      "Of people's ended sessions not held out, the share a team note matched and was served in.",
    ]);
  }

  const noAdvice = contrib.data && contrib.data.notes_from_people === 0;
  const maxDay = Math.max(0, ...(prs?.merged_by_day ?? []));

  return (
    <>
      <dl className="trs-tiles">
        {tiles.map(([label, value, small, title]) => (
          <div key={label} title={title}>
            <dt>{label}</dt>
            <dd>
              <span className="trs-fig">
                <span className="trs-value">{value}</span>
                <small>{small}</small>
              </span>
            </dd>
          </div>
        ))}
      </dl>

      {t.advice && t.holdout && <Arms t={t} />}

      <Section
        id="contrib"
        title="Contributors"
        lede="Whose sessions taught team advice that later helped other people. A note learned from several people's sessions is shared between them, by each one's share of those sessions; a person's own sessions don't count."
      >
        {contrib.error ? (
          <p className="ap-muted">
            {contrib.error instanceof ApiError && contrib.error.status === 400
              ? "This server doesn't credit contributors yet."
              : errorText(contrib.error)}{" "}
            <button className="ap-btn2" onClick={contrib.retry}>
              Try again
            </button>
          </p>
        ) : contrib.working ? (
          <p className="ap-muted">Working out who taught what…</p>
        ) : !contrib.ready ? (
          <p className="ap-muted">Reading the team&rsquo;s advice…</p>
        ) : noAdvice ? (
          <p className="ap-muted">
            Not enough shared advice yet. Team advice is shared once it is learned from several people&rsquo;s
            sessions; this ranks who taught it once there is some.
          </p>
        ) : givers.length ? (
          <Table<Contributor>
            label="Contributors"
            rows={givers}
            sort="helped"
            rowKey={(r) => r.user}
            onRow={(r) => !r.imported && onUser(r.user)}
            cols={[
              {
                id: "user",
                head: "Person",
                by: (r) => r.user,
                cell: (r) =>
                  r.imported ? (
                    <span className="ap-muted" title="Runs imported as the org's, graded elsewhere">
                      Imported runs
                    </span>
                  ) : (
                    <PersonLink user={r.user} onUser={onUser} />
                  ),
              },
              { id: "taught", head: "Advice taught", num: true, by: (r) => r.taught, cell: (r) => r.taught },
              {
                id: "ratified",
                head: "Ratified",
                num: true,
                title: "Of the notes they taught, those ratified",
                by: (r) => r.ratified,
                cell: (r) => r.ratified,
              },
              {
                id: "helped",
                head: "Others helped",
                num: true,
                title: "Other people's sessions their notes helped, shared between co-teachers",
                by: (r) => r.helped,
                cell: (r) => credit(r.helped),
              },
              {
                id: "reach",
                head: "Reach",
                num: true,
                title: "Other people their notes were served to",
                by: (r) => r.reach,
                cell: (r) => (r.reach ? `${r.reach} ${r.reach === 1 ? "person" : "people"}` : <Dash />),
              },
              {
                id: "hit",
                head: "Hit rate",
                num: true,
                title: `Of others' sessions their notes were served in, the share that went well (shown past ${RATE_MIN} with an outcome)`,
                by: (r) => (r.good + r.bad >= RATE_MIN ? r.good / (r.good + r.bad) : -1),
                cell: (r) => rate(r.good, r.good + r.bad),
              },
              {
                id: "merged",
                head: "Helped toward a merged PR",
                num: true,
                title: "Of the sessions their notes helped, those that merged a PR",
                by: (r) => r.helped_merged,
                cell: (r) => credit(r.helped_merged),
              },
            ]}
          />
        ) : (
          <p className="ap-muted">{w ? "No one matches." : "No one taught team advice yet."}</p>
        )}
      </Section>

      <Section
        id="usage"
        title="Usage per person"
        lede="Who runs the agent, at what cost, and how it goes. A row opens their sessions."
      >
        {people.length ? (
          <Table<Person>
            label="Usage per person"
            rows={people}
            sort="sessions"
            rowKey={(r) => r.user}
            onRow={(r) => onUser(r.user)}
            cols={[
              { id: "user", head: "Person", by: (r) => r.user, cell: (r) => <PersonLink user={r.user} onUser={onUser} /> },
              { id: "sessions", head: "Sessions", num: true, by: (r) => r.sessions, cell: (r) => r.sessions.toLocaleString() },
              {
                id: "cost",
                head: "Spend",
                num: true,
                title: "At list price, over their priced sessions",
                by: (r) => r.cost_usd ?? -1,
                cell: (r) => (r.cost_usd != null ? money(r.cost_usd) : <Dash />),
              },
              { id: "tokens", head: "Tokens", num: true, by: (r) => r.tokens, cell: (r) => (r.tokens ? count(r.tokens) : <Dash />) },
              { id: "turns", head: "Turns", num: true, title: "Model replies", by: (r) => r.turns, cell: (r) => (r.turns ? count(r.turns) : <Dash />) },
              {
                id: "interventions",
                head: "Interventions per session",
                num: true,
                title: "Corrected requests, interrupts and mid-turn messages a session, as the holdout readout counts them",
                by: (r) => perSession(r.stepped_in, RATE_MIN) ?? -1,
                cell: (r) => {
                  const v = perSession(r.stepped_in, RATE_MIN);
                  const s = r.stepped_in;
                  return v != null && s ? (
                    <span title={`Over ${s.sessions} sessions: ${s.corrected} corrected, ${s.interrupts} interrupts, ${s.mid_turn} mid-turn; ${(s.followups / s.sessions).toFixed(2)} messages after the first a session`}>
                      {v.toFixed(2)}
                    </span>
                  ) : (
                    <Dash />
                  );
                },
              },
              { id: "tools", head: "Tool calls", num: true, by: (r) => r.tool_calls, cell: (r) => (r.tool_calls ? count(r.tool_calls) : <Dash />) },
              {
                id: "errors",
                head: "Tool errors",
                num: true,
                title: "Of the calls whose client counted failures, those that failed",
                by: (r) => (r.tool_calls_checked ? r.tool_errors / r.tool_calls_checked : -1),
                cell: (r) =>
                  r.tool_calls_checked ? (
                    r.tool_calls_checked >= RATE_MIN ? (
                      `${((100 * r.tool_errors) / r.tool_calls_checked).toFixed(1)}%`
                    ) : (
                      `${r.tool_errors} of ${r.tool_calls_checked}`
                    )
                  ) : (
                    <Dash />
                  ),
              },
              {
                id: "well",
                head: "Went well",
                num: true,
                title: `Of their sessions with an outcome (a share past ${RATE_MIN})`,
                by: (r) => (r.with_outcome >= RATE_MIN ? r.went_well / r.with_outcome : -1),
                cell: (r) => rate(r.went_well, r.with_outcome),
              },
              {
                id: "kinds",
                head: "Top task types",
                cell: (r) =>
                  r.kinds.length ? (
                    <span className="ap-small tov-kinds">
                      {r.kinds.map((k) => k.situation || k.category || k.key).join(", ")}
                    </span>
                  ) : (
                    <Dash />
                  ),
              },
              {
                id: "last",
                head: "Last active",
                by: (r) => r.last_at,
                cell: (r) => (
                  <span className="ap-muted ap-small" title={when(r.last_at)}>
                    {day(r.last_at)}
                  </span>
                ),
              },
            ]}
          />
        ) : (
          <p className="ap-muted">{w ? "No one matches." : `No sessions in the last ${s.days} days.`}</p>
        )}
      </Section>

      <Section
        id="helpful"
        title="Most helpful sessions"
        lede="Sessions team advice was learned from, by how many later sessions of other people that advice helped. Each opens its trace."
      >
        {contrib.data && !noAdvice ? (
          helpful.length ? (
            <Table<Helpful>
              label="Most helpful sessions"
              rows={helpful}
              sort="helped"
              rowKey={(r) => r.id}
              onRow={(r) => onTrace(r.id)}
              cols={[
                {
                  id: "title",
                  head: "Session",
                  cell: (r) => (
                    <span className="tov-title" title={r.title}>
                      {r.title || "(no request)"}
                    </span>
                  ),
                },
                {
                  id: "user",
                  head: "Whose",
                  by: (r) => r.user,
                  cell: (r) => <PersonLink user={r.user} onUser={r.user === "imported" ? undefined : onUser} />,
                },
                {
                  id: "at",
                  head: "When",
                  by: (r) => r.at,
                  cell: (r) => (
                    <span className="ap-muted ap-small" title={when(r.at)}>
                      {day(r.at)}
                    </span>
                  ),
                },
                { id: "notes", head: "Notes learned", num: true, by: (r) => r.notes, cell: (r) => r.notes },
                { id: "helped", head: "Later sessions helped", num: true, by: (r) => r.helped, cell: (r) => r.helped },
                {
                  id: "merged",
                  head: "With a merged PR",
                  num: true,
                  by: (r) => r.helped_merged,
                  cell: (r) => r.helped_merged,
                },
              ]}
            />
          ) : (
            <p className="ap-muted">
              {w ? "Nothing matches." : `No session's advice helped someone else in the last ${s.days} days.`}
            </p>
          )
        ) : (
          <p className="ap-muted">
            {contrib.data
              ? "Not enough shared advice yet."
              : contrib.error
                ? "Couldn't be read."
                : contrib.working
                  ? "Working out who taught what…"
                  : "Reading…"}
          </p>
        )}
      </Section>

      <Section
        id="prs"
        title="PRs from agent sessions"
        lede="The PRs agents opened or pushed to, as their transcripts show, and what GitHub said became of them. A PR several sessions touched counts once (once per person in the table)."
      >
        <div className="tov-two">
          <div>
            <h3>Merged per day</h3>
            {merged ? (
              <>
                <div className="tov-cols" role="img" aria-label="PRs merged each day">
                  {(prs?.merged_by_day ?? []).map((n, i) => (
                    <span
                      key={i}
                      title={`${n} merged`}
                      style={{ height: maxDay ? `${Math.max(n ? 6 : 1, (100 * n) / maxDay)}%` : undefined }}
                    />
                  ))}
                </div>
                <p className="ap-muted ap-small tov-axis">
                  <span>{s.days} days ago</span>
                  <span>today · {merged.toLocaleString()} merged</span>
                </p>
              </>
            ) : (
              <p className="ap-muted">No PR from an agent session merged in the last {s.days} days.</p>
            )}
          </div>
          <div>
            <h3>Recent reverts and regressions</h3>
            {reverts.length ? (
              <Table<Revert>
                label="Recent reverts and regressions"
                rows={reverts}
                sort="at"
                rowKey={(r) => `${prName(r)}:${r.kind}`}
                onRow={(r) => onTrace(r.session)}
                cols={[
                  { id: "pr", head: "PR", cell: (r) => <span className="trs-mono">{prName(r)}</span> },
                  { id: "user", head: "Whose", cell: (r) => <PersonLink user={r.user} onUser={onUser} /> },
                  {
                    id: "what",
                    head: "What happened",
                    cell: (r) =>
                      r.kind === "reverted"
                        ? `Reverted${r.by != null ? ` by #${r.by}` : ""}`
                        : `Regression${r.by != null ? `, fixed by #${r.by}` : ""}`,
                  },
                  {
                    id: "at",
                    head: "When",
                    by: (r) => r.at,
                    cell: (r) => (
                      <span className="ap-muted ap-small" title={when(r.at)}>
                        {day(r.at)}
                      </span>
                    ),
                  },
                ]}
              />
            ) : (
              <p className="ap-muted">None in the last {s.days} days.</p>
            )}
          </div>
        </div>
        <h3 className="tov-gap">Per person</h3>
        {people.some((p) => p.prs.opened) ? (
          <Table<Person>
            label="PRs per person"
            rows={people.filter((p) => p.prs.opened)}
            sort="merged"
            rowKey={(r) => r.user}
            onRow={(r) => onUser(r.user)}
            cols={[
              { id: "user", head: "Person", by: (r) => r.user, cell: (r) => <PersonLink user={r.user} onUser={onUser} /> },
              { id: "opened", head: "Opened", num: true, by: (r) => r.prs.opened, cell: (r) => r.prs.opened },
              { id: "merged", head: "Merged", num: true, by: (r) => r.prs.merged, cell: (r) => r.prs.merged },
              {
                id: "rate",
                head: "Merge rate",
                num: true,
                title: `Merged ÷ (merged + closed unmerged); still-open PRs are left out (a share past ${RATE_MIN})`,
                by: (r) => {
                  const d = r.prs.merged + r.prs.closed;
                  return d >= RATE_MIN ? r.prs.merged / d : -1;
                },
                cell: (r) => rate(r.prs.merged, r.prs.merged + r.prs.closed),
              },
              {
                id: "standing",
                head: "Stood 14 days",
                num: true,
                title: "Merged at least 14 days ago, with no revert or regression since",
                by: (r) => r.prs.standing,
                cell: (r) => r.prs.standing,
              },
              { id: "reverted", head: "Reverted", num: true, by: (r) => r.prs.reverted, cell: (r) => r.prs.reverted },
              {
                id: "ttm",
                head: "Median to merge",
                num: true,
                title: "From their first session on a PR to its merge",
                by: (r) => r.prs.median_hours_to_merge ?? Infinity,
                cell: (r) => (r.prs.median_hours_to_merge != null ? hours(r.prs.median_hours_to_merge) : <Dash />),
              },
              {
                id: "rounds",
                head: "Review rounds",
                num: true,
                title: "Reviews by people that asked for changes, a merged PR: over the merged PRs whose merge said",
                by: (r) => (r.prs.reviewed?.prs ? r.prs.reviewed.rounds / r.prs.reviewed.prs : -1),
                cell: (r) =>
                  r.prs.reviewed?.prs ? (
                    <span title={`Over ${r.prs.reviewed.prs} merged PRs`}>
                      {(r.prs.reviewed.rounds / r.prs.reviewed.prs).toFixed(1)}
                    </span>
                  ) : (
                    <Dash />
                  ),
              },
              {
                id: "ci",
                head: "CI green on first push",
                num: true,
                title: `Merged PRs whose CI passed on the first commit pushed (a share past ${RATE_MIN})`,
                by: (r) => (r.prs.ci_first_push?.prs ? r.prs.ci_first_push.green / r.prs.ci_first_push.prs : -1),
                cell: (r) => (r.prs.ci_first_push ? rate(r.prs.ci_first_push.green, r.prs.ci_first_push.prs) : <Dash />),
              },
              {
                id: "spm",
                head: "Spend per merge",
                num: true,
                title: "Their spend ÷ their merged PRs",
                by: (r) => (r.prs.merged && r.cost_usd != null ? r.cost_usd / r.prs.merged : -1),
                cell: (r) => (r.prs.merged && r.cost_usd != null ? money(r.cost_usd / r.prs.merged) : <Dash />),
              },
              {
                id: "repos",
                head: "Repos",
                cell: (r) => <span className="ap-small tov-kinds">{r.prs.repos.join(", ")}</span>,
              },
            ]}
          />
        ) : (
          <p className="ap-muted">
            {w ? "No one matches." : `No PR from an agent session in the last ${s.days} days.`}
          </p>
        )}
      </Section>
    </>
  );
}
