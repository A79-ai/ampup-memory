// tools/dev/otel-traces/check.sh's reader: node cli.mjs <receiver base URL> [service], with the reader's headers in
// MEMSTORE_HEADERS (`key=value,key2=value2`).
import { check } from "./check";

const [base, service] = process.argv.slice(2);
const headers: Record<string, string> = { "content-type": "application/json" };
for (const kv of (process.env.MEMSTORE_HEADERS ?? "")
  .split(",")
  .filter(Boolean)) {
  const i = kv.indexOf("=");
  headers[kv.slice(0, i)] = kv.slice(i + 1);
}
const ok = await check(
  async (body) => {
    const r = await fetch(`${base}/browse`, {
      method: "POST",
      headers,
      body: JSON.stringify(body),
    });
    if (!r.ok)
      throw new Error(
        `/browse ${JSON.stringify(body)}: ${r.status} ${await r.text()}`,
      );
    return r.json();
  },
  service || undefined,
  console.log,
  {
    // check.sh's own run: it was made to cover every kind of call (a decision, an extraction).
    need: process.env.OTEL_CHECK_NEED === "1",
    // A deployment's: traces whose last span is newer than this are still under way.
    settledMs: Number(process.env.OTEL_CHECK_SETTLED_MS ?? 0) || undefined,
  },
);
process.exit(ok ? 0 : 1);
