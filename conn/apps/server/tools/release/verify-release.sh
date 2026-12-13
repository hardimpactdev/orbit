#!/bin/bash
# Verifies a published Conn Server release from its public download URLs (README.md beside this
# file). The release workflow runs it right after publishing; anyone can run it later to find a
# changed file, because the attestation of each file is kept apart from the release and signed
# by the release workflow's identity.
#
#   verify-release.sh --tag conn-server-vX.Y.Z --commit <sha> --out <new dir> [--expect-dir <dir>]
#
# Checks:
#   - the tag still points at --commit;
#   - the release is published and holds exactly the four files, each at its old download path
#     https://github.com/<repo>/releases/download/<tag>/<name>;
#   - each file, downloaded without credentials from that URL, has a build provenance
#     attestation from this repository's release workflow for this tag and commit on a
#     GitHub-hosted runner (`gh attestation verify`), so a replaced file fails;
#   - each .sha256 names its file and matches it, and the archives pass the release checks;
#   - with --expect-dir: each file equals the verified file there byte for byte.
# gh needs a token that can read the repository (GH_TOKEN or its own login); curl uses none.
set -euo pipefail

REPOSITORY="hardimpactdev/orbit"
WORKFLOW=".github/workflows/conn-server-release.yml"
SERVER="https://github.com"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
fail() { echo "verify-release: $*" >&2; exit 1; }
release() { node "$here/release.mjs" "$@"; }

tag="" commit="" out="" expect=""
while (($#)); do
  case "$1" in
    --tag) tag="${2:?}"; shift 2 ;;
    --commit) commit="${2:?}"; shift 2 ;;
    --out) out="${2:?}"; shift 2 ;;
    --expect-dir) expect="${2:?}"; shift 2 ;;
    *) fail "unknown argument $1" ;;
  esac
done
[[ "$tag" =~ ^conn-server-v([0-9]+\.[0-9]+\.[0-9]+([-][0-9A-Za-z.-]+)?)$ ]] || fail "--tag must be conn-server-v<version>, not $tag"
version="${BASH_REMATCH[1]}"
[[ "$commit" =~ ^[0-9a-f]{40}$ ]] || fail "--commit must be a full 40-character commit"
[[ -n "$out" ]] || fail "--out is required"
[[ ! -e "$out" ]] || fail "--out $out already exists; give a new folder"
# The release file names (release-lib.mjs `names`; the test "shell names" keeps them equal).
n_linuxTarball="conn-server-$version-linux-x64.tar.gz"
n_macosZip="conn-server-$version-macos-arm64.zip"
release names --version "$version" >/dev/null

ref="$(gh api "repos/$REPOSITORY/git/ref/tags/$tag" --jq '.object.type + " " + .object.sha')"
if [[ "$ref" == tag\ * ]]; then
  ref="$(gh api "repos/$REPOSITORY/git/tags/${ref#tag }" --jq '.object.type + " " + .object.sha')"
fi
[[ "$ref" == "commit $commit" ]] || fail "$tag points at ${ref#* }, not $commit"

mkdir -p "$out"
gh api "repos/$REPOSITORY/releases/tags/$tag" >"$out/.release.json"
listing="$(release check-release --json "$out/.release.json" --repository "$REPOSITORY" --tag "$tag" \
  --version "$version" --server "$SERVER")"
rm "$out/.release.json"

count=0
while read -r name url size; do
  [[ "$url" == "$SERVER/$REPOSITORY/releases/download/$tag/$name" ]] || fail "unexpected URL $url"
  # No credentials: what the public, and a Core YAML pin, gets.
  curl --fail --silent --show-error --location --proto '=https' --max-time 300 -o "$out/$name" "$url"
  [[ "$(wc -c <"$out/$name" | tr -d ' ')" == "$size" ]] || fail "$name: downloaded size differs from the release's $size"
  gh attestation verify "$out/$name" --repo "$REPOSITORY" --signer-workflow "$REPOSITORY/$WORKFLOW" \
    --source-ref "refs/tags/$tag" --source-digest "$commit" --deny-self-hosted-runners >/dev/null \
    || fail "$name: no valid attestation from the release workflow for $tag at $commit"
  if [[ -n "$expect" ]]; then
    cmp "$expect/$name" "$out/$name" || fail "$name: the public file differs from the verified one"
  fi
  count=$((count + 1))
done <<<"$listing"
((count == 4)) || fail "checked $count files, expected 4"

release check-archive "$out/$n_linuxTarball" --kind linux --version "$version" --sha256-file "$out/$n_linuxTarball.sha256"
release check-archive "$out/$n_macosZip" --kind macos-signed --version "$version" --commit "$commit" \
  --sha256-file "$out/$n_macosZip.sha256"
echo "ok $tag: the four public files are attested by $WORKFLOW at $commit${expect:+ and equal the verified ones}"
