// What tools/dev/otel-traces/check.sh asserts of replaying a model call as Studio's Replay tab does it
// (traceReplay.ts): on its own receiver alone (it asks a model), whose replay model is check.sh's stub and whose own
// model calls are traced back to itself,
//   - a model call of a fixture of its own opens as its span carries it: its system and user messages, its model,
//     temperature and cap, the reply it gave with its tokens, cost and latency, and the stub's model offered;
//   - run as edited (a message changed, another model's temperature and cap), the stub answers: the reply, its
//     tokens and cost as the stub reported them, a latency, beside the original's;
//   - a span never sent answers 404, a span that is no model call 400, a model the engine doesn't offer 400;
//   - the API refusing it (the stub, asked to) is a 502 that says the API's status and its words, with no link, host,
//     address or key the API's answer named, and nothing of the provider's URL;
//   - the replay's own call is a trace of its own (`generic`), which links to the call it replayed (`replay_of`),
//     and that call's trace reads the link back.
import {
  compared,
  draftOf,
  draftProblem,
  figuresOf,
  openBody,
  runBody,
  type ReplayOpened,
  type ReplayRun,
} from "../../../clients/studio/src/studio/traceReplay";
import type { OtelTraceAnswer } from "../../../clients/studio/src/studio/otelSteps";
import type { Browse } from "./check";
import type { Post } from "./feedback";
import type { Fixture } from "./fixtures";
import { agentSpan, chat, export2, spanIdOf, tool, traceIdOf } from "./fixtures2";

const SERVICE = "fixture-replayed";
const SYSTEM = "You answer the on-call engineer in one line.";
const ASKED = "Is the payments API healthy after release 41?";
const REPLIED = "Yes: error rate is back under 0.1%.";
/** The fixture's number (fixtures2.ts numbers trace ids by it): apart from every other fixture's. */
const N = 91;

