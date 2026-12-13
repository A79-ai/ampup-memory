// What tools/dev/otel-traces/check.sh asserts of the view each trace opens in on Studio's Traces, with Studio's own
// code (traceKinds.ts, traceModel.ts), as kinds.ts asserts each trace's kind:
//   - every trace routes to a view: its kind's own, or the generic one for a kind no view was written for;
//   - Studio reads the same kind out of a trace's spans as the server says (what it falls back to on a server from
//     before kinds);
//   - its one-line summary in the list is the one its spans give: the list's figures (its calls, tools, errors, and
//     what its root says of it) agree with the trace's own page;
//   - a fixture (fixtures.ts) opens in the view it was made for, with the summary it was made to have;
//   - each view reads its trace: a judge's table has an item a call and counts what its root says was kept and
//     dropped; an extraction's rows are its root's count, each with where it came from; an agent's waterfall folds
//     same-name siblings, marks a failure recovered and a span that never ended; a routed question's lines are
//     each by its own words with its score, most likely first.
import {
  spansOf,
  type OtelRow,
  type OtelTracesAnswer,
} from "../../../clients/studio/src/studio/otelSteps";
import { factsOf, factsOfListed, specOf } from "../../../clients/studio/src/studio/traceKinds";
import {
  KINDS,
  advice,
  extraction,
  judgement,
  kindOfSpans,
  rowsOf,
  traceModel,
} from "../../../clients/studio/src/studio/traceModel";
import type { Browse } from "./check";
import { ADVICE, TURN_ANSWERED, TURN_ASKED, type Fixture } from "./fixtures";
import { young } from "./kinds";

