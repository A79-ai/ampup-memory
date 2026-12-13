// Feedback where a trace is read: Good / Bad / a note on a span's drawer, a trace's header and a session's page,
// Right / Wrong on a fact check's row (Wrong asks which verdict it should have been), and what was said shown back
// with who said it and when. A reader changes or withdraws their own. Reads go through `/browse` (`otel_feedback`,
// `otel_feedback_traces`), which answers only with what the reader may read; a write through the host's
// `trace_feedback` (memstore's `/traces/feedback`), where the host has one.
import { useCallback, useEffect, useState } from "react";
import { browse, call } from "../memory/api";
import { errorText, transport } from "../transport";
import type { Selection } from "../memory/types";
import {
  VERDICTS,
  feedbackBody,
  mineOf,
  recordsOn,
  saidOf,
  verdictLabel,
  type FeedbackAnswer,
  type FeedbackRecord,
  type FeedbackTarget,
  type FeedbackTracesAnswer,
} from "./traceFeedback";

/** A trace's or a session's feedback as its page holds it: what was read, and how to give some. */
export interface Feedback {
  records: FeedbackRecord[];
  /** Whether the host gives feedback at all: without, what was given is only shown. */
  canGive: boolean;
  /** Gives the reader's say on `target`, or takes it back, then reads the records again. Rejects with the refusal. */
  give: (target: FeedbackTarget, say: { value: string; note?: string } | "withdraw") => Promise<void>;
}

const NONE: FeedbackRecord[] = [];

/** The feedback on one trace and its spans (`{trace_id}`) or on one session (`{conversation_id, service?}`). A
 * server from before feedback answers nothing: no records, and nothing to give them by. `onGiven`: told after each
 * say given or taken back, with what was said. */
export function useFeedback(
  sel: Selection,
  scope: FeedbackTarget | null,
  onGiven?: (target: FeedbackTarget, say: { value: string; note?: string } | "withdraw") => void,
): Feedback {
  const key = JSON.stringify([sel.org, sel.team, sel.branch, scope]);
  const [got, setGot] = useState<{ key: string; a?: FeedbackAnswer; ok: boolean } | null>(null);
  const read = useCallback(() => {
    if (!scope) return Promise.resolve();
    return browse<FeedbackAnswer>({ op: "otel_feedback", ...scope }, sel).then(
      (a) => setGot({ key, a, ok: true }),
      () => setGot((was) => (was?.key === key ? was : { key, ok: false })),
    );
  }, [key]);
  useEffect(() => {
    void read();
  }, [read]);
  const mine = got?.key === key ? got : null;
  return {
    records: mine?.a?.records ?? NONE,
    canGive: !!mine?.ok && transport().capabilities.traceFeedback === true,
    give: async (target, say) => {
      await call(sel, "trace_feedback", feedbackBody(target, say));
      await read();
      onGiven?.(target, say);
    },
  };
}

/** Which traces and sessions were given feedback over the list's window (`otel_feedback_traces`, 30 days at most):
 * what the list's rows and its Feedback filter read. None from a server that doesn't answer it. */
export function useFeedbackTraces(sel: Selection, on: boolean, days: number): FeedbackTracesAnswer | undefined {
  const d = Math.max(1, Math.min(days, 30));
  const key = `${JSON.stringify([sel.org, sel.team, sel.branch])}:${d}`;
  const [got, setGot] = useState<{ key: string; a?: FeedbackTracesAnswer } | null>(null);
  useEffect(() => {
    if (!on) return;
    let live = true;
    browse<FeedbackTracesAnswer>({ op: "otel_feedback_traces", days: d }, sel).then(
      (a) => live && setGot({ key, a }),
      () => live && setGot({ key }),
    );
    return () => {
      live = false;
    };
  }, [key, on]);
  return got?.key === key ? got.a : undefined;
}

/** How long ago a record was given: "just now", "4 min ago", "3 h ago", then its day. */
export function agoOf(at: string, now = Date.now()): string {
  const ms = now - Date.parse(at);
  if (!Number.isFinite(ms)) return "";
  if (ms < 60_000) return "just now";
  if (ms < 3_600_000) return `${Math.floor(ms / 60_000)} min ago`;
  if (ms < 86_400_000) return `${Math.floor(ms / 3_600_000)} h ago`;
  return new Date(at).toLocaleDateString(undefined, { month: "short", day: "numeric" });
}

