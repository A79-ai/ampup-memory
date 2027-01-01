// The "Add memory" button by a chat site's composer (sites.js says where the composer is).
//
// A click searches the person's memory with what they've typed so far and adds the best matches to the composer as
// a quoted block. A later click searches without the notes added before, and adds only the ones not there yet.
// The person reads it, edits it and sends it themselves: nothing is added unasked, and nothing of the conversation is
// kept. This script never sees the key: the extension's worker makes the request.
(() => {
  const sites = globalThis.AMPUP_MEMORY_SITES || [];
  const site = sites.find((s) => s.hosts.some((h) => location.hostname === h || location.hostname.endsWith("." + h)));
  if (!site || window.__ampupMemoryComposer) return;
  window.__ampupMemoryComposer = true;

  const MAX_LINES = 5;
  const HEAD = "Context from my memory (AmpUp Memory):";
  // The note lines added on this page, so that what the person types at the end of one is told apart from it.
  const added = new Set();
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

  function textOf(el) {
    return (el.tagName === "TEXTAREA" ? el.value : el.innerText || "").trim();
  }

  const oneLine = (s) => String(s).replace(/\s+/g, " ").trim();

  /** What the person typed, without the notes added before, and those notes. A block is its first line and the quoted
   * lines under it (an editor may put empty lines between them). */
  function read(el) {
    const typed = [];
    const notes = new Set();
    let inBlock = false;
    for (const raw of textOf(el).split("\n")) {
      const line = oneLine(raw);
      // The longest match: one note can start with the whole of another.
      const known = [...added].filter((n) => line.startsWith(n)).sort((a, b) => b.length - a.length)[0];
      if (line === HEAD) {
        inBlock = true;
      } else if (known || (inBlock && line.startsWith(">"))) {
        notes.add(known || line);
        if (known && line.length > known.length) typed.push(line.slice(known.length).trim());
      } else if (line || !inBlock) {
        inBlock = false;
        typed.push(raw);
      }
    }
    return { typed: typed.join("\n").trim(), notes };
  }

  // Source text first, then the facts linked to it, as the search ranks them.
  const linesOf = (found) => [...found.passages, ...found.facts];

  /** The best matches as quoted lines, each once. */
  function quoted(found) {
    const lines = linesOf(found).slice(0, MAX_LINES);
    return [...new Set(lines.map((l) => oneLine(`> ${l.text}${l.date ? ` (${l.date})` : ""}`)))];
  }

  const headsIn = (el) => textOf(el).split(HEAD).length - 1;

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
    const heads = headsIn(el);
    const took = () => headsIn(el) > heads;
    if (el.tagName === "TEXTAREA") {
      const before = el.value;
      const value = before.trim() ? `${before.replace(/\s+$/, "")}\n\n${text}` : text;
      const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value").set;
      setter.call(el, value);
      el.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertText", data: text }));
      el.focus();
      el.setSelectionRange(value.length, value.length);
      return took();
    }
    const add = (el.innerText || "").trim() ? `\n\n${text}` : text;
    caretToEnd(el);
    // Rich editors (ProseMirror, Quill) take a paste and turn its lines into their own paragraphs.
    try {
      const data = new DataTransfer();
      data.setData("text/plain", add);
      const paste = new ClipboardEvent("paste", { clipboardData: data, bubbles: true, cancelable: true });
      if (!el.dispatchEvent(paste) && took()) return true;
    } catch {
      // No synthetic paste here: type it instead.
    }
    caretToEnd(el);
    try {
      if (document.execCommand("insertText", false, add) && took()) return true;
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
    return took();
  }

  async function onClick() {
    if (busy) return;
    const at = find();
    if (!at) return place();
    const draft = read(at.composer).typed;
    if (!draft) {
      say("Type what you'll ask first: Add memory searches your memory with it.");
      return;
    }
    busy = true;
    button.setAttribute("aria-busy", "true");
    try {
      const found = await chrome.runtime.sendMessage({ type: "search", query: draft, k: 8 });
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
      const { notes } = read(now.composer);
      const fresh = quoted(found).filter((l) => !notes.has(l));
      if (!fresh.length) {
        say("Nothing new: what your memory has on this is already here.");
        return;
      }
      if (insert(now.composer, [HEAD, ...fresh].join("\n"))) {
        fresh.forEach((l) => added.add(l));
        say(`Added ${fresh.length} from your memory. Read it over before you send.`);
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
