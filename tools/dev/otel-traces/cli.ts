// tools/dev/otel-traces/check.sh's reader: node cli.mjs <receiver base URL> [service], with the reader's headers in
// MEMSTORE_HEADERS (`key=value,key2=value2`).
import { check } from "./check";
import { fixtures, type Fixture } from "./fixtures";
import { fixtures2 } from "./fixtures2";
import { fixtures3 } from "./fixtures3";
import { checkCompare, checkLive } from "./compare";
import { checkFeedback, type Post } from "./feedback";
import { checkKinds } from "./kinds";
import { checkLists } from "./lists";
import { checkMonitors } from "./monitors";
import { checkReplay } from "./replay";
import { checkSessions } from "./sessions";
import { checkTools } from "./tools";
import { checkViews } from "./views";

const [base, service] = process.argv.slice(2);
const headers: Record<string, string> = { "content-type": "application/json" };
for (const kv of (process.env.MEMSTORE_HEADERS ?? "")
  .split(",")
  .filter(Boolean)) {
  const i = kv.indexOf("=");
  headers[kv.slice(0, i)] = kv.slice(i + 1);
}
const browse = async <T>(body: object): Promise<T> => {
  const r = await fetch(`${base}/browse`, {
    method: "POST",
    headers,
    body: JSON.stringify(body),
  });
  if (!r.ok)
    throw new Error(
      `/browse ${JSON.stringify(body)}: ${r.status} ${await r.text()}`,
    );
  return r.json() as Promise<T>;
};
const post: Post = async (path, body) => {
  // A span it sends is the fixtures': readable by the local reader, as they are.
  const as = path === "/v1/traces" ? { ...headers, "x-memstore-readers": "group:local" } : headers;
  const r = await fetch(`${base}${path}`, { method: "POST", headers: as, body: JSON.stringify(body) });
  return { status: r.status, body: await r.json().catch(() => null) };
};

// check.sh's own receiver is sent a trace of every kind (fixtures.ts), readable by the local reader: an outside
// agent's among them, which memstore's own work never makes. `send` alone sends them and checks nothing.
let sent: Fixture[] | undefined;
// When the fixture of a trace still under way started: a few seconds ago.
let liveAt: bigint | undefined;
if (process.env.OTEL_CHECK_FIXTURES === "1" || process.argv[4] === "send") {
  // Started a few minutes ago, so no span ends after now.
  const t0 = BigInt(Date.now() - 180_000) * 1_000_000n;
  liveAt = BigInt(Date.now() - 8_000) * 1_000_000n;
  sent = [...fixtures(t0), ...fixtures2(t0 - 120_000_000_000n), ...fixtures3(t0 - 240_000_000_000n, liveAt)];
  for (const f of sent) {
    const r = await fetch(`${base}/v1/traces`, {
      method: "POST",
      headers: { ...headers, "x-memstore-readers": "group:local" },
      body: JSON.stringify(f.body),
    });
    if (!r.ok) throw new Error(`/v1/traces refused the fixture of ${f.name}: ${r.status} ${await r.text()}`);
  }
  if (process.argv[4] === "send") process.exit(0);
}

const need = process.env.OTEL_CHECK_NEED === "1";
// A deployment's: traces whose last span is newer than this are still under way.
const settledMs = Number(process.env.OTEL_CHECK_SETTLED_MS ?? 0) || undefined;
// The fixtures are other services' traces: where they were sent, every service's are read.
const opts = { need, fixtures: sent, service: sent?.length ? undefined : service || undefined, settledMs };
const kindsOk = await checkKinds(browse, console.log, opts);
const viewsOk = await checkViews(browse, console.log, opts);
const sessionsOk = await checkSessions(browse, console.log, opts);
const feedbackOk = await checkFeedback(browse, post, console.log, opts);
const toolsOk = await checkTools(browse, console.log, opts);
const compareOk = await checkCompare(browse, console.log, opts);
const listsOk = await checkLists(browse, post, console.log, opts);
const monitorsOk = await checkMonitors(browse, post, console.log, opts);
// Last of the fixtures' checks: it ends the running trace.
const liveOk = await checkLive(browse, post, console.log, { ...opts, liveAt });
// After every check that reads every service's traces: the replay's own trace is one more.
const replayOk = await checkReplay(browse, post, console.log, opts);
const ok = await check(
  browse,
  service || undefined,
  console.log,
  {
    // check.sh's own run: it was made to cover every kind of call (a decision, an extraction).
    need,
    settledMs,
  },
);
process.exit(ok && kindsOk && viewsOk && sessionsOk && feedbackOk && toolsOk && compareOk && listsOk && monitorsOk && liveOk && replayOk ? 0 : 1);
