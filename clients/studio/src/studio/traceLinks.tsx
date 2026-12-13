// What ties one OpenTelemetry trace to others, drawn the same on every view: the chip that opens its session's
// page, and the traces linked to it both ways (`otel_trace`'s `links`): what caused it, and what it led to. Only
// traces the reader may read are ever among them (the server leaves the rest out).
import { entryHref, otelId, otelSessionId, type OtelLinked, type OtelListed, type OtelTraceAnswer } from "./otelSteps";
import { PageLink } from "./Trace";
import { factsOfListed, specOf } from "./traceKinds";
import { CAUSED_BY } from "./traceSession";

/** Opens a trace's or a session's page by its entry (`otel:<trace id>`, `otel-session:<id>`). */
export type OpenEntry = (entry: string) => void;

/** A session's id as a chip or a title has room for it. */
export const shortSession = (id: string) => ([...id].length > 14 ? `${[...id].slice(0, 12).join("")}…` : id);

/** The chip a trace's header shows for its session: it opens the session's page. None for a trace of no session. */
export function SessionChip({ session, onOpen }: { session?: string | null; onOpen?: OpenEntry }) {
  if (!session) return null;
  const entry = otelSessionId(session);
  return (
    <span className="tv-c tv-c-session" title={`Session ${session}: every trace of it`} data-session={session}>
      <PageLink href={entryHref(entry)} go={onOpen && (() => onOpen(entry))}>
        session {shortSession(session)}
      </PageLink>
    </span>
  );
}

/** A linked trace in a line: its kind, its title and its one-line summary as the list writes them, and a link. */
export function LinkedTrace({ t, onOpen, label = "Open" }: { t: OtelListed; onOpen?: OpenEntry; label?: string }) {
  const spec = specOf(t.kind);
  const facts = factsOfListed(t);
  const entry = otelId(t.trace_id);
  return (
    <span className="tl-trace" data-linked-trace={t.trace_id} data-trace-kind={spec.kind}>
      <span className="tv-pill">{spec.label}</span>
      <span className="tl-title" title={spec.title(facts)}>
        {spec.title(facts)}
      </span>
      <span className="tr-muted tr-small tl-sum">{spec.summary(facts)}</span>
      <PageLink href={entryHref(entry)} go={onOpen && (() => onOpen(entry))}>
        {label} →
      </PageLink>
    </span>
  );
}

/** A trace's links both ways: what caused it, and what it led to. Nothing where it has neither. */
export function LinkedTraces({ links, onOpen }: { links?: OtelTraceAnswer["links"]; onOpen?: OpenEntry }) {
  const to = links?.to ?? [];
  const from = links?.from ?? [];
  if (!to.length && !from.length) return null;
  const group = (name: string, dir: "to" | "from", of: OtelLinked[]) =>
    of.length > 0 && (
      <div className="tl-group" data-links={dir}>
        <span className="tv-lb tl-name">{name}</span>
        <ul className="tl-list">
          {of.map((l) => (
            <li key={`${l.trace.trace_id}:${l.kind}`}>
              <LinkedTrace t={l.trace} onOpen={onOpen} />
            </li>
          ))}
        </ul>
      </div>
    );
  const caused = (of: OtelLinked[]) => of.filter((l) => l.kind === CAUSED_BY);
  const other = (of: OtelLinked[]) => of.filter((l) => l.kind !== CAUSED_BY);
  return (
    <section className="tr-card tl" aria-label="Linked traces">
      {group("Caused by", "to", caused(to))}
      {group("Led to", "from", caused(from))}
      {group("Links to", "to", other(to))}
      {group("Linked from", "from", other(from))}
    </section>
  );
}

/** The traces of `kind` a trace is linked to as a job is to its cause, on one side: an extraction's fact check
 * (`from`), a fact check's extractions (`to`). */
export function causal(links: OtelTraceAnswer["links"] | undefined, dir: "to" | "from", kind: string): OtelListed[] {
  return (links?.[dir] ?? []).filter((l) => l.kind === CAUSED_BY && specOf(l.trace.kind).kind === kind).map((l) => l.trace);
}
