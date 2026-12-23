// A model as a list shows it: its maker's mark and its version as words, "Opus 5.5" for claude-opus-5-5. The raw
// name stays in the title, for whoever needs the exact id.

import { useState } from "react";
import { useSaved } from "../memory/saved";

/** The makers' marks, from the shared app-assets bucket the welcome mail also draws its agents' marks from. */
const ICONS = "https://storage.googleapis.com/app-assets-a79";
export const CLAUDE_ICON = `${ICONS}/memory-agent-claude.png`;
const anthropic = CLAUDE_ICON;
const openai = `${ICONS}/memory-agent-chatgpt.png`;
const gemini = `${ICONS}/memory-agent-gemini.png`;
const deepseek = `${ICONS}/memory-agent-deepseek.png`;

type Maker = { id: string; name: string; icon: string };

const MAKERS: [RegExp, Maker][] = [
  [/^(anthropic[/.])?claude/i, { id: "anthropic", name: "Anthropic", icon: anthropic }],
  [/^(openai[/.])?(gpt|o\d|chatgpt|codex|text-embedding)/i, { id: "openai", name: "OpenAI", icon: openai }],
  [/^(google[/.]|models\/)?gemini/i, { id: "google", name: "Google Gemini", icon: gemini }],
  [/^(deepseek[/.])?deepseek/i, { id: "deepseek", name: "DeepSeek", icon: deepseek }],
];

export const makerOf = (model: string): Maker | undefined => MAKERS.find(([re]) => re.test(model))?.[1];

const cap = (s: string) => (s ? s[0]!.toUpperCase() + s.slice(1) : s);

/** A model's version in words: claude-opus-5-5 (or claude-opus-5.5) → Opus 5.5, claude-3-5-sonnet-20241022 → Sonnet 3.5,
 * gpt-4o-mini → GPT-4o mini, gemini-2.5-pro → 2.5 Pro. A name it can't read is returned as it is. */
export function versionOf(model: string): string {
  const m = model.replace(/^(anthropic|openai|google|deepseek)[/.]/i, "").replace(/^models\//, "");
  // A router's variant (OpenRouter's `:online`, `:free`) is the same model.
  const bare = m.replace(/:[a-z-]+$/i, "").replace(/[-@](\d{8}|\d{4}-\d{2}-\d{2}|latest|preview(-\d+)?)$/i, "");
  if (/^claude/i.test(bare)) {
    const parts = bare.split("-").slice(1);
    const family = parts.find((p) => /^[a-z]+$/i.test(p));
    // claude-haiku-5-5 and claude-haiku-5.5 (as OpenRouter spells it) alike: Haiku 5.5.
    const nums = parts.filter((p) => /^\d+(\.\d+)?$/.test(p));
    return [family && cap(family), nums.join(".")].filter(Boolean).join(" ") || bare;
  }
  if (/^gpt/i.test(bare)) {
    const [, v = "", ...rest] = bare.split("-");
    return [`GPT-${v}`, ...rest].join(" ");
  }
  if (/^gemini/i.test(bare)) return bare.split("-").slice(1).map(cap).join(" ") || "Gemini";
  if (/^deepseek/i.test(bare)) return bare.split("-").slice(1).map(cap).join(" ") || "DeepSeek";
  return bare;
}

/** The mark and the version, with the raw id and the rest of its models on hover. */
export function ModelMark({ models, compact }: { models: string[]; compact?: boolean }) {
  const [first, ...rest] = models;
  // The marks are on the internet: where the reader has none, or in a saved page (it loads nothing), the plain one.
  const [lost, setLost] = useState(!!useSaved());
  if (!first) return null;
  const maker = makerOf(first);
  return (
    <span className={`mm${compact ? " mm-compact" : ""}`} title={models.join("\n")} data-maker={maker?.id}>
      {maker && !lost ? (
        <img className="mm-icon" src={maker.icon} alt={maker.name} width={16} height={16} onError={() => setLost(true)} />
      ) : (
        <span className="mm-icon mm-none" aria-hidden />
      )}
      <span className="mm-v">{versionOf(first)}</span>
      {rest.length > 0 && <span className="mm-more">+{rest.length}</span>}
    </span>
  );
}
