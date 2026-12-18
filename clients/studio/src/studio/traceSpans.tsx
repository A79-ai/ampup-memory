// The parts every kind of trace's page shares: the waterfall (one time axis that zooms, filters, the
// critical path, self time, same-name siblings folded into a group, rows drawn only while in view under a pinned
// header, failures marked beside the scrollbar) and the drawer a span opens in, with a body for each kind of span.
// Each kind's view (traceViews.tsx) lays these out with what is its own.
import "./trace-views.css";
import { Fragment, useEffect, useMemo, useRef, useState, useLayoutEffect } from "react";
import { useOption } from "../memory/hashOptions";
import { Markdown } from "../memory/markdown";
import { SPAN_KIND, attrsOf, cachedAnswer, costOf, first, modelOf, saidTokensOf, tokensOf, type KeyValue, type Span } from "./otelSteps";
import {
  brief,
  callMessages,
  peers,
  rowsOf,
  spent,
  took,
  toolChain,
  toolIO,
  type Node,
  type Shown,
  type TraceModel,
} from "./traceModel";
import { bySpan, recordsOn } from "./traceFeedback";
import { FeedbackList, FeedbackNote, FeedbackThumbs, type Feedback } from "./traceFeedbackUi";
import { AddToListForm, useCanAddToLists } from "./traceListsUi";
import { ScorePills, useScores } from "./traceMonitorsUi";
import { ReplayBody } from "./traceReplayUi";
import { scoresBySpan } from "./traceMonitors";
import { count, money } from "./traceStats";
import { inNode } from "./traceGraph";
import { searchTrace, shareOf, subAgent, useOf, type Use } from "./traceTools";

/** A row's height, and how many show before the rows scroll under the pinned header. */
const ROW = 28;
const ROWS = 16;
/** The waterfall's toolbar and axis, and a little room below it: what the rows share the window with. */
const CHROME = 130;

/** Rows the window has room for below the waterfall's own header: never fewer than [`ROWS`]. */
function useFit(): number {
  const fit = () => Math.max(ROWS, Math.floor((window.innerHeight - CHROME) / ROW));
  const [n, setN] = useState(fit);
  useEffect(() => {
    const on = () => setN(fit());
    window.addEventListener("resize", on);
    return () => window.removeEventListener("resize", on);
  }, []);
  return n;
}
/** Lines of a tool's output shown before the rest is left to download. */
const OUTPUT_LINES = 200;

const plural = (n: number, one: string, many = `${one}s`) => `${n.toLocaleString()} ${n === 1 ? one : many}`;

/** Which span is open, on which tab, and which rows the waterfall lists: a view's state, so its own parts (a judge's
 * table, an error count in the header) can open a span or narrow the rows. */
export interface SpanState {
  id: string | null;
  /** The page was opened by a link to a span: the waterfall shows wherever it sits. */
  linked: boolean;
  /** The node of the agent's graph the waterfall is narrowed to (traceGraph.ts's key); none, every span. */
  focus: string | null;
  setFocus: (key: string | null) => void;
  /** The trace is still under way: a span with no end is running, not lost. */
  running: boolean;
  tab: string | null;
  shown: Shown;
  pick: (id: string | null, tab?: string | null) => void;
  setShown: (s: Shown) => void;
}

/** The open span is in the page's link (`?span=<span id>`), so the link to a trace with a span open is a link to
 * that span: opened, the page shows the trace with that span's drawer open and its row in view. */
export function useSpanState(running = false): SpanState {
  const [span, setSpan] = useOption("span");
  const [tab, setTab] = useState<string | null>(null);
  const [shown, setShown] = useState<Shown>("all");
  const [linked] = useState(!!span);
  const [focus, setFocus] = useState<string | null>(null);
  return {
    id: span || null,
    linked,
    focus,
    setFocus,
    running,
    tab,
    shown,
    pick: (id, t = null) => {
      setSpan(id);
      setTab(t);
    },
    setShown,
  };
}

/** A row's name: a model call by which call it is, a tool by its name, a group by what it folds. */
export function nameOf(n: Node): { name: string; more?: string } {
  if (n.group) {
    const k = n.children.length.toLocaleString();
    if (n.role === "model") return { name: "Model", more: `${k} calls` };
    return { name: n.label, more: n.role === "tool" ? `${k} runs` : `${k} spans` };
  }
  if (n.role === "person") return { name: "Person", more: "question" };
  if (n.sub) return { name: n.label, more: "sub-agent" };
  if (n.role === "model") return { name: `Model call ${n.callNo ?? ""}`.trim(), more: n.label };
  return { name: n.label };
}

/** What became of a span, where its row says more than its name. */
function fateOf(n: Node, running: boolean): string {
  if (n.failed) return n.noEnd ? "no end" : n.errorType || "failed";
  if (n.noEnd) return running ? "running" : "no end";
  if (n.retryOf) return "recovered";
  if (n.failedBelow > 0) return plural(n.failedBelow, "error");
  return "";
}

const fullName = (n: Node) => {
  const { name, more } = nameOf(n);
  return more ? `${name} · ${more}` : name;
};

