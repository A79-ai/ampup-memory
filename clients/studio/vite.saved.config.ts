import { createHash } from "node:crypto";
import react from "@vitejs/plugin-react";
import { defineConfig, type Plugin } from "vite";

// dist/saved.html: the page `ampup-memory-client admin advice|traces … --html` writes its data into (src/saved.tsx),
// whole in one file, so it opens from a disk with no server and no network. Built after the app, beside it.

/**
 * The build's one script and one stylesheet written into the page, and a policy that lets it run that script alone
 * and reach nothing: what is saved in it (transcripts, tool output) is other people's text.
 */
function oneFile(): Plugin {
  return {
    name: "one-file",
    enforce: "post",
    generateBundle(_, bundle) {
      const page = bundle["saved.html"];
      if (page?.type !== "asset") return this.error("no saved.html in the build");
      let js = "";
      let css = "";
      for (const [name, f] of Object.entries(bundle)) {
        if (f === page) continue;
        if (f.type === "chunk") js += f.code;
        else if (name.endsWith(".css")) css += String(f.source);
        else return this.error(`${name} isn't written into the page`);
        delete bundle[name];
      }
      // Neither can close the tag it sits in.
      js = js.replace(/<\/(script)/gi, "<\\/$1").replace(/<!--/g, "<\\!--");
      // A browser reads a NUL in a page as another character, which the script's hash isn't of.
      js = js.replaceAll("\0", "\\x00");
      css = css.replace(/<\/(style)/gi, "<\\/$1");
      const hash = createHash("sha256").update(js).digest("base64");
      const policy = `default-src 'none'; script-src 'sha256-${hash}'; style-src 'unsafe-inline'; font-src data:; img-src data:; base-uri 'none'; form-action 'none'`;
      const html = String(page.source)
        .replace(/\s*<script type="module"[^>]*><\/script>/, "")
        .replace(/\s*<link rel="(stylesheet|modulepreload)"[^>]*>/g, "")
        .replace("<head>", () => `<head>\n    <meta http-equiv="Content-Security-Policy" content="${policy}" />`)
        .replace("</head>", () => `<style>${css}</style>\n  </head>`)
        .replace("</body>", () => `<script type="module">${js}</script>\n  </body>`);
      page.source = html;
    },
  };
}

export default defineConfig({
  root: import.meta.dirname,
  plugins: [react(), oneFile()],
  build: {
    outDir: "dist",
    emptyOutDir: false,
    copyPublicDir: false,
    assetsInlineLimit: Number.MAX_SAFE_INTEGER,
    chunkSizeWarningLimit: 4000,
    rollupOptions: { input: "saved.html", output: { codeSplitting: false } },
  },
});
