#!/bin/bash
# Verifies a signed Conn Server.app zip against the unsigned zip and manifest it was signed from
# (README.md beside this file). The release workflow runs it on a GitHub-hosted Mac before it
# publishes; sign-macos.sh runs it with --no-run before handoff.
#
#   verify-signed.sh --unsigned-dir <dir with the unsigned zip and manifest>
#                    --signed-dir <dir with the signed zip and .sha256>
#                    --version V --tag T --commit C --repository R (--team T | --adhoc) [--no-run]
#
# Checks: the manifest and the unsigned zip; the signed zip's .sha256, paths, modes and
# Info.plist; codesign --verify --strict against the release's designated requirement (Apple
# Developer ID trust, team, identifier) and that the signature embeds it; the identifier, team,
# the Developer ID chain, hardened runtime and secure timestamp; no entitlements. Only
# Contents/_CodeSignature, the executable signature and its proven __LINKEDIT page rounding
# may differ between bundles (release-lib.mjs).
# Without --no-run it then runs the signed `conn-server --version` and starts the SDK host from
# Contents/Resources, on a throwaway runner only.
set -euo pipefail

BUNDLE_ID="com.nckrtl.conn-server"
HELPER_BUNDLE_ID="com.nckrtl.conn-screen"
APP="Conn Server.app"
HELPER_REL="Contents/Helpers/Factory Portal.app"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
fail() { echo "verify-signed: $*" >&2; exit 1; }
release() { node "$here/release.mjs" "$@"; }

unsigned_dir="" signed_dir="" version="" tag="" commit="" repository="" team="" adhoc=0 run=1
while (($#)); do
  case "$1" in
    --unsigned-dir) unsigned_dir="${2:?}"; shift 2 ;;
    --signed-dir) signed_dir="${2:?}"; shift 2 ;;
    --version) version="${2:?}"; shift 2 ;;
    --tag) tag="${2?}"; shift 2 ;;
    --commit) commit="${2:?}"; shift 2 ;;
    --repository) repository="${2:?}"; shift 2 ;;
    --team) team="${2:?}"; shift 2 ;;
    --adhoc) adhoc=1; shift ;;
    --no-run) run=0; shift ;;
    *) fail "unknown argument $1" ;;
  esac
done
[[ "$(uname -s)" == Darwin ]] || fail "verifies on macOS only"
[[ -n "$unsigned_dir" && -n "$signed_dir" && -n "$version" && -n "$commit" && -n "$repository" ]] || fail "missing arguments"
((adhoc)) || [[ -n "$team" ]] || fail "--team or --adhoc is required"

# The release file names (release-lib.mjs `names`; the test "shell names" keeps them equal).
n_unsignedZip="conn-server-$version-macos-arm64-unsigned.zip"
n_unsignedManifest="conn-server-$version-macos-arm64-unsigned.json"
n_macosZip="conn-server-$version-macos-arm64.zip"
release names --version "$version" >/dev/null
unsigned_zip="$unsigned_dir/$n_unsignedZip"
manifest="$unsigned_dir/$n_unsignedManifest"
signed_zip="$signed_dir/$n_macosZip"

release check-manifest --manifest "$manifest" --zip "$unsigned_zip" \
  --version "$version" --tag "$tag" --commit "$commit" --repository "$repository"
release check-archive "$signed_zip" --kind macos-signed --version "$version" --commit "$commit" \
  --sha256-file "$signed_zip.sha256"

work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
mkdir "$work/u" "$work/s"
ditto -x -k --norsrc --noextattr --noacl "$unsigned_zip" "$work/u"
ditto -x -k --norsrc --noextattr --noacl "$signed_zip" "$work/s"
app="$work/s/$APP"
helper="$app/$HELPER_REL"

# Trust: a Developer ID signature must satisfy the release's designated requirement (Apple's root,
# the Developer ID intermediate and leaf OIDs, team 9SVJ4SYB9B, the bundle id), tested by
# codesign itself, and must embed that same requirement. An ad-hoc rehearsal can only be held to
# its identifier. Check both the nested Factory Portal helper and the outer Conn Server bundle.
if ((adhoc)); then
  helper_requirement="identifier \"$HELPER_BUNDLE_ID\""
  requirement="identifier \"$BUNDLE_ID\""
