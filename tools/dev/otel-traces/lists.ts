// What tools/dev/otel-traces/check.sh asserts of test sets and review queues as Studio's OpenTelemetry page (Review queues, Test sets)
// read them (traceLists.ts): on its own receiver alone (it writes), with the fixtures sent there,
//   - a set holds a judged span with the reply it should have given and a trace with a label and a note; the set's
//     list counts two, each item reads the input and output its span holds now and what it should have been, the
//     export is two lines of JSON with the same, and a removed item is gone from the set, its count and the export;
//   - a queue whose rule is "failed" lets in the failed traces by itself, one whose rule is a judge's outcome lets
//     in that judge's spans, and one with no rule holds only what is added by hand; each list's counts say so;
//   - Next takes the item that waited longest and the queue counts it taken, Next with it and the next one nobody
//     holds skipped takes a third,
//     feedback on a taken trace finishes it ("done by feedback"), Done finishes one without ("marked"), and Next on
//     a queue with nothing left answers none.
import {
  countsOf,
  expectedOf,
  keyOf,
  linesOf,
  nextBody,
  queueAddBody,
  ruleOf,
  ruleText,
  setAddBody,
  targetOf,
  textOf,
  NO_RULE,
  type NextAnswer,
  type QueueAnswer,
  type QueuesAnswer,
  type SetAnswer,
  type SetExport,
  type SetsAnswer,
} from "../../../clients/studio/src/studio/traceLists";
import { feedbackBody } from "../../../clients/studio/src/studio/traceFeedback";
import { spansOf, isCall, type OtelRow } from "../../../clients/studio/src/studio/otelSteps";
import type { Browse } from "./check";
import type { Post } from "./feedback";
import type { Fixture } from "./fixtures";

