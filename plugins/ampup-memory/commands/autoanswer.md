---
description: Whether the team memory (AmpUp Memory) answers for you when Claude asks you something - on, off, or shadow (it answers to itself and is scored against you)
argument-hint: "[on|off|shadow|away <minutes>|away off]"
allowed-tools: Bash("${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" autoanswer:*)
disable-model-invocation: true
---
```!
"${CLAUDE_PLUGIN_ROOT}/bin/ampup-memory-client" autoanswer $ARGUMENTS 2>&1 || true
```

Show AmpUp Memory's report above as it stands, in a plain code block, and nothing else. If it says agreement is ready for `on`, or that answering is on, add one short sentence saying what that means: when Claude asks a question or offers to go on, the memory answers from your notes and past answers where it is sure, and never for deletes, production, money or messages to others. If it says `away` is on, add one short sentence: when you haven't replied to an offer for that many minutes, Claude goes ahead with what it offered, leaving anything risky for you.
