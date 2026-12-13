#!/usr/bin/env bash
# Run from a clean Orbit seed with this script and import.json in the same directory.
set -euo pipefail

pins=$(dirname "$(realpath "${BASH_SOURCE[0]}")")/import.json
pin() { python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))[sys.argv[2]][sys.argv[3]])' "$pins" "$1" "$2"; }
orbit=${1:-$(pin orbit commit)}
conn=${2:-$(pin conn commit)}
url=$(pin conn repository)
cd "$(git rev-parse --show-toplevel)"
[ -z "$(git status --porcelain)" ] || { echo "Clean the seed checkout first" >&2; exit 1; }
[ "$(git rev-parse HEAD)" = "$orbit" ] || { echo "HEAD differs from the Orbit pin" >&2; exit 1; }
[ -z "$(git ls-tree HEAD conn)" ] || { echo "Orbit already contains conn" >&2; exit 1; }

git fetch --atomic --no-tags --no-write-fetch-head "$url" \
  "$conn:refs/imports/conn/main" 'refs/tags/*:refs/imports/conn/tags/*'
conn_tree=$(git rev-parse "$conn^{tree}")
tree=$({
  git ls-tree -z "$orbit"
  printf '040000 tree %s\tconn\0' "$conn_tree"
} | git mktree -z)
merge=$(git commit-tree "$tree" -p "$orbit" -p "$conn" \
  -m "Import nckrtl/conn under conn/ with full history")
git merge --ff-only --no-overwrite-ignore "$merge"
