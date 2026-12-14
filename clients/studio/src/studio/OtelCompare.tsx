// Two OpenTelemetry traces side by side (`#/conversation/otel-compare:<trace id>,<trace id>`, or beside the Traces
// list as `?open=…`): both headers' figures and the difference, their steps lined up on one time scale with what
// changed marked, and, for two fact checks, their verdicts by statement. Each trace is read as its own page reads
// it (`/browse {op: "otel_trace"}`), so a trace the reader may not read is no part of a comparison either.
import "./studio.css";
import "./trace-page.css";
import "./advice-page.css";
import { useEffect, useMemo, useState } from "react";
import { browse } from "../memory/api";
import { errorText } from "../transport";
import type { Selection } from "../memory/types";
import { entryHref, otelId, spansOf, type OtelTraceAnswer } from "./otelSteps";
import { PageLink, PanelBar, TraceLoading, stamp, type Embedded } from "./Trace";
import { align, comparedOf, figures, otelCompareId, tally, verdicts, type Pair } from "./traceCompare";
import { factsOf, specOf } from "./traceKinds";
import type { OpenEntry } from "./traceLinks";
import { brief, took, traceModel, type Judged, type Node, type TraceModel } from "./traceModel";

function useTrace(sel: Selection, traceId: string) {
  const [got, setGot] = useState<{ id: string; a?: OtelTraceAnswer; error?: unknown } | null>(null);
  useEffect(() => {
    let live = true;
    browse<OtelTraceAnswer>({ op: "otel_trace", trace_id: traceId }, sel).then(
      (a) => live && setGot({ id: traceId, a }),
      (error: unknown) => live && setGot({ id: traceId, error }),
    );
    return () => {
      live = false;
    };
  }, [sel.org, sel.team, traceId]);
  const mine = got?.id === traceId ? got : null;
  const m = useMemo(() => (mine?.a ? traceModel(traceId, spansOf(mine.a.spans), mine.a.kind) : null), [traceId, mine?.a]);
  return { m, error: mine?.error, ready: !!mine };
}

/** A span's link: its trace's page with its drawer open. */
const spanHref = (traceId: string, n: Node) => `${entryHref(otelId(traceId))}?span=${encodeURIComponent(n.id)}`;

function Bar({ m, n, scale }: { m: TraceModel; n?: Node; scale: bigint }) {
  if (!n) return <span className="tc-track tc-none" />;
  const pct = (ns: bigint) => (scale > 0n ? Number((ns * 10000n) / scale) / 100 : 0);
  return (
    <span className="tc-track">
      <span
        className={`tv-bar tv-bar-${n.role}${n.failed ? " tv-bar-err" : ""}${n.noEnd ? " tv-bar-open" : ""}`}
        style={{ left: `${pct(n.start - m.t0)}%`, width: `${Math.max(pct(n.end - n.start), 0.4)}%` }}
      />
    </span>
  );
}

const verdictSaid = (j: Judged | undefined) =>
  !j ? "—" : `${j.verdict?.choice ?? (j.failed ? "failed" : "no verdict")}${j.outcome ? ` · ${j.outcome}` : ""}`;

