// What tools/dev/otel-traces/check.sh asserts of each trace's kind (crates/memstore/src/otel.rs's `trace_kind`), read
// through `/browse` as Studio's Traces reads it:
//   - the list and the trace's own answer say the same kind;
//   - a fixture (fixtures.ts) is listed as the kind it was made to be;
//   - memstore's own work says its kind where it starts the trace, with what a list says of it in a line: an
//     episode's extraction (`extract`: its source and how many facts), a round's fact check (`fact_check`: as many
//     kept and dropped as its judge calls say), a request (`request`: its route).
import {
  attrsOf,
  type OtelListed,
  type OtelRow,
  type OtelTracesAnswer,
} from "../../../clients/studio/src/studio/otelSteps";
import type { Browse } from "./check";
import type { Fixture } from "./fixtures";

/** A trace as the list says it since it says kinds. */
type Listed = OtelListed;

/** Whether a trace's last span ended less than `settledMs` ago. */
export function young(rows: OtelRow[], settledMs?: number): boolean {
  if (!settledMs) return false;
  const last = rows.reduce((m, r) => {
    const end = BigInt(r.span.endTimeUnixNano ?? "0");
    return end > m ? end : m;
  }, 0n);
  return Date.now() - Number(last / 1_000_000n) < settledMs;
}

export async function checkKinds(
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
  const traces = list.traces as Listed[];
  const kinds = new Map<string, number>();
  const seen = new Set<string>();
  for (const t of traces) {
    const fail = (why: string) => failed.push(`${t.trace_id} (${t.service} ${t.root}): ${why}`);
    if (!t.kind) {
      fail("the list says no kind");
      continue;
    }
    kinds.set(t.kind, (kinds.get(t.kind) ?? 0) + 1);
    const one = await browse<{ kind?: string | null; spans: OtelRow[] }>({
      op: "otel_trace",
      trace_id: t.trace_id,
    });
    // A trace whose work may still be under way (its root comes when it ends) is not judged yet.
    if (young(one.spans, opts.settledMs)) continue;
    if (one.kind !== t.kind) fail(`listed as ${t.kind}, opened as ${String(one.kind)}`);
    const fixture = opts.fixtures?.find((f) => f.traceId === t.trace_id);
    if (fixture) {
      seen.add(fixture.traceId);
      if (t.kind !== fixture.kind) fail(`the fixture of ${fixture.name} is listed as ${t.kind}, not ${fixture.kind}`);
      continue;
    }
    // memstore's own traces, by the task their root is named for.
    const root = one.spans.find((r) => !r.span.parentSpanId);
    if (!root || attrsOf(root.span.attributes)["memstore.task"] == null) continue;
    const a = t.attrs ?? {};
    const want = {
      extract: "extraction",
      extract_goal: "extraction",
      fact_check: "judge",
      request: "request",
      advice_route: "advice",
      advice_decide: "advice",
    }[t.root];
    // A deployment's rows from before it kept kinds are listed as generic, and say nothing more: only check.sh's
    // own run, all of it new, holds every root to its kind.
    if (t.kind === "generic" && !opts.need) continue;
    if (want && t.kind !== want) fail(`memstore's ${t.root} is listed as ${t.kind}, not ${want}`);
    // A read that failed wrote nothing down, and says no count.
    if (t.root === "extract" && ((typeof a.facts !== "number" && !t.errors) || typeof a.source !== "string"))
      fail(`an extraction's root says ${JSON.stringify(a)}, not its source and facts`);
    if (t.root === "request" && typeof a.route !== "string")
      fail(`a request's root says ${JSON.stringify(a)}, not its route`);
    if (t.root === "fact_check") {
      const said = one.spans.map((r) => attrsOf(r.span.attributes)["ampup.judge.outcome"]);
      const n = (o: string) => said.filter((x) => x === o).length;
      // A call that failed judged nothing, and its statement was kept.
      const unjudged = one.spans.filter(
        (r) => r.span.status?.code === 2 && attrsOf(r.span.attributes)["ampup.judge.outcome"] == null && r !== root,
      ).length;
      if (a.kept !== n("kept") + unjudged || a.dropped !== n("dropped"))
        fail(`its root says ${String(a.kept)} kept and ${String(a.dropped)} dropped; its calls say ${n("kept") + unjudged} and ${n("dropped")}`);
      if (n("kept") + n("dropped") + unjudged === 0) fail("no judge call says what became of its statement");
    }
  }
  for (const f of opts.fixtures ?? [])
    if (!seen.has(f.traceId)) failed.push(`the fixture of ${f.name} is not listed`);
  if (opts.need)
    for (const k of ["agent", "judge", "extraction", "request", "advice", "generic"])
      if (!kinds.has(k)) failed.push(`no trace of kind ${k}`);
  if (opts.need && !traces.some((t) => t.root === "fact_check" && t.service !== "fixture-memory"))
    failed.push("not covered: a fact check memstore made");
  say(`kinds: ${[...kinds].map(([k, n]) => `${k} ${n}`).join(", ") || "none"}`);
  if (failed.length) {
    say(`FAILED kinds (${failed.length}):\n  ${failed.slice(0, 40).join("\n  ")}`);
    return false;
  }
  say("kinds ok");
  return true;
}
