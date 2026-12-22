// A kept session transcript's text as steps. The memstore client writes it one turn to a paragraph
// (crates/memstore-client/src/transcripts.rs): a head at the line's start (`User:`, `Claude:`, `Claude called Bash
// (call 3):`, `Result of Bash (call 3):`, `Error from …`), then what was said, every line of it indented by two. So a
// line of the text that merely looks like a head is indented, and never read as one. Kept apart from the page, as
// traceSteps.ts is, which reads the shorter session record's format.
import { harnessSaid, HARNESS, toolKind, type Step } from "./traceSteps";

const CALLED = /^.+? called (.+) \(call (\d+)\)( \(continued\))?:$/;
const ANSWERED = /^(Result of|Error from) (.+) \(call (\d+)\)( \(continued\))?:$/;
/** What AmpUp Memory's hooks added, a reference to what it named. */
const HOOKS = /^Result of AmpUp Memory's hooks \((.+)\):$/;
const SAID = /^([A-Z][A-Za-z ]{0,30}?)( \(continued\))?:$/;
/** Each part's own first line: where it came from and how it was cut, said once for the page instead. */
const PART = / session \S+ in .*: its transcript from entry \d+\. /;

/** `text`'s steps, in order: each tool's result on the call it answers. */
export function transcriptSteps(text: string): Step[] {
  const out: Step[] = [];
  const calls = new Map<string, Step>();
  // Where an indented line goes: onto a step's text, or its result.
  let to = null as { step: Step; field: "text" | "result" } | null;
  const start = (step: Step, field: "text" | "result" = "text") => {
    if (!out.includes(step)) out.push(step);
    to = { step, field };
  };
  const last = () => out[out.length - 1];
  for (const l of text.split("\n")) {
    if (l.startsWith("  ")) {
      if (!to) start({ kind: "text", label: "", text: "" });
      const { step, field } = to!;
      const had = step[field];
      step[field] = had ? `${had}\n${l.slice(2)}` : l.slice(2);
      continue;
    }
    if (!l.trim()) continue;
    if (PART.test(l)) {
      to = null;
      continue;
    }
    const hooks = HOOKS.exec(l);
    if (hooks) {
      start({ kind: "system", label: `AmpUp Memory's hooks (${hooks[1]})`, text: "" });
      continue;
    }
    const called = CALLED.exec(l);
    if (called) {
      const [, tool = "", n = "", more] = called;
      // Call 0 is one the client couldn't place: never joined to another.
      const on = more && calls.get(n);
      const step: Step = on || { kind: toolKind(tool), label: tool, tool, text: "" };
      if (n !== "0") calls.set(n, step);
      start(step);
      continue;
    }
    const answered = ANSWERED.exec(l);
    if (answered) {
      const [, how, tool = "", n = ""] = answered;
      const step: Step = calls.get(n) ?? { kind: toolKind(tool), label: tool, tool, text: "" };
      if (how === "Error from") step.kind = "error";
      if (n !== "0") calls.set(n, step);
      step.result ??= "";
      start(step, "result");
      continue;
    }
    const said = SAID.exec(l);
    if (said) {
      const [, who = "", more] = said;
      const prev = last();
      if (more && prev && prev.label === who) start(prev);
      else start({ kind: who === "User" ? "user" : "assistant", label: who, text: "" });
      continue;
    }
    // Anything else at the line's start: the client's own word (the transcript stops here), or another client's text.
    if (to && to.step.kind === "system") to.step.text = [to.step.text, l].filter(Boolean).join("\n");
    else start({ kind: "system", label: "Note", text: l });
  }
  for (const s of out) if (s.kind === "user" && harnessSaid(s.text)) Object.assign(s, { kind: "system", label: HARNESS });
  return out.filter((s) => s.tool || s.text.trim());
}

/** The steps as the page draws them: what a person or the agent said on its own, the calls between them together. */
export type Block = { said: number } | { ran: number[] };

export function blocks(all: Step[]): Block[] {
  const out: Block[] = [];
  all.forEach((s, i) => {
    const prev = out[out.length - 1];
    if (s.kind === "user" || s.kind === "assistant") out.push({ said: i });
    else if (prev && "ran" in prev) prev.ran.push(i);
    else out.push({ ran: [i] });
  });
  return out;
}
