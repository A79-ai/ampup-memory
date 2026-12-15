// OpenTelemetry (`#/telemetry`): what the org's model-call traces add up to and what is done with them, off the
// Traces list. Its Dashboard (the figures over time, TraceMetrics.tsx), Prompts, Review queues, Test sets and an org
// admin's Alerts, each where the server answers its read, as Traces' tabs were; and Connection, the host's own
// section (a console's ingest keys and endpoint) where it gives one. `?tab=` picks the part, keeping the options each
// part reads (`item`, `queue`, `set`, `pver`, `mgroup`), so Traces' old `#/sessions?tab=…` links open the same thing
// here.
import "./traces.css";
import "./telemetry.css";
import type { ReactNode } from "react";
import { setOptions, useChoice } from "../memory/hashOptions";
import type { Selection } from "../memory/types";
import { useListsOffered } from "./traceListsUi";
import { TraceReview } from "./TraceReview";
import { TestSets } from "./TestSets";
import { TraceMetrics } from "./TraceMetrics";
import { TracePrompts } from "./TracePrompts";
import { TraceAlerts } from "./TraceAlerts";
import { useMetricsOffered, useMonitorsOffered, usePromptsOffered } from "./traceMonitorsUi";
import { DashboardSkeleton, Sk } from "./otelKit";

/** Which part is open: the Dashboard (`""`; `overview` was its name on Traces), Prompts, Review queues, Test sets,
 * Alerts, or the host's Connection. */
type Part = "" | "prompts" | "review" | "sets" | "alerts" | "connection";
const PARTS = ["", "overview", "prompts", "review", "sets", "alerts", "connection"] as const;

/** The parts of OpenTelemetry the server (and host) offer this reader: each hidden where its read isn't answered. */
export type TelemetryOffered = { metrics: boolean; prompts: boolean; lists: boolean; alerts: boolean; ready: boolean };

/** What the server answers of OpenTelemetry for this reader; `ready` once every read has answered, so the rail is
 * drawn whole rather than an item at a time. */
export function useTelemetryOffered(sel: Selection): TelemetryOffered {
  const m = useMetricsOffered(sel);
  const p = usePromptsOffered(sel);
  const l = useListsOffered(sel);
  const a = useMonitorsOffered(sel);
  return {
    metrics: m === true,
    prompts: p === true,
    lists: l === true,
    alerts: a === true,
    ready: m !== undefined && p !== undefined && l !== undefined && a !== undefined,
  };
}

/** Each part's title and what it is for, drawn above it. */
const PART: Record<Part, { title: string; about: string }> = {
  "": {
    title: "Dashboard",
    about: "How many traces arrived, how many failed, how long they took, what they cost, and what was scored or said of them, day by day.",
  },
  prompts: {
    title: "Prompts",
    about: "Every prompt your model calls name, with its versions side by side: how each version did, and what changed between them.",
  },
  review: {
    title: "Review queues",
    about: "Spans and traces waiting for a person to judge them. A rule fills a queue (failures, a service, a low judge score), or anyone adds a trace by hand; a reviewer works through it and their feedback is kept on the trace.",
  },
  sets: {
    title: "Test sets",
    about: "Real inputs taken from your traces, each with the reply it should have given, to check a new prompt or model against before it ships.",
  },
  alerts: {
    title: "Alerts",
    about: "Scoring rules mark traces as they arrive (a failed tool, a slow call, a costly one). Alert rules watch a figure and post to your webhook when it goes wrong.",
  },
  connection: {
    title: "Ingest keys and endpoint",
    about: "Where your agents, SDKs and AI gateways send their traces, and the keys that decide who reads them.",
  },
};

export function Telemetry({
  sel,
  onTrace,
  onTraces,
  connection,
}: {
  sel: Selection;
  onTrace: (id: string) => void;
  /** The Traces list, for the header's link back. */
  onTraces: () => void;
  /** The host's Connection section (ingest keys, the endpoint), drawn in its own styles. */
  connection?: ReactNode;
}) {
  const offered = useTelemetryOffered(sel);
  const [asked] = useChoice("tab", PARTS, "");
  const has: Record<Part, boolean> = {
    "": offered.metrics,
    prompts: offered.prompts,
    review: offered.lists,
    sets: offered.lists,
    alerts: offered.alerts,
    connection: !!connection,
  };
  const order: Part[] = ["", "prompts", "review", "sets", "alerts"];
  const want: Part = asked === "overview" ? "" : asked;
  // A part this reader doesn't have opens as the first they do.
  const part: Part | undefined = has[want] ? want : [...order, "connection" as const].find((p) => has[p]);
  const to = (p: Part) => setOptions({ tab: p || null, item: null, queue: null, set: null, pver: null, mgroup: null });
  const item = (p: Part, label: string) =>
    has[p] && (
      <button type="button" key={p || "dash"} className={`otel-rl${part === p ? " on" : ""}`} aria-current={part === p ? "page" : undefined} onClick={() => part !== p && to(p)}>
        {label}
      </button>
    );
  const rail = (
    <nav className="otel-rail" aria-label="OpenTelemetry">
      {item("", "Dashboard")}
      {item("prompts", "Prompts")}
      {item("review", "Review queues")}
      {item("sets", "Test sets")}
      {item("alerts", "Alerts")}
      {connection && (
        <>
          <span className="otel-rsec">Connection</span>
          {item("connection", "Ingest keys and endpoint")}
        </>
      )}
    </nav>
  );
  return (
    <div className="studio ap lr ad trc otel" data-telemetry-part={!offered.ready ? "reading" : (part ?? "none")}>
      <header className="lv-top otel-top">
        <div>
          <h1>OpenTelemetry</h1>
          <p className="ap-muted">
            What your agents&rsquo; model calls add up to, from the traces they send: the figures over time, the prompts
            behind them, and the queues, test sets and alerts your team keeps on them.
          </p>
        </div>
        <button type="button" className="otel-pill" onClick={onTraces}>
          Open traces
        </button>
      </header>
      {!offered.ready ? (
        // Asked of the server at once: drawn whole when every part has answered, its shape until then.
        <div className="otel-body">
          <nav className="otel-rail" aria-hidden="true">
            {[62, 48, 74, 54, 40].map((w, i) => (
              <span key={i} className="otel-rl otel-rl-sk">
                <Sk w={`${w}%`} h={10} />
              </span>
            ))}
          </nav>
          <div className="otel-main">
            <div className="otel-head">
              <Sk w={120} h={16} />
              <Sk w="60%" h={10} />
            </div>
            <DashboardSkeleton />
          </div>
        </div>
      ) : part === undefined ? (
        <p className="ap-muted otel-none">This server keeps no OpenTelemetry figures, prompts, queues or alerts for you yet.</p>
      ) : (
        <div className="otel-body">
          {rail}
          <div className="otel-main tv tl-tab">
            <div className="otel-head">
              <h2>{PART[part].title}</h2>
              <p className="ap-muted">{PART[part].about}</p>
            </div>
            {part === "" ? (
              <TraceMetrics sel={sel} />
            ) : part === "prompts" ? (
              <TracePrompts sel={sel} onTrace={onTrace} />
            ) : part === "review" ? (
              <TraceReview sel={sel} onTrace={onTrace} />
            ) : part === "sets" ? (
              <TestSets sel={sel} onTrace={onTrace} />
            ) : part === "alerts" ? (
              <TraceAlerts sel={sel} />
            ) : (
              <section className="studio-goals otel-host">{connection}</section>
            )}
          </div>
        </div>
      )}
    </div>
  );
}
