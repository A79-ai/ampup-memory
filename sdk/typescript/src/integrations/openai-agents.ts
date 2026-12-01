// AmpUp Memory for the OpenAI Agents SDK (JavaScript).
//
//   const memory = new OpenAIAgentsMemory();
//   const agent = memory.attach(new Agent({ name: "Assistant", instructions: "...", tools: [...memory.tools] }));
//   const result = await run(agent, "...", memory.runOptions());
//   await memory.end(); // the session's transcript; once the conversation is over
//
// runOptions() adds a model-input filter: on a user's new message it starts the session (on the first) and asks
// for advice, and every model call of the turn gets the guide and what memory had appended to its instructions.
// attach() keeps the agent's final output for the transcript. tools are search_memory and remember_memory.
import { tool, type Agent, type CallModelInputFilter, type FunctionTool } from "@openai/agents";
import {
  Conversation,
  REMEMBER_DESCRIPTION,
  SEARCH_DESCRIPTION,
  memoryContext,
  type ConversationOptions,
  type EndOptions,
} from "./core.js";

export class OpenAIAgentsMemory {
  readonly conversation: Conversation;
  /** search_memory and remember_memory, for an agent's `tools`. */
  readonly tools: FunctionTool<any, any, any>[];
  /** For `run(agent, input, { callModelInputFilter })`, or use runOptions(). */
  readonly callModelInputFilter: CallModelInputFilter;

  constructor(opts: ConversationOptions = {}) {
    const c = (this.conversation = new Conversation({ ...opts, harness: opts.harness ?? "openai-agents" }));
    this.tools = [
      tool({
        name: "search_memory",
        description: SEARCH_DESCRIPTION,
        parameters: {
          type: "object",
          properties: { query: { type: "string", description: "Words to search for" } },
          required: ["query"],
          additionalProperties: false,
        },
        strict: true,
        execute: async (input) => c.search(String((input as { query: string }).query)),
      }),
      tool({
        name: "remember_memory",
        description: REMEMBER_DESCRIPTION,
        parameters: {
          type: "object",
          properties: { body: { type: "string", description: "What to remember" } },
          required: ["body"],
          additionalProperties: false,
        },
        strict: true,
        execute: async (input) => c.remember(String((input as { body: string }).body)),
      }),
    ];
    this.callModelInputFilter = async ({ modelData }) => {
      const prompt = lastUserText(modelData.input);
      const block = prompt ? await c.recall(prompt) : c.context;
      const instructions = [modelData.instructions, memoryContext(block)].filter(Boolean).join("\n\n");
      return { ...modelData, instructions };
    };
  }

  /** The options `run()` takes to bring memory to each model call. */
  runOptions(): { callModelInputFilter: CallModelInputFilter } {
    return { callModelInputFilter: this.callModelInputFilter };
  }

  /** Keep `agent`'s final output for the session's transcript; the agent back. */
  attach<A extends Agent<any, any>>(agent: A): A {
    agent.on("agent_end", (_ctx: unknown, output: unknown) => {
      this.conversation.did(typeof output === "string" ? output : JSON.stringify(output));
    });
    return agent;
  }

  /** End the session (once): its transcript, what came of it and, if known, a reward from -1 to 1. */
  end(opts: EndOptions = {}) {
    return this.conversation.end(opts);
  }
}

function lastUserText(items: unknown[]): string {
  for (let i = items.length - 1; i >= 0; i--) {
    const item = items[i] as { role?: string; content?: unknown };
    if (item?.role !== "user") continue;
    if (typeof item.content === "string") return item.content;
    if (Array.isArray(item.content)) {
      return item.content
        .map((p: { text?: string }) => (typeof p?.text === "string" ? p.text : ""))
        .filter(Boolean)
        .join(" ");
    }
  }
  return "";
}
