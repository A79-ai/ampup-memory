// Traces, in an org that opens its members' traces to each other: every member's session transcripts (`open_traces`:
// `/browse` `open_traces` and `open_trace`). Read only, and no one is named: a trace says only whether it is the
// reader's own, which they can delete for everyone (`/forget {trace}`). Shown in place of Traces.tsx's list
// where `/me` says the caller reads them.
//
// Always the org's own memory, whichever team is picked: a team's transcripts stay its own. What a trace holds is other
// people's text: drawn as text (`plain`) or as elements (Markdown.tsx), never as HTML.
import "./advice-page.css";
import "./learned.css";
import "./facts-page.css";
import "./trace-page.css";
import "./open-traces.css";
import { useEffect, useMemo, useRef, useState } from "react";
import { ApiError, call } from "../memory/api";
import { plain } from "../memory/held";
import { setOptions, optionsOf } from "../memory/hashOptions";
import { errorText } from "../transport";
import type { Selection } from "../memory/types";
import { ListBar, ListHead, ListSplit, Seg, SidePanel, SidePanelBar, useSidePanel, type HeadCol } from "./listKit";
import { blocks, transcriptSteps } from "./openTrace";
import { plural, Reply, stamp, Steps } from "./Trace";
import { HARNESS, shortTool, type Step } from "./traceSteps";

/** One trace, as the list and the read answer it. */
interface OpenTrace {
  id: string;
  title?: string | null;
  harness: string;
  repo?: string | null;
  parts: number;
  /** When its first and last parts were sent (RFC 3339). */
  first_at: string;
  last_at: string;
  mine: boolean;
}
interface Listed {
  traces: OpenTrace[];
  total: number;
  next_offset?: number | null;
}
interface Page extends OpenTrace {
  text: string;
  next_from?: number | null;
}

const COLS: HeadCol[] = [{ label: "Trace" }, { label: "Agent" }, { label: "Repository" }, { label: "Last sent", num: true }];
const HARNESSES: Record<string, string> = {
  "claude-code": "Claude Code",
  codex: "Codex",
  "gemini-cli": "Gemini CLI",
};
const harnessOf = (t: OpenTrace) => HARNESSES[t.harness] ?? plain(t.harness, false);
const titleOf = (t: OpenTrace) => (t.title && plain(t.title, false)) || "Untitled session";
const sentAt = (at: string) => {
  const ms = Date.parse(at);
  return Number.isNaN(ms) ? "" : stamp(ms * 1000);
};

type Got = { key: string; rows: OpenTrace[]; total: number; next: number | null; error?: unknown; more?: boolean };

