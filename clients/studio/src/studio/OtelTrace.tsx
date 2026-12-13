// An OpenTelemetry trace's page (`#/conversation/otel:<trace id>`, or beside the Traces list as `?open=otel:<trace
// id>`): an application's agent at work, as its spans came over OTLP (`/v1/traces`) and memstore keeps them whole
// (`/browse {op: "otel_trace"}`). The page reads the trace, then hands it to the view its kind opens in
// (traceViews.tsx): an agent's turn, a batch judgement, an extraction, a request, or, for any other kind and
// whenever asked, its spans as they arrived.
import "./studio.css";
import "./trace-page.css";
import "./advice-page.css";
import { useEffect, useMemo, useState } from "react";
import { browse } from "../memory/api";
import { errorText } from "../transport";
import type { Selection } from "../memory/types";
import { OTEL, spansOf, type OtelTraceAnswer } from "./otelSteps";
import type { OpenEntry } from "./traceLinks";
import { PanelBar, type Embedded } from "./Trace";
import { useFeedback } from "./traceFeedbackUi";
import { traceModel } from "./traceModel";
import { VIEWS, viewOf } from "./traceViews";

export { took } from "./traceModel";

export function OtelTrace({
  sel,
  id,
  onTraces,
  onOpen,
  embedded,
}: {
  sel: Selection;
  /** `otel:<trace id>`. */
  id: string;
  /** Opens the list of traces (the breadcrumb's first link; `#/sessions` without it). */
  onTraces?: () => void;
  /** Opens its session's page or a trace linked to it, by its entry; a link to its page without it. */
  onOpen?: OpenEntry;
  embedded?: Embedded;
}) {
  const traceId = id.slice(OTEL.length);
  const [got, setGot] = useState<{ id: string; a?: OtelTraceAnswer; error?: unknown } | null>(null);
  useEffect(() => {
    let live = true;
    browse<OtelTraceAnswer>({ op: "otel_trace", trace_id: traceId }, sel).then(
      (a) => live && setGot({ id, a }),
      (error: unknown) => live && setGot({ id, error }),
    );
    return () => {
      live = false;
    };
  }, [sel.org, sel.team, id]);
  const a = got?.id === id ? got.a : undefined;
  // Its links both ways, read apart from its spans: finding what links to it reads more than the trace itself.
  const [linked, setLinked] = useState<{ id: string; links?: OtelTraceAnswer["links"] } | null>(null);
  useEffect(() => {
    let live = true;
    browse<OtelTraceAnswer>({ op: "otel_trace", trace_id: traceId, linked_from: true, spans: false }, sel).then(
      (l) => live && setLinked({ id, links: l.links }),
      () => {},
    );
    return () => {
      live = false;
    };
  }, [sel.org, sel.team, id]);
  const links = (linked?.id === id ? linked.links : undefined) ?? a?.links;
  // The kind the server says, else (a server from before kinds) the one its spans say.
  const m = useMemo(() => traceModel(traceId, spansOf(a?.spans ?? []), a?.kind), [traceId, a]);
  const [asGeneric, setGeneric] = useState(false);
  // What was said of the trace and of its spans, and how to say more: read once for the page, shown by every part.
  const fb = useFeedback(sel, useMemo(() => ({ trace_id: traceId }), [traceId]));

  const said = (text: React.ReactNode, alert = false) => (
    <div className="studio tr">
      {embedded && <PanelBar {...embedded} />}
      <p className={alert ? "tr-bad" : "tr-muted"} role={alert ? "alert" : undefined}>
        {text}
      </p>
    </div>
  );
  if (got?.error) return said(errorText(got.error), true);
  if (!a) return said("Reading the trace…");
  if (!m.spans.length) return said("No span of this trace is yours to read, or it is gone.");

  const { View } = asGeneric ? VIEWS.generic : viewOf(m.kind);
  return (
    <article className="studio tr tv" data-trace-kind={m.kind} data-trace-view={asGeneric ? "generic" : viewOf(m.kind).kind}>
      <View sel={sel} id={id} m={m} a={a} fb={fb} links={links} onOpen={onOpen} asGeneric={asGeneric} setGeneric={setGeneric} onTraces={onTraces} embedded={embedded} />
    </article>
  );
}
