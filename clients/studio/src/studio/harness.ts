// What Studio calls the coding agent a session ran in, as Open traces shows it: from the name the client gives the
// session (`Harness::session_name` in crates/memstore-client/src/hook.rs).

import { plain } from "../memory/held";

/** Each agent's name as people say it, as the client's `Harness::label` gives it. */
export const NAMES: Record<string, string> = {
  "claude-code": "Claude Code",
  codex: "Codex",
  gemini: "Gemini CLI",
  cursor: "Cursor",
  copilot: "Copilot",
  grok: "Grok Bot",
  droid: "Droid",
  qwen: "Qwen Code",
  hermes: "Hermes",
  kiro: "Kiro",
  devin: "Devin",
  cline: "Cline",
  opencode: "OpenCode",
  amp: "Amp",
  kilo: "Kilo Code",
  antigravity: "Antigravity",
  openhands: "OpenHands",
  continue: "Continue",
  zed: "Zed",
  goose: "Goose",
  aider: "Aider",
};

/** A program's run, not a person's: Claude Code started by `claude -p` or an SDK (a reviewer, CI, an eval). */
const HEADLESS = ":sdk";

/** Codex with none of our hooks running, through OpenAI's connector or not: its agent's own account, not the whole chat. */
const CODEX_AGENT: Record<string, string> = {
  "codex:connector": "Codex (connector)",
  "codex:agent": "Codex (no hooks)",
};

/** The agent a session ran in, as people say it: `claude-code:sdk` is "Claude Code (headless)". */
export function harnessName(h: string | null | undefined): string {
  if (!h) return "";
  if (CODEX_AGENT[h]) return CODEX_AGENT[h];
  const headless = h.endsWith(HEADLESS);
  const name = headless ? h.slice(0, -HEADLESS.length) : h;
  const said = NAMES[name] ?? plain(name, false);
  return headless ? `${said} (headless)` : said;
}
