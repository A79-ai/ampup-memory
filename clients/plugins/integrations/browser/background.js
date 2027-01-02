// AmpUp Memory for the browser: the one place that talks to the memory server.
//
// The popup, the options page and the chat-site button send messages here; only this worker reads the key and makes
// requests. It calls the memory routes a local server's keyed port answers, and nothing else:
//   GET  /me        who the key reads as (the connection test)
//   POST /search    what search_memory finds: the source text that matches, then the facts linked to it (row protocol)
//   POST /remember  a note, as remember_memory keeps one; a held key's waits for approval (HTTP 202)

// The personal server's keyed port (its engine port, 8080, + 1): the engine's own port answers no browser extension.
const DEFAULT_URL = "http://127.0.0.1:8081";
const TIMEOUT_MS = 10000;
const MAX_QUERY = 1000;

// The key stays in storage.local, never sync, and out of content scripts' reach where the browser lets us say so.
if (chrome.storage.local.setAccessLevel) {
  chrome.storage.local.setAccessLevel({ accessLevel: "TRUSTED_CONTEXTS" }).catch(() => {});
}

async function settings() {
  const s = await chrome.storage.local.get(["url", "key"]);
  return { url: trimUrl(s.url || DEFAULT_URL), key: (s.key || "").trim() };
}

function trimUrl(url) {
  return String(url || "").trim().replace(/\/+$/, "");
}

/** The extension's own origin, which a server refusing browser origins must list (AMPUP_MEMORY_ALLOWED_ORIGINS). */
function ownOrigin() {
  return new URL(chrome.runtime.getURL("/")).origin;
}

class MemoryError extends Error {
  constructor(message, hint, status) {
    super(message);
    this.hint = hint || "";
    this.status = status || 0;
  }
}

/** One request to the server. `key: null` sends none. */
async function call(method, path, body, opts = {}) {
  const s = opts.url ? { url: trimUrl(opts.url), key: opts.key } : await settings();
  const key = opts.key === undefined ? s.key : opts.key;
  if (!s.url) throw new MemoryError("No server is set.", "Set one in the extension's options.");
  const headers = { "content-type": "application/json" };
  if (key) headers.authorization = `Bearer ${key}`;
  let r;
  try {
    r = await fetch(s.url + path, {
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: AbortSignal.timeout(TIMEOUT_MS),
      credentials: "omit",
      cache: "no-store",
    });
  } catch (e) {
    if (e && e.name === "TimeoutError") {
      const seconds = TIMEOUT_MS / 1000;
      const isRemember = path === "/remember";
      throw new MemoryError(
        `The server did not answer in ${seconds} seconds.`,
        isRemember
          ? "The note may still have been kept. Search for it before trying again."
          : "Check that the server is running, or check the URL in the options.",
      );
    }
    if (key && /[^\x20-\x7E]/.test(key)) {
      throw new MemoryError(
        "The API key contains invalid characters.",
        "Check or re-paste it in Options.",
      );
    }
    throw new MemoryError(
      `Nothing answers at ${s.url}.`,
      "Start your memory (ampup-memory serve org <port> --local), or check the URL in the options.",
    );
  }
  const text = await r.text();
  let data;
  try {
    data = JSON.parse(text);
  } catch {
    if (r.ok) {
      throw new MemoryError(
        "This isn't an AmpUp Memory server.",
        "Check the server address in the options.",
        r.status,
      );
    }
  }
  if (!r.ok) {
    const said = (data && data.error) || text || r.statusText;
    throw refusal(r.status, said);
  }
  return { status: r.status, data };
}

/** What a refusal means for the person, with what to do about it. */
function refusal(status, said) {
  if (status === 403 && /origin not allowed/i.test(said)) {
    return new MemoryError(
      "The server refuses requests from this browser extension.",
      `It refuses browser origins it isn't told about. Add ${ownOrigin()} to your personal server's allowed origins, or start the engine with AMPUP_MEMORY_ALLOWED_ORIGINS=${ownOrigin()}.`,
      status,
    );
  }
  if (status === 403 && /127\.0\.0\.1 or localhost only/.test(said)) {
    return new MemoryError(
      "That is the memory's local port, which answers no browser extension.",
      "Use its keyed port instead (serve ... --keyed-port PORT; a personal server's is its port + 1, 8081 by default).",
      status,
    );
  }
  if (status === 401) {
    return new MemoryError("The server refused the key.", "Check the key in the options, or mint a new one.", status);
  }
  if (status === 403 && /only reads/i.test(said)) {
    return new MemoryError("This key only reads.", "Use a writer key, or a held key to have notes wait for approval.", status);
  }
  if (status === 404 && /not on this port/i.test(said)) {
    return new MemoryError("That port doesn't serve this route.", said, status);
  }
  return new MemoryError(`The server answered ${status}: ${said}`, "", status);
}

