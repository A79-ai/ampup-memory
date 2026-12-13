// A trace of every kind, as OTLP JSON, for tools/dev/otel-traces/check.sh to send to its receiver: what memstore's
// own work doesn't make in a check's run (an outside agent's turn, in OpenInference's dialect), and the shapes a
// trace's page must draw whatever sent them (a failed tool run and its retry, a span that never ended, same-name
// siblings enough to fold, a judge call a statement, an extraction's rows with their quotes). Every word in them is
// made up. Each says the kind it must be listed as and, of its spans, what its one-line summary must count.
//
// Three more, for what a deployment's traces showed no view read: an agent's turn whose sender names no kind and
// speaks OpenTelemetry's GenAI dialect (told an agent's by its model calls coming with a tool's run), a record read
// for a kind of thing it was offered (`extract_goal`, whose reply's rows are the offer's own shape), and a question
// routed to a line of advice as a trace of its own (`advice_decide`).
//
// And a session ([`SESSION`]): three turns of one conversation, which name its id, then what memory did with it: an
// extraction whose root links to the turn that caused it, and a fact check whose root links to that extraction and
// names no session (a round's fact check judges several records), so it is reached by its link alone.

type Attr = string | number | boolean;
type SpanIn = {
  id: number;
  parent?: number;
  name: string;
  /** Seconds from the trace's start. */
  at: number;
  /** Seconds it took; none for a span that never ended. */
  took?: number;
  kind?: number;
  attrs?: Record<string, Attr>;
  error?: string;
  events?: { name: string; attrs: Record<string, Attr> }[];
  /** The spans of other traces it links to (`ampup.link.kind` = `caused_by`): a fixture's number and a span's. */
  causedBy?: [n: number, id: number][];
};

export interface Fixture {
  name: string;
  traceId: string;
  /** The kind the receiver must list it as. */
  kind: string;
  /** The view Studio must open it in: its kind's own, or `generic` for a kind no view was written for. */
  view: string;
  /** Its list summary, as that view must write it. */
  summary: string;
  /** The OTLP/HTTP JSON export. */
  body: unknown;
  /** It holds the shapes an agent's waterfall must draw (a fold, a recovered failure, a span that never ended). */
  shapes?: boolean;
}

const any = (v: Attr) =>
  typeof v === "string"
    ? { stringValue: v }
    : typeof v === "boolean"
      ? { boolValue: v }
      : Number.isInteger(v)
        ? { intValue: String(v) }
        : { doubleValue: v };
const kvs = (a: Record<string, Attr>) =>
  Object.entries(a).map(([key, v]) => ({ key, value: any(v) }));
const hex = (n: number, len: number) => n.toString(16).padStart(len, "0");
/** Fixture `n`'s trace id, and the id of its span `id`. */
const traceIdOf = (n: number) => `f1c7${hex(n, 4)}${"0".repeat(24)}`;
const spanIdOf = (n: number, id: number) => `${hex(n, 4)}${hex(id, 12)}`;

/** One trace's export: `spans` of `service`, sent by instrumentation `scope`, starting at `t0` (ns). */
function trace(
  n: number,
  service: string,
  scope: string,
  t0: bigint,
  spans: SpanIn[],
): { traceId: string; body: unknown } {
  const traceId = traceIdOf(n);
  const ns = (s: number) => (t0 + BigInt(Math.round(s * 1e9))).toString();
  return {
    traceId,
    body: {
      resourceSpans: [
        {
          resource: { attributes: kvs({ "service.name": service }) },
          scopeSpans: [
            {
              scope: { name: scope },
              spans: spans.map((s) => ({
                traceId,
                spanId: `${hex(n, 4)}${hex(s.id, 12)}`,
                ...(s.parent != null
                  ? { parentSpanId: `${hex(n, 4)}${hex(s.parent, 12)}` }
                  : {}),
                name: s.name,
                kind: s.kind ?? 1,
                startTimeUnixNano: ns(s.at),
                endTimeUnixNano: s.took == null ? "0" : ns(s.at + s.took),
                attributes: kvs(s.attrs ?? {}),
                ...(s.causedBy
                  ? {
                      links: s.causedBy.map(([of, id]) => ({
                        traceId: traceIdOf(of),
                        spanId: spanIdOf(of, id),
                        attributes: kvs({ "ampup.link.kind": "caused_by" }),
                      })),
                    }
                  : {}),
                ...(s.events
                  ? {
                      events: s.events.map((e) => ({
                        name: e.name,
                        timeUnixNano: ns(s.at + (s.took ?? 0)),
                        attributes: kvs(e.attrs),
                      })),
                    }
                  : {}),
                status: s.error
                  ? { code: 2, message: s.error }
                  : { code: s.took == null ? 0 : 1 },
              })),
            },
          ],
        },
      ],
    },
  };
}

