// One agent's sessions (`sessions/<agent>` in the Explorer, e.g. `sessions/claude-code`): the reader's own
// conversations with it, newest first, with what each was about, how it went and what it cost, and over the window
// the boxes that sum them (memstore's `/browse {op: "agent_sessions"}`). A server that doesn't answer that op yet
// gets the folder it always had (`fallback`).
import "./agent-sessions.css";
import { Fragment, useEffect, useMemo, useState } from "react";
import { browse } from "../memory/api";
import { when } from "../memory/format";
import { useChoice, useOption } from "../memory/hashOptions";
import type { Selection } from "../memory/types";

type Named = { key: string; category: string; situation: string };
type ModelUse = {
  input: number;
  cache_write: number;
  cache_read: number;
  output: number;
  calls: number;
  cost_usd: number | null;
};
type Outcome = "went_well" | "went_wrong" | "none";
type Row = {
  id: string;
  thread: string | null;
  episode_id: string | null;
  title: string;
  asked_at: number;
  ended_at: number | null;
  parts: number;
  repo: string | null;
  automated: boolean;
  backfilled: boolean;
  running: boolean;
  arm: "advice" | "holdout";
  kind: Named | null;
  notes: Named[];
  outcome: Outcome;
  outcome_by: string | null;
  prs: number;
  tool_calls: number | null;
  turns: number | null;
  tokens: number | null;
  cost_usd: number | null;
  priced: boolean | null;
  models: Record<string, ModelUse> | null;
};
type Arm = { sessions: number; with_outcome: number; went_well: number };
type Day = {
  day: string;
  sessions: number;
  with_outcome: number;
  went_well: number;
  with_usage: number;
  priced: number;
  cost_usd: number | null;
  tool_calls: number;
};
type Answer = {
  harness: string;
  days: number;
  priced_as: string;
  totals: {
    sessions: number;
    with_outcome: number;
    went_well: number;
    with_usage: number;
    priced: number;
    cost_usd: number | null;
    tokens: number;
    turns: number;
    tool_calls: number;
    advice: Arm;
    holdout: Arm;
  };
  by_day: Day[];
  kinds: (Named & { sessions: number })[];
  rows: Row[];
  next: string | null;
};

const WINDOWS = [7, 30, 90] as const;
const GROUPS = ["none", "topic", "day"] as const;
const OUTCOMES: [string, string][] = [
  ["", "Any outcome"],
  ["went_well", "Went well"],
  ["went_wrong", "Went wrong"],
  ["running", "Still running"],
  ["none", "No outcome"],
];
const ARMS: [string, string][] = [
  ["", "Advice or not"],
  ["advice", "Given advice"],
  ["holdout", "Held out"],
];

const fig = (n: number) => n.toLocaleString();
const pct = (n: number, of: number) =>
  of > 0 ? `${Math.round((n / of) * 100)}%` : "—";
const usd = (n: number | null | undefined) =>
  n == null ? "—" : n < 0.01 && n > 0 ? "<$0.01" : `$${n.toFixed(2)}`;
const compact = (n: number | null | undefined) => {
  if (n == null) return "—";
  if (n >= 1e6) return `${(n / 1e6).toFixed(1)}M`;
  if (n >= 1e3) return `${(n / 1e3).toFixed(1)}k`;
  return String(n);
};
const topicName = (k: Named | null) =>
  k ? k.situation || k.category || k.key : "";
// The reader's own day, as the rows' times are shown.
const dayOf = (us: number) =>
  new Date(us / 1000).toLocaleDateString(undefined, {
    weekday: "short",
    month: "short",
    day: "numeric",
    year: "numeric",
  });

/** A column of bars, one a day, the last day darker. */
function Spark({
  values,
  label,
}: {
  values: (number | null)[];
  label: (i: number) => string;
}) {
  const max = Math.max(0, ...values.map((v) => v ?? 0));
  return (
    <div className="as-spark" aria-hidden="true">
      {values.map((v, i) => (
        <span
          key={i}
          title={label(i)}
          className={i === values.length - 1 ? "now" : undefined}
          style={{
            height: `${max > 0 && v ? Math.max(8, (v / max) * 100) : 4}%`,
          }}
        />
      ))}
    </div>
  );
}

