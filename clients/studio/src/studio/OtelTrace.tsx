// An OpenTelemetry trace's page (`#/conversation/otel:<trace id>`, or beside the Traces list as `?open=otel:<trace
// id>`): an application's agent at work, as its spans came over OTLP (`/v1/traces`) and memstore keeps them whole
// (`/browse {op: "otel_trace"}`). Drawn as a session's trace is (Trace.tsx's pieces): what it is (its first message,
// the service, its models, when and for how long, what its calls used), how it went (the spans that failed: nothing
// grades these traces), the conversation one row per turn on the same timeline, then its spans as a tree with a
// waterfall, each opening to its attributes, resource and scope, and the trace to download as OTLP JSON.
import "./studio.css";
import "./trace-page.css";
import "./advice-page.css";
import { useEffect, useMemo, useRef, useState } from "react";
import { browse } from "../memory/api";
import { errorText } from "../transport";
import type { Selection } from "../memory/types";
import { readView, turns, writeView, type Turn, type View } from "./traceSteps";
import {
  OTEL,
  SPAN_KIND,
  attrsOf,
  otelSteps,
  otlpExport,
  spansOf,
  summary,
  tree,
  type KeyValue,
  type OtelTraceAnswer,
  type Span,
} from "./otelSteps";
import { TraceTimeline } from "./traceTimeline";
import { CopyId, PageLink, PanelBar, Reply, StepView, Steps, plural, stamp, type Embedded } from "./Trace";
import { count, money } from "./traceStats";
import { cutAt, headline } from "./urls";
import { UrlText } from "./UrlText";

/** A length of time from nanoseconds, as a person reads it: 840 ms, 3.2 s, 4 m 10 s. */
export function took(ns: bigint | number): string {
  const ms = Number(ns) / 1e6;
  if (ms < 1) return `${Math.round(ms * 1000)} µs`;
  if (ms < 1000) return `${Math.round(ms)} ms`;
  const s = ms / 1000;
  if (s < 60) return `${s < 10 ? s.toFixed(1) : Math.round(s)} s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m} m ${Math.round(s % 60)} s`;
  return `${Math.floor(m / 60)} h ${m % 60} m`;
}

/** The view in the link: what follows the entry in `#/conversation/<entry>/<view>`. */
const viewInHash = () => {
  const m = /^#\/(?:conversation|c)\/[^/]*\/(.*)$/.exec(location.hash);
  return decodeURIComponent(m?.[1] ?? "");
};

/** An attribute's value as it reads in a table: text as it is, anything else as JSON. */
const shown = (v: unknown) => (typeof v === "string" ? v : JSON.stringify(v));

function Attrs({ kvs, none = "None." }: { kvs: KeyValue[] | undefined; none?: string }) {
  const a = attrsOf(kvs);
  const keys = Object.keys(a);
  if (!keys.length) return <p className="tr-muted tr-small">{none}</p>;
  return (
    <dl className="st-kv st-small ot-kv">
      {keys.map((k) => (
        <div key={k} className="ot-kv-row">
          <dt className="mono">{k}</dt>
          <dd className="mono">{shown(a[k])}</dd>
        </div>
      ))}
    </dl>
  );
}