/** Who a record is by, as its line says: "you", an application's user, or its author. */
const byOf = (r: FeedbackRecord) => (r.mine ? "you" : r.user ? `${r.user} (via ${r.author})` : r.author);

/** A value as a pill: good in green, bad or a corrected verdict in red. */
export function SaidPill({ r }: { r: Pick<FeedbackRecord, "value"> }) {
  const s = saidOf(r);
  return <span className={`tf-said tf-said-${s.tone}`}>{s.text}</span>;
}

/** The records on one target, one a line: what was said, its note, who and when; the reader's own with Withdraw. */
export function FeedbackList({ fb, target, records }: { fb: Feedback; target: FeedbackTarget; records: FeedbackRecord[] }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  if (!records.length) return null;
  const withdraw = () => {
    setBusy(true);
    setError("");
    fb.give(target, "withdraw").then(
      () => setBusy(false),
      (e: unknown) => {
        setBusy(false);
        setError(errorText(e));
      },
    );
  };
  return (
    <ul className="tf-list" aria-label="Feedback">
      {records.map((r, i) => (
        <li key={`${r.author}:${r.user ?? ""}:${i}`} className="tf-rec" data-feedback={r.value} data-mine={r.mine || undefined}>
          <SaidPill r={r} />
          <span className="tf-note">{r.note ?? ""}</span>
          <span className="tf-by" title={new Date(r.at).toLocaleString()}>
            {byOf(r)} · {agoOf(r.at)}
          </span>
          {r.mine && fb.canGive && (
            <button type="button" className="tv-lk" disabled={busy} onClick={withdraw}>
              Withdraw
            </button>
          )}
        </li>
      ))}
      {error && (
        <li className="tv-bad tr-small" role="alert">
          {error}
        </li>
      )}
    </ul>
  );
}

/** Good / Bad / Add a note for a span, a trace or a session, with what was said of it under them. The reader's own
 * say shows pressed: the other one changes it, and a note goes with either. */
export function FeedbackBar({ fb, target, what }: { fb: Feedback; target: FeedbackTarget; what: string }) {
  const records = recordsOn(fb.records, target);
  const mine = mineOf(records);
  const [noting, setNoting] = useState(false);
  const [value, setValue] = useState<string>("");
  const [note, setNote] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const send = (say: { value: string; note?: string }) => {
    setBusy(true);
    setError("");
    fb.give(target, say).then(
      () => {
        setBusy(false);
        setNoting(false);
      },
      (e: unknown) => {
        setBusy(false);
        setError(errorText(e));
      },
    );
  };
  const openNote = () => {
    setValue(mine && (mine.value === "good" || mine.value === "bad") ? mine.value : "");
    setNote(mine?.note ?? "");
    setNoting(true);
  };
  if (!fb.canGive && !records.length) return null;
  const pick = (v: "good" | "bad", label: string) => (
    <button
      type="button"
      className={`tv-f tf-b tf-b-${v}${mine?.value === v ? " on" : ""}`}
      aria-pressed={mine?.value === v}
      disabled={busy}
      title={mine?.value === v ? `You marked this ${what} ${v}` : `Mark this ${what} ${v}`}
      onClick={() => mine?.value !== v && send({ value: v, note: mine?.note })}
    >
      {label}
    </button>
  );
  return (
    <div className="tf" data-feedback-on={"conversation_id" in target ? "session" : target.span_id ? "span" : "trace"}>
      {fb.canGive && (
        <div className="tf-bar" role="group" aria-label={`Feedback on this ${what}`}>
          <span className="tv-lb tf-lb">Feedback</span>
          {pick("good", "Good")}
          {pick("bad", "Bad")}
          <button type="button" className="tv-f tf-b" aria-expanded={noting} disabled={busy} onClick={() => (noting ? setNoting(false) : openNote())}>
            {mine?.note ? "Edit note" : "Add a note"}
          </button>
        </div>
      )}
      {noting && (
        <form
          className="tf-form"
          onSubmit={(e) => {
            e.preventDefault();
            if (value) send({ value, note });
          }}
        >
          <div className="tf-choices" role="group" aria-label="Good or bad">
            {(["good", "bad"] as const).map((v) => (
              <button key={v} type="button" className={`tv-f${value === v ? " on" : ""}`} aria-pressed={value === v} onClick={() => setValue(v)}>
                {v === "good" ? "Good" : "Bad"}
              </button>
            ))}
            <span className="tr-muted tr-small">A note goes with one or the other.</span>
          </div>
          <label className="tf-label">
            Note
            <textarea className="tf-input" rows={2} maxLength={2000} value={note} autoFocus onChange={(e) => setNote(e.target.value)} />
          </label>
          <div className="tf-choices">
            <button type="submit" className="tv-f on" disabled={busy || !value}>
              Save feedback
            </button>
            <button type="button" className="tv-f" onClick={() => setNoting(false)}>
              Cancel
            </button>
          </div>
        </form>
      )}
      {error && (
        <p className="tv-bad tr-small" role="alert">
          {error}
        </p>
      )}
      <FeedbackList fb={fb} target={target} records={records} />
    </div>
  );
}

