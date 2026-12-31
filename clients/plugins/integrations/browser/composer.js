// The "Add memory" button by a chat site's composer (sites.js says where the composer is).
//
// A click searches the person's memory with what they've typed so far and adds the best matches to the composer as
// a quoted block. The person reads it, edits it and sends it themselves: nothing is added unasked, and nothing of the
// conversation is kept. This script never sees the key: the extension's worker makes the request.
(() => {
  const sites = globalThis.AMPUP_MEMORY_SITES || [];
  const site = sites.find((s) => s.hosts.some((h) => location.hostname === h || location.hostname.endsWith("." + h)));
  if (!site || window.__ampupMemoryComposer) return;
  window.__ampupMemoryComposer = true;

  const MAX_LINES = 5;
  let host, button, note, noteTimer;
  let busy = false;

  function visible(el) {
    if (!el || !el.isConnected) return false;
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0;
  }

  /** The composer and its frame, or null: a selector that matches nothing (or throws) is skipped. */
  function find() {
    for (const sel of site.composer) {
      let found;
      try {
        found = [...document.querySelectorAll(sel)].find(visible);
      } catch {
        continue;
      }
      if (!found) continue;
      let frame = null;
      for (const a of site.anchor || []) {
        try {
          frame = found.closest(a);
        } catch {
          frame = null;
        }
        if (frame && visible(frame)) break;
        frame = null;
      }
      return { composer: found, frame: frame || found };
    }
    return null;
  }

  function build() {
    host = document.createElement("div");
    host.id = "ampup-memory-composer";
    host.style.cssText = "position:fixed;z-index:2147483646;display:none;top:0;left:0;";
    const root = host.attachShadow({ mode: "closed" });
    const style = document.createElement("style");
    style.textContent = `
      :host { all: initial; }
      .wrap { display: flex; flex-direction: column; align-items: flex-end; gap: 4px; font: 12px/1.3 system-ui, sans-serif; }
      button { all: unset; cursor: pointer; display: inline-flex; align-items: center; gap: 6px; padding: 4px 10px;
        border-radius: 999px; background: #232428; color: #fff; font: 600 12px/1.3 system-ui, sans-serif;
        box-shadow: 0 1px 4px rgba(0,0,0,.2); }
      button:hover { background: #3a3b40; }
      button:focus-visible { outline: 2px solid #d2a232; outline-offset: 2px; }
      button[aria-busy="true"] { opacity: .7; cursor: progress; }
      .dot { width: 8px; height: 8px; border-radius: 50%; background: #d2a232; }
      .note { max-width: 320px; padding: 6px 10px; border-radius: 8px; background: #232428; color: #fff;
        box-shadow: 0 2px 8px rgba(0,0,0,.25); }
      .note.error { background: #9b2c2c; }
      .note[hidden] { display: none; }
    `;
    const wrap = document.createElement("div");
    wrap.className = "wrap";
    note = document.createElement("div");
    note.className = "note";
    note.hidden = true;
    note.setAttribute("role", "status");
    button = document.createElement("button");
    button.type = "button";
    button.title = "Search your AmpUp Memory with what you've typed, and add what it finds here";
    const dot = document.createElement("span");
    dot.className = "dot";
    button.append(dot, document.createTextNode("Add memory"));
    // Keep the composer's focus and selection while the button is pressed.
    button.addEventListener("mousedown", (e) => e.preventDefault());
    button.addEventListener("click", onClick);
    wrap.append(note, button);
    root.append(style, wrap);
    document.documentElement.appendChild(host);
  }

  function say(text, error) {
    note.textContent = text;
    note.className = error ? "note error" : "note";
    note.hidden = false;
    clearTimeout(noteTimer);
    noteTimer = setTimeout(() => (note.hidden = true), error ? 8000 : 4000);
  }

  function place() {
    try {
      const at = find();
      if (!at) {
        host.style.display = "none";
        return;
      }
      const r = at.frame.getBoundingClientRect();
      const view = document.documentElement;
      host.style.display = "block";
      // Pinned by its bottom-right corner to the frame's top-right, so a note shown above the button grows up and
      // left; below the frame where there is no room above it.
      host.style.right = `${Math.round(Math.max(4, view.clientWidth - r.right))}px`;
      host.style.left = "auto";
      if (r.top >= 40) {
        host.style.top = "auto";
        host.style.bottom = `${Math.round(view.clientHeight - r.top + 6)}px`;
      } else {
        host.style.bottom = "auto";
        host.style.top = `${Math.round(r.bottom + 6)}px`;
      }
    } catch {
      host.style.display = "none";
    }
  }

  const CONTEXT_HEADER = "Context from my memory (AmpUp Memory):";

  function draftOf(el) {
    return (el.tagName === "TEXTAREA" ? el.value : el.innerText || "").trim();
  }

  /** Strips previously inserted memory blocks so repeated searches only use the user's question. */
  function queryOf(draft) {
    const idx = draft.indexOf(CONTEXT_HEADER);
    return (idx >= 0 ? draft.slice(0, idx) : draft).trim();
  }

  // Source text first, then the facts linked to it, as the search ranks them.
  const linesOf = (found) => [...found.passages, ...found.facts];

  function quotedLines(found) {
    return linesOf(found).slice(0, MAX_LINES).map((l) => {
      const text = String(l.text).replace(/\s+/g, " ").trim();
      return `> ${text}${l.date ? ` (${l.date})` : ""}`;
    });
  }

  function block(lines) {
    return [CONTEXT_HEADER, ...lines].join("\n");
  }

  function caretToEnd(el) {
    el.focus();
    const sel = window.getSelection();
    const range = document.createRange();
    range.selectNodeContents(el);
    range.collapse(false);
    sel.removeAllRanges();
    sel.addRange(range);
  }

  /** Adds `text` at the end of the composer, as the site's own editor would take typing or a paste. */
  function insert(el, text) {
    if (el.tagName === "TEXTAREA") {
      const before = el.value;
      const value = before.trim() ? `${before.replace(/\s+$/, "")}\n\n${text}` : text;
      const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value").set;
      setter.call(el, value);
      el.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertText", data: text }));
      el.focus();
      el.setSelectionRange(value.length, value.length);
      return el.value.includes(text.split("\n")[0]);
    }
    const head = text.split("\n")[0];
    const add = (el.innerText || "").trim() ? `\n\n${text}` : text;
    caretToEnd(el);
    // Rich editors (ProseMirror, Quill) take a paste and turn its lines into their own paragraphs.
    try {
      const data = new DataTransfer();
      data.setData("text/plain", add);
      const paste = new ClipboardEvent("paste", { clipboardData: data, bubbles: true, cancelable: true });
      if (!el.dispatchEvent(paste) && (el.innerText || "").includes(head)) return true;
    } catch {
      // No synthetic paste here: type it instead.
    }
    caretToEnd(el);
    try {
      if (document.execCommand("insertText", false, add) && (el.innerText || "").includes(head)) return true;
    } catch {
      // Fall through to adding the lines by hand.
    }
    caretToEnd(el);
    for (const line of add.split("\n")) {
      const p = document.createElement("p");
      p.textContent = line;
      el.appendChild(p);
    }
    el.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertText", data: add }));
    return (el.innerText || "").includes(head);
  }

  async function onClick() {
    if (busy) return;
    const at = find();
    if (!at) return place();
    const draft = draftOf(at.composer);
    const query = queryOf(draft);
    if (!query) {
      say("Type what you'll ask first: Add memory searches your memory with it.");
      return;
    }
    busy = true;
    button.setAttribute("aria-busy", "true");
    try {
      const found = await chrome.runtime.sendMessage({ type: "search", query, k: 8 });
      if (!found || !found.ok) {
        say(`${(found && found.error) || "The search failed."} ${(found && found.hint) || ""}`.trim(), true);
        return;
      }
      if (!found.facts.length && !found.passages.length) {
        say("Nothing in your memory matches what you've typed.");
        return;
      }
      const now = find();
      if (!now) return place();
      const existing = draftOf(now.composer);
      const freshLines = quotedLines(found).filter((line) => !existing.includes(line));
      if (!freshLines.length) {
        say("All matching notes from your memory are already in this composer.");
        return;
      }
      if (insert(now.composer, block(freshLines))) {
        say(`Added ${freshLines.length} from your memory. Read it over before you send.`);
      } else {
        say("Couldn't add it to this composer. Search from the toolbar button and copy it instead.", true);
      }
    } catch (e) {
      // The extension was reloaded or removed under this page: nothing to do here any more.
      say("AmpUp Memory was updated: reload the page to use it here.", true);
    } finally {
      busy = false;
      button.removeAttribute("aria-busy");
    }
  }

  try {
    build();
  } catch {
    return;
  }
  let queued = false;
  const soon = () => {
    if (queued) return;
    queued = true;
    requestAnimationFrame(() => {
      queued = false;
      place();
    });
  };
  window.addEventListener("resize", soon, { passive: true });
  window.addEventListener("scroll", soon, { passive: true, capture: true });
  setInterval(place, 800);
  place();
})();