function save(name: string, text: string, type = "text/plain") {
  const url = URL.createObjectURL(new Blob([text], { type }));
  const link = document.createElement("a");
  link.href = url;
  link.download = name;
  document.body.append(link);
  link.click();
  link.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

// The waterfall.

export function Waterfall({
  m,
  st,
  rows,
  opened,
  shut,
  toggle,
  other = "Other",
  note,
  fb,
}: {
  m: TraceModel;
  st: SpanState;
  /** The trace's feedback: a span with some is marked on its row. */
  fb?: Feedback;
  rows: Node[];
  opened: Set<string>;
  shut: Set<string>;
  toggle: (n: Node) => void;
  /** What the spans that are neither a model call nor a tool run are called in the filter. */
  other?: string;
  note?: string;
}) {
  const whole = Number(m.t1 - m.t0) || 1;
  const fr = (t: bigint) => Number(t - m.t0) / whole;
  // The window of the trace's time the axis shows: the whole, until the axis is dragged across.
  const [win, setWin] = useState<[number, number]>([0, 1]);
  const [drag, setDrag] = useState<[number, number] | null>(null);
  const [critical, setCritical] = useState(true);
  const [selfTime, setSelfTime] = useState(false);
  const [top, setTop] = useState(0);
  const scroller = useRef<HTMLDivElement>(null);
  const zoomed = win[0] > 0 || win[1] < 1;
  const at = (f: number) => ((f - win[0]) / (win[1] - win[0])) * 100;

  const others = m.spans.length - m.calls.length - m.tools.length - m.top.filter((n) => !n.group).length;
  const filters: [Shown, string, number][] = [
    ["all", "All", m.spans.length],
    ["model", "Model", m.calls.length],
    ["tool", "Tool", m.tools.length],
    ["other", other, Math.max(others, 0)],
    ["errors", "Errors", m.failed.length],
  ];

  // The open span stays in view as j, k and Next error move it.
  const openAt = rows.findIndex((n) => n.id === st.id);
  useEffect(() => {
    const el = scroller.current;
    if (!el || openAt < 0) return;
    const y = openAt * ROW;
    if (y < el.scrollTop) el.scrollTop = y;
    else if (y + ROW > el.scrollTop + el.clientHeight) el.scrollTop = y + ROW - el.clientHeight;
  }, [openAt, st.id]);

  // As many rows as the window holds: the waterfall fills it once scrolled to, its header pinned above them.
  const fits = useFit();
  const tall = Math.min(rows.length, fits) * ROW;
  const from = Math.max(0, Math.floor(top / ROW) - 4);
  const to = Math.min(rows.length, Math.ceil((top + tall) / ROW) + 4);
  const scrolls = rows.length > fits;

  const fed = useMemo(() => bySpan(fb?.records ?? []), [fb?.records]);
  // What the scoring rules found on each span as it was stored: marked apart from people's feedback.
  const allScores = useScores();
  const scored = useMemo(() => scoresBySpan(allScores), [allScores]);
  // What each row used and cost: columns of their own, where the trace says any.
  const use = useMemo(() => useOf(m), [m]);
  const spends = use.total.input + use.total.output > 0 || use.total.cost > 0;
  const caches = use.total.cacheRead + use.total.cacheWrite > 0;
  // The search inside the trace: the spans it matches, marked on their rows, stepped through in reading order.
  const [query, setQuery] = useState("");
  const hits = useMemo(() => searchTrace(m, query), [m, query]);
  const hit = useMemo(() => new Map(hits.map((h) => [h.id, h.where])), [hits]);
  const hitAt = hits.findIndex((h) => h.id === st.id);
  const step = (by: 1 | -1) => {
    if (!hits.length) return;
    const to = hits[hitAt < 0 ? (by > 0 ? 0 : hits.length - 1) : (hitAt + by + hits.length) % hits.length]!;
    st.pick(to.id);
  };
  const tokensSaid = (u: Use | undefined) => (u && u.input + u.output > 0 ? `${count(u.input)} / ${count(u.output)}` : "");
  const cachedSaid = (u: Use | undefined) => (u && u.cacheRead + u.cacheWrite > 0 ? count(u.cacheRead) : "");
  const costSaid = (u: Use | undefined) => {
    const share = shareOf(u, use.total);
    return u && u.cost > 0 ? `${money(u.cost)}${share != null ? ` · ${Math.round(share * 100)}%` : ""}` : "";
  };
  const useTitle = (n: Node, u: Use | undefined) =>
    !u || !u.calls
      ? undefined
      : [
          n.children.length ? `Its ${plural(u.calls, "model call")} added up` : "",
          `${u.input.toLocaleString()} tokens in, ${u.output.toLocaleString()} out`,
          u.cacheRead ? `${u.cacheRead.toLocaleString()} of its input read from a cache` : "",
          u.cacheWrite ? `${u.cacheWrite.toLocaleString()} written to a cache` : "",
          u.cost > 0 ? `${money(u.cost)} as its spans reported` : "",
        ]
          .filter(Boolean)
          .join(" · ");
  const errors = useMemo(() => [...m.failed].sort((a, b) => (a.start < b.start ? -1 : 1)), [m]);
  const errorAt = errors.findIndex((n) => n.id === st.id);
  const nextError = () => {
    const n = errors[(errorAt + 1) % errors.length];
    if (n) st.pick(n.id, "output");
  };

  const strip = useRef<HTMLSpanElement>(null);
  const where = (e: React.PointerEvent) => {
    const r = strip.current!.getBoundingClientRect();
    return Math.min(1, Math.max(0, (e.clientX - r.left) / (r.width || 1)));
  };
  const box = drag ? [Math.min(...drag), Math.max(...drag)] : zoomed ? win : null;
  const ticks = [0, 0.25, 0.5, 0.75, 1].map((f) => took(BigInt(Math.round((win[0] + f * (win[1] - win[0])) * whole))));

  const bar = (n: Node) => {
    if (n.role === "person") return <span className="tv-mark tv-mark-person" style={{ left: `${Math.max(0, Math.min(100, at(0)))}%` }} />;
    const a = at(fr(n.start));
    const b = at(fr(n.end));
    // Outside the window: a marker at the edge it lies past.
    if (b < 0) return <span className="tv-edge tv-edge-l" aria-label="Earlier than the window" />;
    if (a > 100) return <span className="tv-edge tv-edge-r" aria-label="Later than the window" />;
    const left = Math.max(0, a);
    const width = Math.max(0.35, Math.min(100, b) - left);
    const wait = n.wait && n.end > n.start ? Math.min(100, (100 * Number(n.wait)) / Number(n.end - n.start)) : 0;
    const cls = [
      "tv-bar",
      `tv-bar-${n.group ? "group" : !n.parent ? "root" : n.role}`,
      n.failed && "tv-bar-err",
      n.noEnd && "tv-bar-open",
      n.retryOf && !n.failed && "tv-bar-ok",
      critical && !n.critical && !n.failed && "tv-bar-off",
    ]
      .filter(Boolean)
      .join(" ");
    // A retry's wait since the failure it runs again: a dashed line between the two.
    const since = n.retryOf ? at(fr(n.retryOf.end)) : null;
    return (
      <>
        {since != null && left > since && (
          <span className="tv-gap" style={{ left: `${Math.max(0, since)}%`, width: `${left - Math.max(0, since)}%` }} />
        )}
        <span className={cls} style={{ left: `${Math.min(left, 99.65)}%`, width: `${Math.min(width, 100 - Math.min(left, 99.65))}%` }}>
          {wait > 0 && <span className="tv-wait" style={{ width: `${wait}%` }} />}
        </span>
      </>
    );
  };

  return (
    <div className={`tv-wf${spends ? " tv-wf-use" : ""}${spends && caches ? " tv-wf-cached" : ""}`}>
      <div className="tv-wf-head">
        <div className="tv-find" role="search">
          <input
            type="search"
            className="tv-find-box"
            placeholder="Search this trace: names, attributes, input and output"
            aria-label="Search this trace"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                e.preventDefault();
                step(e.shiftKey ? -1 : 1);
              } else if (e.key === "Escape" && query) {
                e.stopPropagation();
                setQuery("");
              }
            }}
          />
          {query.trim() && (
            <>
              <span className="tv-find-n" aria-live="polite" data-hits={hits.length}>
                {!hits.length ? "No match" : hitAt >= 0 ? `${hitAt + 1} of ${hits.length.toLocaleString()}` : plural(hits.length, "match", "matches")}
              </span>
              <button type="button" className="tv-f" disabled={!hits.length} onClick={() => step(-1)} title="Previous match (Shift+Enter)" aria-label="Previous match">
                ↑
              </button>
              <button type="button" className="tv-f" disabled={!hits.length} onClick={() => step(1)} title="Next match (Enter)" aria-label="Next match">
                ↓
              </button>
            </>
          )}
          {errors.length > 0 && (
            <button type="button" className="tv-f tv-f-err" onClick={nextError} title="Go to the next span that failed">
              Next error ↓ {errorAt >= 0 ? `${errorAt + 1} of ${errors.length}` : `· ${errors.length}`}
            </button>
          )}
          <SpanMenu
            changed={st.shown !== "all" || !critical || selfTime}
            label={filters.find(([id]) => id === st.shown)?.[1] ?? "All"}
          >
            <div className="tv-view-h">Show</div>
            <div role="radiogroup" aria-label="Which spans">
              {filters
                .filter(([id, , n]) => id === "all" || id === "errors" || n > 0)
                .map(([id, label, n]) => (
                  <button
                    key={id}
                    type="button"
                    role="radio"
                    aria-checked={st.shown === id}
                    className={`tv-view-i${id === "errors" && n > 0 ? " tv-f-err" : ""}`}
                    onClick={() => st.setShown(id)}
                  >
                    <span className="tv-view-mark" aria-hidden="true" />
                    {label}
                    <span className="tv-view-n">{n.toLocaleString()}</span>
                  </button>
                ))}
            </div>
            <div className="tv-view-h">Options</div>
            <button type="button" role="switch" aria-checked={critical} className="tv-view-i" onClick={() => setCritical(!critical)}>
              <span className="tv-view-check" aria-hidden="true" />
              Critical path
              <span className="tv-view-n">the spans the trace waited on</span>
            </button>
            <button type="button" role="switch" aria-checked={selfTime} className="tv-view-i" onClick={() => setSelfTime(!selfTime)}>
              <span className="tv-view-check" aria-hidden="true" />
              Self time
              <span className="tv-view-n">less the time in its children</span>
            </button>
              <div className="tv-legend" aria-hidden="true">
                {m.calls.some((n) => n.wait) && (
                  <span>
                    <i className="tv-key tv-key-wait" /> waiting for first token
                  </span>
                )}
                {m.calls.length > 0 && (
                  <span>
                    <i className="tv-key tv-key-model" /> model
                  </span>
                )}
                {m.tools.length > 0 && (
                  <span>
                    <i className="tv-key tv-key-tool" /> tool
                  </span>
                )}
                {note && <span>{note}</span>}
              </div>
          </SpanMenu>
        </div>
        {st.focus && (
          <div className="tv-focus" data-focus={st.focus}>
            Only {st.focus.replace(/^(model|tool):/, "")}: {plural(rows.length, "span")}
            <button type="button" className="tv-lk" onClick={() => st.setFocus(null)}>
              Show every span
            </button>
          </div>
        )}
        <div className="tv-row tv-axis" aria-hidden="true">
          <span>Span{zoomed ? " · zoomed" : ""}</span>
          {/* The time axis zooms: drag across it to see that window, click it to see the whole trace again. */}
          <span
            className="tv-ticks"
            ref={strip}
            title="Drag across the time to zoom to it; click to see the whole trace again"
            onPointerDown={(e) => {
              (e.target as Element).setPointerCapture?.(e.pointerId);
              const x = where(e);
              setDrag([x, x]);
            }}
            onPointerMove={(e) => drag && setDrag([drag[0], where(e)])}
            onPointerUp={() => {
              if (!drag) return;
              const [a, b] = [Math.min(...drag), Math.max(...drag)];
              setWin(b - a < 0.01 ? [0, 1] : [a, b]);
              setDrag(null);
            }}
          >
            {ticks.map((t, i) => (
              <span key={i}>{t}</span>
            ))}
            {drag && box && <span className="tv-window" style={{ left: `${box[0]! * 100}%`, width: `${(box[1]! - box[0]!) * 100}%` }} />}
          </span>
          {spends && (
            <span className="tv-use tv-use-tok" title="Tokens in and out: a model call's own, or a row's calls added up">
              Tokens in / out
            </span>
          )}
          {spends && caches && (
            <span className="tv-use tv-use-cache" title="Input tokens read from a cache, as the span reports them: a figure of its own beside the input tokens">
              Cached
            </span>
          )}
          {spends && (
            <span className="tv-use tv-use-cost" title="Reported cost, and its share of the trace's">
              Cost · share
            </span>
          )}
          <span className="tv-time">{selfTime ? "Self" : "Time"}</span>
        </div>
      </div>
      <div className="tv-rows-wrap">
        <div className="tv-rows" ref={scroller} style={{ height: tall }} onScroll={(e) => setTop(e.currentTarget.scrollTop)}>
          <div style={{ height: rows.length * ROW, position: "relative" }}>
            {rows.slice(from, to).map((n, k) => {
              const i = from + k;
              const kids = n.children.length > 0;
              const isOpen = n.group || n.sub ? opened.has(n.id) : !shut.has(n.id);
              const u = use.by.get(n.id);
              const found = hit.get(n.id);
              const fate = fateOf(n, st.running);
              const bad = n.failed || (n.noEnd && n.role !== "person" && !st.running);
              const { name, more } = nameOf(n);
              const flat = (st.shown !== "all" && st.shown !== "errors") || !!st.focus;
              const choose = () => (n.group ? toggle(n) : st.pick(st.id === n.id ? null : n.id));
              return (
                <div
                  key={n.id}
                  className={`tv-row${st.id === n.id ? " on" : ""}${n.failed ? " tv-row-err" : ""}${found ? " tv-row-hit" : ""}`}
                  data-hit={found?.join(" ")}
                  data-sub={n.sub || undefined}
                  style={{ top: i * ROW }}
                  id={`tv-row-${n.id}`}
                >
                  <span className="tv-name" style={{ paddingLeft: flat ? 0 : n.depth * 14 }}>
                    {kids && !flat ? (
                      <button type="button" className="tv-tw" aria-expanded={isOpen} aria-label={isOpen ? "Fold" : "Unfold"} onClick={() => toggle(n)}>
                        <svg viewBox="0 0 12 12" width="12" height="12" aria-hidden="true">
                          <path d="M4.5 2.5 8 6l-3.5 3.5" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round" />
                        </svg>
                      </button>
                    ) : (
                      <span className="tv-tw" aria-hidden="true" />
                    )}
                    <button
                      type="button"
                      className={`tv-pick${bad ? " tv-bad" : n.failedBelow > 0 ? " tv-below" : ""}${n.group ? " tv-group" : ""}`}
                      title={fullName(n)}
                      aria-current={st.id === n.id || undefined}
                      onClick={choose}
                    >
                      {n.failed ? "✕ " : n.failedBelow > 0 ? "● " : ""}
                      {fed.has(n.id) && (
                        <span
                          className={`tf-mark${fed.get(n.id)!.wrong ? " tf-mark-bad" : ""}`}
                          title={fed.get(n.id)!.wrong ? "Marked wrong: open it to read the feedback" : "Has feedback: open it to read it"}
                        >
                          ⚑{" "}
                        </span>
                      )}
                      {scored.has(n.id) && (
                        <span
                          className="tm-mark"
                          data-auto-score={scored.get(n.id)!.map((x) => x.rule).join(",")}
                          title={`Auto-score: ${scored.get(n.id)!.map((x) => x.rule).join(", ")} (source auto, found by a rule as the span was stored)`}
                        >
                          ◆{" "}
                        </span>
                      )}
                      {name}
                      {more && <span className="tv-more"> · {more}</span>}
                      {fate && <span className={n.retryOf && !n.failed ? "tv-ok" : "tv-fate"}> · {fate}</span>}
                    </button>
                    {n.role === "model" && n.span && !n.group && (
                      <button
                        type="button"
                        className="tv-rp"
                        title="Replay this model call: edit its messages, model and parameters, and ask it again"
                        aria-label={`Replay ${fullName(n)}`}
                        data-replay-row={n.id}
                        onClick={() => st.pick(n.id, "replay")}
                      >
                        ↻
                      </button>
                    )}
                  </span>
                  <span className="tv-lane" onClick={choose}>
                    <i className="tv-tick" style={{ left: "25%" }} />
                    <i className="tv-tick" style={{ left: "50%" }} />
                    <i className="tv-tick" style={{ left: "75%" }} />
                    {bar(n)}
                  </span>
                  {spends && (
                    <span className="tv-use tv-use-tok" title={useTitle(n, u)}>
                      {tokensSaid(u)}
                    </span>
                  )}
                  {spends && caches && (
                    <span className="tv-use tv-use-cache" title={useTitle(n, u)}>
                      {cachedSaid(u)}
                    </span>
                  )}
                  {spends && (
                    <span className="tv-use tv-use-cost" title={useTitle(n, u)}>
                      {costSaid(u)}
                    </span>
                  )}
                  <span className={`tv-time${n.noEnd && !st.running ? " tv-bad" : ""}`}>
                    {n.role === "person" ? "" : n.noEnd ? (st.running ? "running" : "no end") : took(selfTime ? n.self : n.end - n.start)}
                  </span>
                </div>
              );
            })}
          </div>
        </div>
        {scrolls && (
          <div className="tv-gutter" aria-hidden="true">
            {rows.map((n, i) =>
              n.failed || n.id === st.id || hit.has(n.id) ? (
                <i key={n.id} className={n.id === st.id ? "tv-g-on" : n.failed ? "tv-g-err" : "tv-g-hit"} style={{ top: `${((i + 0.5) / rows.length) * 100}%` }} />
              ) : null,
            )}
          </div>
        )}
      </div>
      {!rows.length && <p className="tr-muted tr-small tv-none">No span of this kind.</p>}
      {scrolls && (
        <div className="tv-foot">
          Showing rows {(Math.floor(top / ROW) + 1).toLocaleString()}–
          {Math.min(rows.length, Math.floor(top / ROW) + fits).toLocaleString()} of {rows.length.toLocaleString()}
        </div>
      )}
    </div>
  );
}

