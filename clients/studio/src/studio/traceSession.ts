// A session of OpenTelemetry traces, as its page and the list's grouped rows read it: the traces that name one
// session (`gen_ai.conversation.id`, `session.id`), in the order they ran, apart from the background work the session
// caused. From `/browse {op: "otel_traces", session}`'s rows alone, so the page, the list and the trace check
// (tools/dev/otel-traces) say the same of a session.
import type { OtelListed } from "./otelSteps";
import { specOf } from "./traceKinds";

/** What a span link says it is on a background job's root: the trace it names caused the job. */
export const CAUSED_BY = "caused_by";

/** The kinds memory's own background work on a record is traced as. */
const BACKGROUND = new Set(["extraction", "judge"]);

/** Whether a trace is background work, not a turn of its session: an extraction or a fact check, or any job that
 * names what caused it. */
export const isBackground = (t: OtelListed): boolean =>
  BACKGROUND.has(specOf(t.kind).kind) || !!t.links?.some((l) => l.kind === CAUSED_BY);

const startMs = (t: OtelListed) => Date.parse(t.started_at);

export interface SessionTurn {
  /** Which turn of the session it is, from 1. */
  n: number;
  t: OtelListed;
  /** Where it starts and ends on the session's clock, 0 to 1. */
  from: number;
  to: number;
}

export interface SessionModel {
  session: string;
  turns: SessionTurn[];
  /** What memory did with the session: its own background traces and those linked on from it, in the order they
   * ran. */
  background: OtelListed[];
  /** The session's clock: its first trace's start and its last one's end (ms since the epoch). */
  t0: number;
  t1: number;
  /** Its turns' durations added up (ms): the time worked, apart from the time between turns. */
  workingMs: number;
  /** What its turns' model calls used and reported costing; null where none said. */
  tokens: number | null;
  cost: number | null;
  /** Its turns' failed spans, and how many turns failed (their root did). */
  errors: number;
  failedTurns: number;
}

/** A session from its traces (`traces`, any order) and the traces linked to them (`linked`). */
export function sessionModel(session: string, traces: OtelListed[], linked: OtelListed[] = []): SessionModel {
  const inOrder = (a: OtelListed, b: OtelListed) => startMs(a) - startMs(b) || a.trace_id.localeCompare(b.trace_id);
  const own = [...traces].sort(inOrder);
  const turnsOf = own.filter((t) => !isBackground(t));
  const background = [...own.filter(isBackground), ...linked].sort(inOrder);
  // The clock is the conversation's: its turns', or, for a session of background work alone, that work's.
  const timed = turnsOf.length ? turnsOf : background;
  const t0 = timed.length ? Math.min(...timed.map(startMs)) : 0;
  const t1 = timed.length ? Math.max(...timed.map((t) => startMs(t) + t.duration_ms)) : 0;
  const span = Math.max(1, t1 - t0);
  const sum = (of: (t: OtelListed) => number | null | undefined) => {
    const said = turnsOf.map(of).filter((x): x is number => x != null);
    return said.length ? said.reduce((a, b) => a + b, 0) : null;
  };
  return {
    session,
    turns: turnsOf.map((t, i) => ({
      n: i + 1,
      t,
      from: (startMs(t) - t0) / span,
      to: Math.min(1, (startMs(t) + t.duration_ms - t0) / span),
    })),
    background,
    t0,
    t1,
    workingMs: turnsOf.reduce((a, t) => a + t.duration_ms, 0),
    tokens: sum((t) => (t.input_tokens == null ? null : t.input_tokens + (t.output_tokens ?? 0))),
    cost: sum((t) => t.cost),
    errors: turnsOf.reduce((a, t) => a + t.errors, 0),
    failedTurns: turnsOf.filter((t) => t.failed).length,
  };
}

/** A list's traces grouped by session: each session's traces as one entry, where its newest trace sits in the
 * list, and a trace that names no session as itself. The order given is kept (the list's: newest first). */
export type Grouped = { o: OtelListed } | { g: { session: string; traces: OtelListed[] } };
export function groupBySession(rows: OtelListed[]): Grouped[] {
  const out: Grouped[] = [];
  const at = new Map<string, OtelListed[]>();
  for (const t of rows) {
    if (!t.session) {
      out.push({ o: t });
      continue;
    }
    const of = at.get(t.session);
    if (of) of.push(t);
    else {
      const traces = [t];
      at.set(t.session, traces);
      out.push({ g: { session: t.session, traces } });
    }
  }
  // A session one listed trace names is that trace's row: its chip, on its page, opens the session.
  // A trace shared by sessions stays in each session's group: as a row of its own, its parts would be one row twice.
  return out.map((x) => ("g" in x && x.g.traces.length === 1 && !x.g.traces[0]!.sessions ? { o: x.g.traces[0]! } : x));
}
