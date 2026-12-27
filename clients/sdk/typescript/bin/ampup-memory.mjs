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
// `npx ampup-memory mcp --local` is a whole memory from one MCP entry: no account, no key, nothing to start first. It
// also keeps the server (macOS and Linux) here, and the client starts it on 127.0.0.1 where none is running. Every
// agent on this machine with that entry shares the one server and its memory in ~/.ampup-memory.
//
//   AMPUP_MEMORY_VERSION   a client release to run, such as client-v0.1.57 (default: the newest)
//   AMPUP_MEMORY_REPO      where the releases are (default: A79-ai/ampup-memory)
//   GITHUB_TOKEN           used for GitHub's API, the fallback when the releases feed can't be read

import { createHash } from "node:crypto";
import { spawn, spawnSync } from "node:child_process";
import { chmodSync, existsSync, mkdirSync, readdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const REPO = process.env.AMPUP_MEMORY_REPO || "A79-ai/ampup-memory";
const HOSTED = "https://memory-api.ampup.ai";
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

// What is released: the client, and the server `mcp --local` runs. `prefix` starts its tags, `name` its archives and
// the program in them.
const CLIENT = { prefix: "client-v", name: "ampup-memory-client", exe: EXE };
const SERVER = { prefix: "v", name: "ampup-memory", exe: "ampup-memory" };

// `client-v0.1.57` → [0, 1, 57]; a pre-release (with a `-`) is never picked unless named.
const parts = (what, tag) => tag.slice(what.prefix.length).split(".").map(Number);
const newer = (what, a, b) => {
  const [x, y] = [parts(what, a), parts(what, b)];
  for (let i = 0; i < Math.max(x.length, y.length); i++) if ((x[i] || 0) !== (y[i] || 0)) return (x[i] || 0) > (y[i] || 0);
  return false;
};
const stable = (what, t) => t.startsWith(what.prefix) && /^\d+(\.\d+)*$/.test(t.slice(what.prefix.length));
// Written again from its numbers: a tag read from the network names a folder and the file run from it.
const newest = (what, tags) => {
  const tag = tags.filter((t) => stable(what, t)).reduce((a, t) => (!a || newer(what, t, a) ? t : a), null);
  return tag && `${what.prefix}${parts(what, tag).join(".")}`;
};

async function get(url, headers = {}, ms = 30_000) {
  const r = await fetch(url, { headers: { "user-agent": "ampup-memory-npx", ...headers }, signal: AbortSignal.timeout(ms) });
  if (!r.ok) throw new Error(`${url}: HTTP ${r.status}`);
  return r;
}

// The newest release: from the releases feed, which no hourly limit stops; else from GitHub's API.
async function newestRelease(what) {
  try {
    const feed = await (await get(`https://github.com/${REPO}/releases.atom`)).text();
    const tag = newest(what, [...feed.matchAll(/releases\/tag\/([^"<]+)/g)].map((m) => m[1]));
    if (tag) return tag;
  } catch {}
  try {
    const auth = process.env.GITHUB_TOKEN ? { authorization: `Bearer ${process.env.GITHUB_TOKEN}` } : {};
    const list = await (await get(`https://api.github.com/repos/${REPO}/releases?per_page=50`, auth)).json();
    return newest(what, list.map((r) => r.tag_name));
  } catch {
    return null;
  }
}

// The program of release `tag`, downloaded and checked unless kept already.
async function program(what, tag, triple) {
  const dir = join(CACHE, tag);
  const bin = join(dir, what.exe);
  if (existsSync(bin)) return bin;
  const asset = `${what.name}-${triple}.tar.gz`;
  const base = `https://github.com/${REPO}/releases/download/${tag}`;
  console.error(`ampup-memory: downloading ${what.name} ${tag} for ${triple}…`);
  let archive, sum;
  try {
    // The server is 70 to 90 MB: ten minutes for a slow connection.
    archive = Buffer.from(await (await get(`${base}/${asset}`, {}, what === SERVER ? 600_000 : 30_000)).arrayBuffer());
    sum = (await (await get(`${base}/${asset}.sha256`)).text()).trim().split(/\s+/)[0];
  } catch (e) {
    fail(`couldn't download ${asset} from ${tag} (${e.message}). Does that release have a build for this machine?`);
  }
  const got = createHash("sha256").update(archive).digest("hex");
  if (got !== sum) fail(`${asset} from ${tag} doesn't match its published checksum: not running it`);
  // Unpacked beside the cache and moved into place whole, so a run cut short never leaves half a program.
  mkdirSync(CACHE, { recursive: true });
  const work = join(CACHE, `.tmp-${process.pid}`);
  rmSync(work, { recursive: true, force: true });
  mkdirSync(work, { recursive: true });
  const file = join(tmpdir(), `${asset}.${process.pid}`);
  writeFileSync(file, archive);
  // The binary alone: the archive's other entries (notices, a link by the old name) aren't needed to run it.
  const tar = spawnSync("tar", ["-xzf", file, "-C", work, what.exe], { stdio: "inherit" });
  rmSync(file, { force: true });
  if (tar.status !== 0 || !existsSync(join(work, what.exe))) fail(`couldn't unpack ${asset} (is tar installed?)`);
  if (process.platform !== "win32") chmodSync(join(work, what.exe), 0o755);
  // Two agents may start at once: where the other's is in place already, that one is run.
  if (!existsSync(bin)) {
    rmSync(dir, { recursive: true, force: true });
    try {
      renameSync(work, dir);
    } catch (e) {
      if (!existsSync(bin)) throw e;
    }
  }
  rmSync(work, { recursive: true, force: true });
  return bin;
}

// The newest one already kept here: its tag, or null.
const keptTag = (what) =>
  existsSync(CACHE) ? newest(what, readdirSync(CACHE).filter((t) => existsSync(join(CACHE, t, what.exe)))) : null;

// What answers on 127.0.0.1:`port`: "ours" (its /ready names its writer's lease), "other" or "nothing".
async function holder(port) {
  try {
    const r = await fetch(`http://127.0.0.1:${port}/ready`, { signal: AbortSignal.timeout(1000) });
    return "lease" in (await r.json()) ? "ours" : "other";
  } catch (e) {
    return e?.cause?.code === "ECONNREFUSED" ? "nothing" : "other";
  }
}

// The port of the local server: the one set, else a running server's, else the first free one. 8080 is often taken by
// what a developer is running, and a memory that fails for it says nothing useful to the agent.
async function localPort() {
  if (process.env.AMPUP_MEMORY_LOCAL_PORT) return process.env.AMPUP_MEMORY_LOCAL_PORT;
  try {
    const { port } = JSON.parse(readFileSync(join(homedir(), ".ampup-memory", "personal.json"), "utf8"));
    if (port) return String(port);
  } catch {}
  const ports = [8080, 28080, 28081];
  const held = await Promise.all(ports.map(holder));
  const at = held.includes("ours") ? held.indexOf("ours") : held.indexOf("nothing");
  if (at < 0) fail(`ports ${ports.join(", ")} are all in use by other programs: set AMPUP_MEMORY_LOCAL_PORT to a free one`);
  return String(ports[at]);
}

// Downloads the newest server in a process of its own, which finishes where the agent gives up on this one (agents
// give an MCP server about 30 seconds to start): the next start then finds it.
const FETCH = "AMPUP_MEMORY_FETCH_SERVER";
const fetchServer = (stdio) =>
  spawn(process.execPath, [fileURLToPath(import.meta.url)], { detached: true, stdio, env: { ...process.env, [FETCH]: "1" } });

// The folder of the server `mcp --local` starts: one a person installed, else the one kept here, downloaded the first
// time. A newer release is downloaded in the background, for the next start.
async function serverDir() {
  const own = process.env.AMPUP_MEMORY_INSTALL_DIR || join(homedir(), ".local", "bin");
  if (existsSync(join(own, SERVER.exe))) return own;
  const hosted = `Use the hosted memory instead: add ${HOSTED}/mcp as an HTTP MCP server and sign in`;
  if (process.platform === "win32") fail(`the local server is built for macOS and Linux, not Windows. ${hosted}, or run this in WSL`);
  if (process.platform === "linux") {
    const glibc = process.report.getReport().header.glibcVersionRuntime;
    const [major, minor] = (glibc || "0.0").split(".").map(Number);
    if (major < 2 || (major === 2 && minor < 39)) {
      fail(`the local server needs Linux with glibc 2.39 or later (Ubuntu 24.04, Debian 13), and this has ${glibc || "none"}. ${hosted}`);
    }
  }
  let tag = keptTag(SERVER);
  if (tag) {
    // Each is 320 MB unpacked: the ones before it go.
    for (const t of readdirSync(CACHE)) if (stable(SERVER, t) && t !== tag) rmSync(join(CACHE, t), { recursive: true, force: true });
    fetchServer("ignore").unref();
  } else {
    // Its output goes to stderr: stdout is the MCP connection.
    await new Promise((done) => fetchServer(["ignore", 2, 2]).on("exit", done).on("error", done));
    tag = keptTag(SERVER);
    if (!tag) fail("the local server couldn't be downloaded, and none is kept here yet");
  }
  return join(CACHE, tag);
}

const triple = target();
if (!triple) fail(`AmpUp Memory's client is built for macOS, Linux (arm64, x86_64) and Windows (x86_64), not ${process.platform} on ${process.arch}`);
if (process.env[FETCH]) {
  const tag = await newestRelease(SERVER);
  if (!tag) fail(`couldn't find ${REPO}'s newest server release. Online?`);
  await program(SERVER, tag, triple);
  process.exit(0);
}
const named = process.env.AMPUP_MEMORY_VERSION;
// It names a folder too: no separators, so it can't lead out of the cache.
if (named && !/^client-v\d+(\.\d+)*(-[\w.-]+)?$/.test(named)) fail(`AMPUP_MEMORY_VERSION names a client release, such as client-v0.1.57, not ${named}`);
const tag = named || (await newestRelease(CLIENT)) || keptTag(CLIENT);
const bin = tag && (await program(CLIENT, tag, triple));
if (!bin) fail(`couldn't find ${REPO}'s newest client release (its releases feed and GitHub's API both failed), and none is kept here yet. Online? Over GitHub's hourly limit, set GITHUB_TOKEN`);

const args = process.argv.slice(2);
// The client names this command in what it tells the person to run (`npx ampup-memory join …`), not its own name,
// which isn't on their PATH.
// And, as the plugins do, the memory to sign in to where nothing else names one (AMPUP_MEMORY_URL or a saved sign-in
// still win): without it a new person's `npx ampup-memory join` or `wrapped` has no server to go to.
const env = {
  ...process.env,
  AMPUP_MEMORY_LAUNCHER: process.env.AMPUP_MEMORY_LAUNCHER || "npx ampup-memory",
  AMPUP_MEMORY_DEFAULT_SERVER: process.env.AMPUP_MEMORY_DEFAULT_SERVER || HOSTED,
};
if (args[0] === "mcp" && args.includes("--local")) {
  args.splice(args.indexOf("--local"), 1);
  env.AMPUP_MEMORY_LOCAL_PORT = await localPort();
  if ((await holder(env.AMPUP_MEMORY_LOCAL_PORT)) !== "ours") env.AMPUP_MEMORY_INSTALL_DIR = await serverDir();
  // The client's personal mode: the memory is the local server, started where none runs, whatever sign-in is saved.
  env.AMPUP_MEMORY_PERSONAL = "1";
  // A server or key named in the environment would win over it; the client still reads the older MEMSTORE_ names.
  for (const name of ["URL", "TOKEN"]) for (const prefix of ["AMPUP_MEMORY_", "MEMSTORE_"]) delete env[prefix + name];
}
const run = spawnSync(bin, args.length ? args : ["--help"], { stdio: "inherit", env });
if (run.error) fail(`couldn't run ${bin}: ${run.error.message}`);
process.exit(run.status ?? 1);
