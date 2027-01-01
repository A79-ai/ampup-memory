// What a person's coding agents used, by day, as `POST /usage/local` takes it (crates/memstore/src/local_usage.rs).
// CodeBurn's parser (https://github.com/getagentseal/codeburn, MIT) reads each agent's own logs on this machine; this
// adds its calls up into totals and prints them. No prompt, path or session id is printed; of a project, the name of its
// git repository where it has an origin, which the client passes on only for those its server already knows of the
// person (crates/memstore-client/src/usage.rs). Each row says which session it is of by a digest of its id, which the
// client adds up over once it has left out those recorded as another person's.
//
// The client runs it (crates/memstore-client/src/usage.rs) under Node's permission model with no `--allow-net`, no
// child processes and one folder it may write: it can't send anything itself.
//
//   collector.mjs <first day, YYYY-MM-DD (UTC)> [<last day>]
//
// The parser holds every log it reads in memory until it is done, so the client asks for a long stretch a few days at a
// time, each in a process of its own, and a run reads only the logs that overlap its days: not one last written to
// before them, nor one that begins after them (begins.ts).
import "./sandbox.js";
import { createHash } from "node:crypto";
import { readFileSync, readdirSync, statSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { readUntil } from "./begins.js";
import { folderNameOriginKey, originRepoName, projectOriginKey } from "codeburn/src/git-origin.js";
import { billableOutputTokens } from "codeburn/src/models.js";
import { FIRST_PAINT_MTIME_MARGIN_MS, parseAllSessions, withColdFirstPaintFloor } from "codeburn/src/parser.js";

type Use = {
  session: string;
  agent: string;
  model: string;
  repo?: string;
  input: number;
  cache_write: number;
  cache_write_1h: number;
  cache_read: number;
  output: number;
  calls: number;
};
type Work = { session: string; agent: string; kind: string; turns: number; tokens: number };
type Skill = { session: string; agent: string; name: string; turns: number };
type Day = { use: Map<string, Use>; work: Map<string, Work>; skills: Map<string, Skill> };

/** The agents the client's hooks name otherwise (`Harness::session_name`, crates/memstore-client/src/hook.rs). */
const AGENTS: Record<string, string> = { claude: "claude-code", "kilo-code": "kilo", "cursor-agent": "cursor" };

const count = (n: unknown) => (typeof n === "number" && Number.isFinite(n) && n > 0 ? Math.round(n) : 0);

/** The repository a project's folder is a checkout of, by its origin's name (`github.com/acme/app.git` is `app`): none
 * where it has no origin, whose only name would be a folder's. */
function repoOf(path: string): string | undefined {
  // A worktree Claude Code made is in its repository's folder, and still says which once it is deleted.
  const main = /^(.+?)[\\/]\.claude[\\/]worktrees[\\/]/.exec(path)?.[1];
  const origin = projectOriginKey(path) ?? (main && projectOriginKey(main)) ?? folderNameOriginKey(path);
  return origin ? originRepoName(origin) : undefined;
}

/** A session by a digest of the id its agent's hooks give it (`fingerprint`, crates/memstore/src/local_usage.rs): a
 * subagent's use is the session's that started it. None where the parser's only name for it is a path. */
function fingerprint(s: { sessionId: string; isSidechain?: boolean; parentSessionId?: string }): string {
  const named = (s.isSidechain && s.parentSessionId) || s.sessionId;
  if (/[\\/]/.test(named)) return "";
  // An older Codex log is named by its file alone, which ends with the id.
  const id = /^rollout-.+?-([0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12})$/.exec(named)?.[1] ?? named;
  return createHash("sha256").update(id).digest("hex").slice(0, 32);
}

function work(d: Day, session: string, agent: string, kind: string) {
  const key = `${session}\n${agent}\n${kind}`;
  let w = d.work.get(key);
  if (!w) d.work.set(key, (w = { session, agent, kind, turns: 0, tokens: 0 }));
  return w;
}

function skill(d: Day, session: string, agent: string, name: string) {
  const key = `${session}\n${agent}\n${name}`;
  let s = d.skills.get(key);
  if (!s) d.skills.set(key, (s = { session, agent, name, turns: 0 }));
  return s;
}

async function days(first: string, last?: string) {
  const start = new Date(`${first}T00:00:00Z`);
  const stop = last ? new Date(Date.parse(`${last}T00:00:00Z`) + 86_400_000) : undefined;
  // Read from the day before, which isn't printed: the parser cuts a turn at the start it is given, so one that went
  // on past midnight would otherwise count again as a turn of its first printed day.
  // To the day after for the same reason: a turn's skills are counted on the day it began.
  const from = new Date(start.getTime() - 86_400_000);
  const to = stop ? new Date(stop.getTime() + 86_400_000) : new Date();
  const out = new Map<string, Day>();
  const day = (at: string): Day | undefined => {
    const t = new Date(at);
    if (Number.isNaN(t.getTime()) || t < start || (stop && t >= stop)) return undefined;
    const key = t.toISOString().slice(0, 10);
    let d = out.get(key);
    if (!d) out.set(key, (d = { use: new Map(), work: new Map(), skills: new Map() }));
    return d;
  };
  if (stop) readUntil(to);
  // The parser allows two days more for a clock that was wrong; the day before is enough.
  const written = new Date(from.getTime() + FIRST_PAINT_MTIME_MARGIN_MS);
  const { result } = await withColdFirstPaintFloor(written, () => parseAllSessions({ start: from, end: to }));
  for (const project of result) {
    const repo = repoOf(project.projectPath);
    for (const session of project.sessions) {
      const of = fingerprint(session);
      for (const turn of session.turns) {
        const skills = new Set<string>();
        // A turn is one agent's: its session's.
        const by = turn.assistantCalls[0]?.provider ?? "";
        const whose = AGENTS[by] ?? by;
        for (const c of turn.assistantCalls) {
          const d = day(c.timestamp);
          // Claude Code's own stand-ins for a reply name no model.
          if (!d || c.model === "<synthetic>") continue;
          const agent = AGENTS[c.provider] ?? c.provider;
          const key = `${of}\n${agent}\n${c.model}\n${repo ?? ""}`;
          let u = d.use.get(key);
          if (!u) {
            u = { session: of, agent, model: c.model, ...(repo ? { repo } : {}), input: 0, cache_write: 0, cache_write_1h: 0, cache_read: 0, output: 0, calls: 0 };
            d.use.set(key, u);
          }
          const one = {
            input: count(c.usage.inputTokens),
            cache_write: count(c.usage.cacheCreationInputTokens),
            cache_write_1h: count(c.cacheCreationOneHourTokens),
            cache_read: count(c.usage.cacheReadInputTokens),
            output: count(billableOutputTokens(c.provider, c.usage.outputTokens, c.usage.reasoningTokens)),
          };
          u.input += one.input;
          u.cache_write += one.cache_write;
          u.cache_write_1h += one.cache_write_1h;
          u.cache_read += one.cache_read;
          u.output += one.output;
          // A record of tokens beside a call already counted is no call of its own.
          u.calls += c.supplementaryAccounting ? 0 : (c.requestCount ?? 1);
          // Its tokens on its own day, as `use` has them; the turn itself on the day it began.
          work(d, of, agent, turn.category).tokens += one.input + one.cache_write + one.cache_read + one.output;
          for (const s of c.skills) skills.add(s);
        }
        const d = turn.assistantCalls.length ? day(turn.timestamp) : undefined;
        if (!d) continue;
        // The part of a turn that went on in another project is not a turn of its own.
        work(d, of, whose, turn.category).turns += turn.projectContinuation ? 0 : 1;
        for (const s of skills) skill(d, of, whose, s).turns += 1;
      }
    }
  }
  return [...out]
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([key, d]) => ({
      day: key,
      use: [...d.use.values()].sort((a, b) => a.agent.localeCompare(b.agent) || a.model.localeCompare(b.model) || (a.repo ?? "").localeCompare(b.repo ?? "") || a.session.localeCompare(b.session)),
      work: [...d.work.values()].sort((a, b) => a.agent.localeCompare(b.agent) || a.kind.localeCompare(b.kind) || a.session.localeCompare(b.session)),
      skills: [...d.skills.values()].sort((a, b) => a.agent.localeCompare(b.agent) || a.name.localeCompare(b.name) || a.session.localeCompare(b.session)),
    }));
}

