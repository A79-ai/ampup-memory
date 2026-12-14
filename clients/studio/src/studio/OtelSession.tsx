// A session's page (`#/conversation/otel-session:<id>`, or beside the Traces list): every OpenTelemetry trace that
// names one session, in the order they ran, each placed on the session's clock, then what memory did with the
// session: the background work its traces caused, by the links those jobs' traces name. Read from `/browse {op:
// "otel_traces", session}`, which answers only with traces the reader may read.
import "./studio.css";
import "./trace-page.css";
import "./advice-page.css";
import "./trace-views.css";
import { useEffect, useMemo, useState } from "react";
import { browse } from "../memory/api";
import { errorText } from "../transport";
import type { Selection } from "../memory/types";
import {
  OTEL_SESSION,
  entryHref,
  otelId,
  spansOf,
  type OtelListed,
  type OtelSessionAnswer,
  type OtelTraceAnswer,
} from "./otelSteps";
import { CopyId, PageLink, PanelBar, TraceLoading, stamp, type Embedded } from "./Trace";
import { badgeOf, feedbackIndex, recordsOn } from "./traceFeedback";
import { FeedbackList, FeedbackNote, FeedbackThumbs, useFeedback, useFeedbackTraces } from "./traceFeedbackUi";
import { ActionMenu } from "./traceSpans";
import { factsOfListed, specOf } from "./traceKinds";
import { LinkedTrace, shortSession, type OpenEntry } from "./traceLinks";
import { failuresSaid, took, traceModel } from "./traceModel";
import { sessionModel } from "./traceSession";
import { count, money } from "./traceStats";
import { cutAt } from "./urls";

/** The most days back a session's traces are read: as far as the list of traces goes. */
const DAYS = 30;
/** The most turns whose own spans are read for their titles (what was asked). */
const TITLED = 24;

const plural = (n: number, one: string, many = `${one}s`) => `${n.toLocaleString()} ${n === 1 ? one : many}`;
const ns = (ms: number) => Math.round(ms * 1e6);

/** Each turn's title as its own page writes it (an agent's: what it was asked), read from its spans: the list
 * knows only its root span's name. */
function useTitles(sel: Selection, turns: OtelListed[]) {
  const key = turns.map((t) => t.trace_id).join(",");
  const [titles, setTitles] = useState<{ key: string; by: Record<string, string> }>({ key, by: {} });
  useEffect(() => {
    let live = true;
    for (const t of turns.slice(0, TITLED))
      browse<OtelTraceAnswer>({ op: "otel_trace", trace_id: t.trace_id }, sel).then(
        (a) => {
          if (!live) return;
          const m = traceModel(t.trace_id, spansOf(a.spans), a.kind);
          const title = specOf(m.kind).title(factsOfListed(t), m);
          setTitles((was) => ({ key, by: { ...(was.key === key ? was.by : {}), [t.trace_id]: title } }));
        },
        () => {},
      );
    return () => {
      live = false;
    };
  }, [sel.org, sel.team, key]);
  return titles.key === key ? titles.by : {};
}

