// Studio's Traces page (`#/sessions`): the reader's own sessions with an agent, newest first, each with the advice it
// was given, laid out as Advice is (listKit.tsx): a list to search and filter, and the session picked (`?open=`)
// traced beside it. The rows are memstore's `/browse {op: "agent_sessions"}`; where the server doesn't answer that
// op, the agent's sessions folder is listed instead, each opening its episode.
import "./traces.css";
import { useEffect, useMemo, useRef, useState } from "react";
import { errorText } from "../transport";
import { browse } from "../memory/api";
import { ago, humanize, when } from "../memory/format";
import { useChoice, useOption } from "../memory/hashOptions";
import type { Listing, Selection } from "../memory/types";
import { Trace } from "./Trace";
import {
  CloseButton,
  FilterSection,
  Pick,
  SearchBox,
  Seg,
  SortFilter,
  splitClass,
  useFill,
} from "./listKit";

type Named = { key: string; category: string; situation: string };
type Row = {
  id: string;
  title: string;
  asked_at: number;
  arm: "advice" | "holdout";
  notes: Named[];
};
type Arm = { sessions: number };
type Answer = {
  days: number;
  totals: { sessions: number; advice: Arm; holdout: Arm };
  rows: Row[];
  next: string | null;
};
/** A session as the agent's folder lists it, where the server has no `agent_sessions`. */
type Filed = { episode: string; title: string; at: number | null };

const WINDOWS = [7, 30, 90] as const;
const PERIODS: [string, string][] = WINDOWS.map((d) => [String(d), `${d}d`]);
const ARMS: [string, string][] = [
  ["", "Any"],
  ["advice", "Given advice"],
  ["holdout", "Held out"],
];

const noteName = (n: Named) => n.situation || n.category || n.key;

/** A session's advice, the one thing its row says besides what was asked and when. */
function Advice({ r }: { r: Row }) {
  if (r.arm === "holdout") return <span className="ad-tag">Held out, to compare</span>;
  if (!r.notes.length) return <span className="ap-muted">No advice</span>;
  const [first, ...rest] = r.notes;
  return (
    <>
      <span className="ad-tag ad-tag-team trc-note" title={r.notes.map(noteName).join("\n")}>
        {noteName(first!)}
      </span>
      {rest.length > 0 && <span className="ap-muted">+{rest.length} more</span>}
    </>
  );
}

