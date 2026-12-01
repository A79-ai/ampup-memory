# AmpUp Memory for the browser

A Manifest V3 extension for Chrome (and Firefox 142 or later) that brings your own AmpUp Memory into the browser:
search it from the toolbar, keep what matters from a page, and add what it knows to a chat on ChatGPT, Claude or
Gemini when you choose to. It is built for personal mode first: a memory that runs on your own machine.

| Where | What you do | What it calls |
|---|---|---|
| Toolbar popup | search your memory; copy a result | `/search` (facts), `/query` `{find: "passages"}` (source text no fact covers yet) |
| Right-click a selection | **Remember this selection**: the text, with the page's title and address | `/remember`, source `browser:<host>` |
| Right-click a page | **Remember this page**: its title and address | `/remember`, source `browser:<host>` |
| chatgpt.com, claude.ai, gemini.google.com | **Add memory** by the composer: searches with what you've typed and adds the best matches as a quoted block | `/search`, `/query` |
| Options | the server and key; **Save and test** | `/me`, then one `/search` |

With a held key, what you remember isn't kept yet: the extension says it is waiting for your approval in Studio,
and it joins the memory once you approve it there (or with `ampup-memory held approve <id>`).

## Privacy: nothing goes in or out unasked

This is deliberate, and v1 keeps it that way:

- **No auto-injection.** Nothing is added to a chat on its own. **Add memory** runs only when you click it, puts the
  block in the composer, and stops there: you read it, edit it and send it yourself.
- **No auto-capture.** The extension never reads or keeps your conversations. It doesn't open sessions
  (`/sessions`, `/sessions/end`), so no transcript is ever sent. What reaches your memory is only what you pick with
  **Remember this selection** or **Remember this page**.
- **One destination.** Requests go only to the server you set in the options. When you click **Add memory**, your
  draft goes there as a search query; a search adds nothing to the memory.
- **The key stays local.** It is kept in `chrome.storage.local` (never `sync`), and only the extension's own pages
  (popup, options) and its background worker read it: the script on chat sites never sees it, and every request is
  made by the worker.

## Set up

1. **Serve your memory with a keyed port.** The extension talks to an engine's keyed port, never to its own port:
   the engine's own port (8080 in personal mode) grants this machine's admin, so it answers no browser extension.
   The engine refuses browser origins it isn't told about. The options page shows this browser's origin
   (`chrome-extension://...` in Chrome, `moz-extension://...` in Firefox, different on each install), and
   **Save and test** tells you when the server refuses it.

   A personal server already runs a keyed port at its port + 1 (8081). Allow the extension's origin there, and it
   restarts its engine with it:

   ```sh
   ampup-memory-personal origins add chrome-extension://<the extension's id>
   ```

   By hand, start the engine with the origin listed:

   ```sh
   AMPUP_MEMORY_ALLOWED_ORIGINS=chrome-extension://<the extension's id> \
     ampup-memory serve org 8080 --local ~/.ampup-memory --keyed-port 8081
   ```

   A listed origin reaches the keyed port only, with a key: the engine's own port refuses every browser origin but
   Studio's, whatever the list says.

2. **Make a key** through the engine's own port (an `/admin` `create_key` from this machine):

   ```sh
   ampup-memory apikey create --local-server http://127.0.0.1:8080 --name browser --role writer
   # or a key whose notes wait for your approval (an engine with held keys, newer than v0.2.25):
   ampup-memory apikey create --local-server http://127.0.0.1:8080 --name browser --held
   ```

   A writer key keeps what you remember at once; a held key holds it for your approval; a reader key only searches
   (remembering then says the key only reads).

3. **Load the extension** (see below), open its options, set the server (default `http://127.0.0.1:8081`) and the key,
   and click **Save and test**.

A server that isn't on this machine works too: saving its address asks for permission to reach that one site
(`optional_host_permissions`). Out of the box the extension may reach only `127.0.0.1` and `localhost`, plus the three
chat sites its button runs on.

## Install

From this checkout, unpacked:

- **Chrome** (or Edge, Brave, Arc): open `chrome://extensions`, turn on **Developer mode**, **Load unpacked**, and pick
  this directory. After editing a file, click the extension's reload button (and reload chat tabs).
- **Firefox 142+**: open `about:debugging#/runtime/this-firefox`, **Load Temporary Add-on**, and pick `manifest.json`.
  Firefox lets you withhold host permissions: allow the chat sites and your server under the add-on's
  **Permissions** tab, or the button and requests won't work.

