// Studio's Traces page (`#/sessions`): sessions as a list, newest first, each with what it cost, how it went and the
// advice it was given; one picked opens its trace beside the list (`?open=<entry>`), as Skills opens a skill, and
// from there as a page of its own. One page for its views (`whose`, the link's `show`): an org admin's two tabs,
// Sessions and Overview, and in Sessions three views to pick in its Filter, drawn alike, from memstore's `/browse
// {op: "agent_sessions"}`:
// - `mine`: the reader's own sessions with an agent (`#/sessions/<agent>`); where the server doesn't answer that op,
//   the agent's sessions folder, each opening its episode.
// - `all` and `team` (an org admin's): every person's sessions with every agent (`whose: "all"`), a person to pick
//   (the link's `user`). Where the server doesn't list everyone's that way yet, the answer log's (`/admin {op:
//   "activity"}`, Admin.tsx), as a plain list.
// - `overview` (an org admin's, the Overview tab): the whole team side by side, TeamOverview.tsx.
import "./traces.css";
import { useEffect, useMemo, useRef, useState } from "react";
import { ApiError, errorText } from "../transport";
import { browse } from "../memory/api";
import { ago, humanize, when } from "../memory/format";
import {
  optionsOf,
  setOptions,
  useChoice,
  useOption,
  useStickyOptions,
} from "../memory/hashOptions";
import type { Listing, Selection } from "../memory/types";
import { noteName, Trace } from "./Trace";
import { OtelTrace } from "./OtelTrace";
import {
  isOtel,
  isOtelSession,
  otelSessionId,
  type OtelListed,
  type OtelTracesAnswer,
  bySessionPart,
} from "./otelSteps";
import { OtelSession } from "./OtelSession";
import { OtelCompare } from "./OtelCompare";
import { isOtelCompare, otelCompareId } from "./traceCompare";
import { isListedRunning, LIST_EVERY_MS } from "./traceLive";
import { feedbackIndex, wrongOf, type FeedbackCounts } from "./traceFeedback";
import { useFeedbackTraces } from "./traceFeedbackUi";
import { useRead } from "./traceMonitorsUi";
import type { ScoredTraces } from "./traceMonitors";
import { groupBySession, type Grouped } from "./traceSession";
import {
  ColumnsMenu,
  gridOf,
  rowOfGroup,
  rowOfOtel,
  rowOfSession,
  SelectBar,
  sortRows,
  TableHead,
  TableRow,
  useTableView,
  type TRow,
} from "./traceTable";
import { KIND_ORDER, SPECS, factsOfListed, specOf } from "./traceKinds";
import { TeamOverview } from "./TeamOverview";
import { asked, plainQuestion, usePages, type Entry } from "./Admin";
import {
  Insights,
  StatTiles,
  money,
  type AgentRow,
  type Day,
  type Insight,
  type Named,
  type Totals,
} from "./traceStats";
import {
  FilterSection,
  ListBar,
  Pick,
  SearchBox,
  Seg,
  SortFilter,
  splitClass,
  useFill,
} from "./listKit";

/** Whose sessions: the reader's own, everyone's, the team's person by person, or the team side by side. */
export type Whose = "mine" | "all" | "team" | "overview";
/** The Filter opens as a dialog: its sections are many. */
const FILTER_MODAL = {
  title: "Filter traces",
  note: "Saved filter preferences",
};

/** The options the Traces list's Filter sets, kept between visits (`useStickyOptions`). */
const FILTER_KEYS = [
  "days",
  "arm",
  "outcome",
  "topic",
  "started",
  "source",
  "service",
  "type",
  "group",
  "feedback",
  "scored",
] as const;
/** Each of them at its default (left out of the link): the Filter's Reset to default. */
const CLEARED: Record<string, null> = Object.fromEntries(
  FILTER_KEYS.map((k) => [k, null]),
);

/** The Sessions tab's views, an admin's to pick in its Filter. */
const WHOSE: [Whose, string][] = [
  ["all", "All"],
  ["mine", "Mine"],
  ["team", "Team"],
];

/** A session as its row shows it. */
type Row = {
  id: string;
  title: string;
  at: number;
  /** Whose it is, where the list holds more than the reader's. */
  user?: string;
  held: boolean;
  /** How it went, as the Outcome filter names it (`none`, unclear); absent where the list can't tell. */
  outcome?: string;
  notes: { key: string; name: string }[];
  /** What it was about (an activity entry's `topic`): its key, and the kind of task's situation or the kind alone. */
  topic?: { key: string; name: string };
  /** A folder's session (no `agent_sessions`): it opens its episode, not a trace. */
  episode?: string;
};
type Tile = [label: string, value: number | null, small: string];

const plural = (n: number, what: string) =>
  `${n.toLocaleString()} ${what}${n === 1 ? "" : "s"}`;

type Answer = {
  days: number;
  totals: Totals;
  /** The window's days, oldest first (a server before it sent none). */
  by_day?: Day[];
  /** The kinds of task over the window, most sessions first. */
  kinds?: (Named & { sessions: number })[];
  /** The kinds of task that stand out over the window (a server before it sent none). */
  insights?: Insight[];
  rows: AgentRow[];
  next: string | null;
  /** How many of the window's sessions a script started, whichever the request kept (a server before it sent
   * none, and listed them with a person's). */
  automated_sessions?: number;
  /** Whose sessions it counts: the reader's own (`you`) or, an admin's asking, everyone's. */
  of?: "you" | "everyone";
  /** Everyone's (`whose: "all"`): the window's people, whichever is picked. */
  people?: string[] | null;
};

const WINDOWS = [7, 30, 90] as const;
type Days = (typeof WINDOWS)[number];
const PERIODS: [string, string][] = WINDOWS.map((d) => [String(d), `${d}d`]);
const ARMS: [string, string][] = [
  ["", "Any"],
  ["advice", "Given advice"],
  ["holdout", "Held out"],
];
// Who started a session: a person (the default), a script (`claude -p`, an SDK run), or either.
const STARTED: [string, string][] = [
  ["", "A person"],
  ["script", "A script"],
  ["all", "Either"],
];
const OUTCOMES: [string, string][] = [
  ["", "Any"],
  ["went_well", "Went well"],
  ["went_wrong", "Went wrong"],
  ["none", "Unclear"],
  ["running", "Still open"],
];

// Where a trace came from: an agent's session (its hooks), or an application's spans over OpenTelemetry (`/v1/traces`).
const SOURCES: [string, string][] = [
  ["", "All"],
  ["sessions", "Agent sessions"],
  ["otel", "OpenTelemetry"],
];
/** The most days back `otel_traces` lists. */
const OTEL_DAYS = 30;

/** The OpenTelemetry traces the reader may read over the window (at most its last 30 days), newest first. A server
 * that doesn't list them (from before, or one that refuses the op) leaves them out, and the Source filter with them. */