// The drawer.

const shownValue = (v: unknown) => (typeof v === "string" ? v : JSON.stringify(v));

function Attrs({ kvs, none = "None." }: { kvs: KeyValue[] | undefined; none?: string }) {
  const a = attrsOf(kvs);
  const keys = Object.keys(a);
  if (!keys.length) return none ? <p className="tr-muted tr-small">{none}</p> : null;
  return (
    <dl className="st-kv st-small ot-kv">
      {keys.map((k) => (
        <div key={k} className="ot-kv-row">
          <dt className="mono">{k}</dt>
          <dd className="mono">{shownValue(a[k])}</dd>
        </div>
      ))}
    </dl>
  );
}

/** A span as it arrived: its ids, times and status, its attributes and events, and the resource and scope it came
 * with. Every kind of span's last tab, and the first for one no body was made for. */
function SpanAttributes({ s, t0 }: { s: Span; t0: bigint }) {
  const sp = s.row.span;
  const scope = s.row.scope;
  return (
    <div className="ot-span-detail tv-attrs">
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
        <dd>{s.status === 2 ? `error${s.error && s.error !== "error" ? `: ${s.error}` : ""}` : s.status === 1 ? "ok" : "unset"}</dd>
        <dt>Starts</dt>
        <dd>
          +{took(s.start - t0)}
          {s.end > s.start ? ` · ${took(s.end - s.start)}` : " · no end"}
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
                {e.timeUnixNano != null && <span className="tr-muted tr-small"> · +{took(BigInt(e.timeUnixNano) - t0)}</span>}
                <Attrs kvs={e.attributes} none="" />
              </li>
            ))}
          </ul>
        </>
      )}
      <h3>Resource</h3>
      <Attrs kvs={s.row.resource?.resource?.attributes} />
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

