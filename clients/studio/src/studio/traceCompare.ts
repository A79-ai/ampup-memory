// Two traces side by side, apart from how the page draws them: their headers' figures and the difference, their
// steps (model calls and tool runs) lined up by order and name with what changed marked, and, for two fact checks,
// their verdicts by statement. No page code here: the trace check (tools/dev/otel-traces) reads a pair with the
// same functions the page does.
import { inputs, outputs, toolOf } from "./otelSteps";
import { judgement, toolIO, took, type Judged, type Node, type TraceModel } from "./traceModel";
import { count, money } from "./traceStats";

/** One of the headers' figures: each trace's, and how the second differs from the first. */
export interface Figure {
  name: string;
  a: string;
  b: string;
  /** The second less the first, as the figure is said ("+1.2 s", "−3", "same"); none where neither says one. */
  diff: string;
  /** Which way it went: more, less, or the same. */
  way: "more" | "less" | "same";
}

const signed = (d: number, said: (n: number) => string) => (d === 0 ? "same" : `${d > 0 ? "+" : "−"}${said(Math.abs(d))}`);

export function figures(a: TraceModel, b: TraceModel): Figure[] {
  const ms = (m: TraceModel) => Number((m.t1 - m.t0) / 1_000_000n);
  const row = (name: string, x: number, y: number, said: (n: number) => string): Figure => ({
    name,
    a: said(x),
    b: said(y),
    diff: signed(y - x, said),
    way: y > x ? "more" : y < x ? "less" : "same",
  });
  const n = (v: number) => v.toLocaleString();
  return [
    row("Time", ms(a), ms(b), (v) => took(BigInt(Math.round(v)) * 1_000_000n)),
    row("Model calls", a.calls.length, b.calls.length, n),
    row("Tool calls", a.tools.length, b.tools.length, n),
    row("Tokens in", a.sum.inputTokens, b.sum.inputTokens, count),
    row("Tokens out", a.sum.outputTokens, b.sum.outputTokens, count),
    row("Cost", a.sum.cost, b.sum.cost, (v) => (v > 0 ? money(v) : "$0")),
    row("Errors", a.failed.length, b.failed.length, n),
  ];
}

/** A step of a trace as the comparison lines it up: a model call or a tool run. */
export const stepsOf = (m: TraceModel): Node[] =>
  [...m.calls, ...m.tools].sort((x, y) => (x.start < y.start ? -1 : x.start > y.start ? 1 : 0));

// A tool by its own name: a `Task` lines up with a `Task`, whatever each was asked (that is its input).
const nameOf = (n: Node) => `${n.role}:${n.role === "tool" ? toolOf(n.span!) || n.label : n.label}`;
const sentTo = (n: Node) => (n.role === "tool" ? (toolIO(n.span!).input ?? "") : inputs(n.span!).map(([w, t]) => `${w}: ${t}`).join("\n"));
const saidBy = (n: Node) =>
  n.role === "tool" ? `${toolIO(n.span!).output ?? ""}${n.span!.error ? `\nerror: ${n.span!.error}` : ""}` : outputs(n.span!).map(([w, t]) => `${w}: ${t}`).join("\n");

/** Two steps lined up, or one that only one trace has. */
export interface Pair {
  a?: Node;
  b?: Node;
  /** What the pair's two steps differ in; neither for a step only one trace has. */
  input: boolean;
  output: boolean;
}

/** Past this many cells the steps are lined up by order alone: the table of two long traces is not worth its size. */
const MAX_CELLS = 4_000_000;

/**
 * The two traces' steps lined up by order and name: the longest run of same-named steps in the same order pairs
 * up (a step one trace has and the other lacks stands alone, in its place), and each pair says whether what the
 * step was sent or what it answered differs.
 */
