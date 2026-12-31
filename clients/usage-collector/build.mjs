// Builds crates/memstore-client/assets/usage-collector.mjs, which the client carries: src/collector.ts with the parser
// of CodeBurn at the commit below, in one file. `--check` fails unless the committed file is that build (CI does).
//
//   npm ci --ignore-scripts && npm run build
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";
import { build } from "esbuild";

/** CodeBurn 0.9.29. A new version: its commit, then the sha256 this prints. */
const COMMIT = "1abd53d7b9d3fcc10c0b6b6f53eb9f633d3c2c20";
const SHA256 = "00c2ccbccbe3b9566542c01ce4b0d6917dfca53b99d4feb999c94492fcfa2f22";

const here = dirname(fileURLToPath(import.meta.url));
const out = join(here, "../../crates/memstore-client/assets/usage-collector.mjs");
const source = join(here, "node_modules", `.codeburn-${COMMIT}`);

if (!existsSync(source)) {
  const url = `https://codeload.github.com/getagentseal/codeburn/tar.gz/${COMMIT}`;
  const r = await fetch(url);
  if (!r.ok) throw new Error(`${url}: ${r.status}`);
  const archive = Buffer.from(await r.arrayBuffer());
  const got = createHash("sha256").update(archive).digest("hex");
  if (got !== SHA256) throw new Error(`${url} has sha256 ${got}, not ${SHA256}`);
  const tmp = `${source}.tmp`;
  rmSync(tmp, { recursive: true, force: true });
  mkdirSync(tmp, { recursive: true });
  writeFileSync(join(tmp, "a.tgz"), archive);
  execFileSync("tar", ["-xzf", "a.tgz", "--strip-components=1"], { cwd: tmp });
  rmSync(join(tmp, "a.tgz"));
  renameSync(tmp, source);
}

const codeburn = {
  name: "codeburn",
  setup(b) {
    b.onResolve({ filter: /^codeburn\// }, (a) => ({
      path: join(source, a.path.slice("codeburn/".length).replace(/\.js$/, ".ts")),
    }));
    // The one place the parser leaves a log for later, by when it was last written: here also by when it begins
    // (src/begins.ts), so a run over older days doesn't hold every newer log too.
    b.onLoad({ filter: /[\\/]src[\\/]parser\.ts$/ }, ({ path }) => {
      const text = readFileSync(path, "utf8");
      const last = "if (!shouldDeferToBackgroundFill(fp, cached, firstPaintFloorMs, firstPaintIncludesCachedFiles)) return false";
      if (text.split(last).length !== 2) throw new Error("the parser no longer defers a log where this looks for it");
      const both = last.replace(")) return", ") && !beginsTooLate(path)) return");
      return { contents: `import { beginsTooLate } from ${JSON.stringify(join(here, "src/begins.ts"))}\n${text.replace(last, both)}`, loader: "ts" };
    });
    // The server prices what is sent, so the parser's price lists (two thirds of the file) are left out.
    b.onLoad({ filter: /(litellm-snapshot|pricing-fallback)\.json$/ }, () => ({ contents: "{}", loader: "json" }));
  },
};
const { outputFiles } = await build({
  entryPoints: [join(here, "src/collector.ts")],
  absWorkingDir: here,
  bundle: true,
  write: false,
  platform: "node",
  format: "esm",
  target: "node26",
  charset: "utf8",
  legalComments: "none",
  minifyWhitespace: true,
  lineLimit: 200,
  nodePaths: [join(here, "node_modules")],
  plugins: [codeburn],
  banner: {
    js:
      "// Built by clients/usage-collector (npm run build): don't edit. Holds the log parser of CodeBurn " +
      `(github.com/getagentseal/codeburn at ${COMMIT.slice(0, 12)}, MIT), chalk, strip-ansi and ansi-regex (MIT): their ` +
      "licences are in THIRD-PARTY-NOTICES.txt.",
  },
});
const text = outputFiles[0].text;
if (process.argv.includes("--check")) {
  if (!existsSync(out) || readFileSync(out, "utf8") !== text) {
    console.error(`${out} isn't the build of clients/usage-collector: run npm run build there and commit it`);
    process.exit(1);
  }
  console.log("usage-collector.mjs is the build of its source");
} else {
  mkdirSync(dirname(out), { recursive: true });
  writeFileSync(out, text);
  console.log(`wrote ${out} (${(text.length / 1024).toFixed(0)} KB)`);
}
