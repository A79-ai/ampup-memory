// Traces' Review tab (`#/sessions?tab=review`): the review queues over OpenTelemetry traces, each with how many of
// its items wait, are taken and are done over the window (`?qdays=`); a new one from a rule or empty; and one
// opened (`?queue=<id>`) to work: Next takes the item that waited longest (memstore's `/traces/queues {op:
// "next"}`) and opens its trace beside the queue (`?item=<trace>/<span>&open=otel:<trace>&span=<span>`), with the
// trace's feedback controls. Feedback given there finishes the item, and the bar offers the next; Done finishes it
// without feedback, Skip passes it over this time round (`next`'s `skip`).
import "./trace-views.css";
import "./traces.css";
import "./trace-lists.css";
import { useEffect, useState } from "react";
import { call } from "../memory/api";
import { agoOf } from "./traceFeedbackUi";
import { setOptions, useChoice, useOption } from "../memory/hashOptions";
import { errorText } from "../transport";
import type { Selection } from "../memory/types";
import { OtelTrace } from "./OtelTrace";
import { NewButton, OtelEmpty, RowsSkeleton } from "./otelKit";
import { KIND_ORDER, specOf } from "./traceKinds";
import {
  NO_RULE,
  QUEUE_DAYS,
  countsOf,
  keyOf,
  nextBody,
  openOf,
  ruleOf,
  ruleText,
  targetOf,
  type ItemTarget,
  type NextAnswer,
  type Queue,
  type QueueItem,
  type QueueRule,
  type RuleForm,
} from "./traceLists";
import { canChangeLists, useQueue, useQueues } from "./traceListsUi";
import { ListSplit, Seg, SidePanel, useSidePanel } from "./listKit";

const PERIODS: [string, string][] = QUEUE_DAYS.map((d) => [String(d), `${d}d`]);

const STATE: Record<QueueItem["state"], string> = { waiting: "waiting", taken: "taken", done: "done" };

