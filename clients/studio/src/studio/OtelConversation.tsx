// An OpenTelemetry trace's conversation: its model calls and tool runs as the steps of a session's trace
// (Trace.tsx's pieces), one row per turn on a timeline. What a trace's page was before each kind had a view of its
// own; an agent's and a generic trace's views keep it, folded, under their waterfall.
import { useEffect, useMemo, useState } from "react";
import type { Selection } from "../memory/types";
import { readView, turns, writeView, type Turn, type View } from "./traceSteps";
import type { OtelStep } from "./otelSteps";
import { TraceTimeline } from "./traceTimeline";
import { Reply, StepView, Steps, plural } from "./Trace";
import { headline } from "./urls";
import { UrlText } from "./UrlText";

/** The view in the link: what follows the entry in `#/conversation/<entry>/<view>`. */
const viewInHash = () => {
  const m = /^#\/(?:conversation|c)\/[^/]*\/(.*)$/.exec(location.hash);
  return decodeURIComponent(m?.[1] ?? "");
};

export function OtelConversation({ sel, id, all }: { sel: Selection; id: string; all: OtelStep[] }) {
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
  const [jump, setJump] = useState<string | null>(null);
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
  // A Task's sub-agent is one piece: the Task, the sub-agent's steps under it, and the Task's result as its answer.
  type Piece = { reply: number } | { run: number[] } | { task: number; run: number[] };
  const pieces = (t: Turn): Piece[] => {
    const out: Piece[] = [];
    for (const i of t.steps) {
      const s = all[i]!;
      const last = out[out.length - 1];
      if (s.task) out.push({ task: i, run: [] });
      else if (s.under && last && "task" in last && all[last.task]!.span === s.under) last.run.push(i);
      else if (s.kind === "assistant" && !s.tool) out.push({ reply: i });
      else {
        if (last && "run" in last && !("task" in last)) last.run.push(i);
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
      for (const p of pieces(t)) if ("run" in p && p.run.includes(i)) setOpened((o) => new Set(o).add("task" in p ? p.task : p.run[0]!));
    }
    linkStep(i + 1);
    setJump(`st-step-${i + 1}`);
  };
  const [landed, setLanded] = useState(false);
  if (linked && !landed && all.length >= linked) {
    setLanded(true);
    pick(linked - 1);
  }
  const toggle = (k: number) =>
    setOpened((o) => {
      const n = new Set(o);
      if (n.has(k)) n.delete(k);
      else n.add(k);
      return n;
    });
  const us = (ns: bigint) => Number(ns / 1000n);
  return (
    <>
      <div className="tr-card-head">
        <span className="tr-muted tr-small">{asked > 0 ? plural(asked, "turn") : ""}</span>
        {everyLo.length > 1 && (
          <button type="button" className="tr-link" onClick={() => setTurnOpen(new Map(everyLo.map((lo) => [lo, !allOpen])))}>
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
                          ) : "task" in p ? (
                            <div key={p.task} className="tr-sub" id={`st-step-${p.task + 1}`} data-task>
                              <div className="tr-who">
                                Task · {all[p.task]!.task!.description ?? all[p.task]!.task!.type}
                                {all[p.task]!.task!.description && all[p.task]!.task!.type && (
                                  <span className="tr-muted"> · {all[p.task]!.task!.type}</span>
                                )}
                              </div>
                              {all[p.task]!.task!.prompt && (
                                <div className="tr-ask">
                                  <UrlText text={all[p.task]!.task!.prompt!} />
                                </div>
                              )}
                              {p.run.length > 0 && (
                                <Steps
                                  idx={p.run}
                                  all={all}
                                  open={opened.has(p.task)}
                                  onToggle={() => toggle(p.task)}
                                  render={(i) => (
                                    <StepView key={i} s={all[i]!} n={i + 1} linked={linked === i + 1} onLink={linkStep} sel={sel} at={us(all[i]!.at)} />
                                  )}
                                />
                              )}
                              <div className="tr-who tr-who-claude">{all[p.task]!.kind === "error" ? "The sub-agent failed" : "The sub-agent's answer"}</div>
                              {all[p.task]!.result ? <Reply text={all[p.task]!.result!} /> : <p className="tr-muted tr-small">Its Task returned nothing.</p>}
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
    </>
  );
}