const SYSTEM =
  "You are the support desk's agent for a shop that sells bicycle parts. Answer from the order system and the help pages. Never promise a refund.";

/** An OpenInference model call: the messages it was sent, flattened as OpenInference flattens them, and its reply. */
function llm(
  id: number,
  at: number,
  took: number,
  sent: [role: string, content: string][],
  reply: string,
  tokens: [number, number],
  cost: number,
): SpanIn {
  const attrs: Record<string, Attr> = {
    "openinference.span.kind": "LLM",
    "llm.model_name": "sample-large-1",
    "llm.token_count.prompt": tokens[0],
    "llm.token_count.completion": tokens[1],
    "llm.cost.total": cost,
    "llm.invocation_parameters": JSON.stringify({ temperature: 0.2, max_tokens: 2048 }),
    "gen_ai.server.time_to_first_token": Math.min(0.9, took / 4),
    "llm.tools.0.tool.json_schema": JSON.stringify({ name: "lookup_order", description: "An order by its number" }),
    "llm.tools.1.tool.json_schema": JSON.stringify({ name: "run_query", description: "A read-only query of the stock table" }),
    "llm.tools.2.tool.json_schema": JSON.stringify({ name: "read_page", description: "A help page by its path" }),
  };
  [["system", SYSTEM] as [string, string], ...sent].forEach(([role, content], i) => {
    attrs[`llm.input_messages.${i}.message.role`] = role;
    attrs[`llm.input_messages.${i}.message.content`] = content;
  });
  attrs["llm.output_messages.0.message.role"] = "assistant";
  attrs["llm.output_messages.0.message.content"] = reply;
  return { id, parent: 1, name: "ChatModel", at, took, kind: 3, attrs };
}

const tool = (
  id: number,
  name: string,
  at: number,
  took: number | undefined,
  input: string | null,
  output: string | null,
  error?: string,
): SpanIn => ({
  id,
  parent: 1,
  name,
  at,
  took,
  attrs: {
    "openinference.span.kind": "TOOL",
    "tool.name": name,
    ...(input != null ? { "input.value": input } : {}),
    ...(output != null ? { "output.value": output } : {}),
  },
  ...(error
    ? {
        error,
        events: [
          { name: "exception", attrs: { "exception.type": "ToolError", "exception.message": error } },
        ],
      }
    : {}),
});

function agent(t0: bigint) {
  const ask =
    "Order 4417 says delivered but the customer has no parcel. What happened, and is the rear derailleur they want in stock?";
  const plan = "I'll look the order up, then check stock for the derailleur.";
  const order = '{"order": 4417, "status": "delivered", "carrier": "post", "left_with": "neighbour at no. 12"}';
  const failed = "exit 127: psql: command not found";
  const recover = "The query tool isn't available that way. I'll use the stock query instead.";
  const stock = '[{"sku": "RD-8100", "name": "rear derailleur, 11 speed", "in_stock": 3}]';
  const answer =
    "The parcel was left with the neighbour at no. 12, by the carrier's note. The 11-speed rear derailleur is in stock: 3 left.";
  const pages = ["delivery", "returns", "carriers", "stock", "contact", "warranty"];
  const spans: SpanIn[] = [
    {
      id: 1,
      name: "support.reply",
      at: 0,
      took: 41,
      attrs: {
        "openinference.span.kind": "AGENT",
        "input.value": ask,
        "output.value": answer,
        "session.id": "fixture-session-1",
      },
    },
    llm(2, 0.1, 4.2, [["user", ask]], plan, [1840, 96], 0.011),
    tool(3, "lookup_order", 4.4, 0.6, '{"order": 4417}', order),
    llm(4, 5.1, 3.6, [["user", ask], ["assistant", plan], ["tool", order]], "Now the stock.", [2110, 64], 0.012),
    tool(5, "run_query", 8.8, 2.1, '{"sql": "select sku, name, in_stock from stock where name like \'%derailleur%\'"}', null, failed),
    llm(6, 11, 5.4, [["user", ask], ["assistant", plan], ["tool", order], ["assistant", "Now the stock."], ["tool", failed]], recover, [2390, 71], 0.014),
    // The same tool again after its failure: a retry, which recovers it.
    tool(7, "run_query", 16.5, 1.4, '{"table": "stock", "like": "derailleur"}', stock),
    // Six pages read side by side: same-name siblings enough to fold into one row.
    ...pages.map((p, i) =>
      tool(8 + i, "read_page", 18 + i * 0.05, 1.2 + i * 0.3, `{"path": "help/${p}"}`, `# ${p}\n\nWhat the shop says about ${p}.`),
    ),
    // A tool run whose arguments never came (an adapter that sends none), and one that never ended.
    tool(14, "note_customer", 21.5, 0.3, null, "noted"),
    tool(15, "fetch_tracking", 22, undefined, '{"carrier": "post", "order": 4417}', null),
    llm(16, 23, 18, [["user", ask], ["assistant", plan], ["tool", order], ["assistant", "Now the stock."], ["tool", failed], ["assistant", recover], ["tool", stock]], answer, [3120, 188], 0.021),
  ];
  return {
    ...trace(1, "fixture-support-agent", "openinference.instrumentation.sample", t0, spans),
    name: "an outside agent's turn (OpenInference)",
    kind: "agent",
    view: "agent",
    summary: "4 calls · 11 tools · 1 error, recovered",
    shapes: true,
  };
}

