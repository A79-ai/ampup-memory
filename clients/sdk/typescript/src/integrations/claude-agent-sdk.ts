// AmpUp Memory for the Claude Agent SDK (TypeScript).
//
//   const memory = new ClaudeAgentMemory();
//   for await (const m of query({ prompt: "...", options: memory.options({ model: "haiku" }) })) { ... }
//   await memory.end(); // the session's transcript; once the conversation is over
//
// Hooks do what the plugin's do: UserPromptSubmit starts the session on the first prompt and hands the model what
// memory has for each prompt (additionalContext), and Stop keeps the answer for the transcript. search_memory and
// remember_memory come as an in-process MCP server. A query() run sends no SessionEnd to a program's hook
// callbacks, so `end()` closes the session.
import {
  createSdkMcpServer,
  tool,
  type HookCallbackMatcher,
  type HookEvent,
  type McpSdkServerConfigWithInstance,
  type Options,
} from "@anthropic-ai/claude-agent-sdk";
import { z } from "zod";
import {
  Conversation,
  REMEMBER_DESCRIPTION,
  SEARCH_DESCRIPTION,
  memoryContext,
  type ConversationOptions,
  type EndOptions,
} from "./core.js";

export const SERVER = "ampup-memory";

export class ClaudeAgentMemory {
  readonly conversation: Conversation;

  constructor(opts: ConversationOptions = {}) {
    this.conversation = new Conversation({ ...opts, harness: opts.harness ?? "claude-agent-sdk" });
  }

  get hooks(): Partial<Record<HookEvent, HookCallbackMatcher[]>> {
    const c = this.conversation;
    return {
      UserPromptSubmit: [
        {
          hooks: [
            async (input) => {
              if (input.hook_event_name !== "UserPromptSubmit") return {};
              // The SDK's session id, as its traces name the run: before the first recall, which opens the session.
              c.thread ??= input.session_id || undefined;
              const context = memoryContext(await c.recall(input.prompt));
              return { hookSpecificOutput: { hookEventName: "UserPromptSubmit", additionalContext: context } };
            },
          ],
        },
      ],
      Stop: [
        {
          hooks: [
            async (input) => {
              if (input.hook_event_name === "Stop") c.did(input.last_assistant_message ?? "");
              return {};
            },
          ],
        },
      ],
    };
  }

  get allowedTools(): string[] {
    return [`mcp__${SERVER}__search_memory`, `mcp__${SERVER}__remember_memory`];
  }

  /** search_memory and remember_memory, served in process. */
  mcpServer(): McpSdkServerConfigWithInstance {
    const c = this.conversation;
    const text = (t: string) => ({ content: [{ type: "text" as const, text: t }] });
    return createSdkMcpServer({
      name: SERVER,
      tools: [
        tool("search_memory", SEARCH_DESCRIPTION, { query: z.string() }, async ({ query }) => text(await c.search(query))),
        tool("remember_memory", REMEMBER_DESCRIPTION, { body: z.string() }, async ({ body }) =>
          text(await c.remember(body)),
        ),
      ],
    });
  }

  /** `base` with this memory's hooks, MCP server and tools added to any it has. */
  options(base: Options = {}): Options {
    const hooks: Partial<Record<HookEvent, HookCallbackMatcher[]>> = { ...base.hooks };
    for (const [event, matchers] of Object.entries(this.hooks) as [HookEvent, HookCallbackMatcher[]][]) {
      hooks[event] = [...(hooks[event] ?? []), ...matchers];
    }
    return {
      ...base,
      hooks,
      mcpServers: { ...base.mcpServers, [SERVER]: this.mcpServer() },
      allowedTools: [...(base.allowedTools ?? []), ...this.allowedTools],
    };
  }

  /** End the session (once): its transcript, what came of it and, if known, a reward from -1 to 1. */
  end(opts: EndOptions = {}) {
    return this.conversation.end(opts);
  }
}