export function TraceReview({ sel, onTrace }: { sel: Selection; onTrace: (id: string) => void }) {
  const [days, setDays] = useChoice("qdays", QUEUE_DAYS, 7);
  const [queueId, setQueue] = useOption("queue");
  const [open] = useOption("open");
  // The item under review (`?item=<trace>/<span>`): its own option, as the trace's waterfall moves `span` about.
  const [itemKey] = useOption("item");
  const queues = useQueues(sel, days);
  const one = useQueue(sel, queueId, days);
  const [making, setMaking] = useState(false);
  // What the reviewer passed over this time round (Skip), and what the last Next, Done or feedback said.
  const [skipped, setSkipped] = useState<ItemTarget[]>([]);
  const [said, setSaid] = useState<{ text: string; bad?: boolean; next?: boolean } | null>(null);
  const [busy, setBusy] = useState(false);
  useEffect(() => {
    setSkipped([]);
    setSaid(null);
  }, [queueId]);
  const can = canChangeLists();

  const q: Queue | undefined = one.a?.queue ?? queues.a?.queues.find((x) => x.id === queueId);
  const items = one.a?.items ?? [];
  // The item under review, where it is one of the queue's over the window.
  const current = itemKey ? items.find((i) => keyOf(i) === itemKey) : undefined;
  // Narrow, the item under review takes the page; its back link returns to the list until another is opened.
  const panel = useSidePanel(open, !!(queueId && open));

  const show = (i: ItemTarget | null) => {
    const o = i ? openOf(i) : { open: null, span: null };
    setOptions({ item: i ? keyOf(i) : null, open: o.open, span: o.span });
  };
  const fail = (e: unknown) => {
    setBusy(false);
    setSaid({ text: errorText(e), bad: true });
  };
  const next = (skip = skipped) => {
    if (!queueId) return;
    setBusy(true);
    const passed = new Set(skip.map(keyOf));
    call<NextAnswer>(sel, "trace_queues", nextBody(queueId, days, skip)).then((r) => {
      setBusy(false);
      one.reload();
      queues.reload();
      if (r.item && !passed.has(keyOf(r.item))) {
        setSaid(null);
        show(r.item);
        return;
      }
      if (r.item) {
        // A server from before Skip hands back the item it holds for the reviewer: the next one waiting is opened
        // instead, read but not taken.
        const other = items.find((i) => i.state !== "done" && !passed.has(keyOf(i)));
        show(other ?? null);
        setSaid({
          text: other
            ? "This server can't pass an item over: the next one waiting is open, not taken for you."
            : "Nothing else waiting but what you skipped.",
        });
        return;
      }
      show(null);
      setSaid({ text: skip.length ? "Nothing else waiting but what you skipped." : "Nothing waiting: the queue is clear." });
    }, fail);
  };
  const done = () => {
    if (!queueId || !current) return;
    setBusy(true);
    call(sel, "trace_queues", { op: "done", queue: queueId, ...targetOf(current) }).then(() => next(), fail);
  };
  const skip = () => {
    if (!current) return;
    const s = [...skipped, targetOf(current)];
    setSkipped(s);
    next(s);
  };
  // Feedback given while an item is under review finishes it: the server did where it landed on the item itself
  // (`by: "feedback"`); given elsewhere in its trace, it is marked done here. A withdrawal changes nothing.
  const fed = (say: unknown) => {
    if (say === "withdraw" || !queueId || !current || current.state === "done") return;
    call<{ by?: string }>(sel, "trace_queues", { op: "done", queue: queueId, ...targetOf(current) }).then((r) => {
      one.reload();
      queues.reload();
      setSaid({ text: r.by === "feedback" ? "Done: your feedback finished it." : "Done: marked reviewed with your feedback.", next: true });
    }, fail);
  };

  // The list column: the queues, or one queue's items.
  const list = !queueId ? (
    <>
      {can && !making && (
        <div className="tl-pad">
          <NewButton onClick={() => setMaking(true)}>
            New queue
          </NewButton>
        </div>
      )}
      {making && (
        <NewQueue
          sel={sel}
          onMade={(id) => {
            setMaking(false);
            queues.reload();
            setQueue(id);
          }}
          onCancel={() => setMaking(false)}
        />
      )}
      {queues.a === undefined ? (
        <RowsSkeleton label="Reading the queues" />
      ) : queues.a === null ? (
        <p className="ap-pad ap-error" role="alert">
          {errorText(queues.error)}
        </p>
      ) : !queues.a.queues.length ? (
        !making && (
          <OtelEmpty
            icon="queue"
            title="No review queues yet"
            steps={[
              "Make a queue and give it a rule: failed spans, one service, a kind of call, or a low judge score.",
              <>
                Matching traces land in it as they arrive; add any other with &ldquo;Add to review queue&rdquo; on a trace.
              </>,
              "A reviewer works through it one item at a time; their thumbs and notes are kept on the trace.",
            ]}
          >
            A review queue is where people judge what your agents did, so you know which answers were good.
          </OtelEmpty>
        )
      ) : (
        <ul className="lv-items" data-queues={queues.a.queues.length}>
          {queues.a.queues.map((x) => (
            <li key={x.id}>
              <button type="button" className="lv-item tl-row" data-queue={x.name} onClick={() => setQueue(x.id)}>
                <span className="lv-item-top">
                  <span className="lv-item-title">{x.name}</span>
                </span>
                <span className="lv-item-meta ap-muted ap-small">
                  <span>{ruleText(x.rule)}</span>
                  <span className="tl-counts" data-counts={`${x.waiting ?? 0}/${x.taken ?? 0}/${x.done ?? 0}`}>
                    {countsOf(x)}
                  </span>
                </span>
              </button>
            </li>
          ))}
        </ul>
      )}
    </>
  ) : (
    <>
      <div className="tl-pad tl-head">
        <button type="button" className="ap-link tl-back" onClick={() => setOptions({ queue: null, item: null, open: null, span: null })}>
          ← All queues
        </button>
        <h2 className="tl-title">{q?.name ?? "Queue"}</h2>
        {q && <p className="ap-muted ap-small">{ruleText(q.rule)}</p>}
        {one.a && (
          <p className="tl-counts" data-counts={`${one.a.waiting}/${one.a.taken}/${one.a.done}`}>
            {countsOf(one.a)}
          </p>
        )}
        {can && (
          <div className="tf-choices">
            <button type="button" className="tv-f on" disabled={busy} onClick={() => next()}>
              {current && current.state !== "done" ? "Next" : "Start: next item"}
            </button>
            {skipped.length > 0 && (
              <button type="button" className="tv-lk" onClick={() => setSkipped([])}>
                Bring back {skipped.length} skipped
              </button>
            )}
          </div>
        )}
        {said && !open && (
          <p className={`tr-small ${said.bad ? "tv-bad" : "ap-muted"}`} role={said.bad ? "alert" : "status"}>
            {said.text}
          </p>
        )}
      </div>
      {one.a === undefined ? (
        <p className="ap-pad ap-muted">Reading the queue…</p>
      ) : one.a === null ? (
        <p className="ap-pad ap-error" role="alert">
          {errorText(one.error)}
        </p>
      ) : !items.length ? (
        <p className="ap-pad ap-muted">Nothing in this queue over the last {days === 1 ? "day" : `${days} days`}.</p>
      ) : (
        <ul className="lv-items" data-items={items.length}>
          {items.map((i) => {
            const on = current && keyOf(current) === keyOf(i);
            return (
              <li key={keyOf(i)}>
                <button
                  type="button"
                  className={`lv-item tl-row${on ? " on" : ""}`}
                  aria-current={on || undefined}
                  data-item={keyOf(i)}
                  data-state={i.state}
                  onClick={() => show(i)}
                >
                  <span className="lv-item-top">
                    <span className="lv-item-title tl-mono">
                      {i.kind === "span" ? `span ${i.span_id!.slice(0, 8)}` : "trace"} · {i.trace_id.slice(0, 12)}
                    </span>
                    <span className={`tl-state tl-state-${i.state}`}>{STATE[i.state]}</span>
                  </span>
                  <span className="lv-item-meta ap-muted ap-small">
                    <span>{i.by === "hand" ? `added by ${i.added_by ?? "hand"}` : "by the rule"}</span>
                    {i.entered_at && <span>{agoOf(i.entered_at)}</span>}
                    {i.state === "taken" && i.taken_by && <span>taken by {i.taken_by}</span>}
                    {i.state === "done" && <span>done by {i.done_by === "feedback" ? "feedback" : "a mark"}</span>}
                  </span>
                  {i.note && <span className="tl-note ap-small">{i.note}</span>}
                </button>
              </li>
            );
          })}
        </ul>
      )}
    </>
  );

  const detail =
    queueId && open ? (
      <SidePanel label="Item under review" className="trc-detail tl-work">
        <div className="tl-bar" role="group" aria-label="This item">
          <span className="tr-small">
            {current ? (
              <>
                <strong>{q?.name}</strong> · {current.kind === "span" ? "a span" : "a trace"} ·{" "}
                <span className={`tl-state tl-state-${current.state}`}>{STATE[current.state]}</span>
              </>
            ) : (
              <span className="ap-muted">Not an item of this queue over the window</span>
            )}
          </span>
          {said && (
            <span className={`tr-small ${said.bad ? "tv-bad" : "tv-ok"}`} role={said.bad ? "alert" : "status"}>
              {said.text}
            </span>
          )}
          {can && current && (
            <span className="tf-choices tl-acts">
              {current.state !== "done" && (
                <>
                  <button type="button" className="tv-f" disabled={busy} onClick={skip} title="Pass it over this time round: Next takes another">
                    Skip
                  </button>
                  <button type="button" className="tv-f" disabled={busy} onClick={done} title="Mark it reviewed without feedback, then take the next">
                    Done
                  </button>
                </>
              )}
              <button type="button" className={`tv-f${current.state === "done" ? " on" : ""}`} disabled={busy} onClick={() => next()}>
                Next →
              </button>
            </span>
          )}
        </div>
        {current?.note && <p className="tl-note tr-small">Note: {current.note}</p>}
        <OtelTrace
          key={open}
          sel={sel}
          id={open}
          onFeedback={(_, say) => fed(say)}
          embedded={{ onBack: panel.back, onFull: () => onTrace(open), onClose: () => show(null) }}
        />
      </SidePanel>
    ) : null;

  return (
    <ListSplit
      state={panel}
      // The period stays over the list and the item alike.
      above={
        <div className="lv-tools lv-bar tl-tools">
          <Seg label="Period" items={PERIODS} on={String(days)} set={(v) => setDays(Number(v) as (typeof QUEUE_DAYS)[number])} />
          <span className="ap-muted ap-small">What the rules let in over the last {days === 1 ? "day" : `${days} days`}.</span>
        </div>
      }
      list={{ label: queueId ? `Queue ${q?.name ?? ""}` : "Review queues", className: "tl-list" }}
      panel={detail}
      data={{ "data-review": queueId ? "queue" : "queues" }}
    >
      {list}
    </ListSplit>
  );
}