/** The row protocol's one answer: `{data: [[0, value]]}`. */
async function row(path, ...args) {
  const { data } = await call("POST", path, { data: [[0, ...args]] });
  const out = data && data.data && data.data[0] ? data.data[0][1] : null;
  if (out && typeof out === "object" && !Array.isArray(out) && Object.keys(out).length === 1 && out.error) {
    throw new MemoryError(out.error);
  }
  return out;
}

function day(v, local = false) {
  if (v === null || v === undefined || v === "") return "";
  // The search answers microseconds since the epoch.
  const d = typeof v === "number" ? new Date(v / 1000) : new Date(v);
  if (isNaN(d.getTime())) return "";
  if (!local) return d.toISOString().slice(0, 10);
  const y = d.getFullYear();
  const m = String(d.getMonth() + 1).padStart(2, "0");
  const dom = String(d.getDate()).padStart(2, "0");
  return `${y}-${m}-${dom}`;
}


/** A source as a person reads it: `browser:example.com` stays, a server prefix goes. */
function sourceName(s) {
  if (!s) return "";
  const m = String(s).match(/(?:^|:)(browser:[^\s]+)$/);
  return m ? m[1] : String(s).replace(/^mcp:remember_memory:[^:]*:/, "");
}

/** What the query names and the source text that matches, then the facts linked to them: what search_memory
 * answers, as data. */
async function search(query, k = 8) {
  const q = String(query || "").trim().slice(0, MAX_QUERY);
  if (!q) return { facts: [], passages: [] };
  let found = (await row("/search", q, k)) || {};
  // A server before this answers its facts alone, as a list.
  if (Array.isArray(found)) found = { hits: found };
  const outFacts = (found.hits || []).map((h) => {
    const said = h.quote ? String(h.quote) : "";
    const value = typeof h.value === "string" ? h.value : JSON.stringify(h.value);
    return {
      kind: "fact",
      text: said || `${h.entity}: ${h.predicate} ${value}`,
      detail: `${h.entity} · ${h.predicate}: ${value}`,
      date: day(h.valid_from),
      id: h.fact_id,
    };
  });
  const outPassages = [...(found.named || []), ...(found.passages || [])].slice(0, k).map((p) => ({
    kind: "passage",
    text: String(p.text || p.title || ""),
    detail: sourceName(p.source),
        date: day(p.occurred_at, true),
    id: p.episode_id,
  }));
  return { facts: outFacts, passages: outPassages };
}

async function remember(body, source) {
  const { status, data } = await call("POST", "/remember", { source, body });
  if (status === 202 || (data && data.approval === "waiting")) {
    return { held: true, id: data && data.held, message: "Waiting for your approval in Studio." };
  }
  return { held: false, id: data && data.episode_id, message: "Remembered." };
}

/** The options page's check: the key reads here, and the browser may write here. */
async function testConnection(url, key) {
  const { data } = await call("GET", "/me", undefined, { url, key });
  const org = (data && data.org) || "your memory";
  // A browser sends its Origin on a POST, not on that GET: search once, so a server refusing it says so now.
  await call("POST", "/search", { data: [[0, "connection test", 1]] }, { url, key });
  return { ok: true, message: `Connected to ${org} with this key.` };
}

function hostOf(url) {
  try {
    return new URL(url).host || "page";
  } catch {
    return "page";
  }
}

