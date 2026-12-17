// The views a trace's page picks among by the trace's kind, one registry: each kind's entry is what it says of
// itself (traceKinds.ts: its name, title and its one line in the list) with the view that draws it. A kind no view
// was written for opens in the generic one, and so can any trace when asked to. Every view is the same header over
// the shared waterfall and drawer (traceSpans.tsx), with what is the kind's own.
import "./trace-views.css";
import { useEffect, useMemo, useState } from "react";
import { browse } from "../memory/api";
import { useChoice } from "../memory/hashOptions";
import type { Selection } from "../memory/types";
import { entryHref, first, otelId, otlpExport, type OtelListed, type OtelTraceAnswer, type OtelTracesAnswer } from "./otelSteps";
import { OtelConversation } from "./OtelConversation";
import { CopyId, PageLink, PanelBar, stamp, type Embedded } from "./Trace";
import { otelCompareId } from "./traceCompare";
import { bySpan, recordsOn } from "./traceFeedback";
import { FeedbackList, FeedbackNote, FeedbackThumbs, SaidPill, VerdictButtons, VerdictForm, type Feedback } from "./traceFeedbackUi";
import { AddToListForm, useCanAddToLists } from "./traceListsUi";
import { ScorePills, useScores } from "./traceMonitorsUi";
import { TraceGraph } from "./AgentGraph";
import { graphOf } from "./traceGraph";
import { KIND_ORDER, SPECS, factsOf, factsOfListed, specOf, type KindSpec } from "./traceKinds";
import { LinkedTraces, SessionChip, causal, type OpenEntry } from "./traceLinks";
import {
  CLOSE_CALL,
  advice,
  brief,
  candidates,
  rootAttrs,
  extraction,
  failuresSaid,
  judgement,
  took,
  type Judged,
  type TraceKind,
  type Extracted,
  type TraceModel,
} from "./traceModel";
import { ActionMenu, MdText, Spans, useSpanState, type SpanState } from "./traceSpans";
import { briefOfModel, FixBanner, SendToAgent, type Agent } from "./sendToAgent";
import { count, money } from "./traceStats";
import { cutAt } from "./urls";

export interface ViewProps {
  sel: Selection;
  /** `otel:<trace id>`. */
  id: string;
  m: TraceModel;
  a: OtelTraceAnswer;
  /** The feedback on the trace and its spans, and how to give some. */
  fb: Feedback;
  /** The traces it links to and those that link to it, once read (`otel_trace` with `linked_from`). */
  links?: OtelTraceAnswer["links"];
  /** Opens its session's page or a linked trace, by its entry. */
  onOpen?: OpenEntry;
  /** The kind's own view was set aside for the generic one. */
  asGeneric: boolean;
  setGeneric: (on: boolean) => void;
  onTraces?: () => void;
  embedded?: Embedded;
  /** The trace is still under way (traceLive.ts): its page reads it again until it ends. */
  running: boolean;
}

/** A kind of trace: what it says of itself, and the view that draws it. */
export interface TraceView extends KindSpec {
  View: (p: ViewProps) => React.ReactNode;
}

const plural = (n: number, one: string, many = `${one}s`) => `${n.toLocaleString()} ${n === 1 ? one : many}`;