/** A new queue: a name, and a rule or none (filled by hand). */
function NewQueue({ sel, onMade, onCancel }: { sel: Selection; onMade: (id: string) => void; onCancel: () => void }) {
  const [name, setName] = useState("");
  const [f, setF] = useState<RuleForm>(NO_RULE);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const set = (k: keyof RuleForm) => (e: React.ChangeEvent<HTMLInputElement | HTMLSelectElement>) =>
    setF({ ...f, [k]: e.target.type === "checkbox" ? (e.target as HTMLInputElement).checked : e.target.value });
  let rule: QueueRule | undefined;
  let ruleError = "";
  try {
    rule = ruleOf(f);
  } catch (e) {
    ruleError = (e as Error).message;
  }
  return (
    <form
      className="tf-form tl-form tl-new"
      aria-label="New queue"
      onSubmit={(e) => {
        e.preventDefault();
        if (ruleError) return;
        setBusy(true);
        setError("");
        call<{ queue: Queue }>(sel, "trace_queues", { op: "create", name: name.trim(), ...(rule ? { rule } : {}) }).then(
          (r) => onMade(r.queue.id),
          (x: unknown) => {
            setBusy(false);
            setError(errorText(x));
          },
        );
      }}
    >
      <label className="tf-label">
        Name
        <input className="tf-input" maxLength={120} value={name} autoFocus onChange={(e) => setName(e.target.value)} />
      </label>
      <div className="tl-h ap-small">Let in by itself (every condition given must hold; none, only what is added by hand)</div>
      <div className="tl-grid">
        <label className="tf-label">
          Kind
          <select className="tf-input" value={f.kind} onChange={set("kind")}>
            <option value="">Any</option>
            {KIND_ORDER.map((k) => (
              <option key={k} value={k}>
                {specOf(k).label}
              </option>
            ))}
          </select>
        </label>
        <label className="tf-label">
          Service
          <input className="tf-input" value={f.service} placeholder="Any" onChange={set("service")} />
        </label>
        <label className="tf-label">
          Judge outcome
          <input className="tf-input" value={f.outcome} placeholder="Any" onChange={set("outcome")} />
        </label>
        <label className="tf-label">
          Judge confidence under
          <input className="tf-input" inputMode="decimal" value={f.confidence} placeholder="0.7" onChange={set("confidence")} />
        </label>
      </div>
      <label className="tl-check">
        <input type="checkbox" checked={f.error} onChange={set("error")} /> Only traces with an error
      </label>
      <p className="ap-muted ap-small">{rule ? `Lets in: ${ruleText(rule)}.` : "No rule: items are added by hand."}</p>
      <div className="tf-choices">
        <button type="submit" className="tv-f on" disabled={busy || !name.trim() || !!ruleError}>
          Make the queue
        </button>
        <button type="button" className="tv-f" onClick={onCancel}>
          Cancel
        </button>
        {(error || ruleError) && (
          <span className="tv-bad tr-small" role="alert">
            {error || ruleError}
          </span>
        )}
      </div>
    </form>
  );
}
