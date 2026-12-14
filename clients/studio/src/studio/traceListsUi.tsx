// Test sets and review queues where a trace is read: "Add to test set" and "Add to review queue" on a trace's
// header and a span's drawer, and the reads Traces' Review and Test sets tabs share. Reads go through `/browse`
// (`otel_sets`, `otel_queues`), which answers only with what the reader may read; writes through the host's
// `trace_sets` and `trace_queues` (memstore's `/traces/sets`, `/traces/queues`), where the host has them.
import "./trace-lists.css";
import { createContext, useCallback, useContext, useEffect, useState } from "react";
import { browse, call } from "../memory/api";
import { errorText, transport } from "../transport";
import type { Selection } from "../memory/types";
import {
  queueAddBody,
  setAddBody,
  type ItemTarget,
  type Queue,
  type QueueAnswer,
  type QueuesAnswer,
  type SetAnswer,
  type SetsAnswer,
  type TraceSet,
} from "./traceLists";

/** Whether the host makes and changes sets and queues (`traceLists`): without, they are only read. */
export const canChangeLists = () => transport().capabilities.traceLists === true;

/** Read once per selection and `days`, again on `reload`: `undefined` while reading, `null` where the server
 * doesn't answer the op (from before sets and queues). */
function useRead<T>(sel: Selection, body: Record<string, unknown> | null): { a: T | null | undefined; reload: () => void; error: unknown } {
  const key = JSON.stringify([sel.org, sel.team, sel.branch, body]);
  const [beat, setBeat] = useState(0);
  const [got, setGot] = useState<{ key: string; a: T | null; error?: unknown } | null>(null);
  useEffect(() => {
    if (!body) return;
    let live = true;
    browse<T>(body, sel).then(
      (a) => live && setGot({ key, a }),
      (error: unknown) => live && setGot({ key, a: null, error }),
    );
    return () => {
      live = false;
    };
  }, [key, beat]);
  const mine = got?.key === key ? got : null;
  return { a: mine ? mine.a : undefined, reload: useCallback(() => setBeat((n) => n + 1), []), error: mine?.error };
}

/** The scope's test sets (`otel_sets`). */
export const useSets = (sel: Selection, on = true) => useRead<SetsAnswer>(sel, on ? { op: "otel_sets" } : null);

/** The scope's review queues over the last `days` (`otel_queues`). */
export const useQueues = (sel: Selection, days: number, on = true) => useRead<QueuesAnswer>(sel, on ? { op: "otel_queues", days } : null);

/** One queue's items over the last `days` (`otel_queue`). */
export const useQueue = (sel: Selection, queue: string, days: number) =>
  useRead<QueueAnswer>(sel, queue ? { op: "otel_queue", queue, days } : null);

/** One set's items (`otel_set`), the first 1,000. */
export const useSet = (sel: Selection, set: string) => useRead<SetAnswer>(sel, set ? { op: "otel_set", set, limit: 1000 } : null);

/** Whether the server keeps sets and queues at all: it answers `otel_sets`. `undefined` while asking. */
export function useListsOffered(sel: Selection): boolean | undefined {
  const { a } = useSets(sel);
  return a === undefined ? undefined : a !== null;
}

/** The selection a trace's page reads, for the Add buttons deep in its parts (a span's drawer). */
export const ListsSel = createContext<Selection | null>(null);

/** "Add to test set" and "Add to review queue" for a trace or one of its spans: each opens its small form under the
 * buttons. Nothing where the host doesn't change sets and queues, or outside a trace's page. */
export function AddToLists({ target, what }: { target: ItemTarget; what: "trace" | "span" }) {
  const sel = useContext(ListsSel);
  const [open, setOpen] = useState<"set" | "queue" | null>(null);
  const [said, setSaid] = useState("");
  if (!sel || !canChangeLists()) return null;
  const toggle = (w: "set" | "queue") => {
    setSaid("");
    setOpen(open === w ? null : w);
  };
  const done = (text: string) => {
    setOpen(null);
    setSaid(text);
  };
  return (
    <div className="tl-add" data-lists-on={what}>
      <div className="tf-bar" role="group" aria-label={`Add this ${what} to a list`}>
        <button type="button" className={`tv-f${open === "set" ? " on" : ""}`} aria-expanded={open === "set"} onClick={() => toggle("set")}>
          Add to test set
        </button>
        <button type="button" className={`tv-f${open === "queue" ? " on" : ""}`} aria-expanded={open === "queue"} onClick={() => toggle("queue")}>
          Add to review queue
        </button>
        {said && (
          <span className="tr-small tv-ok" role="status">
            {said}
          </span>
        )}
      </div>
      {open === "set" && <AddToSet sel={sel} target={target} what={what} onDone={done} onCancel={() => setOpen(null)} />}
      {open === "queue" && <AddToQueue sel={sel} target={target} what={what} onDone={done} onCancel={() => setOpen(null)} />}
    </div>
  );
}

