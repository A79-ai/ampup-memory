// The toolbar popup: search your memory and copy what it finds.
const $ = (id) => document.getElementById(id);

function status(text, kind) {
  $("status").textContent = text;
  $("status").className = `status ${kind || "muted"}`;
}

function item(hit) {
  const li = document.createElement("li");
  const text = document.createElement("div");
  text.className = "text";
  text.textContent = hit.text;
  const meta = document.createElement("div");
  meta.className = "meta muted";
  const where = document.createElement("span");
  where.textContent = [hit.date, hit.detail].filter(Boolean).join(" · ");
  where.title = where.textContent;
  const copy = document.createElement("button");
  copy.type = "button";
  copy.textContent = "Copy";
  copy.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(hit.date ? `${hit.text} (${hit.date})` : hit.text);
      copy.textContent = "Copied";
    } catch {
      copy.textContent = "Select and copy";
    }
    setTimeout(() => (copy.textContent = "Copy"), 1500);
  });
  meta.append(where, copy);
  li.append(text, meta);
  return li;
}

function section(title, hits) {
  const frag = document.createDocumentFragment();
  if (!hits.length) return frag;
  const h = document.createElement("h2");
  h.textContent = title;
  const ol = document.createElement("ol");
  hits.forEach((hit) => ol.appendChild(item(hit)));
  frag.append(h, ol);
  return frag;
}

async function run(query) {
  const results = $("results");
  results.replaceChildren();
  status("Searching…");
  const out = await chrome.runtime.sendMessage({ type: "search", query, k: 10 });
  if (!out || !out.ok) {
    status(`${(out && out.error) || "The search failed."} ${(out && out.hint) || ""}`.trim(), "err");
    return;
  }
  const n = out.facts.length + out.passages.length;
  if (!n) {
    status("Nothing in your memory matches.");
    return;
  }
  const found = [];
  if (out.passages.length) found.push(`${out.passages.length} from source text`);
  if (out.facts.length) found.push(`${out.facts.length} fact${out.facts.length === 1 ? "" : "s"}`);
  status(`${found.join(", ")}.`);
  results.append(section("Source text", out.passages), section("Facts", out.facts));
}

$("search").addEventListener("submit", (e) => {
  e.preventDefault();
  const q = $("q").value.trim();
  if (q) run(q);
});

$("options").addEventListener("click", (e) => {
  e.preventDefault();
  chrome.runtime.openOptionsPage();
});

(async () => {
  const s = await chrome.runtime.sendMessage({ type: "status" });
  if (s && s.ok && !s.configured) {
    status("Add your server and key in Options to search your memory.", "warn");
    return;
  }
  const last = await chrome.runtime.sendMessage({ type: "lastRemember" });
  if (last && last.at && Date.now() - last.at < 120000) {
    if (last.ok) status(last.held ? "Last note: waiting for your approval in Studio." : "Last note: remembered.", last.held ? "warn" : "ok");
    else status(`Last note wasn't kept: ${last.error} ${last.hint || ""}`.trim(), "err");
  }
})();
