import react from "@vitejs/plugin-react";
import { defineConfig, type Plugin } from "vite";
// Read here too, so a usage metric that isn't one stops the build.
import "./src/studio/usageMetrics";

// The app `ampup-memory serve --local` serves at /studio (built into dist/). Its links are hashes
// (`/studio/#/f/...`), so the server answers one page and the pages route themselves.
//
// `npm run dev` serves it on :5174 and forwards the memory's routes to a local server (AMPUP_MEMORY_STUDIO_SERVER,
// http://127.0.0.1:8080 by default: `ampup-memory serve --local`), as if from the same origin.
//
// To read a hosted memory instead, give the dev server a sign-in token and the org (AMPUP_MEMORY_STUDIO_TOKEN and
// AMPUP_MEMORY_STUDIO_ORG, with AMPUP_MEMORY_STUDIO_SERVER the hosted server): each request is sent on with them, and
// an `/admin` op names the org in its body, as a hosted server asks. The token stays in the dev server, never in the
// pages.
const server = process.env.AMPUP_MEMORY_STUDIO_SERVER ?? "http://127.0.0.1:8080";
const token = process.env.AMPUP_MEMORY_STUDIO_TOKEN;
const org = process.env.AMPUP_MEMORY_STUDIO_ORG;
const ROUTES = ["/browse", "/search", "/me", "/lessons", "/mcp", "/agent/run", "/admin", "/learn", "/skills", "/traces", "/forget"];
const memory = {
  target: server,
  changeOrigin: true,
  // The server takes browser writes from its own origin only: forwarded, they come from it.
  headers: { origin: new URL(server).origin },
};

/** The memory's routes sent on to a hosted server, signed in as the token's person, in `org`. */
function hosted(token: string, org: string): Plugin {
  return {
    name: "memory-hosted",
    configureServer(dev) {
      dev.middlewares.use(async (req, res, next) => {
        const url = req.url ?? "";
        if (!ROUTES.some((p) => url === p || url.startsWith(`${p}?`) || url.startsWith(`${p}/`))) return next();
        try {
          const chunks: Buffer[] = [];
          for await (const c of req) chunks.push(c as Buffer);
          let body: string | undefined = chunks.length ? Buffer.concat(chunks).toString("utf8") : undefined;
          if (body && url.startsWith("/admin")) {
            const op = JSON.parse(body) as Record<string, unknown>;
            if (op.org == null) body = JSON.stringify({ ...op, org });
          }
          const r = await fetch(`${server}${url}`, {
            method: req.method,
            headers: {
              authorization: `Bearer ${token}`,
              "x-memstore-org": org,
              ...(body ? { "content-type": "application/json" } : {}),
            },
            body,
          });
          res.statusCode = r.status;
          res.setHeader("content-type", r.headers.get("content-type") ?? "application/json");
          res.end(Buffer.from(await r.arrayBuffer()));
        } catch (e) {
          res.statusCode = 502;
          res.setHeader("content-type", "application/json");
          res.end(JSON.stringify({ error: `the hosted server didn't answer: ${String(e)}` }));
        }
      });
    },
  };
}

export default defineConfig({
  root: __dirname,
  base: "/studio/",
  plugins: [react(), ...(token && org ? [hosted(token, org)] : [])],
  build: { outDir: "dist", emptyOutDir: true },
  server: {
    port: 5174,
    proxy: token && org ? undefined : Object.fromEntries(ROUTES.map((p) => [p, memory])),
  },
});
