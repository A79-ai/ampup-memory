// The Replay tab of a model call's drawer (and the ↻ on its row, which opens it): the call's messages, model and
// parameters as its span carries them, to edit, run again through the host's `trace_replay` (memstore's
// `/traces/replay`, on a model the engine offers), and the new reply beside the original with its tokens, latency and
// cost. Nothing is kept: a run is the panel's until it is closed.
import "./trace-replay.css";
import { useContext, useEffect, useState } from "react";
import { call } from "../memory/api";
import { errorText, transport } from "../transport";
import { ListsSel } from "./traceListsUi";
import { MdText } from "./traceSpans";
import {
  compared,
  draftOf,
  draftProblem,
  figuresOf,
  isOpened,
  isRun,
  openBody,
  runBody,
  unchanged,
  type ReplayDraft,
  type ReplayFigures,
  type ReplayMessage,
  type ReplayOpened,
  type ReplayRun,
} from "./traceReplay";

/** Whether the host replays model calls (`traceReplay`). */
export const canReplay = () => transport().capabilities.traceReplay === true;

/** The Replay tab: the panel where the host replays, else a line that says it doesn't. */
export function ReplayBody({ traceId, spanId }: { traceId: string; spanId: string }) {
  const sel = useContext(ListsSel);
  if (!sel || !canReplay())
    return (
      <div className="trp-none" data-replay="unavailable">
        <div className="tv-lb">Replay not available</div>
        <p className="tr-muted tr-small">
          This host doesn't replay model calls: open the trace where the memory is served to ask this call again.
        </p>
      </div>
    );
  return <ReplayPanel key={`${traceId}:${spanId}`} sel={sel} traceId={traceId} spanId={spanId} />;
}

const ROLES: ReplayMessage["role"][] = ["system", "user", "assistant"];