const RUBRIC =
  "Answer each question about the text.\n\nv (one of 4): What kind of statement is it?\n  - fact: true until someone changes it\n  - transient: true for an hour or a day\n  - action: something done or to do\n  - low_value: too vague to help anyone\n\np (how likely, 0 to 1): This statement reveals private money or health matters of a named person.\n";

function judge(t0: bigint, n = 2, root: Partial<SpanIn> = {}) {
  // [statement, verdict, confidence, private]
  const items: [string, string, number, number][] = [
    ["widgets (changed in): pull request 12 of the widgets repository", "transient", 0.83, 0.05],
    ["deploy job (how it works): The deploy job retries a failed step three times before it stops", "fact", 0.75, 0.02],
    ["gateway (how it works): The gateway times a request out after 30 seconds", "fact", 0.99, 0.02],
    ["warehouse feed (how it works): Stock counts are read from the warehouse feed every ten minutes", "fact", 0.98, 0.02],
    ["release (how it works): A release tag is cut only from the main branch", "fact", 0.96, 0.02],
    ["search index (how it works): The search index is rebuilt by the worker, never by the web server", "fact", 0.98, 0.02],
    ["orders (how it works): Order numbers are never reused", "fact", 0.99, 0.02],
    ["sizes (how it works): Sizes are bytes of the trimmed text", "fact", 0.42, 0.02],
    ["widgets (command): make lint", "action", 0.57, 0.01],
    ["widgets (command): make test", "action", 0.44, 0.01],
    ["widgets (command): make release-notes", "action", 0.72, 0.02],
    ["pay bands (owner): Robin's pay band is being reviewed this quarter", "fact", 0.61, 0.93],
  ];
  const dropped = (v: string, p: number) => (p >= 0.85 ? "private" : v !== "fact" ? v : null);
  const kept = items.filter(([, v, , p]) => !dropped(v, p)).length;
  const spans: SpanIn[] = [
    {
      id: 1,
      name: "fact_check",
      at: 0,
      took: 0.34,
      attrs: {
        "memstore.task": "fact_check",
        "ampup.trace.kind": "judge",
        "ampup.trace.records": 1,
        "ampup.trace.kept": kept,
        "ampup.trace.dropped": items.length - kept,
      },
      ...root,
    },
    ...items.map(([said, v, conf, p], i): SpanIn => {
      const why = dropped(v, p);
      return {
        id: 2 + i,
        parent: 1,
        name: "chat judge-small-1",
        at: 0.01 + (i % 8) * 0.004 + Math.floor(i / 8) * 0.16,
        took: 0.12 + (i % 5) * 0.01,
        kind: 3,
        attrs: {
          "gen_ai.operation.name": "chat",
          "gen_ai.provider.name": "sample",
          "gen_ai.request.model": "judge-small-1",
          "gen_ai.usage.input_tokens": 1480,
          "gen_ai.usage.output_tokens": 9,
          "gen_ai.usage.cost": 0.00004,
          "memstore.decisions": true,
          "memstore.task": "fact_check",
          "gen_ai.system_instructions": JSON.stringify([{ type: "text", content: RUBRIC }]),
          "gen_ai.input.messages": JSON.stringify([
            { role: "user", parts: [{ type: "text", content: `Statement: ${said}` }] },
          ]),
          "gen_ai.output.messages": JSON.stringify([
            {
              role: "assistant",
              finish_reason: "stop",
              parts: [{ type: "text", content: `v: ${v} (confidence ${conf.toFixed(2)})\np: ${p.toFixed(2)} likely` }],
            },
          ]),
          "ampup.judge.outcome": why ? "dropped" : "kept",
          ...(why ? { "ampup.judge.reason": why } : {}),
        },
      };
    }),
  ];
  return {
    ...trace(n, "fixture-memory", "memstore", t0, spans),
    name: "a fact check: a judge call a statement",
    kind: "judge",
    view: "judge",
    summary: `${kept} kept · ${items.length - kept} dropped`,
  };
}