/** Shows a short note on the page the person acted on (the context menu grants this tab for the click). */
async function toast(tabId, message, kind) {
  if (tabId === undefined || tabId < 0) return;
  try {
    await chrome.scripting.executeScript({
      target: { tabId },
      args: [message, kind],
      func: (message, kind) => {
        const old = document.getElementById("ampup-memory-toast");
        if (old) old.remove();
        const host = document.createElement("div");
        host.id = "ampup-memory-toast";
        const root = host.attachShadow({ mode: "closed" });
        const box = document.createElement("div");
        box.textContent = message;
        box.setAttribute("role", "status");
        box.style.cssText = [
          "position:fixed", "right:16px", "bottom:16px", "z-index:2147483647", "max-width:360px",
          "padding:10px 14px", "border-radius:10px", "font:13px/1.4 system-ui,sans-serif",
          "color:#fff", "box-shadow:0 4px 16px rgba(0,0,0,.25)",
          `background:${kind === "error" ? "#9b2c2c" : kind === "held" ? "#7a5b12" : "#232428"}`,
        ].join(";");
        root.appendChild(box);
        document.documentElement.appendChild(host);
        setTimeout(() => host.remove(), 6000);
      },
    });
  } catch {
    // A page scripts can't reach (the browser's own pages, the web store): the badge still says how it went.
  }
}

function badge(text, color) {
  chrome.action.setBadgeText({ text }).catch(() => {});
  if (color) chrome.action.setBadgeBackgroundColor({ color }).catch(() => {});
  setTimeout(() => chrome.action.setBadgeText({ text: "" }).catch(() => {}), 5000);
}

/** The context menu's "Remember": a selection, or the page's title and address. */
async function rememberFromMenu(info, tab) {
  const url = (tab && tab.url) || info.pageUrl || "";
  const title = (tab && tab.title) || "";
  const source = `browser:${hostOf(url)}`;
  const selected = String(info.selectionText || "").trim();
  const body = selected
    ? `${selected}\n\nFrom ${title ? `"${title}" ` : ""}${url}`
    : `${title || url}\n${url}`;
  let result;
  try {
    const r = await remember(body, source);
    result = { ok: true, ...r, at: Date.now(), source };
    badge(r.held ? "…" : "✓", r.held ? "#b7791f" : "#2f855a");
    await toast(tab && tab.id, r.held ? "AmpUp Memory: waiting for your approval in Studio." : "AmpUp Memory: remembered.", r.held ? "held" : "ok");
  } catch (e) {
    result = { ok: false, error: e.message, hint: e.hint, at: Date.now(), source };
    badge("!", "#c53030");
    await toast(tab && tab.id, `AmpUp Memory: ${e.message} ${e.hint || ""}`.trim(), "error");
  }
  await chrome.storage.local.set({ lastRemember: result });
  return result;
}

function menus() {
  chrome.contextMenus.removeAll(() => {
    chrome.contextMenus.create({ id: "remember-selection", title: "Remember this selection", contexts: ["selection"] });
    chrome.contextMenus.create({ id: "remember-page", title: "Remember this page", contexts: ["page"] });
  });
}

chrome.runtime.onInstalled.addListener(menus);
chrome.runtime.onStartup.addListener(menus);
chrome.contextMenus.onClicked.addListener((info, tab) => {
  if (info.menuItemId === "remember-selection" || info.menuItemId === "remember-page") {
    rememberFromMenu(info, tab);
  }
});

chrome.runtime.onMessage.addListener((msg, sender, reply) => {
  // A content script's sender.url is the chat page; the popup's and options page's are the extension's own.
  const fromPage = !String(sender.url || "").startsWith(chrome.runtime.getURL(""));
  const run = async () => {
    switch (msg && msg.type) {
      case "search":
        return { ok: true, ...(await search(msg.query, msg.k)) };
      case "status": {
        const s = await settings();
        return { ok: true, url: s.url, configured: Boolean(s.key), origin: ownOrigin() };
      }
      // Only the extension's own pages may test keys, save notes from a page or read what was last saved.
      case "test":
        if (fromPage) throw new MemoryError("not from a page");
        return await testConnection(msg.url, msg.key);
      case "lastRemember":
        if (fromPage) throw new MemoryError("not from a page");
        return { ok: true, ...((await chrome.storage.local.get("lastRemember")).lastRemember || {}) };
      default:
        throw new MemoryError(`unknown message ${msg && msg.type}`);
    }
  };
  run().then(reply, (e) => reply({ ok: false, error: e.message, hint: e.hint || "" }));
  return true;
});