function ReplayPanel({ sel, traceId, spanId }: { sel: NonNullable<React.ContextType<typeof ListsSel>>; traceId: string; spanId: string }) {
  const [opened, setOpened] = useState<ReplayOpened | null>(null);
  const [openError, setOpenError] = useState<string>("");
  // The engine answered, but not as one that replays: an engine from before replay.
  const [unanswered, setUnanswered] = useState(false);
  const [draft, setDraft] = useState<ReplayDraft | null>(null);
  const [running, setRunning] = useState(false);
  const [run, setRun] = useState<ReplayRun | null>(null);
  const [runError, setRunError] = useState("");

  useEffect(() => {
    let live = true;
    call<ReplayOpened>(sel, "trace_replay", openBody(traceId, spanId)).then(
      (o) => {
        if (!live) return;
        if (!isOpened(o)) return setUnanswered(true);
        setOpened(o);
        setDraft(draftOf(o));
      },
      (e: unknown) => live && setOpenError(errorText(e)),
    );
    return () => {
      live = false;
    };
  }, [traceId, spanId]);

  if (unanswered)
    return (
      <div className="trp-none" data-replay="unavailable">
        <div className="tv-lb">Replay not available</div>
        <p className="tr-muted tr-small">This memory's engine doesn't replay model calls yet.</p>
      </div>
    );
  if (openError)
    return (
      <div className="trp-none" data-replay="refused">
        <div className="tv-lb">Replay</div>
        <p className="tr-small tv-bad">{openError}</p>
      </div>
    );
  if (!opened || !draft) return <p className="tr-muted tr-small">Reading the call…</p>;

  const problem = draftProblem(draft, opened.limits);
  const set = (d: Partial<ReplayDraft>) => setDraft({ ...draft, ...d });
  const setMessage = (i: number, m: Partial<ReplayMessage>) =>
    set({ messages: draft.messages.map((x, j) => (j === i ? { ...x, ...m } : x)) });
  const go = () => {
    setRunning(true);
    setRunError("");
    call<ReplayRun>(sel, "trace_replay", runBody(traceId, spanId, draft)).then(
      (r) => {
        if (isRun(r)) setRun(r);
        else setRunError("The engine answered without a reply: it doesn't replay model calls yet.");
        setRunning(false);
      },
      (e: unknown) => {
        setRunError(errorText(e));
        setRunning(false);
      },
    );
  };
  const chars = draft.messages.reduce((n, m) => n + [...m.content].length, 0);
  const noModels = opened.models.length === 0;

  return (
    <div className="trp" data-replay="open">
      <div className="trp-settings">
        <label className="tf-label">
          Model
          <select className="tf-input" value={draft.model} disabled={noModels} onChange={(e) => set({ model: e.target.value })} data-replay-model>
            {noModels && <option value="">None offered</option>}
            {opened.models.map((o) => (
              <option key={o.model} value={o.model}>
                {o.model}
                {o.model === opened.model ? " (the call's)" : ""}
              </option>
            ))}
          </select>
        </label>
        <label className="tf-label trp-num">
          Temperature
          <input
            className="tf-input"
            inputMode="decimal"
            placeholder="model's own"
            value={draft.temperature}
            onChange={(e) => set({ temperature: e.target.value })}
            data-replay-temperature
          />
        </label>
        <label className="tf-label trp-num">
          Max tokens
          <input
            className="tf-input"
            inputMode="numeric"
            placeholder={`up to ${opened.limits.max_tokens.toLocaleString()}`}
            value={draft.maxTokens}
            onChange={(e) => set({ maxTokens: e.target.value })}
            data-replay-max-tokens
          />
        </label>
      </div>
      {noModels && (
        <p className="tr-small tv-bad" role="status">
          No model is configured on this server to replay on.
        </p>
      )}
      {opened.model && !opened.models.some((o) => o.model === opened.model) && !noModels && (
        <p className="tr-muted tr-small">
          The call ran on {opened.model}, which this server doesn't offer: it is asked on {draft.model} unless you pick another.
        </p>
      )}
      <div className="tv-lb">
        Messages · {draft.messages.length} · {chars.toLocaleString()} characters
      </div>
      <ol className="trp-msgs">
        {draft.messages.map((m, i) => (
          <li key={i} className={`trp-msg trp-${m.role}`} data-replay-message={i}>
            <div className="trp-msg-head">
              <select className="tf-input trp-role" value={m.role} aria-label={`Message ${i + 1}'s role`} onChange={(e) => setMessage(i, { role: e.target.value as ReplayMessage["role"] })}>
                {ROLES.map((r) => (
                  <option key={r} value={r}>
                    {r}
                  </option>
                ))}
              </select>
              <button type="button" className="tv-lk" aria-label={`Remove message ${i + 1}`} onClick={() => set({ messages: draft.messages.filter((_, j) => j !== i) })}>
                Remove
              </button>
            </div>
            <textarea
              className="tf-input trp-text"
              rows={Math.min(12, Math.max(2, m.content.split("\n").length))}
              value={m.content}
              aria-label={`Message ${i + 1}`}
              onChange={(e) => setMessage(i, { content: e.target.value })}
            />
          </li>
        ))}
      </ol>
      <div className="tf-bar">
        <button type="button" className="tv-f" onClick={() => set({ messages: [...draft.messages, { role: "user", content: "" }] })}>
          + Message
        </button>
        <button type="button" className="tv-f" disabled={unchanged(draft, opened)} onClick={() => setDraft(draftOf(opened))}>
          Reset to the span's
        </button>
        <span className="trp-grow" />
        {problem && <span className="tr-small tr-muted">{problem}</span>}
        <button type="button" className="tv-f on trp-run" disabled={!!problem || running} onClick={go} data-replay-run>
          {running ? "Running…" : run ? "Run again" : "Run"}
        </button>
      </div>
      {runError && (
        <div className="tv-errbox" role="alert" data-replay-error>
          <div className="tv-lb tv-bad">The replay failed</div>
          <div>{runError}</div>
        </div>
      )}
      <div className="trp-cols">
        <Side label="Original" f={opened.original} note={opened.original.failed ? "the call failed" : undefined} />
        {run ? (
          <Side
            label="Replay"
            f={run}
            note={[
              run.model !== run.asked_model ? `asked ${run.asked_model}` : "",
              run.temperature_dropped ? "the model takes no temperature: asked without one" : "",
            ]
              .filter(Boolean)
              .join(" · ")}
            replay
          />
        ) : (
          <div className="trp-side trp-empty">
            <div className="tv-lb">Replay</div>
            <p className="tr-muted tr-small">{running ? "Asking the model…" : "Run it to see the new reply here, beside the original."}</p>
          </div>
        )}
      </div>
      {run && compared(run.original, run).length > 0 && (
        <p className="tr-small tr-muted" data-replay-compared>
          Against the original: {compared(run.original, run).join(" · ")}
        </p>
      )}
      <p className="tr-small tr-muted">
        Asked on this server's own model account, counted against the org's model allowance; nothing is kept. Tool calls are sent as their text, and no tools are offered.
      </p>
    </div>
  );
}

function Side({ label, f, note, replay = false }: { label: string; f: ReplayFigures; note?: string; replay?: boolean }) {
  return (
    <div className={`trp-side${replay ? " trp-new" : ""}`} data-replay-side={label.toLowerCase()}>
      <div className="tv-lb">{label}</div>
      <div className="tv-chips">
        {figuresOf(f).map((c) => (
          <span key={c} className="tv-c">
            {c}
          </span>
        ))}
      </div>
      {note && <div className="tr-small tr-muted">{note}</div>}
      {f.reply ? <MdText text={f.reply} className="trp-reply" /> : <p className="tv-unsent">no reply</p>}
    </div>
  );
}
