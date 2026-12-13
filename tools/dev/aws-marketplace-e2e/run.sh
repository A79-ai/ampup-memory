#!/usr/bin/env bash
# The seller-side half of the AWS Marketplace install test, as pass/fail gates. The buyer's half (accept the offer,
# Set up your account, the console's sign-up and Billing pages, Launch stack, /ampup-memory:login) is clicked in a
# browser as a buyer would: .claude/skills/aws-marketplace-e2e/SKILL.md walks both. Needs the aws CLI signed in to the
# seller account, jq and curl. Each step exits 0 on pass, 1 on fail, and says why.
#
#   run.sh preflight <org>                       templates published and current in every region; stack name free
#   run.sh offer [--price 0.00] [--buyer <acct>] a private offer to the test buyer, released; prints its id
#     [--name <name>] [--expires <YYYY-MM-DD>]   for a customer: the offer's name as they see it, and the last day it
#     [--dry-run]                                can be accepted (default 14 days); --dry-run prints the change set only
#   run.sh agreement <offer-id>                  the buyer's agreement is ACTIVE, and still is 30 s later
#   run.sh stack <org> <region>                  waits for ampup-memory-<org>; prints why it failed, or its outputs
#   run.sh engine <url> <org>                    the engine serves <org>, and the identity provider will sign in to it
#
# Defaults: seller and test buyer 529589819751 (the seller account is on the listing's allowlist), regions
# us-east-1,us-east-2 (AWS_BYOC_REGIONS on the control plane), buckets ampup-memstore-cloudformation-<acct>[-<region>].
set -uo pipefail

SELLER=${SELLER:-529589819751}
BUYER=${BUYER:-$SELLER}
PRODUCT=${PRODUCT:-prod-jgqnyqydci32i}
LISTING=${LISTING:-prodview-zsfmwg2ecrhzg}
REGIONS=${REGIONS:-us-east-1,us-east-2}
KEY=${KEY:-memstore/latest/memstore.yaml}

pass() { echo "PASS: $*"; }
fail() { echo "FAIL: $*" >&2; exit 1; }
need() { command -v "$1" >/dev/null || fail "needs $1"; }
need aws; need jq; need curl

bucket() { [ "$1" = us-east-1 ] && echo "ampup-memstore-cloudformation-$SELLER" || echo "ampup-memstore-cloudformation-$SELLER-$1"; }
stack_name() { echo "ampup-memory-${1//_/-}" | cut -c1-57; }

# A parameter's published default, from a template on stdin.
default_of() { awk -v p="  $1:" '$0==p{f=1;next} f&&/^  [^ ]/{exit} f&&/^    Default:/{sub(/^    Default: /,"");gsub(/"/,"");print;exit}'; }

