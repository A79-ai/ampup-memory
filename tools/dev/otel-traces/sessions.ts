// What tools/dev/otel-traces/check.sh asserts of sessions and linked traces, read through `/browse` as Studio's
// session page and its traces' headers read them, and laid out by Studio's own code (traceSession.ts):
//   - every listed trace that names a session is in that session's list (`otel_traces` with `session`), which is in
//     the order its traces ran;
//   - every link a listed trace names resolves both ways: the trace it links to is among its `links.to`, and it is
//     among that trace's `links.from` (`otel_trace` with `linked_from`), under the same kind;
//   - asked without its spans (`spans: false`), a trace answers with its links and no span;
//   - the fixtures' session (fixtures.ts's `SESSION`): its three turns in order, numbered from 1, with the working
//     time, clock, tokens, cost and errors they add up to; then what memory did with it, the extraction and, by its
//     link alone, the fact check; the extraction caused by the last turn, the fact check by the extraction;
//   - in check.sh's own run, memstore's own traces: a fact check links to the extraction whose statements it
//     judges and is led to from it, an extraction names the record it read as its session, and a request made in a
//     session names that session.
import {
  type OtelListed,
  type OtelRow,
  type OtelSessionAnswer,
  type OtelTraceAnswer,
  type OtelTracesAnswer,
} from "../../../clients/studio/src/studio/otelSteps";
import { CAUSED_BY, sessionModel } from "../../../clients/studio/src/studio/traceSession";
import type { Browse } from "./check";
import { SESSION, type Fixture } from "./fixtures";

/** The most sessions and the most linking traces one run reads back. */
const MOST = 40;

