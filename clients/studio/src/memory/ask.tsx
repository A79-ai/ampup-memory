import type { Found } from "./searchText";
import { ApiError } from "./api";
import { mcp } from "./tools";
import type { Focus, Selection } from "./types";

/**
 * One MCP tool call's text, as an agent gets it. A call cut off on the way (502 or 504: the ingress gives a
 * request 60 s, and a cold search can take longer) is made once more.
 */
export async function tool(sel: Selection, name: string, args: Record<string, unknown>): Promise<string> {
  const once = () =>
    mcp<{ content?: { text?: string }[]; isError?: boolean }>(sel, "tools/call", {
      name,
      arguments: args,
    });
  const r = await once().catch((e: unknown) => {
    if (e instanceof ApiError && (e.status === 502 || e.status === 504)) return once();
    throw e;
  });
  const text = (r.content ?? []).map((c) => c.text ?? "").join("\n");
  if (r.isError) throw new Error(text || `${name} failed`);
  return text;
}

const STILL = /still being looked up/i;
export const SESSION = /session_id: ([0-9a-f-]{36})/;
const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));

/** get_advice answers later for a new question: ask again with its session until the advice is in. */
export async function advice(sel: Selection, question: string): Promise<string> {
  let text = await tool(sel, "get_advice", { question });
  const session = SESSION.exec(text)?.[1];
  for (let i = 0; i < 10 && session && STILL.test(text); i++) {
    await wait(3000);
    text = await tool(sel, "get_advice", { question, session_id: session });
  }
  return text;
}

/** A fact's line with its markers (`[e3 t14]`) as links to the episode they cite. */
export function Marked({
  line,
  sources,
  onFocus,
}: {
  line: string;
  sources: Found["sources"];
  onFocus: (f: Focus) => void;
}) {
  const out: React.ReactNode[] = [];
  let at = 0;
  for (const m of line.matchAll(/\[(e\d+)(?: [^\]]*)?\]/g)) {
    out.push(line.slice(at, m.index));
    const src = sources.get(m[1]!);
    out.push(
      src ? (
        <button
          key={m.index}
          className="link mono ask-cite"
          title={`${src.type} ${src.id}`}
          onClick={() => onFocus({ kind: "episode", id: src.id })}
        >
          {m[0]}
        </button>
      ) : (
        m[0]
      ),
    );
    at = m.index + m[0].length;
  }
  out.push(line.slice(at));
  return <>{out}</>;
}