export function OtelCompare({
  sel,
  id,
  onTraces,
  onOpen,
  embedded,
}: {
  sel: Selection;
  /** `otel-compare:<trace id>,<trace id>`. */
  id: string;
  onTraces?: () => void;
  onOpen?: OpenEntry;
  embedded?: Embedded;
}) {
  const ids = comparedOf(id);
  const a = useTrace(sel, ids?.[0] ?? "");
  const b = useTrace(sel, ids?.[1] ?? "");
  const [changedOnly, setChangedOnly] = useState(false);
  const pairs = useMemo(() => (a.m && b.m ? align(a.m, b.m) : []), [a.m, b.m]);

  const said = (text: React.ReactNode, alert = false) => (
    <div className="studio tr">
      {embedded && <PanelBar {...embedded} />}
      <p className={alert ? "tr-bad" : "tr-muted"} role={alert ? "alert" : undefined}>
        {text}
      </p>
    </div>
  );
  if (!ids) return said("A comparison names two traces by their ids.", true);
  if (a.error || b.error) return said(errorText(a.error ?? b.error), true);
  if (!a.ready || !b.ready || !a.m || !b.m) return <TraceLoading label="Reading the two traces…" embedded={embedded} />;
  const [ma, mb] = [a.m, b.m];
  if (!ma.spans.length || !mb.spans.length)
    return said(`No span of the ${!ma.spans.length ? "first" : "second"} trace is yours to read, or it is gone.`);

  const scale = ma.t1 - ma.t0 > mb.t1 - mb.t0 ? ma.t1 - ma.t0 : mb.t1 - mb.t0;
  const t = tally(pairs);
  const judged = specOf(ma.kind).kind === "judge" && specOf(mb.kind).kind === "judge" ? verdicts(ma, mb) : [];
  const moved = judged.filter((v) => v.changed).length;
  const shown = changedOnly ? pairs.filter((p) => !p.a || !p.b || p.input || p.output) : pairs;
  const open = (entry: string) => (onOpen ? () => onOpen(entry) : undefined);
  const head = (m: TraceModel, which: string) => {
    const spec = specOf(m.kind);
    const us = (ns: bigint) => Number(ns / 1000n);
    return (
      <div className="tc-side" data-side={which}>
        <div className="tc-which">
          {which} · {spec.label} · {m.sum.services[0] ?? "app"}
          {m.sum.start != null && ` · ${stamp(us(m.sum.start))}`}
        </div>
        <div className="tc-title">
          <PageLink href={entryHref(otelId(m.traceId))} go={open(otelId(m.traceId))}>
            {brief(spec.title(factsOf(m), m), 110) || m.traceId.slice(0, 8)}
          </PageLink>
        </div>
        <div className="tr-muted tr-small mono">{m.traceId.slice(0, 8)}</div>
      </div>
    );
  };
  const mark = (p: Pair) =>
    !p.a ? "only in B" : !p.b ? "only in A" : p.input && p.output ? "input and output changed" : p.input ? "input changed" : p.output ? "output changed" : "";
  return (
    <div className="studio tr tv tc" data-compare={id}>
      {embedded ? (
        <PanelBar {...embedded} />
      ) : (
        <nav aria-label="Breadcrumb" className="tr-crumbs">
          <PageLink href="#/sessions" go={onTraces}>
            Traces
          </PageLink>
          <span aria-hidden="true">/</span>
          <span aria-current="page">Compare</span>
        </nav>
      )}
      <header className="tr-head">
        <div className="tc-heads">
          {head(ma, "A")}
          {head(mb, "B")}
        </div>
        <div className="tv-acts">
          <span className="tv-lk">
            <PageLink href={entryHref(otelCompareId(mb.traceId, ma.traceId))} go={open(otelCompareId(mb.traceId, ma.traceId))}>
              Swap A and B
            </PageLink>
          </span>
        </div>
      </header>

      <div className="tv-table-wrap">
        <table className="tv-table tc-figures">
          <thead>
            <tr>
              <th />
              <th>A</th>
              <th>B</th>
              <th>B against A</th>
            </tr>
          </thead>
          <tbody>
            {figures(ma, mb).map((f) => (
              <tr key={f.name} data-figure={f.name}>
                <td>{f.name}</td>
                <td className="tc-num">{f.a}</td>
                <td className="tc-num">{f.b}</td>
                <td className={`tc-num tc-${f.way}`}>{f.diff}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>

      {judged.length > 0 && (
        <section className="tr-card tc-card">
          <h2 className="tc-h">
            Verdicts by statement · {moved ? `${moved} changed` : "none changed"} of {judged.filter((v) => v.a && v.b).length} both judged
          </h2>
          <div className="tv-table-wrap">
            <table className="tv-table tc-verdicts">
              <thead>
                <tr>
                  <th>Statement</th>
                  <th>A</th>
                  <th>B</th>
                </tr>
              </thead>
              <tbody>
                {judged.map((v, i) => (
                  <tr key={i} className={v.changed ? "tc-changed" : ""} data-verdict={v.changed ? "changed" : v.a && v.b ? "same" : "alone"}>
                    <td className="tv-stmt" title={v.statement}>
                      {brief(v.statement, 160)}
                    </td>
                    <td>{v.a ? <a href={spanHref(ma.traceId, v.a.node)}>{verdictSaid(v.a)}</a> : "—"}</td>
                    <td>{v.b ? <a href={spanHref(mb.traceId, v.b.node)}>{verdictSaid(v.b)}</a> : "—"}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </section>
      )}

      <section className="tr-card tc-card">
        <div className="tc-steps-head">
          <h2 className="tc-h">
            Steps · {t.paired} in both, {t.changed} changed · {t.onlyA} only in A · {t.onlyB} only in B
          </h2>
          <button type="button" className={`tv-f${changedOnly ? " on" : ""}`} aria-pressed={changedOnly} onClick={() => setChangedOnly(!changedOnly)}>
            Only what differs
          </button>
        </div>
        <div className="tc-steps" role="table" aria-label="The two traces' steps on one time scale">
          <div className="tc-row tc-axis" role="row">
            <span>Step</span>
            <span>A · 0 to {took(scale)}</span>
            <span>B · 0 to {took(scale)}</span>
            <span>A</span>
            <span>B</span>
            <span>What differs</span>
          </div>
          {shown.map((p, i) => {
            const n = (p.a ?? p.b)!;
            const differs = mark(p);
            return (
              <div key={i} className={`tc-row${differs ? " tc-differs" : ""}`} role="row" data-pair={!p.a ? "b" : !p.b ? "a" : p.input || p.output ? "changed" : "same"}>
                <span className="tc-name" title={n.label}>
                  {n.role === "model" ? "Model · " : "Tool · "}
                  {n.label}
                </span>
                <Bar m={ma} n={p.a} scale={scale} />
                <Bar m={mb} n={p.b} scale={scale} />
                <span className="tc-num">{p.a ? <a href={spanHref(ma.traceId, p.a)}>{took(p.a.end - p.a.start)}</a> : "—"}</span>
                <span className="tc-num">{p.b ? <a href={spanHref(mb.traceId, p.b)}>{took(p.b.end - p.b.start)}</a> : "—"}</span>
                <span className="tc-mark">{differs}</span>
              </div>
            );
          })}
          {!shown.length && <p className="tr-muted tr-small tc-empty">{pairs.length ? "Every step is the same in both." : "Neither trace has a model call or a tool run."}</p>}
        </div>
      </section>
    </div>
  );
}