else
  helper_requirement="$(release requirement --identifier "$HELPER_BUNDLE_ID")"
  requirement="$(release requirement)"
fi
codesign --verify --strict --deep --verbose=2 --test-requirement "=$helper_requirement" "$helper"
codesign -dvv "$helper" >"$work/helper-details" 2>&1
cat "$work/helper-details"
if ((adhoc)); then
  release check-signature --details "$work/helper-details" --identifier "$HELPER_BUNDLE_ID" --adhoc
else
  release check-signature --details "$work/helper-details" --identifier "$HELPER_BUNDLE_ID" --team "$team"
  codesign -d -r- "$helper" >"$work/helper-requirements" 2>&1
  release check-requirement --file "$work/helper-requirements" --identifier "$HELPER_BUNDLE_ID"
fi
codesign -d --entitlements - --xml "$helper" >"$work/helper-entitlements" 2>/dev/null
release check-entitlements --file "$work/helper-entitlements"

codesign --verify --strict --deep --verbose=2 --test-requirement "=$requirement" "$app"
codesign -dvv "$app" >"$work/details" 2>&1
cat "$work/details"
if ((adhoc)); then
  release check-signature --details "$work/details" --identifier "$BUNDLE_ID" --adhoc
else
  release check-signature --details "$work/details" --identifier "$BUNDLE_ID" --team "$team"
  codesign -d -r- "$app" >"$work/requirements" 2>&1
  release check-requirement --file "$work/requirements"
fi
# No entitlements: the hardened runtime with nothing relaxed.
codesign -d --entitlements - --xml "$app" >"$work/entitlements" 2>/dev/null
release check-entitlements --file "$work/entitlements"

# The executables carry their signatures inside; compare both without one.
unsigned_exe="$work/u/$APP/Contents/MacOS/conn-server"
signed_exe="$app/Contents/MacOS/conn-server"
unsigned_helper_exe="$work/u/$APP/$HELPER_REL/Contents/MacOS/ConnScreen"
signed_helper_exe="$helper/Contents/MacOS/ConnScreen"
cp "$unsigned_exe" "$work/unsigned-exe"
cp "$signed_exe" "$work/signed-exe"
cp "$unsigned_helper_exe" "$work/unsigned-helper-exe"
cp "$signed_helper_exe" "$work/signed-helper-exe"
codesign --remove-signature "$work/unsigned-exe"
codesign --remove-signature "$work/signed-exe"
codesign --remove-signature "$work/unsigned-helper-exe"
codesign --remove-signature "$work/signed-helper-exe"
release compare-signed --manifest "$manifest" --signed-zip "$signed_zip" \
  --unsigned-exe "$unsigned_exe" --signed-exe "$signed_exe" \
  --stripped-unsigned "$work/unsigned-exe" --stripped-signed "$work/signed-exe" \
  --unsigned-helper-exe "$unsigned_helper_exe" --signed-helper-exe "$signed_helper_exe" \
  --stripped-unsigned-helper "$work/unsigned-helper-exe" --stripped-signed-helper "$work/signed-helper-exe"

if ((run)); then
  reported="$(env -i HOME="$work/home" PATH=/usr/bin:/bin "$app/Contents/MacOS/conn-server" --version)"
  [[ "$reported" == *" $version"* ]] || fail "conn-server --version printed '$reported', not $version"
  ready="$(printf '{"t":"shutdown"}\n' | env -i HOME="$work/home" PATH="$(dirname "$(command -v node)"):/usr/bin:/bin" \
    node "$app/Contents/Resources/sdk-host/index.mjs")"
  [[ "$ready" == *'"t":"ready"'* ]] || fail "the SDK host in the signed bundle did not start: $ready"
  echo "ok smoke: $reported; SDK host ready"
fi
echo "ok $n_macosZip"
