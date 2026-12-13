#!/usr/bin/env bash
# Recreates the import snapshot: the Orbit base with Conn's pinned tree added as conn/, the base its
# only parent. Run it in a clean checkout of the base (import.json's snapshot.parent), with this
# script and import.json in the same directory outside it. Only Conn's pinned commit is fetched,
# shallow, into a scratch repository; the tree's objects are copied here and no Conn ref or
# history is kept. Prints the snapshot commit; verify-import checks it once import.json names it.
# Usage: import-conn.sh [<orbit base>] [<Conn repository or path>]
set -euo pipefail

pins=$(dirname "$(realpath "${BASH_SOURCE[0]}")")/import.json
pin() { python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))[sys.argv[2]][sys.argv[3]])' "$pins" "$1" "$2"; }
base=${1:-$(pin snapshot parent)}
source=${2:-$(pin conn repository)}
conn=$(pin conn commit)
conn_tree=$(pin conn tree)
cd "$(git rev-parse --show-toplevel)"
[ -z "$(git status --porcelain)" ] || { echo "Clean the checkout first" >&2; exit 1; }
[ "$(git rev-parse HEAD)" = "$(git rev-parse "$base^{commit}")" ] || { echo "HEAD is not the Orbit base $base" >&2; exit 1; }
[ -z "$(git ls-tree HEAD conn)" ] || { echo "The Orbit base already contains conn" >&2; exit 1; }

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
git init -q --bare "$scratch"
git -C "$scratch" fetch -q --depth=1 --no-tags "$source" "$conn"
[ "$(git -C "$scratch" rev-parse "$conn^{tree}")" = "$conn_tree" ] || { echo "Conn $conn does not have the tree $conn_tree" >&2; exit 1; }
git -C "$scratch" rev-list --objects "$conn_tree" | git -C "$scratch" pack-objects -q --stdout | git index-pack --stdin >/dev/null
tree=$({
  git ls-tree -z HEAD
  printf '040000 tree %s\tconn\0' "$conn_tree"
} | git mktree -z)
git commit-tree "$tree" -p HEAD -m "Import nckrtl/conn ${conn:0:8} under conn/ as a snapshot"
