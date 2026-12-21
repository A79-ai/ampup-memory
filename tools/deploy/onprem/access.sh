#!/usr/bin/env bash
# Who can get the on-prem image (us-docker.pkg.dev/devragapp/onprem/ampup-memory, built by
# .github/workflows/onprem-image.yml) and its tarballs (gs://ampup-memory-onprem-dist/<tag>/), and handing them out.
#
#   access.sh grant <customer>          a customer: a reader service account of its own (pull-<customer>) and a key file
#                                       in a new temporary folder, to send through a one-time secret share
#   access.sh grant <email>             a colleague or a customer's Google account (group:<email> for a group): read
#                                       access with their own sign-in, no key
#   access.sh revoke <customer|email>   takes it away: read access, link signing, a customer's keys and account
#   access.sh list                      who has access, and each customer key's age
#   access.sh link <tag> [amd64|arm64] [days]
#                                       download links to a release's tarballs (default both platforms, 7 days, the
#                                       most a signed link lasts), for someone who can't pull
#   access.sh pulls [customer|email] [days]
#                                       who pulled what, from the registry's audit log (default 30 days)
#   access.sh setup                     once, by an admin: the account that signs download links, and your right to
#                                       sign with it (pass group:<email> to give a whole group that right)
#
# Needs gcloud signed in as someone who administers devragapp's IAM (grant, revoke, setup) or can read it (list,
# pulls). Images that were pulled before a revoke keep running: revoking stops new pulls.
set -euo pipefail

P=devragapp
REGION=us
REPO=onprem
IMAGE=$REGION-docker.pkg.dev/$P/$REPO/ampup-memory
BUCKET=ampup-memory-onprem-dist
SIGNER=ampup-memory-onprem-links@$P.iam.gserviceaccount.com

die() { echo "access.sh: $*" >&2; exit 1; }
quiet() { "$@" --quiet > /dev/null; }

# The IAM policies access lives in, as JSON: the registry's, the bucket's, and the link signer's.
repo_policy() { gcloud artifacts repositories get-iam-policy $REPO --location $REGION --project $P --format json; }
bucket_policy() { gcloud storage buckets get-iam-policy "gs://$BUCKET" --format json; }
signer_policy() { gcloud iam service-accounts get-iam-policy "$SIGNER" --project $P --format json; }
# has <member> <role>, with the policy on stdin: whether it holds the role.
has() { python3 -c 'import json,sys; sys.exit(0 if any(b["role"]==sys.argv[2] and sys.argv[1] in b["members"] for b in json.load(sys.stdin).get("bindings",[])) else 1)' "$1" "$2"; }
# members <role>, with the policy on stdin.
members() { python3 -c 'import json,sys; [print("  "+m) for b in json.load(sys.stdin).get("bindings",[]) if b["role"]==sys.argv[1] for m in b["members"]]' "$1"; }
# A customer account's user-managed keys; a failed listing stops the script rather than reading as none.
keys_of() { gcloud iam service-accounts keys list --iam-account "$1" --project $P --managed-by user --format 'value(name.basename())'; }
delete_keys() {
  local sa=$1 keys k
  keys=$(keys_of "$sa")
  for k in $keys; do gcloud iam service-accounts keys delete "$k" --iam-account "$sa" --project $P --quiet; done
  keys=$(keys_of "$sa")
  [ -z "$keys" ] || die "$sa still has keys: $keys"
}

# A customer's name, or an email: what kind of member it is in IAM.
member() {
  case "$1" in
    group:*@*) echo "$1" ;;
    *@*) echo "user:$1" ;;
    *) [[ "$1" =~ ^[a-z][a-z0-9-]{1,24}$ ]] || die "a customer name is lowercase letters, digits and -, 2 to 25 long: '$1'"
       echo "serviceAccount:pull-$1@$P.iam.gserviceaccount.com" ;;
  esac
}

customer_commands() {
  cat <<EOF

Send $2 through a one-time secret share (never email or chat), then delete it here. On the VM they run:

  base64 -w0 $1-pull.json | docker login -u _json_key_base64 --password-stdin https://$REGION-docker.pkg.dev
  docker pull $IMAGE:<version>
  sudo mkdir -p /srv/ampup-memory && sudo chown 65532:65532 /srv/ampup-memory
  docker run -d --name ampup-memory --restart unless-stopped --network <Tera's network> \\
    -v /srv/ampup-memory:/data $IMAGE:<version>

The versions: gcloud artifacts docker tags list $IMAGE
EOF
}

