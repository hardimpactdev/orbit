#!/usr/bin/env bash
# Verifies a Linux Conn Server pair in a folder: the build's output on main and
# the anonymous download after upload (conn-server-linux.yml's "Verify Linux Conn Server archive").
#
#   tools/release/conn-server-verify.sh <folder> <commit> <version> [<expected sha256>]
#
# The folder must hold exactly conn-server-<commit>-linux-x86_64.tar.gz and its .sha256.
# Reading only: the strict sidecar, the digest, the linux layout, a static x86-64 conn-server,
# chrome.json and an SDK host that ships only the Claude Agent SDK (release.mjs check-conn-server),
# then `sha256sum --check --strict`. Then, in a fresh folder with a throwaway HOME and no
# credentials: `conn-server --version` names <version>, the SDK host starts and says ready, and
# the SDK loads. Never run this where a publication credential is set.
set -euo pipefail

if [ "$#" -lt 3 ] || [ "$#" -gt 4 ]; then
  echo "usage: conn-server-verify.sh <folder> <commit> <version> [<expected sha256>]" >&2
  exit 2
fi
folder=$1 commit=$2 version=$3 expected=${4:-}
here=$(cd "$(dirname "$0")" && pwd)
if [ -n "${GH_TOKEN:-}${GITHUB_TOKEN:-}" ]; then
  echo "conn-server-verify: refusing to run a downloaded executable with a GitHub token set" >&2
  exit 1
fi

node "$here/release.mjs" check-conn-server "$folder" --sha "$commit" --version "$version" ${expected:+--sha256 "$expected"}
archive="conn-server-$commit-linux-x86_64.tar.gz"
(cd "$folder" && sha256sum --check --strict "$archive.sha256")

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/home" "$work/out"
tar -xzf "$folder/$archive" -C "$work/out" --no-same-owner --no-same-permissions
top="$work/out/conn-server-$version-linux-x64"
node_dir=$(dirname "$(command -v node)")
sealed=(env -i "HOME=$work/home" "PATH=$node_dir:/usr/bin:/bin" "TMPDIR=$work" LANG=C.UTF-8)

reported=$("${sealed[@]}" "$top/conn-server" --version)
case "$reported" in
  *"$version"*) ;;
  *) echo "conn-server-verify: conn-server --version printed '$reported', not version $version" >&2; exit 1 ;;
esac
ready=$(printf '{"t":"shutdown"}\n' | "${sealed[@]}" timeout 30 node "$top/sdk-host/index.mjs")
case "$ready" in
  *'"t":"ready"'*) ;;
  *) echo "conn-server-verify: the SDK host did not start: $ready" >&2; exit 1 ;;
esac
(cd "$top/sdk-host" && "${sealed[@]}" timeout 30 node --input-type=module \
  -e 'const m = await import("@anthropic-ai/claude-agent-sdk"); if (typeof m.query !== "function") process.exit(3);')
echo "ok $archive: conn-server $version, $(cut -d ' ' -f 1 "$folder/$archive.sha256")"