function useOtel(sel: Selection, on: boolean, days: number) {
  const d = Math.min(days, OTEL_DAYS);
  const key = `${JSON.stringify([sel.org, sel.team, sel.branch])}:${d}`;
  const [got, setGot] = useState<{
    key: string;
    at: number;
    a?: OtelTracesAnswer;
  } | null>(null);
  // Read again while a trace of it is running (`beat`), the rows read staying meanwhile.
  const [beat, setBeat] = useState(0);
  useEffect(() => {
    if (!on) return;
    let live = true;
    browse<OtelTracesAnswer>({ op: "otel_traces", days: d }, sel).then(
      (a) => live && setGot({ key, at: Date.now(), a }),
      () =>
        live &&
        setGot((old) =>
          old?.key === key && old.a
            ? { ...old, at: Date.now() }
            : { key, at: Date.now() },
        ),
    );
    return () => {
      live = false;
    };
  }, [key, on, beat]);
  const a = got?.key === key ? got.a : undefined;
  const at = got?.at ?? 0;
  const running = useMemo(
    () =>
      new Set(
        (a?.traces ?? [])
          .filter((t) => isListedRunning(t, at))
          .map((t) => t.trace_id),
      ),
    [a, at],
  );
  useEffect(() => {
    if (!on || !running.size) return;
    const t = setTimeout(() => setBeat((n) => n + 1), LIST_EVERY_MS);
    return () => clearTimeout(t);
  }, [on, running, at]);
  return {
    traces: a?.traces ?? [],
    total: a?.total ?? 0,
    days: d,
    ok: !!a,
    running,
  };
}

/** The traces a search finds beyond those loaded: where the window holds more than the list was sent, the server
 * is asked for the rows that say the words (`q`), of the whole window. A server that knows no `q` answers the list
 * again, which adds nothing. */
function useOtelSearch(sel: Selection, on: boolean, days: number, q: string) {
  const key = `${JSON.stringify([sel.org, sel.team, sel.branch])}:${days}:${q}`;
  const [got, setGot] = useState<{ key: string; traces: OtelListed[] } | null>(
    null,
  );
  useEffect(() => {
    if (!on || !q) return;
    let live = true;
    browse<OtelTracesAnswer>({ op: "otel_traces", days, q }, sel).then(
      (a) => live && setGot({ key, traces: a.traces }),
      () => live && setGot({ key, traces: [] }),
    );
    return () => {
      live = false;
    };
  }, [key, on]);
  return on && q && got?.key === key ? got.traces : NONE;
}
const NONE: OtelListed[] = [];

/** When an OpenTelemetry trace started (µs), as a session's `asked_at`. */
const otelAt = (t: OtelListed) => Date.parse(t.started_at) * 1000;

/** What a source hands the list: its rows, the next page, its tiles, and what it narrows by itself. */
type Source = {
  rows: Row[];
  ready: boolean;
  error?: unknown;
  /** A message in place of the list (activity turned off). */
  blocked?: string;
  retry: () => void;
  more: { next: boolean; load: () => void; busy: boolean };
  tiles: Tile[];
  /** Whether the server searches and filters by advice (else the list does). */
  narrowed: boolean;
  /** The sessions as the server answered them, with what each used and cost (`agent_sessions`). */
  answer?: Answer;
  raw?: AgentRow[];
  /** Everyone's, from a server that lists only the reader's own: read from the answer log instead. */
  older?: boolean;
};

/** The reader's own sessions with an agent (`agent_sessions`), or that agent's folder where the server has no op; or,
 * an admin's (`everyone`), every person's with every agent, or the one picked (`user`). */
function useSessions(
  sel: Selection,
  on: boolean,
  everyone: boolean,
  user: string,
  agent: string,
  days: Days,
  q: string,
  arm: string,
  outcome: string,
  kind: string,
  started: string,
): Source {
  const req = useMemo(
    () => ({
      op: "agent_sessions",
      ...(everyone
        ? { whose: "all", ...(user ? { user } : {}) }
        : { harness: agent }),
      days,
      ...(q ? { q } : {}),
      ...(arm ? { arm } : {}),
      ...(outcome ? { outcome } : {}),
      ...(kind ? { kind } : {}),
      ...(started === "all" ? {} : { automated: started === "script" }),
    }),
    [everyone, user, agent, days, q, arm, outcome, kind, started],
  );
  const key = `${JSON.stringify([sel.org, sel.team, sel.branch])}:${JSON.stringify(req)}`;
  const [n, setN] = useState(0);
  const [got, setGot] = useState<{
    key: string;
    data?: Answer;
    filed?: Row[];
    error?: unknown;
    /** Everyone's, where the server lists only the reader's own: the answer log lists them instead. */
    older?: boolean;
  } | null>(null);
  useEffect(() => {
    if (!on || (!everyone && !agent)) return;
    let live = true;
    browse<Answer>(req, sel).then(
      (data) =>
        // A server before `whose` lists the reader's own whatever was asked: not everyone's.
        live &&
        setGot(
          everyone && data.of !== "everyone"
            ? { key, older: true }
            : { key, data },
        ),
      (error: unknown) =>
        everyone
          ? live &&
            setGot(
              error instanceof ApiError && error.status === 400
                ? { key, older: true }
                : { key, error },
            )
          : browse<Listing>(
              { op: "ls", path: ["sessions", agent], limit: 1000 },
              sel,
            ).then(
              (l) =>
                live &&
                setGot({
                  key,
                  filed: l.children
                    .filter((c) => c.episode_id)
                    .map((c) => ({
                      id: c.episode_id!,
                      episode: c.episode_id!,
                      title: c.title || c.name,
                      at: c.occurred_at ?? c.latest ?? 0,
                      held: false,
                      notes: [],
                    })),
                }),
              (error: unknown) => live && setGot({ key, error }),
            ),
    );
    return () => {
      live = false;
    };
  }, [key, n, on]);
  const cur = got?.key === key ? got : null;
  const data = cur?.data;
  const [more, setMore] = useState<{
    key: string;
    rows: AgentRow[];
    next: string | null;
  } | null>(null);
  const [busy, setBusy] = useState(false);
  const extra = more?.key === key ? more : null;
  const next = extra ? extra.next : (data?.next ?? null);
  const raw = useMemo(
    () => [...(data?.rows ?? []), ...(extra?.rows ?? [])],
    [data, extra],
  );
  const rows = useMemo(
    () =>
      cur?.filed ??
      [...(data?.rows ?? []), ...(extra?.rows ?? [])].map(
        (r): Row => ({
          id: r.id,
          title: r.title || "(no request)",
          at: r.asked_at,
          user: r.user,
          held: r.arm === "holdout",
          outcome: r.running ? "running" : (r.outcome ?? undefined),
          notes: r.notes.map((x) => ({
            key: x.key,
            name: x.situation || x.category || x.key,
          })),
        }),
      ),
    [cur, data, extra],
  );
  const t = data?.totals;
  return {
    rows,
    ready: !!cur,
    error: cur?.error,
    retry: () => setN((x) => x + 1),
    more: {
      next: !!next,
      busy,
      load: async () => {
        if (!next || busy) return;
        setBusy(true);
        try {
          const page = await browse<Answer>({ ...req, after: next }, sel);
          setMore({
            key,
            rows: [...(extra?.rows ?? []), ...page.rows],
            next: page.next,
          });
        } finally {
          setBusy(false);
        }
      },
    },
    tiles: t
      ? [
          ["Sessions", t.sessions, `in ${data!.days} days`],
          [
            "Advice served",
            t.advice.sessions,
            `of ${everyone ? "" : "your "}${plural(t.sessions, "session")}`,
          ],
          ["Held out", t.holdout.sessions, "sessions, to compare"],
        ]
      : // The folder says nothing of advice: the count shows once the server lists sessions with it.
        [
          ["Sessions", rows.length, "listed"],
          ["Advice served", null, "not counted by this server yet"],
        ],
    narrowed: !!data,
    answer: data,
    raw,
    older: !!cur?.older,
  };
}

