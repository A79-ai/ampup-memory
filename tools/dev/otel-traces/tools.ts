// What tools/dev/otel-traces/check.sh asserts of the tools a trace's page finds a problem with (traceTools.ts), on
// its own receiver's fixtures (fixtures2.ts), read as Studio reads them:
//   - an agent that calls agents: each sub-agent (an `invoke_agent` under another, a tool run named `Task`) is one
//     row until opened, named for what it is, with its own question, answer and totals; the conversation puts a
//     Task's sub-agent's steps under it;
//   - every row's tokens and cost: a call's own, a parent's its calls' added up, the top rows the header's; each
//     call's cached input tokens, in every spelling, apart from its input tokens; the shares add up to the whole;
//   - a search inside a trace finds a span by its name, by an attribute, and by what it was sent or answered;
//   - a search of the list (`q`) finds a trace by its id, its service and its root's name, and nothing by words
//     no row says.
import { spansOf, type OtelRow, type OtelTracesAnswer } from "../../../clients/studio/src/studio/otelSteps";
import { rowsOf, traceModel, type Node, type TraceModel } from "../../../clients/studio/src/studio/traceModel";
import { cachedOf, searchTrace, shareOf, subAgent, useOf } from "../../../clients/studio/src/studio/traceTools";
import type { Browse } from "./check";
import type { Fixture } from "./fixtures";
import { CACHED, NESTED, spanIdOf, traceIdOf } from "./fixtures2";

const near = (a: number, b: number) => Math.abs(a - b) < 1e-9;

