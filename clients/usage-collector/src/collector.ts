// What a person's coding agents used, by day, as `POST /usage/local` takes it (crates/memstore/src/local_usage.rs).
// CodeBurn's parser (https://github.com/getagentseal/codeburn, MIT) reads each agent's own logs on this machine; this
// adds its calls up into totals and prints them. No prompt, path or session is printed; of a project, the name of its
// git repository where it has an origin, which the client passes on only for those its server already knows of the
// person (crates/memstore-client/src/usage.rs).
//
// The client runs it (crates/memstore-client/src/usage.rs) under Node's permission model with no `--allow-net`, no
// child processes and one folder it may write: it can't send anything itself.
//
//   collector.mjs <signed-in.json> <first day, YYYY-MM-DD (UTC)> [<last day>]
//
// The logs hold the work of everyone who signed in to the memory on this machine, and don't say whose it is. The file
// says when the person was ({from, signed_in: [[from, to]]}, in ms): of the days from `from` on, only the calls made then
// are theirs (`split`); `all` is the tokens of everyone's. A day before `from` is all of it, as nobody knows.
//
// The parser holds every log it reads in memory until it is done, so the client asks for a long stretch a few days at a
// time, each in a process of its own, and a run reads only the logs that overlap its days: not one last written to
// before them, nor one that begins after them (begins.ts).
import "./sandbox.js";
import { readFileSync, readdirSync, statSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { readUntil } from "./begins.js";
import { folderNameOriginKey, originRepoName, projectOriginKey } from "codeburn/src/git-origin.js";
import { billableOutputTokens } from "codeburn/src/models.js";
import { FIRST_PAINT_MTIME_MARGIN_MS, parseAllSessions, withColdFirstPaintFloor } from "codeburn/src/parser.js";

type Use = {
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
type Work = { agent: string; kind: string; turns: number; tokens: number };
type Skill = { agent: string; name: string; turns: number };
type Day = { split: boolean; all: number; use: Map<string, Use>; work: Map<string, Work>; skills: Map<string, Skill> };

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

function work(d: Day, agent: string, kind: string) {
  const key = `${agent}\n${kind}`;
  let w = d.work.get(key);
  if (!w) d.work.set(key, (w = { agent, kind, turns: 0, tokens: 0 }));
  return w;
}

function skill(d: Day, agent: string, name: string) {
  const key = `${agent}\n${name}`;
  let s = d.skills.get(key);
  if (!s) d.skills.set(key, (s = { agent, name, turns: 0 }));
  return s;
}

type SignedIn = { from?: string | null; signed_in: [number, number][] };

async function days(signedIn: SignedIn, first: string, last?: string) {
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
    if (!d) out.set(key, (d = { split: !!signedIn.from && key >= signedIn.from, all: 0, use: new Map(), work: new Map(), skills: new Map() }));
    return d;
  };
  const theirs = (d: Day, at: string) => {
    const t = Date.parse(at);
    return !d.split || signedIn.signed_in.some(([from, to]) => t >= from && t < to);
  };
  if (stop) readUntil(to);
  // The parser allows two days more for a clock that was wrong; the day before is enough.
  const written = new Date(from.getTime() + FIRST_PAINT_MTIME_MARGIN_MS);
  const { result } = await withColdFirstPaintFloor(written, () => parseAllSessions({ start: from, end: to }));
  for (const project of result) {
    const repo = repoOf(project.projectPath);
    for (const session of project.sessions) {
      for (const turn of session.turns) {
        const skills = new Set<string>();
        // A turn is one agent's: its session's.
        const by = turn.assistantCalls[0]?.provider ?? "";
        const whose = AGENTS[by] ?? by;
        for (const c of turn.assistantCalls) {
          const d = day(c.timestamp);
          // Claude Code's own stand-ins for a reply name no model.
          if (!d || c.model === "<synthetic>") continue;
          const one = {
            input: count(c.usage.inputTokens),
            cache_write: count(c.usage.cacheCreationInputTokens),
            cache_write_1h: count(c.cacheCreationOneHourTokens),
            cache_read: count(c.usage.cacheReadInputTokens),
            output: count(billableOutputTokens(c.provider, c.usage.outputTokens, c.usage.reasoningTokens)),
          };
          const tokens = one.input + one.cache_write + one.cache_read + one.output;
          d.all += tokens;
          if (!theirs(d, c.timestamp)) continue;
          const agent = AGENTS[c.provider] ?? c.provider;
          const key = `${agent}\n${c.model}\n${repo ?? ""}`;
          let u = d.use.get(key);
          if (!u) {
            u = { agent, model: c.model, ...(repo ? { repo } : {}), input: 0, cache_write: 0, cache_write_1h: 0, cache_read: 0, output: 0, calls: 0 };
            d.use.set(key, u);
          }
          u.input += one.input;
          u.cache_write += one.cache_write;
          u.cache_write_1h += one.cache_write_1h;
          u.cache_read += one.cache_read;
          u.output += one.output;
          // A record of tokens beside a call already counted is no call of its own.
          u.calls += c.supplementaryAccounting ? 0 : (c.requestCount ?? 1);
          // Its tokens on its own day, as `use` has them; the turn itself on the day it began.
          work(d, agent, turn.category).tokens += tokens;
          for (const s of c.skills) skills.add(s);
        }
        const d = turn.assistantCalls.length ? day(turn.timestamp) : undefined;
        // Its first call says whose it is: a person's message is a moment older than the hook that says who they are.
        if (!d || !theirs(d, turn.assistantCalls[0]!.timestamp)) continue;
        // The part of a turn that went on in another project is not a turn of its own.
        work(d, whose, turn.category).turns += turn.projectContinuation ? 0 : 1;
        for (const s of skills) skill(d, whose, s).turns += 1;
      }
    }
  }
  return [...out]
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([key, d]) => ({
      day: key,
      split: d.split,
      all: d.all,
      use: [...d.use.values()].sort((a, b) => a.agent.localeCompare(b.agent) || a.model.localeCompare(b.model) || (a.repo ?? "").localeCompare(b.repo ?? "")),
      work: [...d.work.values()].sort((a, b) => a.agent.localeCompare(b.agent) || a.kind.localeCompare(b.kind)),
      skills: [...d.skills.values()].sort((a, b) => a.agent.localeCompare(b.agent) || a.name.localeCompare(b.name)),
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

const [signedIn = "", first = "", lastDay] = process.argv.slice(2);
if (![first, lastDay ?? first].every((d) => /^\d{4}-\d{2}-\d{2}$/.test(d))) {
  console.error("usage: collector.mjs <signed-in.json> <first day, YYYY-MM-DD> [<last day>]");
  process.exit(2);
}
const plans = [codex(), claude()].filter((p) => p != null);
process.stdout.write(JSON.stringify({ days: await days(JSON.parse(readFileSync(signedIn, "utf8")), first, lastDay), plans }));