export function align(a: TraceModel, b: TraceModel): Pair[] {
  const [x, y] = [stepsOf(a), stepsOf(b)];
  const pair = (p: Node, q: Node): Pair => ({ a: p, b: q, input: sentTo(p) !== sentTo(q), output: saidBy(p) !== saidBy(q) });
  const alone = (p: Node | undefined, q: Node | undefined): Pair => ({ a: p, b: q, input: false, output: false });
  const out: Pair[] = [];
  if (x.length * y.length > MAX_CELLS) {
    for (let i = 0; i < Math.max(x.length, y.length); i++) {
      const [p, q] = [x[i], y[i]];
      if (p && q && nameOf(p) === nameOf(q)) out.push(pair(p, q));
      else {
        if (p) out.push(alone(p, undefined));
        if (q) out.push(alone(undefined, q));
      }
    }
    return out;
  }
  const [kx, ky] = [x.map(nameOf), y.map(nameOf)];
  const w = y.length + 1;
  // len[i * w + j]: the longest common run of x[i..] and y[j..].
  const len = new Uint32Array((x.length + 1) * w);
  for (let i = x.length - 1; i >= 0; i--)
    for (let j = y.length - 1; j >= 0; j--)
      len[i * w + j] = kx[i] === ky[j] ? len[(i + 1) * w + j + 1]! + 1 : Math.max(len[(i + 1) * w + j]!, len[i * w + j + 1]!);
  let [i, j] = [0, 0];
  while (i < x.length && j < y.length) {
    if (kx[i] === ky[j]) out.push(pair(x[i++]!, y[j++]!));
    else if (len[(i + 1) * w + j]! >= len[i * w + j + 1]!) out.push(alone(x[i++], undefined));
    else out.push(alone(undefined, y[j++]));
  }
  while (i < x.length) out.push(alone(x[i++], undefined));
  while (j < y.length) out.push(alone(undefined, y[j++]));
  return out;
}

/** What a comparison's steps come to: how many pair up, how many of those changed, how many each has alone. */
export function tally(pairs: Pair[]) {
  const both = pairs.filter((p) => p.a && p.b);
  return {
    paired: both.length,
    changed: both.filter((p) => p.input || p.output).length,
    onlyA: pairs.filter((p) => p.a && !p.b).length,
    onlyB: pairs.filter((p) => p.b && !p.a).length,
  };
}

/** A statement two fact checks judged, or one alone did. */
export interface VerdictPair {
  statement: string;
  a?: Judged;
  b?: Judged;
  /** Both judged it, and the verdict or what became of it differs. */
  changed: boolean;
}

const verdictOf = (j: Judged | undefined) => j?.verdict?.choice ?? (j?.failed ? "failed" : "");

/** Two fact checks' verdicts by statement: the first's in its order, then those only the second judged. A
 * statement judged twice in one check pairs up in the order it was judged. */
export function verdicts(a: TraceModel, b: TraceModel): VerdictPair[] {
  const [ja, jb] = [judgement(a).items, judgement(b).items];
  const left = new Map<string, Judged[]>();
  for (const it of jb) left.set(it.statement, [...(left.get(it.statement) ?? []), it]);
  const out: VerdictPair[] = ja.map((it) => {
    const other = left.get(it.statement)?.shift();
    return { statement: it.statement, a: it, b: other, changed: !!other && (verdictOf(it) !== verdictOf(other) || it.outcome !== other.outcome) };
  });
  for (const rest of left.values()) for (const it of rest) out.push({ statement: it.statement, b: it, changed: false });
  return out;
}

/** What a link and the list call two traces compared: `otel-compare:<trace id>,<trace id>`. */
export const OTEL_COMPARE = "otel-compare:";
export const isOtelCompare = (id: string | null | undefined): id is string => !!id && id.startsWith(OTEL_COMPARE);
export const otelCompareId = (a: string, b: string) => `${OTEL_COMPARE}${a},${b}`;
export function comparedOf(id: string): [string, string] | null {
  const m = /^([0-9a-f]{32}),([0-9a-f]{32})$/.exec(id.slice(OTEL_COMPARE.length));
  return m ? [m[1]!, m[2]!] : null;
}