export async function checkTools(
  browse: Browse,
  say: (line: string) => void = console.log,
  opts: { fixtures?: Fixture[] } = {},
): Promise<boolean> {
  if (!opts.fixtures?.some((f) => f.traceId === traceIdOf(0x30))) {
    say("tools: not checked (its fixtures were not sent here)");
    return true;
  }
  const failed: string[] = [];
  const read = async (n: number): Promise<TraceModel> => {
    const one = await browse<{ kind?: string | null; spans: OtelRow[] }>({ op: "otel_trace", trace_id: traceIdOf(n) });
    return traceModel(traceIdOf(n), spansOf(one.spans), one.kind);
  };

  // An agent that calls agents.
  {
    const fail = (why: string) => failed.push(`nested agents: ${why}`);
    const m = await read(0x30);
    const node = (id: number) => m.byId.get(spanIdOf(0x30, id))!;
    const closed = rowsOf(m, "all", new Set(), new Set());
    if (closed.length !== NESTED.rows) fail(`${closed.length} rows before a sub-agent is opened, not ${NESTED.rows}`);
    const subs = closed.filter((n) => n.sub).map((n) => n.id);
    if (subs.join() !== [spanIdOf(0x30, NESTED.researcher.id), spanIdOf(0x30, NESTED.task.id)].join()) fail(`its sub-agents' rows are ${subs.join() || "none"}`);
    if (node(1).sub) fail("the agent that started the others is read as a sub-agent");
    const opened = rowsOf(m, "all", new Set(subs), new Set());
    if (opened.length !== m.spans.length + 1) fail(`${opened.length} rows with every sub-agent opened, not its ${m.spans.length} spans and the question`);
    if (node(NESTED.researcher.id).label !== "researcher") fail(`the researcher's row is named "${node(NESTED.researcher.id).label}"`);
    if (node(NESTED.task.id).label !== `Task · ${NESTED.task.description}`) fail(`the Task's row is named "${node(NESTED.task.id).label}"`);
    for (const [name, want, id] of [
      ["the researcher", { ...NESTED.researcher, question: NESTED.researcher.question }, NESTED.researcher.id],
      ["the Task's sub-agent", { ...NESTED.task, question: NESTED.task.prompt }, NESTED.task.id],
    ] as const) {
      const sub = subAgent(m, node(id));
      if (sub.question !== want.question) fail(`${name} was asked "${sub.question}"`);
      if (sub.answer !== want.answer) fail(`${name} answered "${sub.answer}"`);
      if (sub.calls.length !== want.calls || sub.tools.length !== want.tools) fail(`${name} has ${sub.calls.length} calls and ${sub.tools.length} tools of its own`);
      if (!near(sub.use.cost, want.cost)) fail(`${name} cost ${sub.use.cost}, not ${want.cost}`);
    }
    const use = useOf(m);
    if (!near(use.total.cost, NESTED.cost) || !near(use.total.cost, m.sum.cost)) fail(`its rows cost ${use.total.cost}; its header says ${m.sum.cost}`);
    if (use.total.input !== m.sum.inputTokens || use.total.output !== m.sum.outputTokens) fail("its rows' tokens don't add up to its header's");
    const shares = m.calls.reduce((a, c) => a + (shareOf(use.by.get(c.id), use.total) ?? 0), 0);
    if (!near(shares, 1)) fail(`its calls' shares of the cost add up to ${shares}`);
    // The conversation: the Task's step, then its sub-agent's steps and no other's, and its result as the answer.
    const at = m.steps.findIndex((s) => s.task);
    const task = m.steps[at];
    const under = m.steps.map((s, i) => (s.under ? i : -1)).filter((i) => i >= 0);
    if (!task || task.span !== spanIdOf(0x30, NESTED.task.id)) fail("no step of its conversation is the Task");
    else {
      if (task.task!.description !== NESTED.task.description || task.task!.type !== NESTED.task.type) fail("the Task's step doesn't say what it started");
      if (task.result !== NESTED.task.answer) fail("the Task's result isn't its sub-agent's answer");
      if (under.length !== 2 || under.some((i, k) => i !== at + 1 + k)) fail(`its sub-agent's steps are at ${under.join()}, not the 2 after the Task (step ${at})`);
      if (under.some((i) => m.steps[i]!.under !== task.span || m.steps[i]!.kind === "user")) fail("a step of the sub-agent's isn't its Task's, or reads as the person's");
    }
    const find = (q: string) => searchTrace(m, q).map((h) => `${h.id}:${h.where.join("+")}`);
    const expect = (q: string, want: [number, string][]) => {
      const got = find(q).join(" ");
      const said = want.map(([id, where]) => `${spanIdOf(0x30, id)}:${where}`).join(" ");
      if (got !== said) fail(`a search for "${q}" finds ${got || "nothing"}, not ${said}`);
    };
    expect("list_deploys", [
      [5, "name"],
      [6, "input"],
    ]);
    expect("TAX_LOOKUP_P95", [[10, "input"]]);
    expect("gen_ai.agent.name", [
      [1, "attribute"],
      [3, "attribute"],
    ]);
    expect("no span says this", []);
  }

  // Cached input tokens.
  {
    const fail = (why: string) => failed.push(`cached tokens: ${why}`);
    const m = await read(0x31);
    const use = useOf(m);
    for (const [id, read, write] of CACHED.calls) {
      const n: Node | undefined = m.byId.get(spanIdOf(0x31, id));
      const c = n?.span ? cachedOf(n.span) : undefined;
      if (!c || c.read !== read || c.write !== write) fail(`call ${id} reads ${c?.read} cached and ${c?.write} written, not ${read} and ${write}`);
    }
    if (use.total.cacheRead !== CACHED.read || use.total.cacheWrite !== CACHED.write) fail(`the trace reads ${use.total.cacheRead} cached and ${use.total.cacheWrite} written`);
    if (use.total.input !== m.sum.inputTokens) fail(`cached tokens changed its input tokens: ${use.total.input}, its header says ${m.sum.inputTokens}`);
    if (!near(use.total.cost, CACHED.cost)) fail(`its rows cost ${use.total.cost}, not ${CACHED.cost}`);
    const top = m.top.reduce((a, n) => a + (use.by.get(n.id)?.cost ?? 0), 0);
    if (!near(top, use.total.cost)) fail("its top rows don't add up to the whole");
  }

  // The list's search.
  {
    const fail = (why: string) => failed.push(`list search: ${why}`);
    const found = async (q: string) => (await browse<OtelTracesAnswer>({ op: "otel_traces", days: 1, q })).traces.map((t) => t.trace_id);
    const only = async (q: string, n: number) => {
      const got = await found(q);
      if (got.join() !== traceIdOf(n)) fail(`"${q}" finds ${got.join() || "nothing"}, not ${traceIdOf(n)}`);
    };
    await only(traceIdOf(0x30).slice(0, 12), 0x30);
    await only("FIXTURE-PLANNER", 0x30);
    await only("summarise.thread", 0x31);
    const none = await found("no row says this");
    if (none.length) fail(`words no row says find ${none.length} traces`);
  }

  if (failed.length) {
    say(`FAILED tools (${failed.length}):\n  ${failed.join("\n  ")}`);
    return false;
  }
  say("tools ok");
  return true;
}
