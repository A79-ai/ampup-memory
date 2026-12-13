// What tools/dev/otel-traces/check.sh asserts of feedback on traces as Studio shows it (traceFeedback.ts): on its
// own receiver alone (it writes), a reader says one judged item of the fact-check fixture was right, another should
// have been a different verdict, and the trace itself bad with a note; then
//   - the trace's feedback reads back as those three, each the reader's own, on the span or trace it was given on;
//   - the list's row for the trace says "2 marked wrong" (a corrected verdict and a bad count; a right one doesn't),
//     from `otel_feedback_traces`, and Studio's count of the trace's own records agrees with it;
//   - a changed say replaces the one before, and a withdrawn one is gone from both reads.
import {
  badgeOf,
  bySpan,
  feedbackBody,
  feedbackIndex,
  mineOf,
  recordsOn,
  saidOf,
  wrongOf,
  type FeedbackAnswer,
  type FeedbackTarget,
  type FeedbackTracesAnswer,
} from "../../../clients/studio/src/studio/traceFeedback";
import { spansOf, isCall, type OtelRow } from "../../../clients/studio/src/studio/otelSteps";
import type { Browse } from "./check";
import type { Fixture } from "./fixtures";

export type Post = (path: string, body: object) => Promise<{ status: number; body: unknown }>;

export async function checkFeedback(
  browse: Browse,
  post: Post,
  say: (line: string) => void = console.log,
  opts: { fixtures?: Fixture[] } = {},
): Promise<boolean> {
  const judge = opts.fixtures?.find((f) => f.view === "judge");
  if (!judge) {
    say("feedback: not checked (no fixtures were sent here, and the check doesn't write to a receiver it didn't fill)");
    return true;
  }
  const failed: string[] = [];
  const trace_id = judge.traceId;
  const { spans } = await browse<{ spans: OtelRow[] }>({ op: "otel_trace", trace_id });
  const calls = spansOf(spans).filter(isCall);
  const [a, b] = [calls[0]!.id, calls[1]!.id];
  const give = async (target: FeedbackTarget, v: { value: string; note?: string } | "withdraw") => {
    const r = await post("/traces/feedback", feedbackBody(target, v));
    if (r.status !== 200) failed.push(`feedback on ${JSON.stringify(target)} was answered ${r.status}: ${JSON.stringify(r.body)}`);
  };
  const read = async () => ({
    one: await browse<FeedbackAnswer>({ op: "otel_feedback", trace_id }),
    list: feedbackIndex(await browse<FeedbackTracesAnswer>({ op: "otel_feedback_traces", days: 1 })).traces.get(trace_id),
  });

  await give({ trace_id, span_id: a }, { value: "good" });
  await give({ trace_id, span_id: b }, { value: "bad" });
  // A changed say: the verdict it should have been, in place of the bare "bad".
  await give({ trace_id, span_id: b }, { value: "fact", note: "A procedure the team repeats: a fact." });
  await give({ trace_id }, { value: "bad", note: "Judged on a cut statement." });
  let got = await read();
  const on = (span_id?: string) => recordsOn(got.one.records, { trace_id, span_id });
  if (got.one.records.length !== 3) failed.push(`the trace reads ${got.one.records.length} records, not 3`);
  if (got.one.records.some((r) => !r.mine)) failed.push("a record the reader gave isn't marked theirs");
  if (mineOf(on(a))?.value !== "good") failed.push("the item marked right doesn't read good");
  const fixed = mineOf(on(b));
  if (fixed?.value !== "fact" || saidOf(fixed).text !== "wrong → fact") failed.push(`the corrected item reads ${JSON.stringify(fixed)}`);
  if (!fixed?.note) failed.push("the corrected item lost its note");
  if (on().length !== 1 || on()[0]!.value !== "bad") failed.push("the trace's own record isn't the one given");
  const marks = bySpan(got.one.records);
  if (marks.get(a)?.wrong !== 0 || marks.get(b)?.wrong !== 1) failed.push("the waterfall's marks don't say which span was marked wrong");
  if (badgeOf(got.list)?.text !== "2 marked wrong") failed.push(`the list's row says "${badgeOf(got.list)?.text ?? ""}", not "2 marked wrong"`);
  if (got.list && wrongOf(got.list) !== wrongOf(got.one)) failed.push("the list counts other than the trace's own records do");

  await give({ trace_id, span_id: b }, "withdraw");
  await give({ trace_id }, "withdraw");
  got = await read();
  if (got.one.records.length !== 1) failed.push(`after two withdrawals the trace reads ${got.one.records.length} records, not 1`);
  if (badgeOf(got.list)?.text !== "has feedback") failed.push(`after the withdrawals the list's row says "${badgeOf(got.list)?.text ?? ""}"`);
  await give({ trace_id, span_id: a }, "withdraw");
  got = await read();
  if (got.one.records.length || got.list) failed.push("a trace with every say withdrawn still reads as having feedback");

  if (failed.length) {
    say(`FAILED feedback (${failed.length}):\n  ${failed.join("\n  ")}`);
    return false;
  }
  say("feedback ok");
  return true;
}
