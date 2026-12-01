// AmpUp Memory for the Vercel AI SDK (`ai` 7): a language-model middleware and two tools.
//
//   const memory = new AiSdkMemory();
//   const model = wrapLanguageModel({ model: openai("gpt-5-mini"), middleware: memory.middleware });
//   await generateText({ model, tools: { ...memory.tools }, stopWhen: stepCountIs(5), prompt: "..." });
//   await memory.end(); // the session's transcript; once the conversation is over
//
// The middleware does on every model call what the plugin's prompt hook does once a prompt: on a user's new message
// it starts the session (on the first) and asks for advice, and the call gets the guide and what memory had as
// system text. The answer, generated or streamed, goes into the transcript. The SDK has no end-of-conversation
// event, so `end()` closes the session.
import { jsonSchema, tool, type LanguageModelMiddleware, type ToolSet } from "ai";
import {
  Conversation,
  REMEMBER_DESCRIPTION,
  SEARCH_DESCRIPTION,
  memoryContext,
  type ConversationOptions,
  type EndOptions,
} from "./core.js";

type Params = Parameters<NonNullable<LanguageModelMiddleware["transformParams"]>>[0]["params"];
type Prompt = Params["prompt"];

export class AiSdkMemory {
  readonly conversation: Conversation;
  /** For `wrapLanguageModel({ model, middleware })`. */
  readonly middleware: LanguageModelMiddleware;
  /** search_memory and remember_memory, for `tools`. */
  readonly tools: ToolSet;

  constructor(opts: ConversationOptions = {}) {
    const c = (this.conversation = new Conversation({ ...opts, harness: opts.harness ?? "vercel-ai-sdk" }));
    this.middleware = {
      specificationVersion: "v4",
      transformParams: async ({ params }) => {
        const prompt = lastUserText(params.prompt);
        const block = prompt ? await c.recall(prompt) : c.context;
        return { ...params, prompt: withSystem(params.prompt, memoryContext(block)) };
      },
      wrapGenerate: async ({ doGenerate }) => {
        const result = await doGenerate();
        for (const part of result.content) if (part.type === "text") c.did(part.text);
        return result;
      },
      wrapStream: async ({ doStream }) => {
        const { stream, ...rest } = await doStream();
        let text = "";
        const tee = new TransformStream<any, any>({
          transform(chunk, controller) {
            if (chunk?.type === "text-delta") text += chunk.delta;
            controller.enqueue(chunk);
          },
          flush() {
            c.did(text);
          },
        });
        return { stream: stream.pipeThrough(tee), ...rest };
      },
    };
    this.tools = {
      search_memory: tool({
        description: SEARCH_DESCRIPTION,
        inputSchema: jsonSchema<{ query: string }>({
          type: "object",
          properties: { query: { type: "string", description: "Words to search for" } },
          required: ["query"],
          additionalProperties: false,
        }),
        execute: async ({ query }) => c.search(query),
      }),
      remember_memory: tool({
        description: REMEMBER_DESCRIPTION,
        inputSchema: jsonSchema<{ body: string }>({
          type: "object",
          properties: { body: { type: "string", description: "What to remember" } },
          required: ["body"],
          additionalProperties: false,
        }),
        execute: async ({ body }) => c.remember(body),
      }),
    };
  }

  /** End the session (once): its transcript, what came of it and, if known, a reward from -1 to 1. */
  end(opts: EndOptions = {}) {
    return this.conversation.end(opts);
  }
}

function lastUserText(prompt: Prompt): string {
  for (let i = prompt.length - 1; i >= 0; i--) {
    const m = prompt[i];
    if (m.role === "user") {
      return m.content
        .filter((p) => p.type === "text")
        .map((p) => (p as { text: string }).text)
        .join(" ");
    }
  }
  return "";
}

// Into the leading system message where there is one (some providers take one only), else a new one first.
function withSystem(prompt: Prompt, text: string): Prompt {
  if (!text) return prompt;
  const [first, ...rest] = prompt;
  if (first?.role === "system") return [{ ...first, content: `${first.content}\n\n${text}` }, ...rest];
  return [{ role: "system", content: text }, ...prompt];
}
