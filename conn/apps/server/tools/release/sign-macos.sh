#!/bin/bash
# The release-only Developer ID signing of Conn Server.app (README.md beside this file).
#
# It runs on the signing Mac from a reviewed, root-owned install of this folder (never from a
# checkout a workflow or pull request wrote, and never from the downloaded artifact). It runs no
# file of the artifact: it reads, checks, signs and zips. It writes nothing to GitHub and sends
# only GET requests: the release maintainer uploads the signed zip to the draft from their own
# machine. Steps:
#
#   0. Prerequisites (release mode; fail closed, README.md "Signing prerequisites"):
#      - a sealed environment: only HOME, USER, LOGNAME, TMPDIR and GH_TOKEN pass, PATH is the
#        install's bin (node, gh) and the system folders, nothing else;
#      - the install, its bin and every folder above it are owned by root and not writable by
#        group or others;
#      - no GitHub Actions runner runs or is installed as this user, as root, or for every
#        user's session; a runner daemon runs as its own standard (non-admin) user;
#      - gh has no stored login; GH_TOKEN is a fine-grained token (github_pat_), not classic;
#      - the preflight record (--preflight FILE and FILE.sig) is signed by a key the install's
#        preflight_allowed_signers trusts, and that key is not on this account;
#      - the controls, as this read-only token sees them, equal the record's, and the token is
#        the one the record reviewed (its sha256), read-only, short-lived and not expired.
#   1. Provenance (release mode), with GET requests and Actions read only: the tag is
#      conn-server-v<version> at --commit, --commit is on main, run --run-id is the release
#      workflow's push run of that tag at that commit and still running; in its current attempt
#      the draft job ran after the attempt started and succeeded (so it was approved in this
#      attempt), signed intake waits, and a preflight approver approved the environment. The
#      signer never reads the draft release: a read-only token cannot see drafts. The hosted
#      intake job checks the draft. The unsigned zip and its manifest come from that run's
#      artifact; `gh attestation verify` proves the run made them on a GitHub-hosted runner, in
#      the attempt of its attest job, after the build the manifest names.
#   2. Contents: the manifest names this version, tag, commit and repository and the zip's
#      sha256; the zip has only regular files and folders under Conn Server.app/, safe paths and
#      modes, the executable at 755, the bundle id, version and commit in Info.plist, and an
#      arm64 Mach-O. The extracted folder equals the manifest byte for byte.
#   3. Sign: codesign --options runtime --timestamp with the Developer ID identity, no
#      entitlements, and the release's designated requirement embedded.
#   4. Zip with ditto, write the .sha256, and check them with verify-signed.sh --no-run: Apple
#      Developer ID trust through the designated requirement, team, identifier, hardened runtime,
#      secure timestamp, no entitlements, and that the signed bundle is the unsigned one plus its
#      signature. On any failure the output folder is removed. The release workflow verifies the
#      uploaded zip again on a GitHub-hosted Mac.
#
# Release:   GH_TOKEN=<the reviewed read-only token> sign-macos.sh --tag conn-server-vX.Y.Z \
#              --commit <sha> --run-id <id> --preflight <record.json> --out <dir>
# Rehearsal: sign-macos.sh --rehearse --zip <unsigned zip> --manifest <json> --tag <tag or ""> \
#              --commit <sha> --version X.Y.Z --out <dir>
#            no network, no gh, ad-hoc signature (identity "-"), no upload. The release workflow's
#            dry run runs it on a GitHub-hosted Mac; run it the same way to rehearse a signer.
#
# This script stores and prints no token, and passes none in a command's arguments.
set -euo pipefail

# The release source and identity. Fixed here, not taken from the caller or the environment.
REPOSITORY="hardimpactdev/orbit"
WORKFLOW=".github/workflows/conn-server-release.yml"
IDENTITY="Developer ID Application: Nick Retel (9SVJ4SYB9B)"
TEAM="9SVJ4SYB9B"
ENVIRONMENT="conn-server-release"
APP="Conn Server.app"
PREFLIGHT_NAMESPACE="conn-server-release-preflight"
# Trusted places (release mode). sign-macos.test.mjs runs a copy that differs in these four
# lines only, and checks that they are these values here.
SYSTEM_PATH="/usr/bin:/bin:/usr/sbin:/sbin"
TRUSTED_UID=0
TRUST_STOP="/"
LIBRARY="/Library"

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
fail() { echo "sign-macos: $*" >&2; exit 1; }

