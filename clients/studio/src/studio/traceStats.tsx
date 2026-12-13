// The reader's own sessions with an agent as numbers (Traces.tsx's `mine` view, from `/browse {op:
// "agent_sessions"}`): tiles over the window, each with its days as bars, then the sessions as a list, each opening
// its trace beside it (Traces.tsx). A figure nothing has said yet reads "—" with why,
// never 0: a new memory has sessions before it has outcomes, usage or a holdout to compare.
import "./traces.css";
import { when } from "../memory/format";
import { WentChip } from "./sessionTable";
import { otelId, otelSessionId, type OtelListed } from "./otelSteps";
import { badgeOf, type FeedbackCounts } from "./traceFeedback";
import { factsOfListed, specOf } from "./traceKinds";
import { failuresSaid } from "./traceModel";

export type Named = { key: string; category: string; situation: string };
export type Arm = { sessions: number; with_outcome: number; went_well: number };
export type ModelUse = {
  input: number;
  cache_write: number;
  cache_read: number;
  output: number;
  calls: number;
  cost_usd: number | null;
};
export type AgentRow = {
  id: string;
  /** Whose it is, in everyone's list (`whose: "all"`). */
  user?: string;
  title: string;
  asked_at: number;
  arm: "advice" | "holdout";
  notes: Named[];
  kind?: Named | null;
  outcome?: "went_well" | "went_wrong" | "none";
  outcome_by?: string | null;
  running?: boolean;
  automated?: boolean;
  harness?: string | null;
  backfilled?: boolean;
  repo?: string | null;
  prs?: number;
  episode_id?: string | null;
  tool_calls?: number | null;
  /** Of its tool calls, those that failed; none from a client before it counted them. */
  tool_errors?: number | null;
  tools?: Record<string, { calls: number; errors: number }> | null;
  turns?: number | null;
  tokens?: number | null;
  cost_usd?: number | null;
  priced?: boolean | null;
  models?: Record<string, ModelUse> | null;
};
export type Totals = {
  sessions: number;
  with_outcome?: number;
  went_well?: number;
  with_usage?: number;
  priced?: number;
  cost_usd?: number | null;
  tokens?: number;
  turns?: number;
  tool_calls?: number;
  /** The tool calls of the sessions whose client counted failures, and how many failed. */
  tool_calls_checked?: number;
  tool_errors?: number;
  advice: Arm;
  holdout: Arm;
};
export type Day = {
  day: string | null;
  sessions: number;
  with_outcome: number;
  went_well: number;
  with_usage: number;
  priced: number;
  cost_usd: number | null;
  tool_calls: number;
  tool_calls_checked?: number;
  tool_errors?: number;
};

/** The fewest sessions with an outcome, in each arm, before the two are set beside each other. */
export const COMPARE_MIN = 3;

const pct = (a: number, b: number) => `${Math.round((100 * a) / b)}%`;

/** Dollars as a person reads them: cents under $10, whole dollars past it. */
export function money(usd: number): string {
  if (usd > 0 && usd < 0.01) return "<$0.01";
  return usd < 10
    ? `$${usd.toFixed(2)}`
    : `$${Math.round(usd).toLocaleString()}`;
}

/** A count as a person reads it: 2.1M, 870k, 940. */
export function count(n: number): string {
  if (n >= 1e9) return `${(n / 1e9).toFixed(1)}B`;
  if (n >= 1e6) return `${(n / 1e6).toFixed(1)}M`;
  if (n >= 1e4) return `${Math.round(n / 1e3)}k`;
  return n.toLocaleString();
}

/** How long ago, as a table's narrow column says it: 12m, 18h, 3d, 5w. */
export function since(us: number): string {
  const m = Math.max(0, (Date.now() * 1000 - us) / 60e6);
  if (m < 60) return `${Math.max(1, Math.round(m))}m`;
  if (m < 48 * 60) return `${Math.round(m / 60)}h`;
  if (m < 14 * 1440) return `${Math.round(m / 1440)}d`;
  return `${Math.round(m / 10080)}w`;
}

const perDay = (n: number, days: number) => {
  const x = n / days;
  return x >= 10 || x === 0 ? Math.round(x).toLocaleString() : x.toFixed(1);
};