function extraction(t0: bigint, n = 3, conversation = "fixture-episode-1", root: Partial<SpanIn> = {}) {
  const record = [
    "User: the stock page shows 3 derailleurs but the warehouse says 5",
    "Agent: The stock page reads the warehouse feed every ten minutes, so it can lag a delivery. The feed's last run was 14:10.",
    "User: ok, and who owns the feed",
    "Agent: Kim's team owns the warehouse feed. I opened a ticket to shorten the interval to five minutes.",
  ].join("\n");
  const rows = [
    { kind: "how_it_works", feature: "stock page", value: "The stock page reads the warehouse feed every ten minutes", quote: "The stock page reads the warehouse feed every ten minutes" },
    { kind: "status", feature: "warehouse feed", value: "The warehouse feed last ran at 14:10", quote: "The feed's last run was 14:10" },
    { kind: "owner", feature: "warehouse feed", value: "Kim's team owns the warehouse feed", quote: "Kim's team owns the warehouse feed" },
    { kind: "next_step", feature: "warehouse feed", value: "A ticket asks to shorten the feed's interval to five minutes", quote: "I opened a ticket to shorten the interval to five minutes" },
  ];
  const spans: SpanIn[] = [
    {
      id: 1,
      name: "extract",
      at: 0,
      took: 6.2,
      attrs: {
        "memstore.task": "extract",
        "ampup.trace.kind": "extraction",
        "ampup.trace.source": "session:fixture-4417",
        "ampup.trace.facts": rows.length,
        "gen_ai.conversation.id": conversation,
      },
      ...root,
    },
    {
      id: 2,
      parent: 1,
      name: "chat reader-1",
      at: 0.05,
      took: 6.1,
      kind: 3,
      attrs: {
        "gen_ai.operation.name": "chat",
        "gen_ai.provider.name": "sample",
        "gen_ai.request.model": "reader-1",
        "gen_ai.usage.input_tokens": 14800,
        "gen_ai.usage.output_tokens": 310,
        "gen_ai.usage.cost": 0.0102,
        "memstore.task": "extract",
        "gen_ai.conversation.id": conversation,
        "gen_ai.system_instructions": JSON.stringify([
          { type: "text", content: "Write down what this record says that a team would want to remember. Answer as JSON: {\"rows\": [{kind, feature, value, quote}]}. Each quote is copied from the record." },
        ]),
        "gen_ai.input.messages": JSON.stringify([{ role: "user", parts: [{ type: "text", content: record }] }]),
        "gen_ai.output.messages": JSON.stringify([
          { role: "assistant", finish_reason: "stop", parts: [{ type: "text", content: JSON.stringify({ rows }) }] },
        ]),
      },
    },
  ];
  return {
    ...trace(n, "fixture-memory", "memstore", t0, spans),
    name: "an extraction: one record read into rows",
    kind: "extraction",
    view: "extraction",
    summary: `${rows.length} facts from 1 record`,
  };
}

function request(t0: bigint) {
  const candidates: [string, number, number][] = [
    ["Rotate the key in the secret store first, then restart the pods one at a time.", 0.91, 0.31],
    ["Old tokens stay valid for ten minutes after a rotation.", 0.84, 0.27],
    ["The release script writes signing secrets; run it only when asked.", 0.77, 1.02],
    ["Staging uses a separate key from production.", 0.22, 0.29],
    ["A key rotation was done last spring.", 0.08, 0.33],
  ];
  const spans: SpanIn[] = [
    {
      id: 1,
      name: "request",
      at: 0,
      took: 1.4,
      attrs: {
        "memstore.task": "request",
        "ampup.trace.kind": "request",
        "ampup.trace.route": "POST /advice",
      },
    },
    {
      id: 2,
      parent: 1,
      name: "chat router-1",
      at: 0.02,
      took: 0.24,
      kind: 3,
      attrs: {
        "gen_ai.operation.name": "chat",
        "gen_ai.request.model": "router-1",
        "gen_ai.usage.input_tokens": 620,
        "gen_ai.usage.output_tokens": 18,
        "gen_ai.usage.cost": 0.0003,
        "memstore.task": "request",
        "gen_ai.input.messages": JSON.stringify([
          { role: "user", parts: [{ type: "text", content: "How do I rotate the signing key?" }] },
        ]),
        "gen_ai.output.messages": JSON.stringify([
          { role: "assistant", parts: [{ type: "text", content: "kind of task: key rotation" }] },
        ]),
      },
    },
    ...candidates.map(([said, p, took], i): SpanIn => ({
      id: 3 + i,
      parent: 1,
      name: "chat judge-small-1",
      at: 0.28,
      took,
      kind: 3,
      attrs: {
        "gen_ai.operation.name": "chat",
        "gen_ai.request.model": "judge-small-1",
        "gen_ai.usage.input_tokens": 410,
        "gen_ai.usage.output_tokens": 6,
        "gen_ai.usage.cost": 0.00002,
        "memstore.decisions": true,
        "memstore.task": "decide",
        "gen_ai.system_instructions": JSON.stringify([
          { type: "text", content: "Answer each question about the text.\n\nrelevant (how likely, 0 to 1): This advice answers the question asked.\n" },
        ]),
        "gen_ai.input.messages": JSON.stringify([
          { role: "user", parts: [{ type: "text", content: `question: How do I rotate the signing key?\nadvice: ${said}` }] },
        ]),
        "gen_ai.output.messages": JSON.stringify([
          { role: "assistant", finish_reason: "stop", parts: [{ type: "text", content: `relevant: ${p.toFixed(2)} likely` }] },
        ]),
      },
    })),
  ];
  return {
    ...trace(4, "fixture-memory", "memstore", t0, spans),
    name: "a request served: a routing call, then candidates judged side by side",
    kind: "request",
    view: "request",
    summary: "POST /advice · 6 calls",
  };
}