const THUMB = "M7 10v11H3V10h4Zm2 11h8.3a2 2 0 0 0 2-1.6l1.2-6.4A2 2 0 0 0 18.5 10.6H14l.8-4.2A2 2 0 0 0 12.9 4L9 10v11Z";

/** Good and Bad as two thumbs, for a span drawer's header. The reader's own say shows filled; pressing it again
 * takes it back. `onBad`: told once a Bad is saved, to offer a note. */
export function FeedbackThumbs({ fb, target, what, onBad }: { fb: Feedback; target: FeedbackTarget; what: string; onBad?: () => void }) {
  const mine = mineOf(recordsOn(fb.records, target));
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  if (!fb.canGive) return null;
  const press = (v: "good" | "bad") => {
    setBusy(true);
    setError("");
    fb.give(target, mine?.value === v ? "withdraw" : { value: v, note: mine?.note }).then(
      () => {
        setBusy(false);
        if (v === "bad" && mine?.value !== v) onBad?.();
      },
      (e: unknown) => {
        setBusy(false);
        setError(errorText(e));
      },
    );
  };
  const thumb = (v: "good" | "bad") => {
    const on = mine?.value === v;
    return (
      <button
        type="button"
        className={`tv-ib tf-t tf-t-${v}${on ? " on" : ""}`}
        aria-pressed={on}
        aria-label={v === "good" ? "Good" : "Bad"}
        data-tip={on ? `You marked this ${what} ${v} · press to take it back` : `Mark this ${what} ${v}`}
        disabled={busy}
        onClick={() => press(v)}
      >
        <svg viewBox="0 0 24 24" width="15" height="15" aria-hidden style={v === "bad" ? { transform: "rotate(180deg)" } : undefined}>
          <path d={THUMB} fill={on ? "currentColor" : "none"} stroke="currentColor" strokeWidth="1.6" strokeLinejoin="round" />
        </svg>
      </button>
    );
  };
  return (
    <span className="tf-thumbs" role="group" aria-label={`Feedback on this ${what}`} data-feedback-on={what}>
      {thumb("good")}
      {thumb("bad")}
      {error && (
        <span className="tf-thumbs-err" role="alert">
          {error}
        </span>
      )}
    </span>
  );
}