/** A day's bars; a day with nothing to say is a stub, the last day is the one lit. */
function Bars({ values, label }: { values: (number | null)[]; label: string }) {
  const max = Math.max(0, ...values.map((v) => v ?? 0));
  return (
    <span className="trs-bars" role="img" aria-label={label}>
      {values.map((v, i) => (
        <span
          key={i}
          className={
            v === null
              ? "trs-bar trs-bar-none"
              : i === values.length - 1
                ? "trs-bar trs-bar-last"
                : "trs-bar"
          }
          style={{
            height:
              v === null || max === 0
                ? undefined
                : `${Math.max(6, (100 * v) / max)}%`,
          }}
        />
      ))}
    </span>
  );
}

type Tile = {
  label: string;
  value: string;
  small: string;
  /** What the small line reads as: better, worse, or neither. */
  tone?: "ok" | "bad";
  bars?: React.ReactNode;
  title?: string;
};

/** The tiles over the window: sessions a day, how many went well, spend a session, tool calls a session, and sessions
 * given advice against those held out (once there are enough of each). */
export function StatTiles({
  totals: t,
  days,
  byDay,
}: {
  totals: Totals;
  days: number;
  byDay: Day[];
}) {
  const withOutcome = t.with_outcome ?? 0;
  const withUsage = t.with_usage ?? 0;
  const priced = t.priced ?? 0;
  // The window's days, oldest first, at most 30 bars: a 90-day window shows its last 30.
  const shown = byDay.slice(-30);
  const tiles: (Tile | null)[] = [
    {
      label: "Sessions / day",
      value: perDay(t.sessions, days),
      small: `${t.sessions.toLocaleString()} in ${days} days`,
      bars: (
        <Bars values={shown.map((d) => d.sessions)} label="Sessions each day" />
      ),
    },
    withOutcome
      ? {
          label: "Went well",
          value: pct(t.went_well ?? 0, withOutcome),
          small: `of ${withOutcome.toLocaleString()} with an outcome`,
          bars: (
            <Bars
              values={shown.map((d) =>
                d.with_outcome ? d.went_well / d.with_outcome : null,
              )}
              label="Share that went well each day"
            />
          ),
          title:
            "Settled by what became of its pull requests, the person's rating, or how they answered its requests.",
        }
      : { label: "Went well", value: "—", small: "no outcome settled yet" },
    // A session's spend, over the sessions priced: a day's average would spread a few priced sessions over the whole
    // window (most sessions send no usage), and read far below what one session costs.
    priced && t.cost_usd != null
      ? {
          label: "Spend / session",
          value: money(t.cost_usd / priced),
          small: `${money(t.cost_usd)} over ${priced.toLocaleString()} priced ${priced === 1 ? "session" : "sessions"}`,
          bars: (
            <Bars
              values={shown.map((d) =>
                d.priced && d.cost_usd != null ? d.cost_usd / d.priced : null,
              )}
              label="Spend a session each day"
            />
          ),
          title: `At list price, over the ${priced.toLocaleString()} sessions whose usage was sent and priced.`,
        }
      : {
          label: "Spend / session",
          value: "—",
          small: withUsage ? "no model with a list price" : "no usage sent yet",
        },
    t.tool_calls_checked
      ? {
          label: "Tool calls failed",
          value: `${((100 * (t.tool_errors ?? 0)) / t.tool_calls_checked).toFixed(1)}%`,
          small: `${(t.tool_errors ?? 0).toLocaleString()} of ${t.tool_calls_checked.toLocaleString()} calls`,
          bars: (
            <Bars
              values={shown.map((d) =>
                d.tool_calls_checked
                  ? (d.tool_errors ?? 0) / d.tool_calls_checked
                  : null,
              )}
              label="Share of tool calls that failed each day"
            />
          ),
          title: "Over the sessions whose hook client counted failed calls.",
        }
      : withUsage
        ? {
            label: "Tool calls / session",
            value: perDay(t.tool_calls ?? 0, withUsage),
            small: `${count(Math.round((t.tokens ?? 0) / withUsage))} tokens a session`,
            bars: (
              <Bars
                values={shown.map((d) =>
                  d.with_usage ? d.tool_calls / d.with_usage : null,
                )}
                label="Tool calls a session each day"
              />
            ),
          }
        : {
            label: "Tool calls / session",
            value: "—",
            small: "no usage sent yet",
          },
    compare(t.advice, t.holdout),
  ];
  return (
    <dl className="trs-tiles">
      {tiles
        .flatMap((x) => (x ? [x] : []))
        .map((x) => (
          <div key={x.label} title={x.title}>
            <dt>{x.label}</dt>
            <dd>
              <span className="trs-fig">
                <span className="trs-value">{x.value}</span>
                <small className={x.tone ? `trs-${x.tone}` : undefined}>
                  {x.small}
                </small>
              </span>
              {x.bars}
            </dd>
          </div>
        ))}
    </dl>
  );
}