function generic(t0: bigint) {
  const spans: SpanIn[] = [
    { id: 1, name: "nightly-report", at: 0, took: 1.1, attrs: { "job.name": "nightly-report" } },
    { id: 2, parent: 1, name: "SELECT orders", at: 0.02, took: 0.14, kind: 3, attrs: { "db.system.name": "postgresql", "db.query.summary": "SELECT orders" } },
    {
      id: 3,
      parent: 1,
      name: "chat writer-1",
      at: 0.2,
      took: 0.64,
      kind: 3,
      attrs: {
        "gen_ai.operation.name": "chat",
        "gen_ai.request.model": "writer-1",
        "gen_ai.usage.input_tokens": 3912,
        "gen_ai.usage.output_tokens": 214,
        "gen_ai.usage.cost": 0.004,
        "gen_ai.response.finish_reasons": '["stop"]',
        "gen_ai.input.messages": JSON.stringify([{ role: "user", parts: [{ type: "text", content: "Summarise last night's orders in three lines." }] }]),
        "gen_ai.output.messages": JSON.stringify([{ role: "assistant", parts: [{ type: "text", content: "41 orders, 3 returns, no stock-outs." }] }]),
      },
    },
    { id: 4, parent: 1, name: "render", at: 0.85, took: 0.08 },
    {
      id: 5,
      parent: 1,
      name: "chat writer-1",
      at: 0.94,
      took: 0.1,
      kind: 3,
      attrs: {
        "gen_ai.operation.name": "chat",
        "gen_ai.request.model": "writer-1",
        "gen_ai.usage.input_tokens": 280,
        "gen_ai.usage.output_tokens": 12,
        "gen_ai.input.messages": JSON.stringify([{ role: "user", parts: [{ type: "text", content: "Give the summary a title." }] }]),
        "gen_ai.output.messages": JSON.stringify([{ role: "assistant", parts: [{ type: "text", content: "Orders, last night" }] }]),
      },
    },
    { id: 6, parent: 1, name: "POST /reports", at: 1.05, took: 0.04, kind: 3, attrs: { "http.request.method": "POST", "http.response.status_code": 201 } },
  ];
  return {
    ...trace(5, "fixture-jobs", "sample-tracer", t0, spans),
    name: "a job no view was made for",
    kind: "generic",
    view: "generic",
    summary: "6 spans · 2 calls",
  };
}

/** A trace whose sender names a kind of its own: one no view was written for. */
function unknown(t0: bigint) {
  const spans: SpanIn[] = [
    { id: 1, name: "eval-suite", at: 0, took: 2.4, attrs: { "ampup.trace.kind": "eval_run", "ampup.trace.cases": 3 } },
    { id: 2, parent: 1, name: "case refunds", at: 0.05, took: 0.7 },
    { id: 3, parent: 1, name: "case returns", at: 0.8, took: 0.6 },
    { id: 4, parent: 1, name: "case stock", at: 1.5, took: 0.85 },
  ];
  return {
    ...trace(6, "fixture-evals", "sample-tracer", t0, spans),
    name: "a kind of its sender's own, which no view was written for",
    kind: "eval_run",
    view: "generic",
    summary: "4 spans",
  };
}

/** A long trace: more rows than a page draws at once, with failures far apart. */
function long(t0: bigint) {
  const spans: SpanIn[] = [{ id: 1, name: "nightly-sync", at: 0, took: 60 }];
  for (let i = 0; i < 199; i++)
    spans.push({
      id: 2 + i,
      parent: 1,
      name: `sync table ${i + 1}`,
      at: i * 0.3,
      took: 0.25,
      ...(i === 40 || i === 150 ? { error: "Timeout" } : {}),
    });
  return {
    ...trace(7, "fixture-jobs", "sample-tracer", t0, spans),
    name: "a long job, of 200 spans",
    kind: "generic",
    view: "generic",
    summary: "200 spans · 2 errors, recovered",
  };
}

/** An agent's turn that names no kind, in OpenTelemetry's GenAI dialect: model calls, and a tool's run named for
 * the tool alone. */
