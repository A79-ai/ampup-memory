import { useEffect, useState, type ReactNode } from "react";
import { call } from "../memory/api";
import { errorText } from "../transport";
import type { Selection } from "../memory/types";

/** An org admin's word on how a session went: good or bad, and why (`review_conversation`). The reasons people give
 * are what context proposals are built from, so a wrong mark with a reason can change the org's or team's context
 * once an admin approves it. Shown to those who may decide the org's context; to anyone else, nothing. */
export function Judge(props: {
  sel: Selection;
  id: string;
  reward?: number | null;
  card?: boolean;
  /** Whether a reviewer has already marked it: the button says so. */
  reviewed?: boolean;
  /** Told what was saved, so the page shows it at once. */
  onSaved?: (reward: 1 | -1, why: string) => void;
}) {
  const body = <JudgeBody {...props} heading={!!props.card} />;
  return props.card ? <JudgeCard>{body}</JudgeCard> : body;
}

/** Its own card, where the trace has no "How it went" one; empty for those who may not mark it. */
function JudgeCard({ children }: { children: ReactNode }) {
  return <div className="tr-judge-card">{children}</div>;
}

function JudgeBody({
  sel,
  id,
  reward,
  heading,
  reviewed,
  onSaved,
}: {
  sel: Selection;
  id: string;
  reward?: number | null;
  heading?: boolean;
  reviewed?: boolean;
  onSaved?: (reward: 1 | -1, why: string) => void;
}) {
  const [may, setMay] = useState(false);
  const [org, setOrg] = useState(sel.org);
  const [open, setOpen] = useState(false);
  const [pick, setPick] = useState<1 | -1 | null>(null);
  const [why, setWhy] = useState("");
  const [busy, setBusy] = useState(false);
  const [said, setSaid] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    let live = true;
    call<{ may_edit?: boolean; may_edit_team?: boolean; org?: string }>(
      sel,
      "browse",
      {
        op: "context",
      },
    ).then(
      (v) =>
        // A team trace is marked by an admin in the team; one who only reads the team is refused there.
        live &&
        (setMay(!!(sel.team ? v.may_edit_team : v.may_edit)),
        setOrg(v.org || sel.org)),
      () => live && setMay(false),
    );
    return () => {
      live = false;
    };
  }, [sel.org, sel.team]);
  if (!may) return null;
  const save = async () => {
    if (pick == null) return;
    setBusy(true);
    setError(null);
    try {
      await call(sel, "admin", {
        org,
        ...(sel.team ? { team: sel.team } : {}),
        op: "review_conversation",
        id,
        reward: pick,
        ...(why.trim() ? { reason: why.trim() } : {}),
      });
      if (onSaved) onSaved(pick, why.trim());
      else setSaid(pick > 0 ? "Marked as went well." : "Marked as went wrong.");
      setOpen(false);
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  };
  const title = heading ? <h2>How it went</h2> : null;
  if (!open)
    return (
      <div className="tr-judge">
        {title}
        {said && <span className="tr-muted tr-small">{said} </span>}
        <button
          className="btn"
          onClick={() => (
            setOpen(true), setPick(reward != null && reward < 0 ? -1 : null)
          )}
        >
          {reviewed ? "Change again" : reward != null || said ? "Change how it went" : "Mark how it went"}
        </button>
      </div>
    );
  return (
    <div className="tr-judge tr-judge-open">
      {title}
      <div
        className="tr-judge-picks"
        role="radiogroup"
        aria-label="How it went"
      >
        {([1, -1] as const).map((r) => (
          <button
            key={r}
            role="radio"
            aria-checked={pick === r}
            className={`btn${pick === r ? " btn-primary" : ""}`}
            onClick={() => setPick(r)}
          >
            {r > 0 ? "Went well" : "Went wrong"}
          </button>
        ))}
      </div>
      <label className="tr-small tr-muted" htmlFor={`why-${id}`}>
        Why? Say what it should have done. Reasons like this can suggest a
        change to the context, for an admin to approve.
      </label>
      <textarea
        id={`why-${id}`}
        className="tr-judge-why"
        rows={3}
        value={why}
        onChange={(e) => setWhy(e.target.value)}
        placeholder="e.g. It closed the ticket, but a ticket is resolved only once the customer confirms the fix."
      />
      {error && (
        <p className="tr-text" style={{ color: "var(--error)" }}>
          {error}
        </p>
      )}
      <div className="tr-judge-picks">
        <button className="btn" disabled={busy} onClick={() => setOpen(false)}>
          Cancel
        </button>
        <button
          className="btn btn-primary"
          disabled={busy || pick == null || (pick < 0 && !why.trim())}
          onClick={save}
        >
          Save
        </button>
      </div>
    </div>
  );
}