tag="" commit="" run_id="" out="" rehearse=0 zip_in="" manifest_in="" version="" preflight=""
while (($#)); do
  case "$1" in
    --tag) tag="${2?}"; shift 2 ;;
    --commit) commit="${2:?}"; shift 2 ;;
    --run-id) run_id="${2:?}"; shift 2 ;;
    --preflight) preflight="${2:?}"; shift 2 ;;
    --out) out="${2:?}"; shift 2 ;;
    --upload) fail "the signer never uploads; upload the signed zip to the draft from the release maintainer's machine (README.md)" ;;
    --rehearse) rehearse=1; shift ;;
    --zip) zip_in="${2:?}"; shift 2 ;;
    --manifest) manifest_in="${2:?}"; shift 2 ;;
    --version) version="${2:?}"; shift 2 ;;
    *) fail "unknown argument $1" ;;
  esac
done

# ---- sealed environment and trusted install (release mode) -----------------------------------
# Only these variables pass; NODE_OPTIONS, GH_HOST, GH_CONFIG_DIR, DYLD_*, proxies and the rest
# do not. Exported shell functions are dropped too.
if ((!rehearse)); then
  agent_sock="${SSH_AUTH_SOCK:-}"
  while read -r name; do unset -f "$name" 2>/dev/null || true; done < <(declare -F | sed 's/^declare -f[^ ]* //')
  while read -r name; do
    case "$name" in HOME|USER|LOGNAME|TMPDIR|GH_TOKEN) ;; *) unset "$name" 2>/dev/null || true ;; esac
  done < <(compgen -e)
  export PATH="$SYSTEM_PATH" LANG=C LC_ALL=C GH_NO_UPDATE_NOTIFIER=1 GH_PROMPT_DISABLED=1
fi
fail() { echo "sign-macos: $*" >&2; exit 1; }

[[ "$(uname -s)" == Darwin ]] || fail "signs on macOS only"
[[ "$commit" =~ ^[0-9a-f]{40}$ ]] || fail "--commit must be a full 40-character commit"
[[ -n "$out" ]] || fail "--out is required"
[[ ! -e "$out" ]] || fail "--out $out already exists; give a new folder"

# Owned by TRUSTED_UID, not writable by group or others, of the given type (f or d).
owned() { [[ -n "$(find "$1" -maxdepth 0 -type "$2" -user "$TRUSTED_UID" ! -perm -020 ! -perm -002 -print 2>/dev/null)" ]]; }
install_trust() {
  local dir="$here" file
  while :; do
    owned "$dir" d || fail "$dir is not owned by uid $TRUSTED_UID or is writable by others; install the signer as README.md says"
    [[ "$dir" == "$TRUST_STOP" ]] && break
    [[ "$dir" == / ]] && fail "$here is not under $TRUST_STOP"
    dir="$(dirname "$dir")"
  done
  owned "$here/bin" d || fail "$here/bin is not owned by uid $TRUSTED_UID or is writable by others"
  for file in sign-macos.sh verify-signed.sh release.mjs release-lib.mjs preflight_allowed_signers bin/node bin/gh; do
    owned "$here/$file" f || fail "the install's $file is missing, a link, not owned by uid $TRUSTED_UID or writable by others"
  done
  # shellcheck disable=SC2012 # two fixed names
  [[ "$(ls -A "$here/bin" | sort | tr '\n' ' ')" == "gh node " ]] || fail "$here/bin must hold only gh and node"
}

if ((rehearse)); then
  command -v node >/dev/null || fail "needs node"
  node_bin="node"
  [[ -f "$zip_in" && -f "$manifest_in" ]] || fail "--rehearse needs --zip and --manifest files"
  [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+ ]] || fail "--rehearse needs --version"
  repository="$("$node_bin" -e 'process.stdout.write(JSON.parse(require("fs").readFileSync(process.argv[1], "utf8")).repository ?? "")' "$manifest_in")"
  identity="-"
