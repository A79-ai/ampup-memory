// More sample traces for tools/dev/otel-traces/check.sh, beside fixtures.ts's and fixtures2.ts's: the shapes
// Studio's comparison and its running traces read (compare.ts and live.ts check the models built from them):
//   - a trace still under way: its calls' spans have come, one of them with no end, and its top span has not;
//   - a pair of an agent's turns to compare: the same question, the second with a tool's result changed, a tool
//     run more, and so another answer;
//   - a pair of fact checks to compare: the same statements, one judged otherwise, and one only the second judged.
import type { Fixture } from "./fixtures";
import { agentSpan, chat, export2, tool, type SpanIn2 } from "./fixtures2";

/** The running trace's number, and its top span's, which `ended` sends. */
export const RUNNING = { n: 0x40, service: "fixture-runner", root: 1, open: 3 };

function running(t0: bigint): Fixture {
  const spans: SpanIn2[] = [
    chat(2, RUNNING.root, 0.2, 2, "Reindex the catalogue and say how long it took.", "Starting the reindex now.", [400, 20], 0.002),
    tool(RUNNING.open, RUNNING.root, "reindex", 2.4, undefined, '{"index": "catalogue"}', null),
  ];
  return {
    ...export2(RUNNING.n, RUNNING.service, t0, spans),
    name: "a trace still under way (its top span has not come, a tool run has no end)",
    kind: "agent",
    view: "agent",
    summary: "1 call · 1 tool",
  };
}

/** The running trace's top span, sent once its work is over: the trace has ended. */
export const ended = (t0: bigint) => export2(RUNNING.n, RUNNING.service, t0, [agentSpan(RUNNING.root, undefined, "indexer", 0, 9)]).body;

/** What the pair of agent turns must compare as (compare.ts). */
export const PAIR = {
  a: 0x41,
  b: 0x42,
  /** Each lined-up step: which side has it, and what differs. */
  steps: ["same", "output", "only-b", "input+output"],
  tools: [1, 2],
};

function turn(n: number, t0: bigint, late: boolean): Fixture {
  const ask = "Where is order 1182?";
  const spans: SpanIn2[] = [
    agentSpan(1, undefined, "support", 0, late ? 16 : 10),
    chat(2, 1, 0.1, 2, ask, "I'll look the order up.", [600, 30], 0.004),
    tool(3, 1, "lookup_order", 2.3, 1.5, '{"order": 1182}', late ? '{"status": "delayed", "carrier": "north"}' : '{"status": "shipped", "day": "Monday"}'),
    ...(late ? [tool(4, 1, "lookup_carrier", 4, 5, '{"carrier": "north"}', '{"delay_days": 2, "reason": "weather"}')] : []),
    late
      ? chat(5, 1, 9.2, 6, "lookup_order says it is delayed; the carrier says two days, for weather.", "Order 1182 is delayed two days by weather.", [1300, 60], 0.011)
      : chat(5, 1, 4, 5, "lookup_order says it shipped on Monday.", "Order 1182 shipped on Monday.", [900, 40], 0.007),
  ];
  return {
    ...export2(n, "fixture-support", t0, spans),
    name: `an agent's turn to compare (${late ? "the second: a changed result and a tool run more" : "the first"})`,
    kind: "agent",
    view: "agent",
    summary: late ? "2 calls · 2 tools" : "2 calls · 1 tool",
  };
}

/** What the pair of fact checks must compare as (compare.ts): each statement's verdicts, and whether they differ. */
export const JUDGED = {
  a: 0x43,
  b: 0x44,
  rows: [
    ["The export job runs nightly at 02:00", "fact", "fact", false],
    ["Refunds over 500 need a second approver", "fact", "transient", true],
    ["Dana is out on Friday", "transient", "transient", false],
    ["The staging database is refreshed weekly", null, "fact", false],
  ] as [statement: string, a: string | null, b: string | null, changed: boolean][],
};

function factCheck(n: number, t0: bigint, side: 1 | 2): Fixture {
  const items = JUDGED.rows.map((r) => [r[0], r[side]] as const).filter((r): r is readonly [string, string] => r[1] != null);
  const kept = items.filter(([, v]) => v === "fact").length;
  const spans: SpanIn2[] = [
    {
      id: 1,
      name: "fact_check",
      at: 0,
      took: 0.4,
      attrs: { "ampup.trace.kind": "judge", "ampup.trace.records": 1, "ampup.trace.kept": kept, "ampup.trace.dropped": items.length - kept },
    },
    ...items.map(([said, v], i) =>
      chat(2 + i, 1, 0.02 + i * 0.08, 0.07, `Statement: ${said}`, `v: ${v} (confidence 0.90)\np: 0.02 likely`, [300, 9], 0.00002, {
        "ampup.judge.outcome": v === "fact" ? "kept" : "dropped",
        ...(v === "fact" ? {} : { "ampup.judge.reason": v }),
      }),
    ),
  ];
  return {
    ...export2(n, "fixture-checker", t0, spans),
    name: `a fact check to compare (${side === 1 ? "the first" : "the second: a verdict changed, a statement more"})`,
    kind: "judge",
    view: "judge",
    summary: `${kept} kept · ${items.length - kept} dropped`,
  };
}

/** The fixtures of this file: the pairs starting at `t0` (ns since the epoch), the running trace at `live`. */
export function fixtures3(t0: bigint, live: bigint): Fixture[] {
  const at = (s: number) => t0 + BigInt(s) * 1_000_000_000n;
  return [turn(PAIR.a, at(0), false), turn(PAIR.b, at(20), true), factCheck(JUDGED.a, at(40), 1), factCheck(JUDGED.b, at(45), 2), running(live)];
}