/** Whether a span's drawer can add to sets and queues: on a trace's page, where the host changes them. */
export function useCanAddToLists(): boolean {
  return !!useContext(ListsSel) && canChangeLists();
}

/** One of the Add forms, opened from elsewhere (a span drawer's menu): the set's or the queue's, told when done. */
export function AddToListForm({
  target,
  what,
  which,
  onDone,
  onCancel,
}: {
  /** One item, or several ticked in the list: each added to the one list picked. */
  target: ItemTarget | ItemTarget[];
  what: "trace" | "span";
  which: "set" | "queue";
  onDone: (said: string) => void;
  onCancel: () => void;
}) {
  const sel = useContext(ListsSel);
  if (!sel || !canChangeLists()) return null;
  return which === "set" ? (
    <AddToSet sel={sel} target={target} what={what} onDone={onDone} onCancel={onCancel} />
  ) : (
    <AddToQueue sel={sel} target={target} what={what} onDone={onDone} onCancel={onCancel} />
  );
}

const NEW = "\u0000new";

/** The list to add to, or a new one by name: a menu of the lists, and "New …" with a name box. */
function ListPick<L extends { id: string; name: string }>({
  lists,
  what,
  on,
  set,
  name,
  setName,
}: {
  lists: L[] | undefined;
  what: string;
  on: string;
  set: (v: string) => void;
  name: string;
  setName: (v: string) => void;
}) {
  return (
    <>
      <label className="tf-label">
        {what[0]!.toUpperCase() + what.slice(1)}
        <select className="tf-input" value={on} onChange={(e) => set(e.target.value)} disabled={!lists}>
          {!lists && <option value="">Reading…</option>}
          {lists?.map((l) => (
            <option key={l.id} value={l.id}>
              {l.name}
            </option>
          ))}
          <option value={NEW}>New {what}…</option>
        </select>
      </label>
      {on === NEW && (
        <label className="tf-label">
          Name of the new {what}
          <input className="tf-input" maxLength={120} value={name} autoFocus onChange={(e) => setName(e.target.value)} />
        </label>
      )}
    </>
  );
}

/** The list picked, made first where it is a new one: its id. */
async function listOf(sel: Selection, area: "trace_sets" | "trace_queues", on: string, name: string): Promise<{ id: string; name: string }> {
  if (on !== NEW) return { id: on, name: "" };
  const r = await call<{ set?: { id: string; name: string }; queue?: { id: string; name: string } }>(sel, area, { op: "create", name: name.trim() });
  const l = r.set ?? r.queue;
  if (!l) throw new Error("The server made no list.");
  return l;
}

/** Adds each item to the list, one after another: what it says when done ("Added to Smoke." or "Added 4 of 5 to
 * Smoke: the server refused 1."). Throws only where none was added. */
async function addEach(items: ItemTarget[], add: (t: ItemTarget) => Promise<unknown>, to: string): Promise<string> {
  let ok = 0;
  let last: unknown;
  for (const t of items) {
    try {
      await add(t);
      ok++;
    } catch (x) {
      last = x;
    }
  }
  if (!ok) throw last;
  if (ok === items.length) return items.length === 1 ? `Added to ${to}.` : `Added ${ok} to ${to}.`;
  return `Added ${ok} of ${items.length} to ${to}: the server refused ${items.length - ok} (${errorText(last)}).`;
}

