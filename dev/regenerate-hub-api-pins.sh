#!/usr/bin/env bash
# Regenerates every consumer of the Hub API document from the current docs/openapi.json. Run it
# from anywhere after the document changes, and again after every rebase or merge of main.
#
#   dev/regenerate-hub-api-pins.sh
#
# 1. conn-hub-api: regenerates src/types.rs and src/ops.rs.
# 2. The TypeScript bridge export (contracts/typescript/hub-bridge.export.ts).
#
# Nothing pins the whole document's sha256: each consumer holds only the operations it uses. With no
# consumed operation changed it leaves the tree as it was. It does not export the document itself:
# for an operation defined in Rust, run `cargo run --locked -p orbit-hub-openapi -- --write`
# from contracts/ first.
set -euo pipefail

# shellcheck source=contracts/check-hub-lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/../contracts/check-hub-lib.sh"

echo "== conn-hub-api: regenerate src/"
gen

echo "== TypeScript bridge export"
(cd "$repo/contracts/typescript" && bun install --frozen-lockfile >/dev/null && node export.mjs)

echo "== regenerated"
