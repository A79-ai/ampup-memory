// The context and sign-in that `ampup-memory-client join` saved, renewed when it expires.
//
// They live where the CLI keeps them: AMPUP_MEMORY_CONFIG_DIR (or the older MEMSTORE_CONFIG_DIR), else
// ~/.ampup-memory, else ~/.memstore on a machine where the CLI hasn't moved it yet.
import { existsSync, lstatSync, mkdirSync, readFileSync, renameSync, statSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

const SIGN_IN = "`ampup-memory-client join <server> --org <org>`";

export interface Profile {
  server: string;
  token: string;
  org?: string;
  team?: string;
}

/** Where the memory is and how to sign in to it: `token` is null for a local server, which takes none. */
export interface Endpoint {
  server: string;
  token: string | null;
  org?: string;
  team?: string;
  personal?: boolean;
}

interface Credentials {
  client_id?: string;
  client_secret?: string;
  token_endpoint: string;
  access_token: string;
  id_token?: string;
  refresh_token?: string;
  expires_at?: number;
  api_key?: string;
  [k: string]: unknown;
}

// AMPUP_MEMORY_<name>, else the older MEMSTORE_<name> (the new name wins, as in the CLI).
function env(name: string): string | undefined {
  return process.env[`AMPUP_MEMORY_${name}`] || process.env[`MEMSTORE_${name}`] || undefined;
}

function exists(p: string, follow: boolean): boolean {
  try {
    return follow ? statSync(p).isDirectory() : (lstatSync(p), true);
  } catch {
    return false;
  }
}

export function configDir(): string {
  const d = env("CONFIG_DIR");
  if (d) return d;
  const fresh = join(homedir(), ".ampup-memory");
  const old = join(homedir(), ".memstore");
  return !exists(fresh, false) && exists(old, true) ? old : fresh;
}

// Where a local server keeps its memory (`serve --local`'s default directory): ~/.ampup-memory, else ~/.memstore on
// a machine where the CLI hasn't moved it yet. Unlike configDir, AMPUP_MEMORY_CONFIG_DIR doesn't move it.
export function stateDir(): string {
  const fresh = join(homedir(), ".ampup-memory");
  const old = join(homedir(), ".memstore");
  return !exists(fresh, false) && exists(old, true) ? old : fresh;
}

/**
 * Personal mode's settings (`personal.json` in stateDir()), or undefined when it is off. AMPUP_MEMORY_PERSONAL=1
 * turns it on and =0 off, whatever the file says.
 */
export function personal(): Record<string, unknown> | undefined {
  const flag = (process.env.AMPUP_MEMORY_PERSONAL ?? "").trim();
  if (flag === "0") return undefined;
  const path = join(stateDir(), "personal.json");
  let data: unknown;
  try {
    data = JSON.parse(readFileSync(path, "utf8"));
  } catch {
    data = undefined;
  }
  if (flag === "1" || data !== undefined || existsSync(path)) {
    return data && typeof data === "object" ? (data as Record<string, unknown>) : {};
  }
  return undefined;
}

/** The local server: port AMPUP_MEMORY_LOCAL_PORT, else personal.json's `port`, else 8080. */
export function localUrl(settings?: Record<string, unknown>): string {
  const port = (process.env.AMPUP_MEMORY_LOCAL_PORT ?? "").trim() || settings?.port || 8080;
  return `http://127.0.0.1:${Number(port)}`;
}

/** Whether `url` is a server on this machine's loopback (127.0.0.1, localhost, ::1), by its parsed host. */
export function loopback(url: string): boolean {
  let host: string;
  try {
    host = new URL(url).hostname.toLowerCase();
  } catch {
    return false;
  }
  if (host === "localhost" || host === "[::1]" || host === "::1") return true;
  const v4 = host.split(".");
  return v4.length === 4 && v4[0] === "127" && v4.every((p) => /^\d{1,3}$/.test(p) && Number(p) <= 255);
}

/**
 * The memory this machine's agents use, found as the plugin finds it:
 * 1. AMPUP_MEMORY_URL, with AMPUP_MEMORY_TOKEN (sent only with it), else the CLI's sign-in there, if any;
 *    AMPUP_MEMORY_ORG and AMPUP_MEMORY_TEAM, else the current context's where it is that server; in personal mode
 *    a server on this machine (loopback()) gets no org or team, since it serves its one org.
 * 2. In personal mode, the local server (localUrl()), with no sign-in; with AMPUP_MEMORY_TOKEN where it is set, so
 *    an engine's keyed port (`serve --local --keyed-port`, at AMPUP_MEMORY_LOCAL_PORT) takes its key.
 * 3. The CLI's current context and its sign-in (loadProfile): it throws when there is none.
 */
export async function endpoint(): Promise<Endpoint> {
  const url = env("URL")?.replace(/\/+$/, "");
  if (url) {
    const config =
      read<{ "current-context"?: string; contexts?: Record<string, Record<string, string>> }>("config.json") ?? {};
    const ctx = config.contexts?.[env("CONTEXT") || config["current-context"] || ""] ?? {};
    const same = (ctx.server ?? "").replace(/\/+$/, "") === url;
    // In personal mode a server on this machine is the person's own, serving its one org: it refuses an org or team.
    const own = personal() !== undefined && loopback(url);
    const org = own ? undefined : env("ORG") || (same ? ctx.org : undefined);
    const team = own ? undefined : env("ORG") ? env("TEAM") : same ? ctx.team : undefined;
    let token: string | null = env("TOKEN") ?? null;
    if (token === null) {
      const all = read<Record<string, Credentials>>("credentials.json") ?? {};
      const key = org && all[`${url}#${org}`] ? `${url}#${org}` : url;
      token = all[key] ? await bearer(key) : null;
    }
    return { server: url, token, org, team };
  }
  const settings = personal();
  if (settings !== undefined) return { server: localUrl(settings), token: env("TOKEN") ?? null, personal: true };
  // AMPUP_MEMORY_LOCAL_PORT on its own means the local server.
  if (env("LOCAL_PORT")) return { server: localUrl(), token: env("TOKEN") ?? null };
  let p: Awaited<ReturnType<typeof loadProfile>>;
  try {
    p = await loadProfile();
  } catch (e) {
    // No context: a local server (`serve --local`), if one answers.
    const local = localUrl();
    if (await answers(local)) return { server: local, token: env("TOKEN") ?? null };
    throw new Error(
      `${(e as Error).message}; or start a local server with \`ampup-memory serve --local\` (it answers on ${local}; ` +
        "AMPUP_MEMORY_LOCAL_PORT for another port), or set AMPUP_MEMORY_URL to your server",
    );
  }
  return { server: p.server, token: p.token, org: p.org, team: p.team };
}

/** Whether a server answers its health check at `url`, within half a second. */
async function answers(url: string): Promise<boolean> {
  try {
    const r = await fetch(`${url}/healthz`, { signal: AbortSignal.timeout(500) });
    return r.status < 500;
  } catch {
    return false;
  }
}

function read<T>(name: string): T | undefined {
  const p = join(configDir(), name);
  return existsSync(p) ? (JSON.parse(readFileSync(p, "utf8")) as T) : undefined;
}

function writePrivate(name: string, data: unknown): void {
  mkdirSync(configDir(), { recursive: true });
  const tmp = join(configDir(), `.${name}.${process.pid}.tmp`);
  writeFileSync(tmp, JSON.stringify(data, null, 2), { mode: 0o600 });
  renameSync(tmp, join(configDir(), name));
}

export async function loadProfile(context?: string): Promise<Profile> {
  const config =
    read<{ "current-context"?: string; contexts?: Record<string, Record<string, string>> }>("config.json") ?? {};
  const name = context || env("CONTEXT") || config["current-context"];
  const ctx = name ? config.contexts?.[name] : undefined;
  if (!ctx?.server) {
    throw new Error(`no context ${JSON.stringify(name)} with a server in ${configDir()}: run ${SIGN_IN}`);
  }
  const server = ctx.server.replace(/\/+$/, "");
  const all = read<Record<string, Credentials>>("credentials.json") ?? {};
  const key = ctx.org && all[`${server}#${ctx.org}`] ? `${server}#${ctx.org}` : server;
  if (!all[key]) throw new Error(`not signed in to ${server}: run ${SIGN_IN}`);
  return { server, token: await bearer(key), org: ctx.org, team: ctx.team };
}

// Renewals under way in this process, by sign-in: two calls at once renew once, not with the same refresh token
// twice (a provider that rotates refresh tokens can take that for a stolen one and sign the person out).
const renewing = new Map<string, Promise<string>>();

// The API key, else the ID (or access) token, renewed first if it expires within a minute.
//
// The CLI and the Python SDK renew holding a lock on credentials.lock (flock), so processes renew one at a time.
// Node has no flock without a native module, which this package doesn't take, and a lock file of its own would
// keep out other Node processes alone; so across processes this narrows the race rather than closing it: it decides
// from credentials.json as it reads just before renewing, and a renewal the provider refuses takes the sign-in
// another process renewed meanwhile, if one did, rather than failing.
//
// The token is read once: a client made from a profile (`AmpUpMemory.fromProfile`) that outlives its token is
// refused once the token expires, and is made again to renew it.
async function bearer(key: string): Promise<string> {
  const current = read<Record<string, Credentials>>("credentials.json")?.[key];
  if (!current) throw new Error(`no sign-in ${JSON.stringify(key)} in ${configDir()}: run ${SIGN_IN}`);
  if (current.api_key) return current.api_key;
  if (fresh(current)) return current.id_token || current.access_token;
  let r = renewing.get(key);
  if (!r) {
    r = renew(key).finally(() => renewing.delete(key));
    renewing.set(key, r);
  }
  return r;
}

function fresh(c: Credentials): boolean {
  return (c.expires_at ?? 0) > Date.now() / 1000 + 60;
}

async function renew(key: string): Promise<string> {
  // Read again: another process may have renewed since.
  const c = read<Record<string, Credentials>>("credentials.json")?.[key];
  if (!c) throw new Error(`no sign-in ${JSON.stringify(key)} in ${configDir()}: run ${SIGN_IN}`);
  if (fresh(c)) return c.id_token || c.access_token;
  if (!c.refresh_token) throw new Error(`signed-in token expired: run ${SIGN_IN}`);
  const form = new URLSearchParams({
    grant_type: "refresh_token",
    refresh_token: c.refresh_token,
    client_id: c.client_id ?? "",
  });
  if (c.client_secret) form.set("client_secret", c.client_secret);
  const r = await fetch(c.token_endpoint, { method: "POST", body: form, headers: { accept: "application/json" } });
  if (!r.ok) {
    // Its refresh token used by another process that renewed first: that process's sign-in is the one to use.
    const theirs = read<Record<string, Credentials>>("credentials.json")?.[key];
    if (theirs && fresh(theirs)) return theirs.id_token || theirs.access_token;
    throw new Error(`renewing the sign-in failed (${r.status}): run ${SIGN_IN}`);
  }
  const t = (await r.json()) as { access_token: string; id_token?: string; refresh_token?: string; expires_in?: number };
  c.access_token = t.access_token;
  if (t.id_token) c.id_token = t.id_token;
  if (t.refresh_token) c.refresh_token = t.refresh_token;
  c.expires_at = jwtExp(c.id_token) ?? Math.floor(Date.now() / 1000) + (t.expires_in ?? 3600);
  const all = read<Record<string, Credentials>>("credentials.json") ?? {};
  all[key] = c;
  writePrivate("credentials.json", all);
  return c.id_token || c.access_token;
}

function jwtExp(jwt?: string): number | undefined {
  try {
    const exp = JSON.parse(Buffer.from(jwt!.split(".")[1], "base64url").toString()).exp;
    return typeof exp === "number" ? exp : undefined;
  } catch {
    return undefined;
  }
}
