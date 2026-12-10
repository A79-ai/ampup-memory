// AmpUp Memory for Mastra agents (`@mastra/core` 1.x): a processor and two tools.
//
//   const memory = new MastraAgentMemory();
//   const agent = new Agent({
//     id: "assistant", name: "Assistant", instructions: "...", model,
//     tools: { ...memory.tools },
//     inputProcessors: [memory.processor],
//     outputProcessors: [memory.processor],
//   });
//   await agent.generate("...");
//   await memory.end(); // the session's transcript; once the conversation is over
//
// One object per conversation. The processor does on each generate or stream what the plugin's prompt hook does
// once a prompt: on a user's new message it starts the session (on the first) and asks for advice, and the run gets
// the guide and what memory had as a system message. The run's text goes into the transcript. It works beside
// Mastra's own Memory (threads, working memory), which keeps the conversation's messages; this keeps what should
// outlast it. An agent made once for many conversations takes the processors per call instead:
// `agent.generate(messages, { inputProcessors: [memory.processor], outputProcessors: [memory.processor] })`
// (they replace the agent's own for that call).
import type { MastraDBMessage } from "@mastra/core/agent";
import type { ProcessInputArgs, ProcessOutputResultArgs, Processor } from "@mastra/core/processors";
import { createTool } from "@mastra/core/tools";
import { z } from "zod";
import {
  Conversation,
  REMEMBER_DESCRIPTION,
  SEARCH_DESCRIPTION,
  memoryContext,
  type ConversationOptions,
  type EndOptions,
} from "./core.js";

export class MastraAgentMemory {
  readonly conversation: Conversation;
  /** For an agent's `inputProcessors` and `outputProcessors` (both), or a call's. */
  readonly processor: Processor<"ampup-memory">;
  /** search_memory and remember_memory, for an agent's `tools`. */
  readonly tools: {
    search_memory: ReturnType<typeof searchTool>;
    remember_memory: ReturnType<typeof rememberTool>;
  };

  constructor(opts: ConversationOptions = {}) {
    const c = (this.conversation = new Conversation({ ...opts, harness: opts.harness ?? "mastra" }));
    this.processor = {
      id: "ampup-memory",
      name: "AmpUp Memory",
      processInput: async ({ messages, systemMessages }: ProcessInputArgs) => {
        const prompt = lastUserText(messages);
        const block = prompt ? await c.recall(prompt) : c.context;
        return { messages, systemMessages: [...systemMessages, { role: "system", content: memoryContext(block) }] };
      },
      processOutputResult: ({ messages, result }: ProcessOutputResultArgs) => {
        c.did(result.text ?? "");
        return messages;
      },
    };
    this.tools = { search_memory: searchTool(c), remember_memory: rememberTool(c) };
  }

  /** End the session (once): its transcript, what came of it and, if known, a reward from -1 to 1. */
  end(opts: EndOptions = {}) {
    return this.conversation.end(opts);
  }
}

function searchTool(c: Conversation) {
  return createTool({
    id: "search_memory",
    description: SEARCH_DESCRIPTION,
    inputSchema: z.object({ query: z.string().describe("Words to search for") }),
    execute: async ({ query }) => c.search(query),
  });
}

function rememberTool(c: Conversation) {
  return createTool({
    id: "remember_memory",
    description: REMEMBER_DESCRIPTION,
    inputSchema: z.object({ body: z.string().describe("What to remember") }),
    execute: async ({ body }) => c.remember(body),
  });
}

function lastUserText(messages: MastraDBMessage[]): string {
  for (let i = messages.length - 1; i >= 0; i--) {
    const m = messages[i];
    if (m.role !== "user") continue;
    const parts = m.content.parts ?? [];
    const text = parts
      .filter((p) => p.type === "text")
      .map((p) => (p as { text: string }).text)
      .join(" ");
    return text || (typeof m.content.content === "string" ? m.content.content : "");
  }
  return "";
}