export async function checkViews(
  browse: Browse,
  say: (line: string) => void = console.log,
  opts: { need?: boolean; fixtures?: Fixture[]; service?: string; settledMs?: number } = {},
): Promise<boolean> {
  const failed: string[] = [];
  const list = await browse<OtelTracesAnswer>({
    op: "otel_traces",
    days: 1,
    ...(opts.service ? { service: opts.service } : {}),
  });
  const views = new Map<string, number>();
  for (const t of list.traces) {
    const fail = (why: string) => failed.push(`${t.trace_id} (${t.service} ${t.root}): ${why}`);
    const spec = specOf(t.kind);
    const known = (KINDS as readonly string[]).includes(t.kind ?? "");
    if (spec.kind !== (known ? t.kind : "generic")) fail(`a trace of kind ${String(t.kind)} opens in the ${spec.kind} view`);
    views.set(spec.kind, (views.get(spec.kind) ?? 0) + 1);
    const one = await browse<{ kind?: string | null; spans: OtelRow[]; truncated: boolean }>({
      op: "otel_trace",
      trace_id: t.trace_id,
    });
    if (one.truncated || young(one.spans, opts.settledMs)) continue;
    const spans = spansOf(one.spans);
    // A deployment's rows from before it kept kinds are listed as generic whatever their spans say.
    if ((t.kind !== "generic" || opts.need) && kindOfSpans(spans) !== t.kind) fail(`listed as ${String(t.kind)}; Studio reads ${kindOfSpans(spans)} from its spans`);
    const m = traceModel(t.trace_id, spans, one.kind);
    const listed = spec.summary(factsOfListed(t));
    const paged = spec.summary(factsOf(m));
    if (listed !== paged) fail(`the list says "${listed}"; its spans say "${paged}"`);
    if (!listed.trim()) fail("its summary is empty");
    if (!spec.title(factsOfListed(t)).trim()) fail("its title in the list is empty");

    const fixture = opts.fixtures?.find((f) => f.traceId === t.trace_id);
    if (fixture) {
      if (spec.kind !== fixture.view) fail(`the fixture of ${fixture.name} opens in the ${spec.kind} view, not ${fixture.view}`);
      if (listed !== fixture.summary) fail(`the fixture of ${fixture.name} is summarised "${listed}", not "${fixture.summary}"`);
    }
    if (spec.kind === "judge") {
      const j = judgement(m);
      if (j.items.length !== m.calls.length || !j.items.length) fail(`its table has ${j.items.length} items for ${m.calls.length} calls`);
      const a = factsOf(m).attrs;
      if (a.kept !== j.kept || a.dropped !== j.dropped)
        fail(`its table counts ${j.kept} kept and ${j.dropped} dropped; its root says ${String(a.kept)} and ${String(a.dropped)}`);
      if (j.items.some((i) => !i.statement.trim())) fail("an item of its table has no text");
      if (j.items.some((i) => !i.failed && !i.verdict)) fail("an item of its table has no verdict");
    }
    if (spec.kind === "extraction" && !m.failed.length) {
      const x = extraction(m);
      const facts = factsOf(m).attrs.facts;
      if (!x.source.trim()) fail("its view has no record to show");
      // The root counts what was kept of the reply's rows: never more than the reply holds.
      if ((fixture || opts.need) && typeof facts === "number" && x.items.length < facts) fail(`its view lists ${x.items.length} rows; its root says ${facts} facts`);
      if (fixture && x.items.some((i) => i.at == null)) fail("a row of the fixture isn't found in its record");
    }
    if (spec.kind === "advice") {
      const a = advice(m);
      const said = factsOf(m).attrs;
      if (!a.asked.trim()) fail("its view has no question to show");
      if (!a.lines.length && !a.said) fail("its view shows neither a line judged nor a router's answer");
      if (typeof said.lines === "number" && a.lines.length > said.lines) fail(`its view lists ${a.lines.length} lines; its root says ${said.lines}`);
      if (a.lines.some((l) => l.likely == null)) fail("a line of its view has no score");
      if (fixture) {
        const want = [...ADVICE.lines].sort((x, y) => y[1] - x[1]);
        if (a.frame !== ADVICE.frame) fail(`what every line was asked reads "${a.frame}"`);
        if (a.lines.map((l) => `${l.text} ${l.likely}`).join("|") !== want.map(([l, p]) => `${l} ${p}`).join("|"))
          fail(`its lines read ${a.lines.map((l) => `${l.text} ${l.likely}`).join(" | ")}`);
      }
    }
    if (fixture?.traceId.startsWith("f1c70008")) {
      // A turn whose calls carry no text: the turn's own question first, its own reply after its steps.
      const said = m.steps.map((x) => `${x.kind}: ${x.text}`);
      if (said[0] !== `user: ${TURN_ASKED}`) fail(`its conversation starts "${String(said[0])}", not with what the turn was asked`);
      if (said[said.length - 1] !== `assistant: ${TURN_ANSWERED}`)
        fail(`its conversation ends "${String(said[said.length - 1])}", not with the turn's reply`);
      if (m.steps.filter((x) => x.tool).length !== 2) fail("its two tool runs aren't steps between them");
    }
    if (fixture?.shapes) {
      const rows = rowsOf(m, "all", new Set(), new Set());
      if (!rows.some((n) => n.group)) fail("its same-name siblings aren't folded into a group");
      if (rows.length >= m.spans.length) fail("its folded rows are as many as its spans");
      if (!m.failed.some((n) => n.recovered)) fail("its failure isn't marked recovered");
      if (!rows.some((n) => n.noEnd)) fail("its span that never ended isn't marked");
      if (!rows.some((n) => n.retryOf)) fail("its retry isn't linked to the failure");
      if (m.rootFailed) fail("its root is read as failed");
      if (rowsOf(m, "errors", new Set(), new Set()).filter((n) => n.failed).length !== m.failed.length)
        fail("its Errors filter doesn't list every failure");
    }
  }
  if (opts.need)
    for (const k of KINDS) if (!views.has(k)) failed.push(`no trace opens in the ${k} view`);
  if (opts.need && opts.fixtures && !opts.fixtures.some((f) => f.kind !== f.view))
    failed.push("not covered: a kind no view was written for");
  say(`views: ${[...views].map(([k, n]) => `${k} ${n}`).join(", ") || "none"}`);
  if (failed.length) {
    say(`FAILED views (${failed.length}):\n  ${failed.slice(0, 40).join("\n  ")}`);
    return false;
  }
  say("views ok");
  return true;
}