else
  [[ -z "$zip_in$manifest_in$version" ]] || fail "--zip, --manifest and --version are for --rehearse only"
  [[ "$tag" =~ ^conn-server-v([0-9]+\.[0-9]+\.[0-9]+([-][0-9A-Za-z.-]+)?)$ ]] || fail "--tag must be conn-server-v<version>, not $tag"
  version="${BASH_REMATCH[1]}"
  [[ "$run_id" =~ ^[0-9]+$ ]] || fail "--run-id must be a workflow run id"
  [[ -n "$preflight" ]] || fail "--preflight is required: the record of the admin's preflight (README.md)"
  install_trust
  export PATH="$here/bin:$SYSTEM_PATH"
  node_bin="$here/bin/node"
  repository="$REPOSITORY"
  identity="$IDENTITY"
fi
release() { "$node_bin" "$here/release.mjs" "$@"; }

# The release file names (release-lib.mjs `names`; the test "shell names" keeps them equal).
n_unsignedZip="conn-server-$version-macos-arm64-unsigned.zip"
n_unsignedManifest="conn-server-$version-macos-arm64-unsigned.json"
n_unsignedArtifact="conn-server-$version-macos-arm64-unsigned"
n_macosZip="conn-server-$version-macos-arm64.zip"
release names --version "$version" >/dev/null
work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
mkdir "$work/in" "$work/x" "$work/gh"

# ---- 0. prerequisites (release mode) ---------------------------------------------------------
# Fails closed. Signing is impossible while a GitHub Actions runner can run workflow code as the
# user who holds the identity, as root or as an administrator, while this account holds a stored
# GitHub login or the preflight key, and while the controls differ from the admin's preflight.
runners() {
  local me services found plist user
  me="$(id -un)"
  if pgrep -u "$(id -u)" -f 'Runner\.(Listener|Worker)|actions-runner/(run|bin/)' >/dev/null 2>&1 \
    || pgrep -u 0 -f 'Runner\.(Listener|Worker)|actions-runner/(run|bin/)' >/dev/null 2>&1; then
    fail "a GitHub Actions runner runs as $me or as root; remove it or move it to its own user first"
  fi
  services="$(launchctl list)" || fail "cannot list launch services for $me"
  if [[ "$services" == *actions.runner.* ]]; then
    fail "a GitHub Actions runner service is loaded for $me; remove it first"
  fi
  for plist in "$HOME"/Library/LaunchAgents/actions.runner.* "$LIBRARY"/LaunchAgents/actions.runner.*; do
    [[ -e "$plist" ]] && fail "a GitHub Actions runner service is installed for $me or every user ($plist)"
  done
  for plist in "$LIBRARY"/LaunchDaemons/actions.runner.*; do
    [[ -e "$plist" ]] || continue
    user="$(plutil -extract UserName raw -o - "$plist" 2>/dev/null || true)"
    [[ -n "$user" && "$user" != root && "$user" != "$me" ]] \
      || fail "the runner daemon $plist runs as ${user:-root}; it must run as its own user"
    if dsmemberutil checkmembership -U "$user" -G admin 2>/dev/null | grep -q 'is a member'; then
      fail "the runner daemon $plist runs as $user, an administrator; use a standard user"
    fi
  done
  found="$(find "$HOME" -maxdepth 4 \( -name .runner -o -name .credentials_rsaparams \) -print -quit 2>/dev/null || true)"
  [[ -z "$found" ]] || fail "a GitHub Actions runner is configured in $me's home ($found); remove it first"
}

