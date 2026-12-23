#!/usr/bin/env node
// `npx ampup-memory <command> …`: runs AmpUp Memory's client (ampup-memory-client) with these arguments, so a
// person reaches the memory with no clone, build or install step: `npx ampup-memory wrapped` makes their Claude Code
// Wrapped, `npx ampup-memory join` signs them in. With no command it shows the client's help.
//
// The client is the release built for this machine (macOS and Linux on arm64 or x86_64, Windows on x86_64), from
// the repository's public releases, the same files install.sh installs. It is downloaded when the command runs,
// never when the package is installed (importing the SDK fetches nothing), checked against the checksum published
// beside it, and kept under ~/.ampup-memory/npx/<tag>/ for the next run, which downloads again only when a newer
// client release is out. Offline, the newest kept one runs.
//
//   AMPUP_MEMORY_VERSION   a client release to run, such as client-v0.1.57 (default: the newest)
//   AMPUP_MEMORY_REPO      where the releases are (default: A79-ai/ampup-memory)
//   GITHUB_TOKEN           used for GitHub's API, the fallback when the releases feed can't be read

import { createHash } from "node:crypto";
import { spawnSync } from "node:child_process";
import { chmodSync, existsSync, mkdirSync, readdirSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";

const REPO = process.env.AMPUP_MEMORY_REPO || "A79-ai/ampup-memory";
const CACHE = join(homedir(), ".ampup-memory", "npx");
const EXE = process.platform === "win32" ? "ampup-memory-client.exe" : "ampup-memory-client";

const fail = (msg) => {
  console.error(`ampup-memory: ${msg}`);
  process.exit(1);
};

// The release's name for this machine.
function target() {
  const arch = { arm64: "aarch64", x64: "x86_64" }[process.arch];
  switch (process.platform) {
    case "darwin":
      return arch && `${arch}-apple-darwin`;
    case "linux":
      return arch && `${arch}-unknown-linux-gnu`;
    case "win32":
      // Windows on arm64 runs the x86_64 build.
      return "x86_64-pc-windows-msvc";
    default:
      return null;
  }
}

// `client-v0.1.57` → [0, 1, 57]; a pre-release (with a `-`) is never picked unless named.
const parts = (tag) => tag.slice("client-v".length).split(".").map(Number);
const newer = (a, b) => {
  const [x, y] = [parts(a), parts(b)];
  for (let i = 0; i < Math.max(x.length, y.length); i++) if ((x[i] || 0) !== (y[i] || 0)) return (x[i] || 0) > (y[i] || 0);
  return false;
};
const stable = (t) => /^client-v\d+(\.\d+)*$/.test(t);
// Written again from its numbers: a tag read from the network names a folder and the file run from it.
const newest = (tags) => {
  const tag = tags.filter(stable).reduce((a, t) => (!a || newer(t, a) ? t : a), null);
  return tag && `client-v${parts(tag).join(".")}`;
};

async function get(url, headers = {}) {
  const r = await fetch(url, { headers: { "user-agent": "ampup-memory-npx", ...headers }, signal: AbortSignal.timeout(30_000) });
  if (!r.ok) throw new Error(`${url}: HTTP ${r.status}`);
  return r;
}

// The newest client release: from the releases feed, which no hourly limit stops; else from GitHub's API.
async function newestRelease() {
  try {
    const feed = await (await get(`https://github.com/${REPO}/releases.atom`)).text();
    const tag = newest([...feed.matchAll(/releases\/tag\/(client-v[^"<]+)/g)].map((m) => m[1]));
    if (tag) return tag;
  } catch {}
  try {
    const auth = process.env.GITHUB_TOKEN ? { authorization: `Bearer ${process.env.GITHUB_TOKEN}` } : {};
    const list = await (await get(`https://api.github.com/repos/${REPO}/releases?per_page=50`, auth)).json();
    return newest(list.map((r) => r.tag_name));
  } catch {
    return null;
  }
}

// The client for `tag`, downloaded and checked unless kept already.
async function client(tag, triple) {
  const dir = join(CACHE, tag);
  const bin = join(dir, EXE);
  if (existsSync(bin)) return bin;
  const asset = `ampup-memory-client-${triple}.tar.gz`;
  const base = `https://github.com/${REPO}/releases/download/${tag}`;
  console.error(`ampup-memory: downloading ampup-memory-client ${tag} for ${triple}…`);
  let archive, sum;
  try {
    archive = Buffer.from(await (await get(`${base}/${asset}`)).arrayBuffer());
    sum = (await (await get(`${base}/${asset}.sha256`)).text()).trim().split(/\s+/)[0];
  } catch (e) {
    fail(`couldn't download ${asset} from ${tag} (${e.message}). Does that release have a build for this machine?`);
  }
  const got = createHash("sha256").update(archive).digest("hex");
  if (got !== sum) fail(`${asset} from ${tag} doesn't match its published checksum: not running it`);
  // Unpacked beside the cache and moved into place whole, so a run cut short never leaves half a client.
  mkdirSync(CACHE, { recursive: true });
  const work = join(CACHE, `.tmp-${process.pid}`);
  rmSync(work, { recursive: true, force: true });
  mkdirSync(work, { recursive: true });
  const file = join(tmpdir(), `${asset}.${process.pid}`);
  writeFileSync(file, archive);
  // The binary alone: the archive's other entries (notices, a link by the old name) aren't needed to run it.
  const tar = spawnSync("tar", ["-xzf", file, "-C", work, EXE], { stdio: "inherit" });
  rmSync(file, { force: true });
  if (tar.status !== 0 || !existsSync(join(work, EXE))) fail(`couldn't unpack ${asset} (is tar installed?)`);
  if (process.platform !== "win32") chmodSync(join(work, EXE), 0o755);
  rmSync(dir, { recursive: true, force: true });
  renameSync(work, dir);
  return bin;
}

// The newest client already kept here, for a run with no network.
function kept() {
  if (!existsSync(CACHE)) return null;
  const tag = newest(readdirSync(CACHE).filter((t) => existsSync(join(CACHE, t, EXE))));
  return tag && join(CACHE, tag, EXE);
}

const triple = target();
if (!triple) fail(`AmpUp Memory's client is built for macOS, Linux (arm64, x86_64) and Windows (x86_64), not ${process.platform} on ${process.arch}`);
const named = process.env.AMPUP_MEMORY_VERSION;
// It names a folder too: no separators, so it can't lead out of the cache.
if (named && !/^client-v\d+(\.\d+)*(-[\w.-]+)?$/.test(named)) fail(`AMPUP_MEMORY_VERSION names a client release, such as client-v0.1.57, not ${named}`);
const tag = named || (await newestRelease());
const bin = tag ? await client(tag, triple) : kept();
if (!bin) fail(`couldn't find ${REPO}'s newest client release (its releases feed and GitHub's API both failed), and none is kept here yet. Online? Over GitHub's hourly limit, set GITHUB_TOKEN`);

const args = process.argv.slice(2);
// The client names this command in what it tells the person to run (`npx ampup-memory join …`), not its own name,
// which isn't on their PATH.
// And, as the plugins do, the memory to sign in to where nothing else names one (AMPUP_MEMORY_URL or a saved sign-in
// still win): without it a new person's `npx ampup-memory join` or `wrapped` has no server to go to.
const env = {
  ...process.env,
  AMPUP_MEMORY_LAUNCHER: process.env.AMPUP_MEMORY_LAUNCHER || "npx ampup-memory",
  AMPUP_MEMORY_DEFAULT_SERVER: process.env.AMPUP_MEMORY_DEFAULT_SERVER || "https://memory-api.ampup.ai",
};
const run = spawnSync(bin, args.length ? args : ["--help"], { stdio: "inherit", env });
if (run.error) fail(`couldn't run ${bin}: ${run.error.message}`);
process.exit(run.status ?? 1);
