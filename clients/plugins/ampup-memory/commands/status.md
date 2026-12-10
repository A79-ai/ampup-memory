---
description: Whether the team memory works here - connected or not, your org and sign-in, what it learns, and how the last hook went
allowed-tools: Bash("${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" hook status:*)
---
!`"${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" hook status 2>&1 || true`

Show the AmpUp Memory report above exactly as printed, in a plain code block, and nothing else. Run no other commands. Write nothing before or after it, except when the report has a `Fix` or `Note` line: then add one short sentence after the block that says that in plain words. Never mention environment variables, URLs or tokens beyond what the report shows.
