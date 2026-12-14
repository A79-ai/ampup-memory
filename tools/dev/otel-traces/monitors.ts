// What tools/dev/otel-traces/check.sh asserts of trace monitoring as Studio's OpenTelemetry page (Dashboard, Prompts, Alerts) and
// a trace's auto-scores read it (traceMonitors.ts): on its own receiver alone (it writes), as its one caller (an
// admin of the memory it serves),
//   - a scoring rule set, then four traces of a service of their own sent: the failed tool run of one is scored on
//     its span (`source: "auto"`, the rule's name), as the trace's page marks it, and `otel_scores` lists the trace;
//     a trace that came before the rule is not scored;
//   - two versions of one prompt, each called twice, the newer with bad feedback: listed newest first, side by side,
//     with the newer's bad rate marked worse than the previous's;
//   - the service's figures over a day: a point an hour (24), every bucket listed, the four traces in the total and
//     in the bars, the empty hours said to be empty, latency a gap there, and grouped by model, the model called;
//   - an alert rule set on the service's traces with the caller's webhook (a listener on this machine): evaluated,
//     it fires and is sent (204), the listener gets the rule and the figure and no word of a trace; the firing is
//     read back; evaluated again, it is held; the webhook is shown masked. Then the rules and the webhook go.
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import {
  alertRuleBody,
  barsOf,
  bucketsOf,
  emptyBuckets,
  groupsOf,
  maskedUrl,
  promptGroups,
  scoreRuleBody,
  scoresBySpan,
  versionChange,
  type Evaluated,
  type MetricsAnswer,
  type MonitorsList,
  type PromptsAnswer,
  type Score,
  type ScoredTraces,
} from "../../../clients/studio/src/studio/traceMonitors";
import { feedbackBody } from "../../../clients/studio/src/studio/traceFeedback";
import type { Browse } from "./check";
import type { Post } from "./feedback";
import type { Fixture } from "./fixtures";
import { agentSpan, chat, export2, spanIdOf, tool, traceIdOf, type SpanIn2 } from "./fixtures2";

const SERVICE = "fixture-monitored";
const ASKED = "Summarise ticket 4471 for the on-call engineer.";

/** Fixture `n`: an agent's turn whose one model call says it was made from `prompt` at `version`; with `failed`, its
 * tool run fails. */
function monitored(n: number, t0: bigint, prompt: string, version: string, failed: boolean) {
  const spans: SpanIn2[] = [
    agentSpan(1, undefined, "summariser", 0, 3),
    chat(2, 1, 0.1, 1.2, ASKED, "Ticket 4471: the export job stalls on large files.", [500, 40], 0.003, {
      "gen_ai.prompt.name": prompt,
      "gen_ai.prompt.version": version,
    }),
    tool(3, 1, "read_ticket", 1.5, 0.4, '{"ticket": 4471}', failed ? null : '{"status": "open"}', failed ? "ticket store timed out" : undefined),
  ];
  return export2(n, SERVICE, t0, spans);
}

