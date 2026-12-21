#!/usr/bin/env bash
# Who can get the on-prem image (us-docker.pkg.dev/devragapp/onprem/ampup-memory, built by
# .github/workflows/onprem-image.yml) and its tarballs (gs://ampup-memory-onprem-dist/<tag>/), and handing them out.
#
#   access.sh grant <customer>          a customer: a reader service account of its own (pull-<customer>) and a key
#                                       file, ./<customer>-pull.json, to send them through a one-time secret share
#   access.sh grant <email>             a colleague or a customer's Google account (group:<email> for a group): read
#                                       access with their own sign-in, no key
#   access.sh revoke <customer|email>   takes it away: the read access, and a customer's keys and account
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

Send the key file through a one-time secret share (never email or chat), then they run, on the VM:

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
      gcloud iam service-accounts enable "$sa" --project $P --quiet
    else
      gcloud iam service-accounts create "pull-$who" --project $P --display-name "AmpUp Memory on-prem pulls: $who"
    fi
    quiet gcloud artifacts repositories add-iam-policy-binding $REPO --location $REGION --project $P \
      --member "$m" --role roles/artifactregistry.reader
    [ -e "$who-pull.json" ] && die "$who-pull.json is here already: move it away first"
    (umask 077 && gcloud iam service-accounts keys create "$who-pull.json" --iam-account "$sa" --project $P)
    echo "granted: $who can pull $IMAGE with the key in ./$who-pull.json"
    customer_commands "$who"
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
  local who=$1 m
  m=$(member "$who")
  gcloud artifacts repositories remove-iam-policy-binding $REPO --location $REGION --project $P \
    --member "$m" --role roles/artifactregistry.reader --quiet > /dev/null 2>&1 || echo "no registry access to remove"
  gcloud storage buckets remove-iam-policy-binding "gs://$BUCKET" --member "$m" --role roles/storage.objectViewer \
    > /dev/null 2>&1 || true
  if [[ $m == serviceAccount:* ]]; then
    local sa=${m#serviceAccount:} k
    for k in $(gcloud iam service-accounts keys list --iam-account "$sa" --project $P --managed-by user --format 'value(name.basename())'); do
      gcloud iam service-accounts keys delete "$k" --iam-account "$sa" --project $P --quiet
    done
    gcloud iam service-accounts disable "$sa" --project $P --quiet
  fi
  echo "revoked: ${m#*:} can no longer pull (images already pulled keep running)"
}

list() {
  echo "Registry readers ($IMAGE):"
  gcloud artifacts repositories get-iam-policy $REPO --location $REGION --project $P --format json |
    python3 -c 'import json,sys; [print("  "+m) for b in json.load(sys.stdin).get("bindings",[]) if b["role"]=="roles/artifactregistry.reader" for m in b["members"]]'
  echo "Tarball readers (gs://$BUCKET):"
  gcloud storage buckets get-iam-policy "gs://$BUCKET" --format json |
    python3 -c 'import json,sys; [print("  "+m) for b in json.load(sys.stdin).get("bindings",[]) if b["role"]=="roles/storage.objectViewer" for m in b["members"]]'
  echo "Customer accounts and their keys:"
  local sa
  for sa in $(gcloud iam service-accounts list --project $P --filter 'email ~ ^pull-' --format 'value(email)'); do
    printf '  %s (%s)\n' "$sa" "$(gcloud iam service-accounts describe "$sa" --project $P --format 'value(disabled)' | sed 's/True/disabled/;s/False\|^$/enabled/')"
    gcloud iam service-accounts keys list --iam-account "$sa" --project $P --managed-by user \
      --format 'value(name.basename(),validAfterTime)' | sed 's/^/    key /'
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