/** Sessions given advice against those held out: how many of each went well, once each arm has enough. Until then, no
 * tile: a dash would say only that there is nothing to compare yet. */
function compare(a: Arm, h: Arm): Tile | null {
  const label = "Advice vs held out";
  if (a.with_outcome < COMPARE_MIN || h.with_outcome < COMPARE_MIN) return null;
  const ra = a.went_well / a.with_outcome;
  const rh = h.went_well / h.with_outcome;
  return {
    label,
    value: `${Math.round(100 * ra)}% vs ${Math.round(100 * rh)}%`,
    small: "went well",
    tone: ra > rh ? "ok" : ra < rh ? "bad" : undefined,
    title: `Given advice: ${a.went_well} of ${a.with_outcome} went well. Held out: ${h.went_well} of ${h.with_outcome}.`,
  };
}

const topicName = (k: Named) => k.situation || k.category || k.key;

function Outcome({ r }: { r: AgentRow }) {
  if (r.running) return <WentChip went="open" />;
  if (r.outcome === "went_well") return <WentChip went={true} />;
  if (r.outcome === "went_wrong") return <WentChip went={false} />;
  return <span className="ap-muted lv-t">—</span>;
}

function AdviceCell({ r }: { r: AgentRow }) {
  if (r.arm === "holdout") return <span className="lv-tag">Held out</span>;
  if (!r.notes.length) return <span className="ap-muted">No advice</span>;
  return (
    <span
      className="lv-tag lv-tag-team"
      title={r.notes.map(topicName).join("\n")}
    >
      {r.notes.length === 1 ? "1 note" : `${r.notes.length} notes`}
    </span>
  );
}

const num = (
  n: number | null | undefined,
  f: (n: number) => string = (n) => n.toLocaleString(),
) => (n == null ? <span className="ap-muted">—</span> : f(n));

/** A tool as a person reads it: an MCP tool by its own name (`mcp__plugin_x_y__search_memory`: search_memory). */
const toolName = (t: string) =>
  t.startsWith("mcp__") ? t.split("__").slice(-1)[0] || t : t;

/** The list's header, as wide as the list lays its rows out in columns (`lv-cols-trace-table`). */
export function TraceHead({ who }: { who: boolean }) {
  return (
    <div className="lv-thead" aria-hidden>
      <span>Request</span>
      {who && <span>Person</span>}
      <span title="A session's topic; an OpenTelemetry trace's type">Topic / Type</span>
      <span title="How a session went; an OpenTelemetry trace's summary, as its type writes it">Outcome / Summary</span>
      <span className="lv-c-num" title="Model replies">
        Turns
      </span>
      <span className="lv-c-num">Tools</span>
      <span className="lv-c-num">Tokens</span>
      <span className="lv-c-num">Cost</span>
      <span>Advice</span>
      <span>When</span>
    </div>
  );
}

/** A session in the list: what was asked and when, then how it went, what it cost and the advice it had. Wide, its
 * parts line up under `TraceHead`; beside an open trace, it stacks: the request, then outcome, cost and advice. */