/** A note on a span or a trace, for now only written to the console: what was wrong, in the reader's words. */
export function FeedbackNote({ target, bad, what = "span", onClose }: { target: FeedbackTarget; bad: boolean; what?: string; onClose: () => void }) {
  const [note, setNote] = useState("");
  return (
    <form
      className="tf-note-box"
      onSubmit={(e) => {
        e.preventDefault();
        if (note.trim()) console.info("[studio] feedback note", { ...target, note: note.trim() });
        onClose();
      }}
    >
      <textarea
        className="tf-input"
        rows={2}
        maxLength={2000}
        value={note}
        autoFocus
        placeholder={bad ? "What went wrong? (optional)" : `A note on this ${what}`}
        aria-label="Note"
        onChange={(e) => setNote(e.target.value)}
        onKeyDown={(e) => e.key === "Escape" && (e.stopPropagation(), onClose())}
      />
      <div className="tf-note-row">
        <span className="tr-muted tr-small">{bad ? "Marked bad" : ""}</span>
        <span className="tf-choices">
          <button type="button" className="tv-f" onClick={onClose}>
            {bad ? "Skip" : "Cancel"}
          </button>
          <button type="submit" className="tv-f on" disabled={!note.trim()}>
            Save note
          </button>
        </span>
      </div>
    </form>
  );
}

/** Right / Wrong on a fact check's row: Right says `good`; Wrong opens the choice of the verdict it should have
 * been (`onWrong`), drawn under the row by `VerdictForm`. The reader's own say shows pressed. */
export function VerdictButtons({
  fb,
  target,
  asking,
  onWrong,
}: {
  fb: Feedback;
  target: FeedbackTarget;
  asking: boolean;
  onWrong: () => void;
}) {
  const mine = mineOf(recordsOn(fb.records, target));
  const [busy, setBusy] = useState(false);
  if (!fb.canGive) return null;
  const right = mine?.value === "good";
  const wrong = !!mine && !right;
  return (
    <span className="tf-rw" onClick={(e) => e.stopPropagation()}>
      <button
        type="button"
        className={`tv-f tf-b tf-b-good${right ? " on" : ""}`}
        aria-pressed={right}
        disabled={busy}
        onClick={() => {
          if (right) return;
          setBusy(true);
          fb.give(target, { value: "good" }).then(
            () => setBusy(false),
            () => setBusy(false),
          );
        }}
      >
        Right
      </button>
      <button type="button" className={`tv-f tf-b tf-b-bad${wrong || asking ? " on" : ""}`} aria-pressed={wrong} aria-expanded={asking} onClick={onWrong}>
        {wrong && mine.value !== "bad" ? `Wrong → ${verdictLabel(mine.value)}` : "Wrong"}
      </button>
    </span>
  );
}

/** "What should it have been?": the verdicts but the one given, a note, Save. A verdict picked is the record's
 * value; none picked says only that it was wrong (`bad`). */
export function VerdictForm({
  fb,
  target,
  given,
  onDone,
}: {
  fb: Feedback;
  target: FeedbackTarget;
  /** The verdict the judge gave. */
  given?: string;
  onDone: () => void;
}) {
  const mine = mineOf(recordsOn(fb.records, target));
  const [value, setValue] = useState(mine && mine.value !== "good" && mine.value !== "bad" ? mine.value : "");
  const [note, setNote] = useState(mine?.value !== "good" ? (mine?.note ?? "") : "");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  return (
    <form
      className="tf-form tf-verdict"
      onClick={(e) => e.stopPropagation()}
      onSubmit={(e) => {
        e.preventDefault();
        setBusy(true);
        setError("");
        fb.give(target, { value: value || "bad", note }).then(onDone, (x: unknown) => {
          setBusy(false);
          setError(errorText(x));
        });
      }}
    >
      <div>What should it have been?</div>
      <div className="tf-choices" role="group" aria-label="The verdict it should have had">
        {VERDICTS.filter(([v]) => v !== given).map(([v, label]) => (
          <button key={v} type="button" className={`tv-f${value === v ? " on" : ""}`} aria-pressed={value === v} data-verdict={v} onClick={() => setValue(value === v ? "" : v)}>
            {label}
          </button>
        ))}
      </div>
      <label className="tf-label">
        Why (optional)
        <input className="tf-input" maxLength={2000} value={note} onChange={(e) => setNote(e.target.value)} />
      </label>
      <div className="tf-choices">
        <button type="submit" className="tv-f on" disabled={busy}>
          Save feedback
        </button>
        <button type="button" className="tv-f" onClick={onDone}>
          Cancel
        </button>
        {error && (
          <span className="tv-bad tr-small" role="alert">
            {error}
          </span>
        )}
      </div>
    </form>
  );
}
