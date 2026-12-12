// What tools/dev/otel-traces/check.sh asserts of the traces a receiver holds: read through `/browse` as Studio's
// Traces reads them, and laid out by Studio's own code (otelSteps.ts), so what is checked is what a reader sees.
//
// `check` takes how to ask `/browse` (cli.ts: over HTTP; in a signed-in console page: its own fetch), so one set of
// assertions reads a local receiver and a deployment alike.
import {
  isCall,
  isTool,
  otelSteps,
  spansOf,
  summary,
  type OtelRow,
  type OtelTracesAnswer,
  type OtelListed,
} from "../../../clients/studio/src/studio/otelSteps";

export type Browse = <T>(body: object) => Promise<T>;

/** Checks every trace `browse` lists (of `service`, where given); says what it found through `say`. */
export async function check(
  browse: Browse,
  service?: string,
  say: (line: string) => void = console.log,
  opts: { need?: boolean; settledMs?: number } = {},
): Promise<boolean> {
  const failed: string[] = [];
  const fail = (t: OtelListed, why: string) =>
    failed.push(`${t.trace_id} (${t.root}): ${why}`);

  const list = await browse<OtelTracesAnswer>({
    op: "otel_traces",
    days: 1,
    ...(service ? { service } : {}),
  });
  if (list.traces.length === 0) failed.push("no traces were listed");
  const roots = new Map<string, number>();
  let decisions = 0;
  let young = 0;
  for (const t of list.traces) {
    const { spans: rows } = await browse<{ spans: OtelRow[] }>({
      op: "otel_trace",
      trace_id: t.trace_id,
    });
    const spans = spansOf(rows);
    // A trace whose work may still be under way (its unit's span comes when the unit ends) is not judged yet.
    const last = spans.reduce((m, s) => (s.end > m ? s.end : m), 0n);
    if (
      opts.settledMs &&
      Date.now() - Number(last / 1_000_000n) < opts.settledMs
    ) {
      young++;
      continue;
    }
    roots.set(t.root, (roots.get(t.root) ?? 0) + 1);
    const ids = new Set(spans.map((s) => s.id));
    const top = spans.filter((s) => !s.parent || !ids.has(s.parent));
    // One trace, one root: a call with no unit, or a unit whose span never came, makes a trace of its own or an orphan.
    if (top.length !== 1)
      fail(
        t,
        `${top.length} spans without a parent here, not 1: ${top.map((s) => s.name).join(", ")}`,
      );
    for (const s of top) {
      // Two faults: a unit whose span never came (its calls are orphans), and a call made in no unit at all.
      if (s.parent) fail(t, `span ${s.name} names a parent that never arrived`);
      else if (isCall(s))
        fail(t, `a model call is the root: it was made in no unit of work`);
    }
    const calls = spans.filter(isCall);
    if (t.calls != null && t.calls !== calls.length)
      fail(t, `the list says ${t.calls} calls, the trace has ${calls.length}`);
    for (const c of calls) {
      const a2 = c.attrs;
      if (a2["memstore.decisions"]) decisions++;
      if (!a2["gen_ai.input.messages"])
        fail(t, `call ${c.id} has no input messages`);
      if (c.status !== 2 && !a2["gen_ai.output.messages"])
        fail(t, `call ${c.id} answered but has no output messages`);
    }
    const steps = otelSteps(spans);
    const s = summary(t.trace_id, spans, steps);
    if (!/[\p{L}\p{N}]/u.test(s.title) || /^["{[]/.test(s.title))
      fail(t, `its title reads ${JSON.stringify(s.title)}`);
    // Where the tools ran in spans of their own, those spans say each call: no reply says one again (a reply's
    // "text + tool call", re-sent in the next call's input, once read as a second reply).
    if (spans.some(isTool))
      for (const x of steps.filter((x) => x.kind === "assistant"))
        if (x.text.split("\n").some((l) => l.startsWith("calls ")))
          fail(t, `a reply of span ${x.span} repeats a tool call`);
    // Each call that answered shows its reply, right after what it was sent.
    for (const c of calls.filter((c) => c.status !== 2)) {
      const mine = steps.filter((x) => x.span === c.id).map((x) => x.kind);
      const said = steps.findIndex((x) => x.span === c.id);
      if (!mine.includes("assistant"))
        fail(t, `call ${c.id} answered but Studio shows no reply for it`);
      else if (
        steps.slice(said, said + mine.length).some((x) => x.span !== c.id)
      )
        fail(t, `call ${c.id}'s reply is not next to its prompt`);
    }
  }
  // What this run never made: a check it couldn't do, said, not passed in silence.
  const made = (k: string) => [...roots.keys()].some((r) => r === k);
  const missing = [
    decisions === 0 && "a decisions call",
    !made("extract") && "an extraction",
  ].filter(Boolean);
  if (missing.length) {
    say(`not covered: ${missing.join(", ")}`);
    // Where the run was made to cover them, a run that made none checked nothing.
    if (opts.need) failed.push(`not covered: ${missing.join(", ")}`);
  }
  say(
    `${list.traces.length} traces (of ${list.total}${young ? `; ${young} still under way, not judged` : ""}); roots: ${[...roots].map(([k, v]) => `${k} ${v}`).join(", ")}; decision calls ${decisions}`,
  );
  if (failed.length) {
    // How many of each kind: the reason with its ids and counts taken out.
    const kinds = new Map<string, number>();
    for (const f of failed) {
      const k = f
        .replace(/^\S+ \(([^)]*)\): /, "")
        .replace(/\b[0-9a-f]{16,32}\b/g, "…")
        .replace(/\d+/g, "N")
        .replace(/(reads ).*/, "$1…")
        .replace(/(not N: ).*/, "$1…");
      kinds.set(k, (kinds.get(k) ?? 0) + 1);
    }
    say(
      `by kind:\n  ${[...kinds].map(([k, n]) => `${n} × ${k}`).join("\n  ")}`,
    );
    say(`FAILED (${failed.length}):\n  ${failed.slice(0, 40).join("\n  ")}`);
    return false;
  }
  say("ok");
  return true;
}