preflight() {
  local org=${1:?usage: run.sh preflight <org>} ok=1 first='' r t img
  for r in ${REGIONS//,/ }; do
    t=$(aws s3 cp --only-show-errors "s3://$(bucket "$r")/$KEY" - 2>&1) || { echo "  $r: no template ($t)"; ok=0; continue; }
    img=$(default_of EngineImage <<<"$t")
    grep -q GlueDatabasePrefix <<<"$t" || { echo "  $r: template predates the per-install Glue prefix: republish it"; ok=0; }
    echo "  $r: EngineImage ${img:-<none>}, bootstrap $(default_of BootstrapCodeKey <<<"$t")"
    [ -z "$first" ] && first=$img
    [ "$img" = "$first" ] || { echo "  $r: EngineImage differs from ${REGIONS%%,*}'s: publish the same build to every region"; ok=0; }
    st=$(aws cloudformation describe-stacks --region "$r" --stack-name "$(stack_name "$org")" \
      --query 'Stacks[0].StackStatus' --output text 2>/dev/null) &&
      { echo "  $r: stack $(stack_name "$org") already exists ($st): the Launch stack link can't create it here"; ok=0; }
  done
  [ $ok = 1 ] && pass "templates current in $REGIONS, stack name $(stack_name "$org") free" || fail "preflight"
}

offer() {
  local price=0.00 buyer=$BUYER name='' expires='' dry=0 desc cs st id
  while [ $# -gt 0 ]; do case $1 in
    --price) price=$2; shift ;; --buyer) buyer=$2; shift ;; --name) name=$2; shift ;; --expires) expires=$2; shift ;;
    --dry-run) dry=1 ;; *) fail "unknown $1" ;; esac; shift; done
  [[ $buyer =~ ^[0-9]{12}$ ]] || fail "--buyer must be a 12-digit AWS account id, not '$buyer'"
  [ -z "$expires" ] || [[ $expires =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}$ ]] || fail "--expires must be YYYY-MM-DD, not '$expires'"
  [ -z "$expires" ] || [[ $expires > $(date -u +%Y-%m-%d) ]] || fail "--expires $expires is not after today"
  aws marketplace-catalog describe-entity --region us-east-1 --catalog AWSMarketplace --entity-id "$PRODUCT" \
    --query 'DetailsDocument.Targeting.PositiveTargeting.BuyerAccounts' --output text | tr '\t' '\n' | grep -qx "$buyer" ||
    echo "note: $buyer is not on the listing's allowlist: they can't open it until it is (Management Portal, Update visibility)" >&2
  [ "$price" = 0.00 ] || [ "$buyer" != "$SELLER" ] ||
    echo "note: paid offers to $SELLER are terminated by AWS for 'invalid payment instrument' (2026-12-12)" >&2
  if [ -n "$name" ]; then desc="AmpUp Memory, deployed into your own AWS account."
  else name="AmpUp Memory e2e $(date -u +%Y-%m-%dT%H%M) (\$$price)"; desc="End-to-end AWS Marketplace install test."; fi
  local e='{"Type":"Offer@1.0","Identifier":"$CreateOffer.Entity.Identifier"}'
  local changes
  changes=$(jq -nc --arg p "$PRODUCT" --arg n "$name" --arg b "$buyer" --arg price "$price" --arg d "$desc" \
    --arg x "$expires" --argjson e "$e" '[
    {ChangeType:"CreateOffer",ChangeName:"CreateOffer",Entity:{Type:"Offer@1.0"},Details:({ProductId:$p}|tojson)},
    {ChangeType:"UpdateInformation",Entity:$e,Details:({Name:$n,Description:$d}|tojson)},
    {ChangeType:"UpdateTargeting",Entity:$e,Details:({PositiveTargeting:{BuyerAccounts:[$b]}}|tojson)},
    {ChangeType:"UpdatePricingTerms",Entity:$e,Details:({PricingModel:"Contract",Terms:[
      {Type:"UsageBasedPricingTerm",CurrencyCode:"USD",RateCards:[{RateCard:[{DimensionKey:"credits_overage",Price:$price}]}]},
      {Type:"ConfigurableUpfrontPricingTerm",CurrencyCode:"USD",RateCards:[{Selector:{Type:"Duration",Value:"P1M"},
        Constraints:{MultipleDimensionSelection:"Allowed",QuantityConfiguration:"Allowed"},
        RateCard:[{DimensionKey:"credits_commit",Price:$price}]}]}]}|tojson)},
    {ChangeType:"UpdateLegalTerms",Entity:$e,Details:({Terms:[{Type:"LegalTerm",Documents:[{Type:"StandardEula",Version:"2022-07-14"}]}]}|tojson)},
    {ChangeType:"UpdateAvailability",Entity:$e,Details:({AvailabilityEndDate:(if $x=="" then now+14*86400|strftime("%Y-%m-%d") else $x end)}|tojson)},
    {ChangeType:"ReleaseOffer",Entity:$e,Details:"{}"}]')
  [ $dry = 0 ] || { jq . <<<"$changes"; return 0; }
  cs=$(aws marketplace-catalog start-change-set --region us-east-1 --catalog AWSMarketplace \
    --change-set-name "e2e-$(date -u +%Y%m%d%H%M%S)" --change-set "$changes" --query ChangeSetId --output text) || fail "start-change-set"
  for _ in $(seq 60); do
    st=$(aws marketplace-catalog describe-change-set --region us-east-1 --catalog AWSMarketplace --change-set-id "$cs")
    case $(jq -r .Status <<<"$st") in PREPARING | APPLYING) sleep 10 ;; *) break ;; esac
  done
  [ "$(jq -r .Status <<<"$st")" = SUCCEEDED ] || fail "change set $cs: $(jq -c '[.FailureDescription, [.ChangeSet[].ErrorDetailList[]?]]' <<<"$st")"
  id=$(jq -r '.ChangeSet[0].Entity.Identifier|sub("@.*";"")' <<<"$st")
  pass "offer $id (\$$price, 1M credits, 1 month) released to $buyer"
  echo "buyer: https://aws.amazon.com/marketplace/pp/$LISTING -> View purchase options -> $id"
}