/* ---------- Plans: what each agent wrote down of its own limits ---------- */

type Plan = {
  agent: string;
  plan?: string;
  windows: { minutes: number; used_percent: number; resets_at?: number }[];
  at: number;
};

const read = (path: string) => {
  try {
    return readFileSync(path, "utf8");
  } catch {
    return undefined;
  }
};

/** Codex writes its limits beside each reply in its session files: the newest one says where the plan stands. */
function codex(): Plan | undefined {
  const root = join(process.env.CODEX_HOME || join(homedir(), ".codex"), "sessions");
  const files: { path: string; at: number }[] = [];
  const list = (dir: string, depth: number) => {
    let names: string[] = [];
    try {
      names = readdirSync(dir).sort().reverse();
    } catch {
      return;
    }
    // sessions/<year>/<month>/<day>/: the newest days alone.
    for (const n of depth < 3 ? names.slice(0, 2) : names) {
      const path = join(dir, n);
      if (depth < 3) list(path, depth + 1);
      else if (n.endsWith(".jsonl")) files.push({ path, at: statSync(path, { throwIfNoEntry: false })?.mtimeMs ?? 0 });
    }
  };
  list(root, 0);
  for (const f of files.sort((a, b) => b.at - a.at).slice(0, 20)) {
    const lines = (read(f.path) ?? "").split("\n");
    for (let i = lines.length - 1; i >= 0; i--) {
      if (!lines[i]!.includes('"rate_limits"')) continue;
      let v: any;
      try {
        v = JSON.parse(lines[i]!);
      } catch {
        continue;
      }
      const r = v?.payload?.rate_limits;
      const windows = [r?.primary, r?.secondary].flatMap((w: any) =>
        typeof w?.used_percent === "number" && typeof w?.window_minutes === "number"
          ? [{
              minutes: count(w.window_minutes),
              used_percent: Math.max(0, w.used_percent),
              ...(typeof w.resets_at === "number" ? { resets_at: Math.round(w.resets_at * 1e6) } : {}),
            }]
          : [],
      );
      const at = Date.parse(v?.timestamp) * 1000;
      if (!windows.length || !Number.isFinite(at)) continue;
      const plan = typeof r.plan_type === "string" ? r.plan_type.replace(/^./, (c: string) => c.toUpperCase()) : undefined;
      return { agent: "codex", ...(plan ? { plan } : {}), windows, at };
    }
  }
  return undefined;
}