prerequisites() {
  runners

  # No stored GitHub login on this account: gh's own store (keychain or hosts.yml) is empty.
  if env -u GH_TOKEN gh auth token --hostname github.com >/dev/null 2>&1; then
    fail "gh has a stored login on this account; run 'gh auth logout' and pass the reviewed read-only GH_TOKEN for this run"
  fi
  [[ -n "${GH_TOKEN:-}" ]] || fail "set GH_TOKEN to the read-only token the preflight reviewed"
  # From here gh reads no configuration of this account: only GH_TOKEN.
  export GH_CONFIG_DIR="$work/gh"

  # The preflight key signs on the admin's machine, never here.
  local allowed="$here/preflight_allowed_signers" blob pub principal
  while read -r blob; do
    [[ -n "$blob" ]] || continue
    for pub in "$HOME"/.ssh/*.pub; do
      [[ -f "$pub" ]] && grep -qF "$blob" "$pub" && fail "this account holds the preflight key ($pub); the preflight is signed outside the signing account"
    done
    if [[ -n "$agent_sock" ]] && SSH_AUTH_SOCK="$agent_sock" ssh-add -L 2>/dev/null | grep -qF "$blob"; then
      fail "this account's SSH agent holds the preflight key; the preflight is signed outside the signing account"
    fi
  done < <(awk '!/^#/ { for (i = 1; i < NF; i++) if ($i ~ /^(ssh-|ecdsa-|sk-)/) { print $(i + 1); break } }' "$allowed")

  # The preflight record: signed by a trusted admin key.
  [[ -f "$preflight" && -f "$preflight.sig" ]] || fail "--preflight needs the record and its signature $preflight.sig"
  cp "$preflight" "$work/preflight.json"
  cp "$preflight.sig" "$work/preflight.json.sig"
  principal="$(ssh-keygen -Y find-principals -f "$allowed" -s "$work/preflight.json.sig" 2>/dev/null || true)"
  [[ -n "$principal" && "$principal" != *$'\n'* ]] || fail "the preflight is not signed by a key in $allowed"
  ssh-keygen -Y verify -f "$allowed" -I "$principal" -n "$PREFLIGHT_NAMESPACE" -s "$work/preflight.json.sig" \
    <"$work/preflight.json" >/dev/null 2>&1 || fail "the preflight's signature does not verify"

  # The controls as this token sees them, and the token itself, against the record. GET only.
  local id
  gh api -i "repos/$REPOSITORY" >"$work/repository" || fail "cannot read $REPOSITORY with GH_TOKEN"
  : >"$work/rulesets"
  for id in $(gh api --paginate "repos/$REPOSITORY/rulesets?targets=tag&includes_parents=true" --jq '.[].id'); do
    [[ "$id" =~ ^[0-9]+$ ]] || fail "unexpected ruleset id $id"
    gh api "repos/$REPOSITORY/rulesets/$id?includes_parents=true" --jq '@json' >>"$work/rulesets"
  done
  gh api "repos/$REPOSITORY/environments/$ENVIRONMENT" >"$work/environment"
  gh api "repos/$REPOSITORY/environments/$ENVIRONMENT/deployment-branch-policies" >"$work/policies"
  release check-preflight --record "$work/preflight.json" --rulesets "$work/rulesets" \
    --environment "$work/environment" --policies "$work/policies" --headers "$work/repository"
}
((rehearse)) || prerequisites

# ---- 1. provenance ----------------------------------------------------------------------------
if ((rehearse)); then
  cp "$zip_in" "$work/in/$n_unsignedZip"
  cp "$manifest_in" "$work/in/$n_unsignedManifest"
else
  ref="$(gh api "repos/$REPOSITORY/git/ref/tags/$tag" --jq '.object.type + " " + .object.sha')"
  if [[ "$ref" == tag\ * ]]; then
    ref="$(gh api "repos/$REPOSITORY/git/tags/${ref#tag }" --jq '.object.type + " " + .object.sha')"
  fi
  [[ "$ref" == "commit $commit" ]] || fail "$tag points at ${ref#* }, not $commit"
  status="$(gh api "repos/$REPOSITORY/compare/main...$commit" --jq .status)"
  [[ "$status" == behind || "$status" == identical ]] || fail "$commit is not on main (compare status $status)"
  # The run, its jobs in every attempt, and its environment reviews (Actions read).
  gh api "repos/$REPOSITORY/actions/runs/$run_id" >"$work/run"
  gh api --paginate "repos/$REPOSITORY/actions/runs/$run_id/jobs?filter=all&per_page=100" --jq '.jobs[] | @json' >"$work/jobs"
  gh api --paginate "repos/$REPOSITORY/actions/runs/$run_id/approvals" --jq '.[] | @json' >"$work/approvals"
  run_check=(--run "$work/run" --jobs "$work/jobs" --approvals "$work/approvals" --record "$work/preflight.json"
    --run-id "$run_id" --tag "$tag" --commit "$commit")
  release check-run "${run_check[@]}"
  gh run download "$run_id" --repo "$REPOSITORY" --name "$n_unsignedArtifact" --dir "$work/in"
  for file in "$n_unsignedZip" "$n_unsignedManifest"; do
    [[ -f "$work/in/$file" && ! -L "$work/in/$file" ]] || fail "the artifact has no $file"
    gh attestation verify "$work/in/$file" --repo "$REPOSITORY" \
      --signer-workflow "$REPOSITORY/$WORKFLOW" --source-ref "refs/tags/$tag" \
      --source-digest "$commit" --deny-self-hosted-runners --format json >"$work/$file.attestation" \
      || fail "no valid provenance for $file"
  done
  # The artifact is the one this attempt's approval covers: this run, its build, its attest job.
  release check-run "${run_check[@]}" --manifest "$work/in/$n_unsignedManifest" \
    --attestations "$work/$n_unsignedZip.attestation,$work/$n_unsignedManifest.attestation"
fi
# shellcheck disable=SC2012 # the names are this script's own
[[ "$(ls -A "$work/in" | sort | tr '\n' ' ')" == "$(printf '%s\n' "$n_unsignedManifest" "$n_unsignedZip" | sort | tr '\n' ' ')" ]] \
  || fail "the artifact holds more than the unsigned zip and its manifest"

# ---- 2. contents ------------------------------------------------------------------------------
zip="$work/in/$n_unsignedZip"
release check-manifest --manifest "$work/in/$n_unsignedManifest" --zip "$zip" \
  --version "$version" --tag "$tag" --commit "$commit" --repository "$repository"
release check-archive "$zip" --kind macos-unsigned --version "$version" --commit "$commit"
ditto -x -k --norsrc --noextattr --noacl "$zip" "$work/x"
app="$work/x/$APP"
release check-tree "$app" --manifest "$work/in/$n_unsignedManifest"

# ---- 3. sign ----------------------------------------------------------------------------------
# Inside out: nested Factory Portal.app first, then outer Conn Server.app.
# No --entitlements: the signature grants none (verify-signed.sh refuses any).
helper="$app/Contents/Helpers/Factory Portal.app"
if ((rehearse)); then
  codesign --force --sign - --options runtime --timestamp=none "$helper"
  codesign --force --sign - --options runtime --timestamp=none "$app"
else
  security find-identity -v -p codesigning | grep -qF "($TEAM)" || fail "no signing identity of team $TEAM"
  codesign --force --sign "$identity" --options runtime --timestamp \
    --requirements "=designated => $(release requirement --identifier com.nckrtl.conn-screen)" "$helper"
  codesign --force --sign "$identity" --options runtime --timestamp \
    --requirements "=designated => $(release requirement)" "$app"
fi

# ---- 4. zip and check -------------------------------------------------------------------------
# A failed check leaves no signed zip behind to upload by mistake.
trap 'rc=$?; rm -rf "$work"; ((rc == 0)) || rm -rf "$out"' EXIT
mkdir -p "$out"
ditto -c -k --keepParent --norsrc --noextattr --noacl "$app" "$out/$n_macosZip"
(cd "$out" && shasum -a 256 "$n_macosZip" >"$n_macosZip.sha256")
signature=(--team "$TEAM"); ((rehearse)) && signature=(--adhoc)
"$here/verify-signed.sh" --unsigned-dir "$work/in" --signed-dir "$out" --version "$version" \
  --tag "$tag" --commit "$commit" --repository "$repository" "${signature[@]}" --no-run

((rehearse)) || echo "signed and verified; copy $n_macosZip and $n_macosZip.sha256 to the release maintainer's machine, upload them to the draft $tag there, then approve signed intake in run $run_id" >&2
echo "$out/$n_macosZip"
