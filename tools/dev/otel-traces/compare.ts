// What tools/dev/otel-traces/check.sh asserts of two traces compared, an agent's graph and a running trace, on its
// own receiver's fixtures (fixtures2.ts, fixtures3.ts), read as Studio reads them:
//   - two agent turns line up step by step by order and name: the same step, a step whose output changed, a step
//     only the second has, and one whose input and output both changed; the headers' figures say the difference;
//   - two fact checks line up by statement: the verdict that changed is marked, and no other;
//   - an agent's graph has a node for the agent, each model and each tool, and each edge counts how often its end
//     followed its start, the edges adding up to the steps;
//   - a trace whose top span has not come is listed as unfinished and read as running, and no longer once nothing
//     of it is recent; once its top span comes, the list says so at once and it is running no more.
import { spansOf, type OtelRow, type OtelTracesAnswer } from "../../../clients/studio/src/studio/otelSteps";
import { align, figures, tally, verdicts } from "../../../clients/studio/src/studio/traceCompare";
import { AGENT, graphOf, inNode } from "../../../clients/studio/src/studio/traceGraph";
import { LIVE_CAP_MS, isListedRunning, isRunning } from "../../../clients/studio/src/studio/traceLive";
import { traceModel, type TraceModel } from "../../../clients/studio/src/studio/traceModel";
import type { Browse } from "./check";
import type { Post } from "./feedback";
import type { Fixture } from "./fixtures";
import { traceIdOf } from "./fixtures2";
import { JUDGED, PAIR, RUNNING, ended } from "./fixtures3";

type Opts = { fixtures?: Fixture[]; liveAt?: bigint };

const reader = (browse: Browse) => async (n: number): Promise<TraceModel> => {
  const one = await browse<{ kind?: string | null; spans: OtelRow[] }>({ op: "otel_trace", trace_id: traceIdOf(n) });
  return traceModel(traceIdOf(n), spansOf(one.spans), one.kind);
};

export async function checkCompare(browse: Browse, say: (line: string) => void = console.log, opts: Opts = {}): Promise<boolean> {
  if (!opts.fixtures?.some((f) => f.traceId === traceIdOf(PAIR.a))) {
    say("compare: not checked (its fixtures were not sent here)");
    return true;
  }
  const failed: string[] = [];
  const read = reader(browse);
  {
    const fail = (why: string) => failed.push(`two agent turns: ${why}`);
    const [a, b] = [await read(PAIR.a), await read(PAIR.b)];
    const pairs = align(a, b);
    const got = pairs.map((p) => (!p.a ? "only-b" : !p.b ? "only-a" : [p.input && "input", p.output && "output"].filter(Boolean).join("+") || "same"));
    if (got.join() !== PAIR.steps.join()) fail(`their steps line up as ${got.join(", ")}, not ${PAIR.steps.join(", ")}`);
    const t = tally(pairs);
    if (t.paired !== 3 || t.changed !== 2 || t.onlyA !== 0 || t.onlyB !== 1) fail(`the tally reads ${JSON.stringify(t)}`);
    const f = new Map(figures(a, b).map((x) => [x.name, x]));
    const tools = f.get("Tool calls");
    if (tools?.a !== String(PAIR.tools[0]) || tools.b !== String(PAIR.tools[1]) || tools.diff !== "+1" || tools.way !== "more") fail(`tool calls read ${JSON.stringify(tools)}`);
    if (f.get("Model calls")?.diff !== "same") fail("the model calls are said to differ");
    if (f.get("Time")?.way !== "more" || f.get("Cost")?.way !== "more") fail("the second isn't said to be longer and dearer");
    // Compared with itself, nothing differs.
    const self = tally(align(a, a));
    if (self.changed || self.onlyA || self.onlyB || figures(a, a).some((x) => x.way !== "same")) fail("a trace differs from itself");
  }
  {
    const fail = (why: string) => failed.push(`two fact checks: ${why}`);
    const rows = verdicts(await read(JUDGED.a), await read(JUDGED.b));
    const got = rows.map((r) => [r.statement, r.a?.verdict?.choice ?? null, r.b?.verdict?.choice ?? null, r.changed]);
    if (JSON.stringify(got) !== JSON.stringify(JUDGED.rows)) fail(`their verdicts line up as ${JSON.stringify(got)}`);
  }
  {
    const fail = (why: string) => failed.push(`an agent's graph: ${why}`);
    const m = await read(PAIR.b);
    const g = graphOf(m);
    const keys = g.nodes.map((n) => n.key).sort().join();
    const want = [AGENT, "model:sample-large-1", "tool:lookup_order", "tool:lookup_carrier"].sort().join();
    if (keys !== want) fail(`its nodes are ${keys}`);
    const steps = m.calls.length + m.tools.length;
    const total = g.edges.reduce((a, e) => a + e.count, 0);
    if (total !== steps + 1) fail(`its edges count ${total} steps on, not its ${steps} steps and the answer`);
    const model = g.nodes.find((n) => n.key === "model:sample-large-1");
    if (model?.runs !== 2) fail(`its model ran ${model?.runs} times`);
    if ([...m.calls, ...m.tools].filter((n) => inNode(n, "tool:lookup_order")).length !== 1) fail("picking a tool doesn't narrow to its one run");
    // A tool is one node by its own name: a Task, whatever each run of it was asked.
    if (!graphOf(await read(0x30)).nodes.some((n) => n.key === "tool:Task")) fail("a Task's run isn't a node named for the tool");
    // A loop: the agent fixture runs one tool again and again, which is one edge with a count, not one a run.
    const loop = graphOf(await read(1));
    const most = Math.max(...loop.edges.map((e) => e.count));
    if (most < 2 || loop.edges.length >= loop.edges.reduce((a, e) => a + e.count, 0)) fail(`a step run again and again isn't folded into a counted edge (its edges: ${loop.edges.map((e) => `${e.from}>${e.to} ${e.count}`).join(", ")})`);
  }
  if (failed.length) {
    say(`FAILED compare (${failed.length}):\n  ${failed.join("\n  ")}`);
    return false;
  }
  say("compare ok");
  return true;
}