function download(a: OtelTraceAnswer, traceId: string) {
  const url = URL.createObjectURL(new Blob([JSON.stringify(otlpExport(a.spans), null, 2)], { type: "application/json" }));
  const link = document.createElement("a");
  link.href = url;
  link.download = `trace-${traceId}.otlp.json`;
  document.body.append(link);
  link.click();
  link.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

/** The header every view opens with: where it is, its title and the line under it, what it used as chips, and the
 * trace's own controls. The error chip narrows the waterfall to the failures. */
function Header({
  p,
  spec,
  st,
  title,
  lede,
  chips = [],
  jumps = [],
}: {
  p: ViewProps;
  spec: KindSpec;
  st: SpanState;
  title?: string;
  lede?: string;
  chips?: string[];
  /** Links of the kind's own to the traces it is tied to ("Open its fact check"). */
  jumps?: { label: string; t: OtelListed }[];
}) {
  const { m, a } = p;
  const sum = m.sum;
  const us = (ns: bigint) => Number(ns / 1000n);
  const heading = title ?? spec.title(factsOf(m), m);
  const tokens = sum.inputTokens + sum.outputTokens;
  const errors = failuresSaid(m.failed.length, m.rootFailed);
  const target = { trace_id: m.traceId };
  // What opens under the header from its menu or a Bad: a note, Compare with…, or an Add form; and a line said after.
  const [panel, setPanel] = useState<"note" | "bad" | "compare" | "set" | "queue" | null>(null);
  const [said, setSaid] = useState("");
  useEffect(() => {
    if (!said) return;
    const t = setTimeout(() => setSaid(""), 2400);
    return () => clearTimeout(t);
  }, [said]);
  const lists = useCanAddToLists();
  // Send to agent: the whole trace as a prompt for Claude Code or Codex (the banner's Fix with…, or the menu's).
  const [sending, setSending] = useState<Agent | null>(null);
  const brief = briefOfModel(m, cutAt(heading, 160));
  return (
    <>
      {sending && <SendToAgent briefs={[brief]} agent={sending} onClose={() => setSending(null)} />}
      {p.embedded ? (
        <PanelBar {...p.embedded} />
      ) : (
        <nav aria-label="Breadcrumb" className="tr-crumbs">
          <PageLink href="#/sessions" go={p.onTraces}>
            Traces
          </PageLink>
          <span aria-hidden="true">/</span>
          <span>{sum.services[0] ?? "app"}</span>
          <span aria-hidden="true">/</span>
          <span aria-current="page">{spec.label}</span>
        </nav>
      )}
      <header className="tr-head">
        <div className="tr-head-top">
          <h1 className="tr-title">{cutAt(heading, 160)}</h1>
          <div className="tr-head-pills">
            <span className="tv-tools">
              {p.fb && <FeedbackThumbs fb={p.fb} target={target} what="trace" onBad={() => setPanel("bad")} />}
              <ActionMenu
                items={[
                  ["Send to agent…", () => setSending("claude")],
                  null,
                  ["Compare with…", () => setPanel("compare")],
                  ...(p.asGeneric
                    ? ([[`Open in the ${specOf(m.kind).label.toLowerCase()} view`, () => p.setGeneric(false)]] as [string, () => void][])
                    : spec.kind !== "generic"
                      ? ([["Open in generic view", () => p.setGeneric(true)]] as [string, () => void][])
                      : []),
                  ["Download OTLP JSON", () => download(a, m.traceId)],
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
            </span>
          </div>
        </div>
        <p className="tv-lede">{lede ?? spec.lede(m)}</p>
        <div className="tv-chips tv-flat">
          {/* Its id first: the link a reader came in by, and what they paste back. */}
          <CopyId id={m.traceId} what="trace" />
          <SessionChip session={a.session} onOpen={p.onOpen} />
          {chips.map((c) => (
            <span key={c} className="tv-c">
              {c}
            </span>
          ))}
          {sum.models.length > 0 && (
            <span className="tv-c" title={sum.models.join(", ")}>
              {sum.models[0]}
              {sum.models.length > 1 ? ` + ${sum.models.length - 1}` : ""}
            </span>
          )}
          <span className="tv-c">{took(m.t1 - m.t0)}</span>
          {sum.calls > 0 && <span className="tv-c">{plural(sum.calls, "model call")}</span>}
          {sum.tools > 0 && <span className="tv-c">{plural(sum.tools, "tool call")}</span>}
          {tokens > 0 && (
            <span className="tv-c" title={`${sum.inputTokens.toLocaleString()} in, ${sum.outputTokens.toLocaleString()} out`}>
              {count(tokens)} tokens
            </span>
          )}
          {sum.cost > 0 && (
            <span className="tv-c" title="As the spans reported it">
              {money(sum.cost)}
            </span>
          )}
          {sum.start != null && <span className="tv-c">{stamp(us(sum.start))}</span>}
          {p.running && (
            <span className="tv-c tv-c-live" data-running title="Its top span has not ended: the page reads it again every few seconds until it does">
              running
            </span>
          )}
          {errors ? (
            <button type="button" className="tv-c tv-c-bad" title="Show only the failures" onClick={() => st.setShown("errors")}>
              {errors}
              {m.failed.length === 1 && m.failed[0]!.label ? ` · ${first(m.failed[0]!.label, 24)}` : ""}
            </button>
          ) : (
            <span className="tv-c">no errors</span>
          )}
        </div>
        {m.failed.length > 0 && <FixBanner brief={brief} onFix={setSending} />}
        {jumps.length > 0 && (
          <div className="tv-acts">
            {jumps.map(({ label, t }) => (
              <span key={t.trace_id} className="tv-lk tv-jump" data-jump={t.trace_id}>
                <PageLink href={entryHref(otelId(t.trace_id))} go={p.onOpen && (() => p.onOpen!(otelId(t.trace_id)))}>
                  {label} →
                </PageLink>
              </span>
            ))}
          </div>
        )}
        {said && (
          <p className="tr-small tv-ok tv-dr-said" role="status">
            {said}
          </p>
        )}
        {panel === "compare" && <CompareWith p={p} onClose={() => setPanel(null)} />}
        {(panel === "note" || panel === "bad") && <FeedbackNote target={target} bad={panel === "bad"} what="trace" onClose={() => setPanel(null)} />}
        {(panel === "set" || panel === "queue") && (
          <AddToListForm
            target={target}
            what="trace"
            which={panel}
            onDone={(t) => {
              setPanel(null);
              setSaid(t);
            }}
            onCancel={() => setPanel(null)}
          />
        )}
        {p.fb && <FeedbackList fb={p.fb} target={target} records={recordsOn(p.fb.records, target).filter((r) => !r.mine)} />}
        <TraceScores />
        {a.truncated && (
          <p className="tr-muted tr-small">
            This trace is longer than one answer holds: its later spans are left out here and in the download.
          </p>
        )}
      </header>
      <LinkedTraces links={p.links} onOpen={p.onOpen} />
    </>
  );
}

/** The auto-scores on the trace: those on the whole trace, and how many of its spans one marks (on their rows). */
function TraceScores() {
  const scores = useScores() ?? [];
  if (!scores.length) return null;
  const onSpans = new Set(scores.filter((s) => s.kind === "span").map((s) => s.span_id)).size;
  return (
    <>
      <ScorePills scores={scores.filter((s) => s.kind === "trace")} what="trace" />
      {onSpans > 0 && (
        <p className="ap-small tm-scores" data-scored-spans={onSpans}>
          <span className="tm-mark">◆</span> Auto-scored {onSpans === 1 ? "span" : "spans"}: {onSpans}, marked on {onSpans === 1 ? "its row" : "their rows"} below (
          {[...new Set(scores.filter((s) => s.kind === "span").map((s) => s.rule))].join(", ")}).
        </p>
      )}
    </>
  );
}

/** "Compare with…": picks the trace to set beside this one, among the recent ones of its kind or by its id, and
 * opens the two side by side. */
function CompareWith({ p, onClose }: { p: ViewProps; onClose: () => void }) {
  const { m } = p;
  const open = true;
  const [recent, setRecent] = useState<OtelListed[] | null>(null);
  const [typed, setTyped] = useState("");
  useEffect(() => {
    if (!open || recent) return;
    let live = true;
    browse<OtelTracesAnswer>({ op: "otel_traces", days: 7 }, p.sel).then(
      (a) => live && setRecent(a.traces),
      () => live && setRecent([]),
    );
    return () => {
      live = false;
    };
  }, [open]);
  const go = (other: string) => {
    const entry = otelCompareId(m.traceId, other);
    if (p.onOpen) p.onOpen(entry);
    else location.hash = entryHref(entry);
  };
  const kind = specOf(m.kind).kind;
  const offered = (recent ?? []).filter((t) => t.trace_id !== m.traceId && specOf(t.kind).kind === kind).slice(0, 50);
  const id = typed.trim().toLowerCase();
  return (
    <span className="tv-compare" data-compare-with>
      <select
        aria-label={`A recent ${specOf(m.kind).label.toLowerCase()} trace to compare with`}
        value=""
        onChange={(e) => e.target.value && go(e.target.value)}
        disabled={!recent}
      >
        <option value="">{!recent ? "Reading the recent traces…" : offered.length ? `Compare with a recent ${specOf(m.kind).label.toLowerCase()} trace…` : "No other recent trace of this kind"}</option>
        {offered.map((t) => (
          <option key={t.trace_id} value={t.trace_id}>
            {first(specOf(t.kind).title(factsOfListed(t)) || t.root, 60)} · {stamp(Date.parse(t.started_at) * 1000)} · {t.trace_id.slice(0, 8)}
          </option>
        ))}
      </select>
      <input
        type="text"
        className="tv-find-box"
        placeholder="or a trace id"
        aria-label="The id of the trace to compare with"
        value={typed}
        onChange={(e) => setTyped(e.target.value)}
        onKeyDown={(e) => e.key === "Enter" && /^[0-9a-f]{32}$/.test(id) && go(id)}
      />
      <button type="button" className="tv-f" disabled={!/^[0-9a-f]{32}$/.test(id) || id === m.traceId} onClick={() => go(id)}>
        Compare
      </button>
      <button type="button" className="tv-lk" onClick={onClose}>
        Cancel
      </button>
    </span>
  );
}

/** One link for a trace tied to one other, numbered ones for several ("Open the extraction", "Open extraction 2"). */
const jumpsTo = (of: OtelListed[], one: string, many: string) =>
  of.map((t, i) => ({ label: of.length === 1 ? one : `${many} ${i + 1}`, t }));

/** A part of the page shut until asked for: the timeline under a view that leads with something else. */
function Folded({ title, open = false, children }: { title: string; open?: boolean; children: React.ReactNode }) {
  return (
    <details className="tr-card tv-details" open={open || undefined}>
      <summary>{title}</summary>
      {children}
    </details>
  );
}

const stepLinked = () => /step(=|%3D)/.test(location.hash);

/** The trace retold as a chat, only for a link to one of its steps (`step=<n>`, as the lists link them): otherwise
 * the waterfall and its drawer tell the same, more plainly. */
function Conversation({ p }: { p: ViewProps }) {
  if (!p.m.steps.length || !stepLinked()) return null;
  return (
    <Folded title={`Conversation · ${plural(p.m.steps.length, "step")}`} open={stepLinked()}>
      <OtelConversation sel={p.sel} id={p.id} all={p.m.steps} />
    </Folded>
  );
}

/** Its spans as they arrived: the waterfall, with each span's attributes leading its drawer. What a trace with no
 * view of its own opens in, and any trace when asked. */
function GenericView(p: ViewProps) {
  const st = useSpanState(p.running);
  const { m } = p;
  const lede = p.asGeneric ? `Its spans as they arrived, in place of its ${specOf(m.kind).label.toLowerCase()} view.` : m.kind !== "generic" ? "No view for this kind yet, so its spans are shown as they arrived." : undefined;
  return (
    <>
      <Header p={p} spec={SPECS.generic} st={st} lede={lede} chips={[plural(m.spans.length, "span")]} />
      <Spans m={m} st={st} fb={p.fb} />
      <Conversation p={p} />
    </>
  );
}

/** An agent's turn: what it did, in order, on one time axis, with what it was asked and what it said a row away. */
function AgentView(p: ViewProps) {
  const st = useSpanState(p.running);
  // Its steps as a graph, over the waterfall a node of it narrows.
  const [tab, setTab] = useChoice("view", ["", "graph"] as const, "");
  const graph = useMemo(() => graphOf(p.m), [p.m]);
  const pick = (t: "" | "graph") => {
    setTab(t);
    if (!t) st.setFocus(null);
  };
  return (
    <>
      <Header p={p} spec={SPECS.agent} st={st} />
      <div className="tv-seg" role="radiogroup" aria-label="How its steps are shown">
        {(
          [
            ["", "Timeline"],
            ["graph", "Graph"],
          ] as const
        ).map(([id, label]) => (
          <button key={id} type="button" role="radio" aria-checked={tab === id} className={tab === id ? "on" : ""} onClick={() => pick(id)}>
            {label}
          </button>
        ))}
      </div>
      {tab === "graph" && (
        <div className="tr-card tg-card">
          <TraceGraph g={graph} picked={st.focus} onPick={st.setFocus} />
          <p className="tr-muted tr-small tg-note">
            An arrow goes from each step to the one that started next, counted where it did so more than once. Pick a model or a tool to
            see only its runs below.
          </p>
        </div>
      )}
      <Spans m={p.m} st={st} fb={p.fb} />
      <Conversation p={p} />
    </>
  );
}

const pct = (v: number | undefined) => (v == null ? "—" : v.toFixed(2));

/** A batch judgement: many items, each judged by a call of its own. What became of them, the instructions they
 * shared said once, then the items as a table, each opening its call. */
function JudgeView(p: ViewProps) {
  const st = useSpanState(p.running);
  const { m } = p;
  const j = useMemo(() => judgement(m), [m]);
  const [only, setOnly] = useState<"" | "kept" | "dropped">("");
  const [shown, setShown] = useState(false);
  // The row whose verdict is being corrected: "What should it have been?" opens under it.
  const [wrong, setWrong] = useState<string | null>(null);
  const given = useMemo(() => bySpan(p.fb.records), [p.fb.records]);
  const fed = p.fb.canGive || given.size > 0;
  const picked = j.items.find((i) => i.node.id === st.id) ?? null;
  const rows = j.items.filter((i) => !only || i.outcome === only);
  // The chance asked of every item, where each call asks the same one (`p`: how likely it is private).
  const asks = [...new Set(j.items.flatMap((i) => i.likely.map((a) => a.name)))];
  const chance = asks.length === 1 ? asks[0]! : null;
  const said = j.kept + j.dropped > 0;
  const on = (i: Judged) => ({ trace_id: m.traceId, span_id: i.node.id });
  const row = (i: Judged) => [
    <tr key={i.node.id} className={picked === i ? "on" : ""} data-judged={i.node.id} onClick={() => st.pick(picked === i ? null : i.node.id)}>
      <td className="tr-muted">{i.n}</td>
      <td>
        <div className="tv-stmt" title={i.statement}>
          {i.tag && <span className="tv-tag">{i.tag}</span>}
          {i.about && <span className="tr-muted">{i.about} · </span>}
          {i.statement || <span className="tr-muted">(nothing sent)</span>}
        </div>
      </td>
      <td>{i.failed ? <span className="tv-bad">failed</span> : (i.verdict?.choice ?? "—")}</td>
      <td className={i.verdict?.confidence != null && i.verdict.confidence < CLOSE_CALL ? "tv-close" : ""}>{pct(i.verdict?.confidence)}</td>
      {chance && <td className="tr-muted">{pct(i.likely[0]?.likely)}</td>}
      <td>{i.outcome ? <span className={`tv-pill${i.outcome === "kept" ? " tv-pill-kept" : ""}`}>{i.outcome}{i.reason === "not judged" ? " · not judged" : ""}</span> : <span className="tr-muted">—</span>}</td>
      {fed && (
        <td className="tf-cell">
          {/* The reader's own say is the pressed button; everyone else's, or all where there is nothing to press, a pill. */}
          {recordsOn(p.fb.records, on(i)).filter((r) => !(r.mine && p.fb.canGive)).map((r, k) => (
            <span key={k} title={[r.mine ? "you" : r.author, r.note].filter(Boolean).join(": ")}>
              <SaidPill r={r} />
            </span>
          ))}
          <VerdictButtons fb={p.fb} target={on(i)} asking={wrong === i.node.id} onWrong={() => setWrong(wrong === i.node.id ? null : i.node.id)} />
        </td>
      )}
    </tr>,
    wrong === i.node.id && (
      <tr key={`${i.node.id}:wrong`} className="tf-row">
        <td />
        <td colSpan={(chance ? 5 : 4) + 1}>
          <VerdictForm fb={p.fb} target={on(i)} given={i.verdict?.choice} onDone={() => setWrong(null)} />
        </td>
      </tr>
    ),
  ];
  return (
    <>
      <Header
        p={p}
        spec={SPECS.judge}
        st={st}
        jumps={jumpsTo(causal(p.links, "to", "extraction"), "Open the extraction", "Open extraction")}
      />
      <div className="tv-cards">
        <div className="tv-card">
          <div className="tr-muted tr-small">Kept</div>
          <div className="tv-card-n tv-ok">{said ? j.kept : "—"}</div>
          <div className="tr-muted tr-small">{said ? `of ${plural(j.items.length, "item")}` : "its calls don't say what became of each"}</div>
        </div>
        <div className="tv-card">
          <div className="tr-muted tr-small">Dropped</div>
          <div className="tv-card-n">{said ? j.dropped : "—"}</div>
          <div className="tr-muted tr-small">{j.reasons.map(([why, n]) => `${n} ${why}`).join(" · ") || " "}</div>
        </div>
        <div className="tv-card">
          <div className="tr-muted tr-small">Close calls</div>
          <div className={`tv-card-n${j.close ? " tv-warn" : ""}`}>{j.close}</div>
          <div className="tr-muted tr-small">confidence under {CLOSE_CALL}</div>
        </div>
      </div>
      {j.instructions && (
        <div className="tr-card">
          <div className="tv-bar-line">
            <b>Instructions</b>
            <span>
              The same for all {plural(j.items.length, "call")} · {j.instructions.length.toLocaleString()} characters
            </span>
            <button type="button" className="tv-lk" aria-expanded={shown} onClick={() => setShown(!shown)}>
              {shown ? "Hide" : "Show"}
            </button>
          </div>
          {shown && <MdText text={j.instructions} className="tr-small" />}
        </div>
      )}
      <div className="tv-filters" role="toolbar" aria-label="Which items">
        {(
          [
            ["", "All", j.items.length],
            ["kept", "Kept", j.kept],
            ["dropped", "Dropped", j.dropped],
          ] as const
        ).map(([id, label, n]) => (
          <button key={id} type="button" className={`tv-f${only === id ? " on" : ""}`} aria-pressed={only === id} onClick={() => setOnly(id)}>
            {label} {n}
          </button>
        ))}
        <span className="tr-muted tr-small" style={{ marginLeft: "auto" }}>
          Select a row to see its prompt and reply
        </span>
      </div>
      <div className="tv-table-wrap">
        <table className="tv-table">
          <thead>
            <tr>
              <th scope="col">#</th>
              <th scope="col">Item</th>
              <th scope="col">Verdict</th>
              <th scope="col">Confidence</th>
              {chance && <th scope="col">{chance === "p" ? "Private" : chance}</th>}
              <th scope="col">Outcome</th>
              {fed && <th scope="col">Feedback</th>}
            </tr>
          </thead>
          <tbody>{rows.map(row)}</tbody>
        </table>
      </div>
      {picked && (
        <div className="tr-card">
          <div className="tv-bar-line">
            <b>Call {picked.n} · selected</b>
            <span />
            {picked.reason && <span className="tr-muted tr-small">{picked.reason}</span>}
          </div>
          <div className="tv-two">
            <div>
              <div className="tv-lb">Item sent</div>
              <div className="tv-text">
                {picked.about && <span className="tr-muted">{picked.about} · </span>}
                {picked.statement}
              </div>
            </div>
            <div>
              <div className="tv-lb">Reply</div>
              <div className="tv-text mono">{picked.reply || "—"}</div>
            </div>
          </div>
        </div>
      )}
      <Folded title={`Timeline · ${plural(m.spans.length, "span")}`} open={!!picked}>
        <Spans m={m} st={st} fb={p.fb} />
      </Folded>
    </>
  );
}

/** What a row of an extraction's reply says beyond its text, its kind and its quote, a key and its value each:
 * whatever shape the reply's rows are (a fact's subject, its dates, the line it came from). */
function RowFields({ i }: { i: Extracted }) {
  const fields = Object.entries(i.row).filter(
    ([, v]) => (typeof v === "string" || typeof v === "number" || typeof v === "boolean") && v !== "" && v !== i.text && v !== i.kind && v !== i.quote,
  );
  if (!fields.length) return null;
  return (
    <span className="tv-kv" data-fields={fields.length}>
      {fields.map(([k, v]) => (
        <span key={k}>
          <span className="tv-k">{k}</span> {String(v)}
        </span>
      ))}
    </span>
  );
}

/** An extraction: one record read into what is written down from it. The record beside what was written, each
 * thing written marked where it came from. */
function ExtractionView(p: ViewProps) {
  const st = useSpanState(p.running);
  const { m } = p;
  const x = useMemo(() => extraction(m), [m]);
  // What the root says was kept of the reply's rows, where it says.
  const facts = rootAttrs(m.spans).facts;
  const kept = typeof facts === "number" ? facts : null;
  const [on, setOn] = useState<number | null>(null);
  // The record cut at each thing's quote, in the order they come in it.
  const marks = x.items.filter((i) => i.at != null && i.quote).sort((a, b) => a.at! - b.at!);
  const parts: React.ReactNode[] = [];
  let upTo = 0;
  for (const i of marks) {
    if (i.at! < upTo) continue;
    parts.push(x.source.slice(upTo, i.at));
    parts.push(
      <mark key={i.n} id={`tv-src-${i.n}`} className={`tv-hl${on === i.n ? " on" : ""}`}>
        <span className="tv-n">{i.n}</span>
        {i.quote}
      </mark>,
    );
    upTo = i.at! + i.quote!.length;
  }
  parts.push(x.source.slice(upTo));
  const pick = (n: number) => {
    setOn(n);
    document.getElementById(`tv-src-${n}`)?.scrollIntoView({ block: "nearest" });
  };
  return (
    <>
      <Header
        p={p}
        spec={SPECS.extraction}
        st={st}
        jumps={jumpsTo(causal(p.links, "from", "judge"), "Open its fact check", "Open fact check")}
      />
      <div className="tv-two">
        <div className="tv-pane">
          <div className="tv-pane-head">
            <span>Source</span>
            <span className="tr-muted tr-small">{x.source.length.toLocaleString()} characters</span>
          </div>
          {x.source ? <div className="tv-source">{parts}</div> : <p className="tr-muted tr-small">Its call carries no record.</p>}
          {marks.length > 0 && <div className="tr-muted tr-small">Highlights show where each came from. Select one to go to its line.</div>}
        </div>
        <div className="tv-pane">
          <div className="tv-pane-head">
            <span>{kept != null && kept < x.items.length ? "Read out" : "Written down"}</span>
            <span className="tr-muted tr-small">
              {kept != null && kept < x.items.length
                ? `${plural(x.items.length, "row")} in the reply · ${kept} kept`
                : plural(x.items.length, "item")}
            </span>
          </div>
          {x.call?.failed && <p className="tv-bad tr-small">The call failed: nothing was written down.</p>}
          {!x.items.length && !x.call?.failed && <p className="tr-muted tr-small">Its reply holds no rows.</p>}
          <ul className="tv-items">
            {x.items.map((i) => (
              <li key={i.n}>
                <button type="button" className={`tv-item${on === i.n ? " on" : ""}`} onClick={() => pick(i.n)}>
                  <span className="tv-n">{i.n}</span>
                  <span>
                    {i.text}
                    <RowFields i={i} />
                  </span>
                  {i.kind && <span className="tv-pill">{i.kind}</span>}
                </button>
              </li>
            ))}
          </ul>
          <details className="tv-details">
            <summary>Prompt and raw reply</summary>
            <div className="tv-lb">Instructions</div>
            <MdText text={x.system || "—"} className="tr-small" />
            <div className="tv-lb" style={{ marginTop: 10 }}>
              Reply
            </div>
            <pre className="tv-pre mono">{x.reply || "—"}</pre>
          </details>
        </div>
      </div>
      <Folded title={`Timeline · ${plural(m.spans.length, "span")}`} open={st.linked}>
        <Spans m={m} st={st} fb={p.fb} />
      </Folded>
    </>
  );
}

/** A request served: its calls on one time axis, in milliseconds, then what its judge calls were asked and how
 * likely the model said each. */
function RequestView(p: ViewProps) {
  const st = useSpanState(p.running);
  const { m } = p;
  const cs = useMemo(() => candidates(m), [m]);
  const likely = cs.filter((c) => (c.likely ?? 0) >= 0.5 || c.outcome === "kept");
  const rest = cs.filter((c) => !likely.includes(c));
  const list = (title: string, of: typeof cs) => (
    <div className="tv-pane">
      <div className="tv-pane-head">
        <span>
          {title} · {of.length}
        </span>
      </div>
      <div className="tv-tips">
        {of.map((c, i) => (
          <div key={i}>
            <span>
              <button type="button" className="tv-lk" onClick={() => st.pick(c.node.id)}>
                {brief(c.text, 220)}
              </button>
            </span>
            <span className={`tv-pill${likely.includes(c) ? " tv-pill-kept" : ""}`}>{c.likely != null ? c.likely.toFixed(2) : (c.choice ?? "—")}</span>
          </div>
        ))}
        {!of.length && <p className="tr-muted tr-small">None.</p>}
      </div>
    </div>
  );
  return (
    <>
      <Header p={p} spec={SPECS.request} st={st} />
      <Spans m={m} st={st} fb={p.fb} />
      {cs.length > 0 && (
        <div className="tv-two">
          {list("Judged likely", likely)}
          {list("Judged unlikely", rest)}
        </div>
      )}
    </>
  );
}

/** A question routed to a line of advice, where the routing is a trace of its own: what was asked, then each line
 * it was judged against with how likely the model found it, the one picked marked. */
function AdviceView(p: ViewProps) {
  const st = useSpanState(p.running);
  const { m } = p;
  const a = useMemo(() => advice(m), [m]);
  const said = rootAttrs(m.spans);
  const picked = typeof said.picked === "string" ? said.picked : null;
  return (
    <>
      <Header p={p} spec={SPECS.advice} st={st} chips={picked ? [`picked ${picked}`] : said.routed === false ? ["none fits"] : []} />
      <div className="tv-two">
        <div className="tv-pane">
          <div className="tv-pane-head">
            <span>Asked</span>
          </div>
          {a.asked ? <div className="tv-source">{a.asked}</div> : <p className="tr-muted tr-small">Its call carries no question.</p>}
        </div>
        <div className="tv-pane">
          <div className="tv-pane-head">
            <span>Lines judged · {a.lines.length}</span>
            <span className="tr-muted tr-small">most likely first</span>
          </div>
          {a.frame && <p className="tr-muted tr-small">Each was asked: {a.frame} …</p>}
          <div className="tv-tips">
            {a.lines.map((c, i) => (
              <div key={i} data-advice-line={c.question}>
                <span>
                  <button type="button" className="tv-lk" onClick={() => st.pick(c.node.id)}>
                    {brief(c.text, 220)}
                  </button>
                </span>
                {/* The likeliest is the one picked, where one was. */}
                {i === 0 && picked && <span className="tv-pill tv-pill-kept">picked</span>}
                <span className={`tv-pill${(c.likely ?? 0) >= 0.5 ? " tv-pill-kept" : ""}`}>
                  {c.likely != null ? c.likely.toFixed(2) : (c.choice ?? "—")}
                </span>
              </div>
            ))}
            {!a.lines.length && !a.said && <p className="tr-muted tr-small">No line was judged.</p>}
          </div>
          {a.said && (
            <>
              <div className="tv-lb">The router answered</div>
              <MdText text={a.said} className="tr-small" />
            </>
          )}
        </div>
      </div>
      <Folded title={`Timeline · ${plural(m.spans.length, "span")}`} open={st.linked}>
        <Spans m={m} st={st} fb={p.fb} />
      </Folded>
    </>
  );
}

/** Every kind with its view. A kind added to traceKinds.ts must be given one here. */
export const VIEWS: Record<TraceKind, TraceView> = {
  agent: { ...SPECS.agent, View: AgentView },
  judge: { ...SPECS.judge, View: JudgeView },
  extraction: { ...SPECS.extraction, View: ExtractionView },
  request: { ...SPECS.request, View: RequestView },
  advice: { ...SPECS.advice, View: AdviceView },
  generic: { ...SPECS.generic, View: GenericView },
};

/** The view a trace of `kind` opens in: generic's for a kind none was written for. */
export const viewOf = (kind: string | null | undefined): TraceView => VIEWS[specOf(kind).kind as TraceKind];

export { KIND_ORDER };
