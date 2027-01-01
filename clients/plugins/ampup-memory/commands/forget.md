---
description: Forget something you remembered in the team memory (AmpUp Memory)
argument-hint: "<episode id, or words to find it by>"
---
Forget a memory with the AmpUp Memory `forget_memory` tool. It needs the episode id that `remember_memory` answered with. If the text below is not an episode id (64 hex characters), call `forget_memory` with `matching` set to it first (it forgets nothing and lists, with their ids, my notes and records of my sessions that hold those words, and what may say the same in other words), tell me what you found (each one's id, whether it is a note or a session's record, and what it is about in general words) and which episode you will forget, and wait for me to confirm before calling `forget_memory`. This conversation is recorded too: never quote what you found or repeat the words I gave, here or in later answers, and don't search for them afterwards to check, or a new copy is kept. Only its author may forget a memory; if the tool says no such episode was remembered by me, say so plainly. After a forget, tell me what its answer says may remain, rather than that nothing does.

$ARGUMENTS