export async function checkLive(browse: Browse, post: Post, say: (line: string) => void = console.log, opts: Opts = {}): Promise<boolean> {
  const id = traceIdOf(RUNNING.n);
  if (!opts.fixtures?.some((f) => f.traceId === id) || opts.liveAt == null) {
    say("live: not checked (its fixture was not sent here)");
    return true;
  }
  const failed: string[] = [];
  const listed = async () => (await browse<OtelTracesAnswer>({ op: "otel_traces", days: 1 })).traces;
  const spans = async () => spansOf((await browse<{ spans: OtelRow[] }>({ op: "otel_trace", trace_id: id })).spans);
  const now = Date.now();
  let list = await listed();
  let row = list.find((t) => t.trace_id === id);
  if (!row) failed.push("the running trace isn't listed");
  else {
    if (row.unfinished !== true) failed.push("the list doesn't say it is unfinished");
    if (!isListedRunning(row, now)) failed.push("its row doesn't read as running");
    if (isListedRunning(row, now + LIVE_CAP_MS)) failed.push("its row still reads as running once nothing of it is recent");
  }
  const others = list.filter((t) => t.trace_id !== id && isListedRunning(t, now) && opts.fixtures!.some((f) => f.traceId === t.trace_id));
  if (others.length) failed.push(`fixtures that ended read as running: ${others.map((t) => t.trace_id.slice(0, 8)).join(", ")}`);
  let got = await spans();
  if (!isRunning(got, now)) failed.push("its page doesn't read it as running");
  if (isRunning(got, now + LIVE_CAP_MS)) failed.push("its page reads it as running once nothing of it is recent");
  const m = traceModel(id, got, null);
  if (!m.byId.get(`${RUNNING.n.toString(16).padStart(4, "0")}${RUNNING.open.toString(16).padStart(12, "0")}`)?.noEnd) failed.push("its open span isn't drawn as one with no end");

  // Its top span comes: listed at once as ended (the list is worked out again after a span is written), and read
  // as running no more, though a span under it never said its end.
  const r = await post("/v1/traces", ended(opts.liveAt) as object);
  if (r.status !== 200) failed.push(`its top span was refused: ${r.status}`);
  list = await listed();
  row = list.find((t) => t.trace_id === id);
  if (row?.unfinished !== false) failed.push(`listed at once after its top span came, it is ${row ? `unfinished: ${String(row.unfinished)}` : "missing"}`);
  if (row && isListedRunning(row, Date.now())) failed.push("its row reads as running after it ended");
  got = await spans();
  if (isRunning(got, Date.now())) failed.push("its page reads it as running after it ended");

  if (failed.length) {
    say(`FAILED live (${failed.length}):\n  ${failed.join("\n  ")}`);
    return false;
  }
  say("live ok");
  return true;
}