function Box({
  label,
  value,
  sub,
  children,
}: {
  label: string;
  value: React.ReactNode;
  sub: React.ReactNode;
  children?: React.ReactNode;
}) {
  return (
    <div className="as-box">
      <div className="as-box-label">{label}</div>
      <div className="as-box-row">
        <div className="as-box-value">{value}</div>
        {children}
      </div>
      <div className="as-box-sub">{sub}</div>
    </div>
  );
}

const OUTCOME_SHOWN: Record<string, [string, string]> = {
  went_well: ["Went well", "ok"],
  went_wrong: ["Went wrong", "bad"],
  running: ["Running", "run"],
  none: ["No outcome", "none"],
};

function Badge({ r }: { r: Row }) {
  const k = r.running && r.outcome === "none" ? "running" : r.outcome;
  const [text, cls] = OUTCOME_SHOWN[k] ?? ["No outcome", "none"];
  return (
    <span
      className={`as-badge ${cls}`}
      title={r.outcome_by ? `By ${r.outcome_by}` : undefined}
    >
      {text}
    </span>
  );
}

function Detail({ r, onOpen }: { r: Row; onOpen: (episode: string) => void }) {
  const models = Object.entries(r.models ?? {}).sort(
    (a, b) => b[1].calls - a[1].calls,
  );
  return (
    <div className="as-detail">
      <section>
        <h3>Models</h3>
        {models.length === 0 ? (
          <p className="st-quiet">
            No usage was sent for this session (only Claude Code's hook sends
            it, at a session's end).
          </p>
        ) : (
          <table className="as-models">
            <thead>
              <tr>
                <th>Model</th>
                <th>Calls</th>
                <th>Input</th>
                <th>Cache write</th>
                <th>Cache read</th>
                <th>Output</th>
                <th>Cost</th>
              </tr>
            </thead>
            <tbody>
              {models.map(([m, u]) => (
                <tr key={m}>
                  <td className="as-mono">{m}</td>
                  <td>{fig(u.calls)}</td>
                  <td>{compact(u.input)}</td>
                  <td>{compact(u.cache_write)}</td>
                  <td>{compact(u.cache_read)}</td>
                  <td>{compact(u.output)}</td>
                  <td>
                    {u.cost_usd == null ? "no list price" : usd(u.cost_usd)}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </section>
      <section>
        <h3>{r.arm === "holdout" ? "Advice held back" : "Advice given"}</h3>
        {r.notes.length === 0 ? (
          <p className="st-quiet">
            {r.arm === "holdout"
              ? "Held out at random: none of the team's advice was given, and none matched."
              : "No team advice matched."}
          </p>
        ) : (
          <ul className="as-notes">
            {r.notes.map((n) => (
              <li key={n.key}>
                {n.situation || n.key}
                {n.category && (
                  <span className="st-quiet"> · {n.category}</span>
                )}
              </li>
            ))}
          </ul>
        )}
      </section>
      <section>
        <h3>About it</h3>
        <dl className="as-facts">
          <div>
            <dt>Outcome</dt>
            <dd>
              {r.outcome_by
                ? `settled by ${r.outcome_by}`
                : "nothing settled it yet"}
            </dd>
          </div>
          {r.parts > 1 && (
            <div>
              <dt>Parts</dt>
              <dd>{r.parts} (split at a compaction or a pause)</dd>
            </div>
          )}
          {r.repo && (
            <div>
              <dt>Repo</dt>
              <dd className="as-mono">{r.repo}</dd>
            </div>
          )}
          {r.prs > 0 && (
            <div>
              <dt>Pull requests</dt>
              <dd>{r.prs}</dd>
            </div>
          )}
          <div>
            <dt>Started</dt>
            <dd>{when(r.asked_at)}</dd>
          </div>
        </dl>
        {r.episode_id && (
          <button className="st-btn" onClick={() => onOpen(r.episode_id!)}>
            Open the transcript
          </button>
        )}
      </section>
    </div>
  );
}

export function AgentSessions({
  sel,
  harness,
  title,
  onOpen,
  fallback,
}: {
  sel: Selection;
  harness: string;
  /** The agent's name as people say it ("Claude Code"). */
  title: string;
  onOpen: (episode: string) => void;
  /** What to show where the server doesn't answer this list: the folder as it was. */
  fallback: React.ReactNode;
}) {
  const [days, setDays] = useChoice("days", WINDOWS, 30);
  const [q, setQ] = useOption("q");
  const [outcome, setOutcome] = useOption("outcome");
  const [arm, setArm] = useOption("arm");
  const [kind, setKind] = useOption("kind");
  const [group, setGroup] = useChoice("group", GROUPS, "none");
  const [open, setOpen] = useOption("open");
  // The search as typed, sent once typing pauses.
  const [typed, setTyped] = useState(q);
  useEffect(() => setTyped(q), [q]);
  useEffect(() => {
    if (typed === q) return;
    const t = setTimeout(() => setQ(typed.trim() || null), 300);
    return () => clearTimeout(t);
  }, [typed, q, setQ]);

  const req = useMemo(
    () => ({
      op: "agent_sessions",
      harness,
      days,
      ...(q ? { q } : {}),
      ...(outcome ? { outcome } : {}),
      ...(arm ? { arm } : {}),
      ...(kind ? { kind } : {}),
    }),
    [harness, days, q, outcome, arm, kind],
  );
  const key = JSON.stringify(req);
  const [got, setGot] = useState<{
    key: string;
    data?: Answer;
    error?: unknown;
  } | null>(null);
  const [more, setMore] = useState<{
    key: string;
    rows: Row[];
    next: string | null;
  } | null>(null);
  const [loadingMore, setLoadingMore] = useState(false);
  useEffect(() => {
    let live = true;
    browse<Answer>(req, sel).then(
      (data) => live && setGot({ key, data }),
      (error) => live && setGot({ key, error }),
    );
    return () => {
      live = false;
    };
  }, [key, req, sel]);
  const cur = got?.key === key ? got : null;
  const data = cur?.data;

  if (cur?.error) return <>{fallback}</>;

  const extra = more?.key === key ? more : null;
  const rows = [...(data?.rows ?? []), ...(extra?.rows ?? [])];
  const next = extra ? extra.next : (data?.next ?? null);
  const loadMore = async () => {
    if (!next) return;
    setLoadingMore(true);
    try {
      const page = await browse<Answer>({ ...req, after: next }, sel);
      setMore({
        key,
        rows: [...(extra?.rows ?? []), ...page.rows],
        next: page.next,
      });
    } finally {
      setLoadingMore(false);
    }
  };

  const t = data?.totals;
  const by = data?.by_day ?? [];
  const dayLabel = (i: number) => by[i]?.day ?? "";
  const filtered = Boolean(q || outcome || arm || kind);
  const perSession =
    t && t.with_usage > 0 ? Math.round(t.tool_calls / t.with_usage) : null;

  // Rows in groups: by topic or by day, each group in the order its first row came.
  const groups: [string, Row[]][] = [];
  if (group === "none") groups.push(["", rows]);
  else {
    const at = new Map<string, Row[]>();
    for (const r of rows) {
      const g =
        group === "topic"
          ? topicName(r.kind) || "No topic yet"
          : dayOf(r.asked_at);
      if (!at.has(g)) {
        at.set(g, []);
        groups.push([g, at.get(g)!]);
      }
      at.get(g)!.push(r);
    }
  }

  return (
    <div className="studio as">
      <header className="as-head">
        <div>
          <h1>{title}</h1>
          <p className="st-quiet">
            {data
              ? `${fig(t!.sessions)} ${t!.sessions === 1 ? "conversation" : "conversations"} in the last ${days} days${filtered ? " that match" : ""} · newest first · yours alone`
              : "Reading your sessions…"}
          </p>
        </div>
        <div className="st-seg" role="group" aria-label="Window">
          {WINDOWS.map((d) => (
            <button
              key={d}
              className={`st-seg-b ${d === days ? "on" : ""}`}
              aria-pressed={d === days}
              onClick={() => setDays(d)}
            >
              {d} days
            </button>
          ))}
        </div>
      </header>

      {t && (
        <section className="as-boxes" aria-label="Summary">
          <Box
            label="Conversations"
            value={fig(t.sessions)}
            sub={`${(t.sessions / days).toFixed(1)} a day`}
          >
            <Spark
              values={by.map((d) => d.sessions)}
              label={(i) => `${dayLabel(i)}: ${by[i]?.sessions ?? 0}`}
            />
          </Box>
          <Box
            label="Went well"
            value={pct(t.went_well, t.with_outcome)}
            sub={
              t.with_outcome > 0
                ? `of ${fig(t.with_outcome)} with an outcome`
                : "no outcome settled yet"
            }
          >
            <Spark
              values={by.map((d) =>
                d.with_outcome ? d.went_well / d.with_outcome : null,
              )}
              label={(i) =>
                `${dayLabel(i)}: ${pct(by[i]?.went_well ?? 0, by[i]?.with_outcome ?? 0)}`
              }
            />
          </Box>
          <Box
            label="Spend"
            value={usd(t.cost_usd)}
            sub={
              t.with_usage > 0
                ? `${fig(t.priced)} of ${fig(t.with_usage)} with usage priced`
                : "no usage sent yet"
            }
          >
            <Spark
              values={by.map((d) => d.cost_usd)}
              label={(i) => `${dayLabel(i)}: ${usd(by[i]?.cost_usd)}`}
            />
          </Box>
          <Box
            label="Tool calls"
            value={fig(t.tool_calls)}
            sub={
              perSession == null
                ? "no usage sent yet"
                : `${fig(perSession)} a conversation`
            }
          >
            <Spark
              values={by.map((d) => d.tool_calls)}
              label={(i) => `${dayLabel(i)}: ${fig(by[i]?.tool_calls ?? 0)}`}
            />
          </Box>
          <Box
            label="With advice · held out"
            value={
              <>
                {pct(t.advice.went_well, t.advice.with_outcome)}
                <span className="as-vs"> · </span>
                {pct(t.holdout.went_well, t.holdout.with_outcome)}
              </>
            }
            sub={`went well, of ${fig(t.advice.with_outcome)} and ${fig(t.holdout.with_outcome)} with an outcome`}
          />
        </section>
      )}

      <section className="as-filters" aria-label="Search and filters">
        <label className="as-search">
          <span className="as-sr">Search your sessions</span>
          <input
            type="search"
            placeholder="Search requests, repos, topics…"
            value={typed}
            onChange={(e) => setTyped(e.target.value)}
          />
        </label>
        <label>
          <span className="as-sr">Outcome</span>
          <select
            value={outcome}
            onChange={(e) => setOutcome(e.target.value || null)}
          >
            {OUTCOMES.map(([v, l]) => (
              <option key={v} value={v}>
                {l}
              </option>
            ))}
          </select>
        </label>
        <label>
          <span className="as-sr">Advice</span>
          <select value={arm} onChange={(e) => setArm(e.target.value || null)}>
            {ARMS.map(([v, l]) => (
              <option key={v} value={v}>
                {l}
              </option>
            ))}
          </select>
        </label>
        {(data?.kinds.length ?? 0) > 0 && (
          <label>
            <span className="as-sr">Topic</span>
            <select
              value={kind}
              onChange={(e) => setKind(e.target.value || null)}
            >
              <option value="">Any topic</option>
              {data!.kinds.map((k) => (
                <option key={k.key} value={k.key}>
                  {topicName(k)} ({k.sessions})
                </option>
              ))}
            </select>
          </label>
        )}
        {filtered && (
          <button
            className="st-link"
            onClick={() => {
              setTyped("");
              setQ(null);
              setOutcome(null);
              setArm(null);
              setKind(null);
            }}
          >
            Clear
          </button>
        )}
        <div className="as-group">
          <span className="st-quiet">Group by</span>
          <div className="st-seg" role="group" aria-label="Group by">
            {GROUPS.map((g) => (
              <button
                key={g}
                className={`st-seg-b ${g === group ? "on" : ""}`}
                aria-pressed={g === group}
                onClick={() => setGroup(g)}
              >
                {g === "none" ? "None" : g === "topic" ? "Topic" : "Day"}
              </button>
            ))}
          </div>
        </div>
      </section>

      {!data ? (
        <p className="st-quiet st-pad">Reading your sessions…</p>
      ) : rows.length === 0 ? (
        <p className="st-quiet st-pad">
          {filtered
            ? "No conversation matches. Clear the filters to see them all."
            : `No ${title} sessions of yours in the last ${days} days.`}
        </p>
      ) : (
        <div className="st-table-wrap">
          <table className="st-table as-table">
            <thead>
              <tr>
                <th>When</th>
                <th>Request</th>
                <th>Topic</th>
                <th>Outcome</th>
                <th className="num" title="Model calls">
                  Turns
                </th>
                <th className="num">Tools</th>
                <th className="num">Tokens</th>
                <th className="num">Cost</th>
                <th>Advice</th>
              </tr>
            </thead>
            <tbody>
              {groups.map(([g, list]) => (
                <Fragment key={g || "all"}>
                  {g && (
                    <tr className="as-group-row">
                      <td colSpan={9}>
                        {g} <span className="st-quiet">· {list.length}</span>
                      </td>
                    </tr>
                  )}
                  {list.map((r) => {
                    const isOpen = open === r.id;
                    return (
                      <Fragment key={r.id}>
                        <tr
                          className={`as-row ${isOpen ? "open" : ""}`}
                          onClick={() => setOpen(isOpen ? null : r.id)}
                        >
                          <td className="as-when">{when(r.asked_at)}</td>
                          <td className="as-title">
                            <button
                              className="as-row-btn"
                              aria-expanded={isOpen}
                              onClick={(e) => {
                                e.stopPropagation();
                                setOpen(isOpen ? null : r.id);
                              }}
                            >
                              {r.title || "(no request)"}
                            </button>
                            {(r.automated || r.backfilled) && (
                              <span className="as-tag">
                                {r.automated ? "automated" : "backfilled"}
                              </span>
                            )}
                          </td>
                          <td className="as-topic">
                            {topicName(r.kind) || "—"}
                          </td>
                          <td>
                            <Badge r={r} />
                          </td>
                          <td className="num">
                            {r.turns == null ? "—" : fig(r.turns)}
                          </td>
                          <td className="num">
                            {r.tool_calls == null ? "—" : fig(r.tool_calls)}
                          </td>
                          <td className="num">{compact(r.tokens)}</td>
                          <td
                            className="num"
                            title={
                              r.priced === false
                                ? "A model in it has no list price"
                                : undefined
                            }
                          >
                            {usd(r.cost_usd)}
                          </td>
                          <td>
                            {r.arm === "holdout"
                              ? "Held out"
                              : r.notes.length > 0
                                ? `${r.notes.length} ${r.notes.length === 1 ? "note" : "notes"}`
                                : "—"}
                          </td>
                        </tr>
                        {isOpen && (
                          <tr className="as-detail-row">
                            <td colSpan={9}>
                              <Detail r={r} onOpen={onOpen} />
                            </td>
                          </tr>
                        )}
                      </Fragment>
                    );
                  })}
                </Fragment>
              ))}
            </tbody>
          </table>
        </div>
      )}
      {next && (
        <p className="as-more">
          <button className="st-btn" disabled={loadingMore} onClick={loadMore}>
            {loadingMore ? "Reading…" : "Show older conversations"}
          </button>
        </p>
      )}
      {data && (
        <p className="st-quiet as-foot">
          Costs at list prices as of {data.priced_as}. Usage comes from Claude
          Code's hook at each session's end; a conversation split at a
          compaction is one row.
        </p>
      )}
    </div>
  );
}