/** A span opened: its ids, times and status, its attributes and events, and the resource and scope it came with. */
function SpanDetail({ s, t0 }: { s: Span; t0: bigint }) {
  const sp = s.row.span;
  const res = s.row.resource;
  const scope = s.row.scope;
  return (
    <div className="ot-span-detail">
      <dl className="st-kv st-small">
        <dt>Span</dt>
        <dd className="mono">{s.id || "—"}</dd>
        {s.parent && (
          <>
            <dt>Parent</dt>
            <dd className="mono">{s.parent}</dd>
          </>
        )}
        <dt>Kind</dt>
        <dd>{SPAN_KIND[s.kind] ?? s.kind}</dd>
        <dt>Status</dt>
        <dd>
          {s.status === 2 ? `error${s.error && s.error !== "error" ? `: ${s.error}` : ""}` : s.status === 1 ? "ok" : "unset"}
        </dd>
        <dt>Starts</dt>
        <dd>
          +{took(s.start - t0)} · {took(s.end - s.start)}
        </dd>
      </dl>
      <h3>Attributes</h3>
      <Attrs kvs={sp.attributes} />
      {(sp.events?.length ?? 0) > 0 && (
        <>
          <h3>Events</h3>
          <ul className="ot-events">
            {sp.events!.map((e, i) => (
              <li key={i}>
                <b>{e.name || "event"}</b>
                {e.timeUnixNano != null && (
                  <span className="tr-muted tr-small"> · +{took(BigInt(e.timeUnixNano) - t0)}</span>
                )}
                <Attrs kvs={e.attributes} none="" />
              </li>
            ))}
          </ul>
        </>
      )}
      <h3>Resource</h3>
      <Attrs kvs={res?.resource?.attributes} />
      <h3>
        Scope
        {scope?.scope?.name && (
          <span className="mono tr-muted tr-small">
            {" "}
            {scope.scope.name}
            {scope.scope.version ? ` ${scope.scope.version}` : ""}
          </span>
        )}
      </h3>
      <Attrs kvs={scope?.scope?.attributes} none={scope?.scope?.name ? "No attributes." : "None."} />
    </div>
  );
}

/** The spans as a tree beside a waterfall: each bar from its start to its end on the trace's whole time. */
function SpanTree({ spans, open, onOpen }: { spans: Span[]; open: string | null; onOpen: (id: string | null) => void }) {
  const rows = useMemo(() => tree(spans), [spans]);
  const starts = spans.map((s) => s.start).filter((t) => t > 0n);
  const t0 = starts.length ? starts.reduce((a, b) => (b < a ? b : a)) : 0n;
  const t1 = spans.reduce((a, s) => (s.end > a ? s.end : a), t0);
  const whole = Number(t1 - t0) || 1;
  const services = new Set(spans.map((s) => s.service));
  return (
    <div className="ot-spans" aria-label="Spans">
      <div className="ot-span-head">
        <span>Span</span>
        <span className="ot-num">
          Took
        </span>
        <span>
          0<span className="ot-end">{took(t1 - t0)}</span>
        </span>
      </div>
      {rows.map(({ s, depth }) => {
        const left = s.start > 0n ? (100 * Number(s.start - t0)) / whole : 0;
        const width = Math.max(0.4, (100 * Number(s.end > s.start ? s.end - s.start : 0n)) / whole);
        const on = open === s.id;
        return (
          <div key={s.id || `${s.name}${depth}`} className={`ot-span${on ? " on" : ""}`} id={`ot-span-${s.id}`}>
            <button
              type="button"
             
              className="ot-span-row"
              aria-expanded={on}
              onClick={() => onOpen(on ? null : s.id)}
            >
              <span className="ot-span-name" style={{ paddingLeft: `${depth * 14}px` }}>
                <span className="ot-chev" aria-hidden="true">
                  {on ? "▾" : "▸"}
                </span>
                <span className="ot-span-label" title={s.name}>
                  {s.name || "(no name)"}
                </span>
                {services.size > 1 && <span className="tr-muted tr-small"> · {s.service}</span>}
                {s.status === 2 && <span className="tr-pill tr-pill-bad ot-err">error</span>}
              </span>
              <span className="ot-num mono tr-small tr-muted">
                {took(s.end > s.start ? s.end - s.start : 0n)}
              </span>
              <span className="ot-track" aria-hidden="true">
                <span
                  className={`ot-bar${s.status === 2 ? " ot-bar-err" : ""}`}
                  style={{ left: `${Math.min(left, 99.6)}%`, width: `${Math.min(width, 100 - Math.min(left, 99.6))}%` }}
                />
              </span>
            </button>
            {on && <SpanDetail s={s} t0={t0} />}
          </div>
        );
      })}
    </div>
  );
}

