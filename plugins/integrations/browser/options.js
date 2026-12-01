// The options page: the server and key, kept in storage.local (never sync), and a check that they work.
const $ = (id) => document.getElementById(id);
const DEFAULT_URL = "http://127.0.0.1:8081";
// Loopback servers are in the manifest's host permissions; any other server is asked for when it is saved.
const LOOPBACK = new Set(["127.0.0.1", "localhost"]);

function show(text, kind, hint) {
  $("status").textContent = text;
  $("status").className = `status ${kind || ""}`;
  $("hint").textContent = hint || "";
}

function parse(raw) {
  try {
    const u = new URL(raw.trim());
    if (u.protocol !== "http:" && u.protocol !== "https:") return null;
    return u;
  } catch {
    return null;
  }
}

async function test(url, key) {
  show("Testing…", "");
  const out = await chrome.runtime.sendMessage({ type: "test", url, key });
  if (!out || !out.ok) show((out && out.error) || "The test failed.", "err", out && out.hint);
  else show(out.message, out.warn ? "warn" : "ok", out.hint);
  return out;
}

$("form").addEventListener("submit", (e) => {
  e.preventDefault();
  const u = parse($("url").value);
  if (!u) {
    show("That isn't an http or https address.", "err");
    return;
  }
  const url = u.origin + u.pathname.replace(/\/+$/, "");
  const key = $("key").value.trim();
  // Asked straight from the click (browsers grant permissions only during one), before anything is awaited.
  const granted = LOOPBACK.has(u.hostname)
    ? Promise.resolve(true)
    : chrome.permissions.request({ origins: [`${u.protocol}//${u.hostname}/*`] });
  granted
    .then(async (ok) => {
      if (!ok) {
        show(`The extension needs your permission to reach ${u.host}.`, "err", "Save again and allow it.");
        return;
      }
      await chrome.storage.local.set({ url, key });
      $("url").value = url;
      await test(url, key);
    })
    .catch((err) => show(String(err && err.message ? err.message : err), "err"));
});

$("test").addEventListener("click", () => {
  const u = parse($("url").value);
  if (!u) {
    show("That isn't an http or https address.", "err");
    return;
  }
  test(u.origin + u.pathname.replace(/\/+$/, ""), $("key").value.trim());
});

(async () => {
  const s = await chrome.storage.local.get(["url", "key"]);
  $("url").value = s.url || DEFAULT_URL;
  $("key").value = s.key || "";
  const origin = new URL(chrome.runtime.getURL("/")).origin;
  $("origin-personal").textContent = `ampup-memory-personal origins add ${origin}`;
  $("origin").textContent = `AMPUP_MEMORY_ALLOWED_ORIGINS=${origin}`;
})();