/** Text shut behind one line until asked for: a system prompt, the messages sent before. */
function Fold({ line, children, open = false }: { line: string; children: React.ReactNode; open?: boolean }) {
  const [on, setOn] = useState(open);
  return (
    <div className="tv-fold">
      <button type="button" className="tv-fold-bar" aria-expanded={on} onClick={() => setOn(!on)}>
        <span>{line}</span>
        <span aria-hidden="true">{on ? "Hide ▴" : "Show ▾"}</span>
      </button>
      {on && <div className="tv-fold-body">{children}</div>}
    </div>
  );
}

/** Whether a text reads as Markdown: a heading, a list, a fence, a table row, bold or a link. */
export const looksMarkdown = (t: string) =>
  /^(#{1,6} |\s*[-*+] |\s*\d+[.)] |```|\|.*\|\s*$|>\s)/m.test(t) || /\*\*[^*\n]+\*\*|\[[^\]\n]+\]\(https?:\/\//.test(t);

/** The Markdown in a text as a reader would write it: a file read with its lines numbered (`12\t…` or `12→…`, as
 * coding agents' Read tools return it) loses the numbers, and a front matter block (`---` … `---`) reads as YAML. */
export function markdownOf(text: string): string {
  const lines = text.split("\n");
  const filled = lines.filter((l) => l.trim());
  let out = lines;
  if (filled.length >= 2 && filled.filter((l) => /^\s*\d+(\t|→)/.test(l)).length >= filled.length * 0.8)
    out = lines.map((l) => l.replace(/^\s*\d+(\t|→)/, ""));
  const body = out.join("\n");
  const front = /^---\n([\s\S]*?)\n---(\n|$)/.exec(body);
  return front ? "```yaml\n" + front[1] + "\n```\n" + body.slice(front[0].length) : body;
}

/** A message's or a model's text: drawn as Markdown where it reads as Markdown (the text is data: elements, never
 * HTML), with Raw to see it as it was sent; as written otherwise. */
export function MdText({ text, className = "" }: { text: string; className?: string }) {
  const [raw, setRaw] = useState(false);
  const md = markdownOf(text);
  if (!looksMarkdown(md)) return <div className={`tv-text ${className}`}>{text}</div>;
  return (
    <div className={`tv-mdbox ${className}`}>
      <button type="button" className="tv-md-raw" aria-pressed={raw} onClick={() => setRaw(!raw)} title={raw ? "Show it as Markdown" : "Show the text as it was sent"}>
        {raw ? "Markdown" : "Raw"}
      </button>
      {raw ? <div className="tv-text">{text}</div> : <div className="tv-md"><Markdown text={md} /></div>}
    </div>
  );
}

function Said({ who, text, kind = "" }: { who: string; text: string; kind?: string }) {
  return (
    <div className={`tv-said ${kind}`}>
      <div className="tv-lb">{who}</div>
      <MdText text={text} />
    </div>
  );
}

function Go({ n, st, children }: { n: Node | undefined; st: SpanState; children?: React.ReactNode }) {
  if (!n) return <span className="tr-muted">none</span>;
  return (
    <button type="button" className="tv-lk" onClick={() => st.pick(n.id)}>
      {children ?? fullName(n)} →
    </button>
  );
}

/** A tool's or a call's text in a box, its first lines where it is long, with the rest to download. */
function Block({ text, name, bad = false }: { text: string; name: string; bad?: boolean }) {
  const lines = text.split("\n");
  const cut = lines.length > OUTPUT_LINES;
  const [copied, setCopied] = useState(false);
  let pretty = text;
  try {
    if (/^\s*[[{]/.test(text)) pretty = JSON.stringify(JSON.parse(text), null, 2);
  } catch {
    // Not JSON: as it was sent.
  }
  const shown = cut ? lines.slice(0, OUTPUT_LINES).join("\n") : pretty;
  const md = !bad && pretty === text && looksMarkdown(markdownOf(text));
  return (
    <div>
      {md ? <MdText text={shown} className="tv-md-block" /> : <pre className={`tv-pre mono${bad ? " tv-bad" : ""}`}>{shown}</pre>}
      <div className="tv-acts">
        <button
          type="button"
          className="tv-lk"
          onClick={() => {
            void navigator.clipboard?.writeText(text);
            setCopied(true);
            setTimeout(() => setCopied(false), 1200);
          }}
        >
          {copied ? "Copied" : "Copy"}
        </button>
        {cut && (
          <>
            <span className="tr-muted tr-small">
              The first {OUTPUT_LINES} of {lines.length.toLocaleString()} lines.
            </span>
            <button type="button" className="tv-lk" onClick={() => save(name, text)}>
              Download
            </button>
          </>
        )}
      </div>
    </div>
  );
}

const bytes = (t: string) => {
  const n = new TextEncoder().encode(t).length;
  return n < 1024 ? `${n} bytes` : `${count(n)}B`;
};

/** The tools a model call was offered, by name, in each dialect that says them. */
function toolsOffered(s: Span): string[] {
  const names: string[] = [];
  const add = (v: unknown) => {
    let x = v;
    if (typeof x === "string") {
      try {
        x = JSON.parse(x);
      } catch {
        return;
      }
    }
    if (Array.isArray(x)) return x.forEach(add);
    if (!x || typeof x !== "object") return;
    const o = x as Record<string, unknown>;
    const f = (o.function ?? o) as Record<string, unknown>;
    if (typeof f.name === "string") names.push(f.name);
  };
  for (const [k, v] of Object.entries(s.attrs))
    if (k === "gen_ai.tool.definitions" || k === "ai.prompt.tools" || /^llm\.tools\.\d+\.tool\.json_schema$/.test(k)) add(v);
  return names;
}

const parametersOf = (s: Span) =>
  Object.entries(s.attrs).filter(
    ([k]) => (k.startsWith("gen_ai.request.") && k !== "gen_ai.request.model") || k.startsWith("ai.settings.") || k === "llm.invocation_parameters",
  );

const stopOf = (s: Span): string | undefined => {
  const v = s.attrs["gen_ai.response.finish_reasons"] ?? s.attrs["ai.response.finishReason"] ?? s.attrs["llm.finish_reason"];
  if (Array.isArray(v)) return v.map(String).join(", ") || undefined;
  return typeof v === "string" && v ? v : undefined;
};

function Shares({ parts }: { parts: [string, number, string][] }) {
  const sum = parts.reduce((a, [, n]) => a + n, 0) || 1;
  return (
    <span className="tv-shares" aria-hidden="true">
      {parts.map(([k, n, cls]) => (
        <i key={k} className={cls} style={{ width: `${(100 * n) / sum}%` }} />
      ))}
    </span>
  );
}

function ModelBody({ m, n, st, tab }: { m: TraceModel; n: Node; st: SpanState; tab: string }) {
  const s = n.span!;
  const msg = useMemo(() => callMessages(m, n), [m, n]);
  if (tab === "tools")
    return (
      <ul className="tv-list mono">
        {toolsOffered(s).map((t, i) => (
          <li key={i}>{t}</li>
        ))}
      </ul>
    );
  if (tab === "parameters")
    return (
      <dl className="st-kv st-small ot-kv">
        {parametersOf(s).map(([k, v]) => (
          <div key={k} className="ot-kv-row">
            <dt className="mono">{k}</dt>
            <dd className="mono">{shownValue(v)}</dd>
          </div>
        ))}
      </dl>
    );
  const whole = n.end - n.start;
  const timing = (
    <div>
      <div className="tv-lb">Time</div>
      {n.wait && whole > n.wait ? (
        <>
          <Shares parts={[["wait", Number(n.wait), "tv-key-wait"], ["write", Number(whole - n.wait), "tv-key-model"]]} />
          <div className="tr-muted tr-small">
            {took(n.wait)} waiting for the first token · {took(whole - n.wait)} writing
          </div>
        </>
      ) : (
        <div className="tr-muted tr-small">
          {n.noEnd ? "It never ended." : `${took(whole)}. The span doesn't say when its first token came.`}
        </div>
      )}
    </div>
  );
  if (tab === "timing") return timing;
  // The tool runs this call asked for: those that started after it ended and before the next call did.
  const own = peers(m, n);
  const next = own.calls.find((c) => c.start >= n.end && c !== n);
  const asked = n.noEnd ? [] : own.tools.filter((t) => t.start >= n.end && (!next || t.start < next.start));
  const since =
    msg.systemSince < (n.callNo ?? 1) ? `unchanged since call ${msg.systemSince}` : m.calls.length > 1 ? "first sent in this call" : "";
  return (
    <>
      {n.failed && (
        <div className="tv-errbox">
          <div className="tv-lb tv-bad">Error{n.errorType ? ` · ${n.errorType}` : ""}</div>
          <div className="mono">{s.error && s.error !== "error" ? s.error : "The call failed."}</div>
        </div>
      )}
      {msg.system && (
        <Fold line={[`System prompt · ${msg.system.length.toLocaleString()} characters`, since].filter(Boolean).join(" · ")}>
          <MdText text={msg.system} />
        </Fold>
      )}
      {msg.earlier.length > 0 && (
        <Fold line={`Earlier in the turn · ${plural(msg.earlier.length, "message")}`}>
          {msg.earlier.map(([w, t], i) => (
            <Said key={i} who={w} text={t} />
          ))}
        </Fold>
      )}
      {msg.fresh.length > 0 && <div className="tv-lb">New in this call</div>}
      {msg.fresh.map(([w, t], i) => (
        <Said key={i} who={w} text={t} kind="tv-said-new" />
      ))}
      {!msg.system && !msg.earlier.length && !msg.fresh.length && (
        <p className="tr-muted tr-small">The span carries no messages sent to the model.</p>
      )}
      {msg.reply.map(([w, t], i) => (
        <Said key={`r${i}`} who={w === "Assistant" ? "Reply" : w} text={t} kind="tv-said-reply" />
      ))}
      {asked.map((t) => (
        <button key={t.id} type="button" className="tv-asked" onClick={() => st.pick(t.id)}>
          <span className="tv-ic tv-ic-tool">T</span>
          <span className="mono">{first(`${t.label}${toolIO(t.span!).input ? ` · ${toolIO(t.span!).input}` : ""}`, 80)}</span>
          <span className="tv-lk">open →</span>
        </button>
      ))}
      {timing}
    </>
  );
}

function ToolBody({ m, n, st, tab }: { m: TraceModel; n: Node; st: SpanState; tab: string }) {
  const s = n.span!;
  const io = toolIO(s);
  const chain = toolChain(m, n);
  const input = (
    <div>
      <div className="tv-lb">Input</div>
      {io.input ? <Block text={io.input} name={`${n.label}-input.txt`} /> : <p className="tv-unsent">not sent</p>}
    </div>
  );
  if (tab === "input") return input;
  return (
    <>
      {n.failed && (
        <div className="tv-errbox">
          <div className="tv-lb tv-bad">Error{n.errorType ? ` · ${n.errorType}` : ""}</div>
          <div className="mono">{s.error && s.error !== "error" ? s.error : "The tool failed."}</div>
          {n.recovered && <div className="tr-small tv-ok">A later step went through: recovered.</div>}
        </div>
      )}
      {n.noEnd && (
        <div className="tv-errbox">
          <div className="tv-lb tv-bad">No end</div>
          <div>The span never ended: a timeout or a crash sent no end time.</div>
        </div>
      )}
      {input}
      <div>
        <div className="tv-lb">Output{io.output ? ` · ${bytes(io.output)}${io.output.split("\n").length <= OUTPUT_LINES ? ", shown whole" : ""}` : ""}</div>
        {io.output ? <Block text={io.output} name={`${n.label}-output.txt`} bad={n.failed} /> : <p className="tv-unsent">not sent</p>}
      </div>
      <div>
        <div className="tv-lb">Chain</div>
        <div className="tv-chain">
          <span>
            Asked for by <Go n={chain.asked} st={st} />
          </span>
          <span>
            Result read by <Go n={chain.read} st={st} />
          </span>
          {n.retryOf && (
            <span>
              Runs again <Go n={n.retryOf} st={st} />
            </span>
          )}
        </div>
      </div>
    </>
  );
}

/** A span with spans under it (the root, an agent's run): what was asked and answered, and where its time and
 * money went, before any detail. */
function WorkBody({ m, n, st, tab }: { m: TraceModel; n: Node; st: SpanState; tab: string }) {
  const answer = [...m.steps].reverse().find((x) => x.kind === "assistant" && !x.tool)?.text ?? "";
  if (tab === "answer") return answer ? <MdText text={answer} /> : <p className="tr-muted tr-small">No reply in its spans.</p>;
  const sp = spent(m);
  const total = sp.model + sp.tool;
  const errors = m.failed.length;
  return (
    <>
      {m.asked && (
        <div>
          <div className="tv-lb">Asked</div>
          <MdText text={brief(m.asked, 400)} />
        </div>
      )}
      {answer && (
        <div>
          <div className="tv-lb">Answered</div>
          <div className="tv-answer">
            {brief(answer, 320)}{" "}
            {brief(answer, 320) !== answer && (
              <button type="button" className="tv-lk" onClick={() => st.pick(n.id, "answer")}>
                Read all →
              </button>
            )}
          </div>
        </div>
      )}
      {total > 0 && (
        <div>
          <div className="tv-lb">Where the time went</div>
          <Shares parts={[["model", sp.model, "tv-key-model"], ["tool", sp.tool, "tv-key-tool"]]} />
          <div className="tr-muted tr-small">
            Model {Math.round((100 * sp.model) / total)}% · tools {Math.round((100 * sp.tool) / total)}%
            {sp.slowest ? ` · ${sp.slowest.label} was the slowest tool, at ${took(sp.slowest.end - sp.slowest.start)}` : ""}
          </div>
        </div>
      )}
      {sp.costly.length > 0 && (
        <div>
          <div className="tv-lb">Where the money went</div>
          <div className="tv-chain">
            {sp.costly.slice(0, 2).map((x) => (
              <span key={x.node.id}>
                <Go n={x.node} st={st}>
                  {fullName(x.node)}
                </Go>{" "}
                · {money(x.cost)}
              </span>
            ))}
            {sp.costly.length > 2 && (
              <span className="tr-muted">
                {plural(sp.costly.length - 2, "more call")} · {money(sp.costly.slice(2).reduce((a, x) => a + x.cost, 0))}
              </span>
            )}
          </div>
        </div>
      )}
      <div>
        <div className="tv-lb">Steps</div>
        <div>
          {plural(m.calls.length, "model call")} · {plural(m.tools.length, "tool call")}
          {errors > 0 && ` · ${plural(errors, "error")}${m.rootFailed ? "" : ", recovered"}`}
        </div>
      </div>
    </>
  );
}

/** A sub-agent's run: what it was asked and what it answered, then what its own spans add up to. */
function SubBody({ m, n, st, tab }: { m: TraceModel; n: Node; st: SpanState; tab: string }) {
  const sub = useMemo(() => subAgent(m, n), [m, n]);
  if (tab === "answer") return sub.answer ? <MdText text={sub.answer} /> : <p className="tr-muted tr-small">No answer in its spans.</p>;
  const u = sub.use;
  return (
    <>
      <div>
        <div className="tv-lb">Asked</div>
        {sub.question ? <MdText text={brief(sub.question, 600)} /> : <p className="tv-unsent">not sent</p>}
      </div>
      <div>
        <div className="tv-lb">Answered</div>
        {sub.answer ? (
          <div className="tv-answer">
            {brief(sub.answer, 320)}{" "}
            {brief(sub.answer, 320) !== sub.answer && (
              <button type="button" className="tv-lk" onClick={() => st.pick(n.id, "answer")}>
                Read all →
              </button>
            )}
          </div>
        ) : (
          <p className="tv-unsent">{n.noEnd ? "It never ended." : "not sent"}</p>
        )}
      </div>
      <div>
        <div className="tv-lb">Its own totals</div>
        <div data-sub-totals>
          {plural(sub.calls.length, "model call")} · {plural(sub.tools.length, "tool call")}
          {u.input + u.output > 0 && ` · ${count(u.input)} in, ${count(u.output)} out`}
          {u.cacheRead > 0 && ` · ${count(u.cacheRead)} cached`}
          {u.cost > 0 && ` · ${money(u.cost)}`}
          {sub.failed.length > 0 && ` · ${plural(sub.failed.length, "error")}`}
        </div>
      </div>
      {sub.calls.length > 0 && (
        <div>
          <div className="tv-lb">Its calls</div>
          <div className="tv-chain">
            {sub.calls.slice(0, 6).map((c) => (
              <span key={c.id}>
                <Go n={c} st={st} />
              </span>
            ))}
            {sub.calls.length > 6 && <span className="tr-muted">{plural(sub.calls.length - 6, "more call")}</span>}
          </div>
        </div>
      )}
    </>
  );
}

function PersonBody({ m, st }: { m: TraceModel; st: SpanState }) {
  const last = [...m.calls].reverse().find((c) => !c.noEnd);
  return (
    <>
      <div className="tv-question">{m.asked}</div>
      <div>
        <div className="tv-lb">Answered</div>
        <div>
          In {took(m.t1 - m.t0)} by <Go n={last} st={st} />
        </div>
      </div>
    </>
  );
}

const ICON: Record<string, string> = { model: "M", tool: "T", agent: "A", person: "P", other: "S" };

/** Less used actions behind ⋯ (a span drawer's, a trace header's): a small menu that closes on a pick, a click outside or Esc. `null` draws a
 * rule between items. */
export function ActionMenu({ items }: { items: ([string, () => void] | null)[] }) {
  const [open, setOpen] = useState(false);
  const box = useRef<HTMLSpanElement>(null);
  const shut = () => {
    setOpen(false);
    // The keys (j, k, Esc) stay with the drawer: focus goes back to ⋯, not to the page.
    box.current?.querySelector("button")?.focus();
  };
  useEffect(() => {
    if (!open) return;
    const away = (e: MouseEvent) => !box.current?.contains(e.target as globalThis.Node) && setOpen(false);
    document.addEventListener("mousedown", away);
    return () => document.removeEventListener("mousedown", away);
  }, [open]);
  return (
    <span
      className="tv-menu-at"
      ref={box}
      onKeyDown={(e) => {
        if (e.key === "Escape" && open) {
          e.stopPropagation();
          shut();
        }
      }}
    >
      <button type="button" className={`tv-ib${open ? " on" : ""}`} aria-label="More" aria-haspopup="menu" aria-expanded={open} data-tip={open ? undefined : "More"} onClick={() => setOpen(!open)}>
        ⋯
      </button>
      {open && (
        <span className="tv-menu" role="menu">
          {items.map((it, i) =>
            it ? (
              <button
                key={it[0]}
                type="button"
                role="menuitem"
                autoFocus={i === 0}
                onClick={() => {
                  shut();
                  it[1]();
                }}
              >
                {it[0]}
              </button>
            ) : (
              <hr key={`r${i}`} />
            ),
          )}
        </span>
      )}
    </span>
  );
}

export function SpanDrawer({ m, n, st, order, fb }: { m: TraceModel; n: Node; st: SpanState; order: Node[]; fb?: Feedback }) {
  const s = n.span;
  const work = !!s && n.role !== "model" && n.role !== "tool" && n.children.length > 0 && (m.calls.length > 0 || m.tools.length > 0);
  // What opens under the header: a note, or one of the Add forms; and a line said after an action.
  const [panel, setPanel] = useState<"note" | "bad" | "set" | "queue" | null>(null);
  const [said, setSaid] = useState("");
  useEffect(() => {
    setPanel(null);
    setSaid("");
  }, [n.id]);
  useEffect(() => {
    if (!said) return;
    const t = setTimeout(() => setSaid(""), 2400);
    return () => clearTimeout(t);
  }, [said]);
  const lists = useCanAddToLists();
  const aside = useRef<HTMLElement>(null);
  const shut = () => {
    setPanel(null);
    aside.current?.focus({ preventScroll: true });
  };
  const copy = (what: string, text: string) => {
    void navigator.clipboard?.writeText(text);
    setSaid(`${what} copied.`);
  };
  const tabs: [string, string][] =
    n.role === "person"
      ? [["message", "Message"]]
      : n.sub
        ? [
            ["summary", "Summary"],
            ["answer", "Answer"],
            ...(n.role === "tool" ? ([["input", "Input"]] as [string, string][]) : []),
            ["attributes", "Attributes"],
          ]
        : n.role === "model"
        ? ([
            ["messages", "Messages"],
            toolsOffered(s!).length > 0 && ["tools", `Tools offered ${toolsOffered(s!).length}`],
            parametersOf(s!).length > 0 && ["parameters", "Parameters"],
            ["timing", "Timing"],
            ["attributes", "Attributes"],
            ["replay", "Replay"],
          ].filter(Boolean) as [string, string][])
        : n.role === "tool"
          ? [
              ["output", "Output"],
              ["input", "Input"],
              ["attributes", "Attributes"],
            ]
          : work
            ? [
                ["summary", "Summary"],
                ["answer", "Answer"],
                ["attributes", "Attributes"],
              ]
            : [["attributes", "Attributes"]];
  const tab = tabs.some(([id]) => id === st.tab) ? st.tab! : tabs[0]![0];
  const at = order.findIndex((x) => x.id === n.id);
  const prev = at > 0 ? order[at - 1] : undefined;
  const next = at >= 0 ? order[at + 1] : undefined;
  const crumb: string[] = [];
  for (let p = n.parent; p; p = p.parent) crumb.unshift(nameOf(p).name);
  const [tin, tout] = s ? saidTokensOf(s) : [0, 0];
  const fromCache = !!s && cachedAnswer(s);
  const cost = s ? costOf(s) : 0;
  const cached = s && n.role === "model" ? useOf(m).by.get(n.id) : undefined;
  const chips: [string, string][] = [];
  if (s) {
    if (n.role === "model" && modelOf(s)) chips.push([modelOf(s)!, ""]);
    chips.push([`at ${took(n.start - m.t0)}`, ""]);
    chips.push([n.noEnd ? "no end" : took(n.end - n.start), n.noEnd ? "bad" : ""]);
    if (n.wait) chips.push([`first token ${took(n.wait)}`, ""]);
    if (fromCache) chips.push(["answer from cache", ""]);
    if (tin + tout > 0) chips.push([`${count(tin)} in · ${count(tout)} out`, ""]);
    if (cached && cached.cacheRead > 0) chips.push([`${count(cached.cacheRead)} cached`, ""]);
    if (cached && cached.cacheWrite > 0) chips.push([`${count(cached.cacheWrite)} written to cache`, ""]);
    if (cost > 0) chips.push([money(cost), ""]);
    if (n.role === "model" && stopOf(s)) chips.push([`stop: ${stopOf(s)}`, ""]);
    if (n.failed) chips.push([n.errorType || "failed", "bad"]);
    if (n.recovered) chips.push(["recovered", "ok"]);
    if (n.retryOf) chips.push(["retry", ""]);
  } else chips.push([`at ${took(0n)}`, ""]);
  const { name, more } = nameOf(n);
  const target = s ? { trace_id: m.traceId, span_id: s.id } : null;
  return (
    <aside className="tv-drawer" aria-label="Span" ref={aside} tabIndex={-1}>
      <div className="tv-dr-head">
        <div className="tv-crumb">
          <span>{[...crumb, name].join(" › ")}</span>
          <span className="tv-tools">
            {fb && s && <FeedbackThumbs key={n.id} fb={fb} target={target!} what="span" onBad={() => setPanel("bad")} />}
            {s && n.role === "model" && (
              <button type="button" className="tv-ib" aria-label="Replay" data-tip="Replay: edit this call and ask it again" onClick={() => st.pick(n.id, "replay")} data-replay-open>
                ↻
              </button>
            )}
            {s && (
              <ActionMenu
                items={[
                  ["Copy link to span", () => copy("Link", location.href)],
                  ["Copy span as JSON", () => copy("JSON", JSON.stringify(s.row.span, null, 2))],
                  null,
                  ["Add a note…", () => setPanel("note")],
                  ...(lists
                    ? ([
                        ["Add to test set…", () => setPanel("set")],
                        ["Add to review queue…", () => setPanel("queue")],
                      ] as [string, () => void][])
                    : []),
                ]}
              />
            )}
            <button type="button" className="tv-ib" aria-label="Close" data-tip="Close (Esc)" onClick={() => st.pick(null)}>
              ×
            </button>
          </span>
        </div>
        <div className={`tv-dr-title${n.failed ? " tv-bad" : ""}`}>
          <span className={`tv-ic tv-ic-${n.role}${n.failed ? " tv-ic-bad" : ""}`}>{ICON[n.role]}</span>
          <span>
            {n.role === "other" || n.role === "agent" ? n.label : name}
            {more && n.role !== "other" && <span className="tv-more"> · {more}</span>}
            {n.failed && " · failed"}
          </span>
        </div>
        <div className="tv-meta">
          {chips.map(([c, k], i) => (
            <Fragment key={c}>
              {i > 0 && <span className="tv-dot">·</span>}
              <span className={k ? `tv-m-${k}` : undefined}>{c}</span>
            </Fragment>
          ))}
          {s && n.critical && n.parent && (
            <>
              <span className="tv-dot">·</span>
              <span className="tv-crit" tabIndex={0} aria-describedby="tv-crit-tip">
                sets the total time
                <span className="tv-crit-tip" id="tv-crit-tip" role="tooltip">
                  <b>On the critical path.</b> The trace waited on this span: it is on the chain of steps that ran end to
                  end. Making it faster makes the whole trace faster; spans off this chain ran alongside others and added
                  no time.
                </span>
              </span>
            </>
          )}
        </div>
        {said && (
          <p className="tr-small tv-ok tv-dr-said" role="status">
            {said}
          </p>
        )}
        {target && (panel === "note" || panel === "bad") && <FeedbackNote target={target} bad={panel === "bad"} onClose={shut} />}
        {target && (panel === "set" || panel === "queue") && (
          <AddToListForm
            target={target}
            what="span"
            which={panel}
            onDone={(t) => {
              shut();
              setSaid(t);
            }}
            onCancel={shut}
          />
        )}
        {fb && target && (
          <FeedbackList fb={fb} target={target} records={recordsOn(fb.records, target).filter((r) => !r.mine)} />
        )}
        {s && <SpanScores id={s.id} />}
      </div>
      <div className="tv-tabs" role="tablist">
        {tabs.map(([id, label]) => (
          <button key={id} type="button" role="tab" aria-selected={tab === id} className={tab === id ? "on" : ""} onClick={() => st.pick(n.id, id)}>
            {label}
          </button>
        ))}
      </div>
      <div className="tv-dr-body" role="tabpanel">
        {tab === "attributes" && s ? (
          <SpanAttributes s={s} t0={m.t0} />
        ) : tab === "replay" && s && n.role === "model" ? (
          <ReplayBody traceId={m.traceId} spanId={s.id} />
        ) : n.role === "person" ? (
          <PersonBody m={m} st={st} />
        ) : n.sub && tab !== "input" ? (
          <SubBody m={m} n={n} st={st} tab={tab} />
        ) : n.role === "model" ? (
          <ModelBody m={m} n={n} st={st} tab={tab} />
        ) : n.role === "tool" ? (
          <ToolBody m={m} n={n} st={st} tab={tab} />
        ) : (
          <WorkBody m={m} n={n} st={st} tab={tab} />
        )}
      </div>
      <div className="tv-dr-foot">
        <button type="button" disabled={!prev} onClick={() => prev && st.pick(prev.id)} title="Previous span (k)">
          {prev ? `↑ ${first(fullName(prev), 28)}` : at === 0 ? "First span" : ""}
        </button>
        <button type="button" disabled={!next} onClick={() => next && st.pick(next.id)} title="Next span (j)">
          {next ? `${first(fullName(next), 28)} ↓` : "Last span"}
        </button>
      </div>
    </aside>
  );
}

/** The waterfall with the drawer the picked span opens in, docked at the foot of the window. j and k step to the next
 * and the previous span, Esc closes the drawer. */
export function Spans({ m, st, other, note, fb }: { m: TraceModel; st: SpanState; other?: string; note?: string; fb?: Feedback }) {
  // Groups open only once asked; a span's children show until it is folded shut.
  const [opened, setOpened] = useState<Set<string>>(new Set());
  const [shut, setShut] = useState<Set<string>>(new Set());
  const flip = (set: Set<string>, id: string) => {
    const n = new Set(set);
    if (n.has(id)) n.delete(id);
    else n.add(id);
    return n;
  };
  const toggle = (n: Node) => (n.group || n.sub ? setOpened((o) => flip(o, n.id)) : setShut((o) => flip(o, n.id)));
  // The picked span's row is there to see: the groups it is folded in open, and nothing above it stays shut.
  const picked = st.id ? m.byId.get(st.id) : undefined;
  useEffect(() => {
    if (!picked) return;
    const groups: string[] = [];
    const folded: string[] = [];
    for (let p = picked.parent; p; p = p.parent) (p.group || p.sub ? groups : folded).push(p.id);
    if (groups.some((g) => !opened.has(g))) setOpened((o) => new Set([...o, ...groups]));
    if (folded.some((f) => shut.has(f))) setShut((o) => new Set([...o].filter((x) => !folded.includes(x))));
  }, [picked]);
  // Narrowed to a node of the agent's graph: its runs alone, in the order they started.
  const rows = useMemo(
    () =>
      st.focus
        ? [...m.calls, ...m.tools].filter((n) => inNode(n, st.focus!)).sort((a, b) => (a.start < b.start ? -1 : a.start > b.start ? 1 : 0))
        : rowsOf(m, st.shown, opened, shut),
    [m, st.shown, st.focus, opened, shut],
  );
  // A span the link names that isn't this trace's (the link was another trace's) is taken out of it.
  useEffect(() => {
    if (st.id && !m.byId.has(st.id)) st.pick(null);
  }, [m, st.id]);
  // A link to a span opens with its row in view, wherever on the page the waterfall sits.
  const linked = useRef(st.id);
  useEffect(() => {
    const id = linked.current;
    linked.current = null;
    if (!id || !m.byId.has(id)) return;
    const t = setTimeout(() => document.getElementById(`tv-row-${id}`)?.scrollIntoView({ block: "center" }), 150);
    return () => clearTimeout(t);
  }, [m]);
  const order = useMemo(() => rows.filter((n) => !n.group), [rows]);
  // Opening a span keeps its row in view (above the drawer, where it docks at the foot of the window), and closing it
  // puts every scroll back where it was before the first span opened, however many were stepped through since.
  const box = useRef<HTMLDivElement>(null);
  const was = useRef(st.id);
  const kept = useRef<[Element, number][] | null>(null);
  useLayoutEffect(() => {
    const before = was.current;
    was.current = st.id;
    if (before === st.id) return;
    if (!before && st.id) {
      const all: [Element, number][] = [];
      for (let e: Element | null = box.current; e; e = e.parentElement)
        if (e.scrollHeight > e.clientHeight && /auto|scroll/.test(getComputedStyle(e).overflowY)) all.push([e, e.scrollTop]);
      const page = document.scrollingElement;
      if (page) all.push([page, page.scrollTop]);
      box.current?.querySelectorAll(".tv-rows").forEach((e) => all.push([e, e.scrollTop]));
      kept.current = all;
    }
    if (st.id) {
      const id = st.id;
      const f = requestAnimationFrame(() => document.getElementById(`tv-row-${id}`)?.scrollIntoView({ block: "nearest" }));
      return () => cancelAnimationFrame(f);
    }
    const back = kept.current;
    kept.current = null;
    back?.forEach(([e, top]) => (e.scrollTop = top));
  }, [st.id]);
  const keys = (e: React.KeyboardEvent) => {
    const t = e.target as HTMLElement;
    if (e.metaKey || e.ctrlKey || e.altKey || /^(INPUT|TEXTAREA|SELECT)$/.test(t.tagName)) return;
    if (e.key === "Escape" && st.id) {
      // The drawer's alone to close: the list beside the page closes the page on the same key.
      e.preventDefault();
      e.stopPropagation();
      st.pick(null);
      return;
    }
    if (e.key !== "j" && e.key !== "k") return;
    const at = order.findIndex((n) => n.id === st.id);
    const to = at < 0 ? order[0] : order[at + (e.key === "j" ? 1 : -1)];
    if (!to) return;
    e.preventDefault();
    // The keys stay with the waterfall: the row they came from leaves the page once it scrolls out of view.
    (e.currentTarget as HTMLElement).focus({ preventScroll: true });
    st.pick(to.id);
  };
  return (
    <div ref={box} className={`tv-spans${picked ? " tv-spans-open" : ""}`} tabIndex={-1} onKeyDown={keys}>
      <Waterfall m={m} st={st} rows={rows} opened={opened} shut={shut} toggle={toggle} other={other} note={note} fb={fb} />
      {picked && <SpanDrawer m={m} n={picked} st={st} order={order} fb={fb} />}
    </div>
  );
}

/** A span's auto-scores in its drawer: the rules that found it, as pills apart from people's feedback. */
function SpanScores({ id }: { id: string }) {
  const scores = useScores();
  const on = useMemo(() => scoresBySpan(scores).get(id) ?? [], [scores, id]);
  return <ScorePills scores={on} what="span" />;
}

/** The waterfall's view menu, beside its search: which spans are shown, its options and the colours' key. */
function SpanMenu({ changed, label, children }: { changed: boolean; label: string; children: React.ReactNode }) {
  const [open, setOpen] = useState(false);
  const box = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!open) return;
    const away = (e: MouseEvent) => box.current && !box.current.contains(e.target as globalThis.Node) && setOpen(false);
    const esc = (e: KeyboardEvent) => e.key === "Escape" && setOpen(false);
    document.addEventListener("mousedown", away);
    document.addEventListener("keydown", esc);
    return () => {
      document.removeEventListener("mousedown", away);
      document.removeEventListener("keydown", esc);
    };
  }, [open]);
  return (
    <div className="tv-view" ref={box}>
      <button
        type="button"
        className={`tv-f tv-view-btn${changed ? " tv-f-on2" : ""}`}
        aria-haspopup="true"
        aria-expanded={open}
        onClick={() => setOpen(!open)}
      >
        <svg viewBox="0 0 16 16" width="14" height="14" aria-hidden="true">
          <path d="M2 4h12M4.5 8h7M7 12h2" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
        </svg>
        {label}
      </button>
      {open && (
        <div className="tv-view-pop" role="dialog" aria-label="Which spans and how">
          {children}
        </div>
      )}
    </div>
  );
}
