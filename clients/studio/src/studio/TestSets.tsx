// Traces' Test sets tab (`#/sessions?tab=sets`): the test sets made from traces, each with how many items the
// reader reads; one opened (`?set=<id>`) lists its items, each with the input and output its span holds now, the
// reply or label it should have given and a note, and its trace a click away. An item is taken out with Remove
// (memstore's `/traces/sets {op: "remove"}`), and "Export JSONL" downloads the set as an evaluation reads it
// (`otel_set_export`). Items are added from a trace: "Add to test set" on its header or a span's drawer.
import "./trace-views.css";
import "./traces.css";
import "./trace-lists.css";
import { useState } from "react";
import { browse, call } from "../memory/api";
import { setOptions, useOption } from "../memory/hashOptions";
import { errorText } from "../transport";
import type { Selection } from "../memory/types";
import { agoOf } from "./traceFeedbackUi";
import { expectedOf, exportName, keyOf, openOf, targetOf, textOf, type SetExport, type SetItem } from "./traceLists";
import { canChangeLists, useSet, useSets } from "./traceListsUi";
import { NewButton, OtelEmpty, RowsSkeleton } from "./otelKit";

export function TestSets({ sel, onTrace }: { sel: Selection; onTrace: (id: string) => void }) {
  const [setId, setSet] = useOption("set");
  const sets = useSets(sel);
  const one = useSet(sel, setId);
  const can = canChangeLists();
  const [making, setMaking] = useState(false);
  const [name, setName] = useState("");
  const [said, setSaid] = useState<{ text: string; bad?: boolean } | null>(null);
  const [busy, setBusy] = useState(false);

  const make = () => {
    setBusy(true);
    call<{ set: { id: string } }>(sel, "trace_sets", { op: "create", name: name.trim() }).then(
      (r) => {
        setBusy(false);
        setMaking(false);
        setName("");
        sets.reload();
        setSet(r.set.id);
      },
      (e: unknown) => {
        setBusy(false);
        setSaid({ text: errorText(e), bad: true });
      },
    );
  };
  const remove = (i: SetItem) => {
    setBusy(true);
    call(sel, "trace_sets", { op: "remove", set: setId, ...targetOf(i) }).then(
      () => {
        setBusy(false);
        one.reload();
        sets.reload();
      },
      (e: unknown) => {
        setBusy(false);
        setSaid({ text: errorText(e), bad: true });
      },
    );
  };
  const exportSet = () => {
    setBusy(true);
    browse<SetExport>({ op: "otel_set_export", set: setId }, sel).then(
      (e) => {
        setBusy(false);
        const url = URL.createObjectURL(new Blob([e.jsonl], { type: "application/x-ndjson" }));
        const link = document.createElement("a");
        link.href = url;
        link.download = exportName(e.set);
        link.click();
        setTimeout(() => URL.revokeObjectURL(url), 1000);
        setSaid({ text: `Downloaded ${e.lines.toLocaleString()} ${e.lines === 1 ? "line" : "lines"}.` });
      },
      (x: unknown) => {
        setBusy(false);
        setSaid({ text: errorText(x), bad: true });
      },
    );
  };

  if (!setId)
    return (
      <section className="tl-page" aria-label="Test sets">
        {can && (
          <div className="tf-choices tl-pad">
            <NewButton open={making} onClick={() => setMaking(!making)}>
              New set
            </NewButton>
            {making && (
              <form
                className="tf-choices"
                onSubmit={(e) => {
                  e.preventDefault();
                  if (name.trim()) make();
                }}
              >
                <input className="tf-input" aria-label="Name of the new set" maxLength={120} value={name} autoFocus placeholder="Name" onChange={(e) => setName(e.target.value)} />
                <button type="submit" className="tv-f on" disabled={busy || !name.trim()}>
                  Make the set
                </button>
              </form>
            )}
            {said && (
              <span className={`tr-small ${said.bad ? "tv-bad" : "tv-ok"}`} role={said.bad ? "alert" : "status"}>
                {said.text}
              </span>
            )}
          </div>
        )}
        {sets.a === undefined ? (
          <RowsSkeleton label="Reading the sets" />
        ) : sets.a === null ? (
          <p className="ap-pad ap-error" role="alert">
            {errorText(sets.error)}
          </p>
        ) : !sets.a.sets.length ? (
          <OtelEmpty
            icon="set"
            title="No test sets yet"
            steps={[
              "Make a set and name it for what it checks (refunds, SQL answers, tone).",
              <>
                Open a trace and use &ldquo;Add to test set&rdquo; on it or on one of its spans; write the reply it should have
                given.
              </>,
              "Export the set as JSONL and run it against a new prompt or model before it ships.",
            ]}
          >
            A test set keeps real inputs from your traces with the answer each should get, so a change can be checked
            against them.
          </OtelEmpty>
        ) : (
          <table className="tv-table tl-table" data-sets={sets.a.sets.length}>
            <thead>
              <tr>
                <th>Set</th>
                <th className="tl-num">Items</th>
                <th>Made by</th>
                <th>Made</th>
              </tr>
            </thead>
            <tbody>
              {sets.a.sets.map((s) => (
                <tr key={s.id} data-set={s.name} onClick={() => setSet(s.id)}>
                  <td>
                    <button type="button" className="tv-lk" onClick={() => setSet(s.id)}>
                      {s.name}
                    </button>
                  </td>
                  <td className="tl-num">{(s.items ?? 0).toLocaleString()}</td>
                  <td>{s.created_by}</td>
                  <td>{agoOf(s.created_at)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </section>
    );

  const set = one.a?.set ?? sets.a?.sets.find((s) => s.id === setId);
  return (
    <section className="tl-page" aria-label={`Test set ${set?.name ?? ""}`}>
      <div className="tl-pad tl-head">
        <button type="button" className="ap-link tl-back" onClick={() => setOptions({ set: null })}>
          ← All test sets
        </button>
        <div className="tl-headline">
          <h2 className="tl-title">{set?.name ?? "Test set"}</h2>
          {one.a && <span className="ap-muted">{`${one.a.total.toLocaleString()} ${one.a.total === 1 ? "item" : "items"}`}</span>}
          <button type="button" className="tv-f" disabled={busy || !one.a?.total} onClick={exportSet}>
            Export JSONL
          </button>
          {said && (
            <span className={`tr-small ${said.bad ? "tv-bad" : "tv-ok"}`} role={said.bad ? "alert" : "status"}>
              {said.text}
            </span>
          )}
        </div>
      </div>
      {one.a === undefined ? (
        <p className="ap-pad ap-muted">Reading the set…</p>
      ) : one.a === null ? (
        <p className="ap-pad ap-error" role="alert">
          {errorText(one.error)}
        </p>
      ) : !one.a.items.length ? (
        <p className="ap-pad ap-muted">Nothing in this set yet: open a trace and use &ldquo;Add to test set&rdquo;.</p>
      ) : (
        <ul className="tl-items" data-items={one.a.items.length}>
          {one.a.items.map((i) => (
            <SetRow key={keyOf(i)} i={i} can={can} busy={busy} onRemove={() => remove(i)} onOpen={() => onTrace(openOf(i).open)} />
          ))}
        </ul>
      )}
    </section>
  );
}

function SetRow({ i, can, busy, onRemove, onOpen }: { i: SetItem; can: boolean; busy: boolean; onRemove: () => void; onOpen: () => void }) {
  const input = textOf(i.input);
  const output = textOf(i.output);
  const expected = expectedOf(i);
  return (
    <li className="tl-item" data-item={keyOf(i)}>
      <div className="tl-item-head">
        <strong>{i.name ?? (i.kind === "span" ? "span" : "trace")}</strong>
        {i.service && <span className="ap-muted">{i.service}</span>}
        {i.failed && <span className="tv-bad">failed</span>}
        <span className="ap-muted ap-small tl-mono">
          {i.kind === "span" ? `span ${i.span_id!.slice(0, 8)} of ` : ""}
          {i.trace_id.slice(0, 12)}
        </span>
        <span className="ap-muted ap-small">
          added by {i.mine ? "you" : (i.added_by ?? "someone")}
          {i.added_at ? ` · ${agoOf(i.added_at)}` : ""}
        </span>
        <span className="tl-grow" />
        <button type="button" className="tv-lk" onClick={onOpen}>
          Open trace
        </button>
        {can && (
          <button type="button" className="tv-lk" disabled={busy} onClick={onRemove}>
            Remove
          </button>
        )}
      </div>
      <div className="tl-io-grid">
        <div>
          <div className="tv-lb">Input</div>
          <div className="tl-io" data-io="input">
            {input || <span className="ap-muted">None recorded</span>}
          </div>
        </div>
        <div>
          <div className="tv-lb">Output</div>
          <div className="tl-io" data-io="output">
            {output || <span className="ap-muted">None recorded</span>}
          </div>
        </div>
        <div>
          <div className="tv-lb">{expected?.kind === "label" ? "Expected label" : "Expected"}</div>
          <div className="tl-io" data-io="expected">
            {expected ? expected.kind === "label" ? <span className="tf-said">{expected.text}</span> : expected.text : <span className="ap-muted">Not given</span>}
          </div>
        </div>
      </div>
      {i.note && <p className="tl-note ap-small">Note: {i.note}</p>}
    </li>
  );
}