export function OpenTraces({
  sel,
  trace,
  onPick,
  onClose,
}: {
  sel: Selection;
  /** The trace the link names. */
  trace?: string;
  onPick: (id: string) => void;
  onClose: () => void;
}) {
  const at: Selection = useMemo(() => ({ org: sel.org }), [sel.org]);
  const [whose, setWhose] = useState<"all" | "mine">(() =>
    optionsOf(location.hash).get("show") === "mine" ? "mine" : "all",
  );
  const [n, setN] = useState(0);
  const key = JSON.stringify([sel.org, whose, n]);
  const [got, setGot] = useState<Got | null>(null);
  const [said, setSaid] = useState("");
  const panel = useSidePanel(trace);

  // `call`, not the kept `browse`: a trace someone deleted is never shown again from an earlier answer.
  const read = (offset: number) =>
    call<Listed>(at, "browse", { op: "open_traces", offset, ...(whose === "mine" ? { mine: true } : {}) });
  useEffect(() => {
    let live = true;
    read(0).then(
      (l) => live && setGot({ key, rows: l.traces, total: l.total, next: l.next_offset ?? null }),
      (error: unknown) => live && setGot({ key, rows: [], total: 0, next: null, error }),
    );
    return () => {
      live = false;
    };
  }, [key]);
  const cur = got?.key === key ? got : null;
  const rows = cur?.rows ?? [];
  const more = () => {
    if (!cur || cur.next == null || cur.more) return;
    setGot({ ...cur, more: true, error: undefined });
    read(cur.next).then(
      (l) =>
        setGot((g) => {
          if (g?.key !== key) return g;
          // A trace sent since moved the rest down a place: one already listed isn't listed twice.
          const seen = new Set(g.rows.map((r) => r.id));
          return {
            ...g,
            more: false,
            rows: [...g.rows, ...l.traces.filter((t) => !seen.has(t.id))],
            total: l.total,
            next: l.next_offset ?? null,
          };
        }),
      (error: unknown) => setGot((g) => (g?.key === key ? { ...g, more: false, error } : g)),
    );
  };

  const bar = (
    <ListBar title="Traces">
      <Seg
        label="Whose traces"
        items={[
          ["all", "Everyone's"],
          ["mine", "Yours"],
        ]}
        on={whose}
        set={(w) => {
          setWhose(w);
          setOptions({ show: w === "mine" ? w : null });
        }}
      />
    </ListBar>
  );

  return (
    <div className="studio ap lr ad">
      <header className="lv-top">
        <div>
          <h1>Traces</h1>
          <p className="ap-muted">
            Every member's agent sessions, open to every member to read. Every session you run with this org selected is
            shared here too, private repositories included. No one is named, and email addresses and home folders are
            masked, but what a trace says can still tell whose it is. You can delete your own at any time.
          </p>
        </div>
      </header>
      <p className="ot-said" role="status">
        {said}
      </p>
      <ListSplit
        state={panel}
        bar={bar}
        list={{ label: "Traces", className: "lv-cols-open-traces" }}
        panel={
          trace ? (
            <SidePanel label="Trace" className="fp-detail">
              <SidePanelBar className="fp-detail-bar" what="traces" onBack={panel.back} onClose={onClose} />
              <OneTrace
                key={trace}
                at={at}
                id={trace}
                onDeleted={() => {
                  setSaid("Deleted. No one can read that trace any more.");
                  onClose();
                  setN((x) => x + 1);
                }}
              />
            </SidePanel>
          ) : null
        }
      >
        {cur?.error && !rows.length ? (
          <p className="lv-pad ap-error" role="alert">
            {errorText(cur.error)}{" "}
            <button className="ap-btn2" onClick={() => setN((x) => x + 1)}>
              Try again
            </button>
          </p>
        ) : !cur ? (
          <p className="ap-muted lv-pad">Reading the traces…</p>
        ) : !rows.length ? (
          <p className="ap-muted lv-pad">
            {whose === "mine"
              ? "You have shared no traces here. A session you run with this org selected shows here once its agent sends it."
              : "No traces yet. A member's session shows here once their agent sends it."}
          </p>
        ) : (
          <>
            <ListHead cols={COLS} />
            <ul className="lv-items">
              {rows.map((t) => (
                <li key={t.id}>
                  <button
                    className={`lv-item${t.id === trace ? " on" : ""}`}
                    aria-current={t.id === trace || undefined}
                    onClick={() => {
                      setSaid("");
                      panel.show();
                      onPick(t.id);
                    }}
                  >
                    <span className="lv-item-top">
                      <span className="lv-item-title">
                        <span className="ot-title">{titleOf(t)}</span>
                        {t.mine && <span className="ot-mine">Yours</span>}
                      </span>
                    </span>
                    <span className="lv-item-meta">
                      <span className="lv-c ap-muted">{harnessOf(t)}</span>
                      <span className="lv-c ap-muted">{t.repo ? plain(t.repo, false) : ""}</span>
                      <span className="lv-c lv-c-num ap-muted">{sentAt(t.last_at)}</span>
                    </span>
                  </button>
                </li>
              ))}
            </ul>
            <p className="lv-pad ap-muted ap-small">
              {rows.length.toLocaleString()} of {plural(cur.total, "trace")}{" "}
              {cur.next != null && (
                <button className="ap-link" disabled={cur.more} onClick={more}>
                  {cur.more ? "Reading…" : "Show more"}
                </button>
              )}
              {cur.error ? <span className="ap-error"> {errorText(cur.error)}</span> : null}
            </p>
          </>
        )}
      </ListSplit>
    </div>
  );
}

