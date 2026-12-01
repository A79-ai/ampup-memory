// Where the memory is, and calling its MCP tools there.
//
// The memory is found as the AmpUp Memory client finds it:
//   1. AMPUP_MEMORY_URL (with AMPUP_MEMORY_TOKEN, AMPUP_MEMORY_ORG and AMPUP_MEMORY_TEAM where set), else the
//      plugin config's `url` (and `org`): that server, over HTTP.
//   2. Personal mode (AMPUP_MEMORY_PERSONAL=1, or ~/.ampup-memory/personal.json; AMPUP_MEMORY_PERSONAL=0 turns it
//      off): the local server on this machine, at AMPUP_MEMORY_LOCAL_PORT, else personal.json's `port`, else 8080.
//   3. The CLI's saved sign-in (`ampup-memory-client join`): through the client itself, `ampup-memory-client mcp`,
//      which signs every call in and renews the sign-in.
//   4. No client either: the local server at its default port, unsigned.
// Calls are JSON-RPC `tools/call`s, posted to the server's /mcp or written to the client's stdin a line each.

import { type ChildProcess, spawn } from "node:child_process"
import { existsSync, readFileSync } from "node:fs"
import { homedir } from "node:os"
import { delimiter, join } from "node:path"

export type Settings = { url?: string; org?: string }

export type Where =
  | { kind: "http"; url: string; token?: string; org?: string; team?: string; from: string }
  | { kind: "client"; bin: string; from: string }

const LOCAL_PORT = 8080

const env = (k: string): string | undefined => {
  const v = process.env[k]?.trim()
  return v ? v : undefined
}
const home = () => process.env.HOME || homedir()

// The data directory `serve --local` and personal mode use (~/.memstore before the rename).
function dataDir(): string {
  const dir = join(home(), ".ampup-memory")
  const old = join(home(), ".memstore")
  return !existsSync(dir) && existsSync(old) ? old : dir
}

function personalFile(): { port?: unknown } | undefined {
  const file = join(dataDir(), "personal.json")
  if (!existsSync(file)) return undefined
  try {
    return JSON.parse(readFileSync(file, "utf8")) ?? {}
  } catch {
    return {} // a file that can't be read still turns personal mode on
  }
}

function personal(): boolean {
  switch ((env("AMPUP_MEMORY_PERSONAL") ?? "").toLowerCase()) {
    case "1":
    case "on":
    case "true":
    case "yes":
      return true
    case "0":
    case "off":
    case "false":
    case "no":
      return false
  }
  return personalFile() !== undefined
}

const asPort = (v: unknown): number | undefined => {
  const n = typeof v === "number" ? v : Number(String(v ?? "").trim())
  return Number.isInteger(n) && n > 0 && n < 65536 ? n : undefined
}

function localUrl(): string {
  const port = asPort(env("AMPUP_MEMORY_LOCAL_PORT")) ?? asPort(personalFile()?.port) ?? LOCAL_PORT
  return `http://127.0.0.1:${port}`
}

// The client: AMPUP_MEMORY_CLIENT, else where the installer puts it, else the PATH's.
function clientBin(): string | undefined {
  const named = env("AMPUP_MEMORY_CLIENT")
  if (named) return named
  const dir = env("AMPUP_MEMORY_INSTALL_DIR") ?? join(home(), ".local", "bin")
  const candidates = [join(dir, "ampup-memory-client")]
  for (const d of (process.env.PATH || "").split(delimiter)) if (d) candidates.push(join(d, "ampup-memory-client"))
  return candidates.find((p) => existsSync(p))
}

export function resolve(settings: Settings): Where {
  const url = env("AMPUP_MEMORY_URL")
  if (url) {
    return {
      kind: "http",
      url,
      token: env("AMPUP_MEMORY_TOKEN"),
      org: env("AMPUP_MEMORY_ORG"),
      team: env("AMPUP_MEMORY_TEAM"),
      from: "AMPUP_MEMORY_URL",
    }
  }
  if (settings.url) {
    return { kind: "http", url: settings.url, token: env("AMPUP_MEMORY_TOKEN"), org: settings.org, from: "config" }
  }
  if (personal()) return { kind: "http", url: localUrl(), from: "personal mode" }
  const bin = clientBin()
  if (bin) return { kind: "client", bin, from: "the client's sign-in" }
  return { kind: "http", url: localUrl(), from: "the local server (no client found)" }
}

export function describe(w: Where): string {
  return w.kind === "http" ? `${w.url.replace(/\/+$/, "")} (${w.from})` : `${w.bin} mcp (${w.from})`
}

type Rpc = { jsonrpc: "2.0"; id: number; method: string; params?: unknown }
type Answer = { result?: any; error?: { message?: string } }

