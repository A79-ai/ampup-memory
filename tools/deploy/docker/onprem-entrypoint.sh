#!/bin/sh
# AmpUp Memory, one container: the server (on 127.0.0.1 inside the container) and a forwarder that lets other
# containers reach its API-key-only port on 8090. If either stops, the container exits and Docker restarts it.
if [ "$1" != "onprem" ]; then exec /usr/local/bin/ampup-memory "$@"; fi
DATA=${AMPUP_MEMORY_DATA:-/data}
if ! touch "$DATA/.write-test" 2>/dev/null; then
  echo "ampup-memory: cannot write to $DATA as uid $(id -u). On the host run: sudo chown -R $(id -u):$(id -g) <your data folder>. If the owner is already right and SELinux is enforcing (getenforce), recreate the container with :Z on the volume, as in -v <your data folder>:/data:Z" >&2
  sleep 5; exit 1
fi
rm -f "$DATA/.write-test"
# The embedding runtime needs AVX2 on x86. Without it, fall back to keyword search instead of failing.
if [ -z "${AMPUP_MEMORY_EMBED:-}" ] && [ "$(uname -m)" = "x86_64" ] && ! grep -qw avx2 /proc/cpuinfo 2>/dev/null; then
  echo "ampup-memory: this CPU has no AVX2, so search runs on keywords only (AMPUP_MEMORY_EMBED=off). Expose AVX2 to the VM for semantic search." >&2
  export AMPUP_MEMORY_EMBED=off
fi
/usr/local/bin/ampup-memory serve --local "$DATA" 8080 --keyed-port 8081 &
MEM=$!
socat TCP-LISTEN:8090,fork,reuseaddr TCP:127.0.0.1:8081 &
FWD=$!
trap 'kill -TERM $MEM 2>/dev/null; wait $MEM; kill $FWD 2>/dev/null; exit 0' TERM INT
while kill -0 $MEM 2>/dev/null && kill -0 $FWD 2>/dev/null; do sleep 2 & wait $!; done
echo "ampup-memory: a process stopped (server alive: $(kill -0 $MEM 2>/dev/null && echo yes || echo no), forwarder alive: $(kill -0 $FWD 2>/dev/null && echo yes || echo no)); exiting so Docker restarts the container" >&2
kill $MEM $FWD 2>/dev/null; wait; exit 1
