---
description: Where the team memory is and whether sessions are being remembered
allowed-tools: Bash(memstore hook status:*)
---
!`memstore hook status 2>&1 || true`

Report the above in two or three lines. If memstore isn't reachable, say how to start one: `memstore serve --local` on this machine, or set `MEMSTORE_URL` (and `MEMSTORE_TOKEN`) to a team server.