export function TraceItem({
  r,
  who,
  on,
  pick,
}: {
  r: AgentRow;
  who: boolean;
  on: boolean;
  pick: () => void;
}) {
  return (
    <li>
      <button
        className={`lv-item${on ? " on" : ""}`}
        aria-current={on || undefined}
        data-trace={r.id}
        onClick={pick}
      >
        <span className="lv-item-top">
          <span className="lv-item-title" title={r.title}>
            {r.title || "(no request)"}
            {(r.automated || r.backfilled) && (
              <span className="ap-muted ap-small">
                {" "}
                · {r.automated ? "a script's" : "backfilled"}
              </span>
            )}
          </span>
          <span className="lv-item-ago" title={when(r.asked_at)}>
            {since(r.asked_at)}
          </span>
        </span>
        <span className="lv-item-meta">
          {who && (
            <span className="lv-c ap-muted trc-who" title={r.user}>
              {r.user ?? ""}
            </span>
          )}
          <span
            className="lv-c lv-c-t ap-muted"
            title={r.kind ? topicName(r.kind) : undefined}
          >
            {r.kind ? topicName(r.kind) : "—"}
          </span>
          <span className="lv-c">
            <Outcome r={r} />
          </span>
          <span className="lv-c lv-c-t lv-c-num trs-mono">{num(r.turns)}</span>
          <span className="lv-c lv-c-t lv-c-num trs-mono">
            {num(r.tool_calls)}
          </span>
          <span className="lv-c lv-c-t lv-c-num trs-mono">
            {num(r.tokens, count)}
          </span>
          <span className="lv-c lv-c-num trs-mono">
            {r.cost_usd == null ? (
              <span className="lv-t ap-muted">—</span>
            ) : (
              money(r.cost_usd)
            )}
          </span>
          <span className="lv-c lv-c-end">
            <AdviceCell r={r} />
          </span>
        </span>
      </button>
    </li>
  );
}

/** A length of time from milliseconds, as a table's narrow column says it: 840ms, 3.2s, 4m. */
function ms(n: number): string {
  if (n < 1000) return `${Math.round(n)}ms`;
  if (n < 10_000) return `${(n / 1000).toFixed(1)}s`;
  if (n < 60_000) return `${Math.round(n / 1000)}s`;
  return n < 3_600_000
    ? `${Math.round(n / 60_000)}m`
    : `${(n / 3_600_000).toFixed(1)}h`;
}

/** What a row says of the feedback on its trace or session: "2 marked wrong" in red, else "has feedback". */
function FeedbackBadge({ fb }: { fb?: FeedbackCounts }) {
  const badge = badgeOf(fb);
  if (!badge) return null;
  return (
    <span className={`trs-fb${badge.wrong ? " trs-fb-wrong" : ""}`} data-feedback={badge.wrong ? "wrong" : "any"}>
      {badge.text}
    </span>
  );
}

/** An OpenTelemetry trace in the list (`otel_traces`), under the same columns as a session: its title as its kind
 * writes it (traceKinds.ts), its service, root span and how long it took under it, its kind where a session says its
 * topic, and its kind's one-line summary where a session says how it went (its failures in red), then its model
 * calls as its turns, its tool runs as its tools, and what its calls used and cost. Advice the list doesn't read. */
