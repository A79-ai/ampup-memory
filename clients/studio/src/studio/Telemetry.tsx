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

/** Which part is open: the Dashboard (`""`; `overview` was its name on Traces), Prompts, Review queues, Test sets,
 * Alerts, or the host's Connection. */
type Part = "" | "prompts" | "review" | "sets" | "alerts" | "connection";
const PARTS = ["", "overview", "prompts", "review", "sets", "alerts", "connection"] as const;

/** The parts of OpenTelemetry the server (and host) offer this reader: each hidden where its read isn't answered. */
export type TelemetryOffered = { metrics: boolean; prompts: boolean; lists: boolean; alerts: boolean };

/** What the server answers of OpenTelemetry for this reader (`null` while asked). */
export function useTelemetryOffered(sel: Selection): TelemetryOffered {
  return {
    metrics: useMetricsOffered(sel) === true,
    prompts: usePromptsOffered(sel) === true,
    lists: useListsOffered(sel) === true,
    alerts: useMonitorsOffered(sel) === true,
  };
}

/** Whether the reader has any of it: Traces links here only then. */
export const anyTelemetry = (o: TelemetryOffered) => o.metrics || o.prompts || o.lists || o.alerts;

const LEDES: Record<Part, string> = {
  "": "Your OpenTelemetry traces over time: how many, how they failed, how long they took, what they cost, and what was scored or said of them.",
  prompts: "Each prompt your model calls named, its versions side by side: how each did, and what changed from one to the next.",
  review: "Review queues: the spans and traces waiting for a person's feedback, by a rule or added by hand.",
  sets: "Test sets made from traces: each item's input and output, with the reply it should have given.",
  alerts: "Scoring rules, alert rules and your webhook: what marks a trace as it is stored, and what tells you when a figure goes wrong.",
  connection: "Where your agents, SDKs and AI gateways send their traces, and the keys that decide who reads them.",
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
  return (
    <div className="studio ap lr ad trc otel" data-telemetry-part={part ?? "none"}>
      <header className="lv-top">
        <div>
          <h1>OpenTelemetry</h1>
          <p className="ap-muted">{part !== undefined ? LEDES[part] : LEDES[""]}</p>
        </div>
        <button type="button" className="otel-pill" onClick={onTraces}>
          Open traces
        </button>
      </header>
      {part === undefined ? (
        <p className="ap-muted">This server keeps no OpenTelemetry figures, prompts, queues or alerts for you yet.</p>
      ) : (
        <div className="otel-body">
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
          <div className="otel-main tv tl-tab">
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