export async function checkSessions(
  browse: Browse,
  say: (line: string) => void = console.log,
  opts: { need?: boolean; fixtures?: Fixture[]; service?: string } = {},
): Promise<boolean> {
  const failed: string[] = [];
  const list = await browse<OtelTracesAnswer>({
    op: "otel_traces",
    days: 1,
    ...(opts.service ? { service: opts.service } : {}),
  });
  const whole = (trace_id: string) =>
    browse<OtelTraceAnswer>({ op: "otel_trace", trace_id, linked_from: true, spans: false });

  // Each session named in the list: its traces, in order.
  const sessions = new Map<string, OtelListed[]>();
  for (const t of list.traces) if (t.session) sessions.set(t.session, [...(sessions.get(t.session) ?? []), t]);
  for (const [id, traces] of [...sessions].slice(0, MOST)) {
    const a = await browse<OtelSessionAnswer>({ op: "otel_traces", session: id, days: 1 });
    const got = a.traces.map((t) => t.trace_id);
    for (const t of traces)
      if (!got.includes(t.trace_id) && a.total <= a.traces.length) failed.push(`session ${id}: its list lacks ${t.trace_id} (${t.root})`);
    if (a.traces.some((t) => t.session !== id)) failed.push(`session ${id}: its list holds a trace of another session`);
    const starts = a.traces.map((t) => t.started_at);
    if ([...starts].sort().join() !== starts.join()) failed.push(`session ${id}: its traces are not in the order they ran`);
    if (a.linked.some((t) => got.includes(t.trace_id))) failed.push(`session ${id}: a trace of it is also listed as linked to it`);
  }

  // Each link named in the list: there both ways.
  const linking = list.traces.filter((t) => t.links?.length);
  let links = 0;
  for (const t of linking.slice(0, MOST)) {
    const from = await whole(t.trace_id);
    if (from.spans.length) failed.push(`${t.trace_id} (${t.root}): asked without its spans, it answers with ${from.spans.length}`);
    for (const l of t.links ?? []) {
      links++;
      if (!from.links?.to.some((x) => x.trace.trace_id === l.trace_id && x.kind === l.kind))
        failed.push(`${t.trace_id} (${t.root}): its link to ${l.trace_id} is not among the traces it links to`);
      const to = await whole(l.trace_id);
      if (!to.links?.from?.some((x) => x.trace.trace_id === t.trace_id && x.kind === l.kind))
        failed.push(`${l.trace_id}: ${t.trace_id} (${t.root}) links to it, and is not among the traces that do`);
    }
  }

  if (opts.fixtures?.length) {
    const fail = (why: string) => failed.push(`the fixtures' session: ${why}`);
    const a = await browse<OtelSessionAnswer>({ op: "otel_traces", session: SESSION.id, days: 1 });
    const m = sessionModel(SESSION.id, a.traces, a.linked);
    const same = (x: string[], y: string[]) => x.join() === y.join();
    if (!same(m.turns.map((x) => x.t.trace_id), SESSION.turns)) fail(`its turns are ${m.turns.map((x) => x.t.trace_id).join(", ")}`);
    if (!same(m.turns.map((x) => String(x.n)), ["1", "2", "3"])) fail("its turns are not numbered from 1");
    if (m.turns.some((x) => !(x.from >= 0 && x.to <= 1 && x.from < x.to))) fail("a turn is not placed on its clock");
    if (!same(m.background.map((t) => t.trace_id), [SESSION.extraction, SESSION.factCheck]))
      fail(`what memory did with it is ${m.background.map((t) => t.trace_id).join(", ") || "nothing"}`);
    if (!same(a.linked.map((t) => t.trace_id), [SESSION.factCheck])) fail("the fact check is not reached by its link alone");
    const near = (x: number | null, y: number) => x != null && Math.abs(x - y) < 1e-6;
    const figures: [string, number | null, number][] = [
      ["working time (ms)", m.workingMs, SESSION.workingMs],
      ["clock (ms)", m.t1 - m.t0, SESSION.clockMs],
      ["tokens", m.tokens, SESSION.tokens],
      ["cost", m.cost, SESSION.cost],
      ["errors", m.errors, SESSION.errors],
      ["failed turns", m.failedTurns, SESSION.failedTurns],
    ];
    for (const [name, got, want] of figures) if (!near(got, want)) fail(`its ${name} is ${String(got)}, not ${want}`);
    // Its links, both ways, as each trace's header draws them.
    const ids = (of: { kind: string; trace: OtelListed }[] | null | undefined) =>
      (of ?? []).filter((l) => l.kind === CAUSED_BY).map((l) => l.trace.trace_id);
    const last = SESSION.turns[2]!;
    const [turn, extraction, factCheck] = await Promise.all([whole(last), whole(SESSION.extraction), whole(SESSION.factCheck)]);
    if (turn.session !== SESSION.id || extraction.session !== SESSION.id) fail("a trace of it, opened, doesn't name it");
    if (factCheck.session != null) fail("the fact check, which names no session, is given one");
    if (!same(ids(turn.links?.from), [SESSION.extraction])) fail("its last turn doesn't lead to the extraction");
    if (!same(ids(extraction.links?.to), [last])) fail("the extraction isn't caused by its last turn");
    if (!same(ids(extraction.links?.from), [SESSION.factCheck])) fail("the extraction doesn't lead to its fact check");
    if (!same(ids(factCheck.links?.to), [SESSION.extraction])) fail("the fact check isn't caused by the extraction");
    // A link to a trace never sent is left out, of the span too.
    const sent = await browse<{ spans: OtelRow[] }>({ op: "otel_trace", trace_id: SESSION.factCheck });
    const named = sent.spans.flatMap((r) => r.span.links ?? []).map((l) => l.traceId);
    if (!same(named, [SESSION.extraction])) fail(`the fact check's root, read back, links to ${named.join(", ") || "nothing"}`);
  }

  // memstore's own, in a run made to cover them.
  const own = list.traces.filter((t) => t.service !== "fixture-memory" && !opts.fixtures?.some((f) => f.traceId === t.trace_id));
  const checks = own.filter((t) => t.root === "fact_check");
  let linked = 0;
  for (const t of checks.slice(0, MOST)) {
    const a = await whole(t.trace_id);
    const causes = (a.links?.to ?? []).filter((l) => l.kind === CAUSED_BY && l.trace.root === "extract");
    if (causes.length) linked++;
    for (const c of causes) {
      const x = await whole(c.trace.trace_id);
      if (!x.links?.from?.some((l) => l.kind === CAUSED_BY && l.trace.trace_id === t.trace_id))
        failed.push(`${c.trace.trace_id} (extract): the fact check ${t.trace_id} it caused is not among what it led to`);
    }
  }
  const named = (root: string) => own.filter((t) => t.root === root && t.session).length;
  const of = (root: string) => own.filter((t) => t.root === root).length;
  if (opts.need) {
    if (!linked) failed.push("not covered: a fact check memstore made that links to its extraction");
    if (of("extract") !== named("extract")) failed.push(`${of("extract") - named("extract")} of memstore's extractions name no session or record`);
    if (!named("request")) failed.push("not covered: a request made in a session that names it");
  }
  say(
    `sessions: ${sessions.size} named by ${[...sessions.values()].reduce((a, b) => a + b.length, 0)} traces; links: ${links} from ${linking.length} traces; ` +
      `memstore's own: ${linked} of ${checks.length} fact checks link to their extraction, ${named("extract")} of ${of("extract")} extractions and ` +
      `${named("request")} of ${of("request")} requests name a session`,
  );
  if (failed.length) {
    say(`FAILED sessions (${failed.length}):\n  ${failed.slice(0, 40).join("\n  ")}`);
    return false;
  }
  say("sessions ok");
  return true;
}