/** Claude Code keeps the plan's name but not how much of it is used. The two fields read here, the account's kind and
 * its limit, say nothing of whose it is; a name not known is left out. A Team or Enterprise seat has a limit of its
 * own (`max_5x` on a premium one), which is not the plan's name. */
function claude(): Plan | undefined {
  const dir = process.env.CLAUDE_CONFIG_DIR;
  let account: any;
  try {
    account = JSON.parse(read(join(dir || homedir(), ".claude.json")) ?? "{}").oauthAccount;
  } catch {
    return undefined;
  }
  const tier = String(account?.userRateLimitTier ?? account?.organizationRateLimitTier ?? "");
  const own = [
    [/max_20x/, "Max 20x"],
    [/max_5x/, "Max 5x"],
    [/_pro$/, "Pro"],
  ].find(([re]) => (re as RegExp).test(tier))?.[1] as string | undefined;
  const org = ({ claude_team: "Team", claude_enterprise: "Enterprise" } as Record<string, string>)[String(account?.organizationType ?? "")];
  const plan = org ? (/max/.test(tier) ? `${org} Premium` : org) : own;
  return plan ? { agent: "claude-code", plan, windows: [], at: Date.now() * 1000 } : undefined;
}

const [first = "", lastDay] = process.argv.slice(2);
if (![first, lastDay ?? first].every((d) => /^\d{4}-\d{2}-\d{2}$/.test(d))) {
  console.error("usage: collector.mjs <first day, YYYY-MM-DD> [<last day>]");
  process.exit(2);
}
const plans = [codex(), claude()].filter((p) => p != null);
process.stdout.write(JSON.stringify({ days: await days(first, lastDay), plans }));
