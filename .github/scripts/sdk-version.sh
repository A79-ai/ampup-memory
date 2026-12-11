#!/usr/bin/env bash
# Decides the version an SDK release run publishes, and writes it into both packages when it differs from theirs.
#   .github/scripts/sdk-version.sh <git ref>      # prints version= and publish= lines (for $GITHUB_OUTPUT)
#
# - refs/tags/sdk-vX.Y.Z: publishes X.Y.Z, which both packages must already say.
# - refs/heads/main (a merge that touched clients/sdk/): publishes the next version. That is the packages' own version
#   when a PR raised it above the newest published one (a minor or major release), else the newest one's patch plus one.
# - anything else: builds and checks the packages' own version, publishing nothing.
# The newest published version is the highest of PyPI's, npm's and the repository's sdk-v* tags (a checkout with
# fetch-depth: 0). The registries count because a merge's release is not tagged: release tags are admins' alone, and
# the run's own token can't create one. A registry that can't be read fails the run rather than guess low.
set -euo pipefail

ref=${1:?usage: sdk-version.sh <git ref>}
root=$(git rev-parse --show-toplevel)
py=$(python3 -c 'import sys, tomllib; print(tomllib.load(open(sys.argv[1], "rb"))["project"]["version"])' \
  "$root/clients/sdk/python/pyproject.toml")
ts=$(node -p 'require(process.argv[1]).version' "$root/clients/sdk/typescript/package.json")
[ "$py" = "$ts" ] || {
  echo "::error file=clients/sdk/typescript/package.json::ampup-memory is $py in clients/sdk/python but $ts in clients/sdk/typescript" >&2
  exit 1
}

# Is $1 a higher X.Y.Z than $2?
higher() { python3 -c 'import sys; v = lambda s: tuple(map(int, s.split("."))); sys.exit(v(sys.argv[1]) <= v(sys.argv[2]))' "$1" "$2"; }

pypi=$(curl -fsS --retry 3 https://pypi.org/pypi/ampup-memory/json | python3 -c 'import json, sys; print(json.load(sys.stdin)["info"]["version"])') \
  || { echo "::error::can't read ampup-memory's version on PyPI" >&2; exit 1; }
npmv=$(npm view ampup-memory version) || { echo "::error::can't read ampup-memory's version on npm" >&2; exit 1; }
newest=""
for v in "$pypi" "$npmv" $(git -C "$root" tag -l 'sdk-v*' | sed 's/^sdk-v//'); do
  [[ $v =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || continue
  if [ -z "$newest" ] || higher "$v" "$newest"; then newest=$v; fi
done

case "$ref" in
  refs/tags/sdk-v*)
    version=${ref#refs/tags/sdk-v}
    [ "$py" = "$version" ] || {
      echo "::error file=clients/sdk/python/pyproject.toml::version $py, but the tag is sdk-v$version" >&2
      exit 1
    }
    publish=true ;;
  refs/heads/main)
    if [ -z "$newest" ] || higher "$py" "$newest"; then
      version=$py
    else
      IFS=. read -r major minor patch <<< "$newest"
      version="$major.$minor.$((patch + 1))"
    fi
    if [ "$version" != "$py" ]; then
      python3 - "$root/clients/sdk/python/pyproject.toml" "$version" <<'EOF'
import re, sys
path, version = sys.argv[1], sys.argv[2]
text = open(path).read()
new, n = re.subn(r'(?m)^version = "[^"]*"$', f'version = "{version}"', text, count=1)
if n != 1:
    sys.exit(f"{path}: no version line")
open(path, "w").write(new)
EOF
      (cd "$root/clients/sdk/typescript" && npm version "$version" --no-git-tag-version --allow-same-version >/dev/null)
    fi
    publish=true ;;
  *)
    version=$py
    publish=false ;;
esac

echo "ampup-memory $version (packages say $py, newest published ${newest:-none}, ref $ref, publish $publish)" >&2
echo "version=$version"
echo "publish=$publish"
