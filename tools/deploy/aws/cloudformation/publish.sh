#!/usr/bin/env bash
# Publishes memstore.yaml and its bootstrap function to an S3 bucket, for a quick-create link
# (https://console.aws.amazon.com/cloudformation/home?region=<region>#/stacks/quickcreate?templateURL=...).
#
#   tools/deploy/aws/cloudformation/publish.sh <bucket> [<prefix>] [Name=Value ...]
#
# The bucket must be in the region stacks are created in (Lambda reads its code from the same region). The zip's key
# carries its content's hash, so a stack update picks up new code. Name=Value pairs become the published template's
# parameter defaults (EngineImage=..., Auth0Issuer=...): the template in this repository has none of a vendor's own.
# BootstrapCodeBucket and BootstrapCodeKey are always set to what was uploaded.
set -euo pipefail

bucket=${1:?usage: publish.sh <bucket> [<prefix>] [Name=Value ...]}
prefix=${2:-memstore/latest/}
shift $(( $# > 1 ? 2 : 1 ))
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

(cd "$here/bootstrap" && zip -q -X "$work/bootstrap.zip" bootstrap.py)
hash=$(shasum -a 256 "$work/bootstrap.zip" | cut -c1-16)
key="${prefix}bootstrap-${hash}.zip"

python3 - "$here/memstore.yaml" "$work/memstore.yaml" "BootstrapCodeBucket=$bucket" "BootstrapCodeKey=$key" "$@" <<'EOF'
import re, sys
src, out, pairs = sys.argv[1], sys.argv[2], sys.argv[3:]
text = open(src).read()
for pair in pairs:
    name, value = pair.split("=", 1)
    block = re.search(rf"(?m)^  {re.escape(name)}:\n((?:    .*\n)+)", text)
    if not block:
        sys.exit(f"no parameter {name}")
    body = re.sub(r"(?m)^    Default: .*\n", "", block.group(1))
    quoted = '"' + value.replace("\\", "\\\\").replace('"', '\\"') + '"'
    text = text[:block.start(1)] + f"    Default: {quoted}\n" + body + text[block.end(1):]
open(out, "w").write(text)
EOF

aws s3 cp --only-show-errors "$work/bootstrap.zip" "s3://$bucket/$key"
aws s3 cp --only-show-errors --content-type text/yaml "$work/memstore.yaml" "s3://$bucket/${prefix}memstore.yaml"
# What the person launching the stack needs (README "Who can launch it"), beside the template it is written for.
aws s3 cp --only-show-errors --content-type application/json "$here/launch-policy.json" "s3://$bucket/${prefix}launch-policy.json"
region=$(aws s3api get-bucket-location --bucket "$bucket" --query LocationConstraint --output text)
[ "$region" = None ] && region=us-east-1
echo "https://$bucket.s3.$region.amazonaws.com/${prefix}memstore.yaml"