/** Every person's sessions and runs from the answer log, or one person's. */
function useEveryone(
  sel: Selection,
  on: boolean,
  days: Days,
  user: string,
): Source & { people: string[] } {
  const pages = usePages(
    sel,
    on
      ? {
          op: "activity",
          sinceDays: days,
          ...(user ? { user } : {}),
          limit: 100,
          light: true,
        }
      : null,
  );
  const off =
    pages.error instanceof ApiError &&
    pages.error.status === 403 &&
    /activity/i.test(pages.error.message);
  const rows = useMemo(
    () =>
      asked(pages.entries)
        .filter((e: Entry) => e.kind !== "answer")
        .map((e: Entry): Row => {
          const served = e.session?.served ?? [];
          return {
            id: e.id,
            title:
              plainQuestion(e.question || e.goal || "") || "(no request kept)",
            at: e.updated_at || e.asked_at,
            user: e.user,
            held:
              !served.length &&
              (e.session?.arm === "holdout" || !!e.session?.withheld?.length),
            outcome: outcomeOf(e),
            notes: served.map((key) => ({ key, name: noteName(key) })),
            topic: e.topic
              ? {
                  key: e.topic.key,
                  name: e.topic.situation || e.topic.category || e.topic.key,
                }
              : undefined,
          };
        }),
    [pages.entries],
  );
  const people = pages.data?.people ?? [];
  // Everyone's, or the one picked: their sessions and runs over the window, not only the rows read so far.
  const sessions = people
    .filter((p) => !user || p.user === user)
    .reduce((s, p) => s + p.sessions + p.runs, 0);
  return {
    rows,
    ready: !pages.loading,
    error: off ? undefined : pages.error,
    blocked: off
      ? "Activity is off for this org: admins see no one's sessions. An owner can turn it on in the org's settings."
      : undefined,
    retry: pages.reload,
    more: { next: !!pages.next, load: pages.loadMore, busy: pages.busy },
    tiles: [
      ["Sessions", sessions, `in ${days} days`],
      ["People", people.length, `active in ${days} days`],
      [
        "Advice served",
        rows.filter((r) => r.notes.length).length,
        `of ${plural(rows.length, "session")} listed`,
      ],
    ],
    narrowed: false,
    people: people.map((p) => p.user).sort(),
  };
}

/** How an activity entry went, as `agent_sessions` says it (settled by people alone), or still open. */
function outcomeOf(e: Entry): string | undefined {
  if (e.session && e.session.ended_at == null) return "running";
  return e.outcome;
}

/** A session's advice, what its row says besides what was asked, what about, by whom and when. */
function AdviceOf({ r }: { r: Row }) {
  if (r.episode) return null;
  if (r.held) return <span className="lv-tag">Held out, to compare</span>;
  if (!r.notes.length) return <span className="ap-muted">No advice</span>;
  const [first, ...rest] = r.notes;
  return (
    <>
      <span
        className="lv-tag lv-tag-team trc-note"
        title={r.notes.map((x) => x.name).join("\n")}
      >
        {first!.name}
      </span>
      {rest.length > 0 && <span className="ap-muted">+{rest.length} more</span>}
    </>
  );
}

/** Traces' tabs, an org admin's: Sessions and the team's Overview. Its other parts (the figures over time, Prompts,
 * Review queues, Test sets, Alerts) are OpenTelemetry's page now (Telemetry.tsx). */
function TracesTabs({
  overview,
  onWhose,
}: {
  overview: boolean;
  onWhose?: (whose: Whose) => void;
}) {
  if (!onWhose) return null;
  const one = (label: string, on: boolean, go: () => void, id: string) => (
    <button
      role="tab"
      aria-selected={on}
      className={`lv-tab${on ? " on" : ""}`}
      data-tab={id}
      onClick={() => !on && go()}
    >
      {label}
    </button>
  );
  return (
    <div className="trc-views" role="tablist" aria-label="Traces">
      {one("Sessions", !overview, () => onWhose("all"), "sessions")}
      {one("Overview", overview, () => onWhose("overview"), "overview")}
    </div>
  );
}

type TracesProps = Parameters<typeof TraceSessions>[0];

/** The tabs Traces had that are OpenTelemetry's page now: a link to one (`#/sessions?tab=…`) opens it there. */
const MOVED = new Set(["overview", "prompts", "review", "sets", "alerts"]);

/** OpenTelemetry's page for a link to one of Traces' old tabs, with what the tab read (its item, queue, set, …). */
export function telemetryHashOf(hash: string): string | null {
  const o = optionsOf(hash);
  const tab = o.get("tab");
  if (!tab || !MOVED.has(tab)) return null;
  const q = new URLSearchParams();
  for (const [k, v] of o)
    if (k !== "tab" && k !== "show" && k !== "open" && k !== "span")
      q.set(k, v);
  if (tab !== "overview") q.set("tab", tab);
  const rest = q.toString();
  return `#/telemetry${rest ? `?${rest}` : ""}`;
}

export function Traces(p: Omit<TracesProps, "tabs">) {
  const moved = telemetryHashOf(location.hash);
  useEffect(() => {
    if (moved)
      location.replace(`${location.pathname}${location.search}${moved}`);
  }, [moved]);
  const tabs = (
    <TracesTabs overview={p.whose === "overview"} onWhose={p.onWhose} />
  );
  return <TraceSessions {...p} tabs={tabs} />;
}

