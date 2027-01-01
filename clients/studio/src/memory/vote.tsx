import "./vote.css";
import { useEffect, useRef, useState } from "react";
import { call } from "./api";
import { errorText, setTransport, type Transport } from "../transport";
import type { Selection } from "./types";

/** Why an advice note didn't help, in a word: for how long a vote against it hides it from its giver. */
export type Because = "not_for_me" | "wrong" | "outdated";

/** How many said a memory helped and didn't, and the reader's own vote. */
export type Votes = {
  up: number;
  down: number;
  mine: "positive" | "negative" | "very_negative" | null;
  /** Of an advice note: why the reader's own vote is against it, and whether it hides the note from them now (one that
   * no longer does was given on a version written again since). */
  because?: Because;
  hidden?: boolean;
};

const NONE: Votes = { up: 0, down: 0, mine: null };

/** Each reason, as its giver picks it and as an admin reads it, and how long it hides the note. */
export const REASONS: { id: Because; pick: string; said: string; until: string }[] = [
  { id: "not_for_me", pick: "Doesn’t fit how I work", said: "Doesn’t fit how they work", until: "until you undo it" },
  { id: "wrong", pick: "It’s wrong", said: "It’s wrong", until: "until it is next edited" },
  { id: "outdated", pick: "Out of date", said: "Out of date", until: "until it is next edited" },
];

const against = (v: Votes) => v.mine === "negative" || v.mine === "very_negative";

/**
 * Whether a memory helped the reader, voted with `feedback_memory`: `target` is a fact's id, `skill:<key>` or
 * `advice:<key>`. Without `votes` it starts at none, as for a fact, whose votes no read lists. A vote given again is
 * taken back. One against an advice note hides it from the reader, and asks why. A host page outside
 * `MemoryStudio` passes its `transport`, as it does to `MemoryPlayground`.
 */
export function Vote({
  sel,
  target,
  votes,
  transport,
}: {
  sel: Selection;
  target: string;
  votes?: Votes;
  transport?: Transport;
}) {
  if (transport) setTransport(transport);
  const [v, setV] = useState(votes ?? NONE);
  const [err, setErr] = useState<string | null>(null);
  const [why, setWhy] = useState(false);
  const [busy, setBusy] = useState(false);
  useEffect(() => setV(votes ?? NONE), [votes]);
  const advice = target.startsWith("advice:");
  const send = async (signal: "positive" | "negative" | "none", because?: Because, reason?: string) => {
    const was = v;
    setV({
      up: v.up + (signal === "positive" ? 1 : 0) - (v.mine === "positive" ? 1 : 0),
      down: v.down + (signal === "negative" ? 1 : 0) - (against(v) ? 1 : 0),
      mine: signal === "none" ? null : signal,
      because,
      hidden: advice && signal === "negative",
    });
    setErr(null);
    setBusy(true);
    try {
      const r = await call<{
        result?: { isError?: boolean; content?: { text?: string }[] };
        error?: { message?: string };
      }>(sel, "mcp", {
        method: "tools/call",
        params: { name: "feedback_memory", arguments: { fact_id: target, signal, because, reason } },
      });
      if (r.error || r.result?.isError)
        throw new Error(r.error?.message ?? r.result?.content?.[0]?.text ?? "refused");
      return true;
    } catch (e) {
      setV(was);
      setErr(errorText(e));
      return false;
    } finally {
      setBusy(false);
    }
  };
  const press = async (signal: "positive" | "negative") => {
    const undo = signal === "positive" ? v.mine === "positive" : against(v);
    setWhy(false);
    // A vote whose note was written since hides nothing: pressed again, it is given on the note as it is now.
    const again = undo && signal === "negative" && advice && !v.hidden;
    if ((await send(undo && !again ? "none" : signal)) && advice && signal === "negative" && (!undo || again)) setWhy(true);
  };
  return (
    <span className="ap-vote-wrap">
      <span className="ap-vote" role="group" aria-label="Was this helpful?" title={err ?? undefined}>
        <span className="ap-muted">Helpful?</span>
        <button
          aria-pressed={v.mine === "positive"}
          className={v.mine === "positive" ? "on" : undefined}
          disabled={busy}
          onClick={() => press("positive")}
          aria-label={`Helpful (${v.up})`}
        >
          👍{v.up ? <small>{v.up}</small> : null}
        </button>
        <button
          aria-pressed={against(v)}
          className={against(v) ? "on bad" : undefined}
          disabled={busy}
          onClick={() => press("negative")}
          aria-label={`Not helpful (${v.down})`}
        >
          👎{v.down ? <small>{v.down}</small> : null}
        </button>
        {err && (
          <span className="ap-error ap-small" role="alert">
            {err}
          </span>
        )}
      </span>
      {advice && against(v) && (
        <Hidden
          v={v}
          own={target.startsWith("advice:mine:")}
          why={why}
          busy={busy}
          onWhy={setWhy}
          onSay={async (because, reason) => {
            if (await send("negative", because, reason)) setWhy(false);
          }}
        />
      )}
    </span>
  );
}

/** What a vote against an advice note did, and the question why. `own`: the reader's own note, which no admin sees. */
function Hidden({
  v,
  own,
  why,
  busy,
  onWhy,
  onSay,
}: {
  v: Votes;
  own: boolean;
  why: boolean;
  busy: boolean;
  onWhy: (open: boolean) => void;
  onSay: (because: Because, reason?: string) => void;
}) {
  const [because, setBecause] = useState<Because | undefined>(v.because);
  const [text, setText] = useState("");
  const first = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    if (why) first.current?.focus();
  }, [why]);
  if (!v.hidden)
    return (
      <span className="ap-vote-said" role="status">
        It changed since you voted against it, so your agents get it again. Press 👎 to hide this version too.
      </span>
    );
  if (!why)
    return (
      <span className="ap-vote-said" role="status">
        Hidden for you {REASONS.find((r) => r.id === v.because)?.until ?? "until you undo it"}.{" "}
        <button type="button" className="link" onClick={() => onWhy(true)}>
          {v.because ? "Change reason" : "Say why"}
        </button>
      </span>
    );
  return (
    <form
      className="ap-vote-why"
      aria-label="Why it didn’t help"
      onSubmit={(e) => {
        e.preventDefault();
        if (because) onSay(because, text.trim() || undefined);
      }}
      onKeyDown={(e) => e.key === "Escape" && onWhy(false)}
    >
      <span>Hidden for you. Why?{own ? "" : " An admin will see your reason, not your name."}</span>
      <span className="ap-vote-picks">
        {REASONS.map((r, i) => (
          <button
            key={r.id}
            ref={i === 0 ? first : undefined}
            type="button"
            aria-pressed={because === r.id}
            title={`Hidden ${r.until}`}
            onClick={() => setBecause(r.id)}
          >
            {r.pick}
          </button>
        ))}
      </span>
      <input
        value={text}
        maxLength={500}
        onChange={(e) => setText(e.target.value)}
        placeholder="Anything to add (optional)"
        aria-label="Anything to add"
      />
      <span className="ap-vote-acts">
        <button type="button" className="link" onClick={() => onWhy(false)}>
          Skip
        </button>
        <button type="submit" className="btn" disabled={!because || busy}>
          {busy ? "Sending…" : "Send"}
        </button>
      </span>
    </form>
  );
}
