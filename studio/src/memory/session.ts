import { harnessSaid } from "../studio/traceSteps";

/** One thing that happened in a condensed agent session, as the episode page draws it. */
export type SessionEvent =
  | { k: "user" | "agent"; text: string }
  | { k: "wrote"; path: string; text: string }
  | { k: "compact"; text: string }
  | { k: "interrupt" }
  | { k: "cut" };

export type Session = {
  harness: string;
  files: string[];
  events: SessionEvent[];
};

const HEAD = /^(.+?) session \S+ in [^\n]*\.\n(?:Files changed: ([^\n]*)\n)?\n/;
const esc = (s: string) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

/**
 * A session as the memstore client condenses it (`<Harness> session <id> in <repo>.`, an optional `Files changed:`
 * line, then `User: …` and `<Agent>: …` turns and `<Agent> wrote <path>:` blocks, with `[…]` where a long one was
 * cut), as events; null for any other body.
 */
export function sessionOf(body: string): Session | null {
  const head = HEAD.exec(body);
  if (!head) return null;
  const harness = head[1] ?? "";
  const agents = [harness, harness === "Claude Code" ? "Claude" : harness]
    .map(esc)
    .join("|");
  // `<Agent> wrote <path>:` ends its line; a turn's words follow its speaker's colon on the same line.
  const turn = new RegExp(
    `^(User|${agents})(?: wrote ([^\\n]+?))?:[ \\n]([\\s\\S]*)$`,
  );
  const split = new RegExp(
    `\\n\\n(?=(?:User|${agents})(?: wrote [^\\n]+?)?:[ \\n])`,
  );
  const events: SessionEvent[] = [];
  body
    .slice(head[0].length)
    .split("\n\n[…]\n\n")
    .forEach((half, h) => {
      if (h) events.push({ k: "cut" });
      for (const part of half.split(split)) {
        const m = turn.exec(part);
        // The tail of a cut body starts mid-turn, with no speaker: whoever spoke last goes on.
        const text = (m ? (m[3] ?? "") : part).trim();
        if (!m) {
          const last = events[events.length - 1];
          if (last && "text" in last && last.k !== "compact")
            last.text += `\n\n${text}`;
          else if (text) events.push({ k: "agent", text });
        } else if (m[2]) events.push({ k: "wrote", path: m[2], text });
        else if (m[1] !== "User") events.push({ k: "agent", text });
        else if (text.startsWith("This session is being continued"))
          events.push({ k: "compact", text: withoutReminders(text) });
        else if (text.startsWith("[Request interrupted"))
          events.push({ k: "interrupt" });
        else if (!harnessSaid(text) && withoutReminders(text))
          events.push({ k: "user", text: withoutReminders(text) });
      }
    });
  const files = (head[2] ?? "")
    .split(", ")
    .map((f) => f.trim())
    .filter(Boolean);
  return { harness, files, events };
}

const withoutReminders = (t: string) =>
  t.replace(/<system-reminder>[\s\S]*?<\/system-reminder>/g, "").trim();

export type FileGroup = {
  label: string;
  files: { full: string; dir: string; name: string }[];
};

/**
 * Changed files grouped by where they live: the project most of them are in (paths shown from its root), an
 * agent's scratchpad, and anywhere else (home shown as `~`).
 */
export function fileGroups(paths: string[]): FileGroup[] {
  // ponytail: a project is the second folder under home (~/Desktop/<repo>); deeper layouts land in "elsewhere".
  const ROOT = /^(\/(?:Users|home)\/[^/]+\/[^/.][^/]*\/[^/]+)\//;
  const counts = new Map<string, number>();
  for (const p of paths) {
    const r = ROOT.exec(p)?.[1];
    if (r) counts.set(r, (counts.get(r) ?? 0) + 1);
  }
  const root = [...counts].sort((a, b) => b[1] - a[1])[0]?.[0];
  const project: string[] = [];
  const scratch: string[] = [];
  const other: string[] = [];
  for (const p of paths) {
    if (root && p.startsWith(`${root}/`))
      project.push(p.slice(root.length + 1));
    else if (p.includes("/scratchpad/"))
      scratch.push(p.replace(/^.*\/scratchpad\//, ""));
    else other.push(p.replace(/^\/(?:Users|home)\/[^/]+/, "~"));
  }
  const group = (label: string, list: string[]): FileGroup => ({
    label,
    files: list.sort().map((full) => {
      const at = full.lastIndexOf("/") + 1;
      return { full, dir: full.slice(0, at), name: full.slice(at) };
    }),
  });
  return [
    group(`${root?.split("/").pop() ?? ""}/`, project),
    group("scratchpad/", scratch),
    group("elsewhere", other),
  ].filter((g) => g.files.length);
}