export async function checkMonitors(
  browse: Browse,
  post: Post,
  say: (line: string) => void = console.log,
  opts: { fixtures?: Fixture[] } = {},
): Promise<boolean> {
  if (!opts.fixtures?.length) {
    say("monitors: not checked (no fixtures were sent here, and the check doesn't write to a receiver it didn't fill)");
    return true;
  }
  const failed: string[] = [];
  const write = async <T>(path: string, body: Record<string, unknown>): Promise<T | null> => {
    const r = await post(path, body);
    if (r.status !== 200) {
      failed.push(`${path} ${JSON.stringify(body)} was answered ${r.status}: ${JSON.stringify(r.body)}`);
      return null;
    }
    return r.body as T;
  };
  const monitors = <T>(body: Record<string, unknown>) => write<T>("/traces/monitors", body);
  const run = `${Date.now()}`;
  const prompt = `check-summary-${run}`;
  const scoreRule = `check-tool-failed-${run}`;
  const alertRule = `check-traces-${run}`;

  // A trace sent before the rule: never scored by it.
  const t0 = BigInt(Date.now() - 90_000) * 1_000_000n;
  const at = (s: number) => t0 + BigInt(s) * 1_000_000_000n;
  const before = monitored(0x50, at(0), prompt, "1", true);
  await post("/v1/traces", before.body as object);
  if (!(await monitors(scoreRuleBody({ name: scoreRule, check: "tool_failed" })))) return report(say, failed);
  const sent = [monitored(0x51, at(10), prompt, "1", false), monitored(0x52, at(20), prompt, "2", true), monitored(0x53, at(30), prompt, "2", false)];
  for (const f of sent) {
    const r = await post("/v1/traces", f.body as object);
    if (r.status !== 200) failed.push(`/v1/traces refused a monitored fixture: ${r.status}`);
  }

  // The failed tool run after the rule: scored on its span, as the trace's page reads it.
  const scoredTrace = traceIdOf(0x52);
  const toolSpan = spanIdOf(0x52, 3);
  const page = await browse<{ scores?: Score[] }>({ op: "otel_trace", trace_id: scoredTrace });
  const onSpan = scoresBySpan(page.scores).get(toolSpan) ?? [];
  if (!onSpan.some((s) => s.rule === scoreRule && s.source === "auto"))
    failed.push(`the failed tool run's span reads scores ${JSON.stringify(page.scores)}, not ${scoreRule} (auto)`);
  const early = await browse<{ scores?: Score[] }>({ op: "otel_trace", trace_id: before.traceId });
  if ((early.scores ?? []).some((s) => s.rule === scoreRule)) failed.push("a trace sent before the rule was scored by it");
  const listed = await browse<ScoredTraces>({ op: "otel_scores", days: 1 });
  const row = listed.traces.find((t) => t.trace_id === scoredTrace);
  if (row?.rules[scoreRule] !== 1) failed.push(`otel_scores lists the scored trace as ${JSON.stringify(row)}`);
  if (listed.traces.some((t) => t.trace_id === traceIdOf(0x53))) failed.push("otel_scores lists a trace nothing was found in");

  // Two versions of the prompt: the newer with bad feedback on its call, the older with good.
  const call = (n: number) => ({ trace_id: traceIdOf(n), span_id: spanIdOf(n, 2) });
  await write("/traces/feedback", feedbackBody(call(0x51), { value: "good" }));
  await write("/traces/feedback", feedbackBody(call(0x53), { value: "bad" }));
  const prompts = await browse<PromptsAnswer>({ op: "otel_prompts", days: 1 });
  const group = promptGroups(prompts.versions).find((g) => g.name === prompt);
  if (!group || group.versions.map((v) => v.version).join(",") !== "2,1")
    failed.push(`the prompt's versions read ${JSON.stringify(group?.versions.map((v) => v.version))}, not 2 then 1`);
  else {
    const [v2, v1] = group.versions as [(typeof group.versions)[0], (typeof group.versions)[0]];
    if (v1.calls !== 2 || v2.calls !== 2) failed.push(`the versions' calls read ${v1.calls} and ${v2.calls}, not 2 and 2`);
    const change = versionChange(v2, v1);
    if (change.bad_rate.tone !== "worse" || change.bad_rate.to !== 1 || change.bad_rate.from !== 0)
      failed.push(`the newest version's bad rate reads ${JSON.stringify(change.bad_rate)}, not worse, from 0 to 1`);
    if (change.error_rate.tone !== "same") failed.push(`the error rate reads ${change.error_rate.tone}, not the same (calls failed in neither)`);
  }

  // The service's figures over a day, a point an hour.
  const m = await browse<MetricsAnswer>({ op: "otel_metrics", days: 1, service: SERVICE });
  const buckets = bucketsOf(m);
  const traces = barsOf(m, "traces");
  const p95 = barsOf(m, "p95_ms");
  const total = traces.reduce((n, b) => n + (b.value ?? 0), 0);
  if (m.step !== "hour" || buckets.length !== 24) failed.push(`a day's metrics read ${buckets.length} buckets a ${m.step}, not 24 an hour`);
  if (m.total.traces !== 4 || total !== 4) failed.push(`the service's traces read ${m.total.traces} in the total and ${total} in the bars, not 4`);
  if (m.total.calls !== 4) failed.push(`the service's model calls read ${m.total.calls}, not 4`);
  if (m.total.auto_scores !== 1) failed.push(`the service's auto-score hits read ${m.total.auto_scores}, not 1 (the trace before the rule has none)`);
  if (m.total.bad_feedback !== 1) failed.push(`the service's bad feedback reads ${m.total.bad_feedback}, not 1`);
  if (m.total.errors !== 2) failed.push(`the service's failed traces read ${m.total.errors}, not 2`);
  const empty = emptyBuckets(traces);
  if (empty < 22 || empty !== traces.filter((b) => b.value === 0).length) failed.push(`${empty} empty hours are drawn as empty, of ${24 - traces.filter((b) => (b.value ?? 0) > 0).length} with no trace`);
  if (p95.some((b) => b.empty && b.value !== null)) failed.push("an empty hour's latency is drawn as a figure, not a gap");
  const byModel = await browse<MetricsAnswer>({ op: "otel_metrics", days: 1, service: SERVICE, by: "model" });
  const models = groupsOf(byModel);
  if (models.length !== 1 || models[0]!.name !== "sample-large-1" || models[0]!.traces !== 4)
    failed.push(`grouped by model, the service reads ${JSON.stringify(models)}`);
  const none = await browse<MetricsAnswer>({ op: "otel_metrics", days: 7, service: `${SERVICE}-none` });
  if (none.series.length || bucketsOf(none).length !== 7 || emptyBuckets(barsOf(none, "traces")) !== 7)
    failed.push(`a service with no trace reads ${none.series.length} series and ${bucketsOf(none).length} days, not none and 7 empty`);

  // An alert on the service's traces, sent to a listener on this machine.
  const got: string[] = [];
  const listener = createServer((req, res) => {
    let body = "";
    req.on("data", (c: Buffer) => (body += c.toString()));
    req.on("end", () => {
      got.push(body);
      res.writeHead(204).end();
    });
  });
  await new Promise<void>((ok) => listener.listen(0, "127.0.0.1", ok));
  const hook = `http://127.0.0.1:${(listener.address() as AddressInfo).port}/hooks/secret-${run}`;
  try {
    await monitors({ op: "set_webhook", url: hook });
    await monitors(alertRuleBody({ name: alertRule, metric: "traces", over: "3", window_hours: "1", service: SERVICE }));
    const list = await monitors<MonitorsList>({ op: "list" });
    if (list?.webhook !== hook) failed.push("list doesn't read back the caller's webhook");
    if (maskedUrl(hook).includes("secret")) failed.push(`the webhook shows as ${maskedUrl(hook)}: its path is not hidden`);
    if (!list?.score_rules.some((r) => r.name === scoreRule) || !list?.alert_rules.some((r) => r.name === alertRule))
      failed.push("list doesn't read back the rules set");
    const first = await monitors<Evaluated>({ op: "evaluate" });
    const fired = first?.alerts.find((x) => x.alert === alertRule);
    if (fired?.state !== "fired" || fired.value !== 4 || fired.sent !== "sent: 204")
      failed.push(`evaluate says ${JSON.stringify(fired)}, not fired at 4 and sent (204)`);
    const sentBody = got.find((b) => b.includes(alertRule));
    if (!sentBody) failed.push(`the listener got ${got.length} bodies, none of ${alertRule}`);
    else if (sentBody.includes("4471") || sentBody.includes("export job")) failed.push("the webhook's body holds words of a trace");
    const firings = await monitors<{ firings: { alert: string; value: number }[] }>({ op: "firings", days: 1 });
    if (!firings?.firings.some((f) => f.alert === alertRule && f.value === 4)) failed.push("firings doesn't read back the alert that fired");
    const again = await monitors<Evaluated>({ op: "evaluate" });
    const held = again?.alerts.find((x) => x.alert === alertRule);
    if (!held?.state.startsWith("held")) failed.push(`evaluated again within its window, the alert says ${JSON.stringify(held)}, not held`);
  } finally {
    await monitors({ op: "delete_rule", kind: "alert", name: alertRule });
    await monitors({ op: "delete_rule", kind: "score", name: scoreRule });
    await monitors({ op: "delete_webhook" });
    listener.close();
  }
  const after = await monitors<MonitorsList>({ op: "list" });
  if (after && (after.webhook || after.alert_rules.some((r) => r.name === alertRule))) failed.push("the rules or the webhook stayed after they were deleted");
  return report(say, failed);
}

function report(say: (line: string) => void, failed: string[]): boolean {
  if (failed.length) {
    say(`FAILED monitors (${failed.length}):\n  ${failed.join("\n  ")}`);
    return false;
  }
  say("monitors ok");
  return true;
}