export async function checkReplay(
  browse: Browse,
  post: Post,
  say: (line: string) => void = console.log,
  opts: { fixtures?: Fixture[] } = {},
): Promise<boolean> {
  if (!opts.fixtures?.length) {
    say("replay: not checked (no fixtures were sent here, and the check doesn't ask a model on a receiver it didn't fill)");
    return true;
  }
  const failed: string[] = [];
  const t0 = BigInt(Date.now() - 60_000) * 1_000_000n;
  const sent = export2(N, SERVICE, t0, [
    agentSpan(1, undefined, "on-call", 0, 2),
    chat(2, 1, 0.1, 1.4, ASKED, REPLIED, [310, 12], 0.0021, {
      "gen_ai.system_instructions": JSON.stringify([{ type: "text", content: SYSTEM }]),
      "gen_ai.request.temperature": 0.3,
      "gen_ai.request.max_tokens": 200,
    }),
    tool(3, 1, "read_dashboard", 1.6, 0.2, '{"service": "payments"}', '{"error_rate": 0.0008}'),
  ]);
  const r = await post("/v1/traces", sent.body as object);
  if (r.status !== 200) return report(say, [`/v1/traces refused the replay fixture: ${r.status} ${JSON.stringify(r.body)}`]);
  const traceId = traceIdOf(N);
  const callId = spanIdOf(N, 2);

  // Opened as the Replay tab opens it: until the receiver has stored the trace.
  let opened: ReplayOpened | null = null;
  let last = "";
  for (let i = 0; i < 30 && !opened; i++) {
    const o = await post("/traces/replay", openBody(traceId, callId));
    if (o.status === 200) opened = o.body as ReplayOpened;
    else {
      last = `${o.status} ${JSON.stringify(o.body)}`;
      await new Promise((res) => setTimeout(res, 500));
    }
  }
  if (!opened) return report(say, [`the fixture's call never opened: ${last}`]);
  const roles = opened.messages.map((m) => m.role).join(",");
  if (roles !== "system,user") failed.push(`the call opens with messages ${roles}, not system,user`);
  if (opened.messages[0]?.content !== SYSTEM) failed.push(`its system message reads ${JSON.stringify(opened.messages[0]?.content)}`);
  if (opened.messages[1]?.content !== ASKED) failed.push(`its user message reads ${JSON.stringify(opened.messages[1]?.content)}`);
  if (opened.model !== "sample-large-1") failed.push(`its model reads ${opened.model}`);
  if (opened.params.temperature !== 0.3 || opened.params.max_tokens !== 200)
    failed.push(`its parameters read ${JSON.stringify(opened.params)}`);
  if (opened.original.reply !== REPLIED) failed.push(`its original reply reads ${JSON.stringify(opened.original.reply)}`);
  if (opened.original.tokens.input !== 310 || opened.original.tokens.output !== 12 || opened.original.cost !== 0.0021)
    failed.push(`its original figures read ${JSON.stringify(opened.original)}`);
  if (!(Number(opened.original.latency_ms) >= 1000)) failed.push(`its original latency reads ${opened.original.latency_ms}`);
  if (!opened.models.some((m) => m.model === "stub-model") || opened.default_model !== "stub-model")
    failed.push(`the models offered read ${JSON.stringify(opened.models)}, default ${opened.default_model}`);

  // Edited and run, as the tab sends it.
  const draft = draftOf(opened);
  draft.messages[1] = { role: "user", content: `${ASKED} Answer for release 42 too.` };
  draft.temperature = "0.7";
  draft.maxTokens = "300";
  const problem = draftProblem(draft, opened.limits);
  if (problem) failed.push(`the edited draft is refused by the tab: ${problem}`);
  const ran = await post("/traces/replay", runBody(traceId, callId, draft));
  if (ran.status !== 200) failed.push(`the replay was answered ${ran.status}: ${JSON.stringify(ran.body)}`);
  else {
    const run = ran.body as ReplayRun;
    if (!run.reply.includes("payments on-call")) failed.push(`the replay's reply reads ${JSON.stringify(run.reply)}, not the stub's`);
    if (run.tokens.input !== 900 || run.tokens.output !== 40 || run.cost !== 0.0002)
      failed.push(`the replay's figures read ${JSON.stringify({ tokens: run.tokens, cost: run.cost })}, not the stub's`);
    if (run.model !== "stub-chat-1" || run.asked_model !== "stub-model") failed.push(`the replay says model ${run.model}, asked ${run.asked_model}`);
    if (typeof run.latency_ms !== "number") failed.push(`the replay's latency reads ${run.latency_ms}`);
    if (run.params.temperature !== 0.7 || run.params.max_tokens !== 300) failed.push(`the replay's parameters read ${JSON.stringify(run.params)}`);
    if (run.original.reply !== REPLIED) failed.push("the replay's answer doesn't carry the original beside it");
    if (!figuresOf(run).includes("900 in · 40 out")) failed.push(`the tab's chips read ${figuresOf(run).join(" | ")}`);
    if (!compared(run.original, run).some((c) => c.startsWith("output tokens"))) failed.push("the tab compares nothing");
  }

  // What is refused: a span never sent, a span that is no model call, a model the engine doesn't offer.
  for (const [what, body, want] of [
    ["a span never sent", { op: "open", trace_id: "0".repeat(32), span_id: "0".repeat(16) }, 404],
    ["a tool run's span", { op: "open", trace_id: traceId, span_id: spanIdOf(N, 3) }, 400],
    ["a model the engine doesn't offer", { ...runBody(traceId, callId, draft), model: "nobody/no-such-model" }, 400],
  ] as const) {
    const got = await post("/traces/replay", body);
    if (got.status !== want) failed.push(`${what} was answered ${got.status}, not ${want}: ${JSON.stringify(got.body)}`);
  }

  // A provider's refusal reaches the caller as its status and its words alone: no link, host or address of it.
  const refused = await post("/traces/replay", {
    ...runBody(traceId, callId, draft),
    messages: [{ role: "user", content: "Please refuse this replay." }],
  });
  const said = JSON.stringify(refused.body);
  if (refused.status !== 502) failed.push(`a refused replay was answered ${refused.status}, not 502: ${said}`);
  if (!said.includes("400")) failed.push(`a refused replay doesn't say the API's status: ${said}`);
  for (const leak of ["://", "internal.example", "10.1.2.3", "sk-stub-secret", "127.0.0.1", "/v1"])
    if (said.includes(leak)) failed.push(`a refused replay's error names ${leak}: ${said}`);

  // The replay's own trace: generic, linking to the call it replayed, and read back from that call's trace.
  let link: { kind: string; trace: { trace_id: string; kind?: string | null } } | undefined;
  for (let i = 0; i < 40 && !link && ran.status === 200; i++) {
    const t = await browse<OtelTraceAnswer>({ op: "otel_trace", trace_id: traceId, linked_from: true, spans: false });
    link = t.links?.from?.find((l) => l.kind === "replay_of" && l.span_id === callId);
    if (!link) await new Promise((res) => setTimeout(res, 1000));
  }
  if (ran.status === 200) {
    if (!link) failed.push("no trace links to the replayed call (replay_of): the replay's own call wasn't traced");
    else {
      const own = await browse<OtelTraceAnswer>({ op: "otel_trace", trace_id: link.trace.trace_id });
      if (own.kind !== "generic") failed.push(`the replay's trace is of kind ${own.kind}, not generic`);
      if (!own.links?.to.some((l) => l.kind === "replay_of" && l.trace.trace_id === traceId))
        failed.push("the replay's trace doesn't list its link to the replayed call");
      if (!own.spans.some((s) => s.span.name?.startsWith("chat ")))
        failed.push("the replay's trace holds no model call");
    }
  }
  return report(say, failed);
}

function report(say: (line: string) => void, failed: string[]): boolean {
  if (failed.length) {
    for (const f of failed) say(`replay: FAIL ${f}`);
    return false;
  }
  say("replay ok: a model call opened as its span carries it, edited, asked again on the stub beside the original, its own trace linked back");
  return true;
}