grant() {
  local who=$1 m
  m=$(member "$who")
  if [[ $m == serviceAccount:* ]]; then
    local sa=${m#serviceAccount:}
    if gcloud iam service-accounts describe "$sa" --project $P > /dev/null 2>&1; then
      # Granted before (and maybe revoked): its old keys go, so only the key made now works.
      delete_keys "$sa"
      gcloud iam service-accounts enable "$sa" --project $P --quiet
    else
      gcloud iam service-accounts create "pull-$who" --project $P --display-name "AmpUp Memory on-prem pulls: $who"
    fi
    quiet gcloud artifacts repositories add-iam-policy-binding $REPO --location $REGION --project $P \
      --member "$m" --role roles/artifactregistry.reader
    # The key goes outside any checkout, readable by you alone.
    local dir key
    dir=$(mktemp -d)
    key=$dir/$who-pull.json
    (umask 077 && gcloud iam service-accounts keys create "$key" --iam-account "$sa" --project $P)
    echo "granted: $who can pull $IMAGE with the key in $key"
    customer_commands "$who" "$key"
  else
    quiet gcloud artifacts repositories add-iam-policy-binding $REPO --location $REGION --project $P \
      --member "$m" --role roles/artifactregistry.reader
    quiet gcloud storage buckets add-iam-policy-binding "gs://$BUCKET" --member "$m" --role roles/storage.objectViewer
    cat <<EOF
granted: ${m#*:} can pull $IMAGE and read gs://$BUCKET with their own sign-in:

  gcloud auth configure-docker $REGION-docker.pkg.dev
  docker pull $IMAGE:<version>
  gcloud storage cp gs://$BUCKET/<version>/ampup-memory-onprem-<version>-linux-amd64.tar.gz .
EOF
  fi
}

revoke() {
  local who=$1 m pol
  m=$(member "$who")
  # Each grant is removed where it is held, then checked gone. A policy is read into a variable first, so a read
  # that fails stops the script instead of reading as "not there".
  pol=$(repo_policy)
  if has "$m" roles/artifactregistry.reader <<< "$pol"; then
    quiet gcloud artifacts repositories remove-iam-policy-binding $REPO --location $REGION --project $P \
      --member "$m" --role roles/artifactregistry.reader
  fi
  pol=$(bucket_policy)
  if has "$m" roles/storage.objectViewer <<< "$pol"; then
    quiet gcloud storage buckets remove-iam-policy-binding "gs://$BUCKET" --member "$m" --role roles/storage.objectViewer
  fi
  if gcloud iam service-accounts describe "$SIGNER" --project $P > /dev/null 2>&1; then
    pol=$(signer_policy)
    if has "$m" roles/iam.serviceAccountTokenCreator <<< "$pol"; then
      quiet gcloud iam service-accounts remove-iam-policy-binding "$SIGNER" --project $P --member "$m" \
        --role roles/iam.serviceAccountTokenCreator
    fi
    pol=$(signer_policy)
    if has "$m" roles/iam.serviceAccountTokenCreator <<< "$pol"; then die "${m#*:} can still sign download links"; fi
  fi
  if [[ $m == serviceAccount:* ]] && gcloud iam service-accounts describe "${m#serviceAccount:}" --project $P > /dev/null 2>&1; then
    delete_keys "${m#serviceAccount:}"
    gcloud iam service-accounts disable "${m#serviceAccount:}" --project $P --quiet
  fi
  pol=$(repo_policy)
  if has "$m" roles/artifactregistry.reader <<< "$pol"; then die "${m#*:} still reads the registry"; fi
  pol=$(bucket_policy)
  if has "$m" roles/storage.objectViewer <<< "$pol"; then die "${m#*:} still reads the bucket"; fi
  echo "revoked: ${m#*:} can no longer pull or download (images already pulled keep running)"
}

list() {
  echo "Registry readers ($IMAGE):"
  local pol
  pol=$(repo_policy)
  members roles/artifactregistry.reader <<< "$pol"
  echo "Tarball readers (gs://$BUCKET):"
  pol=$(bucket_policy)
  members roles/storage.objectViewer <<< "$pol"
  echo "Can make download links (sign as $SIGNER):"
  if gcloud iam service-accounts describe "$SIGNER" --project $P > /dev/null 2>&1; then
    pol=$(signer_policy)
    members roles/iam.serviceAccountTokenCreator <<< "$pol"
  else
    echo "  (not set up: access.sh setup)"
  fi
  echo "Customer accounts and their keys:"
  local sa
  for sa in $(gcloud iam service-accounts list --project $P --filter 'email ~ ^pull-' --format 'value(email)'); do
    printf '  %s (%s)\n' "$sa" "$(gcloud iam service-accounts describe "$sa" --project $P --format 'value(disabled)' | sed 's/True/disabled/;s/False\|^$/enabled/')"
    local keys k
    keys=$(gcloud iam service-accounts keys list --iam-account "$sa" --project $P --managed-by user \
      --format 'value(name.basename(),validAfterTime)')
    while IFS= read -r k; do [ -z "$k" ] || echo "    key $k"; done <<< "$keys"
  done
}

link() {
  local tag=${1:?access.sh link <tag> [amd64|arm64] [days]} arch=${2:-} days=${3:-7} archs f names=()
  [[ "$days" =~ ^[1-7]$ ]] || die "a signed link lasts 1 to 7 days"
  case "$arch" in "") archs="amd64 arm64" ;; amd64|arm64) archs=$arch ;; *) die "amd64 or arm64, not '$arch'" ;; esac
  for a in $archs; do
    f=ampup-memory-onprem-$tag-linux-$a.tar.gz
    names+=("$f" "$f.sha256" "$f.sigstore.json")
  done
  for f in "${names[@]}"; do
    gcloud storage ls "gs://$BUCKET/$tag/$f" > /dev/null 2>&1 ||
      die "gs://$BUCKET/$tag/$f isn't there: run .github/workflows/onprem-image.yml for $tag first"
  done
  echo "Download links, valid $days days (anyone with a link can download that file):"
  for f in "${names[@]}"; do
    echo "  $f"
    gcloud storage sign-url "gs://$BUCKET/$tag/$f" --duration "${days}d" --impersonate-service-account "$SIGNER" \
      --format 'value(signed_url)' 2> /dev/null | sed 's/^/    /'
  done
  cat <<EOF