// `ampup-memory-client mcp`, kept running: a request a line on its stdin, its answer a line on its stdout.
class Bridge {
  private child?: ChildProcess
  private buffered = ""
  private pending = new Map<number, (a: Answer | Error) => void>()

  constructor(private bin: string) {}

  private start(): ChildProcess {
    if (this.child && this.child.exitCode === null && !this.child.killed) return this.child
    this.buffered = ""
    const child = spawn(this.bin, ["mcp"], { stdio: ["pipe", "pipe", "ignore"], env: process.env })
    child.on("error", (e) => this.fail(child, e))
    child.on("exit", () => this.fail(child, new Error(`${this.bin} mcp exited`)))
    child.stdin?.on("error", () => {})
    child.stdout?.on("data", (d: Buffer) => {
      this.buffered += d.toString()
      let nl: number
      while ((nl = this.buffered.indexOf("\n")) >= 0) {
        const line = this.buffered.slice(0, nl).trim()
        this.buffered = this.buffered.slice(nl + 1)
        if (!line) continue
        try {
          const a = JSON.parse(line)
          const done = this.pending.get(a?.id)
          if (done) {
            this.pending.delete(a.id)
            done(a)
          }
        } catch {}
      }
    })
    // The client never keeps OpenClaw running: a one-shot command exits when its own work is done.
    child.unref()
    ;(child.stdout as any)?.unref?.()
    ;(child.stdin as any)?.unref?.()
    this.child = child
    return child
  }

  private fail(child: ChildProcess, e: Error) {
    if (this.child !== child) return
    this.child = undefined
    for (const done of this.pending.values()) done(e)
    this.pending.clear()
  }

  send(msg: Rpc, ms: number): Promise<Answer> {
    return new Promise((resolve, reject) => {
      let child: ChildProcess
      try {
        child = this.start()
      } catch (e) {
        return reject(e)
      }
      const timer = setTimeout(() => {
        this.pending.delete(msg.id)
        reject(new Error(`${msg.method}: no answer in ${ms} ms`))
      }, ms)
      timer.unref?.()
      this.pending.set(msg.id, (a) => {
        clearTimeout(timer)
        a instanceof Error ? reject(a) : resolve(a)
      })
      child.stdin?.write(JSON.stringify(msg) + "\n")
    })
  }

  close() {
    try {
      this.child?.stdin?.end()
    } catch {}
    this.child = undefined
  }
}

export class Memory {
  private where?: Where
  private bridge?: Bridge
  private offered?: Promise<Set<string>>
  private id = 0

  constructor(private settings: Settings) {}

  at(): Where {
    this.where ??= resolve(this.settings)
    return this.where
  }

  private async rpc(method: string, params: unknown, ms: number): Promise<Answer> {
    const msg: Rpc = { jsonrpc: "2.0", id: ++this.id, method, params }
    const w = this.at()
    if (w.kind === "client") {
      this.bridge ??= new Bridge(w.bin)
      return this.bridge.send(msg, ms)
    }
    const headers: Record<string, string> = { "content-type": "application/json" }
    if (w.token) headers.authorization = `Bearer ${w.token}`
    if (w.org) headers["x-memstore-org"] = w.org
    if (w.team) headers["x-memstore-team"] = w.team
    const res = await fetch(`${w.url.replace(/\/+$/, "")}/mcp`, {
      method: "POST",
      headers,
      body: JSON.stringify(msg),
      signal: AbortSignal.timeout(ms),
    })
    const text = await res.text()
    if (!res.ok) throw new Error(`${w.url}/mcp: ${res.status}: ${text.slice(0, 300)}`)
    return JSON.parse(text)
  }

  // An MCP tool's text answer; an error for a JSON-RPC error or a tool answer marked isError.
  async call(name: string, args: Record<string, unknown>, ms: number): Promise<string> {
    const a = await this.rpc("tools/call", { name, arguments: args }, ms)
    if (a.error) throw new Error(`${name}: ${a.error.message ?? JSON.stringify(a.error)}`)
    const text = (a.result?.content ?? [])
      .filter((c: any) => c?.type === "text" && typeof c.text === "string")
      .map((c: any) => c.text)
      .join("\n")
    if (a.result?.isError) throw new Error(`${name}: ${text}`)
    return text
  }

  // The tools the server offers this caller (get_advice only where a model routes advice). Asked once; a failed
  // ask is asked again next time.
  tools(ms: number): Promise<Set<string>> {
    this.offered ??= this.rpc("tools/list", {}, ms).then(
      (a) => new Set<string>((a.result?.tools ?? []).map((t: any) => t?.name).filter(Boolean)),
      (e) => {
        this.offered = undefined
        throw e
      },
    )
    return this.offered
  }

  close() {
    this.bridge?.close()
    this.bridge = undefined
  }
}