agreement() {
  local offer=${1:?usage: run.sh agreement <offer-id>} a s
  look() {
    aws marketplace-agreement search-agreements --region us-east-1 --catalog AWSMarketplace --filters \
      name=PartyType,values=Acceptor name=AgreementType,values=PurchaseAgreement "name=OfferId,values=$offer" \
      --query 'agreementViewSummaries[0].[agreementId,status]' --output text 2>&1 || echo "ERROR $?"
  }
  for _ in $(seq 30); do
    read -r a s <<<"$(look)"
    [ "$a" != ERROR ] || fail "search-agreements failed"
    case $s in ACTIVE | TERMINATED | CANCELLED | EXPIRED | REPLACED) break ;; esac
    sleep 10
  done
  [ "${a:-None}" != None ] || fail "no agreement for $offer: has the buyer clicked Accept offer?"
  [ "$s" = ACTIVE ] && { sleep 30; read -r a s <<<"$(look)"; }
  [ "$s" = ACTIVE ] || fail "agreement $a is $s: AWS emails the buyer's root address why (no-reply@marketplace.aws); a payment failure ends it within seconds"
  pass "agreement $a ACTIVE"
}

stack() {
  local org=${1:?usage: run.sh stack <org> <region>} r=${2:?region} n st
  n=$(stack_name "$org")
  while :; do
    st=$(aws cloudformation describe-stacks --region "$r" --stack-name "$n" --query 'Stacks[0].StackStatus' --output text) ||
      fail "no stack $n in $r"
    case $st in *_IN_PROGRESS) sleep 60 ;; *) break ;; esac
  done
  if [ "$st" != CREATE_COMPLETE ] && [ "$st" != UPDATE_COMPLETE ]; then
    aws cloudformation describe-stack-events --region "$r" --stack-name "$n" --output json |
      jq -r '[.StackEvents[]|select(.ResourceStatus|test("FAILED"))|"  \(.LogicalResourceId): \(.ResourceStatusReason)"]|reverse|.[]' >&2
    fail "$n is $st"
  fi
  aws cloudformation describe-stacks --region "$r" --stack-name "$n" --query 'Stacks[0].Outputs' --output json |
    jq -r '.[]|"  \(.OutputKey): \(.OutputValue)"'
  pass "$n $st in $r"
}

engine() {
  local url=${1:?usage: run.sh engine <url> <org>} want=${2:?usage: run.sh engine <url> <org>} m iss client port org loc
  url=${url%/}
  # The org's sign-in, as the client asks for it when the org is named (`/ampup-memory:login <url> --org <org>`).
  m=$(curl -fsS -m 15 "$url/.well-known/oauth-protected-resource?org=$want") || fail "$url answers no sign-in metadata for $want"
  org=$(jq -r '.memstore_org // empty' <<<"$m")
  [ "$org" = "$want" ] || fail "$url doesn't serve org $want (it names '${org}')"
  [ -n "$(jq -r '.memstore_auth0_organization // empty' <<<"$m")" ] ||
    echo "  memstore_auth0_organization is empty: $want isn't bound to an Auth0 Organization" >&2
  iss=$(jq -r '.authorization_servers[0]' <<<"$m"); client=$(jq -r .memstore_cli_client_id <<<"$m")
  port=$(jq -r .memstore_cli_callback_port <<<"$m")
  # What the client's /ampup-memory:login asks for (no `resource`: it signs in with the ID token). A provider that
  # refuses it does so at once, before any login page, by redirecting to the callback with an error.
  loc=$(curl -sS -m 15 -o /dev/null -w '%{redirect_url}' -G "$iss/authorize" --data-urlencode response_type=code \
    --data-urlencode "client_id=$client" --data-urlencode "redirect_uri=http://127.0.0.1:$port/callback" \
    --data-urlencode code_challenge=e2echeckxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx --data-urlencode code_challenge_method=S256 \
    --data-urlencode state=e2e --data-urlencode 'scope=openid email offline_access')
  case $loc in
  *127.0.0.1*error=*)
    fail "the identity provider refuses the sign-in to $url: $(python3 -c 'import sys,urllib.parse as u
q=u.parse_qs(u.urlsplit(sys.argv[1]).query); print(q.get("error",[""])[0], "-", q.get("error_description",[""])[0])' "$loc")" ;;
  esac
  pass "$url serves org $org, and its identity provider offers sign-in"
}

cmd=${1:-}; shift || true
case $cmd in
preflight | offer | agreement | stack | engine) "$cmd" "$@" ;;
*) sed -n '2,15p' "$0"; exit 2 ;;
esac