function unnamedAgent(t0: bigint) {
  const ask = "Which file sets the retry limit of the deploy job?";
  const call = (id: number, at: number, said: string, tokens: [number, number]): SpanIn => ({
    id,
    parent: 1,
    name: "chat writer-1",
    at,
    took: 1.6,
    kind: 3,
    attrs: {
      "gen_ai.operation.name": "chat",
      "gen_ai.provider.name": "sample",
      "gen_ai.request.model": "writer-1",
      "gen_ai.usage.input_tokens": tokens[0],
      "gen_ai.usage.output_tokens": tokens[1],
      "gen_ai.input.messages": JSON.stringify([{ role: "user", parts: [{ type: "text", content: ask }] }]),
      "gen_ai.output.messages": JSON.stringify([
        { role: "assistant", finish_reason: "stop", parts: [{ type: "text", content: said }] },
      ]),
    },
  });
  const spans: SpanIn[] = [
    { id: 1, name: "helper: agent.turn", at: 0, took: 5.2, attrs: { "gen_ai.agent.name": "helper" } },
    call(2, 0.1, "I'll read the job's settings.", [900, 30]),
    {
      id: 3,
      parent: 1,
      name: "Read",
      at: 1.8,
      took: 0.4,
      attrs: {
        "gen_ai.operation.name": "execute_tool",
        "gen_ai.tool.name": "Read",
        "gen_ai.tool.call.arguments": '{"path": "deploy/job.toml"}',
        "gen_ai.tool.call.result": "retries = 3",
      },
    },
    call(4, 2.4, "deploy/job.toml sets it: retries = 3.", [1100, 40]),
  ];
  return {
    ...trace(21, "fixture-helper", "sample.genai", t0, spans),
    name: "an agent's turn that names no kind (GenAI dialect, a tool span named for its tool)",
    kind: "agent",
    view: "agent",
    summary: "2 calls · 1 tool",
  };
}

/** A record read for a kind of thing it was offered: the prompt fences the record, each line numbered, and the
 * reply's rows are facts in the offer's shape. */
function goalExtraction(t0: bigint) {
  const record = [
    "1: Renewal call with the Larch account, 4 March.",
    "2: They renew for two years if the export supports Parquet by June.",
    "3: Their finance lead signs contracts over 50,000.",
    "4: Next call is set for 18 March.",
  ].join("\n");
  const facts = [
    { subject: "account:larch", predicate: "renewal_condition", value: "The export supports Parquet by June", quote: "They renew for two years if the export supports Parquet by June", at: 2 },
    { subject: "account:larch", predicate: "signer", value: "Their finance lead signs contracts over 50,000", quote: "Their finance lead signs contracts over 50,000", at: 3 },
    { subject: "account:larch", predicate: "next_call", value: "2026-03-18", valid_from: "2026-03-04", time_basis: "stated", quote: "Next call is set for 18 March", at: 4 },
  ];
  const fence = "----- 5f1c0a9e77b24d10a3c2e8f6b1d4907c -----";
  const spans: SpanIn[] = [
    {
      id: 1,
      name: "extract_goal",
      at: 0,
      took: 3.4,
      attrs: {
        "memstore.task": "extract_goal",
        "ampup.trace.kind": "extraction",
        "ampup.trace.source": "crm:call:larch-0304",
        "ampup.trace.facts": facts.length,
        "gen_ai.conversation.id": "fixture-episode-2",
      },
    },
    {
      id: 2,
      parent: 1,
      name: "chat reader-1",
      at: 0.05,
      took: 3.3,
      kind: 3,
      attrs: {
        "gen_ai.operation.name": "chat",
        "gen_ai.provider.name": "sample",
        "gen_ai.request.model": "reader-1",
        "gen_ai.usage.input_tokens": 2100,
        "gen_ai.usage.output_tokens": 180,
        "gen_ai.usage.cost": 0.0021,
        "memstore.task": "extract_goal",
        "gen_ai.input.messages": JSON.stringify([
          {
            role: "user",
            parts: [
              {
                type: "text",
                content: `Write down what this call record says about the account. Write each fact as {"subject", "predicate", "value", "valid_from"?, "time_basis"?, "quote", "at"}.\nReply with JSON only: {"facts": [...]}.\n\nThe text is between the two lines that read ${fence}; each line starts with its number.\n${fence}\n${record}\n${fence}\n`,
              },
            ],
          },
        ]),
        "gen_ai.output.messages": JSON.stringify([
          { role: "assistant", finish_reason: "stop", parts: [{ type: "text", content: JSON.stringify({ facts }) }] },
        ]),
      },
    },
  ];
  return {
    ...trace(22, "fixture-memory", "memstore", t0, spans),
    name: "a record read for a kind of thing it was offered (extract_goal)",
    kind: "extraction",
    view: "extraction",
    summary: `${facts.length} facts from 1 record`,
  };
}