export function OtelSession({
  sel,
  id,
  onTraces,
  onOpen,
  embedded,
}: {
  sel: Selection;
  /** `otel-session:<session id>`. */
  id: string;
  onTraces?: () => void;
  /** Opens one of its traces (`otel:<trace id>`). */
  onOpen?: OpenEntry;
  embedded?: Embedded;
}) {
  const session = id.slice(OTEL_SESSION.length);
  const [got, setGot] = useState<{ id: string; a?: OtelSessionAnswer; error?: unknown } | null>(null);
  useEffect(() => {
    let live = true;
    browse<OtelSessionAnswer>({ op: "otel_traces", session, days: DAYS }, sel).then(
      (a) => live && setGot({ id, a }),
      (error: unknown) => live && setGot({ id, error }),
    );
    return () => {
      live = false;
    };
  }, [sel.org, sel.team, id]);
  const a = got?.id === id ? got.a : undefined;
  const m = useMemo(() => sessionModel(session, a?.traces ?? [], a?.linked ?? []), [session, a]);
  const titles = useTitles(
    sel,
    useMemo(() => m.turns.map((x) => x.t), [m]),
  );
  // What was said of the session, and of each of its traces (as the list of traces counts it).
  // The session is its turns' service's: memory's own work on it (another service's traces) names the same id.
  const service = useMemo(() => (m.turns[0] ?? { t: a?.traces[0] }).t?.service, [m, a]);
  const target = useMemo(() => ({ conversation_id: session, ...(service ? { service } : {}) }), [session, service]);
  const fb = useFeedback(sel, a ? target : null);
  const listed = useFeedbackTraces(sel, true, DAYS);
  const given = useMemo(() => feedbackIndex(listed), [listed]);
  const [noting, setNoting] = useState<"note" | "bad" | null>(null);

  const said = (text: React.ReactNode, alert = false) => (
    <div className="studio tr">
      {embedded && <PanelBar {...embedded} />}
      <p className={alert ? "tr-bad" : "tr-muted"} role={alert ? "alert" : undefined}>
        {text}
      </p>
    </div>
  );
  if (got?.error) return said(errorText(got.error), true);
  if (!a) return <TraceLoading label="Reading the session…" embedded={embedded} />;
  if (!m.turns.length && !m.background.length)
    return said(`No trace of this session from the last ${DAYS} days is yours to read.`);

  const open = (t: OtelListed, label: string) => (
    <PageLink href={entryHref(otelId(t.trace_id))} go={onOpen && (() => onOpen(otelId(t.trace_id)))}>
      {label}
    </PageLink>
  );
  const errors = failuresSaid(m.errors, m.failedTurns > 0);
  const services = [...new Set(a.traces.map((t) => t.service))];
  return (
    <article className="studio tr tv ts" data-session={session}>
      {embedded ? (
        <PanelBar {...embedded} />
      ) : (
        <nav aria-label="Breadcrumb" className="tr-crumbs">
          <PageLink href="#/sessions" go={onTraces}>
            Traces
          </PageLink>
          <span aria-hidden="true">/</span>
          <span>{services[0] ?? "app"}</span>
          <span aria-hidden="true">/</span>
          <span aria-current="page">Session</span>
        </nav>
      )}
      <header className="tr-head">
        <div className="tr-head-top">
          <h1 className="tr-title" title={session}>
            Session {[...session].length > 40 ? shortSession(session) : session}
          </h1>
          <div className="tr-head-pills">
            <CopyId id={session} what="session" />
            <span className="tv-tools">
              <FeedbackThumbs fb={fb} target={target} what="session" onBad={() => setNoting("bad")} />
              {fb.canGive && <ActionMenu items={[["Add a note…", () => setNoting("note")]]} />}
            </span>
          </div>
        </div>
        <p className="tv-lede">Every trace of one conversation, in the order they ran.</p>
        <div className="tv-chips tv-flat">
          <span className="tv-c" data-session-turns={m.turns.length}>
            {plural(m.turns.length, "turn")}
          </span>
          {m.turns.length > 0 && (
            <span className="tv-c" title="Its turns' time added up, and from its first turn's start to its last one's end">
              {took(ns(m.workingMs))} of work over {took(ns(m.t1 - m.t0))}
            </span>
          )}
          {m.tokens != null && <span className="tv-c">{count(m.tokens)} tokens</span>}
          {m.cost != null && (
            <span className="tv-c" title="As the spans reported it">
              {money(m.cost)}
            </span>
          )}
          {m.t0 > 0 && <span className="tv-c">{stamp(m.t0 * 1000)}</span>}
          <span className={`tv-c${errors ? " tv-c-bad" : ""}`}>{errors || "no errors"}</span>
        </div>
        {noting && <FeedbackNote target={target} bad={noting === "bad"} what="session" onClose={() => setNoting(null)} />}
        <FeedbackList fb={fb} target={target} records={recordsOn(fb.records, target).filter((r) => !r.mine)} />
        {a.total > a.traces.length && (
          <p className="tr-muted tr-small">
            The first {a.traces.length.toLocaleString()} of its {a.total.toLocaleString()} traces are shown.
          </p>
        )}
      </header>

      {m.turns.length > 0 && (
        <div className="tv-table-wrap">
          <table className="tv-table ts-turns">
            <thead>
              <tr>
                <th scope="col">#</th>
                <th scope="col">Turn</th>
                <th scope="col">Time, on the session&rsquo;s clock</th>
                <th scope="col" className="ts-num">
                  Cost
                </th>
                <th scope="col" aria-label="Open" />
              </tr>
            </thead>
            <tbody>
              {m.turns.map(({ n, t, from, to }) => {
                const spec = specOf(t.kind);
                const facts = factsOfListed(t);
                const title = titles[t.trace_id] ?? spec.title(facts);
                const badge = badgeOf(given.traces.get(t.trace_id));
                return (
                  <tr key={t.trace_id} data-turn={n} data-trace={t.trace_id}>
                    <td className="tr-muted">{n}</td>
                    <td>
                      <div className="ts-title" title={title}>
                        {cutAt(title, 140)}
                      </div>
                      <div className="ts-sub">
                        <span className="tv-pill">{spec.label}</span>
                        <span className={`tr-small ${t.failed ? "tv-bad" : "tr-muted"}`}>{spec.summary(facts)}</span>
                        {badge && <span className={`tf-said ${badge.wrong ? "tf-said-bad" : "tf-said-some"}`}>{badge.text}</span>}
                      </div>
                    </td>
                    <td className="ts-clock">
                      <div className="ts-track" title={`${stamp(Date.parse(t.started_at) * 1000)} · ${took(ns(t.duration_ms))}`}>
                        <span
                          className={`ts-bar${t.failed ? " ts-bar-bad" : ""}`}
                          style={{ left: `${from * 100}%`, width: `max(3px, ${(to - from) * 100}%)` }}
                        />
                      </div>
                      <div className="tr-muted tr-small">{took(ns(t.duration_ms))}</div>
                    </td>
                    <td className="ts-num mono">{t.cost ? money(t.cost) : <span className="tr-muted">—</span>}</td>
                    <td className="ts-open">{open(t, "Open →")}</td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}

      <section className="tr-card ts-memory" aria-label="What memory did with this session">
        <div className="tv-bar-line">
          <b>What memory did with this session</b>
        </div>
        {m.background.length ? (
          <ol className="ts-chain">
            <li className="ts-step">
              <span className="tv-pill">Session</span>
              <span className="tr-muted tr-small">{plural(m.turns.length, "turn")}</span>
            </li>
            {m.background.map((t) => (
              <li key={t.trace_id} className="ts-step">
                <span className="ts-arrow" aria-hidden="true">
                  →
                </span>
                <LinkedTrace t={t} onOpen={onOpen} />
              </li>
            ))}
          </ol>
        ) : (
          <p className="tr-muted tr-small">
            No background work names this session or links to one of its traces: nothing was read from it, or that work
            left no trace you may read.
          </p>
        )}
      </section>
    </article>
  );
}