export function OtelItem({
  t,
  fb,
  who,
  on,
  pick,
  running,
  tick,
  auto,
}: {
  t: OtelListed;
  /** The feedback given on it and its spans, where any was: its row says "1 marked wrong", or "has feedback". */
  fb?: FeedbackCounts;
  who: boolean;
  on: boolean;
  pick: () => void;
  /** It is still under way (traceLive.ts): its row says so in place of how long it took. */
  running?: boolean;
  /** What the scope's scoring rules found in it, where anything: its row says so, apart from people's feedback. */
  auto?: { hits: number; rules: Record<string, number> };
  /** Its tick box, where two traces can be ticked to compare. */
  tick?: { on: boolean; flip: () => void };
}) {
  const at = Date.parse(t.started_at) * 1000;
  const dash = <span className="ap-muted">—</span>;
  const spec = specOf(t.kind);
  const facts = factsOfListed(t);
  const title = spec.title(facts);
  // The summary's last part says its failures, where any: drawn apart, in red.
  const failed = failuresSaid(t.errors, !!t.failed);
  const summary = spec.summary(facts);
  const plain = failed && summary.endsWith(failed) ? summary.slice(0, -failed.length).replace(/ · $/, "") : summary;
  return (
    <li className={tick ? `trs-tickable${tick.on ? " trs-ticked" : ""}` : undefined}>
      {tick && (
        <input
          type="checkbox"
          className="trs-tick"
          checked={tick.on}
          onChange={tick.flip}
          aria-label={`Tick to compare: ${title || t.trace_id}`}
          title="Tick two traces to compare them"
        />
      )}
      <button
        className={`lv-item trs-otel${on ? " on" : ""}`}
        aria-current={on || undefined}
        data-running={running || undefined}
        data-trace={otelId(t.trace_id)}
        data-trace-kind={spec.kind}
        onClick={pick}
      >
        <span className="lv-item-top">
          <span className="lv-item-title" title={title}>
            {title || "(no root span)"}
            <span className="trs-otel-tag">
              OTel · {t.service}
              {t.root && t.root !== title ? ` · ${t.root}` : ""} ·{" "}
              {running ? <span className="trs-running">running</span> : ms(t.duration_ms)}
            </span>
          </span>
          <span className="lv-item-ago" title={when(at)}>
            {since(at)}
          </span>
        </span>
        <span className="lv-item-meta">
          {who && (
            <span
              className="lv-c ap-muted trc-who"
              title={`service.name: ${t.service}`}
            >
              {t.service}
            </span>
          )}
          <span className="lv-c lv-c-t">
            <span className="lv-chip trs-type" title="Its type: the view it opens in">
              {spec.label}
            </span>
          </span>
          <span className="lv-c trs-summary" title={summary}>
            {plain}
            {failed && (
              <span className="trs-failed">
                {plain ? " · " : ""}
                {failed}
              </span>
            )}
            <FeedbackBadge fb={fb} />
            {auto && (
              <span className="trs-auto" data-auto={auto.hits} title={`Found by the scoring rules as it was stored: ${Object.entries(auto.rules).map(([r, n]) => `${r} ×${n}`).join(", ")}`}>
                auto · {Object.keys(auto.rules).join(", ")}
              </span>
            )}
          </span>
          <span
            className="lv-c lv-c-t lv-c-num trs-mono"
            title="Its model calls"
          >
            {t.calls == null ? dash : t.calls.toLocaleString()}
          </span>
          <span className="lv-c lv-c-t lv-c-num trs-mono" title="Its tool runs">
            {t.tools == null ? dash : t.tools.toLocaleString()}
          </span>
          <span className="lv-c lv-c-t lv-c-num trs-mono">
            {t.input_tokens == null
              ? dash
              : count(t.input_tokens + (t.output_tokens ?? 0))}
          </span>
          <span
            className="lv-c lv-c-num trs-mono"
            title="As the spans reported it"
          >
            {t.cost ? money(t.cost) : <span className="lv-t ap-muted">—</span>}
          </span>
          <span className="lv-c lv-c-end">{dash}</span>
        </span>
      </button>
    </li>
  );
}

/** A session of OpenTelemetry traces as one row of the list grouped by session: its id, how many traces and of
 * which kinds, and what they add up to. It opens the session's page. */
export function OtelSessionItem({
  session,
  traces,
  fb,
  who,
  on,
  pick,
}: {
  session: string;
  /** The feedback on the session and on its traces, added up. */
  fb?: FeedbackCounts;
  /** Its traces among those listed, newest first. */
  traces: OtelListed[];
  who: boolean;
  on: boolean;
  pick: () => void;
}) {
  const at = Date.parse(traces[0]!.started_at) * 1000;
  const dash = <span className="ap-muted">—</span>;
  const services = [...new Set(traces.map((t) => t.service))];
  const sum = (of: (t: OtelListed) => number | null | undefined) => {
    const said = traces.map(of).filter((x): x is number => x != null);
    return said.length ? said.reduce((a, b) => a + b, 0) : null;
  };
  const kinds = new Map<string, number>();
  for (const t of traces) kinds.set(specOf(t.kind).label, (kinds.get(specOf(t.kind).label) ?? 0) + 1);
  const summary = [...kinds].map(([label, n]) => `${n} ${label.toLowerCase()}`).join(" · ");
  const errors = traces.reduce((a, t) => a + t.errors, 0);
  const failed = failuresSaid(errors, traces.some((t) => t.failed));
  const [calls, tools, tokens, cost] = [
    sum((t) => t.calls),
    sum((t) => t.tools),
    sum((t) => (t.input_tokens == null ? null : t.input_tokens + (t.output_tokens ?? 0))),
    sum((t) => t.cost),
  ];
  return (
    <li>
      <button
        className={`lv-item trs-otel trs-session${on ? " on" : ""}`}
        aria-current={on || undefined}
        data-trace={otelSessionId(session)}
        data-session-traces={traces.length}
        onClick={pick}
      >
        <span className="lv-item-top">
          <span className="lv-item-title" title={session}>
            Session {session}
            <span className="trs-otel-tag">
              OTel · {services.join(", ")} · {traces.length.toLocaleString()} trace{traces.length === 1 ? "" : "s"}
            </span>
          </span>
          <span className="lv-item-ago" title={when(at)}>
            {since(at)}
          </span>
        </span>
        <span className="lv-item-meta">
          {who && <span className="lv-c ap-muted trc-who">{services[0]}</span>}
          <span className="lv-c lv-c-t">
            <span className="lv-chip trs-type" title="Every trace of one session">
              Session
            </span>
          </span>
          <span className="lv-c trs-summary" title={summary}>
            {summary}
            {failed && <span className="trs-failed"> · {failed}</span>}
            <FeedbackBadge fb={fb} />
          </span>
          <span className="lv-c lv-c-t lv-c-num trs-mono">{calls == null ? dash : calls.toLocaleString()}</span>
          <span className="lv-c lv-c-t lv-c-num trs-mono">{tools == null ? dash : tools.toLocaleString()}</span>
          <span className="lv-c lv-c-t lv-c-num trs-mono">{tokens == null ? dash : count(tokens)}</span>
          <span className="lv-c lv-c-num trs-mono">{cost ? money(cost) : <span className="lv-t ap-muted">—</span>}</span>
          <span className="lv-c lv-c-end">{dash}</span>
        </span>
      </button>
    </li>
  );
}

