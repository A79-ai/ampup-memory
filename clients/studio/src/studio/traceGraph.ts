// An agent's turn as a graph, apart from how the page draws it: the agent, each model it called and each tool it
// ran as a node, and an edge from one to what followed it, weighted by how often it did (a loop the agent went
// round many times is one edge with a count). No page code here: the trace check reads it too.
import { toolOf } from "./otelSteps";
import type { Node, TraceModel } from "./traceModel";

export interface GraphNode {
  /** `agent`, `model:<name>` or `tool:<name>`: what a waterfall is filtered by. */
  key: string;
  role: "agent" | "model" | "tool";
  label: string;
  /** How many times it ran, and how many of those failed. */
  runs: number;
  failed: number;
  /** Its runs' time, added up (ns). */
  time: bigint;
}

export interface GraphEdge {
  from: string;
  to: string;
  /** How many times `to` followed `from`. */
  count: number;
}

export interface Graph {
  nodes: GraphNode[];
  edges: GraphEdge[];
}

export const AGENT = "agent";
/** A step's name in the graph: a tool's own name (a `Task` is one tool, whatever each run of it was asked), a
 * model's as its row says it. */
const named = (n: Node): string => (n.role === "tool" && n.span ? toolOf(n.span) || n.label : n.label);
/** The node a step of the trace is drawn as. */
export const graphKey = (n: Node): string => `${n.role}:${named(n)}`;

/** The trace's model calls and tool runs in the order they started: the agent's steps. */
const stepsOf = (m: TraceModel): Node[] => [...m.calls, ...m.tools].sort((x, y) => (x.start < y.start ? -1 : x.start > y.start ? 1 : 0));

/**
 * The agent's graph: from the agent to its first step, from each step to the next, and from the last back to the
 * agent (its answer). Each model and each tool is one node however often it ran; each edge counts how often its
 * end followed its start.
 */
export function graphOf(m: TraceModel): Graph {
  const steps = stepsOf(m);
  const name = m.root ? (typeof m.root.attrs["gen_ai.agent.name"] === "string" ? (m.root.attrs["gen_ai.agent.name"] as string) : "Agent") : "Agent";
  const nodes = new Map<string, GraphNode>([[AGENT, { key: AGENT, role: "agent", label: name, runs: 1, failed: m.rootFailed ? 1 : 0, time: m.t1 - m.t0 }]]);
  const edges = new Map<string, GraphEdge>();
  const edge = (from: string, to: string) => {
    const k = `${from}\u0000${to}`;
    const e = edges.get(k) ?? { from, to, count: 0 };
    e.count += 1;
    edges.set(k, e);
  };
  let last = AGENT;
  for (const s of steps) {
    const key = graphKey(s);
    const n = nodes.get(key) ?? { key, role: s.role as "model" | "tool", label: named(s), runs: 0, failed: 0, time: 0n };
    n.runs += 1;
    if (s.failed) n.failed += 1;
    n.time += s.end - s.start;
    nodes.set(key, n);
    edge(last, key);
    last = key;
  }
  if (steps.length) edge(last, AGENT);
  return { nodes: [...nodes.values()], edges: [...edges.values()] };
}

/** Whether a row of the waterfall is one of a graph node's runs (every row, for the agent's). */
export const inNode = (n: Node, key: string): boolean => key === AGENT || (!!n.span && !n.group && graphKey(n) === key);
