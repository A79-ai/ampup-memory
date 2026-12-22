// A session's whole transcript on its trace's page, in place of the short record its end kept: `/admin {op:
// "conversation", full: true}`, a page of its text at a time. The server decides who may read it (its author, and the
// org's admins where the org lets them) and audits each read, so it is asked for when a person opens it, never with
// the page. Its steps are its own: the page's step links, timeline and advice count the short record's.
import { useEffect, useMemo, useRef, useState } from "react";
import { call } from "../memory/api";
import type { Selection } from "../memory/types";
import { errorText } from "../transport";
import { transcriptSteps } from "./openTrace";
import { plural, Reply, Steps, StepView } from "./Trace";
import { turns, type Step } from "./traceSteps";
import { headline } from "./urls";
import { UrlText } from "./UrlText";

interface Page {
  text: string;
  next_from?: number | null;
}
interface Answer {
  full_transcript?: Page | null;
  /** Why there is none to read: none kept, or the org keeps them from its admins. */
  full_transcript_why?: string;
}

export function WholeTranscript({
  sel,
  id,
  person,
  at,
}: {
  sel: Selection;
  id: string;
  /** Whose session it is, as the page names them. */
  person: string;
  /** When the session ran (µs). */
  at: number;
}) {
  const [page, setPage] = useState<Page | null>(null);
  const [why, setWhy] = useState<string | null>(null);
  const [error, setError] = useState<unknown>(null);
  const [busy, setBusy] = useState(true);
  const live = useRef(true);
  const load = (from?: number) => {
    setBusy(true);
    setError(null);
    call<Answer>({ org: sel.org, team: sel.team }, "admin", {
      op: "conversation",
      id,
      full: true,
      ...(from != null ? { from } : {}),
    })
      .then(
        ({ full_transcript: p, full_transcript_why: w }) => {
          if (!live.current) return;
          if (p) setPage((had) => (had && from != null ? { ...p, text: `${had.text}\n\n${p.text}` } : p));
          else {
            // Forgotten while it was read: none of it stays on the page.
            setPage(null);
            setWhy(w ?? "this server keeps no full transcripts");
          }
        },
        (e: unknown) => live.current && setError(e),
      )
      .finally(() => live.current && setBusy(false));
  };
  useEffect(() => {
    live.current = true;
    load();
    return () => {
      live.current = false;
    };
  }, []);
  const all = useMemo(() => transcriptSteps(page?.text ?? ""), [page?.text]);
  const each = useMemo(() => turns(all), [all]);
  const [open, setOpen] = useState<ReadonlySet<number>>(new Set());
  const toggle = (k: number) =>
    setOpen((had) => {
      const now = new Set(had);
      if (!now.delete(k)) now.add(k);
      return now;
    });

  const failed = error ? (
    <p className="tr-bad" role="alert">
      {errorText(error)}{" "}
      <button type="button" className="tr-link" onClick={() => load(page?.next_from ?? undefined)}>
        Try again
      </button>
    </p>
  ) : null;
  if (!page)
    return (
      failed ?? (
        <p className="tr-muted" role="status">
          {why ? `No full transcript to show: ${why}.` : "Reading the full transcript…"}
        </p>
      )
    );
  return (
    <>
      <ol className="tr-turns">
        {each.map((t, k) => {
          const ask = t.ask != null ? all[t.ask]! : null;
          const replies = t.steps.filter((i) => isReply(all[i]!)).length;
          const calls = t.steps.filter((i) => all[i]!.tool).length;
          const errors = t.steps.filter((i) => all[i]!.kind === "error").length;
          const isOpen = open.has(k);
          return (
            <li key={k} className={`tr-turn ${isOpen ? "tr-turn-open" : ""}`}>
              <button type="button" className="tr-row" aria-expanded={isOpen} onClick={() => toggle(k)}>
                <span className="tr-row-n mono">{k + 1}</span>
                <span className="tr-row-main">
                  <span className={`tr-row-name ${ask ? "" : "tr-muted"}`}>
                    {ask ? headline(ask.text, 72) : "Before the first message"}
                  </span>
                </span>
                <span className="tr-row-meta">
                  <span>
                    {[calls > 0 && plural(calls, "tool call"), plural(replies, "reply", "replies")]
                      .filter(Boolean)
                      .join(" · ")}
                    {errors > 0 && <span className="tr-row-err"> · {plural(errors, "error")}</span>}
                  </span>
                  <span className="tr-chev" aria-hidden="true">
                    {isOpen ? "▴" : "▾"}
                  </span>
                </span>
              </button>
              {isOpen && (
                <div className="tr-turn-body">
                  {ask && (
                    <div className="tr-said">
                      <div className="tr-who tr-who-claude">{person}</div>
                      <div className="tr-ask">
                        <UrlText text={ask.text} />
                      </div>
                    </div>
                  )}
                  <TurnBody all={all} idx={t.steps} sel={sel} at={at} />
                </div>
              )}
            </li>
          );
        })}
      </ol>
      {!each.length && <p className="tr-muted">There is nothing to show in what is left of this transcript.</p>}
      {failed}
      {page.next_from != null && !error && (
        <button type="button" className="tr-link" disabled={busy} onClick={() => load(page.next_from!)}>
          {busy ? "Reading…" : "Show more of this transcript"}
        </button>
      )}
    </>
  );
}

const isReply = (s: Step) => s.kind === "assistant" && !s.tool;

/** What a message led to: each reply, and the steps between two as one line. */
function TurnBody({ all, idx, sel, at }: { all: Step[]; idx: number[]; sel: Selection; at: number }) {
  const [open, setOpen] = useState<ReadonlySet<number>>(new Set());
  const runs: number[][] = [];
  for (const i of idx) {
    const last = runs[runs.length - 1];
    if (last && !isReply(all[i]!) && !isReply(all[last[0]!]!)) last.push(i);
    else runs.push([i]);
  }
  return runs.map((run) => {
    const lo = run[0]!;
    const s = all[lo]!;
    if (isReply(s))
      return (
        <div key={lo}>
          <div className="tr-who tr-who-claude">{s.label}</div>
          <Reply text={s.text} />
        </div>
      );
    return (
      <Steps
        key={lo}
        idx={run}
        all={all}
        open={open.has(lo)}
        onToggle={() =>
          setOpen((had) => {
            const now = new Set(had);
            if (!now.delete(lo)) now.add(lo);
            return now;
          })
        }
        render={(i) => <StepView key={i} s={all[i]!} n={i + 1} linked={false} sel={sel} at={at} />}
      />
    );
  });
}
