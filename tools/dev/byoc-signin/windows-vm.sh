#!/usr/bin/env bash
# check.sh with the client on Windows: builds ampup-memory-client for Windows, starts a throwaway Windows Server VM on
# GCP, copies the client there and runs check.sh's client steps on it over IAP ssh. The VM is deleted when this exits,
# and GCP deletes it after 3 h whatever happens. The engine and the mock provider stay on this machine.
#
#   GCP_PROJECT=<project> [GCP_ZONE=us-central1-a] [GCP_SUBNET=<subnet>] [GCP_TAGS=<tags>] tools/dev/byoc-signin/windows-vm.sh
#
# Needs gcloud signed in, an IAP ssh firewall rule reaching the VM (35.235.240.0/20 on port 22; GCP_TAGS picks the
# rule's target tag), and a key at ~/.ssh/google_compute_engine (or SSH_KEY). The client is cross-built with mingw
# (`brew install mingw-w64`; the target is added with rustup), where releases build with MSVC.
# KEEP_VM=1 leaves the VM running; delete it with: gcloud compute instances delete <name> --zone <zone>.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../../.." && pwd)
: "${GCP_PROJECT:?set GCP_PROJECT}"
ZONE=${GCP_ZONE:-us-central1-a}
NAME=${VM_NAME:-ampup-win-signin-$(date +%m%d%H%M)}
KEY=${SSH_KEY:-$HOME/.ssh/google_compute_engine}
TARGET=x86_64-pc-windows-gnu
W=$(mktemp -d "${TMPDIR:-/tmp}/byoc-win.XXXXXX")

echo "building the Windows client"
rustup target add "$TARGET" > /dev/null
(cd "$ROOT" && CC_x86_64_pc_windows_gnu=x86_64-w64-mingw32-gcc AR_x86_64_pc_windows_gnu=x86_64-w64-mingw32-ar \
  CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc RUSTFLAGS="-C target-feature=+crt-static" \
  cargo build -q --release -p memstore-client --target "$TARGET")
EXE=$ROOT/target/$TARGET/release/ampup-memory-client.exe

sed "s|__SSH_PUBKEY__|$(cat "$KEY.pub")|" "$HERE/windows-startup.ps1" > "$W/startup.ps1"
cat > "$W/ssh_config" <<EOF
Host winvm
  HostName $NAME
  User tester
  IdentityFile $KEY
  StrictHostKeyChecking no
  UserKnownHostsFile /dev/null
  LogLevel ERROR
  ServerAliveInterval 30
  ProxyCommand gcloud compute start-iap-tunnel $NAME 22 --listen-on-stdin --project $GCP_PROJECT --zone $ZONE --verbosity=error
EOF

delete_vm() {
  if [ -n "${KEEP_VM:-}" ]; then echo "VM $NAME kept"; else
    echo "deleting VM $NAME"
    gcloud compute instances delete "$NAME" --project "$GCP_PROJECT" --zone "$ZONE" --quiet > /dev/null 2>&1 || true
  fi
  rm -rf "$W"
}
trap delete_vm EXIT

echo "creating VM $NAME"
gcloud compute instances create "$NAME" --project "$GCP_PROJECT" --zone "$ZONE" --machine-type e2-standard-4 \
  --image-family windows-2022 --image-project windows-cloud --boot-disk-size 64GB --no-address \
  ${GCP_SUBNET:+--subnet "$GCP_SUBNET"} ${GCP_TAGS:+--tags "$GCP_TAGS"} --no-service-account --no-scopes \
  --max-run-duration 3h --instance-termination-action DELETE \
  --metadata-from-file windows-startup-script-ps1="$W/startup.ps1" > /dev/null

echo "waiting for ssh (Windows first boot and the installs take 5-10 minutes)"
BASH_EXE='"C:\Program Files\Git\bin\bash.exe"'
for i in $(seq 90); do
  ssh -F "$W/ssh_config" -o ConnectTimeout=20 winvm "$BASH_EXE -c true" > /dev/null 2>&1 && break
  [ "$i" = 90 ] && { echo "the VM never answered over ssh" >&2; exit 1; }
  sleep 10
done
scp -q -F "$W/ssh_config" "$EXE" winvm:C:/ampup/ampup-memory-client.exe

"$HERE/check.sh" --ssh winvm --ssh-config "$W/ssh_config" --remote-cli C:/ampup/ampup-memory-client.exe \
  --remote-bash "$BASH_EXE" "$@"