## How it maps to the MCP tools

The extension uses the same routes the MCP tools and the SDKs do, all served on the keyed port:

| MCP tool | Route | Used here |
|---|---|---|
| `search_memory` | `POST /search` (facts, row protocol `{data: [[0, query, k]]}`) and `POST /query` `{find: "passages"}` (source text) | popup, Add memory |
| `remember_memory` | `POST /remember` `{source, body}`; `202 {held, approval: "waiting"}` from a held key | Remember this |
| `start_session` / `end_session` | `POST /sessions`, `POST /sessions/end` | not used: v1 captures no conversation |
| (whoami) | `GET /me` | Save and test |

Without a model configured, a memory has no facts yet, only what you kept: the popup then shows source text, and
**Add memory** adds that instead.

## Chat sites

The composer selectors are all in [`sites.js`](sites.js), one entry per site: the first visible match of
`composer` is where the block goes, and `anchor` is the frame the button sits on. When a site changes its markup and
nothing matches, the button hides and nothing else on the page changes. The block is added the way the site's own
editor takes input (a paste for ProseMirror and Quill editors, typing otherwise, the value for a plain textarea).

**The selectors are not verified against the live, signed-in sites.** ChatGPT's and Gemini's were written from their
public pages as served without signing in (ChatGPT then shows a plain textarea; signed in it has been a ProseMirror
`#prompt-textarea`, which is listed first); Claude shows no composer without signing in, so its entry is the least
certain. Check them against the signed-in sites before relying on them, and fix `sites.js` when a site changes.

## Publishing

Not published. To publish:

- **Chrome Web Store**: bump `version` in `manifest.json`, zip this directory's contents (`zip -r
  ampup-memory-browser.zip . -x README.md icons/icon.svg`), and upload it in the Chrome Web Store developer dashboard
  (a one-time developer registration). The listing needs a privacy policy and a single-purpose statement; the
  justifications are: `storage` (server and key), `contextMenus` (Remember this), `activeTab` and `scripting` (the
  note on the page after Remember this), host access to the chat sites (the button) and to the configured server.
  The store assigns the extension's id: tell users the resulting `chrome-extension://<id>` origin to allow.
- **Firefox (addons.mozilla.org)**: `npx web-ext lint`, then `npx web-ext sign --channel=listed` with AMO API
  credentials (or upload the same zip on the AMO developer hub). `browser_specific_settings.gecko` sets the add-on's
  id and declares its data collection (`websiteContent`, `browsingActivity`: what you choose to remember goes to the
  server you set).

## Verified

In headless Chromium (Chrome for Testing) through Playwright, with the unpacked extension loaded
(`--disable-extensions-except`, `--load-extension`) into a throwaway profile, against `ampup-memory serve org <port>
--local <dir> --keyed-port <port + 1>` v0.2.25 from the public `install.sh` (facts extracted with a small Gemini model):

- Options: a writer key on the keyed port connects; a wrong key is refused; the engine's own port is refused with a
  pointer to the keyed port; a server without the extension's origin in `AMPUP_MEMORY_ALLOWED_ORIGINS` is reported
  with the exact variable to set.
- Popup: a seeded fact is found and copies (with its date).
- Remember this selection, on a local page (the context menu's click handler called with the page's real selection
  and tab, since a headless browser can't click a native menu): with a writer key, the note is kept under
  `browser:<host>` and found by the next search; with a reader key it is refused, saying the key only reads.
- Remember this page: the title and address are kept and found by search. Both menu items are registered.
- Held key (an engine built from this repository, since v0.2.25 has no held keys): the note answers 202, the page
  says it is waiting for approval in Studio, `ampup-memory held list` shows it and search doesn't find it; once
  approved (`ampup-memory held approve`), search finds it under `app:<key name>:browser:<host>`.
- Add memory, on static copies of each site's composer (ChatGPT's and Gemini's from their public markup, ChatGPT's
  signed-in composer and Claude's reconstructed): the draft searches, and the block follows the draft in the
  composer. A page whose markup no selector matches keeps the button hidden and the page unchanged.
- `web-ext lint`: no errors; one expected warning (Firefox ignores `background.service_worker` and uses
  `background.scripts`).

Not verified: the live chat sites (no signed-in session was used), whether their editors (React, ProseMirror, Quill)
take the inserted text as typed input rather than only showing it, the native context menu and permission prompt
clicks, and Firefox at runtime.
