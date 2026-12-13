// What each kind of trace says of itself, apart from how its page is drawn: its name in the Type filter, its title,
// the line under it, and its one-line summary in the list. The summary is written from a handful of facts the list
// has without reading a trace's spans (`TraceFacts`), and the same facts can be read from the spans (`factsOf`), so
// a trace's page and its row in the list say the same thing, and the trace check (tools/dev/otel-traces) holds one
// to the other. traceViews.tsx adds each kind's view to make the registry.

import { first, type OtelListed } from "./otelSteps";
import {
  JUDGE_OUTCOME,
  failuresSaid,
  rootAttrs,
  type TraceKind,
  type TraceModel,
} from "./traceModel";

/** What a list knows of a trace: enough for its title and its summary. */
export interface TraceFacts {
  /** Its root span's name. */
  root: string;
  service: string;
  /** What its root says of it (`ampup.trace.*`, by the rest of the name). */
  attrs: Record<string, unknown>;
  spans: number;
  calls: number;
  tools: number;
  errors: number;
  /** Its root failed. */
  failed: boolean;
}

export interface KindSpec {
  kind: string;
  /** The kind as the Type filter and a row's chip name it. */
  label: string;
  /** The trace's title: in the list from its facts alone, on its page from its spans too. */
  title: (t: TraceFacts, m?: TraceModel) => string;
  /** The line under the title on its page. */
  lede: (m: TraceModel) => string;
  /** Its one line in the list's Summary column. */
  summary: (t: TraceFacts) => string;
}

const n = (x: number, one: string, many = `${one}s`) => `${x.toLocaleString()} ${x === 1 ? one : many}`;
const num = (v: unknown): number | undefined => (typeof v === "number" && Number.isFinite(v) ? v : undefined);
const text = (v: unknown): string | undefined => (typeof v === "string" && v.trim() ? v : undefined);
/** A task's name as words: `fact_check` reads "Fact check". */
/** A source's name, its long middle left out (`mcp:remember_memory:…:note:1f2e`). */
const short = (s: string) => ([...s].length > 56 ? `${[...s].slice(0, 36).join("")}…${[...s].slice(-16).join("")}` : s);
const words = (name: string) => {
  const w = name.replace(/[_\-./]+/g, " ").trim();
  return w ? w[0]!.toUpperCase() + w.slice(1) : "Trace";
};
const line = (...parts: (string | false | undefined)[]) => parts.filter(Boolean).join(" · ");
const failures = (t: TraceFacts) => failuresSaid(t.errors, t.failed);

export const SPECS: Record<TraceKind, KindSpec> = {
  agent: {
    kind: "agent",
    label: "Agent",
    title: (t, m) => (m ? m.sum.title : t.root || "Agent turn"),
    lede: (m) => line(m.root?.name, "one agent turn"),
    summary: (t) => line(n(t.calls, "call"), n(t.tools, "tool"), failures(t)),
  },
  judge: {
    kind: "judge",
    label: "Batch judgement",
    title: (t) => line(words(t.root), num(t.attrs.records) != null && n(num(t.attrs.records)!, "record")),
    lede: () => "Each item was judged on its own, by a model call of its own.",
    summary: (t) =>
      line(
        num(t.attrs.kept) != null && num(t.attrs.dropped) != null
          ? `${num(t.attrs.kept)} kept · ${num(t.attrs.dropped)} dropped`
          : n(t.calls, "call"),
        failures(t),
      ),
  },
  extraction: {
    kind: "extraction",
    label: "Extraction",
    title: (t) => (text(t.attrs.source) ? `Facts from ${short(text(t.attrs.source)!)}` : words(t.root)),
    lede: (m) => {
      const facts = num(rootAttrs(m.spans).facts);
      return facts == null ? "One record read into what is written down from it." : `One record read, ${n(facts, "fact")} written down.`;
    },
    summary: (t) =>
      line(num(t.attrs.facts) != null ? `${n(num(t.attrs.facts)!, "fact")} from 1 record` : n(t.calls, "call"), failures(t)),
  },
  request: {
    kind: "request",
    label: "Request",
    title: (t, m) => {
      const asked = m?.steps.find((s) => s.kind === "user");
      return line(text(t.attrs.route) ?? words(t.root), asked && `“${first(asked.text, 60)}”`);
    },
    lede: () => "One request served: its model calls, in the order they ran.",
    summary: (t) => line(text(t.attrs.route), n(t.calls, "call"), failures(t)),
  },
  advice: {
    kind: "advice",
    label: "Advice",
    title: (t, m) => {
      const asked = m?.steps.find((s) => s.kind === "user");
      return line("Advice routed", asked && `“${first(asked.text, 60)}”`);
    },
    lede: () => "A question routed to one line of advice: the lines it was judged against, and the one picked.",
    summary: (t) =>
      line(
        num(t.attrs.lines) != null && n(num(t.attrs.lines)!, "line"),
        text(t.attrs.picked) ? `picked ${text(t.attrs.picked)}` : t.attrs.routed === false && "none fits",
        n(t.calls, "call"),
        failures(t),
      ),
  },
  generic: {
    kind: "generic",
    label: "Generic",
    title: (t) => t.root || "Trace",
    lede: () => "Its spans, as they arrived.",
    summary: (t) => line(n(t.spans, "span"), t.calls > 0 && n(t.calls, "call"), t.tools > 0 && n(t.tools, "tool"), failures(t)),
  },
};

/** The kinds in the order the Type filter lists them. */
export const KIND_ORDER: TraceKind[] = ["agent", "judge", "extraction", "request", "advice", "generic"];

/** The spec a kind is listed and titled by: generic's for a kind none was written for. */
export const specOf = (kind: string | null | undefined): KindSpec =>
  // Its own entries only: a sender may name its kind anything (`constructor`).
  kind && Object.prototype.hasOwnProperty.call(SPECS, kind) ? SPECS[kind as TraceKind] : SPECS.generic;

/** What the list says of a trace, from a row of `otel_traces`. A server from before kinds says none: generic. */
export function factsOfListed(t: OtelListed): TraceFacts {
  return {
    root: t.root,
    service: t.service,
    attrs: t.attrs ?? {},
    spans: t.spans,
    calls: t.calls ?? 0,
    tools: t.tools ?? 0,
    errors: t.errors,
    failed: !!t.failed,
  };
}

/** The same facts read from the trace's spans: what its page says, and what the check holds the list's to. */
export function factsOf(m: TraceModel): TraceFacts {
  return {
    root: m.root?.name ?? "",
    service: m.sum.services[0] ?? "app",
    attrs: rootAttrs(m.spans),
    spans: m.spans.length,
    calls: m.sum.calls,
    tools: m.sum.tools,
    errors: m.sum.errors.length,
    failed: m.rootFailed,
  };
}

/** A judge trace's kept and dropped as its judge calls say them, an item each: what its root's figures must equal. */
export function judgedBySpans(m: TraceModel): { kept: number; dropped: number } {
  const said = m.spans.map((s) => s.attrs[JUDGE_OUTCOME]);
  return { kept: said.filter((x) => x === "kept").length, dropped: said.filter((x) => x === "dropped").length };
}