export type Insight =
  | {
      type: "cost";
      kind: Named;
      priced: number;
      median_usd: number;
      overall_median_usd: number;
    }
  | {
      type: "went_wrong";
      kind: Named;
      with_outcome: number;
      went_well: number;
      overall: { with_outcome: number; went_well: number };
    }
  | { type: "no_advice"; kind: Named; sessions: number }
  | {
      type: "tool";
      tool: string;
      calls: number;
      errors: number;
      overall: { calls: number; errors: number };
    };

function said(
  i: Insight,
  everyone = false,
): { tag: string; tone: string; title: string; line: string } {
  const topic = "kind" in i ? topicName(i.kind) : "";
  switch (i.type) {
    case "cost": {
      const x = i.median_usd / i.overall_median_usd;
      return {
        tag: "Cost",
        tone: "warn",
        title: `${topic} costs ${x >= 10 ? Math.round(x) : x.toFixed(1)}× the median session`,
        line: `${money(i.median_usd)} at the median over ${i.priced} sessions, against ${money(i.overall_median_usd)} for all of them.`,
      };
    }
    case "went_wrong":
      return {
        tag: "Goes wrong",
        tone: "bad",
        title: `${topic} goes wrong more often`,
        line: `${i.went_well} of ${i.with_outcome} went well, against ${pct(i.overall.went_well, i.overall.with_outcome)} of all ${everyone ? "" : "your "}sessions with an outcome.`,
      };
    case "tool":
      return {
        tag: "Tools",
        tone: "bad",
        title: `${toolName(i.tool)} fails 1 call in ${Math.max(1, Math.round(i.calls / i.errors))}`,
        line: `${i.errors} of its ${i.calls} calls failed, against ${pct(i.overall.errors, i.overall.calls)} of all tool calls.`,
      };
    case "no_advice":
      return {
        tag: "No advice",
        tone: "plain",
        title: `${topic} gets no advice yet`,
        line: `None of its ${i.sessions} sessions was handed a note: there may be something worth teaching here.`,
      };
  }
}

/** The kinds of task worth a look, each opening its sessions in the table below. */
export function Insights({
  list,
  onTopic,
  everyone = false,
}: {
  list: Insight[];
  onTopic: (key: string) => void;
  /** Counted over everyone's sessions, not the reader's own. */
  everyone?: boolean;
}) {
  if (!list.length) return null;
  return (
    <section className="trs-ins" aria-label="Worth a look">
      <h2>Worth a look</h2>
      <div className="trs-ins-grid">
        {list.map((i) => {
          const s = said(i, everyone);
          const body = (
            <>
              <span className={`trs-ins-tag trs-ins-${s.tone}`}>{s.tag}</span>
              <span className="trs-ins-title">{s.title}</span>
              <span className="ap-muted trs-ins-line">{s.line}</span>
            </>
          );
          // A tool is no topic: its card says so and opens nothing.
          return i.type === "tool" ? (
            <div key={i.type} className="trs-ins-card trs-ins-still">
              {body}
            </div>
          ) : (
            <button
              key={i.type}
              className="trs-ins-card"
              onClick={() => onTopic(i.kind.key)}
            >
              {body}
              <span className="trs-ins-go">Show its sessions</span>
            </button>
          );
        })}
      </div>
    </section>
  );
}
