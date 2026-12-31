---
description: Checkpoint this session in the team memory (AmpUp Memory) now, to resume it in another coding agent
allowed-tools: Bash("${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" hook checkpoint:*)
disable-model-invocation: true
---
```!
"${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" hook checkpoint --session=${CLAUDE_SESSION_ID} 2>&1
```

Report AmpUp Memory's line above in one line, as it stands. If there is no line, say the AmpUp Memory client on this machine is older than this command and updates itself when the next session starts.
