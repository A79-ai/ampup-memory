// Send to agent: one trace or several, handed to a coding agent (Claude Code or Codex) to find the cause and fix it.
// Always the whole trace, never one span: a model call alone doesn't say which workflow it was part of. Nothing is
// analysed ahead of time; the prompt is put together when someone asks, from what the page already read.
import "./send-agent.css";
import { useEffect, useRef, useState } from "react";
import { useSaved } from "../memory/saved";
import type { TraceModel } from "./traceModel";
import type { TRow } from "./traceTable";

/** What the prompt says of one trace. */
export type TraceBrief = {
  link: string;
  title: string;
  /** The workflow: its root span's name, and the service that sent it. */
  workflow?: string;
  service?: string;
  models: string[];
  input: number | null;
  output: number | null;
  cost: number | null;
  ms: number | null;
  /** How it went, as the list says it ("Failed", "1 error, recovered"); none where it went fine. */
  status?: string;
  /** Its failed spans: name, error type and message. */
  failed: { span: string; type?: string; message?: string }[];
};

export type Agent = "claude" | "codex";
const AGENTS: [Agent, string, string][] = [
  ["claude", "Claude Code", "claude"],
  ["codex", "Codex", "codex"],
];

const traceLink = (entry: string) => `${location.origin}${location.pathname}#/conversation/${entry}`;
const n = (v: number) => v.toLocaleString();
const money = (v: number) => (v < 0.01 ? "<$0.01" : `$${v.toFixed(2)}`);
const secs = (ms: number) => (ms < 1000 ? `${Math.round(ms)}ms` : ms < 60_000 ? `${(ms / 1000).toFixed(1)}s` : `${Math.round(ms / 60_000)}m`);

/** A trace's brief from the trace the page read: its spans, its failures with their messages. */
export function briefOfModel(m: TraceModel, title: string): TraceBrief {
  const s = m.sum;
  return {
    link: traceLink(`otel:${m.traceId}`),
    title,
    workflow: m.root?.name,
    service: s.services[0],
    models: s.models,
    input: s.inputTokens,
    output: s.outputTokens,
    cost: s.cost || null,
    ms: Number((m.t1 - m.t0) / 1_000_000n),
    status: m.failed.length ? (m.rootFailed ? "Failed" : "Errors, recovered") : undefined,
    failed: m.failed.map((f) => ({ span: f.label || f.span?.name || "span", type: f.errorType, message: f.span?.error })),
  };
}

/** A ticked row's brief: what the list knows of it (the agent opens the link for the spans). */
export function briefOfRow(r: TRow): TraceBrief {
  return {
    link: traceLink(r.key),
    title: r.name,
    service: r.person,
    models: r.models,
    input: r.input,
    output: r.output,
    cost: r.cost,
    ms: r.ms,
    status: r.status.tone === "bad" || r.status.tone === "warn" ? r.status.text : undefined,
    failed: [],
  };
}

function describe(b: TraceBrief, i?: number): string {
  const lines = [`${i != null ? `${i + 1}. ` : ""}${b.title}`];
  const at = i != null ? "   " : "";
  lines.push(`${at}Trace: ${b.link}`);
  if (b.workflow) lines.push(`${at}Workflow: ${b.workflow}${b.service ? ` (${b.service})` : ""}`);
  else if (b.service) lines.push(`${at}Service: ${b.service}`);
  const use = [
    b.models.length ? `model ${b.models.join(", ")}` : "",
    b.input != null ? `${n(b.input)} tokens in, ${n(b.output ?? 0)} out` : "",
    b.cost ? money(b.cost) : "",
    b.ms != null ? secs(b.ms) : "",
  ].filter(Boolean);
  if (use.length) lines.push(`${at}Used: ${use.join(" · ")}`);
  if (b.status) lines.push(`${at}Status: ${b.status}`);
  // The same span failing the same way, said once with how many times.
  const seen = new Map<string, number>();
  for (const f of b.failed) {
    const k = `${f.span}${f.type ? ` (${f.type})` : ""}${f.message && f.message !== "error" ? `: ${f.message}` : ""}`;
    seen.set(k, (seen.get(k) ?? 0) + 1);
  }
  const said = [...seen];
  for (const [k, times] of said.slice(0, 5)) lines.push(`${at}Failed span: ${k}${times > 1 ? ` (×${times})` : ""}`);
  if (said.length > 5) lines.push(`${at}…and ${said.length - 5} more failed spans`);
  return lines.join("\n");
}