export function OtelTrace({
  sel,
  id,
  onTraces,
  embedded,
}: {
  sel: Selection;
  /** `otel:<trace id>`. */
  id: string;
  /** Opens the list of traces (the breadcrumb's first link; `#/sessions` without it). */
  onTraces?: () => void;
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
  const spans = useMemo(() => spansOf(a?.spans ?? []), [a]);
  const all = useMemo(() => otelSteps(spans), [spans]);
  const sum = useMemo(() => summary(traceId, spans, all), [traceId, spans, all]);

  // The step linked to is kept in the link (`step=<n>`), as a session's trace keeps it.
  const [view, setView] = useState<View>(() => readView(viewInHash()));
  useEffect(() => {
    const here = `#/conversation/${encodeURIComponent(id)}`;
    if (location.hash !== here && !location.hash.startsWith(`${here}/`)) return;
    const v = writeView(view);
    const h = `${here}${v ? `/${encodeURIComponent(v)}` : ""}`;
    if (h !== location.hash) history.replaceState(history.state, "", h);
  }, [id, view]);
  const linked = view.step;
  const linkStep = (n: number) => setView((old) => ({ ...old, step: n }));

  const [turnOpen, setTurnOpen] = useState<Map<number, boolean>>(new Map());
  const [opened, setOpened] = useState<Set<number>>(new Set());
  const [spansShown, setSpansShown] = useState(false);
  const [spanOpen, setSpanOpen] = useState<string | null>(null);
  const [jump, setJump] = useState<string | null>(null);
  const spansRef = useRef<HTMLElement>(null);
  useEffect(() => {
    if (!jump) return;
    const el = document.getElementById(jump);
    el?.scrollIntoView({ block: "center" });
    el?.classList.add("st-step-flash");
    const t = setTimeout(() => el?.classList.remove("st-step-flash"), 1200);
    setJump(null);
    return () => clearTimeout(t);
  }, [jump]);

  const ts = useMemo(() => turns(all), [all]);
  const firstOf = (t: Turn) => t.ask ?? t.steps[0]!;
  type Piece = { reply: number } | { run: number[] };
  const pieces = (t: Turn): Piece[] => {
    const out: Piece[] = [];
    for (const i of t.steps) {
      const s = all[i]!;
      if (s.kind === "assistant" && !s.tool) out.push({ reply: i });
      else {
        const last = out[out.length - 1];
        if (last && "run" in last) last.run.push(i);
        else out.push({ run: [i] });
      }
    }
    return out;
  };
  // A few turns open at once; more stay rows until opened.
  const isOpen = (lo: number) => turnOpen.get(lo) ?? ts.length <= 4;
  const everyLo = ts.map(firstOf);
  const allOpen = everyLo.length > 0 && everyLo.every(isOpen);
  const asked = ts.filter((t) => t.ask != null).length;
  // A step picked (on the timeline, or by its link): its turn and its fold open, and the page goes to it.
  const pick = (i: number) => {
    for (const t of ts) {
      const lo = firstOf(t);
      if (i < lo || i > (t.steps[t.steps.length - 1] ?? lo)) continue;
      setTurnOpen((m) => new Map(m).set(lo, true));
      for (const p of pieces(t)) if ("run" in p && p.run.includes(i)) setOpened((o) => new Set(o).add(p.run[0]!));
    }
    linkStep(i + 1);
    setJump(`st-step-${i + 1}`);
  };
  const [landed, setLanded] = useState(false);
  if (linked && !landed && all.length >= linked) {
    setLanded(true);
    pick(linked - 1);
  }
  const openSpan = (sid: string) => {
    setSpansShown(true);
    setSpanOpen(sid);
    setJump(`ot-span-${sid}`);
  };
  const toggle = (k: number) =>
    setOpened((o) => {
      const n = new Set(o);
      if (n.has(k)) n.delete(k);
      else n.add(k);
      return n;
    });
  const download = () => {
    if (!a) return;
    const blob = new Blob([JSON.stringify(otlpExport(a.spans), null, 2)], { type: "application/json" });
    const url = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = url;
    link.download = `trace-${traceId}.otlp.json`;
    document.body.append(link);
    link.click();
    link.remove();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  };

  if (got?.error)
    return (
      <div className="studio tr">
        {embedded && <PanelBar {...embedded} />}
        <p className="tr-bad" role="alert">
          {errorText(got.error)}
        </p>
      </div>
    );
  if (!a)
    return (
      <div className="studio tr">
        {embedded && <PanelBar {...embedded} />}
        <p className="tr-muted">Reading the trace…</p>
      </div>
    );
  if (!spans.length)
    return (
      <div className="studio tr">
        {embedded && <PanelBar {...embedded} />}
        <p className="tr-muted">No span of this trace is yours to read, or it is gone.</p>
      </div>
    );

  const us = (ns: bigint) => Number(ns / 1000n);
  const start = sum.start;
  const end = sum.end;
  const sameDay =
    start != null && end != null && new Date(us(start) / 1000).toDateString() === new Date(us(end) / 1000).toDateString();
  const tokens = sum.inputTokens + sum.outputTokens;
  const service = sum.services[0] ?? "app";
  const errors = sum.errors.length;

  return (
    <article className="studio tr">
      {embedded ? (
        <PanelBar {...embedded} />
      ) : (
        <nav aria-label="Breadcrumb" className="tr-crumbs">
          <PageLink href="#/sessions" go={onTraces}>
            Traces
          </PageLink>
          <span aria-hidden="true">/</span>
          <span>OpenTelemetry · {service}</span>
          <span aria-hidden="true">/</span>
          <span aria-current="page">{cutAt(sum.title, 60)}</span>
        </nav>
      )}

      <header className="tr-head">
        <div className="tr-head-top">
          <h1 className="tr-title">{sum.title}</h1>
          <div className="tr-head-pills">
            {errors > 0 && (
              <span className="tr-pill tr-pill-bad tr-pill-big">
                {plural(errors, "error")}
              </span>
            )}
            <CopyId id={traceId} what="trace" />
          </div>
        </div>
        {sum.root && sum.root.name && sum.title !== sum.root.name && (
          <p className="tr-muted tr-small ot-root">
            Root span <span className="mono">{sum.root.name}</span>
          </p>
        )}
        <div className="tr-meta">
          <span title="service.name">{sum.services.join(", ")}</span>
          <span>OpenTelemetry</span>
          {sum.models.length > 0 && (
            <span title={sum.models.join(", ")}>
              {sum.models[0]}
              {sum.models.length > 1 ? ` + ${sum.models.length - 1} more` : ""}
            </span>
          )}
          {start != null && (
            <span>
              {stamp(us(start))}
              {end != null && end > start ? ` → ${stamp(us(end), sameDay)}` : ""}
            </span>
          )}
          {start != null && end != null && end > start && <span>{took(end - start)}</span>}
          {asked > 0 && <span>{plural(asked, "turn")}</span>}
          <span>
            {plural(sum.calls, "model call")}, {plural(sum.tools, "tool call")}
          </span>
          {tokens > 0 && (
            <span title={`${sum.inputTokens.toLocaleString()} in, ${sum.outputTokens.toLocaleString()} out`}>
              {count(tokens)} tokens
            </span>
          )}
          {sum.cost > 0 && <span title="As the spans reported it">{money(sum.cost)}</span>}
        </div>
      </header>

      <section className="tr-card" aria-labelledby="ot-went-h">
        <div className="tr-card-head">
          <h2 id="ot-went-h">How it went</h2>
          <span className="tr-muted tr-small">OpenTelemetry traces aren&rsquo;t graded</span>
        </div>
        {errors === 0 ? (
          <p className="tr-muted tr-small">No span failed.</p>
        ) : (
          <>
            <p className="tr-lead">
              {errors === 1 ? "1 span failed." : `${errors} spans failed.`}
            </p>
            <ul className="ot-failed">
              {sum.errors.map((s) => (
                <li key={s.id}>
                  <span className="tr-pill tr-pill-bad">error</span>
                  <div>
                    <button type="button" className="tr-link mono" onClick={() => openSpan(s.id)}>
                      {s.name || "(no name)"}
                    </button>
                    {s.error && s.error !== "error" && <div className="tr-why">{s.error}</div>}
                  </div>
                </li>
              ))}
            </ul>
          </>
        )}
      </section>

      <section className="tr-card" aria-labelledby="tr-conv-h">
        <div className="tr-card-head">
          <h2 id="tr-conv-h">Conversation{asked > 0 ? ` · ${plural(asked, "turn")}` : ""}</h2>
          {everyLo.length > 1 && (
            <button
              type="button"
              className="tr-link"
              onClick={() => setTurnOpen(new Map(everyLo.map((lo) => [lo, !allOpen])))}
            >
              {allOpen ? "Collapse all" : "Expand all"}
            </button>
          )}
        </div>
        {!all.length ? (
          <p className="tr-muted">
            Its spans carry no words: no model call or tool run in a dialect memstore reads (gen_ai, the AI SDK&rsquo;s
            ai.*, OpenInference). Its spans are below.
          </p>
        ) : (
          <>
            <TraceTimeline all={all} breaks={[]} linked={linked ?? undefined} onPick={pick} />
            <ol className="tr-turns">
              {ts.map((t, k) => {
                const lo = firstOf(t);
                const ask = t.ask != null ? all[t.ask]! : null;
                const replies = t.steps.filter((i) => all[i]!.kind === "assistant" && !all[i]!.tool).length;
                const errs = t.steps.filter((i) => all[i]!.kind === "error").length;
                const rest = t.steps.length - replies;
                const meta = [
                  rest > 0 && plural(rest, "step"),
                  (replies !== 1 || rest === 0) && plural(replies, "reply", "replies"),
                ].filter(Boolean) as string[];
                const open = isOpen(lo);
                return (
                  <li key={lo} className={`tr-turn ${open ? "tr-turn-open" : ""}`}>
                    <button
                      type="button"
                      className="tr-row"
                      aria-expanded={open}
                      onClick={() => setTurnOpen((m) => new Map(m).set(lo, !open))}
                    >
                      <span className="tr-row-n mono">{k + 1}</span>
                      <span className="tr-row-main">
                        <span className={`tr-row-name ${ask ? "" : "tr-muted"}`}>
                          {ask ? headline(ask.text, 72) : "Before the first message"}
                        </span>
                      </span>
                      <span className="tr-row-meta">
                        <span>
                          {meta.join(" · ")}
                          {errs > 0 && (
                            <span className="tr-row-err">
                              {meta.length ? " · " : ""}
                              {plural(errs, "error")}
                            </span>
                          )}
                        </span>
                        <span className="tr-chev" aria-hidden="true">
                          {open ? "▴" : "▾"}
                        </span>
                      </span>
                    </button>
                    {open && (
                      <div className="tr-turn-body">
                        {ask && (
                          <div className="tr-said">
                            <button
                              type="button"
                              className="tr-who"
                              id={`st-step-${t.ask! + 1}`}
                              onClick={() => linkStep(t.ask! + 1)}
                              title="Link to this message"
                            >
                              User
                            </button>
                            <div className="tr-ask">
                              <UrlText text={ask.text} />
                            </div>
                          </div>
                        )}
                        {pieces(t).map((p) =>
                          "reply" in p ? (
                            <div key={p.reply} id={`st-step-${p.reply + 1}`}>
                              <div className="tr-who tr-who-claude">{all[p.reply]!.label || "Assistant"}</div>
                              <Reply text={all[p.reply]!.text} />
                            </div>
                          ) : (
                            <Steps
                              key={p.run[0]}
                              idx={p.run}
                              all={all}
                              open={opened.has(p.run[0]!)}
                              onToggle={() => toggle(p.run[0]!)}
                              render={(i) => (
                                <StepView
                                  key={i}
                                  s={all[i]!}
                                  n={i + 1}
                                  linked={linked === i + 1}
                                  onLink={linkStep}
                                  sel={sel}
                                  at={us(all[i]!.at)}
                                />
                              )}
                            />
                          ),
                        )}
                      </div>
                    )}
                  </li>
                );
              })}
            </ol>
          </>
        )}
      </section>

      <section className="tr-card" ref={spansRef} aria-labelledby="ot-spans-h">
        <div className="ot-spans-bar">
          <button
            id="ot-spans-h"
            className="tr-fold"
            aria-expanded={spansShown}
            onClick={() => setSpansShown(!spansShown)}
          >
            <span>Spans ({spans.length.toLocaleString()})</span>
            <span aria-hidden="true">{spansShown ? "▴" : "▾"}</span>
          </button>
          <button type="button" className="ap-btn2 ot-download" onClick={download}>
            Download OTLP JSON
          </button>
        </div>
        {a.truncated && (
          <p className="tr-muted tr-small">
            This trace is longer than one answer holds: its later spans are left out here and in the download.
          </p>
        )}
        {spansShown && <SpanTree spans={spans} open={spanOpen} onOpen={setSpanOpen} />}
      </section>
    </article>
  );
}
