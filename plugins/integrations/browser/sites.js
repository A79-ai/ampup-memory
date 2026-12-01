// Where each chat site keeps its composer: the one file to change when a site ships a new UI.
//
// `composer` lists selectors for the box the person types in, tried in order; the first visible match wins.
// `anchor` lists selectors for the composer's frame (found with closest()), which the "Add memory" button sits on.
// When no composer selector matches, the button hides and nothing else on the page changes.
//
// These were written against each site's public markup (ChatGPT and Gemini as served without signing in; Claude
// from its known composer, since it shows none without signing in) and are not verified against the signed-in
// sites: check them there before relying on them.
globalThis.AMPUP_MEMORY_SITES = [
  {
    name: "ChatGPT",
    hosts: ["chatgpt.com"],
    composer: [
      '#prompt-textarea[contenteditable="true"]',
      'div[contenteditable="true"]#prompt-textarea',
      'textarea[name="prompt"]',
      "textarea#mobile-composer-prompt",
      'form textarea[aria-label*="ChatGPT" i]',
    ],
    anchor: ['form[data-type="unified-composer"]', "form"],
  },
  {
    name: "Claude",
    hosts: ["claude.ai"],
    composer: [
      'div[data-testid="chat-input"][contenteditable="true"]',
      'div.ProseMirror[contenteditable="true"][aria-label*="prompt" i]',
      'fieldset div.ProseMirror[contenteditable="true"]',
      'div[contenteditable="true"][aria-label*="Claude" i]',
    ],
    anchor: ["fieldset", "form"],
  },
  {
    name: "Gemini",
    hosts: ["gemini.google.com"],
    composer: [
      'rich-textarea .ql-editor[contenteditable="true"]',
      'div.ql-editor[contenteditable="true"][role="textbox"]',
      'div[contenteditable="true"][aria-label*="Gemini" i]',
    ],
    anchor: ["fieldset.input-area-fieldset", "input-area-v2", "fieldset"],
  },
];
