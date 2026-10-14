---
description: Search the team memory (memstore)
argument-hint: "<words to search for>"
---
Search the team memory with the memstore `search_memory` tool for: $ARGUMENTS

Answer from the facts it returns, newest first where they disagree, and say which episode each comes from (the `source_episodes` ids). Read an episode with `get_episode` when a fact needs its context. If nothing matches, say so plainly.