function AddToSet({
  sel,
  target,
  what,
  onDone,
  onCancel,
}: {
  sel: Selection;
  target: ItemTarget | ItemTarget[];
  what: string;
  onDone: (said: string) => void;
  onCancel: () => void;
}) {
  const { a } = useSets(sel);
  const sets: TraceSet[] | undefined = a === undefined ? undefined : (a?.sets ?? []);
  const [on, setOn] = useState("");
  const [name, setName] = useState("");
  const [expected, setExpected] = useState("");
  const [label, setLabel] = useState(false);
  const [note, setNote] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const many = Array.isArray(target) ? target : [target];
  const one = many.length === 1;
  const picked = on || (sets?.length ? sets[0]!.id : sets ? NEW : "");
  return (
    <form
      className="tf-form tl-form"
      aria-label="Add to test set"
      onSubmit={(e) => {
        e.preventDefault();
        setBusy(true);
        setError("");
        listOf(sel, "trace_sets", picked, name)
          .then(async (l) => {
            const to = l.name || sets?.find((s) => s.id === l.id)?.name || "the set";
            onDone(await addEach(many, (t) => call(sel, "trace_sets", setAddBody(l.id, t, { expected: one ? expected : "", label, note })), to));
          })
          .catch((x: unknown) => {
            setBusy(false);
            setError(errorText(x));
          });
      }}
    >
      <ListPick lists={sets} what="set" on={picked} set={setOn} name={name} setName={setName} />
      {/* An expected reply is one item's: ticked together, items are added without one. */}
      {one && (
        <>
      <label className="tf-label">
        {label ? "Expected label" : "Expected reply"} (optional)
        {label ? (
          <input className="tf-input" maxLength={64} value={expected} placeholder="escalate" onChange={(e) => setExpected(e.target.value)} />
        ) : (
          <textarea className="tf-input" rows={3} maxLength={20000} value={expected} onChange={(e) => setExpected(e.target.value)} />
        )}
      </label>
      <label className="tl-check">
        <input type="checkbox" checked={label} onChange={(e) => setLabel(e.target.checked)} /> A short label, not a reply
      </label>
        </>
      )}
      <label className="tf-label">
        Note (optional)
        <input className="tf-input" maxLength={2000} value={note} onChange={(e) => setNote(e.target.value)} />
      </label>
      <div className="tf-choices">
        <button type="submit" className="tv-f on" disabled={busy || !picked || (picked === NEW && !name.trim())}>
          {one ? `Add this ${what}` : `Add these ${many.length} ${what}s`}
        </button>
        <button type="button" className="tv-f" onClick={onCancel}>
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

function AddToQueue({
  sel,
  target,
  what,
  onDone,
  onCancel,
}: {
  sel: Selection;
  target: ItemTarget | ItemTarget[];
  what: string;
  onDone: (said: string) => void;
  onCancel: () => void;
}) {
  const { a } = useQueues(sel, 1);
  const queues: Queue[] | undefined = a === undefined ? undefined : (a?.queues ?? []);
  const [on, setOn] = useState("");
  const [name, setName] = useState("");
  const [note, setNote] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const many = Array.isArray(target) ? target : [target];
  const one = many.length === 1;
  const picked = on || (queues?.length ? queues[0]!.id : queues ? NEW : "");
  return (
    <form
      className="tf-form tl-form"
      aria-label="Add to review queue"
      onSubmit={(e) => {
        e.preventDefault();
        setBusy(true);
        setError("");
        listOf(sel, "trace_queues", picked, name)
          .then(async (l) => {
            const to = l.name || queues?.find((q) => q.id === l.id)?.name || "the queue";
            onDone(await addEach(many, (t) => call(sel, "trace_queues", queueAddBody(l.id, t, note)), to));
          })
          .catch((x: unknown) => {
            setBusy(false);
            setError(errorText(x));
          });
      }}
    >
      <ListPick lists={queues} what="queue" on={picked} set={setOn} name={name} setName={setName} />
      <label className="tf-label">
        Note for the reviewer (optional)
        <input className="tf-input" maxLength={2000} value={note} onChange={(e) => setNote(e.target.value)} />
      </label>
      <div className="tf-choices">
        <button type="submit" className="tv-f on" disabled={busy || !picked || (picked === NEW && !name.trim())}>
          {one ? `Add this ${what}` : `Add these ${many.length} ${what}s`}
        </button>
        <button type="button" className="tv-f" onClick={onCancel}>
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