/** The prompt for the agent: what happened, where to look, what to do. */
export function promptOf(briefs: TraceBrief[]): string {
  const failing = briefs.some((b) => b.status);
  const stopped = briefs.some((b) => b.status === "Failed" || b.status?.startsWith("Failed"));
  const one = briefs.length === 1;
  const went = stopped ? "failed" : "had steps that failed";
  const ask = failing
    ? one
      ? `This trace from our agent app ${went}. Open the trace, find the cause in our code, and fix it.`
      : `These ${briefs.length} traces from our agent app ${went}. Open each trace, find what they have in common, and fix the cause in our code.`
    : one
      ? "Look at this trace from our agent app. Check whether it does more work, uses a more expensive model, or spends more tokens than it needs to, and fix what you find in our code."
      : `Look at these ${briefs.length} traces from our agent app. Check whether they do more work, use a more expensive model, or spend more tokens than they need to, and fix what you find in our code.`;
  const body = one ? describe(briefs[0]!) : briefs.map((b, i) => describe(b, i)).join("\n\n");
  return `${ask}\n\n${body}\n\nStart from the workflow named above. Explain the cause before you change anything, keep the fix small, and add a test that would have caught it.`;
}

/** The prompt as a command to paste into a terminal, quoted for a POSIX shell. */
export const commandOf = (agent: Agent, prompt: string) => `${agent} '${prompt.replace(/'/g, `'\\''`)}'`;

/** The dialog: the prompt to read and copy, as it is or as a command for the agent picked. */
export function SendToAgent({ briefs, agent: first = "claude", onClose }: { briefs: TraceBrief[]; agent?: Agent; onClose: () => void }) {
  const box = useRef<HTMLDialogElement>(null);
  const [agent, setAgent] = useState<Agent>(first);
  const [said, setSaid] = useState("");
  const prompt = promptOf(briefs);
  useEffect(() => {
    const d = box.current;
    if (d && !d.open) d.showModal();
  }, []);
  useEffect(() => {
    if (!said) return;
    const t = setTimeout(() => setSaid(""), 2400);
    return () => clearTimeout(t);
  }, [said]);
  const copy = (text: string, what: string) =>
    void navigator.clipboard.writeText(text).then(
      () => setSaid(`${what} copied.`),
      () => setSaid("The browser refused to copy."),
    );
  const name = AGENTS.find(([a]) => a === agent)![1];
  const failing = briefs.some((b) => b.status);
  return (
    <dialog ref={box} className="sa" aria-labelledby="sa-h" onClose={onClose} onCancel={onClose}>
      <form method="dialog" className="sa-in">
        <header className="sa-head">
          <h2 id="sa-h">{failing ? "Fix with an agent" : "Send to an agent"}</h2>
          <p className="sa-lede">
            {briefs.length === 1 ? "The whole trace" : `${briefs.length} traces`}, its links and what went wrong, as a prompt for your coding agent.
            Paste it where the agent runs in your repository.
          </p>
        </header>
        <div className="sa-agents" role="radiogroup" aria-label="Agent">
          {AGENTS.map(([a, label]) => (
            <button key={a} type="button" role="radio" aria-checked={agent === a} className={`sa-agent${agent === a ? " on" : ""}`} onClick={() => setAgent(a)}>
              {label}
            </button>
          ))}
        </div>
        <label className="sa-label" htmlFor="sa-prompt">
          Prompt
        </label>
        <textarea id="sa-prompt" className="sa-prompt" readOnly value={prompt} rows={Math.min(16, prompt.split("\n").length + 1)} />
        <footer className="sa-foot">
          <span className="sa-said" role="status">
            {said}
          </span>
          <button type="submit" className="ap-btn2">
            Close
          </button>
          <button type="button" className="ap-btn2" onClick={() => copy(commandOf(agent, prompt), "Command")}>
            Copy as <code>{agent}</code> command
          </button>
          <button type="button" className="sa-btn" onClick={() => copy(prompt, `Prompt for ${name}`)}>
            Copy prompt
          </button>
        </footer>
      </form>
    </dialog>
  );
}

/** Over a trace that failed: which span, its error, and the way to hand it to an agent. */
export function FixBanner({ brief, onFix }: { brief: TraceBrief; onFix: (agent: Agent) => void }) {
  const f = brief.failed[0];
  if (!f) return null;
  const more = brief.failed.length - 1;
  return (
    <section className="sa-banner" role="alert" aria-label="This trace failed">
      <svg className="sa-banner-i" width="16" height="16" viewBox="0 0 16 16" aria-hidden>
        <circle cx="8" cy="8" r="6.5" fill="none" stroke="currentColor" strokeWidth="1.5" />
        <path d="M8 4.6v4.2" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" />
        <circle cx="8" cy="11.2" r="0.95" fill="currentColor" />
      </svg>
      <div className="sa-banner-t">
        <p className="sa-banner-h">
          <strong>{f.span}</strong> failed
          {more > 0 && <span className="sa-banner-more">, and {more} more {more === 1 ? "step" : "steps"}</span>}
          {brief.status === "Failed" ? ". The run stopped." : ". The run carried on."}
        </p>
        {(f.message && f.message !== "error") || f.type ? <p className="sa-banner-m">{f.message && f.message !== "error" ? f.message : f.type}</p> : null}
      </div>
      <div className="sa-banner-acts">
        <button type="button" className="sa-btn" onClick={() => onFix("claude")}>
          Fix with Claude
        </button>
        <button type="button" className="ap-btn2" onClick={() => onFix("codex")}>
          Fix with Codex
        </button>
      </div>
    </section>
  );
}

/** A session's brief, from what its page read: no failed spans to name, its link carries the transcript. */
export function briefOfSession(b: Omit<TraceBrief, "link" | "failed"> & { id: string }): TraceBrief {
  const { id, ...rest } = b;
  return { ...rest, link: traceLink(id), failed: [] };
}

/** Over a session that went wrong or whose tools failed: what happened, and the way to hand it to an agent. */
export function FixStrip({ brief, said, detail }: { brief: TraceBrief; said: string; detail?: string }) {
  const [sending, setSending] = useState<Agent | null>(null);
  // An agent is sent the trace's link: a saved page has none to give.
  if (useSaved()) return null;
  return (
    <section className="sa-banner sa-strip" role="status" aria-label="Fix this session">
      <svg className="sa-banner-i" width="16" height="16" viewBox="0 0 16 16" aria-hidden>
        <circle cx="8" cy="8" r="6.5" fill="none" stroke="currentColor" strokeWidth="1.5" />
        <path d="M8 4.6v4.2" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" />
        <circle cx="8" cy="11.2" r="0.95" fill="currentColor" />
      </svg>
      <div className="sa-banner-t">
        <p className="sa-banner-h">{said}</p>
        {detail && <p className="sa-banner-m">{detail}</p>}
      </div>
      <div className="sa-banner-acts">
        <button type="button" className="sa-btn" onClick={() => setSending("claude")}>
          Fix with Claude
        </button>
        <button type="button" className="ap-btn2" onClick={() => setSending("codex")}>
          Fix with Codex
        </button>
      </div>
      {sending && <SendToAgent briefs={[brief]} agent={sending} onClose={() => setSending(null)} />}
    </section>
  );
}