export async function checkLists(
  browse: Browse,
  post: Post,
  say: (line: string) => void = console.log,
  opts: { fixtures?: Fixture[] } = {},
): Promise<boolean> {
  const judge = opts.fixtures?.find((f) => f.view === "judge");
  const other = opts.fixtures?.find((f) => f.view === "request") ?? opts.fixtures?.find((f) => f !== judge);
  if (!judge || !other) {
    say("lists: not checked (no fixtures were sent here, and the check doesn't write to a receiver it didn't fill)");
    return true;
  }
  const failed: string[] = [];
  const write = async <T>(path: string, body: Record<string, unknown>): Promise<T | null> => {
    const r = await post(path, body);
    if (r.status !== 200) {
      failed.push(`${path} ${JSON.stringify(body)} was answered ${r.status}: ${JSON.stringify(r.body)}`);
      return null;
    }
    return r.body as T;
  };
  const run = `${Date.now()}`;

  // A test set: a judged span with its expected reply, and a whole trace with a label and a note.
  const { spans } = await browse<{ spans: OtelRow[] }>({ op: "otel_trace", trace_id: judge.traceId });
  const call = spansOf(spans).filter(isCall)[0]!;
  const made = await write<{ set: { id: string; name: string } }>("/traces/sets", { op: "create", name: `check set ${run}` });
  if (!made) return report(say, failed);
  const set = made.set.id;
  const span = { trace_id: judge.traceId, span_id: call.id };
  const whole = { trace_id: other.traceId };
  await write("/traces/sets", setAddBody(set, span, { expected: "v: fact (confidence 0.90)", note: "a procedure the team repeats" }));
  await write("/traces/sets", setAddBody(set, whole, { expected: "escalate", label: true, note: "  should have handed over  " }));
  const listed = (await browse<SetsAnswer>({ op: "otel_sets" })).sets.find((s) => s.id === set);
  if (listed?.items !== 2) failed.push(`the sets list counts ${listed?.items} items in the new set, not 2`);
  let one = await browse<SetAnswer>({ op: "otel_set", set });
  const a = one.items.find((i) => keyOf(i) === keyOf(span));
  const b = one.items.find((i) => keyOf(i) === keyOf(whole));
  if (one.total !== 2 || !a || !b) failed.push(`the set reads ${one.total} items: ${one.items.map(keyOf).join(", ")}`);
  if (a && !textOf(a.input)) failed.push("the span's item reads no input");
  if (a && !textOf(a.output)) failed.push("the span's item reads no output");
  if (a && JSON.stringify(expectedOf(a)) !== JSON.stringify({ kind: "text", text: "v: fact (confidence 0.90)" }))
    failed.push(`the span's item says it should have been ${JSON.stringify(expectedOf(a))}`);
  if (b && JSON.stringify(expectedOf(b)) !== JSON.stringify({ kind: "label", text: "escalate" }))
    failed.push(`the trace's item says it should have been ${JSON.stringify(expectedOf(b))}`);
  if (b && b.note !== "should have handed over") failed.push(`the trace's item's note reads ${JSON.stringify(b?.note)}`);
  if (a && !a.mine) failed.push("an item the reader added isn't marked theirs");
  let exported = await browse<SetExport>({ op: "otel_set_export", set });
  let lines = linesOf(exported);
  if (lines.length !== 2 || exported.lines !== 2) failed.push(`the export holds ${lines.length} lines (it says ${exported.lines}), not 2`);
  if (!lines.some((l) => l.span_id === call.id && l.expected === "v: fact (confidence 0.90)" && Array.isArray(l.input)))
    failed.push("the export has no line for the span with its input and expected reply");
  await write("/traces/sets", { op: "remove", set, ...targetOf(whole) });
  one = await browse<SetAnswer>({ op: "otel_set", set });
  exported = await browse<SetExport>({ op: "otel_set_export", set });
  lines = linesOf(exported);
  if (one.total !== 1 || one.items.some((i) => keyOf(i) === keyOf(whole))) failed.push(`after a removal the set reads ${one.total} items`);
  if (lines.length !== 1) failed.push(`after a removal the export holds ${lines.length} lines`);
  if ((await browse<SetsAnswer>({ op: "otel_sets" })).sets.find((s) => s.id === set)?.items !== 1) failed.push("after a removal the sets list doesn't count 1");

  // Queues: failures by a rule, a judge's outcome by a rule, and one by hand.
  const errorRule = ruleOf({ ...NO_RULE, error: true })!;
  const judgeRule = ruleOf({ ...NO_RULE, outcome: "dropped" })!;
  if (ruleText(errorRule) !== "failed" || ruleText(undefined) !== "added by hand") failed.push(`a rule reads "${ruleText(errorRule)}"`);
  const q = async (name: string, rule?: object) =>
    (await write<{ queue: { id: string } }>("/traces/queues", { op: "create", name: `${name} ${run}`, ...(rule ? { rule } : {}) }))?.queue.id ?? "";
  const qFailed = await q("failed", errorRule);
  const qJudge = await q("dropped", judgeRule);
  const qHand = await q("by hand");
  await write("/traces/queues", queueAddBody(qHand, whole, "look at the tone"));
  const read = (queue: string) => browse<QueueAnswer>({ op: "otel_queue", queue, days: 1 });
  const all = await browse<QueuesAnswer>({ op: "otel_queues", days: 1 });
  const row = (id: string) => all.queues.find((x) => x.id === id);
  if (row(qHand)?.waiting !== 1 || countsOf(row(qHand)!) !== "1 waiting · 0 taken · 0 done")
    failed.push(`the queue by hand counts "${row(qHand) ? countsOf(row(qHand)!) : "nothing"}", not 1 waiting`);
  const fq = await read(qFailed);
  const failures = opts.fixtures!.filter((f) => /error/.test(f.summary));
  for (const f of failures)
    if (!fq.items.some((i) => i.trace_id === f.traceId)) failed.push(`the failed queue doesn't hold ${f.name}, whose summary says "${f.summary}"`);
  if (fq.items.some((i) => i.by !== "rule" || i.kind !== "trace")) failed.push("an item the error rule let in isn't the rule's trace");
  if (row(qFailed)?.waiting !== fq.waiting) failed.push("the queues list and the queue count the failed queue's waiting apart");
  const jq = await read(qJudge);
  if (!jq.items.some((i) => i.trace_id === judge.traceId && i.kind === "span")) failed.push("the judge's dropped spans didn't enter the outcome queue as spans");
  const hq = await read(qHand);
  if (hq.items.length !== 1 || hq.items[0]!.by !== "hand" || hq.items[0]!.note !== "look at the tone") failed.push(`the queue by hand reads ${JSON.stringify(hq.items)}`);

  // Work the queue by hand: Next takes it, feedback finishes it, and then nothing is left.
  const took = await write<NextAnswer>("/traces/queues", nextBody(qHand, 1));
  if (took?.item?.trace_id !== whole.trace_id || took.item.state !== "taken") failed.push(`Next took ${JSON.stringify(took?.item)}`);
  if ((await read(qHand)).taken !== 1) failed.push("a taken item isn't counted taken");
  await write("/traces/feedback", feedbackBody(whole, { value: "bad", note: "handed over too late" }));
  const after = await read(qHand);
  if (after.done !== 1 || after.items[0]?.done_by !== "feedback") failed.push(`after feedback the queue by hand reads ${JSON.stringify(after.items[0])}`);
  const none = await write<NextAnswer>("/traces/queues", nextBody(qHand, 1));
  if (none && none.item !== null) failed.push("Next on a queue with nothing left took something");
  await write("/traces/feedback", feedbackBody(whole, "withdraw"));

  // Work the failed queue: Skip passes over what was taken, Done finishes without feedback.
  if (fq.waiting >= 2) {
    const first = await write<NextAnswer>("/traces/queues", nextBody(qFailed, 1));
    const again = await write<NextAnswer>("/traces/queues", nextBody(qFailed, 1));
    if (first?.item && again?.item && keyOf(again.item) !== keyOf(first.item)) failed.push("Next again took another item, not the one held");
    // Passed over: the item held, and the one nobody holds that Next would take after it.
    const untaken = (await read(qFailed)).items.find((i) => i.state === "waiting");
    const skip = [first!.item!, ...(untaken && fq.waiting >= 3 ? [untaken] : [])];
    const second = first?.item ? await write<NextAnswer>("/traces/queues", nextBody(qFailed, 1, skip)) : null;
    if (!second?.item || skip.some((x) => keyOf(x) === keyOf(second.item!)))
      failed.push(`Next with ${skip.length} items skipped took ${second?.item ? keyOf(second.item) : "nothing"}, one of them`);
    if (second?.item) {
      await write("/traces/queues", { op: "done", queue: qFailed, ...targetOf(second.item) });
      const it = (await read(qFailed)).items.find((i) => keyOf(i) === keyOf(second.item!));
      if (it?.state !== "done" || it.done_by !== "marked") failed.push(`an item marked done reads ${JSON.stringify(it)}`);
    }
  } else failed.push(`the failed queue holds ${fq.waiting} waiting, too few to check Skip`);

  return report(say, failed);
}

function report(say: (line: string) => void, failed: string[]): boolean {
  if (failed.length) {
    say(`FAILED lists (${failed.length}):\n  ${failed.join("\n  ")}`);
    return false;
  }
  say("lists ok");
  return true;
}
