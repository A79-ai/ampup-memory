// Links in what a person typed, said short: a prompt that pastes a long URL reads as the page it names, not as the
// URL. Pure (no React, no styles), so `helpers` exports it for a host's own pages and tests.

/** A URL in text: from `http(s)://` to the next space, less the punctuation that closes the sentence around it. */
const URL_RE = /https?:\/\/[^\s<>"'`]+/g;

/** `s` less the run of `chars` it ends with. A loop, not `/[…]+$/`: that regex rescans a long run once per char. */
function trimEndOf(s: string, chars: string): string {
  let end = s.length;
  while (end > 0 && chars.includes(s[end - 1]!)) end--;
  return s.slice(0, end);
}

/** Where a URL's own text ends: the sentence's `.`, `,`, `)`, … after it aren't part of it. */
function trimUrl(raw: string): string {
  let u = trimEndOf(raw, ".,;:!?'\"’”");
  // A `)` closes the URL only when the URL opened one (a Wikipedia page's `(…)`).
  while (u.endsWith(")") && (u.match(/\(/g)?.length ?? 0) < (u.match(/\)/g)?.length ?? 0))
    u = trimEndOf(u.slice(0, -1), ".,;:!?");
  return u;
}

/** A host as people say it: `gist.githubusercontent.com` as "gist", `www.example.com` as "example.com". */
function hostName(host: string): string {
  const h = host.replace(/^www\./, "");
  if (h === "gist.github.com" || h === "gist.githubusercontent.com") return "gist";
  if (h === "raw.githubusercontent.com") return "github";
  return h;
}

/**
 * A URL said short: a GitHub pull request or issue as `owner/repo#12` (a GitLab merge request as `group/project!12`), a repository as `owner/repo`, anything else as
 * its host and the last part of its path (`gist · LLM_UI_SMELLS.md`), or the host alone. `text` is all of it, for
 * plain text; `host` and `file` are its two parts, for a chip that sets them apart.
 */
export function shortUrl(url: string): { text: string; host: string; file?: string } {
  let u: URL;
  try {
    u = new URL(url);
  } catch {
    return { text: url, host: url };
  }
  const host = hostName(u.hostname);
  const path = u.pathname.split("/").filter(Boolean).map(safeDecode);
  if (host === "github.com" && path.length >= 2) {
    const repo = `${path[0]}/${path[1]}`;
    if ((path[2] === "pull" || path[2] === "issues") && /^\d+$/.test(path[3] ?? ""))
      return { text: `${repo}#${path[3]}`, host: repo, file: `#${path[3]}` };
    if (path.length === 2) return { text: repo, host: repo };
  }
  // A GitLab merge request or issue, on any instance: `<group/…/project>/-/merge_requests/<n>`.
  const dash = path.indexOf("-");
  if (dash >= 2 && /^\d+$/.test(path[dash + 2] ?? "")) {
    const project = path.slice(0, dash).join("/");
    const mark = path[dash + 1] === "merge_requests" ? "!" : path[dash + 1] === "issues" ? "#" : null;
    if (mark) return { text: `${project}${mark}${path[dash + 2]}`, host: project, file: `${mark}${path[dash + 2]}` };
  }
  const file = path[path.length - 1];
  return file ? { text: `${host} · ${file}`, host, file } : { text: host, host };
}

const safeDecode = (s: string) => {
  try {
    return decodeURIComponent(s);
  } catch {
    return s;
  }
};

/** A piece of text: words as they are, or a URL with its short name. */
export type TextPiece = string | { url: string; short: ReturnType<typeof shortUrl> };

/** Text cut at its URLs: the words between them, and each URL (only `http(s)`) with its short name. */
export function urlPieces(text: string): TextPiece[] {
  const out: TextPiece[] = [];
  let at = 0;
  for (const m of text.matchAll(URL_RE)) {
    const url = trimUrl(m[0]);
    if (!url) continue;
    const i = m.index ?? 0;
    if (i > at) out.push(text.slice(at, i));
    out.push({ url, short: shortUrl(url) });
    at = i + url.length;
  }
  if (at < text.length) out.push(text.slice(at));
  return out;
}

/** Text with each URL said short, for where a link can't be: a title, a page's heading. */
export const withShortUrls = (text: string): string =>
  urlPieces(text)
    .map((p) => (typeof p === "string" ? p : p.short.text))
    .join("");

/** Text cut to `max` characters at a word's end, with `…` where it was cut. */
export function cutAt(text: string, max: number): string {
  const t = text.replace(/\s+/g, " ").trim();
  if (t.length <= max) return t;
  const head = t.slice(0, max);
  const space = head.lastIndexOf(" ");
  return `${(space > max * 0.6 ? head.slice(0, space) : head).replace(/[\s,;:.–—-]+$/, "")}…`;
}

/** A message as a heading: its first line that says something, its URLs said short, cut to `max` at a word. */
export function headline(text: string, max = 90): string {
  const line = text
    .split("\n")
    .map((l) => l.trim())
    .find(Boolean);
  return line ? cutAt(withShortUrls(line), max) : "";
}
