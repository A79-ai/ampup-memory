#!/usr/bin/env bash
# Which of ci.yml's jobs a change needs, from the files it changes (one path per line on stdin).
#   git diff --no-renames --name-only HEAD^1 HEAD | .github/scripts/ci-changes.sh   # rust=, notices=, studio=, iam=, numbers=
#
# Each job runs unless its line says false, and only a pull request's own list can say false: ci.yml gives every
# push to main, dispatch and schedule all of them, since main's run is the only place two merged pull requests meet.
# - rust (Lint, Test): any path outside the documentation list and the areas with their own job below. A path not
#   named anywhere here runs it, so a new directory is covered before anyone lists it.
# - notices (Third-party notices): what tools/packaging/licenses/THIRD-PARTY-NOTICES.txt is made from.
# - studio (Studio build): clients/studio/, and the usage collector (clients/usage-collector/ and its build).
# - iam (IAM templates): the terraform modules, and the CloudFormation template's launch policy.
# - numbers (Benchmark numbers): benchmarks/ and the READMEs that quote its results (README.md,
#   clients/plugins/*/README.md).
# A change to CI itself (.github/workflows/ci.yml, this script, .github/actions/) runs every job, and so does an
# empty list.
set -euo pipefail

files=$(grep -v '^$' || true)
all() { printf 'rust=true\nnotices=true\nstudio=true\niam=true\nnumbers=true\n'; exit 0; }
[ -n "$files" ] || all
grep -qE '^\.github/(workflows/ci\.yml|scripts/ci-changes\.sh|actions/)' <<<"$files" && all

docs='^(docs/|benchmarks/|\.github/ISSUE_TEMPLATE/|\.github/[^/]+\.md$|[^/]+\.md$|LICENSE$|NOTICE$)'
own='^(clients/studio/|tools/deploy/iam/|tools/deploy/gcp/terraform/|clients/sdk/)'
notices='(^|/)Cargo\.(toml|lock)$|^tools/packaging/licenses/|^clients/usage-collector/build\.mjs$|^\.github/scripts/third-party-notices\.sh$'

has() { grep -qE "$1" <<<"$files" && echo true || echo false; }
echo "rust=$(grep -vE "$docs" <<<"$files" | grep -vE "$own" | grep -q . && echo true || echo false)"
echo "notices=$(has "$notices")"
echo "studio=$(has '^(clients/studio|clients/usage-collector|crates/memstore-client/assets)/')"
echo "iam=$(has '^tools/deploy/(iam|gcp/terraform|aws/cloudformation)/')"
echo "numbers=$(has '^(benchmarks/|README\.md$|clients/plugins/[^/]+/README\.md$)')"