/** A trace read whole, a page of its text at a time. */
function OneTrace({ at, id, onDeleted }: { at: Selection; id: string; onDeleted: () => void }) {
  const [page, setPage] = useState<Page | null>(null);
  const [error, setError] = useState<unknown>(null);
  const [busy, setBusy] = useState(true);
  const live = useRef(true);
  const load = (from?: number) => {
    setBusy(true);
    setError(null);
    call<Page>(at, "browse", { op: "open_trace", id, ...(from != null ? { from } : {}) })
      .then(
        (p) => {
          if (live.current) setPage((had) => (had && from != null ? { ...p, text: `${had.text}\n\n${p.text}` } : p));
        },
        (e: unknown) => {
          if (!live.current) return;
          // Deleted while it was read: none of it stays on the page.
          if (e instanceof ApiError && e.status === 404) setPage(null);
          setError(e);
        },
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
  const drawn = useMemo(() => blocks(all), [all]);

  const failed = error ? (
    error instanceof ApiError && error.status === 404 ? (
      <p className="ap-muted" role="status">
        This trace isn't here any more: whoever shared it deleted it, or it aged out.
      </p>
    ) : (
      <p className="ap-error" role="alert">
        {errorText(error)}{" "}
        <button className="ap-btn2" onClick={() => load(page?.next_from ?? undefined)}>
          Try again
        </button>
      </p>
    )
  ) : null;
  if (!page) return <div className="ot-trace">{failed ?? <p className="ap-muted">Reading the trace…</p>}</div>;
  return (
    <div className="ot-trace">
      <h2>{titleOf(page)}</h2>
      <p className="ap-muted ap-small">
        {[page.mine ? "Yours" : "", harnessOf(page), page.repo ? plain(page.repo, false) : "", sentAt(page.first_at)]
          .filter(Boolean)
          .join(" · ")}
      </p>
      {page.mine && <DeleteOwn at={at} id={id} onDeleted={onDeleted} />}
      {drawn.map((b, i) =>
        "said" in b ? (
          <div key={i} className="tr-said">
            <span className={`tr-who${all[b.said]!.kind === "user" ? "" : " tr-who-claude"}`}>
              {all[b.said]!.kind === "user" ? (page.mine ? "You" : "Person") : all[b.said]!.label}
            </span>
            {all[b.said]!.kind === "user" ? (
              <Ask text={plain(all[b.said]!.text)} />
            ) : (
              <Reply text={plain(all[b.said]!.text)} />
            )}
          </div>
        ) : (
          <Ran key={i} idx={b.ran} all={all} />
        ),
      )}
      {!drawn.length && <p className="ap-muted">There is nothing to show in what is left of this trace.</p>}
      {failed}
      {page.next_from != null && !error && (
        <button className="ap-btn2" disabled={busy} onClick={() => load(page.next_from!)}>
          {busy ? "Reading…" : "Show more of this trace"}
        </button>
      )}
    </div>
  );
}

const LONG = 1200;

/** What the person asked: their own words, unformatted, cut until opened. */
function Ask({ text }: { text: string }) {
  const [open, setOpen] = useState(text.length <= LONG);
  return (
    <>
      <div className="ot-ask">{open ? text : `${text.slice(0, LONG)}…`}</div>
      {text.length > LONG && (
        <button className="tr-link" onClick={() => setOpen(!open)}>
          {open ? "Show less" : "Show all"}
        </button>
      )}
    </>
  );
}

function Ran({ idx, all }: { idx: number[]; all: Step[] }) {
  const [open, setOpen] = useState(false);
  return (
    <Steps
      idx={idx}
      all={all}
      open={open}
      onToggle={() => setOpen(!open)}
      render={(i) => <OneStep key={i} s={all[i]!} n={i + 1} />}
    />
  );
}

function OneStep({ s, n }: { s: Step; n: number }) {
  const body = plain(s.result ? `${s.text}\n→ ${s.result}` : s.text);
  const [open, setOpen] = useState(body.length <= LONG);
  return (
    <li className={`st-step st-step-${s.kind}`}>
      <span className="st-step-n st-fig">{n}</span>
      <div className="st-step-body">
        <div className="st-step-head">
          <span className="st-step-role">
            {s.tool ? plain(shortTool(s.tool), false) : s.label === HARNESS ? "Said by the harness" : plain(s.label, false)}
          </span>
          {s.kind === "error" && <span className="st-small">failed</span>}
          {body.length > LONG && (
            <button className="st-link st-small" onClick={() => setOpen(!open)}>
              {open ? "Shorten" : `Show all ${body.length.toLocaleString()} characters`}
            </button>
          )}
        </div>
        <div className={`st-step-text ${s.tool ? "mono" : ""}`}>{open ? body : `${body.slice(0, LONG)}…`}</div>
      </div>
    </li>
  );
}

/** Deletes the reader's own trace, asked once more first. */
function DeleteOwn({ at, id, onDeleted }: { at: Selection; id: string; onDeleted: () => void }) {
  const [asking, setAsking] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>(null);
  if (!asking)
    return (
      <p>
        <button className="ap-btn2" onClick={() => setAsking(true)}>
          Delete this trace
        </button>
      </p>
    );
  return (
    <div className="ot-delete" role="group" aria-label="Delete this trace">
      <p>
        <b>Delete this trace for everyone?</b> It can't be brought back. If the session is still running, what it does
        from here on is shared again.
      </p>
      <button
        className="ap-btn2 ot-danger"
        disabled={busy}
        onClick={() => {
          setBusy(true);
          setError(null);
          call(at, "forget", { trace: id }).then(onDeleted, (e: unknown) => {
            setError(e);
            setBusy(false);
          });
        }}
      >
        {busy ? "Deleting…" : "Delete for everyone"}
      </button>{" "}
      <button className="ap-btn2" autoFocus disabled={busy} onClick={() => setAsking(false)}>
        Keep it
      </button>
      {error ? (
        <p className="ap-error" role="alert">
          {errorText(error)}
        </p>
      ) : null}
    </div>
  );
}