On the VM: curl -fLo <file> '<link>' for each, then
  sha256sum -c ampup-memory-onprem-$tag-linux-<arch>.tar.gz.sha256
  gunzip -c ampup-memory-onprem-$tag-linux-<arch>.tar.gz | docker load     # loads ampup-memory-onprem:$tag
EOF
}

pulls() {
  local who=${1:-} days=${2:-30} filter
  filter="protoPayload.serviceName=\"artifactregistry.googleapis.com\" AND protoPayload.methodName=\"Docker-GetManifest\" AND protoPayload.resourceName:\"repositories/$REPO\""
  [ -n "$who" ] && filter+=" AND protoPayload.authenticationInfo.principalEmail=\"$(member "$who" | cut -d: -f2)\""
  gcloud logging read "$filter" --project $P --freshness "${days}d" --limit 500 \
    --format 'table(timestamp, protoPayload.authenticationInfo.principalEmail:label=WHO, protoPayload.resourceName.basename():label=WHAT)'
}

setup() {
  local who=${1:-user:$(gcloud config get-value account 2> /dev/null)}
  if ! gcloud iam service-accounts describe "$SIGNER" --project $P > /dev/null 2>&1; then
    gcloud iam service-accounts create "${SIGNER%%@*}" --project $P --display-name "AmpUp Memory on-prem: signs tarball download links"
  fi
  quiet gcloud storage buckets add-iam-policy-binding "gs://$BUCKET" --member "serviceAccount:$SIGNER" --role roles/storage.objectViewer
  quiet gcloud iam service-accounts add-iam-policy-binding "$SIGNER" --project $P --member "$who" --role roles/iam.serviceAccountTokenCreator
  echo "set up: $SIGNER reads gs://$BUCKET, and ${who#*:} can sign links with it"
}

cmd=${1:-}
shift || true
case "$cmd" in
  grant | revoke) [ $# -eq 1 ] || die "access.sh $cmd <customer|email>"; "$cmd" "$1" ;;
  list | link | pulls | setup) "$cmd" "$@" ;;
  *) sed -n '2,24p' "$0" | sed 's/^# \{0,1\}//'; exit 2 ;;
esac
