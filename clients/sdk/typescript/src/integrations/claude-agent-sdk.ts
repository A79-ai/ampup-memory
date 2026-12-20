// AmpUp Memory for the Claude Agent SDK (TypeScript).
//
//   const memory = new ClaudeAgentMemory();
//   for await (const m of query({ prompt: "...", options: memory.options({ model: "haiku" }) })) { ... }
//   await memory.end(); // the session's transcript; once the conversation is over
//
// Hooks do what the plugin's do: UserPromptSubmit starts the session on the first prompt and hands the model what
// memory has for each prompt (additionalContext), and Stop keeps the answer for the transcript, and what the run's
// model calls used (read from its transcript) for the session's end. search_memory and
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
  transcriptEnds,
  type TranscriptEnds,
  usageOfTranscript,
} from "./core.js";

export const SERVER = "ampup-memory";

export class ClaudeAgentMemory {
  readonly conversation: Conversation;
  private transcript?: string; // the run's transcript, as its hooks name it
  // Where the session's transcripts ended when its first prompt came (`transcriptEnds`): what it used is what was
  // written after, as a resumed session's transcript holds the earlier runs too.
  private start?: TranscriptEnds;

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
              this.transcript = input.transcript_path || this.transcript;
              this.start ??= await transcriptEnds(this.transcript);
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
              if (input.hook_event_name !== "Stop") return {};
              c.did(input.last_assistant_message ?? "");
              // What the run's model calls used so far, for an end that comes without `end()`: `end()` reads it
              // again, whole.
              this.transcript = input.transcript_path || this.transcript;
              c.usage = (await usageOfTranscript(this.transcript, this.start)) ?? c.usage;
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

  /**
   * End the session (once): its transcript, what came of it and, if known, a reward from -1 to 1 (your program's
   * grade of the run), with what its model calls used.
   */
  async end(opts: EndOptions = {}) {
    // Read again now: at Stop the run's last reply may not be in its transcript yet.
    const c = this.conversation;
    if (!c.ended) c.usage = (await usageOfTranscript(this.transcript, this.start)) ?? c.usage;
    return c.end(opts);
  }
}