/** The lines of advice the advice fixture is routed over, each with how likely the model found it. */
export const ADVICE = {
  frame: "The work asked for next is this kind of task:",
  lines: [
    ["Rotating a signing key without downtime", 0.91],
    ["Restoring a database from a snapshot", 0.07],
    ["Cutting a release from the main branch", 0.12],
    ["Adding a region to the deploy job", 0.04],
  ] as [string, number][],
  picked: "rotate-signing-key",
};

/** A question routed to a line of advice, as a trace of its own: one decisions call asked how likely each line is. */
function adviceRouted(t0: bigint) {
  const asked = "How do I rotate the signing key?\n\nAsked: at the start of a session";
  const spans: SpanIn[] = [
    {
      id: 1,
      name: "advice_decide",
      at: 0,
      took: 0.42,
      attrs: {
        "memstore.task": "advice_decide",
        "ampup.trace.kind": "advice",
        "ampup.trace.lines": ADVICE.lines.length,
        "ampup.trace.routed": true,
        "ampup.trace.picked": ADVICE.picked,
      },
    },
    {
      id: 2,
      parent: 1,
      name: "chat judge-small-1",
      at: 0.01,
      took: 0.4,
      kind: 3,
      attrs: {
        "gen_ai.operation.name": "chat",
        "gen_ai.provider.name": "sample",
        "gen_ai.request.model": "judge-small-1",
        "gen_ai.usage.input_tokens": 520,
        "gen_ai.usage.output_tokens": 24,
        "gen_ai.usage.cost": 0.00003,
        "memstore.decisions": true,
        "memstore.task": "advice_decide",
        "gen_ai.system_instructions": JSON.stringify([
          {
            type: "text",
            content: `Answer each question about the text.\n\n${ADVICE.lines.map(([l], i) => `line${i} (how likely, 0 to 1): ${ADVICE.frame} ${l}`).join("\n\n")}\n`,
          },
        ]),
        "gen_ai.input.messages": JSON.stringify([{ role: "user", parts: [{ type: "text", content: asked }] }]),
        "gen_ai.output.messages": JSON.stringify([
          {
            role: "assistant",
            finish_reason: "stop",
            parts: [{ type: "text", content: ADVICE.lines.map(([, p], i) => `line${i}: ${p.toFixed(2)} likely`).join("\n") }],
          },
        ]),
      },
    },
  ];
  return {
    ...trace(23, "fixture-memory", "memstore", t0, spans),
    name: "a question routed to a line of advice (advice_decide)",
    kind: "advice",
    view: "advice",
    summary: `${ADVICE.lines.length} lines · picked ${ADVICE.picked} · 1 call`,
  };
}

/** One turn of the session: an agent's, in OpenTelemetry's GenAI dialect, its root naming the session. */
function turn(
  t0: bigint,
  n: number,
  took: number,
  ask: string,
  calls: [tokensIn: number, tokensOut: number, cost: number][],
  tool?: { name: string; error?: string },
) {
  const each = (took - 0.4) / (calls.length + (tool ? 1 : 0));
  const said = `Done: ${ask.toLowerCase()}`;
  const spans: SpanIn[] = [
    { id: 1, name: "assistant.turn", at: 0, took, attrs: { "ampup.trace.kind": "agent", "session.id": SESSION.id } },
    ...calls.map(([input, output, cost], i): SpanIn => ({
      id: 2 + i,
      parent: 1,
      name: "chat writer-1",
      at: 0.1 + i * each,
      took: each - 0.1,
      kind: 3,
      attrs: {
        "gen_ai.operation.name": "chat",
        "gen_ai.provider.name": "sample",
        "gen_ai.request.model": "writer-1",
        "gen_ai.usage.input_tokens": input,
        "gen_ai.usage.output_tokens": output,
        "gen_ai.usage.cost": cost,
        "session.id": SESSION.id,
        "gen_ai.input.messages": JSON.stringify([{ role: "user", parts: [{ type: "text", content: ask }] }]),
        "gen_ai.output.messages": JSON.stringify([
          { role: "assistant", finish_reason: "stop", parts: [{ type: "text", content: i + 1 < calls.length ? `Step ${i + 1} of it.` : said }] },
        ]),
      },
    })),
  ];
  if (tool)
    spans.push({
      id: 20,
      parent: 1,
      name: `execute_tool ${tool.name}`,
      at: 0.1 + calls.length * each,
      took: each - 0.1,
      attrs: {
        "gen_ai.operation.name": "execute_tool",
        "gen_ai.tool.name": tool.name,
        "gen_ai.tool.call.arguments": '{"doc": "brief"}',
        ...(tool.error ? {} : { "gen_ai.tool.call.result": "ok" }),
        "session.id": SESSION.id,
      },
      error: tool.error,
    });
  const errors = tool?.error ? " · 1 error, recovered" : "";
  return {
    ...trace(n, "fixture-assistant", "sample.genai", t0, spans),
    name: `the session's turn ${n - 10}`,
    kind: "agent",
    view: "agent",
    summary: `${calls.length} call${calls.length === 1 ? "" : "s"} · ${tool ? 1 : 0} tool${tool ? "" : "s"}${errors}`,
  };
}

