import "./vote.css";
import { useEffect, useState } from "react";
import { call } from "./api";
import { errorText, setTransport, type Transport } from "../transport";
import type { Selection } from "./types";

/** How many said a memory helped and didn't, and the reader's own vote. */
export type Votes = {
  up: number;
  down: number;
  mine: "positive" | "negative" | "very_negative" | null;
};

const NONE: Votes = { up: 0, down: 0, mine: null };

/**
 * Whether a memory helped the reader, voted with `feedback_memory`: `target` is a fact's id, `skill:<key>` or
 * `advice:<key>`. Without `votes` it starts at none, as for a fact, whose votes no read lists. A host page outside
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
  useEffect(() => setV(votes ?? NONE), [votes]);
  const vote = async (signal: "positive" | "negative") => {
    if (v.mine === signal) return;
    const was = v;
    setV({
      up: v.up + (signal === "positive" ? 1 : 0) - (v.mine === "positive" ? 1 : 0),
      down: v.down + (signal === "negative" ? 1 : 0) - (v.mine === "negative" ? 1 : 0),
      mine: signal,
    });
    setErr(null);
    try {
      const r = await call<{
        result?: { isError?: boolean; content?: { text?: string }[] };
        error?: { message?: string };
      }>(sel, "mcp", {
        method: "tools/call",
        params: { name: "feedback_memory", arguments: { fact_id: target, signal } },
      });
      if (r.error || r.result?.isError)
        throw new Error(r.error?.message ?? r.result?.content?.[0]?.text ?? "refused");
    } catch (e) {
      setV(was);
      setErr(errorText(e));
    }
  };
  return (
    <span className="ap-vote" role="group" aria-label="Was this helpful?" title={err ?? undefined}>
      <span className="ap-muted">Helpful?</span>
      <button
        aria-pressed={v.mine === "positive"}
        className={v.mine === "positive" ? "on" : undefined}
        onClick={() => vote("positive")}
        aria-label={`Helpful (${v.up})`}
      >
        👍{v.up ? <small>{v.up}</small> : null}
      </button>
      <button
        aria-pressed={v.mine === "negative"}
        className={v.mine === "negative" ? "on bad" : undefined}
        onClick={() => vote("negative")}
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
  );
}
