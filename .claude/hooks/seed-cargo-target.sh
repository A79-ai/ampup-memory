#!/usr/bin/env bash
# SessionStart hook: give a new Cargo worktree a warm target/ before its first build.
#
# A worktree under <repo>/.claude/worktrees/ starts with no target/, so its first build compiles every
# dependency again. This clones the target/ of the sibling worktree (or main checkout) built most recently
# with the same Cargo.lock, using APFS copy-on-write (cp -c): instant, and no extra disk until files
# diverge. Cargo then rebuilds only the workspace's own crates. Measured on this repo: first
# `cargo test --no-run` 93-103 s seeded vs 477 s cold (sccache warm in both).
#
# macOS only (APFS clones); anywhere else, or outside a .claude/worktrees/ worktree, it does nothing.
# Never stalls the session: the clone runs detached into target.seeding-<pid> and is renamed to target/
# only if no build has made one meanwhile. Log: ~/.cache/seed-cargo-target.log
[ "$(uname -s)" = Darwin ] || exit 0
cat >/dev/null # the hook's JSON input is not needed
top=$(git -C "${CLAUDE_PROJECT_DIR:-$PWD}" rev-parse --show-toplevel 2>/dev/null) || exit 0
case "$top" in */.claude/worktrees/*) ;; *) exit 0 ;; esac
[ -f "$top/Cargo.toml" ] && [ ! -e "$top/target" ] || exit 0
for t in "$top"/target.seeding-*; do [ -e "$t" ] && exit 0; done

main=$(git -C "$top" worktree list --porcelain | sed -n '1s/^worktree //p')
ours=$(git -C "$top" hash-object Cargo.lock 2>/dev/null)
src=""; best=0; same=""; best_same=0
for t in "$main/target" "${top%/*}"/*/target; do
  [ -d "$t/debug" ] || continue
  m=$(stat -f %m "$t/debug" 2>/dev/null) || continue
  [ "$m" -gt "$best" ] && { best=$m; src=$t; }
  [ -n "$ours" ] && [ "$(git -C "${t%/target}" hash-object Cargo.lock 2>/dev/null)" = "$ours" ] &&
    [ "$m" -gt "$best_same" ] && { best_same=$m; same=$t; }
done
# A different Cargo.lock rebuilds the changed dependencies and all above them: measured no faster.
[ -n "$same" ] || exit 0
src=$same

log="$HOME/.cache/seed-cargo-target.log"
mkdir -p "${log%/*}"
tmp="$top/target.seeding-$$"
(
  start=$(date +%s)
  if /bin/cp -cR "$src" "$tmp" 2>>"$log"; then
    # rename(2) is atomic and refuses if a build has made a non-empty target/ meanwhile.
    if perl -e 'rename($ARGV[0], $ARGV[1]) or exit 1' "$tmp" "$top/target"; then
      echo "$(date '+%F %T') seeded $top from $src in $(( $(date +%s) - start ))s" >>"$log"
    else
      rm -rf "$tmp"
      echo "$(date '+%F %T') $top built first; dropped the clone of $src" >>"$log"
    fi
  else
    rm -rf "$tmp"
    echo "$(date '+%F %T') clone of $src into $top failed" >>"$log"
  fi
) </dev/null >/dev/null 2>&1 &
disown
exit 0