/** The session the fixtures hold, and what its page must say of it: its turns in order with what they add up to,
 * then what memory did with it. Times are seconds from the fixtures' start. */
export const SESSION = {
  id: "fixture-session-brief",
  turns: [traceIdOf(11), traceIdOf(12), traceIdOf(13)],
  extraction: traceIdOf(14),
  factCheck: traceIdOf(15),
  /** Its turns took 8, 5 and 6 seconds, the first starting 41 seconds before the last ended. */
  workingMs: 19_000,
  clockMs: 41_000,
  tokens: 1200 + 80 + 1500 + 60 + 900 + 50 + 700 + 40,
  cost: 0.012 + 0.015 + 0.009 + 0.007,
  errors: 1,
  failedTurns: 0,
};

function session(t0: bigint): Fixture[] {
  const at = (s: number) => t0 + BigInt(s) * 1_000_000_000n;
  return [
    turn(at(40), 11, 8, "Prepare a brief for the meeting with the platform team", [[1200, 80, 0.012], [1500, 60, 0.015]], { name: "read_doc" }),
    turn(at(60), 12, 5, "Add the memory figures from last week", [[900, 50, 0.009]], { name: "run_query", error: "exit 1: no such table" }),
    turn(at(75), 13, 6, "Shorten it to half a page", [[700, 40, 0.007]]),
    {
      ...extraction(at(90), 14, SESSION.id, { causedBy: [[13, 1]] }),
      name: "the session's extraction, caused by its last turn",
    },
    {
      ...judge(at(100), 15, { causedBy: [[14, 1]] }),
      name: "the fact check of the session's extraction",
    },
  ];
}

/** An agent SDK's turn: the turn's span says what was asked and answered; its model calls carry usage and no text. */
function sdkTurn(t0: bigint) {
  const call = (id: number, at: number, took: number): SpanIn => ({
    id,
    parent: 1,
    name: "sample.message",
    at,
    took,
    kind: 3,
    attrs: {
      "gen_ai.operation.name": "chat",
      "gen_ai.request.model": "sample-large-1",
      "gen_ai.usage.input_tokens": 900,
      "gen_ai.usage.output_tokens": 40,
      "gen_ai.usage.cost": 0.004,
    },
  });
  const read = (id: number, at: number, path: string, got: string): SpanIn => ({
    id,
    parent: 1,
    name: "tool.Read",
    at,
    took: 0.2,
    attrs: {
      "gen_ai.operation.name": "execute_tool",
      "gen_ai.tool.name": "Read",
      "gen_ai.tool.call.arguments": JSON.stringify({ path }),
      "gen_ai.tool.call.result": got,
    },
  });
  const spans: SpanIn[] = [
    {
      id: 1,
      name: "sdk_agent.turn",
      at: 0,
      took: 6,
      attrs: {
        "gen_ai.operation.name": "agent",
        "gen_ai.input.messages": JSON.stringify([
          { role: "user", parts: [{ type: "text", content: TURN_ASKED }] },
        ]),
        "gen_ai.output.messages": JSON.stringify([
          { role: "assistant", finish_reason: "stop", parts: [{ type: "text", content: TURN_ANSWERED }] },
        ]),
      },
    },
    call(2, 0.1, 1.2),
    read(3, 1.4, "accounts/widgets.md", "Renewal: March. Owner: Kim."),
    call(4, 1.7, 1.1),
    read(5, 2.9, "accounts/widgets-notes.md", "Asked for a quote on 40 more seats."),
    call(6, 3.2, 2.7),
  ];
  return {
    ...trace(8, "fixture-sdk-agent", "sample-tracer", t0, spans),
    name: "an agent SDK's turn, whose model calls carry no text",
    kind: "agent",
    view: "agent",
    summary: "3 calls · 2 tools",
  };
}
export const TURN_ASKED = "When is the widgets account's renewal due?";
export const TURN_ANSWERED = "The widgets account's renewal is due in March.";

/** A trace of each kind, the first starting at `t0` (ns since the epoch; in the last day, none ending after now),
 * then the session's ([`SESSION`]). */
export function fixtures(t0: bigint): Fixture[] {
  const gap = 5_000_000_000n;
  return [
    ...[agent, judge, extraction, request, generic, unknown, long, sdkTurn].map((f, i) => f(t0 + BigInt(i) * gap)),
    ...session(t0),
    ...[unnamedAgent, goalExtraction, adviceRouted].map((f, i) => f(t0 + BigInt(120 + i * 10) * 1_000_000_000n)),
  ];
}