export function Traces({
  sel,
  agent: named,
  onEpisode,
  onUser,
  onAdvice,
  onAgent,
}: {
  sel: Selection;
  /** The agent the link names (`sessions/<agent>`); none, the first the reader has sessions with. */
  agent?: string;
  onEpisode: (id: string) => void;
  onUser: (user: string) => void;
  /** Opens a note on the Advice page. */
  onAdvice: (lesson: string) => void;
  /** Lists another agent's sessions. */
  onAgent: (agent: string) => void;
}) {
  // The agents the reader has sessions with: the folders under `sessions/` (the ended days aside).
  const [agents, setAgents] = useState<{ key: string; names: string[] } | null>(null);
  const scope = JSON.stringify([sel.org, sel.team, sel.branch]);
  useEffect(() => {
    let live = true;
    browse<Listing>({ op: "ls", path: ["sessions"] }, sel).then(
      (l) =>
        live &&
        setAgents({
          key: scope,
          names: l.children.filter((c) => c.kind === "folder" && c.name !== "ended").map((c) => c.name),
        }),
      () => live && setAgents({ key: scope, names: [] }),
    );
    return () => {
      live = false;
    };
  }, [scope]);
  const names = agents?.key === scope ? agents.names : null;
  const agent = named || names?.[0] || "";

  const [days, setDays] = useChoice("days", WINDOWS, 30);
  const [arm, setArm] = useOption("arm");
  const [open, setOpen] = useOption("open");
  const [typed, setTyped] = useState("");
  const [q, setQ] = useState("");
  useEffect(() => {
    const t = setTimeout(() => setQ(typed.trim()), 300);
    return () => clearTimeout(t);
  }, [typed]);

  const req = useMemo(
    () => ({
      op: "agent_sessions",
      harness: agent,
      days,
      ...(q ? { q } : {}),
      ...(arm ? { arm } : {}),
    }),
    [agent, days, q, arm],
  );
  const key = `${scope}:${JSON.stringify(req)}`;
  const [n, setN] = useState(0);
  const [got, setGot] = useState<{
    key: string;
    data?: Answer;
    filed?: Filed[];
    error?: unknown;
  } | null>(null);
  useEffect(() => {
    if (!agent) return;
    let live = true;
    browse<Answer>(req, sel).then(
      (data) => live && setGot({ key, data }),
      // A server before the op: the agent's folder, as the Explorer lists it.
      () =>
        browse<Listing>({ op: "ls", path: ["sessions", agent], limit: 1000 }, sel).then(
          (l) =>
            live &&
            setGot({
              key,
              filed: l.children
                .filter((c) => c.episode_id)
                .map((c) => ({
                  episode: c.episode_id!,
                  title: c.title || c.name,
                  at: c.occurred_at ?? c.latest ?? null,
                })),
            }),
          (error: unknown) => live && setGot({ key, error }),
        ),
    );
    return () => {
      live = false;
    };
  }, [key, n]);
  const cur = got?.key === key ? got : null;
  const data = cur?.data;

  // Older pages, read as the end of the list nears.
  const [more, setMore] = useState<{ key: string; rows: Row[]; next: string | null } | null>(null);
  const [reading, setReading] = useState(false);
  const extra = more?.key === key ? more : null;
  const rows = useMemo(() => [...(data?.rows ?? []), ...(extra?.rows ?? [])], [data, extra]);
  const next = extra ? extra.next : (data?.next ?? null);
  const column = useRef<HTMLElement | null>(null);
  const end = useRef<HTMLLIElement | null>(null);
  useEffect(() => {
    const el = end.current;
    if (!el || !next || reading) return;
    const seen = new IntersectionObserver(
      async (es) => {
        if (!es.some((e) => e.isIntersecting)) return;
        seen.disconnect();
        setReading(true);
        try {
          const page = await browse<Answer>({ ...req, after: next }, sel);
          setMore({ key, rows: [...(extra?.rows ?? []), ...page.rows], next: page.next });
        } finally {
          setReading(false);
        }
      },
      { root: column.current, rootMargin: "400px" },
    );
    seen.observe(el);
    return () => seen.disconnect();
  }, [next, reading, rows]);

  // The folder's sessions, searched here.
  const filed = useMemo(() => {
    const w = typed.trim().toLowerCase();
    return (cur?.filed ?? []).filter((f) => !w || f.title.toLowerCase().includes(w));
  }, [cur, typed]);

  const picked = data && open ? open : "";
  const [listOnly, setListOnly] = useState(false);
  useEffect(() => setListOnly(false), [open]);
  const split = useRef<HTMLDivElement>(null);
  useFill(split, !!cur && !cur.error);
  const t = data?.totals;

  return (
    <div className="studio ap lr ad trc">
      <header className="ad-top">
        <div>
          <h1>Traces</h1>
          <p className="ap-muted">
            Your sessions with your agents, newest first, with the advice each
            was given.
          </p>
        </div>
      </header>
      {names && !names.length ? (
        <p className="ap-pad ap-muted">
          No sessions of yours yet. They show here once an agent with AmpUp
          Memory's hooks ends one.
        </p>
      ) : cur?.error ? (
        <p className="ap-pad ap-error" role="alert">
          {errorText(cur.error)}{" "}
          <button className="ap-btn2" onClick={() => setN((x) => x + 1)}>
            Try again
          </button>
        </p>
      ) : !cur ? (
        <p className="ap-pad ap-muted">Reading your sessions…</p>
      ) : (
        <>
          <dl className="ad-tiles">
            <div>
              <dt>Sessions</dt>
              <dd>
                {(t ? t.sessions : filed.length).toLocaleString()}{" "}
                <small>{t ? `in ${data!.days} days` : "listed"}</small>
              </dd>
            </div>
            {t && (
              <>
                <div>
                  <dt>Given advice</dt>
                  <dd>
                    {t.advice.sessions.toLocaleString()}{" "}
                    <small>sessions</small>
                  </dd>
                </div>
                <div>
                  <dt>Held out</dt>
                  <dd>
                    {t.holdout.sessions.toLocaleString()}{" "}
                    <small>sessions, to compare</small>
                  </dd>
                </div>
              </>
            )}
          </dl>
          <div ref={split} className={splitClass(!!picked, !!picked && !listOnly)}>
            <aside className="ad-list" aria-label="Sessions" ref={column}>
              <div className="ad-tools">
                <SearchBox value={typed} onChange={setTyped} label="Search sessions" />
                <SortFilter
                  narrowed={!!arm || days !== 30 || (!!named && named !== names?.[0])}
                  onClear={() => {
                    setArm(null);
                    setDays(30);
                    if (names?.[0] && agent !== names[0]) onAgent(names[0]);
                  }}
                >
                  {(names?.length ?? 0) > 1 && (
                    <FilterSection title="Agent">
                      <Pick
                        label="Agent"
                        items={names!.map((a): [string, string] => [a, humanize(a)])}
                        on={agent}
                        set={onAgent}
                      />
                    </FilterSection>
                  )}
                  {data && (
                    <>
                      <FilterSection title="Advice">
                        <Seg label="Advice" items={ARMS} on={arm} set={(v) => setArm(v || null)} />
                      </FilterSection>
                      <FilterSection title="Period">
                        <Seg
                          label="Period"
                          items={PERIODS}
                          on={String(days)}
                          set={(v) => setDays(Number(v) as (typeof WINDOWS)[number])}
                        />
                      </FilterSection>
                    </>
                  )}
                </SortFilter>
              </div>
              {data ? (
                rows.length ? (
                  <ul className="ad-items">
                    {rows.map((r) => (
                      <li key={r.id}>
                        <button
                          className={`ad-item${picked === r.id ? " on" : ""}`}
                          aria-current={picked === r.id || undefined}
                          onClick={() => {
                            setListOnly(false);
                            setOpen(r.id);
                          }}
                        >
                          <span className="ad-item-top">
                            <span className="ad-item-title">{r.title || "(no request)"}</span>
                            <span className="ad-item-ago" title={when(r.asked_at)}>
                              {ago(r.asked_at)}
                            </span>
                          </span>
                          <span className="ad-item-meta">
                            <Advice r={r} />
                          </span>
                        </button>
                      </li>
                    ))}
                    <li ref={end} aria-hidden />
                  </ul>
                ) : (
                  <p className="ap-muted ad-pad">
                    {q || arm ? "Nothing matches." : `No sessions of yours in the last ${days} days.`}
                  </p>
                )
              ) : filed.length ? (
                <ul className="ad-items">
                  {filed.map((f) => (
                    <li key={f.episode}>
                      <button className="ad-item" onClick={() => onEpisode(f.episode)}>
                        <span className="ad-item-top">
                          <span className="ad-item-title">{f.title}</span>
                          {f.at ? (
                            <span className="ad-item-ago" title={when(f.at)}>
                              {ago(f.at)}
                            </span>
                          ) : null}
                        </span>
                      </button>
                    </li>
                  ))}
                </ul>
              ) : (
                <p className="ap-muted ad-pad">{typed ? "Nothing matches." : "No sessions listed."}</p>
              )}
              {reading && <p className="ap-muted ap-small ad-pad">Reading more…</p>}
            </aside>
            {picked && (
              <article className="ad-detail trc-detail" aria-label="Trace">
                <div className="trc-bar">
                  <button className="ap-link ad-back" onClick={() => setListOnly(true)}>
                    ← All sessions
                  </button>
                  <CloseButton onClose={() => setOpen(null)} />
                </div>
                <Trace
                  key={picked}
                  sel={sel}
                  id={picked}
                  onUser={onUser}
                  onEpisode={onEpisode}
                  onOpen={(id) => setOpen(id)}
                  onAdvice={onAdvice}
                />
              </article>
            )}
          </div>
        </>
      )}
    </div>
  );
}