function TraceSessions({
  sel,
  whose,
  agent: named,
  user = "",
  onEpisode,
  onUser,
  onTrace,
  onAgent,
  onWhose,
  onAdvice,
  tabs,
}: {
  sel: Selection;
  whose: Whose;
  /** `mine`: the agent the link names (`sessions/<agent>`); none, the first the reader has sessions with. */
  agent?: string;
  /** `all` and `team`: the person picked (the link's `user`); none, everyone. */
  user?: string;
  onEpisode: (id: string) => void;
  /** A person picked (`all` or `team`), or none for everyone. */
  onUser: (user: string | undefined) => void;
  /** Opens a session's trace, as a page of its own: at one of its steps (1-based), when one is picked. */
  onTrace: (id: string, step?: number) => void;
  /** Lists another agent's sessions (`mine`). */
  onAgent: (agent: string) => void;
  /**
   * An org admin's: lists another's sessions (the Filter's Whose), or opens the Overview (its tab). None, the reader
   * has only their own, and no tabs.
   */
  onWhose?: (whose: Whose) => void;
  /** Opens a note on the Advice page, from the trace open beside the list. */
  onAdvice?: (note: string) => void;
  /** The page's tabs, drawn under its title. */
  tabs?: React.ReactNode;
}) {
  const mine = whose === "mine";
  const overview = whose === "overview";
  // The agents the reader has sessions with: the folders under `sessions/` (the ended days aside).
  const scope = JSON.stringify([sel.org, sel.team, sel.branch]);
  const [agents, setAgents] = useState<{ key: string; names: string[] } | null>(
    null,
  );
  useEffect(() => {
    if (!mine) return;
    let live = true;
    browse<Listing>({ op: "ls", path: ["sessions"] }, sel).then(
      (l) =>
        live &&
        setAgents({
          key: scope,
          names: l.children
            .filter((c) => c.kind === "folder" && c.name !== "ended")
            .map((c) => c.name),
        }),
      () => live && setAgents({ key: scope, names: [] }),
    );
    return () => {
      live = false;
    };
  }, [scope, mine]);
  const names = agents?.key === scope ? agents.names : null;
  const agent = named || names?.[0] || "";

  // The Filter's choices are kept between visits: a link naming none of them opens on the reader's last.
  useStickyOptions("studio.traces.filter", FILTER_KEYS);
  const [days, setDays] = useChoice("days", WINDOWS, 30);
  const [arm, setArm] = useOption("arm");
  const [outcome, setOutcome] = useOption("outcome");
  const [kind, setKind] = useOption("topic");
  const [started, setStarted] = useOption("started");
  // The session whose trace is open beside the list (`?open=<entry>`); none, the list alone.
  const [open, setOpen] = useOption("open");
  // Narrow, the open trace takes the page; its back link returns to the list until another is picked.
  const [listOnly, setListOnly] = useState(false);
  useEffect(() => setListOnly(false), [open]);
  const [typed, setTyped] = useState("");
  const [q, setQ] = useState("");
  useEffect(() => {
    const t = setTimeout(() => setQ(typed.trim()), 300);
    return () => clearTimeout(t);
  }, [typed]);

  // Where the traces listed came from (the Filter's Source), and of OpenTelemetry's, which service.
  const [source, setSource] = useOption("source");
  const [service, setService] = useOption("service");
  // The kind of OpenTelemetry trace listed (the Filter's Type): each kind opens in a view of its own.
  const [type, setType] = useOption("type");
  // Whether the OpenTelemetry traces of one session are listed as one row (the Filter's Group), which opens the
  // session's page.
  const [group, setGroup] = useOption("group");
  // A session's OpenTelemetry traces are one row unless asked for each trace: one conversation, one row.
  const bySession = group !== "trace";
  const otel = useOtel(sel, !overview, days);
  // A search reaches the traces of the window that the list wasn't sent.
  const otelMore = useOtelSearch(
    sel,
    !overview && otel.ok && otel.total > otel.traces.length,
    otel.days,
    q,
  );
  // Which of them were given feedback (the Filter's Feedback, and each row's "1 marked wrong"): any, or only those
  // something was marked wrong in.
  const [fed, setFed] = useChoice(
    "feedback",
    ["", "any", "wrong"] as const,
    "",
  );
  const feedback = useFeedbackTraces(
    sel,
    !overview && otel.ok && otel.traces.length > 0,
    days,
  );
  const given = useMemo(() => feedbackIndex(feedback), [feedback]);
  // The traces the scope's scoring rules found something in (the Filter's Auto-score, and each row's mark).
  const [scored, setScored] = useChoice("scored", ["", "auto"] as const, "");
  const autoRead = useRead<ScoredTraces>(
    sel,
    useMemo(
      () =>
        !overview && otel.ok && otel.traces.length > 0
          ? { op: "otel_scores", days: Math.min(days, OTEL_DAYS) }
          : null,
      [overview, otel.ok, otel.traces.length > 0, days],
    ),
  );
  const auto = useMemo(
    () => new Map((autoRead.a?.traces ?? []).map((t) => [t.trace_id, t])),
    [autoRead.a],
  );
  const own = useSessions(
    sel,
    !overview && (mine || !!onWhose),
    !mine,
    mine ? "" : user,
    agent,
    days,
    q,
    arm,
    outcome,
    kind,
    started,
  );
  // The sessions a script started, left out of the list (a person's alone is the default).
  const scripted = !started ? (own.answer?.automated_sessions ?? 0) : 0;
  // Where the server says what each session used and cost (it sends its days), the page is a table.
  const table = !!own.answer?.by_day;
  const kinds = own.answer?.kinds ?? [];
  // Everyone's from the answer log: where the server lists only the reader's own (or this reader isn't an admin).
  const older = !mine && !overview && (own.older || !onWhose);
  const all = useEveryone(sel, older, days, mine ? "" : user);
  const src = older ? all : own;

  // What the server doesn't narrow, the list does: the search, and given advice or held out.
  const rows = useMemo(() => {
    if (src.narrowed) return src.rows;
    const w = typed.trim().toLowerCase();
    return src.rows.filter(
      (r) =>
        (!w ||
          `${r.title} ${r.user ?? ""} ${r.topic?.name ?? ""}`
            .toLowerCase()
            .includes(w)) &&
        (!arm ||
          (arm === "holdout" ? r.held : !r.held && r.notes.length > 0)) &&
        (!outcome || r.outcome === outcome) &&
        (!kind ||
          (!!r.topic &&
            (r.topic.key === kind || r.topic.key.startsWith(`${kind}/`)))),
    );
  }, [src.rows, src.narrowed, typed, arm, outcome, kind]);
  // Everyone's topics, of the sessions listed so far (the server counts only the reader's own): most sessions first.
  const listedKinds = useMemo(() => {
    if (mine) return [];
    const by = new Map<
      string,
      { key: string; name: string; sessions: number }
    >();
    for (const r of all.rows) {
      if (!r.topic) continue;
      const k = by.get(r.topic.key) ?? { ...r.topic, sessions: 0 };
      k.sessions += 1;
      by.set(r.topic.key, k);
    }
    return [...by.values()].sort(
      (a, b) => b.sessions - a.sessions || a.name.localeCompare(b.name),
    );
  }, [mine, all.rows]);

  // The next page as the end of the list nears in its column.
  const column = useRef<HTMLElement | null>(null);
  const end = useRef<HTMLLIElement | null>(null);
  useEffect(() => {
    const el = end.current;
    if (!el || !src.more.next || src.more.busy) return;
    const seen = new IntersectionObserver(
      (es) => {
        if (!es.some((e) => e.isIntersecting)) return;
        seen.disconnect();
        src.more.load();
      },
      { root: column.current, rootMargin: "400px" },
    );
    seen.observe(el);
    return () => seen.disconnect();
  }, [src.more.next, src.more.busy, rows]);

  // The OpenTelemetry traces listed: the service picked and the words searched for. A filter only sessions answer
  // (their outcome, advice, topic or person) leaves them out, as Source "Agent sessions" does.
  const via = otel.ok ? source : "";
  const services = useMemo(
    () => [...new Set(otel.traces.map((t) => t.service))].sort(),
    [otel.traces],
  );
  const otelOffered = otel.ok && (otel.traces.length > 0 || !!source);
  const sessionOnly = !!arm || !!outcome || !!kind || !!user;
  // Those of the service picked and the words searched for, of every type: what the Type filter counts.
  const otelFound = useMemo(() => {
    if (!otel.ok || via === "sessions" || sessionOnly) return [];
    const w = typed.trim().toLowerCase();
    const found = otel.traces.filter((t) => {
      if (service && t.service !== service) return false;
      if (!w) return true;
      const spec = specOf(t.kind);
      const f = factsOfListed(t);
      return `${t.root}\n${t.service}\n${t.trace_id}\n${t.session ?? ""}\n${t.kind ?? ""}\n${spec.label}\n${spec.title(f)}\n${spec.summary(f)}`
        .toLowerCase()
        .includes(w);
    });
    if (!w || w !== q.toLowerCase() || !otelMore.length) return found;
    // With those the server found in the rest of the window, newest first.
    const have = new Set(otel.traces.map((t) => t.trace_id));
    const rest = otelMore.filter(
      (t) => !have.has(t.trace_id) && (!service || t.service === service),
    );
    return rest.length
      ? [...found, ...rest].sort((a, b) => otelAt(b) - otelAt(a))
      : found;
  }, [otel.ok, otel.traces, otelMore, q, via, sessionOnly, service, typed]);
  const otelRows = useMemo(() => {
    const said = (c: FeedbackCounts | undefined) =>
      !!c && (fed === "wrong" ? wrongOf(c) > 0 : c.feedback > 0);
    return otelFound.filter(
      (t) =>
        (!type || specOf(t.kind).kind === type) &&
        (!scored || auto.has(t.trace_id)) &&
        // Grouped by session, a session someone gave feedback on keeps its traces: its row says so.
        (!fed ||
          said(given.traces.get(t.trace_id)) ||
          (bySession && !!t.session && said(given.sessions.get(t.session)))),
    );
  }, [otelFound, type, fed, given, group, scored, auto]);
  const types = useMemo(
    () =>
      KIND_ORDER.map((k): [string, string] => [
        k,
        `${SPECS[k].label} ${otelFound.filter((t) => specOf(t.kind).kind === k).length.toLocaleString()}`,
      ]),
    [otelFound],
  );
  // The table's rows: the sessions as the server ordered them, each OpenTelemetry trace in among them by when it
  // started. Until the last page of sessions is read, only those down to the oldest session read: an older trace
  // would otherwise sit above sessions not read yet.
  const items = useMemo(() => {
    // A type is an OpenTelemetry trace's: picking one leaves the sessions out, as Source does.
    const sess = via === "otel" || type || fed || scored ? [] : (own.raw ?? []);
    const floor =
      via === "" && own.more.next && sess.length
        ? Math.min(...sess.map((r) => r.asked_at))
        : -Infinity;
    // A session its hooks recorded is one row with its OpenTelemetry traces: they open from it, not as a row more.
    const threads = new Set(
      sess.map((r) => r.thread).filter((t): t is string => !!t),
    );
    // A trace shared by sessions is listed as each session's part: one a hook recorded reads its own part.
    const folded = (t: OtelListed) => !!t.session && threads.has(t.session);
    const listed = otelRows.filter(
      (t) => otelAt(t) >= floor && !bySessionPart(t).every(folded),
    );
    // Grouped by session, a session's traces are one row, where its newest sits; a trace of no session is its own.
    const ot: Grouped[] = bySession
      ? groupBySession(listed.flatMap(bySessionPart).filter((t) => !folded(t)))
      : listed.map((o) => ({ o }));
    const at = (x: Grouped) => otelAt("g" in x ? x.g.traces[0]! : x.o);
    const out: ({ s: AgentRow } | Grouped)[] = [];
    let j = 0;
    for (const r of sess) {
      while (j < ot.length && at(ot[j]!) > r.asked_at) out.push(ot[j++]!);
      out.push({ s: r });
    }
    while (j < ot.length) out.push(ot[j++]!);
    return out;
  }, [own.raw, own.more.next, otelRows, via, type, fed, scored, group]);
  // What the list says of the OpenTelemetry traces in it: a window cut to their 30 days, the newest 200 alone.
  const otelNote =
    via !== "sessions" && otel.ok && otelRows.length > 0
      ? [
          days > OTEL_DAYS
            ? `OpenTelemetry traces go back ${OTEL_DAYS} days at most: those listed are from the last ${OTEL_DAYS}.`
            : "",
          otel.total > otel.traces.length
            ? `The newest ${otel.traces.length.toLocaleString()} of ${otel.total.toLocaleString()} OpenTelemetry traces are listed.`
            : "",
        ]
          .filter(Boolean)
          .join(" ")
      : "";
  const sourceFilter = otelOffered && (
    <>
      <FilterSection title="Source">
        <Seg
          label="Source"
          items={SOURCES}
          on={via}
          set={(v) => setSource(v || null)}
        />
      </FilterSection>
      {via !== "sessions" && services.length > 1 && (
        <FilterSection title="Service">
          <Pick
            label="Service"
            items={[
              ["", "Any"],
              ...services.map((x): [string, string] => [x, x]),
            ]}
            on={service}
            set={(v) => setService(v || null)}
          />
        </FilterSection>
      )}
      {via !== "sessions" && otel.traces.length > 0 && (
        <FilterSection title="Type">
          <Pick
            label="Type"
            items={[["", "Any"], ...types]}
            on={type}
            set={(v) => setType(v || null)}
          />
        </FilterSection>
      )}
      {via !== "sessions" &&
        feedback &&
        (feedback.total > 0 || feedback.total_sessions > 0 || !!fed) && (
          <FilterSection title="Feedback">
            <Seg
              label="Feedback"
              items={[
                ["", "Any"],
                ["any", "Has feedback"],
                ["wrong", "Marked wrong"],
              ]}
              on={fed}
              set={(v) => setFed((v || "") as typeof fed)}
            />
          </FilterSection>
        )}
      {via !== "sessions" && (auto.size > 0 || !!scored) && (
        <FilterSection title="Auto-score">
          <Seg
            label="Auto-score"
            items={[
              ["", "Any"],
              ["auto", "Has auto-score"],
            ]}
            on={scored}
            set={(v) => setScored((v || "") as typeof scored)}
          />
        </FilterSection>
      )}
      {via !== "sessions" && otel.traces.some((t) => t.session) && (
        <FilterSection title="Group OpenTelemetry traces">
          <Seg
            label="Group OpenTelemetry traces"
            items={[
              ["", "By session"],
              ["trace", "Each trace"],
            ]}
            on={bySession ? "" : "trace"}
            set={(v) => setGroup(v || null)}
          />
        </FilterSection>
      )}
    </>
  );
  // Each session's OpenTelemetry traces, by the session they name: a session its hooks recorded reads them.
  const tracesOf = useMemo(() => {
    const by = new Map<string, OtelListed[]>();
    for (const t of otelRows.flatMap(bySessionPart))
      if (t.session) by.set(t.session, [...(by.get(t.session) ?? []), t]);
    return by;
  }, [otelRows]);
  // A session's feedback as its grouped row counts it: what was said of the session, and of each of its traces.
  const sessionFeedback = (
    session: string,
    traces: OtelListed[],
  ): FeedbackCounts | undefined => {
    const all = [
      given.sessions.get(session),
      ...traces.map((t) => given.traces.get(t.trace_id)),
    ].filter((c): c is FeedbackCounts => !!c);
    if (!all.length) return undefined;
    const sum = (of: (c: FeedbackCounts) => number) =>
      all.reduce((a, c) => a + of(c), 0);
    return {
      feedback: sum((c) => c.feedback),
      good: sum((c) => c.good),
      bad: sum((c) => c.bad),
      relabelled: sum((c) => c.relabelled),
    };
  };
  // The table: the columns shown and the order sorted in, then what is ticked (by what each row opens), with a
  // shift-click ticking every row between it and the last ticked.
  const view = useTableView(
    whose !== "mine" && !user,
    items.some((x) => "s" in x),
  );
  const [ticked, setTicked] = useState<string[]>([]);
  const lastTick = useRef<string | null>(null);
  const rowOf = (x: { s: AgentRow } | Grouped): TRow =>
    "s" in x
      ? rowOfSession(x.s, x.s.thread ? tracesOf.get(x.s.thread) : undefined)
      : "g" in x
        ? rowOfGroup(
            x.g.session,
            x.g.traces,
            sessionFeedback(x.g.session, x.g.traces),
          )
        : rowOfOtel(
            x.o,
            given.traces.get(x.o.trace_id),
            auto.get(x.o.trace_id),
            otel.running.has(x.o.trace_id),
          );
  const tableOf = (
    who: boolean,
    list: ({ s: AgentRow } | Grouped)[],
    tail?: React.ReactNode,
  ) => {
    const rows = sortRows(list.map(rowOf), (r) => r, view.sort);
    const keys = rows.map((r) => r.key);
    const on = new Set(ticked.filter((k) => keys.includes(k)));
    const flipOne = (k: string, shift: boolean) => {
      const from = lastTick.current ? keys.indexOf(lastTick.current) : -1;
      const to = keys.indexOf(k);
      setTicked((old) => {
        const set = new Set(old);
        const turnOn = !set.has(k);
        const span =
          shift && from >= 0
            ? keys.slice(Math.min(from, to), Math.max(from, to) + 1)
            : [k];
        for (const x of span)
          if (turnOn) set.add(x);
          else set.delete(x);
        return [...set];
      });
      lastTick.current = k;
    };
    return (
      <>
        <TableHead
          view={view}
          all={rows.length > 0 && on.size === rows.length}
          some={on.size > 0}
          flipAll={() => setTicked(on.size === rows.length ? [] : keys)}
        />
        <ul className="lv-items">
          {rows.map((r) => (
            <TableRow
              key={r.key}
              r={r}
              view={view}
              on={r.key === open}
              ticked={on.has(r.key)}
              flip={(shift) => flipOne(r.key, shift)}
              pick={() => {
                setListOnly(false);
                setOpen(r.key);
              }}
            />
          ))}
          {tail}
        </ul>
        <SelectBar
          rows={rows.filter((r) => on.has(r.key))}
          sortedNote={
            view.sorted && src.more.next
              ? `Sorted among the ${rows.length.toLocaleString()} read so far`
              : undefined
          }
          onCompare={(x, y) =>
            onTrace(
              otelCompareId(x.replace(/^otel:/, ""), y.replace(/^otel:/, "")),
            )
          }
          onClear={() => setTicked([])}
        />
      </>
    );
  };

  const split = useRef<HTMLDivElement>(null);
  useFill(split, src.ready && !src.error && !src.blocked && !overview);
  const picked = !!open && !listOnly;
  // ↑ and ↓ move along the list from the row in focus; with a trace open, the one moved to opens in its place.
  const flip = (e: React.KeyboardEvent<HTMLElement>) => {
    if (e.key === "Escape" && open) {
      e.preventDefault();
      setOpen(null);
      return;
    }
    if (e.key !== "ArrowDown" && e.key !== "ArrowUp") return;
    const items = [
      ...(column.current?.querySelectorAll<HTMLButtonElement>(
        "button.lv-item",
      ) ?? []),
    ];
    const i = items.indexOf(document.activeElement as HTMLButtonElement);
    const to = i < 0 ? undefined : items[i + (e.key === "ArrowDown" ? 1 : -1)];
    if (!to) return;
    e.preventDefault();
    to.focus();
    to.scrollIntoView({ block: "nearest" });
    if (open && to.dataset.trace) setOpen(to.dataset.trace);
  };
  // The session picked, where its hooks recorded it: the OpenTelemetry traces of the same session open from it.
  const openThread = (own.raw ?? []).find((r) => r.id === open)?.thread ?? null;
  const openTraces = (openThread && tracesOf.get(openThread)) || [];
  const openCost = openTraces.some((t) => t.cost != null)
    ? openTraces.reduce((a, t) => a + (t.cost ?? 0), 0)
    : null;
  const detail = open ? (
    <article className="lv-detail trc-detail" aria-label="Trace">
      {isOtelCompare(open) ? (
        <OtelCompare
          key={open}
          sel={sel}
          id={open}
          onOpen={setOpen}
          embedded={{
            onBack: () => setListOnly(true),
            onFull: () => onTrace(open),
            onClose: () => setOpen(null),
          }}
        />
      ) : isOtelSession(open) ? (
        <OtelSession
          key={open}
          sel={sel}
          id={open}
          onOpen={setOpen}
          embedded={{
            onBack: () => setListOnly(true),
            onFull: () => onTrace(open),
            onClose: () => setOpen(null),
          }}
        />
      ) : isOtel(open) ? (
        <OtelTrace
          key={open}
          sel={sel}
          id={open}
          onOpen={setOpen}
          embedded={{
            onBack: () => setListOnly(true),
            onFull: () => onTrace(open),
            onClose: () => setOpen(null),
          }}
        />
      ) : (
        <Trace
          key={open}
          sel={sel}
          id={open}
          traced={
            <>
              {openTraces.length > 0 && openThread && (
                <p className="ap-muted ap-small lv-pad trs-traced">
                  {openTraces[0]!.service} sent{" "}
                  {plural(openTraces.length, "OpenTelemetry trace")} of this
                  session too, with each tool call&rsquo;s output and each model
                  call&rsquo;s time and cost
                  {openCost != null && (
                    <>
                      : {money(openCost)} in all, its sub-agents&rsquo; model
                      calls included
                    </>
                  )}
                  .{" "}
                  <button
                    type="button"
                    className="ap-link"
                    onClick={() => setOpen(otelSessionId(openThread))}
                  >
                    Open its traces
                  </button>
                </p>
              )}
            </>
          }
          onUser={onUser}
          onEpisode={onEpisode}
          onOpen={setOpen}
          onAdvice={onAdvice}
          embedded={{
            onBack: () => setListOnly(true),
            onFull: () => onTrace(open),
            onClose: () => setOpen(null),
          }}
        />
      )}
    </article>
  ) : null;

  const lede =
    whose === "mine"
      ? "Your sessions with your agents, newest first, with the advice each was given."
      : whose === "all"
        ? "Everyone's sessions and runs, newest first, with the advice each was given."
        : whose === "overview"
          ? "The team side by side: who uses the agent, whose sessions taught advice that helped others, and what shipped."
          : "The team's sessions and runs, person by person, with the advice each was given.";
  const people = mine ? [] : older ? all.people : (own.answer?.people ?? []);
  // Whose each session is, a column of its own: in everyone's list, no person picked.
  const who = whose !== "mine" && !user;

  return (
    <div className="studio ap lr ad trc">
      <header className="lv-top">
        <div>
          <h1>Traces</h1>
          <p className="ap-muted">{lede}</p>
        </div>
      </header>
      {tabs}
      {overview ? (
        <>
          <ListBar open={false}>
            <SearchBox
              value={typed}
              onChange={setTyped}
              label="Search people"
            />
            <SortFilter
              modal={FILTER_MODAL}
              narrowed={!!started || days !== 30}
              onClear={() => {
                // Every filter back to its default, what is kept for the next visit too.
                setOptions(CLEARED);
                setStarted(null);
                setDays(30);
              }}
            >
              <FilterSection title="Started by">
                <Seg
                  label="Started by"
                  items={STARTED}
                  on={started}
                  set={(v) => setStarted(v || null)}
                />
              </FilterSection>
              <FilterSection title="Period">
                <Seg
                  label="Period"
                  items={PERIODS}
                  on={String(days)}
                  set={(v) => setDays(Number(v) as Days)}
                />
              </FilterSection>
            </SortFilter>
          </ListBar>
          <TeamOverview
            sel={sel}
            days={days}
            started={started}
            q={typed}
            onUser={onUser}
            onTrace={onTrace}
          />
        </>
      ) : mine && names && !names.length && !named ? (
        <>
          {/* An admin's Whose stays, so everyone's sessions are a click away when their own are none; and the
              OpenTelemetry traces the reader may read, with their own filters. */}
          {(onWhose || otelOffered) && (
            <ListBar open={picked}>
              {otelOffered && (
                <SearchBox
                  value={typed}
                  onChange={setTyped}
                  label="Search traces"
                />
              )}
              <SortFilter
                modal={FILTER_MODAL}
                narrowed={!!onWhose || !!via || !!service || days !== 30}
                onClear={() => {
                  // Every filter back to its default, what is kept for the next visit too.
                  setOptions(CLEARED);
                  setSource(null);
                  setService(null);
                  setDays(30);
                  if (onWhose) onWhose("all");
                }}
              >
                {sourceFilter}
                {onWhose && (
                  <FilterSection title="Whose">
                    <Seg
                      label="Whose"
                      items={WHOSE}
                      on={whose}
                      set={(w) => w !== whose && onWhose(w)}
                    />
                  </FilterSection>
                )}
                {otelOffered && (
                  <FilterSection title="Period">
                    <Seg
                      label="Period"
                      items={PERIODS}
                      on={String(days)}
                      set={(v) => setDays(Number(v) as Days)}
                    />
                  </FilterSection>
                )}
              </SortFilter>
              {otelOffered && <ColumnsMenu view={view} />}
            </ListBar>
          )}
          <p className="ap-pad ap-muted">
            No sessions of yours yet. They show here once an agent with AmpUp
            Memory's hooks ends one.
            {onWhose && (
              <>
                {" "}
                <button
                  type="button"
                  className="ap-link trc-all"
                  onClick={() => onWhose("all")}
                >
                  See everyone&rsquo;s
                </button>
              </>
            )}
          </p>
          {otelRows.length > 0 && (
            <div ref={split} className={splitClass(!!open, picked)}>
              <aside
                className="lv-list lv-cols-trace-table"
                style={gridOf(view.cols)}
                aria-label="Traces"
                ref={column}
                onKeyDown={flip}
              >
                {otelNote && (
                  <p className="ap-muted ap-small lv-pad trs-otel-note">
                    {otelNote}
                  </p>
                )}
                {tableOf(
                  false,
                  bySession
                    ? groupBySession(otelRows)
                    : otelRows.map((o) => ({ o })),
                )}
              </aside>
              {detail}
            </div>
          )}
        </>
      ) : src.blocked ? (
        <p className="ap-pad ap-muted">{src.blocked}</p>
      ) : src.error ? (
        <p className="ap-pad ap-error" role="alert">
          {errorText(src.error)}{" "}
          <button className="ap-btn2" onClick={src.retry}>
            Try again
          </button>
        </p>
      ) : !src.ready ? (
        open ? (
          // A trace opened by its link shows at once; the list it sits beside comes when it has been read (a
          // list worked out again can take seconds, and the trace never needs it).
          <div className={splitClass(true, picked)}>
            <aside className="lv-list" aria-label="Sessions" aria-busy="true">
              <p className="ap-pad ap-muted">Reading the sessions…</p>
            </aside>
            {detail}
          </div>
        ) : (
          <p className="ap-pad ap-muted">Reading the sessions…</p>
        )
      ) : table ? (
        <>
          {/* The headline figures first, then the search and filter over the table (the tiles count what the filter
              leaves). They count sessions alone, so with none in the window they would only say "—": not shown. */}
          {via !== "otel" && own.answer!.totals.sessions > 0 && (
            <StatTiles
              totals={own.answer!.totals}
              days={own.answer!.days}
              byDay={own.answer!.by_day!}
            />
          )}
          <ListBar open={picked}>
            <SearchBox
              value={typed}
              onChange={setTyped}
              label={otelOffered ? "Search traces" : "Search sessions"}
            />
            <SortFilter
              modal={FILTER_MODAL}
              narrowed={
                // The reader's own, or the team's: to an admin, a narrowing of everyone's.
                (!!onWhose && whose !== "all") ||
                !!arm ||
                !!outcome ||
                !!kind ||
                !!started ||
                days !== 30 ||
                !!user ||
                (!!named && named !== names?.[0]) ||
                !!via ||
                !!service ||
                !!scored
              }
              onClear={() => {
                // Every filter back to its default, what is kept for the next visit too.
                setOptions(CLEARED);
                setScored("");
                setArm(null);
                setOutcome(null);
                setKind(null);
                setStarted(null);
                setDays(30);
                setSource(null);
                setService(null);
                // Everyone's, as the list's Clear: the person and the agent go with the view.
                if (onWhose && whose !== "all") return onWhose("all");
                if (user) return onUser(undefined);
                if (mine && names?.[0] && agent !== names[0]) onAgent(names[0]);
              }}
            >
              {sourceFilter}
              {onWhose && (
                <FilterSection title="Whose">
                  <Seg
                    label="Whose"
                    items={WHOSE}
                    on={whose}
                    set={(w) => w !== whose && onWhose(w)}
                  />
                </FilterSection>
              )}
              {!mine && (
                <FilterSection title="Person">
                  <Pick
                    label="Person"
                    items={[
                      ["", "Everyone"],
                      ...people.map((p): [string, string] => [p, p]),
                    ]}
                    on={user}
                    set={(p) => onUser(p || undefined)}
                  />
                </FilterSection>
              )}
              {mine && (names?.length ?? 0) > 1 && (
                <FilterSection title="Agent">
                  <Pick
                    label="Agent"
                    items={names!.map((a): [string, string] => [
                      a,
                      humanize(a),
                    ])}
                    on={agent}
                    set={onAgent}
                  />
                </FilterSection>
              )}
              {kinds.length > 0 && (
                <FilterSection title="Topic">
                  <Pick
                    label="Topic"
                    items={[
                      ["", "Any"],
                      ...kinds.map((k): [string, string] => [
                        k.key,
                        `${k.situation || k.category || k.key} (${k.sessions})`,
                      ]),
                    ]}
                    on={kind}
                    set={(v) => setKind(v || null)}
                  />
                </FilterSection>
              )}
              <FilterSection title="Outcome">
                <Seg
                  label="Outcome"
                  items={OUTCOMES}
                  on={outcome}
                  set={(v) => setOutcome(v || null)}
                />
              </FilterSection>
              <FilterSection title="Started by">
                <Seg
                  label="Started by"
                  items={STARTED}
                  on={started}
                  set={(v) => setStarted(v || null)}
                />
              </FilterSection>
              <FilterSection title="Advice">
                <Seg
                  label="Advice"
                  items={ARMS}
                  on={arm}
                  set={(v) => setArm(v || null)}
                />
              </FilterSection>
              <FilterSection title="Period">
                <Seg
                  label="Period"
                  items={PERIODS}
                  on={String(days)}
                  set={(v) => setDays(Number(v) as Days)}
                />
              </FilterSection>
            </SortFilter>
            <ColumnsMenu view={view} />
          </ListBar>
          {/* Beside an open trace, the list keeps the height they would take. */}
          {!open && via !== "otel" && (
            <Insights
              list={own.answer!.insights ?? []}
              onTopic={(k) => setKind(k)}
              everyone={!mine}
            />
          )}
          <div ref={split} className={splitClass(!!open, picked)}>
            <aside
              className={`lv-list lv-cols-trace-table${who ? " lv-cols-who" : ""}`}
              style={gridOf(view.cols)}
              aria-label="Sessions"
              ref={column}
              onKeyDown={flip}
            >
              {otelNote && (
                <p className="ap-muted ap-small lv-pad trs-otel-note">
                  {otelNote}
                </p>
              )}
              {items.length ? (
                // Reaching its last row reads the next page.
                tableOf(who, items, <li ref={end} aria-hidden />)
              ) : (
                <p className="ap-muted lv-pad">
                  {typed ||
                  arm ||
                  outcome ||
                  kind ||
                  started ||
                  service ||
                  fed ||
                  type
                    ? "Nothing matches."
                    : via === "otel"
                      ? `No OpenTelemetry traces in the last ${Math.min(days, OTEL_DAYS)} days.`
                      : `No ${otel.ok ? "traces" : "sessions"} in the last ${days} days.`}
                </p>
              )}
              {src.more.busy && (
                <p className="ap-muted ap-small lv-pad">Reading more…</p>
              )}
              {scripted > 0 && !src.more.next && (
                <p className="ap-muted ap-small lv-pad">
                  {scripted === 1
                    ? "1 session"
                    : `${scripted.toLocaleString()} sessions`}{" "}
                  run by scripts (<code>claude -p</code>, an SDK){" "}
                  {scripted === 1 ? "is" : "are"} hidden.{" "}
                  <button
                    className="trs-show"
                    onClick={() => setStarted("all")}
                  >
                    Show them too
                  </button>
                </p>
              )}
            </aside>
            {detail}
          </div>
        </>
      ) : (
        <>
          <ListBar open={picked}>
            <SearchBox
              value={typed}
              onChange={setTyped}
              label="Search sessions"
            />
            <SortFilter
              modal={FILTER_MODAL}
              narrowed={
                (!!onWhose && whose !== "all") ||
                !!arm ||
                !!outcome ||
                (!mine && !!kind) ||
                days !== 30 ||
                !!user ||
                (!!named && named !== names?.[0])
              }
              onClear={() => {
                // Every filter back to its default, what is kept for the next visit too.
                setOptions(CLEARED);
                setArm(null);
                setOutcome(null);
                setKind(null);
                setDays(30);
                // Everyone's, as Advice's Clear: the person and the agent go with the view.
                if (onWhose && whose !== "all") return onWhose("all");
                if (user) onUser(undefined);
                if (mine && names?.[0] && agent !== names[0]) onAgent(names[0]);
              }}
            >
              {onWhose && (
                <FilterSection title="Whose">
                  <Seg
                    label="Whose"
                    items={WHOSE}
                    on={whose}
                    set={(w) => w !== whose && onWhose(w)}
                  />
                </FilterSection>
              )}
              {!mine && (
                <FilterSection title="Person">
                  <Pick
                    label="Person"
                    items={[
                      ["", "Everyone"],
                      ...people.map((p): [string, string] => [p, p]),
                    ]}
                    on={user}
                    set={(p) => onUser(p || undefined)}
                  />
                </FilterSection>
              )}
              {mine && (names?.length ?? 0) > 1 && (
                <FilterSection title="Agent">
                  <Pick
                    label="Agent"
                    items={names!.map((a): [string, string] => [
                      a,
                      humanize(a),
                    ])}
                    on={agent}
                    set={onAgent}
                  />
                </FilterSection>
              )}
              {listedKinds.length > 0 && (
                <FilterSection title="Topic">
                  <Pick
                    label="Topic"
                    items={[
                      ["", "Any"],
                      ...listedKinds.map((k): [string, string] => [
                        k.key,
                        `${k.name} (${k.sessions})`,
                      ]),
                    ]}
                    on={kind}
                    set={(v) => setKind(v || null)}
                  />
                </FilterSection>
              )}
              <FilterSection title="Outcome">
                <Seg
                  label="Outcome"
                  items={OUTCOMES}
                  on={outcome}
                  set={(v) => setOutcome(v || null)}
                />
              </FilterSection>
              <FilterSection title="Advice">
                <Seg
                  label="Advice"
                  items={ARMS}
                  on={arm}
                  set={(v) => setArm(v || null)}
                />
              </FilterSection>
              <FilterSection title="Period">
                <Seg
                  label="Period"
                  items={PERIODS}
                  on={String(days)}
                  set={(v) => setDays(Number(v) as Days)}
                />
              </FilterSection>
            </SortFilter>
          </ListBar>
          <dl className="lv-tiles">
            {src.tiles.map(([label, value, small]) => (
              <div key={label}>
                <dt>{label}</dt>
                <dd>
                  {value === null ? "—" : value.toLocaleString()}{" "}
                  <small>{small}</small>
                </dd>
              </div>
            ))}
          </dl>
          <div ref={split} className={splitClass(!!open, picked)}>
            <aside
              className={`lv-list lv-cols-traces${who ? " lv-cols-who" : ""}`}
              aria-label="Sessions"
              ref={column}
              onKeyDown={flip}
            >
              {rows.length > 0 && (
                <div className="lv-thead" aria-hidden>
                  <span>Session</span>
                  {who && <span>Person</span>}
                  <span>Topic</span>
                  <span>Advice</span>
                  <span>When</span>
                </div>
              )}
              {rows.length ? (
                <ul className="lv-items">
                  {rows.map((r) => (
                    <li key={r.id}>
                      <button
                        className={`lv-item${r.id === open ? " on" : ""}`}
                        aria-current={r.id === open || undefined}
                        data-trace={r.episode ? undefined : r.id}
                        onClick={() => {
                          if (r.episode) return onEpisode(r.episode);
                          setListOnly(false);
                          setOpen(r.id);
                        }}
                      >
                        <span className="lv-item-top">
                          <span className="lv-item-title">{r.title}</span>
                          {r.at ? (
                            <span className="lv-item-ago" title={when(r.at)}>
                              {ago(r.at)}
                            </span>
                          ) : null}
                        </span>
                        <span className="lv-item-meta">
                          {who && (
                            <span className="lv-c ap-muted trc-who">
                              {r.user ?? ""}
                            </span>
                          )}
                          <span
                            className="lv-c ap-muted trc-topic"
                            title={r.topic?.name}
                          >
                            {r.topic?.name ?? ""}
                          </span>
                          <span className="lv-c trc-advice">
                            <AdviceOf r={r} />
                          </span>
                        </span>
                      </button>
                    </li>
                  ))}
                  <li ref={end} aria-hidden />
                </ul>
              ) : (
                <p className="ap-muted lv-pad">
                  {typed || arm || outcome || kind
                    ? "Nothing matches."
                    : `No sessions in the last ${days} days.`}
                </p>
              )}
              {src.more.busy && (
                <p className="ap-muted ap-small lv-pad">Reading more…</p>
              )}
            </aside>
            {detail}
          </div>
        </>
      )}
    </div>
  );
}
