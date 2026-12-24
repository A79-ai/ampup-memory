// run.mjs SCENARIO MEM [CLAUDE]: scenarios.py's runs, driven through the TypeScript SDK against the AmpUp Memory
// server at MEM. CLAUDE is the program to run in place of Claude Code (`claude.py`, which records or plays back).
import { createSdkMcpServer, tool } from "@anthropic-ai/claude-agent-sdk";
import { z } from "zod";
import { AmpUpMemory } from "ampup-memory";
import { ClaudeAgentMemory } from "ampup-memory/integrations/claude-agent-sdk";
import { instrument } from "ampup-memory/tracing";

const [name, mem, claude] = process.argv.slice(2);
const { query } = instrument({ endpoint: `${mem}/v1/traces`, readers: "group:local" });

const PRICES = { "A-1": 1250, "B-2": 399 };
const text = (t, extra = {}) => ({ content: [{ type: "text", text: t }], ...extra });
const lookupPrice = tool("lookup_price", "The price in cents of one product by its SKU.", { sku: z.string() }, async ({ sku }) =>
  sku in PRICES ? text(String(PRICES[sku])) : text(`no product ${sku}`, { isError: true }),
);
const shipQuote = tool("ship_quote", "A shipping quote in cents for a SKU.", { sku: z.string() }, async ({ sku }) => {
  throw new Error(`the shipping service is down (asked for ${sku})`);
});

const memory = () => new ClaudeAgentMemory({ memory: new AmpUpMemory(mem, null) });
const options = (m, extra = {}) =>
  m.options({
    model: "haiku",
    systemPrompt: "You are a careful shop assistant.",
    mcpServers: { shop: createSdkMcpServer({ name: "shop", tools: [lookupPrice, shipQuote] }) },
    allowedTools: ["mcp__shop__lookup_price", "mcp__shop__ship_quote", "Task", "Agent"],
    disallowedTools: ["Bash", "Read", "Write", "Edit", "Glob", "Grep", "WebFetch", "WebSearch", "NotebookEdit"],
    agents: {
      checker: {
        description: "Double-checks one SKU's price with lookup_price.",
        prompt: "Look up the SKU you are given with lookup_price and report the price.",
        tools: ["mcp__shop__lookup_price"],
        model: "haiku",
      },
    },
    ...(claude ? { pathToClaudeCodeExecutable: claude } : {}),
    ...extra,
  });

async function drain(stream, stopAfter = Infinity, onResult = () => {}) {
  const ids = [];
  for await (const m of stream) {
    if (m.type !== "result") continue;
    ids.push(m.session_id);
    onResult(ids.length);
    if (ids.length >= stopAfter) break;
  }
  return ids;
}

const user = (content) => ({ type: "user", message: { role: "user", content }, parent_tool_use_id: null, session_id: "" });

/** One streaming-input `query()`, each prompt after the answer to the one before. */
async function conversation(prompts, extra) {
  const m = memory();
  const gates = prompts.map(() => Promise.withResolvers());
  async function* asked() {
    for (const [i, p] of prompts.entries()) {
      if (i) await gates[i - 1].promise;
      yield user(p);
    }
    await gates[prompts.length - 1].promise;
  }
  await drain(query({ prompt: asked(), options: options(m, extra) }), prompts.length, (n) => gates[n - 1].resolve());
  return m;
}

async function once(prompt, extra) {
  const m = memory();
  return [m, await drain(query({ prompt, options: options(m, extra) }))];
}

async function twice(extra) {
  const [first, ids] = await once("What does A-1 cost? Use lookup_price.");
  await first.end({ outcome: "correct", reward: 1, reason: "first answer right" });
  const [second] = await once("And B-2? Use lookup_price.", { resume: ids.at(-1), ...extra });
  await second.end({ outcome: "correct", reward: 1, reason: "second answer right" });
}

const right = { outcome: "correct", reward: 1, reason: "the program checked it" };
const SCENARIOS = {
  oneshot: async () => {
    const [m] = await once(
      "Use lookup_price for A-1 and C-3 (one call each), then give the total in dollars of the ones that exist.",
    );
    await m.end(right);
  },
  // The TypeScript SDK has no client object: a conversation is a streaming-input query().
  client_two_queries: async () =>
    (await conversation(["What does A-1 cost? Use lookup_price.", "And B-2? Use lookup_price."])).end(right),
  streaming_input: async () =>
    (await conversation(["What does A-1 cost? Use lookup_price.", "And C-3? Use lookup_price."])).end(right),
  subagent_foreground: async () => {
    const [m] = await once(
      "Ask the checker sub-agent for B-2's price and wait for its answer (do not run it in the background), then " +
        "tell me the price in dollars.",
    );
    await m.end(right);
  },
  // Read to its end, as a TypeScript program does: Claude Code's own run on the sub-agent's report is a trace too.
  subagent_background: async () => {
    const [m] = await once(
      "Start the checker sub-agent on B-2 in the background, then without waiting use lookup_price on A-1 and tell me its price.",
    );
    await m.end(right);
  },
  tool_raises: async () => {
    const [m] = await once("Get a shipping quote for A-1 with ship_quote. If it fails, say so.");
    await m.end({ outcome: "failed", reward: -1, reason: "no quote" });
  },
  resume: () => twice(),
  resume_fork: () => twice({ forkSession: true }),
};

await SCENARIOS[name]();
// No flush: a program that ends by itself sends its traces first.
