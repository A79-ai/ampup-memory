---
description: Your year with Claude Code as a story page (Claude Code Wrapped), from this machine's Claude Code files; signs you in to AmpUp Memory first
argument-hint: "[--year 2026] [--name Alex]"
allowed-tools: Bash("${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" wrapped:*)
---
Build the person's Claude Code Wrapped and open it.

1. Run, with a timeout of 10 minutes, passing on any `--year` or `--name` they gave in `$ARGUMENTS`:

   ```
   "${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" wrapped $ARGUMENTS
   ```

   Where nobody is signed in to AmpUp Memory, it opens the browser to sign in first and waits for it (up to 5 minutes); tell the person in one line before it runs that a sign-in may open. It reads `~/.claude` on this machine (or `CLAUDE_CONFIG_DIR`), sends none of it anywhere, writes the page and opens it in the browser.

2. Say what it printed in two or three lines, without spoiling the slides: how many prompts and sessions it read, what the year was worth at API prices if it printed that, and the page's path (the browser opened it). Tell them to tap or use the arrow keys to go through it.

   Say any failure plainly, with its fix:
   - the sign-in didn't finish: run `/ampup-memory:wrapped` again and finish it in the browser, or sign in first with `/ampup-memory:login`;
   - no Claude Code history, or none from that year: there is nothing to wrap on this machine yet; `--year` names an earlier year;
   - `wrapped` is an unknown command: the client is older than the plugin; `"${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" update` installs the newest.

3. If they ask why the tools, skills and receipts slides cover only the last few weeks: Claude Code deletes session transcripts after 30 days by default. `"cleanupPeriodDays": 400` in `~/.claude/settings.json` keeps a full year for next time; don't change their settings unless they ask.
