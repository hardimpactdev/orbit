#!/bin/bash
# The privileged preflight of Conn Server releases (README.md "Preflight").
#
# A repository admin runs it on their own machine, with their own gh login, from a reviewed
# checkout of main: never on the signing account. It sends only GET requests. It reads what a
# read-only token cannot see (the tag rulesets' bypass actors), checks every release control,
# and writes a record only when all of them hold. It then signs the record with the admin's SSH
# key (`ssh-keygen -Y sign`); the signer accepts it only from a key in its install's
# preflight_allowed_signers, for at most 7 days, and only while the rulesets and the environment
# are unchanged (`updated_at`).
#
#   preflight.sh --review-mode single-maintainer|two-person --approvers login[,login]
#                --token-expires-at <ISO time> --token-permissions <as the settings show them>
#                --signing-key <SSH private key> --out <new record.json>
#
# The signing token is read from stdin (one line, not echoed) and only hashed: the record holds
# its sha256, never the token. --token-expires-at and --token-permissions come from the
# organization's settings (Personal access tokens), where the token was approved; the API does
# not show a fine-grained token's permissions. A missing or unreadable fact is a refusal.
set -euo pipefail

REPOSITORY="hardimpactdev/orbit"
ENVIRONMENT="conn-server-release"
TEAM="9SVJ4SYB9B"
PREFLIGHT_NAMESPACE="conn-server-release-preflight"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
fail() { echo "preflight: $*" >&2; exit 1; }
release() { node "$here/release.mjs" "$@"; }

mode="" approvers="" expires="" permissions="" key="" out=""
while (($#)); do
  case "$1" in
    --review-mode) mode="${2:?}"; shift 2 ;;
    --approvers) approvers="${2:?}"; shift 2 ;;
    --token-expires-at) expires="${2:?}"; shift 2 ;;
    --token-permissions) permissions="${2:?}"; shift 2 ;;
    --signing-key) key="${2:?}"; shift 2 ;;
    --out) out="${2:?}"; shift 2 ;;
    *) fail "unknown argument $1" ;;
  esac
done
[[ -n "$mode" && -n "$approvers" && -n "$expires" && -n "$permissions" && -n "$key" && -n "$out" ]] || fail "missing arguments (see the header)"
[[ ! -e "$out" && ! -e "$out.sig" ]] || fail "$out or $out.sig already exists"
[[ -f "$key" ]] || fail "no SSH key at $key"

# Not the signing account: it holds the Developer ID identity, and no gh login.
if command -v security >/dev/null 2>&1 && security find-identity -v -p codesigning 2>/dev/null | grep -qF "($TEAM)"; then
  fail "this account holds the Developer ID identity; run the preflight on the admin's own machine"
fi
[[ "$(gh api "repos/$REPOSITORY" --jq .permissions.admin)" == true ]] \
  || fail "run as an admin of $REPOSITORY: bypass actors are shown only with write access"
login="$(gh api user --jq .login)"

work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
: >"$work/rulesets"
for id in $(gh api --paginate "repos/$REPOSITORY/rulesets?targets=tag&includes_parents=true" --jq '.[].id'); do
  [[ "$id" =~ ^[0-9]+$ ]] || fail "unexpected ruleset id $id"
  gh api "repos/$REPOSITORY/rulesets/$id?includes_parents=true" --jq '@json' >>"$work/rulesets"
done
gh api "repos/$REPOSITORY/environments/$ENVIRONMENT" >"$work/environment"
gh api "repos/$REPOSITORY/environments/$ENVIRONMENT/deployment-branch-policies" >"$work/policies"

[[ -t 0 ]] && echo "Paste the signing token (fine-grained, read-only), then Enter:" >&2
IFS= read -rs token || true
[[ -t 0 ]] && echo >&2
release preflight-record --rulesets "$work/rulesets" --environment "$work/environment" --policies "$work/policies" \
  --review-mode "$mode" --approvers "$approvers" --checked-by "$login" --token-expires-at "$expires" \
  --token-permissions "$permissions" --token-repositories "$REPOSITORY" --out "$work/record.json" <<<"$token"
unset token
ssh-keygen -Y sign -f "$key" -n "$PREFLIGHT_NAMESPACE" "$work/record.json" >/dev/null 2>&1 || fail "ssh-keygen could not sign the record"
cp "$work/record.json" "$out"
cp "$work/record.json.sig" "$out.sig"
echo "preflight record: $out (and $out.sig); hand both to the signer with --preflight $out" >&2
